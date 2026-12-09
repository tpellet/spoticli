pub mod auth;
pub mod robot_docs;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::{Parser, Subcommand};
use directories::ProjectDirs;
use spoticli_api::{
    CATALOG_SEARCH_DEV_LIMIT, DEFAULT_SCOPES, LIBRARY_URIS_BATCH_LIMIT, PLAYLIST_ITEMS_READ_LIMIT,
    PLAYLIST_ITEMS_WRITE_LIMIT, RECCOBEATS_BASE_URL, RECCOBEATS_BATCH_LIMIT, ReccoBeatsClient,
    RemoteItem, RemotePlaylistItemsOutcome, RetryPolicy, SpotifyClient,
    parse_streaming_history_json,
};
use spoticli_core::{
    Coverage, EnvelopeMeta, ErrorCode, NextStep, OccurrenceRow, OutputFormat, PlaylistRecord,
    ResponseEnvelope, Result, SpotiError, parse_query, render_value,
};
use spoticli_graph::{
    DedupeBy, KeepOccurrence, RangeMove, audit_dead_playlists, audit_potpourri_playlists,
    boundary_candidates, cluster_occurrences, plan_dedupe_removals, sequence_energy_arc,
};
use spoticli_search::{SearchMode, build_pack, hybrid_search};
use spoticli_store::{IngestItem, SelectRequest, Store};
use spoticli_tx::{
    CompiledPlan, OrphanPolicy, RemotePort, RunRecord, RunStatus, compile_lis_sort_plan,
    compile_remove_occurrences_plan, compile_split_plan, compile_undo_plan, compile_unfollow_plan,
    execute_or_resume_plan, verify_expected_digest,
};

const KNOWN_TOP_SUBCOMMANDS: &[&str] = &[
    "triage",
    "sync",
    "enrich",
    "ls",
    "show",
    "items",
    "select",
    "find",
    "pack",
    "audit",
    "cluster",
    "split",
    "dedupe",
    "rm",
    "sort",
    "unfollow",
    "plan",
    "run",
    "history",
    "export",
    "auth",
    "doctor",
    "capabilities",
    "introspect",
    "robot-docs",
];

const READ_ONLY_SUBCOMMANDS: &[&str] = &[
    "triage",
    "ls",
    "show",
    "items",
    "select",
    "find",
    "pack",
    "audit",
    "cluster",
    "doctor",
    "capabilities",
    "introspect",
    "robot-docs",
];

const MUTATING_COMMANDS_AND_ALIASES: &[&str] = &[
    "sync", "enrich", "split", "dedupe", "dedup", "rm", "remove", "delete", "del", "sort", "plan",
    "run", "history", "export", "auth", "unfollow", "new", "create", "add", "move", "mv",
    "replace",
];

#[derive(Debug, Parser)]
#[command(
    name = "spoticli",
    version,
    about = "FrankenSuite-inspired agent-first Spotify CLI, hybrid search & safe library editor"
)]
pub struct Cli {
    /// Path to `SQLite` mirror database
    #[arg(long, global = true, env = "SPOTICLI_DB")]
    pub db: Option<PathBuf>,

    /// Output format: auto|toon|json|jsonl|compact|human
    #[arg(
        long = "robot-format",
        visible_alias = "format",
        global = true,
        default_value = "auto",
        env = "SPOTICLI_FORMAT"
    )]
    pub robot_format: String,

    /// Shorthand for --robot-format json
    #[arg(long, global = true)]
    pub json: bool,

    /// Shorthand for --robot-format toon
    #[arg(long, global = true)]
    pub toon: bool,

    /// Disable forgiving command/alias normalization
    #[arg(long, global = true)]
    pub strict: bool,

    /// Path to the OAuth token file (owner-only, written by `auth login`)
    #[arg(long, global = true, env = "SPOTICLI_AUTH_FILE", hide = true)]
    pub auth_file: Option<PathBuf>,

    #[command(subcommand)]
    pub command: Option<Command>,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// One-shot mirror health, coverage, and readiness check
    Triage,
    /// Incremental `snapshot_id` delta sync of playlists and Liked Songs from Spotify Web API
    Sync {
        /// Force full re-hydration even when `snapshot_id` or Liked watermark matches
        #[arg(long)]
        full: bool,
    },
    /// Add `ReccoBeats` audio features and Spotify artist genres (as tags) to mirrored tracks;
    /// resumable, skips anything already looked up
    Enrich {
        /// Skip `ReccoBeats` audio features
        #[arg(long)]
        skip_features: bool,
        /// Skip Spotify artist genres
        #[arg(long)]
        skip_genres: bool,
    },
    /// List mirrored playlists (supports virtual folder tree and filter expressions)
    Ls {
        /// Render virtual folder hierarchy from `[Group] Name` or `Group / Name` prefixes
        #[arg(long)]
        tree: bool,
        /// Filter playlists by name substring
        #[arg(long = "where")]
        where_expr: Option<String>,
    },
    /// Show statistical profile of a playlist (~250 tokens, never dumps raw rows)
    Show {
        /// Playlist ref (`p:37i9`, name, URL, or URI)
        target: String,
    },
    /// Inspect ordered occurrences of a playlist, `liked`, or named set `s:<name>`
    Items {
        /// Source ref (`p:37i9`, `liked`, `s:house`)
        source: String,
        /// Unified query filter expression
        #[arg(long = "where")]
        where_expr: Option<String>,
        /// Maximum preview rows emitted on stdout (never truncates `--save-as` set!)
        #[arg(long, default_value_t = 50)]
        limit: usize,
        /// Row offset for paged preview
        #[arg(long, default_value_t = 0)]
        offset: usize,
        /// Emit every matching row without display cap
        #[arg(long)]
        all: bool,
        /// Persist ALL matching occurrences into a named set (`s:<name>`)
        #[arg(long)]
        save_as: Option<String>,
    },
    /// Select occurrences with explicit separation of `--take` (membership) vs `--limit` (preview)
    Select {
        /// Source ref (`p:37i9`, `liked`, `s:name`)
        source: String,
        /// Unified query filter expression
        #[arg(long = "where")]
        where_expr: Option<String>,
        /// Truncate actual selection membership to N occurrences
        #[arg(long)]
        take: Option<usize>,
        /// Maximum preview rows printed (`selected` count remains intact)
        #[arg(long, default_value_t = 6)]
        limit: usize,
        /// Persist full selection into a named set (`s:<name>`)
        #[arg(long)]
        save_as: Option<String>,
    },
    /// Two-tier hybrid search (FTS5 BM25 + 256-dim vector Reciprocal Rank Fusion)
    Find {
        /// Query string (supports structured predicates + free text)
        query: String,
        /// Retrieval mode: lexical|hybrid|semantic
        #[arg(long, default_value = "hybrid")]
        mode: String,
        /// Maximum hits returned
        #[arg(long, default_value_t = 25)]
        limit: usize,
    },
    /// Build a deterministic, token-budgeted extractive evidence bundle
    Pack {
        /// Query string
        query: String,
        /// Retrieval mode: lexical|hybrid|semantic
        #[arg(long, default_value = "hybrid")]
        mode: String,
        /// Approximate token ceiling for packed output
        #[arg(long, default_value_t = 1200)]
        max_tokens: usize,
    },
    /// Audit library for dead/subsumed playlists or high-entropy potpourri breakup targets
    Audit {
        /// Audit kind: dead|potpourri
        #[arg(default_value = "dead")]
        kind: String,
        /// Stale cutoff ISO date for `dead` audit
        #[arg(long, default_value = "2024-01-01")]
        stale_before: String,
        /// Minimum track count for `potpourri` entropy ranking
        #[arg(long, default_value_t = 10)]
        min_items: usize,
    },
    /// Partition a potpourri playlist or set into ~60-token Cluster Cards + boundary items
    Cluster {
        /// Source playlist, `liked`, or `s:<name>`
        source: String,
        /// Target cluster count (auto if omitted)
        #[arg(long)]
        k: Option<usize>,
        /// Comma-separated curated seed playlists (`p:jazz,p:club`)
        #[arg(long)]
        seeds: Option<String>,
        /// Emit top N ambiguous boundary occurrences for active-learning labeling
        #[arg(long)]
        ask_boundary: Option<usize>,
    },
    /// Compile a two-phase Audition-Before-Retirement split Plan (`source_removals = 0`)
    Split {
        /// Source playlist, `liked`, or `s:<name>`
        source: String,
        /// Target cluster count
        #[arg(long)]
        k: Option<usize>,
        /// Comma-separated curated seed playlists
        #[arg(long)]
        seeds: Option<String>,
        /// Name prefix for newly created private destination playlists
        #[arg(long, default_value = "[Split]")]
        prefix: String,
    },
    /// Compile an occurrence-safe deduplication Plan (`uri|isrc|fuzzy` × `first|last|oldest`)
    Dedupe {
        /// Target playlist ref
        playlist: String,
        /// Dedupe key: uri|isrc|fuzzy
        #[arg(long, default_value = "uri")]
        by: String,
        /// Survivor policy: first|last|oldest
        #[arg(long, default_value = "first")]
        keep: String,
        /// Orphan track policy: forbid|liked|allow
        #[arg(long, default_value = "forbid")]
        orphans: String,
    },
    /// Compile an occurrence-accurate removal Plan (`[A,B,A]` duplicate-safe + orphan guard)
    Rm {
        /// Occurrence IDs to remove (`v1/2`, ...)
        #[arg(required = true)]
        occurrences: Vec<String>,
        /// Source playlist ref
        #[arg(long)]
        from: String,
        /// Orphan track policy: forbid|liked|allow
        #[arg(long, default_value = "forbid")]
        orphans: String,
    },
    /// Compile a minimal Longest Increasing Subsequence (LIS) range-move sort Plan
    Sort {
        /// Target playlist ref
        playlist: String,
        /// Sort key: bpm|year|title|artist|added|arc
        #[arg(long, default_value = "bpm")]
        by: String,
    },
    /// Compile a Plan that unfollows playlists; tracks found nowhere else are guarded across
    /// the whole set (`run undo` re-follows them)
    Unfollow {
        /// Playlist refs to unfollow
        #[arg(required = true)]
        playlists: Vec<String>,
        /// Orphan track policy: forbid|liked|allow
        #[arg(long, default_value = "forbid")]
        orphans: String,
    },
    /// Inspect, verify, and execute compiled mutation Plans
    Plan {
        #[command(subcommand)]
        sub: PlanCmd,
    },
    /// Inspect, resume, or undo durable Plan execution Runs
    Run {
        #[command(subcommand)]
        sub: RunCmd,
    },
    /// Import Spotify Extended Streaming History JSON files into the local mirror
    History {
        #[command(subcommand)]
        sub: HistoryCmd,
    },
    /// Export deterministic 1-file-per-playlist TOON archives to a directory
    Export {
        #[arg(long)]
        dir: PathBuf,
    },
    /// Inspect OAuth PKCE setup and build 2026 loopback authorization URLs
    Auth {
        #[command(subcommand)]
        sub: AuthCmd,
    },
    /// Run mirror & protocol readiness checks
    Doctor,
    /// Self-describing feature, limit, and contract capabilities
    Capabilities,
    /// Machine-readable command & schema introspection
    Introspect {
        /// Optional subcommand name
        command: Option<String>,
    },
    /// Progressive-disclosure documentation for automation agents
    RobotDocs {
        /// Topic: guide|commands|query|selectors|cluster|tx|schemas|errors|api-2026|recipes
        #[arg(default_value = "guide")]
        topic: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum PlanCmd {
    /// List stored plans
    Ls,
    /// Show full compiled steps and conservation accounting for a plan
    Show { plan_id: String },
    /// Verify plan digest and preconditions
    Check {
        plan_id: String,
        #[arg(long)]
        expect: Option<String>,
    },
    /// Validate `--expect <digest>` and execute plan against Spotify Web API
    Apply {
        plan_id: String,
        #[arg(long)]
        expect: String,
    },
}

#[derive(Debug, Subcommand)]
pub enum RunCmd {
    /// List recorded execution runs
    Ls,
    /// Inspect step-by-step ledger state of a run
    Show { run_id: String },
    /// Reconcile remote post-state and resume a `Partial` run without duplicates
    Resume { run_id: String },
    /// Compile a checked compensating Undo Plan for a run
    Undo { run_id: String },
}

#[derive(Debug, Subcommand)]
pub enum HistoryCmd {
    /// Parse `Streaming_History_Audio_*.json` files and record play/skip counts
    Import {
        #[arg(required = true)]
        files: Vec<PathBuf>,
    },
}

#[derive(Debug, Subcommand)]
pub enum AuthCmd {
    /// Report login state, token expiry and the configured client ID (never prints tokens)
    Status,
    /// Log in with OAuth PKCE (no client secret) and store refreshable tokens
    Login {
        /// Client ID of your Spotify Developer app (remembered after the first login)
        #[arg(long, env = "SPOTIFY_CLIENT_ID")]
        client_id: Option<String>,
        /// Redirect URI registered in the app; must be `http://127.0.0.1:<port>/<path>`
        #[arg(long, default_value = auth::DEFAULT_REDIRECT_URI)]
        redirect_uri: String,
        /// Print the URL without opening a browser
        #[arg(long)]
        no_browser: bool,
        /// Seconds to wait for the redirect
        #[arg(long, default_value_t = 300)]
        timeout_secs: u64,
    },
}

#[derive(Debug)]
pub struct CliOutput {
    pub stdout: String,
    pub stderr: String,
    pub exit_code: i32,
}

pub fn run_from_iter<I, S>(raw_args: I) -> CliOutput
where
    I: IntoIterator<Item = S>,
    S: Into<String>,
{
    let collected: Vec<String> = raw_args.into_iter().map(Into::into).collect();
    let strict_requested = collected.iter().any(|a| a == "--strict");
    let fmt_hint = detect_format_from_raw(&collected);

    if collected.len() <= 1 {
        return CliOutput {
            stdout: format!("{}\n", robot_docs::QUICKSTART_CARD),
            stderr: String::new(),
            exit_code: 0,
        };
    }

    let (normalized, warnings) = match normalize_args(&collected, strict_requested) {
        Ok(pair) => pair,
        Err(err) => return format_error(&err, fmt_hint),
    };

    let cli = match Cli::try_parse_from(&normalized) {
        Ok(parsed) => parsed,
        Err(clap_err) => {
            if matches!(
                clap_err.kind(),
                clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
            ) {
                return CliOutput {
                    stdout: clap_err.to_string(),
                    stderr: String::new(),
                    exit_code: 0,
                };
            }
            let sp_err =
                SpotiError::new(ErrorCode::EBadArg, clap_err.to_string().trim().to_owned())
                    .with_fix("spoticli robot-docs commands")
                    .with_examples(vec![
                        "spoticli triage".to_owned(),
                        "spoticli select p:37i9 --where \"bpm:120..132\" --save-as s:house"
                            .to_owned(),
                    ]);
            return format_error(&sp_err, fmt_hint);
        }
    };

    let format = match resolve_cli_format(&cli) {
        Ok(f) => f,
        Err(err) => return format_error(&err, fmt_hint),
    };

    let stderr_notes = if warnings.is_empty() {
        String::new()
    } else {
        format!("{}\n", warnings.join("\n"))
    };

    match execute_command(&cli, format, &warnings) {
        Ok(stdout) => CliOutput {
            stdout: format!("{stdout}\n"),
            stderr: stderr_notes,
            exit_code: 0,
        },
        Err(err) => {
            let mut out = format_error(&err, format);
            if !stderr_notes.is_empty() {
                out.stderr = format!("{stderr_notes}{}", out.stderr);
            }
            out
        }
    }
}

fn detect_format_from_raw(args: &[String]) -> OutputFormat {
    for (idx, arg) in args.iter().enumerate() {
        if arg == "--json" {
            return OutputFormat::Json;
        }
        if arg == "--toon" {
            return OutputFormat::Toon;
        }
        if (arg == "--robot-format" || arg == "--format")
            && let Some(val) = args.get(idx + 1)
            && let Ok(f) = OutputFormat::parse_str(val)
        {
            return f;
        }
        if let Some(val) = arg
            .strip_prefix("--robot-format=")
            .or_else(|| arg.strip_prefix("--format="))
            && let Ok(f) = OutputFormat::parse_str(val)
        {
            return f;
        }
    }
    OutputFormat::Auto
}

fn resolve_cli_format(cli: &Cli) -> Result<OutputFormat> {
    if cli.json {
        return Ok(OutputFormat::Json);
    }
    if cli.toon {
        return Ok(OutputFormat::Toon);
    }
    OutputFormat::parse_str(&cli.robot_format)
}

fn normalize_args(raw: &[String], strict: bool) -> Result<(Vec<String>, Vec<String>)> {
    let mut out = Vec::with_capacity(raw.len());
    let mut warnings = Vec::new();
    out.push(raw[0].clone());

    let mut i = 1usize;
    let mut sub_rewritten = false;

    while i < raw.len() {
        let tok = &raw[i];
        if !sub_rewritten && !tok.starts_with('-') {
            sub_rewritten = true;
            if matches!(tok.as_str(), "playlist" | "playlists" | "pl")
                && let Some(next_verb) = raw.get(i + 1)
                && !strict
            {
                let mapped = match next_verb.as_str() {
                    "list" | "ls" => Some("ls"),
                    "show" | "profile" => Some("show"),
                    "items" | "tracks" => Some("items"),
                    "sort" => Some("sort"),
                    "dedup" | "dedupe" => Some("dedupe"),
                    _ => None,
                };
                if let Some(canon) = mapped {
                    warnings.push(format!(
                        "W_NORMALIZED: `{tok} {next_verb}` -> `{canon}` (use `spoticli {canon}` directly)"
                    ));
                    out.push(canon.to_owned());
                    i += 2;
                    continue;
                }
            }

            if KNOWN_TOP_SUBCOMMANDS.contains(&tok.as_str()) {
                out.push(tok.clone());
                i += 1;
                continue;
            }

            if !strict {
                let alias = match tok.as_str() {
                    "status" | "state" => Some("triage"),
                    "list" | "playlists" => Some("ls"),
                    "profile" => Some("show"),
                    "tracks" => Some("items"),
                    "search" => Some("find"),
                    "dedup" => Some("dedupe"),
                    "remove" | "delete" | "del" => Some("rm"),
                    "docs" => Some("robot-docs"),
                    _ => None,
                };
                if let Some(canon) = alias {
                    warnings.push(format!(
                        "W_NORMALIZED: `{tok}` -> `{canon}` (canonical command: `spoticli {canon}`)"
                    ));
                    out.push(canon.to_owned());
                    i += 1;
                    continue;
                }

                let min_mut_dist = MUTATING_COMMANDS_AND_ALIASES
                    .iter()
                    .map(|m| strsim::damerau_levenshtein(tok, m))
                    .min()
                    .unwrap_or(usize::MAX);
                let max_ro_dist = if tok.len() >= 5 { 2 } else { 1 };
                let near: Vec<(usize, &str)> = READ_ONLY_SUBCOMMANDS
                    .iter()
                    .copied()
                    .map(|cand| (strsim::damerau_levenshtein(tok, cand), cand))
                    .filter(|(d, _)| *d <= max_ro_dist && *d < min_mut_dist)
                    .collect();
                if near.len() == 1 {
                    let canon = near[0].1;
                    warnings.push(format!(
                        "W_NORMALIZED: typo `{tok}` -> `{canon}` (read-only intent unambiguous)"
                    ));
                    out.push(canon.to_owned());
                    i += 1;
                    continue;
                }
            }

            let mut suggestions: Vec<(usize, &str)> = KNOWN_TOP_SUBCOMMANDS
                .iter()
                .map(|c| (strsim::damerau_levenshtein(tok, c), *c))
                .collect();
            suggestions.sort_by_key(|(d, _)| *d);
            let best = suggestions[0].1;
            return Err(SpotiError::new(
                ErrorCode::EUnknownCmd,
                format!("unknown command `{tok}`"),
            )
            .with_fix(format!("spoticli {best}"))
            .with_examples(vec![
                format!("spoticli {best}"),
                "spoticli robot-docs commands".to_owned(),
            ]));
        }

        if (tok == "--db" || tok == "--robot-format" || tok == "--format") && i + 1 < raw.len() {
            out.push(tok.clone());
            out.push(raw[i + 1].clone());
            i += 2;
            continue;
        }

        out.push(tok.clone());
        i += 1;
    }

    Ok((out, warnings))
}

fn default_db_path() -> PathBuf {
    if let Some(proj) = ProjectDirs::from("dev", "spoticli", "spoticli") {
        proj.data_local_dir().join("mirror.sqlite3")
    } else {
        PathBuf::from(".spoticli-mirror.sqlite3")
    }
}

fn open_store(cli: &Cli) -> Result<Store> {
    let path = cli.db.clone().unwrap_or_else(default_db_path);
    Store::open(&path)
}

fn data_dir() -> PathBuf {
    ProjectDirs::from("dev", "spoticli", "spoticli").map_or_else(
        || PathBuf::from("."),
        |proj| proj.data_local_dir().to_path_buf(),
    )
}

fn auth_path(cli: &Cli) -> PathBuf {
    cli.auth_file
        .clone()
        .unwrap_or_else(|| data_dir().join("auth.json"))
}

/// Login state for `auth status` and `doctor`. Never includes tokens.
fn auth_state(cli: &Cli) -> Result<serde_json::Value> {
    let path = auth_path(cli);
    if std::env::var("SPOTIFY_ACCESS_TOKEN").is_ok() {
        return Ok(serde_json::json!({
            "logged_in": true,
            "token_source": "env:SPOTIFY_ACCESS_TOKEN",
            "auth_file": path.display().to_string(),
        }));
    }
    Ok(match auth::load(&path)? {
        Some(stored) => serde_json::json!({
            "logged_in": true,
            "token_source": "auth_file",
            "user_id": stored.user_id,
            "display_name": stored.display_name,
            "client_id": stored.client_id,
            "redirect_uri": stored.redirect_uri,
            "scope": stored.scope,
            "access_token_expires_in_secs": stored.expires_at as i64 - auth::now_secs() as i64,
            "auto_refresh": true,
            "auth_file": path.display().to_string(),
        }),
        None => serde_json::json!({
            "logged_in": false,
            "token_source": "none",
            "required_redirect_uri": auth::DEFAULT_REDIRECT_URI,
            "scopes_requested": DEFAULT_SCOPES,
            "auth_file": path.display().to_string(),
        }),
    })
}

/// Authenticated client for long, resumable commands (waits out ordinary 429s).
fn live_session(cli: &Cli) -> Result<auth::LiveSession> {
    auth::live_session(&auth_path(cli), RetryPolicy::PATIENT)
}

fn block_on_async<F: std::future::Future>(fut: F) -> Result<F::Output> {
    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|err| {
            SpotiError::new(
                ErrorCode::EInternal,
                format!("tokio runtime init failed: {err}"),
            )
        })?;
    Ok(rt.block_on(fut))
}

struct SpotifyRemotePort {
    client: SpotifyClient,
    user_id: Option<String>,
}

impl SpotifyRemotePort {
    fn new(session: auth::LiveSession) -> Self {
        Self {
            client: session.client,
            user_id: session.user_id,
        }
    }
}

impl RemotePort for SpotifyRemotePort {
    async fn list_owned_playlists(&mut self) -> Result<Vec<(String, String, String)>> {
        if self.user_id.is_none() {
            self.user_id = Some(self.client.current_user().await?.id);
        }
        let user_id = self.user_id.clone().unwrap_or_default();
        let metas = self.client.list_user_playlists().await?;
        Ok(metas
            .into_iter()
            .filter(|m| m.owner_id.eq_ignore_ascii_case(&user_id) || m.owner_id.is_empty())
            .map(|m| (m.id, m.name, m.description))
            .collect())
    }

    async fn create_private_playlist(&mut self, name: &str, description: &str) -> Result<String> {
        let created = self
            .client
            .create_playlist(name, description, false)
            .await?;
        Ok(created.id)
    }

    async fn update_playlist_description(
        &mut self,
        playlist_id: &str,
        description: &str,
    ) -> Result<()> {
        self.client
            .update_playlist_details(playlist_id, None, Some(description), None)
            .await
    }

    async fn fetch_playlist_state(
        &mut self,
        playlist_id: &str,
    ) -> Result<(Option<String>, Vec<String>)> {
        match self.client.fetch_playlist_items(playlist_id).await? {
            RemotePlaylistItemsOutcome::Restricted => Err(SpotiError::new(
                ErrorCode::ERestrictedSource,
                format!("playlist `{playlist_id}` is restricted (HTTP 403)"),
            )),
            RemotePlaylistItemsOutcome::Hydrated { snapshot_id, items } => {
                let uris = items.into_iter().filter_map(|i| i.uri).collect();
                Ok((snapshot_id, uris))
            }
        }
    }

    async fn append_uris(&mut self, playlist_id: &str, uris: &[String]) -> Result<Option<String>> {
        self.client
            .add_playlist_items(playlist_id, uris, None)
            .await
    }

    async fn save_liked(&mut self, uris: &[String]) -> Result<()> {
        let _ = self.client.save_library_uris(uris).await?;
        Ok(())
    }

    async fn delete_uris(
        &mut self,
        playlist_id: &str,
        expected_snapshot: Option<&str>,
        uris: &[String],
    ) -> Result<Option<String>> {
        self.client
            .delete_playlist_uris(playlist_id, uris, expected_snapshot)
            .await
    }

    async fn insert_uri_at(
        &mut self,
        playlist_id: &str,
        pos: usize,
        uri: &str,
    ) -> Result<Option<String>> {
        self.client
            .add_playlist_items(playlist_id, &[uri.to_owned()], Some(pos))
            .await
    }

    async fn range_move(
        &mut self,
        playlist_id: &str,
        expected_snapshot: Option<&str>,
        mv: &RangeMove,
    ) -> Result<Option<String>> {
        self.client
            .range_move_playlist_item(
                playlist_id,
                mv.range_start,
                mv.insert_before,
                mv.range_length,
                expected_snapshot,
            )
            .await
    }

    async fn unfollow_uri(&mut self, uri: &str) -> Result<()> {
        let _ = self.client.remove_library_uris(&[uri.to_owned()]).await?;
        Ok(())
    }

    async fn follow_uri(&mut self, uri: &str) -> Result<()> {
        let _ = self.client.save_library_uris(&[uri.to_owned()]).await?;
        Ok(())
    }
}

/// Fails with `E_NOT_ENRICHED` when no occurrence has audio features or tags: clustering would
/// hold every track and compile an empty plan.
fn ensure_enriched(source: &str, rows: &[OccurrenceRow]) -> Result<()> {
    let has_signal = rows.iter().any(|r| {
        !r.tags.is_empty() || r.bpm.is_some() || r.energy.is_some() || r.valence.is_some()
    });
    if has_signal || rows.is_empty() {
        Ok(())
    } else {
        Err(SpotiError::new(
            ErrorCode::ENotEnriched,
            format!(
                "`{source}` has no audio features or genre tags, so clustering would hold every track"
            ),
        )
        .with_fix("spoticli enrich"))
    }
}

/// Drops playlists that a run confirmed as unfollowed from the mirror, so later orphan checks
/// no longer count them as holding tracks.
fn forget_unfollowed(store: &mut Store, plan: &CompiledPlan, run: &RunRecord) -> Result<()> {
    let gone: Vec<String> = plan
        .steps
        .iter()
        .enumerate()
        .filter_map(|(idx, step)| match step {
            spoticli_tx::PlanStep::UnfollowPlaylist { playlist_id, .. }
                if matches!(
                    run.step_states.get(idx),
                    Some(spoticli_tx::StepState::Confirmed { .. })
                ) =>
            {
                run.resolved_refs
                    .get(playlist_id)
                    .cloned()
                    .or_else(|| Some(playlist_id.clone()))
            }
            _ => None,
        })
        .collect();
    if !gone.is_empty() {
        store.forget_playlists(&gone)?;
    }
    Ok(())
}

/// `(track_id, artist_ids)` pairs for real tracks that carry artist IDs.
fn artist_links(items: &[RemoteItem]) -> Vec<(String, Vec<String>)> {
    items
        .iter()
        .filter(|item| !item.artist_ids.is_empty())
        .filter_map(|item| Some((item.track_id.clone()?, item.artist_ids.clone())))
        .collect()
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
fn utc_now_iso() -> String {
    let secs = auth::now_secs();
    let days = (secs / 86_400) as i64;
    let rem = secs % 86_400;
    // Howard Hinnant's civil_from_days.
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rem / 3600,
        (rem % 3600) / 60,
        rem % 60
    )
}

fn remote_to_ingest(item: RemoteItem) -> IngestItem {
    IngestItem {
        kind: item.kind,
        track_id: item.track_id,
        uri: item.uri,
        title: item.title,
        artist: item.artist,
        album: item.album,
        year: item.year,
        isrc: item.isrc,
        added_at: item.added_at,
        playable: item.playable,
    }
}

fn execute_command(cli: &Cli, format: OutputFormat, warnings: &[String]) -> Result<String> {
    let started = Instant::now();
    let Some(cmd) = &cli.command else {
        return Ok(robot_docs::QUICKSTART_CARD.to_owned());
    };

    match cmd {
        Command::RobotDocs { topic } => {
            let doc = robot_docs::render_topic(topic)?;
            let env = ResponseEnvelope {
                meta: simple_meta("robot_docs", started),
                data: doc,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "capabilities".to_owned(),
                    cmd: "spoticli capabilities".to_owned(),
                    why: "inspect runtime protocol caps and enabled features".to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Capabilities => {
            let data = serde_json::json!({
                "version": env!("CARGO_PKG_VERSION"),
                "contract_version": 1,
                "formats": ["toon", "json", "jsonl", "compact", "human"],
                "search_modes": ["lexical", "hybrid", "semantic"],
                "spotify_2026_limits": {
                    "playlist_items_read_max": PLAYLIST_ITEMS_READ_LIMIT,
                    "playlist_items_write_max": PLAYLIST_ITEMS_WRITE_LIMIT,
                    "library_uris_batch_max": LIBRARY_URIS_BATCH_LIMIT,
                    "catalog_search_dev_max": CATALOG_SEARCH_DEV_LIMIT,
                    "reccobeats_batch_max": RECCOBEATS_BATCH_LIMIT,
                },
                "features": [
                    "sqlite_wal_fts5_mirror",
                    "snapshot_id_delta_sync",
                    "occurrence_handles",
                    "limit_vs_take_separation",
                    "two_tier_rrf_hybrid_search",
                    "lis_minimal_range_reorder",
                    "energy_arc_dj_sequencer",
                    "duplicate_safe_occurrence_delete",
                    "conservation_of_music_orphan_guard",
                    "blake3_plan_expect_gate",
                    "crash_resumable_run_ledger",
                    "compensating_undo_plans",
                    "audition_before_retirement_split",
                    "forgiving_cli_parser"
                ]
            });
            let env = ResponseEnvelope {
                meta: simple_meta("capabilities", started),
                data,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "triage".to_owned(),
                    cmd: "spoticli triage".to_owned(),
                    why: "check local mirror state".to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Introspect { command } => {
            let data = serde_json::json!({
                "filter": command,
                "commands": KNOWN_TOP_SUBCOMMANDS,
                "global_flags": ["--db", "--robot-format", "--format", "--json", "--toon", "--strict"],
                "error_codes": [
                    "E_BAD_ARG", "E_UNKNOWN_CMD", "E_NOT_FOUND", "E_AMBIGUOUS",
                    "E_AUTH", "E_SCOPE", "E_PREMIUM_REQUIRED", "E_RATE_LIMITED",
                    "E_STALE", "E_NOT_ENRICHED", "E_SNAPSHOT_CONFLICT", "E_EXPECT_MISMATCH",
                    "E_WOULD_ORPHAN", "E_LOCAL_UNREPRESENTABLE", "E_RESTRICTED_SOURCE",
                    "E_OUTCOME_UNKNOWN", "E_RUN_PARTIAL", "E_VERIFY_FAILED"
                ]
            });
            let env = ResponseEnvelope {
                meta: simple_meta("introspect", started),
                data,
                warnings: warnings.to_vec(),
                next_steps: Vec::new(),
            };
            render_value(&env, format)
        }
        Command::Doctor => {
            let db_path = cli.db.clone().unwrap_or_else(default_db_path);
            let store = Store::open(&db_path)?;
            let summary = store.triage()?;
            let auth_data = auth_state(cli)?;
            let logged_in = auth_data["logged_in"].as_bool().unwrap_or(false);
            let data = serde_json::json!({
                "outcome_kind": if logged_in { "healthy" } else { "needs_auth" },
                "mirror_path": db_path.file_name().and_then(|s| s.to_str()).unwrap_or("mirror.sqlite3"),
                "sqlite_wal_fts5": "ok",
                "auth": auth_data,
                "playlists_mirrored": summary.playlists_total,
                "tracks_with_audio_features": summary.enriched_tracks,
                "tracks_with_tags": summary.tagged_tracks,
                "unfinished_runs": summary.unfinished_runs,
            });
            let next = if !logged_in {
                (
                    "login",
                    "spoticli auth login --client-id <id>",
                    "no Spotify login yet",
                )
            } else if summary.playlists_total == 0 {
                ("sync", "spoticli sync", "mirror is empty")
            } else if summary.enriched_tracks == 0 && summary.tagged_tracks == 0 {
                (
                    "enrich",
                    "spoticli enrich",
                    "cluster/split need audio features or tags",
                )
            } else {
                ("audit", "spoticli audit dead", "inspect cleanup candidates")
            };
            let env = ResponseEnvelope {
                meta: simple_meta("doctor", started),
                data,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: next.0.to_owned(),
                    cmd: next.1.to_owned(),
                    why: next.2.to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Auth { sub } => match sub {
            AuthCmd::Status => {
                let data = auth_state(cli)?;
                let next_steps = if data["logged_in"].as_bool().unwrap_or(false) {
                    Vec::new()
                } else {
                    vec![NextStep {
                        action: "login".to_owned(),
                        cmd: "spoticli auth login --client-id <id>".to_owned(),
                        why: "live commands need a Spotify login".to_owned(),
                    }]
                };
                let env = ResponseEnvelope {
                    meta: simple_meta("auth.status", started),
                    data,
                    warnings: warnings.to_vec(),
                    next_steps,
                };
                render_value(&env, format)
            }
            AuthCmd::Login {
                client_id,
                redirect_uri,
                no_browser,
                timeout_secs,
            } => {
                let path = auth_path(cli);
                let client_id = match client_id {
                    Some(id) => id.trim().to_owned(),
                    None => auth::load(&path)?.map(|a| a.client_id).ok_or_else(|| {
                        SpotiError::new(
                            ErrorCode::EBadArg,
                            "no client ID: pass the Client ID of your Spotify Developer app",
                        )
                        .with_fix("spoticli auth login --client-id <id>")
                    })?,
                };
                let opts = auth::LoginOptions {
                    client_id,
                    redirect_uri: redirect_uri.clone(),
                    open_browser: !*no_browser,
                    timeout: std::time::Duration::from_secs(*timeout_secs),
                };
                let stored = block_on_async(auth::login(&path, &opts))??;
                let data = serde_json::json!({
                    "logged_in": true,
                    "user_id": stored.user_id,
                    "display_name": stored.display_name,
                    "scope": stored.scope,
                    "expires_in_secs": stored.expires_at.saturating_sub(auth::now_secs()),
                    "auth_file": path.display().to_string(),
                });
                let env = ResponseEnvelope {
                    meta: simple_meta("auth.login", started),
                    data,
                    warnings: warnings.to_vec(),
                    next_steps: vec![NextStep {
                        action: "sync".to_owned(),
                        cmd: "spoticli sync".to_owned(),
                        why: "mirror your playlists and Liked Songs (read-only)".to_owned(),
                    }],
                };
                render_value(&env, format)
            }
        },
        Command::Sync { full } => {
            let mut store = open_store(cli)?;
            let auth::LiveSession { client, user_id } = live_session(cli)?;
            let my_user = match user_id {
                Some(id) => id,
                None => block_on_async(client.current_user())??.id,
            };
            let observed_at = utc_now_iso();
            let progress = std::io::IsTerminal::is_terminal(&std::io::stderr());
            let existing: BTreeMap<String, PlaylistRecord> = store
                .list_playlists()?
                .into_iter()
                .map(|p| (p.id.clone(), p))
                .collect();
            let watermark = if *full {
                None
            } else {
                store.latest_liked_watermark()?
            };

            let (
                playlists_hydrated,
                playlists_skipped,
                playlists_restricted,
                playlists_forgotten,
                liked_synced,
            ) = block_on_async(async {
                let remote_lists = client.list_user_playlists().await?;
                let remote_ids: HashSet<String> =
                    remote_lists.iter().map(|m| m.id.clone()).collect();
                let gone: Vec<String> = existing
                    .keys()
                    .filter(|id| !remote_ids.contains(*id))
                    .cloned()
                    .collect();
                let forgotten = store.forget_playlists(&gone)?;
                let mut hydrated = 0usize;
                let mut skipped = 0usize;
                let mut restricted = 0usize;

                for meta in remote_lists {
                    let owned_by_me = meta.owner_id.eq_ignore_ascii_case(&my_user);
                    let unchanged = !*full
                        && existing.get(&meta.id).is_some_and(|prev| {
                            prev.coverage == Coverage::Complete
                                && prev.snapshot_id.is_some()
                                && prev.snapshot_id == meta.snapshot_id
                        });

                    store.upsert_playlist_meta(&PlaylistRecord {
                        id: meta.id.clone(),
                        short_ref: String::new(),
                        name: meta.name,
                        description: meta.description,
                        owner_id: meta.owner_id,
                        owned_by_me,
                        collaborative: meta.collaborative,
                        public: meta.public,
                        snapshot_id: meta.snapshot_id.clone(),
                        coverage: existing
                            .get(&meta.id)
                            .map_or(Coverage::Unobserved, |p| p.coverage),
                        item_count: meta.tracks_total,
                        latest_view_id: existing.get(&meta.id).and_then(|p| p.latest_view_id),
                        last_added_at: existing.get(&meta.id).and_then(|p| p.last_added_at.clone()),
                    })?;

                    if unchanged {
                        skipped += 1;
                        continue;
                    }

                    match client.fetch_playlist_items(&meta.id).await? {
                        RemotePlaylistItemsOutcome::Restricted => {
                            store.ingest_playlist_view(
                                &meta.id,
                                meta.snapshot_id.as_deref(),
                                Coverage::Restricted,
                                &observed_at,
                                &[],
                            )?;
                            restricted += 1;
                        }
                        RemotePlaylistItemsOutcome::Hydrated { snapshot_id, items } => {
                            let links = artist_links(&items);
                            let ingest: Vec<IngestItem> =
                                items.into_iter().map(remote_to_ingest).collect();
                            let snap_ref = snapshot_id.as_deref().or(meta.snapshot_id.as_deref());
                            store.ingest_playlist_view(
                                &meta.id,
                                snap_ref,
                                Coverage::Complete,
                                &observed_at,
                                &ingest,
                            )?;
                            store.record_track_artists(&links)?;
                            hydrated += 1;
                        }
                    }
                    if progress && (hydrated + restricted).is_multiple_of(25) {
                        eprintln!(
                            "spoticli sync: {} playlists fetched, {skipped} unchanged",
                            hydrated + restricted
                        );
                    }
                }

                if progress {
                    eprintln!("spoticli sync: fetching Liked Songs");
                }
                let wm_pair = watermark.as_ref().map(|(t, a)| (t.as_str(), a.as_str()));
                let liked = client.fetch_liked_tracks(wm_pair).await?;
                let liked_count = liked.items.len();
                let liked_links = artist_links(&liked.items);
                for item in liked.items {
                    let added = item.added_at.clone().unwrap_or_else(|| observed_at.clone());
                    let ing = remote_to_ingest(item);
                    store.upsert_liked(&ing, &added)?;
                }
                store.record_track_artists(&liked_links)?;

                Ok::<_, SpotiError>((hydrated, skipped, restricted, forgotten, liked_count))
            })??;

            let env = ResponseEnvelope {
                meta: simple_meta("sync.completed", started),
                data: serde_json::json!({
                    "user_id": my_user,
                    "playlists_hydrated": playlists_hydrated,
                    "playlists_unchanged_skipped": playlists_skipped,
                    "playlists_restricted": playlists_restricted,
                    "playlists_no_longer_followed": playlists_forgotten,
                    "liked_items_fetched": liked_synced,
                }),
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "enrich".to_owned(),
                    cmd: "spoticli enrich".to_owned(),
                    why: "add audio features and genre tags for audit, cluster and split"
                        .to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Enrich {
            skip_features,
            skip_genres,
        } => {
            let mut store = open_store(cli)?;
            let progress = std::io::IsTerminal::is_terminal(&std::io::stderr());
            let mut features_looked_up = 0usize;
            let mut features_found = 0usize;
            let mut artists_fetched = 0usize;
            let mut track_tag_updates = 0usize;
            let mut stopped: Option<SpotiError> = None;

            if !*skip_features {
                let pending = store.pending_feature_lookups()?;
                let recco = ReccoBeatsClient::new(
                    std::env::var("RECCOBEATS_BASE_URL")
                        .unwrap_or_else(|_| RECCOBEATS_BASE_URL.to_owned()),
                )?;
                let batches = pending.len().div_ceil(RECCOBEATS_BATCH_LIMIT);
                let outcome = block_on_async(async {
                    for (idx, chunk) in pending.chunks(RECCOBEATS_BATCH_LIMIT).enumerate() {
                        let found = recco.fetch_audio_features_batch(chunk).await?;
                        store.record_feature_batch(chunk, &found, &utc_now_iso())?;
                        features_looked_up += chunk.len();
                        features_found += found.len();
                        if progress && (idx + 1).is_multiple_of(10) {
                            eprintln!(
                                "spoticli enrich: audio features batch {}/{batches}",
                                idx + 1
                            );
                        }
                    }
                    Ok::<_, SpotiError>(())
                })?;
                stopped = outcome.err();
            }

            if stopped.is_none() && !*skip_genres {
                let pending = store.pending_artist_lookups()?;
                if !pending.is_empty() {
                    let session = live_session(cli)?;
                    let outcome = block_on_async(async {
                        for (idx, artist_id) in pending.iter().enumerate() {
                            let (name, genres) = match session.client.get_artist(artist_id).await {
                                Ok(info) => (info.name, info.genres),
                                // Unknown to the catalog: record it so reruns skip it.
                                Err(err) if err.code == ErrorCode::ENotFound => {
                                    (String::new(), Vec::new())
                                }
                                Err(err) => return Err(err),
                            };
                            track_tag_updates += store.record_artist_genres(
                                artist_id,
                                &name,
                                &genres,
                                &utc_now_iso(),
                            )?;
                            artists_fetched += 1;
                            if progress && (idx + 1).is_multiple_of(50) {
                                eprintln!("spoticli enrich: artists {}/{}", idx + 1, pending.len());
                            }
                        }
                        Ok::<_, SpotiError>(())
                    })?;
                    stopped = outcome.err();
                }
            }

            let remaining_features = if *skip_features {
                None
            } else {
                Some(store.pending_feature_lookups()?.len())
            };
            let remaining_artists = if *skip_genres {
                None
            } else {
                Some(store.pending_artist_lookups()?.len())
            };
            if let Some(err) = stopped {
                let mut resumable = SpotiError::new(
                    err.code,
                    format!(
                        "{} (progress saved: {features_found} tracks with features, {artists_fetched} artists fetched; rerun to resume)",
                        err.message
                    ),
                )
                .with_fix("spoticli enrich");
                if let Some(wait) = err.retry_after_s {
                    resumable = resumable.with_retry_after(wait);
                }
                return Err(resumable);
            }
            let summary = store.triage()?;
            let env = ResponseEnvelope {
                meta: simple_meta("enrich.completed", started),
                data: serde_json::json!({
                    "features_looked_up": features_looked_up,
                    "features_found": features_found,
                    "artists_fetched": artists_fetched,
                    "track_tag_updates": track_tag_updates,
                    "tracks_total": summary.tracks_total,
                    "tracks_with_audio_features": summary.enriched_tracks,
                    "tracks_with_tags": summary.tagged_tracks,
                    "remaining_feature_lookups": remaining_features,
                    "remaining_artist_lookups": remaining_artists,
                }),
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "audit".to_owned(),
                    cmd: "spoticli audit potpourri".to_owned(),
                    why: "rank mixed playlists to break up".to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::History { sub } => match sub {
            HistoryCmd::Import { files } => {
                let store = open_store(cli)?;
                let mut tracks_updated = 0usize;
                for path in files {
                    let raw = std::fs::read_to_string(path).map_err(|err| {
                        SpotiError::new(
                            ErrorCode::EBadArg,
                            format!("failed reading history file `{}`: {err}", path.display()),
                        )
                    })?;
                    for stat in parse_streaming_history_json(&raw)? {
                        store.set_track_history(
                            &stat.track_id,
                            stat.plays,
                            Some(stat.skip_rate),
                        )?;
                        tracks_updated += 1;
                    }
                }
                let env = ResponseEnvelope {
                    meta: simple_meta("history.imported", started),
                    data: serde_json::json!({
                        "files_processed": files.len(),
                        "track_stats_applied": tracks_updated,
                    }),
                    warnings: warnings.to_vec(),
                    next_steps: Vec::new(),
                };
                render_value(&env, format)
            }
        },
        Command::Export { dir } => {
            let store = open_store(cli)?;
            std::fs::create_dir_all(dir).map_err(|err| {
                SpotiError::new(
                    ErrorCode::EInternal,
                    format!("failed creating export directory: {err}"),
                )
            })?;
            let mut exported = 0usize;
            for pl in store.list_playlists()? {
                if pl.coverage != Coverage::Complete {
                    continue;
                }
                let rows = store.load_playlist_occurrences(&pl)?;
                let payload = serde_json::json!({
                    "playlist": pl,
                    "items": rows,
                });
                let toon_str = render_value(&payload, OutputFormat::Toon)?;
                let file_path = dir.join(format!("{}.toon", pl.id));
                std::fs::write(&file_path, format!("{toon_str}\n")).map_err(|err| {
                    SpotiError::new(
                        ErrorCode::EInternal,
                        format!("failed writing `{}`: {err}", file_path.display()),
                    )
                })?;
                exported += 1;
            }
            let env = ResponseEnvelope {
                meta: simple_meta("export.completed", started),
                data: serde_json::json!({
                    "playlists_exported": exported,
                }),
                warnings: warnings.to_vec(),
                next_steps: Vec::new(),
            };
            render_value(&env, format)
        }
        Command::Triage => {
            let store = open_store(cli)?;
            let summary = store.triage()?;
            let next_cmd = if summary.playlists_total == 0 {
                "spoticli sync"
            } else {
                "spoticli audit potpourri"
            };
            let env = ResponseEnvelope {
                meta: simple_meta("triage", started),
                data: summary,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "next".to_owned(),
                    cmd: next_cmd.to_owned(),
                    why: "recommended next workflow step".to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Ls { tree, where_expr } => {
            let store = open_store(cli)?;
            let mut lists = store.list_playlists()?;
            if let Some(q) = where_expr {
                let needle = q.to_ascii_lowercase();
                lists.retain(|p| p.name.to_ascii_lowercase().contains(&needle));
            }
            if *tree {
                let grouped = group_virtual_folders(&lists);
                let env = ResponseEnvelope {
                    meta: simple_meta("ls.tree", started),
                    data: grouped,
                    warnings: warnings.to_vec(),
                    next_steps: Vec::new(),
                };
                render_value(&env, format)
            } else {
                let count = lists.len();
                let env = ResponseEnvelope {
                    meta: EnvelopeMeta {
                        v: 1,
                        kind: "playlists".to_owned(),
                        took_ms: started.elapsed().as_millis() as u64,
                        view: None,
                        set: None,
                        coverage: None,
                        selected: Some(count),
                        shown: Some(count),
                        next_cursor: None,
                    },
                    data: lists,
                    warnings: warnings.to_vec(),
                    next_steps: Vec::new(),
                };
                render_value(&env, format)
            }
        }
        Command::Show { target } => {
            let store = open_store(cli)?;
            let prof = store.playlist_profile(target)?;
            let short = prof.short_ref.clone();
            let env = ResponseEnvelope {
                meta: simple_meta("playlist.profile", started),
                data: prof,
                warnings: warnings.to_vec(),
                next_steps: vec![
                    NextStep {
                        action: "preview_items".to_owned(),
                        cmd: format!("spoticli items {short} --limit 10"),
                        why: "inspect sample occurrences".to_owned(),
                    },
                    NextStep {
                        action: "cluster".to_owned(),
                        cmd: format!("spoticli cluster {short}"),
                        why: "partition playlist into ~60-token cluster cards".to_owned(),
                    },
                ],
            };
            render_value(&env, format)
        }
        Command::Items {
            source,
            where_expr,
            limit,
            offset,
            all,
            save_as,
        } => {
            let store = open_store(cli)?;
            let disp_limit = if *all { None } else { Some(*limit) };
            let slice = store.select_occurrences(&SelectRequest {
                source,
                where_expr: where_expr.as_deref(),
                take_membership: None,
                display_limit: disp_limit,
                after_offset: *offset,
                save_as: save_as.as_deref(),
                created_at: &utc_now_iso(),
            })?;
            let mut next_steps = Vec::new();
            if let Some(cur) = &slice.next_cursor {
                let next_off = cur.strip_prefix("off_").unwrap_or("50");
                next_steps.push(NextStep {
                    action: "next_page".to_owned(),
                    cmd: format!("spoticli items {source} --offset {next_off} --limit {limit}"),
                    why: format!("view rows beyond {next_off} of {}", slice.selected_count),
                });
            }
            let env = ResponseEnvelope {
                meta: EnvelopeMeta {
                    v: 1,
                    kind: "items".to_owned(),
                    took_ms: started.elapsed().as_millis() as u64,
                    view: slice.view_label,
                    set: slice.set_handle,
                    coverage: Some(slice.coverage),
                    selected: Some(slice.selected_count),
                    shown: Some(slice.shown_rows.len()),
                    next_cursor: slice.next_cursor,
                },
                data: slice.shown_rows,
                warnings: warnings.to_vec(),
                next_steps,
            };
            render_value(&env, format)
        }
        Command::Select {
            source,
            where_expr,
            take,
            limit,
            save_as,
        } => {
            let store = open_store(cli)?;
            let slice = store.select_occurrences(&SelectRequest {
                source,
                where_expr: where_expr.as_deref(),
                take_membership: *take,
                display_limit: Some(*limit),
                after_offset: 0,
                save_as: save_as.as_deref(),
                created_at: &utc_now_iso(),
            })?;
            let env = ResponseEnvelope {
                meta: EnvelopeMeta {
                    v: 1,
                    kind: "selection".to_owned(),
                    took_ms: started.elapsed().as_millis() as u64,
                    view: slice.view_label,
                    set: slice.set_handle,
                    coverage: Some(slice.coverage),
                    selected: Some(slice.selected_count),
                    shown: Some(slice.shown_rows.len()),
                    next_cursor: slice.next_cursor,
                },
                data: slice.shown_rows,
                warnings: warnings.to_vec(),
                next_steps: Vec::new(),
            };
            render_value(&env, format)
        }
        Command::Find { query, mode, limit } => {
            let store = open_store(cli)?;
            let parsed_mode = SearchMode::parse_str(mode)?;
            let hits = hybrid_search(&store, query, parsed_mode, *limit)?;
            let env = ResponseEnvelope {
                meta: EnvelopeMeta {
                    v: 1,
                    kind: "search.hits".to_owned(),
                    took_ms: started.elapsed().as_millis() as u64,
                    view: None,
                    set: None,
                    coverage: None,
                    selected: Some(hits.len()),
                    shown: Some(hits.len()),
                    next_cursor: None,
                },
                data: hits,
                warnings: warnings.to_vec(),
                next_steps: Vec::new(),
            };
            render_value(&env, format)
        }
        Command::Pack {
            query,
            mode,
            max_tokens,
        } => {
            let store = open_store(cli)?;
            let parsed_mode = SearchMode::parse_str(mode)?;
            let pack = build_pack(&store, query, parsed_mode, *max_tokens)?;
            let env = ResponseEnvelope {
                meta: simple_meta("search.pack", started),
                data: pack,
                warnings: warnings.to_vec(),
                next_steps: Vec::new(),
            };
            render_value(&env, format)
        }
        Command::Audit {
            kind,
            stale_before,
            min_items,
        } => {
            let store = open_store(cli)?;
            match kind.trim().to_ascii_lowercase().as_str() {
                "dead" => {
                    let rows = audit_dead_playlists(&store, stale_before)?;
                    let env = ResponseEnvelope {
                        meta: simple_meta("audit.dead", started),
                        data: rows,
                        warnings: warnings.to_vec(),
                        next_steps: Vec::new(),
                    };
                    render_value(&env, format)
                }
                "potpourri" => {
                    let rows = audit_potpourri_playlists(&store, *min_items)?;
                    let env = ResponseEnvelope {
                        meta: simple_meta("audit.potpourri", started),
                        data: rows,
                        warnings: warnings.to_vec(),
                        next_steps: Vec::new(),
                    };
                    render_value(&env, format)
                }
                other => Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    format!("unknown audit kind `{other}` (expected dead|potpourri)"),
                )),
            }
        }
        Command::Cluster {
            source,
            k,
            seeds,
            ask_boundary,
        } => {
            let store = open_store(cli)?;
            let (_, _, rows) = store.load_source_occurrences(source)?;
            ensure_enriched(source, &rows)?;
            let seed_data = load_seed_playlists(&store, seeds.as_deref())?;
            let run = cluster_occurrences(1, source, &rows, *k, &seed_data);
            let boundary_prompts = ask_boundary.map(|lim| boundary_candidates(&run, &rows, lim));
            let env = ResponseEnvelope {
                meta: simple_meta("cluster.cards", started),
                data: serde_json::json!({
                    "run": format!("c:{}", run.run_id),
                    "source": run.source,
                    "input_occurrences": run.input_occurrences,
                    "assigned_occurrences": run.assigned_occurrences,
                    "held_occurrences": run.held_occurrences,
                    "boundary_count": run.boundary_occurrences.len(),
                    "boundary_prompts": boundary_prompts,
                    "clusters": run.clusters,
                }),
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "compile_split".to_owned(),
                    cmd: format!("spoticli split {source}"),
                    why: "compile a verified Audition-Before-Retirement split plan".to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Split {
            source,
            k,
            seeds,
            prefix,
        } => {
            let mut store = open_store(cli)?;
            let (_, _, rows) = store.load_source_occurrences(source)?;
            ensure_enriched(source, &rows)?;
            let seed_data = load_seed_playlists(&store, seeds.as_deref())?;
            let run = cluster_occurrences(1, source, &rows, *k, &seed_data);
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_split_plan(plan_id, &run, &rows, prefix))
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data: plan,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "apply".to_owned(),
                    cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                    why: "execute verified split plan (keeps source intact for audition)"
                        .to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Dedupe {
            playlist,
            by,
            keep,
            orphans,
        } => {
            let mut store = open_store(cli)?;
            let pl = store.resolve_playlist(playlist)?;
            let all_occs = store.load_playlist_occurrences(&pl)?;
            let dedupe_by = DedupeBy::parse_str(by)?;
            let keep_pol = KeepOccurrence::parse_str(keep)?;
            let orphan_pol = OrphanPolicy::parse_str(orphans)?;
            let isrc_map = store.isrc_by_uri_map()?;
            let removals = plan_dedupe_removals(&all_occs, &isrc_map, dedupe_by, keep_pol);
            let remove_set: HashSet<String> = removals.into_iter().collect();
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_remove_occurrences_plan(
                    plan_id,
                    &pl,
                    &all_occs,
                    &remove_set,
                    orphan_pol,
                )?)
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data: plan,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "apply".to_owned(),
                    cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                    why: "apply occurrence-safe deduplication plan".to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Rm {
            occurrences,
            from,
            orphans,
        } => {
            let mut store = open_store(cli)?;
            let pl = store.resolve_playlist(from)?;
            let all_occs = store.load_playlist_occurrences(&pl)?;
            let remove_set: HashSet<String> = occurrences.iter().cloned().collect();
            let policy = OrphanPolicy::parse_str(orphans)?;
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_remove_occurrences_plan(
                    plan_id,
                    &pl,
                    &all_occs,
                    &remove_set,
                    policy,
                )?)
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data: plan,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "apply".to_owned(),
                    cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                    why: "apply occurrence-safe removal plan".to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Sort { playlist, by } => {
            let mut store = open_store(cli)?;
            let pl = store.resolve_playlist(playlist)?;
            let current = store.load_playlist_occurrences(&pl)?;
            let by_lower = by.trim().to_ascii_lowercase();
            if matches!(by_lower.as_str(), "bpm" | "tempo" | "arc" | "energy")
                && !current.is_empty()
                && current
                    .iter()
                    .all(|r| r.bpm.is_none() && r.energy.is_none())
            {
                return Err(SpotiError::new(
                    ErrorCode::ENotEnriched,
                    format!("`{playlist}` has no audio features, so `--by {by}` cannot order it"),
                )
                .with_fix("spoticli enrich"));
            }
            let desired = sort_occurrence_ids(&current, by)?;
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_lis_sort_plan(plan_id, &pl, &current, &desired)?)
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data: plan,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "apply".to_owned(),
                    cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                    why: "execute minimal LIS range-move reorder preserving added_at".to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Unfollow { playlists, orphans } => {
            let mut store = open_store(cli)?;
            let policy = OrphanPolicy::parse_str(orphans)?;
            let mut targets = Vec::with_capacity(playlists.len());
            for raw in playlists {
                let pl = store.resolve_playlist(raw)?;
                if pl.coverage == Coverage::Unobserved {
                    return Err(SpotiError::new(
                        ErrorCode::EStale,
                        format!(
                            "`{}` ({}) was never fully mirrored, so its tracks cannot be checked",
                            pl.short_ref, pl.name
                        ),
                    )
                    .with_fix("spoticli sync"));
                }
                let occs = store.load_playlist_occurrences(&pl)?;
                targets.push((pl, occs));
            }
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_unfollow_plan(plan_id, &targets, policy)?)
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data: plan,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "apply".to_owned(),
                    cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                    why: "unfollow the playlists (`spoticli run undo <run>` re-follows them)"
                        .to_owned(),
                }],
            };
            render_value(&env, format)
        }
        Command::Plan { sub } => {
            let mut store = open_store(cli)?;
            match sub {
                PlanCmd::Ls => {
                    let rows: Vec<_> = store
                        .list_plans()?
                        .into_iter()
                        .map(|(id, digest, risk, created_at)| {
                            serde_json::json!({
                                "plan_id": id,
                                "digest": digest,
                                "risk": risk,
                                "created_at": created_at,
                            })
                        })
                        .collect();
                    let env = ResponseEnvelope {
                        meta: simple_meta("plan.list", started),
                        data: rows,
                        warnings: warnings.to_vec(),
                        next_steps: Vec::new(),
                    };
                    render_value(&env, format)
                }
                PlanCmd::Show { plan_id } => {
                    let (_, json_str) = store.load_plan_json(plan_id)?;
                    let plan: CompiledPlan = serde_json::from_str(&json_str).map_err(|err| {
                        SpotiError::new(ErrorCode::EInternal, format!("corrupt plan json: {err}"))
                    })?;
                    let env = ResponseEnvelope {
                        meta: simple_meta("plan.show", started),
                        data: plan,
                        warnings: warnings.to_vec(),
                        next_steps: Vec::new(),
                    };
                    render_value(&env, format)
                }
                PlanCmd::Check { plan_id, expect } => {
                    let (_, json_str) = store.load_plan_json(plan_id)?;
                    let plan: CompiledPlan = serde_json::from_str(&json_str).map_err(|err| {
                        SpotiError::new(ErrorCode::EInternal, format!("corrupt plan json: {err}"))
                    })?;
                    if let Some(exp) = expect {
                        verify_expected_digest(&plan, exp)?;
                    }
                    let env = ResponseEnvelope {
                        meta: simple_meta("plan.check", started),
                        data: serde_json::json!({
                            "plan_id": plan.plan_id,
                            "digest": plan.digest,
                            "verified": true,
                            "accounting": plan.accounting,
                        }),
                        warnings: warnings.to_vec(),
                        next_steps: Vec::new(),
                    };
                    render_value(&env, format)
                }
                PlanCmd::Apply { plan_id, expect } => {
                    let (_, json_str) = store.load_plan_json(plan_id)?;
                    let plan: CompiledPlan = serde_json::from_str(&json_str).map_err(|err| {
                        SpotiError::new(ErrorCode::EInternal, format!("corrupt plan json: {err}"))
                    })?;
                    verify_expected_digest(&plan, expect)?;

                    let mut port = SpotifyRemotePort::new(live_session(cli)?);
                    let run_id = next_run_id(&store)?;
                    let mut run = RunRecord::new(run_id.clone(), &plan);

                    let exec_res =
                        block_on_async(execute_or_resume_plan(&mut run, &plan, &mut port))?;
                    persist_run(&store, &run)?;
                    forget_unfollowed(&mut store, &plan, &run)?;

                    if let Err(err) = exec_res {
                        return Err(err.with_fix(format!("spoticli run resume {run_id}")));
                    }

                    let env = ResponseEnvelope {
                        meta: simple_meta("plan.applied", started),
                        data: run,
                        warnings: warnings.to_vec(),
                        next_steps: vec![NextStep {
                            action: "undo_plan".to_owned(),
                            cmd: format!("spoticli run undo {run_id}"),
                            why: "compile compensating undo plan if needed".to_owned(),
                        }],
                    };
                    render_value(&env, format)
                }
            }
        }
        Command::Run { sub } => {
            let mut store = open_store(cli)?;
            match sub {
                RunCmd::Ls => {
                    let rows: Vec<_> = store
                        .list_runs()?
                        .into_iter()
                        .map(|(run_id, plan_id, status, updated_at)| {
                            serde_json::json!({
                                "run_id": run_id,
                                "plan_id": plan_id,
                                "status": status,
                                "updated_at": updated_at,
                            })
                        })
                        .collect();
                    let env = ResponseEnvelope {
                        meta: simple_meta("run.list", started),
                        data: rows,
                        warnings: warnings.to_vec(),
                        next_steps: Vec::new(),
                    };
                    render_value(&env, format)
                }
                RunCmd::Show { run_id } => {
                    let (_, _, json_str) = store.load_run_json(run_id)?;
                    let run: RunRecord = serde_json::from_str(&json_str).map_err(|err| {
                        SpotiError::new(ErrorCode::EInternal, format!("corrupt run json: {err}"))
                    })?;
                    let env = ResponseEnvelope {
                        meta: simple_meta("run.show", started),
                        data: run,
                        warnings: warnings.to_vec(),
                        next_steps: Vec::new(),
                    };
                    render_value(&env, format)
                }
                RunCmd::Resume { run_id } => {
                    let (plan_id, _, run_json) = store.load_run_json(run_id)?;
                    let mut run: RunRecord = serde_json::from_str(&run_json).map_err(|err| {
                        SpotiError::new(ErrorCode::EInternal, format!("corrupt run json: {err}"))
                    })?;
                    let (_, plan_json) = store.load_plan_json(&plan_id)?;
                    let plan: CompiledPlan = serde_json::from_str(&plan_json).map_err(|err| {
                        SpotiError::new(ErrorCode::EInternal, format!("corrupt plan json: {err}"))
                    })?;

                    let mut port = SpotifyRemotePort::new(live_session(cli)?);

                    let exec_res =
                        block_on_async(execute_or_resume_plan(&mut run, &plan, &mut port))?;
                    persist_run(&store, &run)?;
                    forget_unfollowed(&mut store, &plan, &run)?;
                    if let Err(err) = exec_res {
                        return Err(err.with_fix(format!("spoticli run resume {run_id}")));
                    }

                    let env = ResponseEnvelope {
                        meta: simple_meta("run.resumed", started),
                        data: run,
                        warnings: warnings.to_vec(),
                        next_steps: Vec::new(),
                    };
                    render_value(&env, format)
                }
                RunCmd::Undo { run_id } => {
                    let (plan_id, _, run_json) = store.load_run_json(run_id)?;
                    let run: RunRecord = serde_json::from_str(&run_json).map_err(|err| {
                        SpotiError::new(ErrorCode::EInternal, format!("corrupt run json: {err}"))
                    })?;
                    let (_, plan_json) = store.load_plan_json(&plan_id)?;
                    let orig_plan: CompiledPlan =
                        serde_json::from_str(&plan_json).map_err(|err| {
                            SpotiError::new(
                                ErrorCode::EInternal,
                                format!("corrupt plan json: {err}"),
                            )
                        })?;

                    let undo_plan = store.compile_and_save_plan(&utc_now_iso(), |undo_id| {
                        encode_compiled_plan(compile_undo_plan(undo_id, &run, &orig_plan)?)
                    })?;
                    let undo_id = undo_plan.plan_id.clone();
                    let digest = undo_plan.digest.clone();

                    let env = ResponseEnvelope {
                        meta: simple_meta("plan.undo_compiled", started),
                        data: undo_plan,
                        warnings: warnings.to_vec(),
                        next_steps: vec![NextStep {
                            action: "apply_undo".to_owned(),
                            cmd: format!("spoticli plan apply {undo_id} --expect {digest}"),
                            why: "execute compensating undo plan".to_owned(),
                        }],
                    };
                    render_value(&env, format)
                }
            }
        }
    }
}

fn simple_meta(kind: &str, started: Instant) -> EnvelopeMeta {
    EnvelopeMeta {
        v: 1,
        kind: kind.to_owned(),
        took_ms: started.elapsed().as_millis() as u64,
        view: None,
        set: None,
        coverage: None,
        selected: None,
        shown: None,
        next_cursor: None,
    }
}

fn group_virtual_folders<'a>(
    playlists: &'a [PlaylistRecord],
) -> BTreeMap<String, Vec<&'a PlaylistRecord>> {
    let mut tree: BTreeMap<String, Vec<&'a PlaylistRecord>> = BTreeMap::new();
    for pl in playlists {
        let folder = if let Some(rest) = pl.name.strip_prefix('[')
            && let Some((grp, _)) = rest.split_once(']')
        {
            grp.trim().to_owned()
        } else if let Some((grp, _)) = pl.name.split_once(" / ") {
            grp.trim().to_owned()
        } else {
            "(root)".to_owned()
        };
        tree.entry(folder).or_default().push(pl);
    }
    tree
}

fn load_seed_playlists(
    store: &Store,
    raw_seeds: Option<&str>,
) -> Result<Vec<(String, Vec<OccurrenceRow>)>> {
    let Some(csv) = raw_seeds else {
        return Ok(Vec::new());
    };
    let mut out = Vec::new();
    for token in csv.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        let pl = store.resolve_playlist(token)?;
        let rows = store.load_playlist_occurrences(&pl)?;
        out.push((pl.name, rows));
    }
    Ok(out)
}

fn next_run_id(store: &Store) -> Result<String> {
    store.allocate_id("r")
}

fn encode_compiled_plan(plan: CompiledPlan) -> Result<(String, String, String, CompiledPlan)> {
    let json = serde_json::to_string(&plan).map_err(|err| {
        SpotiError::new(ErrorCode::EInternal, format!("encode plan failed: {err}"))
    })?;
    Ok((plan.digest.clone(), plan.risk.clone(), json, plan))
}

fn persist_run(store: &Store, run: &RunRecord) -> Result<()> {
    let status_str = match run.status {
        RunStatus::Running => "running",
        RunStatus::Partial => "partial",
        RunStatus::Completed => "completed",
        RunStatus::Undone => "undone",
    };
    let json = serde_json::to_string(run).map_err(|err| {
        SpotiError::new(ErrorCode::EInternal, format!("encode run failed: {err}"))
    })?;
    store.save_run(&run.run_id, &run.plan_id, status_str, &json, &utc_now_iso())
}

fn sort_occurrence_ids(rows: &[OccurrenceRow], by: &str) -> Result<Vec<String>> {
    if by.trim().eq_ignore_ascii_case("arc") {
        return Ok(sequence_energy_arc(rows));
    }
    let mut indexed: Vec<&OccurrenceRow> = rows.iter().collect();
    match by.trim().to_ascii_lowercase().as_str() {
        "bpm" | "tempo" => indexed.sort_by(|a, b| {
            a.bpm
                .unwrap_or(999.0)
                .partial_cmp(&b.bpm.unwrap_or(999.0))
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| a.pos.cmp(&b.pos))
        }),
        "year" => indexed.sort_by_key(|r| (r.year.unwrap_or(9999), r.pos)),
        "title" => indexed.sort_by(|a, b| a.title.cmp(&b.title).then_with(|| a.pos.cmp(&b.pos))),
        "artist" => indexed.sort_by(|a, b| a.artist.cmp(&b.artist).then_with(|| a.pos.cmp(&b.pos))),
        "added" => indexed.sort_by(|a, b| {
            a.added_at
                .as_deref()
                .unwrap_or("")
                .cmp(b.added_at.as_deref().unwrap_or(""))
                .then_with(|| a.pos.cmp(&b.pos))
        }),
        other => {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("unknown sort key `{other}` (expected bpm|year|title|artist|added|arc)"),
            ));
        }
    }
    Ok(indexed.into_iter().map(|r| r.occ.clone()).collect())
}

fn format_error(err: &SpotiError, format: OutputFormat) -> CliOutput {
    let env = serde_json::json!({
        "error": err.to_envelope(),
    });
    let rendered = render_value(&env, format).unwrap_or_else(|_| format!("error: {}", err.message));
    CliOutput {
        stdout: String::new(),
        stderr: format!("{rendered}\n"),
        exit_code: err.code.exit_code(),
    }
}

pub fn seed_demo_store(path: &Path) -> Result<()> {
    let _ = parse_query("bpm:120..130")?;
    let _ = Store::open(path)?;
    Ok(())
}
