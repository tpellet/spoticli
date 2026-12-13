pub mod auth;
pub mod robot_docs;

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use clap::{CommandFactory, Parser, Subcommand};
use directories::ProjectDirs;
use spoticli_api::limits::{self, pages};
use spoticli_api::{
    ARTISTS_BATCH_LIMIT, DEFAULT_SCOPES, GENRE_PROBE_BATCH, LIBRARY_URIS_BATCH_LIMIT,
    PLAYLIST_ITEMS_READ_LIMIT, PLAYLIST_ITEMS_WRITE_LIMIT, PLAYLIST_MAX_ITEMS,
    PLAYLISTS_PAGE_LIMIT, QuotaBucket, QuotaGate, RECCOBEATS_BASE_URL, RECCOBEATS_BATCH_LIMIT,
    RateBlock, RateBlockHook, RateBlockKind, ReccoBeatsClient, RemoteItem,
    RemotePlaylistItemsOutcome, RemotePlaylistMeta, RequestBudget, RetryPolicy,
    SAVED_TRACKS_PAGE_LIMIT, SpotifyClient, TRACKS_BATCH_LIMIT, history_statistics,
    parse_history_events,
};
use spoticli_core::{
    CandidateMatch, Coverage, EnvelopeMeta, ErrorCode, NextStep, OccurrenceRow, OutputFormat,
    PlaylistRecord, RefKind, ResponseEnvelope, Result, SpotiError, parse_query, parse_ref,
    render_value,
};
use spoticli_graph::{
    ClusterRun, DedupeBy, KeepOccurrence, RangeMove, apply_cluster_overrides, audit_dead_playlists,
    audit_potpourri_playlists, boundary_candidates, cluster_occurrences, plan_dedupe_removals,
    sequence_energy_arc,
};
use spoticli_search::{SearchMode, build_pack, hybrid_search};
use spoticli_store::{ArtistCredits, CatalogTrack, IngestItem, SelectRequest, Store};
use spoticli_tx::{
    CompiledPlan, OrphanPolicy, PlanStep, RemotePort, RunRecord, RunStatus, StepState,
    compile_add_items_plan, compile_create_playlist_plan, compile_lis_sort_plan,
    compile_move_items_plan, compile_remove_occurrences_plan, compile_rename_playlist_plan,
    compile_split_plan, compile_undo_plan, compile_unfollow_plan, execute_or_resume_plan,
    verify_expected_digest,
};

const KNOWN_TOP_SUBCOMMANDS: &[&str] = &[
    "triage",
    "sync",
    "enrich",
    "ls",
    "show",
    "items",
    "select",
    "set",
    "find",
    "pack",
    "audit",
    "cluster",
    "split",
    "create",
    "add",
    "move",
    "rename",
    "dedupe",
    "rm",
    "sort",
    "unfollow",
    "unlike",
    "save-album",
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
    "sync",
    "enrich",
    "split",
    "dedupe",
    "dedup",
    "rm",
    "remove",
    "delete",
    "del",
    "sort",
    "plan",
    "run",
    "history",
    "export",
    "auth",
    "unfollow",
    "new",
    "create",
    "add",
    "copy",
    "cp",
    "append",
    "merge",
    "move",
    "mv",
    "rename",
    "edit",
    "replace",
    "set",
    "unlike",
    "save-album",
];

const ALL_ERROR_CODES: &[ErrorCode] = &[
    ErrorCode::EBadArg,
    ErrorCode::EUnknownCmd,
    ErrorCode::ENotFound,
    ErrorCode::EAmbiguous,
    ErrorCode::EAuth,
    ErrorCode::EScope,
    ErrorCode::EPremiumRequired,
    ErrorCode::ERateLimited,
    ErrorCode::EQuota,
    ErrorCode::EStale,
    ErrorCode::ENotEnriched,
    ErrorCode::ESnapshotConflict,
    ErrorCode::EExpectMismatch,
    ErrorCode::EWouldOrphan,
    ErrorCode::ELocalUnrepresentable,
    ErrorCode::ERestrictedSource,
    ErrorCode::EOutcomeUnknown,
    ErrorCode::ERunPartial,
    ErrorCode::EVerifyFailed,
    ErrorCode::ENetwork,
    ErrorCode::EInternal,
];

const PLAN_COMPACT_THRESHOLD: usize = 200;
const PLAN_COMPACT_PREVIEW: usize = 20;

const SPOTIFY: &str = "Spotify";
const RECCOBEATS: &str = "ReccoBeats";
const SPOTIFY_BUDGET_ENV: &str = "SPOTICLI_SPOTIFY_BUDGET";
const RECCOBEATS_BUDGET_ENV: &str = "SPOTICLI_RECCOBEATS_BUDGET";
/// Overrides the rolling-24 h caps, such as `catalog=300,read=600,write=300,total=600`
/// (any subset).
const DAILY_CAPS_ENV: &str = "SPOTICLI_SPOTIFY_DAILY_CAPS";
/// Upstream name inside the quota ledger keys (`quota.spotify.<bucket>.<hour>`).
const QUOTA_UPSTREAM: &str = "spotify";
/// The ledger counts per clock hour, so a counter leaves the 24 h window as one block.
const QUOTA_HOUR_SECS: u64 = 3_600;
/// `mirror_meta` key set when a full probe batch of artists came back without genres.
const GENRES_UNAVAILABLE_KEY: &str = "genres_unavailable";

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
        /// Probe artist genres again after an earlier run recorded `genres_unavailable`
        #[arg(long)]
        recheck_genres: bool,
        /// Most Spotify artist lookups per rolling 24 h (one quota unit each); the daily
        /// catalog cap applies when it is lower
        #[arg(long, default_value_t = limits::SPOTIFY_DAILY_CAP_CATALOG)]
        artist_budget: u64,
    },
    /// List mirrored playlists (supports virtual folder tree, filter expressions, and pagination)
    Ls {
        /// Render virtual folder hierarchy from `[Group] Name`, `Group / Name`, or `Group · Name` prefixes
        #[arg(long)]
        tree: bool,
        /// Filter playlists (`owned:`, `collab:`, `public:`, `coverage:`, `owner:`, `name:`, `items:`, `-` negation, or text)
        #[arg(long = "where", allow_hyphen_values = true)]
        where_expr: Option<String>,
        /// Maximum playlists emitted on stdout
        #[arg(long)]
        limit: Option<usize>,
        /// Row offset for paged playlist listing
        #[arg(long, default_value_t = 0)]
        offset: usize,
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
        #[arg(long = "where", allow_hyphen_values = true)]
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
    /// Manage named local selections
    Set {
        #[command(subcommand)]
        sub: SetCmd,
    },
    /// Select occurrences with explicit separation of `--take` (membership) vs `--limit` (preview)
    Select {
        /// Source ref (`p:37i9`, `liked`, `s:name`)
        source: String,
        /// Unified query filter expression
        #[arg(long = "where", allow_hyphen_values = true)]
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
        #[arg(allow_hyphen_values = true)]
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
        #[arg(allow_hyphen_values = true)]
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
    /// Partition a potpourri playlist, set, or saved cluster run into ~60-token Cluster Cards + boundary items
    Cluster {
        /// Source playlist, `liked`, `s:<name>`, or saved cluster run `c:<run>` / `c:<run>.<group>`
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
        /// Override occurrence cluster assignment (`<occ>=<group>`, e.g. `v1/4=2`; repeatable)
        #[arg(long = "assign")]
        assign: Vec<String>,
        /// Override cluster group label (`<group>=<name>`, e.g. `1=French House`; repeatable)
        #[arg(long = "label")]
        label: Vec<String>,
    },
    /// Compile a two-phase Audition-Before-Retirement split Plan (`source_removals = 0`)
    Split {
        /// Source playlist, `liked`, `s:<name>`, or saved cluster run `c:<run>`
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
        /// Emit full step URI/move arrays without compact truncation
        #[arg(long)]
        full: bool,
    },
    /// Compile a Plan to create a new playlist, optionally populated from a source ref
    Create {
        /// Name for the newly created playlist
        name: String,
        /// Optional source ref (`p:37i9`, `liked`, `s:<name>`, `c:<run>.<group>`)
        #[arg(long)]
        from: Option<String>,
        /// Optional description for the new playlist
        #[arg(long)]
        description: Option<String>,
        /// Create as a public playlist (default: private)
        #[arg(long)]
        public: bool,
        /// Emit full step URI arrays without compact truncation
        #[arg(long)]
        full: bool,
    },
    /// Compile an additive Plan to append tracks/episodes from a source into an existing playlist
    Add {
        /// Source ref (`p:37i9`, `liked`, `s:<name>`, `c:<run>.<group>`)
        source: String,
        /// Destination playlist ref
        #[arg(long)]
        to: String,
        /// Emit full step URI arrays without compact truncation
        #[arg(long)]
        full: bool,
    },
    /// Compile a zero-orphan Plan to move occurrences from one playlist to another
    Move {
        /// Occurrence IDs to move (`v1/2`, ...)
        #[arg(required = true)]
        occurrences: Vec<String>,
        /// Source playlist ref
        #[arg(long)]
        from: String,
        /// Destination playlist ref
        #[arg(long)]
        to: String,
        /// Emit full step URI arrays without compact truncation
        #[arg(long)]
        full: bool,
    },
    /// Compile a Plan to update a playlist's name, description, and/or public visibility
    Rename {
        /// Target playlist ref
        playlist: String,
        /// New playlist name
        name: Option<String>,
        /// New playlist description
        #[arg(long)]
        description: Option<String>,
        /// New public visibility (`true` or `false`)
        #[arg(long)]
        public: Option<bool>,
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
        /// Emit full step URI/item arrays without compact truncation
        #[arg(long)]
        full: bool,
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
        /// Emit full step URI/item arrays without compact truncation
        #[arg(long)]
        full: bool,
    },
    /// Compile a minimal Longest Increasing Subsequence (LIS) range-move sort Plan
    Sort {
        /// Target playlist ref
        playlist: String,
        /// Sort key: bpm|year|title|artist|added|arc
        #[arg(long, default_value = "bpm")]
        by: String,
        /// Emit full step move arrays without compact truncation
        #[arg(long)]
        full: bool,
    },
    /// Compile removal of liked tracks with an exact permanent home
    Unlike {
        /// Selection, playlist or `liked`
        source: String,
        /// Also include unplayable tracks with verified homes
        #[arg(long)]
        allow_unplayable: bool,
    },
    /// Compile a verified save of Spotify album URIs
    SaveAlbum {
        #[arg(required = true)]
        uris: Vec<String>,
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
        /// Emit full step URI arrays without compact truncation
        #[arg(long)]
        full: bool,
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
    /// Import Spotify Extended Streaming History and Account data JSON files together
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
    /// Show compiled steps and conservation accounting for a plan
    Show {
        plan_id: String,
        /// Emit full step URI/move/item arrays without compact truncation
        #[arg(long)]
        full: bool,
    },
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
pub enum SetCmd {
    /// Import ordered track URIs, fetching missing metadata from the catalog by default
    Import {
        file: PathBuf,
        #[arg(long)]
        save_as: String,
        #[arg(long)]
        provenance: Option<String>,
        /// Keep known unplayable tracks in their original positions for archiving
        #[arg(long)]
        keep_unplayable: bool,
        /// Use only mirrored tracks and report unknown URIs as absent without network access
        #[arg(long)]
        offline: bool,
    },
}

#[derive(Debug, Subcommand)]
pub enum HistoryCmd {
    /// Merge Extended Streaming History and Account Data JSON files in a single import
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
        Err(err) => return format_error(&err, fmt_hint, &[]),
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
            let sp_err = if let Some(cmd) = detect_top_subcommand(&normalized) {
                SpotiError::new(ErrorCode::EBadArg, clap_err.to_string().trim().to_owned())
                    .with_fix(format!("spoticli {cmd} --help"))
                    .with_examples(examples_for_command(cmd))
            } else {
                SpotiError::new(ErrorCode::EBadArg, clap_err.to_string().trim().to_owned())
                    .with_fix("spoticli robot-docs commands")
                    .with_examples(vec![
                        "spoticli triage".to_owned(),
                        "spoticli select p:37i9 --where \"bpm:120..132\" --save-as s:house"
                            .to_owned(),
                    ])
            };
            return format_error(&sp_err, fmt_hint, &warnings);
        }
    };

    let format = match resolve_cli_format(&cli) {
        Ok(f) => f,
        Err(err) => return format_error(&err, fmt_hint, &warnings),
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
        Err(err) => format_error(&err, format, &warnings),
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

fn canonical_top_alias(tok: &str) -> Option<&'static str> {
    match tok {
        "status" | "state" => Some("triage"),
        "list" | "playlists" => Some("ls"),
        "profile" => Some("show"),
        "tracks" => Some("items"),
        "search" => Some("find"),
        "dedup" => Some("dedupe"),
        "remove" | "delete" | "del" => Some("rm"),
        "docs" => Some("robot-docs"),
        "new" => Some("create"),
        "copy" | "cp" | "append" | "merge" => Some("add"),
        "mv" => Some("move"),
        "edit" => Some("rename"),
        _ => None,
    }
}

fn detect_top_subcommand(args: &[String]) -> Option<&'static str> {
    let mut i = 1usize;
    while i < args.len() {
        let tok = &args[i];
        if tok == "--" {
            break;
        }
        if matches!(
            tok.as_str(),
            "--db" | "--robot-format" | "--format" | "--auth-file"
        ) {
            i += 2;
            continue;
        }
        if tok.starts_with('-') {
            i += 1;
            continue;
        }
        return KNOWN_TOP_SUBCOMMANDS
            .iter()
            .copied()
            .find(|&c| c == tok.as_str());
    }
    None
}

fn examples_for_command(cmd: &str) -> Vec<String> {
    match cmd {
        "triage" => vec!["spoticli triage".to_owned()],
        "sync" => vec![
            "spoticli sync".to_owned(),
            "spoticli sync --full".to_owned(),
        ],
        "enrich" => vec![
            "spoticli enrich".to_owned(),
            "spoticli enrich --skip-genres".to_owned(),
            "spoticli enrich --recheck-genres --artist-budget 100".to_owned(),
        ],
        "ls" => vec![
            "spoticli ls".to_owned(),
            "spoticli ls --tree".to_owned(),
            "spoticli ls --where \"owned:true items:>20\" --limit 25".to_owned(),
        ],
        "show" => vec![
            "spoticli show p:37i9".to_owned(),
            "spoticli show \"Road Trip\"".to_owned(),
        ],
        "items" => vec![
            "spoticli items p:37i9 --limit 20".to_owned(),
            "spoticli items liked --where \"bpm:120..130\" --save-as s:house".to_owned(),
        ],
        "select" => vec![
            "spoticli select p:37i9 --where \"bpm:120..132\" --save-as s:house".to_owned(),
            "spoticli select liked --where \"tag:jazz\" --take 50 --save-as s:jazz50".to_owned(),
        ],
        "set" => vec![
            "spoticli set import discoveries.txt --save-as s:discoveries".to_owned(),
            "spoticli set import archive.txt --save-as s:archive --offline --keep-unplayable"
                .to_owned(),
        ],
        "find" => vec![
            "spoticli find \"french house\"".to_owned(),
            "spoticli find \"bpm:120..130 club\" --mode hybrid --limit 25".to_owned(),
        ],
        "pack" => vec!["spoticli pack \"late night trip-hop\" --max-tokens 1200".to_owned()],
        "audit" => vec![
            "spoticli audit dead".to_owned(),
            "spoticli audit potpourri --min-items 20".to_owned(),
        ],
        "cluster" => vec![
            "spoticli cluster p:37i9 --k 4 --ask-boundary 10".to_owned(),
            "spoticli cluster c:1 --assign v1/4=2 --label \"1=French House\"".to_owned(),
        ],
        "split" => vec![
            "spoticli split p:37i9 --k 3 --prefix \"[Split]\"".to_owned(),
            "spoticli split c:1 --prefix \"[Club]\"".to_owned(),
        ],
        "create" => vec![
            "spoticli create \"Late Night\" --from s:house".to_owned(),
            "spoticli create \"French House\" --from c:1.1 --description \"Split cluster\""
                .to_owned(),
        ],
        "add" => vec![
            "spoticli add s:house --to p:37i9".to_owned(),
            "spoticli add c:1.2 --to \"Club Mix\"".to_owned(),
        ],
        "move" => vec!["spoticli move v1/2 v1/5 --from p:37i9 --to p:9xQa".to_owned()],
        "rename" => vec![
            "spoticli rename p:37i9 \"New Name\"".to_owned(),
            "spoticli rename p:37i9 --description \"Curated club tracks\" --public false"
                .to_owned(),
        ],
        "dedupe" => vec![
            "spoticli dedupe p:37i9 --by uri --keep first".to_owned(),
            "spoticli dedupe p:37i9 --by isrc --keep oldest --orphans liked".to_owned(),
        ],
        "rm" => vec![
            "spoticli rm v1/2 --from p:37i9".to_owned(),
            "spoticli rm v1/3 --from p:37i9 --orphans liked".to_owned(),
        ],
        "sort" => vec![
            "spoticli sort p:37i9 --by bpm".to_owned(),
            "spoticli sort p:37i9 --by arc".to_owned(),
        ],
        "unfollow" => vec![
            "spoticli unfollow p:9xQa".to_owned(),
            "spoticli unfollow p:9xQa p:5Kz2 --orphans liked".to_owned(),
        ],
        "plan" => vec![
            "spoticli plan ls".to_owned(),
            "spoticli plan show p_0001".to_owned(),
            "spoticli plan apply p_0001 --expect b3_0123456789abcdef".to_owned(),
        ],
        "run" => vec![
            "spoticli run ls".to_owned(),
            "spoticli run show r_0001".to_owned(),
            "spoticli run resume r_0001".to_owned(),
            "spoticli run undo r_0001".to_owned(),
        ],
        "history" => vec!["spoticli history import Streaming_History_Audio_2025.json".to_owned()],
        "export" => vec!["spoticli export --dir ./spotify-backup".to_owned()],
        "auth" => vec![
            "spoticli auth status".to_owned(),
            "spoticli auth login --client-id <your-client-id>".to_owned(),
        ],
        "doctor" => vec!["spoticli doctor".to_owned()],
        "capabilities" => vec!["spoticli capabilities".to_owned()],
        "introspect" => vec![
            "spoticli introspect".to_owned(),
            "spoticli introspect sort".to_owned(),
        ],
        "robot-docs" => vec![
            "spoticli robot-docs guide".to_owned(),
            "spoticli robot-docs commands".to_owned(),
        ],
        _ => vec![
            "spoticli triage".to_owned(),
            "spoticli robot-docs commands".to_owned(),
        ],
    }
}

fn normalize_args(raw: &[String], strict: bool) -> Result<(Vec<String>, Vec<String>)> {
    let mut out = Vec::with_capacity(raw.len());
    let mut warnings = Vec::new();
    out.push(raw[0].clone());

    let mut i = 1usize;
    let mut active_top: Option<&'static str> = None;
    let mut nested_seen = false;
    let mut after_double_dash = false;

    while i < raw.len() {
        let tok = &raw[i];
        if after_double_dash {
            out.push(tok.clone());
            i += 1;
            continue;
        }
        if tok == "--" {
            after_double_dash = true;
            out.push(tok.clone());
            i += 1;
            continue;
        }
        if matches!(
            tok.as_str(),
            "--db" | "--robot-format" | "--format" | "--auth-file"
        ) && i + 1 < raw.len()
        {
            out.push(tok.clone());
            out.push(raw[i + 1].clone());
            i += 2;
            continue;
        }

        if active_top.is_none() && !tok.starts_with('-') {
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
                    "unfollow" => Some("unfollow"),
                    "create" | "new" => Some("create"),
                    "add" | "copy" | "append" | "merge" => Some("add"),
                    "move" | "mv" => Some("move"),
                    "rename" | "edit" => Some("rename"),
                    "split" => Some("split"),
                    "cluster" => Some("cluster"),
                    "rm" | "remove" | "delete" => Some("rm"),
                    _ => None,
                };
                if let Some(canon) = mapped {
                    warnings.push(format!(
                        "W_NORMALIZED: `{tok} {next_verb}` -> `{canon}` (use `spoticli {canon}` directly)"
                    ));
                    out.push(canon.to_owned());
                    active_top = Some(canon);
                    i += 2;
                    continue;
                }
            }

            if let Some(&canon) = KNOWN_TOP_SUBCOMMANDS.iter().find(|&&c| c == tok.as_str()) {
                out.push(tok.clone());
                active_top = Some(canon);
                i += 1;
                continue;
            }

            if !strict {
                if let Some(canon) = canonical_top_alias(tok) {
                    warnings.push(format!(
                        "W_NORMALIZED: `{tok}` -> `{canon}` (canonical command: `spoticli {canon}`)"
                    ));
                    out.push(canon.to_owned());
                    active_top = Some(canon);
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
                    active_top = Some(canon);
                    i += 1;
                    continue;
                }
            }

            let mut suggestions: Vec<(usize, &str)> = KNOWN_TOP_SUBCOMMANDS
                .iter()
                .map(|c| (strsim::damerau_levenshtein(tok, c), *c))
                .collect();
            suggestions.sort_by_key(|(d, _)| *d);
            let (best_dist, best) = suggestions[0];
            let err = SpotiError::new(ErrorCode::EUnknownCmd, format!("unknown command `{tok}`"));
            return Err(if best_dist <= 3 {
                err.with_fix(format!("spoticli {best}")).with_examples(vec![
                    format!("spoticli {best}"),
                    "spoticli robot-docs commands".to_owned(),
                ])
            } else {
                err.with_fix("spoticli robot-docs commands")
                    .with_examples(vec![
                        "spoticli triage".to_owned(),
                        "spoticli robot-docs commands".to_owned(),
                    ])
            });
        }

        if let Some(top) = active_top
            && !strict
        {
            if !nested_seen
                && !tok.starts_with('-')
                && matches!(top, "plan" | "run" | "auth" | "history")
            {
                nested_seen = true;
                let nested = match (top, tok.as_str()) {
                    ("plan" | "run", "list" | "lst") => Some("ls"),
                    ("plan" | "run", "inspect" | "view") => Some("show"),
                    ("plan", "verify") => Some("check"),
                    ("plan", "exec" | "execute" | "run") => Some("apply"),
                    ("run", "continue") => Some("resume"),
                    ("run", "revert" | "rollback") => Some("undo"),
                    ("auth", "whoami" | "info") => Some("status"),
                    ("auth", "signin") => Some("login"),
                    ("history", "load") => Some("import"),
                    _ => None,
                };
                if let Some(canon) = nested {
                    warnings.push(format!(
                        "W_NORMALIZED: `{top} {tok}` -> `{top} {canon}` (canonical command: `spoticli {top} {canon}`)"
                    ));
                    out.push(canon.to_owned());
                    i += 1;
                    continue;
                }
            }

            match (top, tok.as_str()) {
                ("audit", "--dead") => {
                    warnings.push(
                        "W_NORMALIZED: `audit --dead` -> `audit dead` (pass `dead` positionally)"
                            .to_owned(),
                    );
                    out.push("dead".to_owned());
                    i += 1;
                    continue;
                }
                ("audit", "--potpourri") => {
                    warnings.push(
                        "W_NORMALIZED: `audit --potpourri` -> `audit potpourri` (pass `potpourri` positionally)"
                            .to_owned(),
                    );
                    out.push("potpourri".to_owned());
                    i += 1;
                    continue;
                }
                ("sort", "--order") => {
                    warnings.push(
                        "W_NORMALIZED: `sort --order` -> `sort --by` (canonical flag: `--by`)"
                            .to_owned(),
                    );
                    out.push("--by".to_owned());
                    i += 1;
                    continue;
                }
                ("sort", s) if s.starts_with("--order=") => {
                    let val = &s["--order=".len()..];
                    warnings.push(
                        "W_NORMALIZED: `sort --order=...` -> `sort --by=...` (canonical flag: `--by`)"
                            .to_owned(),
                    );
                    out.push(format!("--by={val}"));
                    i += 1;
                    continue;
                }
                ("ls" | "items" | "select", "--filter") => {
                    warnings.push(format!(
                        "W_NORMALIZED: `{top} --filter` -> `{top} --where` (canonical flag: `--where`)"
                    ));
                    out.push("--where".to_owned());
                    i += 1;
                    continue;
                }
                ("ls" | "items" | "select", s) if s.starts_with("--filter=") => {
                    let val = &s["--filter=".len()..];
                    warnings.push(format!(
                        "W_NORMALIZED: `{top} --filter=...` -> `{top} --where=...` (canonical flag: `--where`)"
                    ));
                    out.push(format!("--where={val}"));
                    i += 1;
                    continue;
                }
                _ => {}
            }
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

fn db_path(cli: &Cli) -> PathBuf {
    cli.db.clone().unwrap_or_else(default_db_path)
}

fn open_store(cli: &Cli) -> Result<Store> {
    Store::open(&db_path(cli))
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

/// A recorded upstream block: `mirror_meta` key `rate_block.<upstream>`. It lives in the mirror
/// because every command that calls an upstream already opens it, `SQLite` makes the write
/// atomic across processes, and a run against another `--db` (tests) never reads or writes the
/// real one.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
struct StoredRateBlock {
    until_unix: u64,
    until: String,
    recorded_at: String,
    kind: String,
    retry_after_s: u64,
    context: String,
    requests_sent: u64,
}

fn rate_block_key(upstream: &str) -> String {
    format!("rate_block.{}", upstream.to_ascii_lowercase())
}

/// The recorded block on `upstream` that is still running, if any.
fn active_rate_block(store: &Store, upstream: &str) -> Result<Option<StoredRateBlock>> {
    let key = rate_block_key(upstream);
    let Some(raw) = store.get_meta(&key)? else {
        return Ok(None);
    };
    let block: StoredRateBlock = serde_json::from_str(&raw).map_err(|err| {
        SpotiError::new(
            ErrorCode::EInternal,
            format!("mirror_meta `{key}` is unreadable: {err}"),
        )
    })?;
    Ok((block.until_unix > auth::now_secs()).then_some(block))
}

/// Fails fast while a recorded block on `upstream` is running, so no request is sent.
fn ensure_not_blocked(store: &Store, upstream: &str) -> Result<()> {
    let Some(block) = active_rate_block(store, upstream)? else {
        return Ok(());
    };
    let code = if block.kind == RateBlockKind::QuotaExceeded.as_str() {
        ErrorCode::EQuota
    } else {
        ErrorCode::ERateLimited
    };
    Err(SpotiError::new(
        code,
        format!(
            "{upstream} blocked until {} ({} during `{}`, recorded {}); no request was sent",
            block.until, block.kind, block.context, block.recorded_at
        ),
    )
    .with_retry_after(block.until_unix.saturating_sub(auth::now_secs()))
    .with_fix("spoticli doctor"))
}

fn record_rate_block(store: &Store, block: &RateBlock) -> Result<()> {
    let now = auth::now_secs();
    let until_unix = now.saturating_add(block.retry_after_secs);
    let already_covered =
        active_rate_block(store, block.upstream)?.is_some_and(|prev| prev.until_unix >= until_unix);
    if already_covered {
        return Ok(());
    }
    let record = StoredRateBlock {
        until_unix,
        until: utc_iso(until_unix),
        recorded_at: utc_iso(now),
        kind: block.kind.as_str().to_owned(),
        retry_after_s: block.retry_after_secs,
        context: block.context.clone(),
        requests_sent: block.requests_sent,
    };
    let raw = serde_json::to_string(&record).map_err(|err| {
        SpotiError::new(
            ErrorCode::EInternal,
            format!("rate block serialize failed: {err}"),
        )
    })?;
    store.set_meta(&rate_block_key(block.upstream), &raw)?;
    if block.kind != RateBlockKind::Pause {
        eprintln!(
            "spoticli: {} blocked until {} ({}); recorded in the mirror, so commands that call {} fail fast until then",
            block.upstream, record.until, record.kind, block.upstream
        );
    }
    Ok(())
}

/// Hook that records every 429 pause or stop in the mirror the moment it arrives, through its
/// own connection, so the record survives whatever the run does next.
fn rate_block_recorder(db_path: PathBuf) -> RateBlockHook {
    std::sync::Arc::new(move |block: &RateBlock| {
        let outcome = Store::open(&db_path).and_then(|store| record_rate_block(&store, block));
        if let Err(err) = outcome {
            eprintln!(
                "spoticli: could not record the {} block in the mirror: {}",
                block.upstream, err.message
            );
        }
    })
}

/// The built-in budget, or `<env_key>=<requests per rolling 30 s>` (a Business tier app, a
/// test against a mock server).
fn request_budget(env_key: &str, default: RequestBudget) -> Result<RequestBudget> {
    let Ok(raw) = std::env::var(env_key) else {
        return Ok(default);
    };
    raw.trim()
        .parse::<u32>()
        .ok()
        .filter(|n| *n > 0)
        .map(|n| default.with_max_requests(n))
        .ok_or_else(|| {
            SpotiError::new(
                ErrorCode::EBadArg,
                format!("{env_key} must be a positive number of requests per 30 s, got `{raw}`"),
            )
        })
}

fn budget_text(budget: RequestBudget) -> String {
    format!(
        "{} requests per {} s",
        budget.max_requests,
        budget.window.as_secs()
    )
}

/// How long `requests` take at the paced rate of `budget`, in seconds.
fn paced_secs(requests: u64, budget: RequestBudget) -> u64 {
    let millis = budget.interval().as_millis() * u128::from(requests);
    u64::try_from(millis.div_ceil(1000)).unwrap_or(u64::MAX)
}

fn duration_text(secs: u64) -> String {
    match secs {
        0..90 => format!("about {secs} s"),
        90..5_400 => format!("about {} min", secs.div_ceil(60)),
        _ => format!("about {} h", secs.div_ceil(3_600)),
    }
}

/// spoticli's own rolling-24 h caps on Spotify quota units. Spotify publishes neither its
/// quota buckets nor their limits, so every number is a chosen margin: see
/// [`spoticli_api::limits`] for the evidence behind each one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct DailyCaps {
    catalog: u64,
    read: u64,
    write: u64,
    total: u64,
}

/// The lines of the quota ledger: one per bucket, then `None` for the total of all buckets.
const QUOTA_LINES: [Option<QuotaBucket>; 4] = [
    Some(QuotaBucket::Catalog),
    Some(QuotaBucket::Read),
    Some(QuotaBucket::Write),
    None,
];

fn quota_line_name(line: Option<QuotaBucket>) -> &'static str {
    line.map_or("total", QuotaBucket::as_str)
}

impl DailyCaps {
    const BUILT_IN: Self = Self {
        catalog: limits::SPOTIFY_DAILY_CAP_CATALOG,
        read: limits::SPOTIFY_DAILY_CAP_READ,
        write: limits::SPOTIFY_DAILY_CAP_WRITE,
        total: limits::SPOTIFY_DAILY_CAP_TOTAL,
    };

    /// The built-in caps with every `name=units` pair of [`DAILY_CAPS_ENV`] applied.
    fn from_env() -> Result<Self> {
        let mut caps = Self::BUILT_IN;
        let Ok(raw) = std::env::var(DAILY_CAPS_ENV) else {
            return Ok(caps);
        };
        for pair in raw.split(',').map(str::trim).filter(|p| !p.is_empty()) {
            let parsed = pair
                .split_once('=')
                .and_then(|(name, units)| Some((name.trim(), units.trim().parse::<u64>().ok()?)));
            let (slot, units) = match parsed {
                Some(("catalog", units)) => (&mut caps.catalog, units),
                Some(("read", units)) => (&mut caps.read, units),
                Some(("write", units)) => (&mut caps.write, units),
                Some(("total", units)) => (&mut caps.total, units),
                _ => {
                    return Err(SpotiError::new(
                        ErrorCode::EBadArg,
                        format!(
                            "{DAILY_CAPS_ENV} takes `catalog|read|write|total=<units per 24 h>` pairs separated by commas, got `{pair}`"
                        ),
                    ));
                }
            };
            *slot = units;
        }
        Ok(caps)
    }

    fn of(self, line: Option<QuotaBucket>) -> u64 {
        match line {
            Some(QuotaBucket::Catalog) => self.catalog,
            Some(QuotaBucket::Read) => self.read,
            Some(QuotaBucket::Write) => self.write,
            None => self.total,
        }
    }
}

/// What the quota ledger (`mirror_meta` keys `quota.spotify.<bucket>.<hour>`) counted in the
/// rolling 24 h before `now`. A counter covers one clock hour and stays until that whole hour
/// is 24 h old, so the ledger never undercounts.
struct QuotaUsage {
    now: u64,
    counters: Vec<(String, u64, u64)>,
}

impl QuotaUsage {
    fn load(store: &Store, now: u64) -> Result<Self> {
        let oldest_hour =
            now.saturating_sub(limits::DAILY_WINDOW_SECS) / QUOTA_HOUR_SECS * QUOTA_HOUR_SECS;
        Ok(Self {
            now,
            counters: store.quota_units_since(QUOTA_UPSTREAM, oldest_hour)?,
        })
    }

    /// `(hour, units)` counters of one ledger line.
    fn counters(&self, line: Option<QuotaBucket>) -> impl Iterator<Item = (u64, u64)> + '_ {
        self.counters
            .iter()
            .filter(move |(bucket, _, _)| line.is_none_or(|b| b.as_str() == bucket))
            .map(|(_, hour, units)| (*hour, *units))
    }

    fn used(&self, line: Option<QuotaBucket>) -> u64 {
        self.counters(line).map(|(_, units)| units).sum()
    }

    /// Seconds until `units` more fit under `cap` on `line`: 0 when they fit now. `units`
    /// above `cap` never fit; the answer is then one full window.
    fn wait_secs(&self, line: Option<QuotaBucket>, cap: u64, units: u64) -> u64 {
        let mut over = (self.used(line) + units).saturating_sub(cap);
        if over == 0 {
            return 0;
        }
        let mut hours: Vec<(u64, u64)> = self.counters(line).collect();
        hours.sort_unstable();
        for (hour, freed) in hours {
            over = over.saturating_sub(freed);
            if over == 0 {
                let leaves_at = hour + QUOTA_HOUR_SECS + limits::DAILY_WINDOW_SECS;
                return leaves_at.saturating_sub(self.now).max(1);
            }
        }
        limits::DAILY_WINDOW_SECS
    }
}

/// The gate every Spotify request passes before it is sent: it refuses a request that would
/// cross a rolling-24 h cap and counts every request it lets through. It has its own
/// connection, so the count survives whatever the run does next.
fn quota_gate(db_path: &Path, caps: DailyCaps) -> Result<QuotaGate> {
    let store = std::sync::Mutex::new(Store::open(db_path)?);
    Ok(std::sync::Arc::new(
        move |bucket: QuotaBucket, units: u64| {
            let store = store
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let usage = QuotaUsage::load(&store, auth::now_secs())?;
            let wait = [Some(bucket), None]
                .into_iter()
                .map(|line| usage.wait_secs(line, caps.of(line), units))
                .max()
                .unwrap_or(0);
            if wait > 0 {
                return Err(SpotiError::new(
                ErrorCode::EQuota,
                format!(
                    "spoticli daily cap reached, request not sent: {} bucket {}/{} units and total {}/{} in the last 24 h (the caps are spoticli's own margins, not Spotify numbers)",
                    bucket.as_str(),
                    usage.used(Some(bucket)),
                    caps.of(Some(bucket)),
                    usage.used(None),
                    caps.total
                ),
            )
            .with_retry_after(wait)
            .with_fix("spoticli doctor"));
            }
            store.add_quota_units(
                QUOTA_UPSTREAM,
                bucket.as_str(),
                usage.now / QUOTA_HOUR_SECS * QUOTA_HOUR_SECS,
                units,
            )
        },
    ))
}

/// Requests a run needs, by quota bucket. A read or write request costs one quota unit; a
/// catalog request costs one unit per ID it names.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
struct RequestNeed {
    read: u64,
    write: u64,
    catalog_requests: u64,
    catalog_units: u64,
}

impl RequestNeed {
    fn units(self, line: Option<QuotaBucket>) -> u64 {
        match line {
            Some(QuotaBucket::Catalog) => self.catalog_units,
            Some(QuotaBucket::Read) => self.read,
            Some(QuotaBucket::Write) => self.write,
            None => self.catalog_units + self.read + self.write,
        }
    }
}

#[derive(Debug, Clone, serde::Serialize)]
struct QuotaLine {
    needed: u64,
    used_24h: u64,
    cap: u64,
    left: u64,
}

/// What a run costs, computed from the mirror before its first request and compared with the
/// window budget and with what is left of each rolling-24 h cap.
#[derive(Debug, Clone, serde::Serialize)]
struct RequestEstimate {
    spotify_requests: u64,
    /// Time the requests take at the window budget.
    duration_s: u64,
    window_budget: String,
    /// Quota units per ledger line (`catalog`, `read`, `write`, `total`).
    quota_24h: BTreeMap<&'static str, QuotaLine>,
    fits_now: bool,
    /// Seconds until the whole run fits. Absent when it fits now, and when it needs more
    /// than one 24 h window however long it waits.
    #[serde(skip_serializing_if = "Option::is_none")]
    fits_in_s: Option<u64>,
    /// 24 h windows the run needs under the caps.
    days_needed: u64,
}

impl RequestEstimate {
    fn new(usage: &QuotaUsage, caps: DailyCaps, budget: RequestBudget, need: RequestNeed) -> Self {
        let mut quota_24h = BTreeMap::new();
        let mut wait = 0u64;
        let mut days = 0u64;
        for line in QUOTA_LINES {
            let (needed, cap, used) = (need.units(line), caps.of(line), usage.used(line));
            if needed > 0 {
                wait = wait.max(usage.wait_secs(line, cap, needed));
                days = days.max(needed.div_ceil(cap.max(1)));
            }
            quota_24h.insert(
                quota_line_name(line),
                QuotaLine {
                    needed,
                    used_24h: used,
                    cap,
                    left: cap.saturating_sub(used),
                },
            );
        }
        let spotify_requests = need.read + need.write + need.catalog_requests;
        Self {
            spotify_requests,
            duration_s: paced_secs(spotify_requests, budget),
            window_budget: budget_text(budget),
            quota_24h,
            fits_now: wait == 0,
            fits_in_s: (wait > 0 && days <= 1).then_some(wait),
            days_needed: days,
        }
    }

    fn for_run(store: &Store, budget: RequestBudget, need: RequestNeed) -> Result<Self> {
        let usage = QuotaUsage::load(store, auth::now_secs())?;
        Ok(Self::new(&usage, DailyCaps::from_env()?, budget, need))
    }

    /// The estimate as one line for people.
    fn summary(&self) -> String {
        let quota = self
            .quota_24h
            .iter()
            .filter(|(_, line)| line.needed > 0)
            .map(|(name, line)| format!("{name} {} of {} left", line.needed, line.left))
            .collect::<Vec<_>>()
            .join(", ");
        let quota = if quota.is_empty() {
            "none".to_owned()
        } else {
            quota
        };
        let verdict = match (self.fits_now, self.fits_in_s) {
            (true, _) => "fits now".to_owned(),
            (false, Some(wait)) => format!("fits in {}", duration_text(wait)),
            (false, None) => format!(
                "needs {} days: the run stops at the daily cap and resumes the next day",
                self.days_needed
            ),
        };
        format!(
            "{} Spotify requests, {} at {}; 24 h quota units needed: {quota}; {verdict}",
            self.spotify_requests,
            duration_text(self.duration_s),
            self.window_budget,
        )
    }

    /// Refuses a run that does not fit now but fits after a wait. A run that needs more than
    /// one 24 h window starts anyway: the gate stops it at the cap, where it can resume.
    fn refuse_if_waiting_helps(&self, what: &str) -> Result<()> {
        let Some(wait) = self.fits_in_s else {
            return Ok(());
        };
        Err(SpotiError::new(
            ErrorCode::EQuota,
            format!(
                "{what} not started and no request sent, the run would cross a daily cap: {}",
                self.summary()
            ),
        )
        .with_retry_after(wait)
        .with_fix("spoticli doctor"))
    }
}

/// Use and caps of the quota ledger for `doctor`. Reads the mirror only.
fn daily_quota_state(store: &Store) -> Result<serde_json::Value> {
    let usage = QuotaUsage::load(store, auth::now_secs())?;
    let caps = DailyCaps::from_env()?;
    let lines: serde_json::Map<String, serde_json::Value> = QUOTA_LINES
        .into_iter()
        .map(|line| {
            let (used, cap) = (usage.used(line), caps.of(line));
            (
                quota_line_name(line).to_owned(),
                serde_json::json!({
                    "used_24h": used,
                    "cap": cap,
                    "left": cap.saturating_sub(used),
                }),
            )
        })
        .collect();
    Ok(serde_json::Value::Object(lines))
}

/// Requests `plan` needs: every step that `is_done` does not skip, the readbacks that verify
/// it, and the mirror refresh after the run. Playlist lengths come from the mirror, so the
/// estimates assume a current mirror, stable reads and snapshots in write replies.
/// Also returns the playlists the plan would grow past [`PLAYLIST_MAX_ITEMS`].
fn plan_request_need(
    plan: &CompiledPlan,
    playlists: &[PlaylistRecord],
    is_done: impl Fn(usize) -> bool,
) -> (RequestNeed, Vec<(String, usize)>) {
    // Each transactional read brackets paging with two snapshot metadata reads; a
    // standalone add can reuse the preflight view and POST snapshot instead (see below).
    // Any retry due to concurrent edits is counted by the live quota ledger.
    let item_pages = |items: usize| 2 + pages(items, PLAYLIST_ITEMS_READ_LIMIT) as u64;
    let write_batches = |items: usize, per_request: usize| items.div_ceil(per_request) as u64;
    let listing_pages = pages(playlists.len(), PLAYLISTS_PAGE_LIMIT) as u64;
    let standalone_append = matches!(
        plan.steps.as_slice(),
        [PlanStep::AppendItemsToPlaylist { .. }]
    );
    let mut lens: BTreeMap<&str, usize> = playlists
        .iter()
        .map(|p| (p.id.as_str(), p.item_count.unwrap_or(0)))
        .collect();
    let mut need = RequestNeed::default();
    let mut mutated: Vec<&str> = Vec::new();
    let mut home_playlists = HashSet::new();
    let mut home_albums = HashSet::new();
    // Consecutive follow or unfollow steps share one `/me/library` request per 40 URIs.
    let mut library_run: Option<(bool, usize)> = None;

    for (idx, step) in plan.steps.iter().enumerate() {
        if is_done(idx) {
            continue;
        }
        let library_kind = match step {
            PlanStep::UnfollowPlaylist { .. } => Some(true),
            PlanStep::FollowPlaylist { .. } => Some(false),
            _ => None,
        };
        match (library_run, library_kind) {
            (Some((kind, count)), Some(next)) if kind == next => {
                library_run = Some((kind, count + 1));
            }
            (open, next) => {
                if let Some((_, count)) = open {
                    need.write += write_batches(count, LIBRARY_URIS_BATCH_LIMIT);
                }
                library_run = next.map(|kind| (kind, 1));
            }
        }

        let (playlist, read, write, new_len) = match step {
            PlanStep::CreatePrivatePlaylist { temp_ref, .. } => {
                // Find an earlier attempt in the listing, create, then clear the marker.
                (temp_ref.as_str(), listing_pages, 2, 0)
            }
            PlanStep::AddItemsAndVerify { target, uris, .. } => {
                let before = lens.get(target.as_str()).copied().unwrap_or(0);
                let after = before + uris.len();
                (
                    target.as_str(),
                    item_pages(before) + item_pages(after),
                    write_batches(uris.len(), PLAYLIST_ITEMS_WRITE_LIMIT),
                    after,
                )
            }
            PlanStep::AppendItemsToPlaylist {
                playlist_id,
                base_len,
                uris,
                expected_snapshot,
                ..
            } => {
                let after = base_len + uris.len();
                let reads = if standalone_append {
                    let preflight = if expected_snapshot.is_some() {
                        1
                    } else {
                        item_pages(*base_len)
                    };
                    preflight + 1 + pages(after, PLAYLIST_ITEMS_READ_LIMIT) as u64
                } else {
                    item_pages(*base_len) + item_pages(after)
                };
                (
                    playlist_id.as_str(),
                    reads,
                    write_batches(uris.len(), PLAYLIST_ITEMS_WRITE_LIMIT),
                    after,
                )
            }
            PlanStep::DeleteUriFromPlaylist {
                playlist_id,
                expected_snapshot,
                uris,
            } => {
                let before = lens.get(playlist_id.as_str()).copied().unwrap_or(0);
                (
                    playlist_id.as_str(),
                    u64::from(expected_snapshot.is_some()) * item_pages(before),
                    write_batches(uris.len(), PLAYLIST_ITEMS_WRITE_LIMIT),
                    before.saturating_sub(uris.len()),
                )
            }
            PlanStep::ReinsertSurvivedDuplicates { playlist_id, items } => {
                let before = lens.get(playlist_id.as_str()).copied().unwrap_or(0);
                (
                    playlist_id.as_str(),
                    item_pages(before),
                    items.len() as u64,
                    before + items.len(),
                )
            }
            PlanStep::LisRangeReorder {
                playlist_id,
                expected_snapshot,
                moves,
            } => {
                let len = lens.get(playlist_id.as_str()).copied().unwrap_or(0);
                (
                    playlist_id.as_str(),
                    u64::from(expected_snapshot.is_some()) * item_pages(len),
                    moves.len() as u64,
                    len,
                )
            }
            PlanStep::UpdatePlaylistDetails { playlist_id, .. } => {
                let len = lens.get(playlist_id.as_str()).copied().unwrap_or(0);
                (playlist_id.as_str(), 0, 1, len)
            }
            PlanStep::UnsaveAlbums { .. } => {
                need.write += 1;
                continue;
            }
            PlanStep::UnlikeTracks { homes, .. } => {
                need.write += 1;
                for home in homes {
                    if let Some(id) = home.strip_prefix("spotify:playlist:") {
                        home_playlists.insert(id);
                    } else {
                        home_albums.insert(home);
                    }
                }
                continue;
            }
            PlanStep::SaveAlbums { .. } => {
                need.read += 2;
                need.write += 1;
                continue;
            }
            PlanStep::SaveToLiked { uris, .. } => {
                need.write += write_batches(uris.len(), LIBRARY_URIS_BATCH_LIMIT);
                continue;
            }
            PlanStep::UnfollowPlaylist { .. } | PlanStep::FollowPlaylist { .. } => continue,
        };
        need.read += read;
        need.write += write;
        lens.insert(playlist, new_len);
        if !mutated.contains(&playlist) {
            mutated.push(playlist);
        }
    }
    if let Some((_, count)) = library_run {
        need.write += write_batches(count, LIBRARY_URIS_BATCH_LIMIT);
    }

    if !home_playlists.is_empty() {
        need.read += listing_pages;
        for id in home_playlists {
            need.read += item_pages(lens.get(id).copied().unwrap_or(0));
        }
    }
    need.read += write_batches(home_albums.len(), LIBRARY_URIS_BATCH_LIMIT);
    // A standalone append already has the verified final pages.
    let mut oversize = Vec::new();
    for playlist in mutated {
        let len = lens.get(playlist).copied().unwrap_or(0);
        if !standalone_append {
            need.read += item_pages(len);
        }
        if len > PLAYLIST_MAX_ITEMS {
            oversize.push((playlist.to_owned(), len));
        }
    }
    (need, oversize)
}

/// The estimate of a plan as output fields, plus a warning for every playlist it would grow
/// past the largest size Spotify is known to accept.
fn plan_estimate(
    store: &Store,
    plan: &CompiledPlan,
    is_done: impl Fn(usize) -> bool,
    warnings: &mut Vec<String>,
) -> Result<RequestEstimate> {
    let (need, oversize) = plan_request_need(plan, &store.list_playlists()?, is_done);
    for (playlist, len) in oversize {
        warnings.push(format!(
            "W_PLAYLIST_SIZE: the plan grows playlist `{playlist}` to {len} items; Spotify is reported to reject playlists above {PLAYLIST_MAX_ITEMS} (observed, not documented)"
        ));
    }
    RequestEstimate::for_run(
        store,
        request_budget(SPOTIFY_BUDGET_ENV, RequestBudget::SPOTIFY)?,
        need,
    )
}

/// A finished or stopped run as output data: the run record plus what it was estimated to
/// cost and what it sent.
fn run_data(
    run: &RunRecord,
    estimate: &RequestEstimate,
    spotify_requests: u64,
) -> Result<serde_json::Value> {
    let fail = |err| SpotiError::new(ErrorCode::EInternal, format!("encode run: {err}"));
    let mut data = serde_json::to_value(run).map_err(fail)?;
    if let Some(fields) = data.as_object_mut() {
        fields.insert(
            "request_estimate".to_owned(),
            serde_json::to_value(estimate).map_err(fail)?,
        );
        fields.insert(
            "spotify_requests".to_owned(),
            serde_json::json!(spotify_requests),
        );
    }
    Ok(data)
}

/// Block state and budget of one upstream for `doctor`. Reads the mirror only.
fn rate_limit_state(
    store: &Store,
    upstream: &str,
    budget: RequestBudget,
) -> Result<serde_json::Value> {
    Ok(match active_rate_block(store, upstream)? {
        Some(block) => serde_json::json!({
            "blocked": true,
            "until": block.until,
            "retry_after_s": block.until_unix.saturating_sub(auth::now_secs()),
            "kind": block.kind,
            "context": block.context,
            "recorded_at": block.recorded_at,
            "requests_sent_before_block": block.requests_sent,
            "budget": budget_text(budget),
        }),
        None => serde_json::json!({
            "blocked": false,
            "budget": budget_text(budget),
        }),
    })
}

/// Authenticated client for commands that call Spotify: paced inside the Spotify budget, waits
/// out one ordinary 429, records every block in the mirror, and counts every request against
/// the rolling-24 h caps. While a recorded block is running it fails before any request, token
/// refresh included.
fn live_session(cli: &Cli, store: &Store) -> Result<auth::LiveSession> {
    ensure_not_blocked(store, SPOTIFY)?;
    let budget = request_budget(SPOTIFY_BUDGET_ENV, RequestBudget::SPOTIFY)?;
    let gate = quota_gate(&db_path(cli), DailyCaps::from_env()?)?;
    let mut session = auth::live_session(&auth_path(cli), RetryPolicy::PATIENT)?;
    session.client = session
        .client
        .with_budget(budget)
        .with_rate_block_hook(rate_block_recorder(db_path(cli)))
        .with_quota_gate(gate);
    Ok(session)
}

/// Appends what the run already did to an upstream error, so the caller knows it can resume.
fn resumable_error(mut err: SpotiError, progress: &str, fix: &str) -> SpotiError {
    err.message = format!("{} ({progress})", err.message);
    err.with_fix(fix)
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
    append: Option<AppendReadback>,
}

/// Scoped to one standalone add. No other step can invalidate the final pages.
struct AppendReadback {
    playlist_id: String,
    base: Option<(String, Vec<Option<String>>)>,
    written_snapshot: Option<String>,
    pages: Option<RemotePlaylistItemsOutcome>,
}

impl SpotifyRemotePort {
    fn new(session: auth::LiveSession, store: &Store, plan: &CompiledPlan) -> Result<Self> {
        let append = if let [
            PlanStep::AppendItemsToPlaylist {
                playlist_id,
                expected_snapshot,
                base_len,
                ..
            },
        ] = plan.steps.as_slice()
        {
            let base = match expected_snapshot {
                Some(id) => store
                    .slots_at_snapshot(playlist_id, id)?
                    .filter(|slots| slots.len() == *base_len)
                    .map(|slots| (id.clone(), slots)),
                None => None,
            };
            Some(AppendReadback {
                playlist_id: playlist_id.clone(),
                base,
                written_snapshot: None,
                pages: None,
            })
        } else {
            None
        };
        Ok(Self {
            client: session.client,
            user_id: session.user_id,
            append,
        })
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
            .filter(|m| !user_id.is_empty() && m.owner_id == user_id)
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

    async fn update_playlist_details(
        &mut self,
        playlist_id: &str,
        name: Option<&str>,
        description: Option<&str>,
        public: Option<bool>,
    ) -> Result<()> {
        self.client
            .update_playlist_details(playlist_id, name, description, public)
            .await
    }

    async fn fetch_playlist_state(
        &mut self,
        playlist_id: &str,
    ) -> Result<(Option<String>, Vec<Option<String>>)> {
        let mut append = self
            .append
            .as_mut()
            .filter(|a| a.playlist_id == playlist_id);
        let opening = if let Some(state) = append.as_mut() {
            if let Some((id, slots)) = state.base.take() {
                let current = self.client.playlist_snapshot(playlist_id).await?;
                if current == id {
                    return Ok((Some(current), slots));
                }
                Some(current)
            } else {
                state.written_snapshot.take()
            }
        } else {
            None
        };
        let outcome = self
            .client
            .fetch_playlist_state_since(playlist_id, opening)
            .await?;
        match &outcome {
            RemotePlaylistItemsOutcome::Restricted => Err(SpotiError::new(
                ErrorCode::ERestrictedSource,
                format!("playlist `{playlist_id}` is restricted (HTTP 403)"),
            )),
            RemotePlaylistItemsOutcome::Hydrated { snapshot_id, items } => {
                let snapshot = snapshot_id.clone();
                let slots = items.iter().map(|i| i.uri.clone()).collect();
                if let Some(state) = append {
                    state.pages = Some(outcome);
                }
                Ok((snapshot, slots))
            }
        }
    }

    async fn append_uris(&mut self, playlist_id: &str, uris: &[String]) -> Result<Option<String>> {
        let snapshot = self
            .client
            .add_playlist_items(playlist_id, uris, None)
            .await?;
        if let Some(state) = self
            .append
            .as_mut()
            .filter(|a| a.playlist_id == playlist_id)
        {
            state.pages = None;
            state.written_snapshot.clone_from(&snapshot);
        }
        Ok(snapshot)
    }

    async fn library_contains(&mut self, uris: &[String]) -> Result<Vec<bool>> {
        self.client.library_contains(uris).await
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

    async fn unfollow_uris(&mut self, uris: &[String]) -> Result<()> {
        let _ = self.client.remove_library_uris(uris).await?;
        Ok(())
    }

    async fn follow_uri(&mut self, uri: &str) -> Result<()> {
        let _ = self.client.save_library_uris(&[uri.to_owned()]).await?;
        Ok(())
    }

    async fn follow_uris(&mut self, uris: &[String]) -> Result<()> {
        let _ = self.client.save_library_uris(uris).await?;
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
            PlanStep::UnfollowPlaylist { playlist_id, .. }
                if matches!(run.step_states.get(idx), Some(StepState::Confirmed { .. })) =>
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

struct LocalDetailUpdate {
    playlist_id: String,
    name: Option<String>,
    description: Option<String>,
    public: Option<bool>,
}

/// Keep the HTTP pool and its budget on one runtime through the last refresh.
fn execute_and_refresh(
    store: &mut Store,
    port: &mut SpotifyRemotePort,
    plan: &CompiledPlan,
    run: &mut RunRecord,
    confirmed: &[bool],
    warnings: &mut Vec<String>,
) -> Result<()> {
    block_on_async(async {
        let result = execute_or_resume_plan(run, plan, port).await;
        persist_run(store, run)?;
        refresh_mirror_after_run(store, port, plan, run, confirmed, warnings).await?;
        result.map_err(|err| err.with_fix(format!("spoticli run resume {}", run.run_id)))
    })?
}

/// Refreshes local mirror rows affected by confirmed steps in `run`.
/// Local `SQLite` updates are applied directly; remote item re-fetches are best-effort so a
/// transient HTTP error after an already-completed mutation emits a warning rather than failing.
async fn refresh_mirror_after_run(
    store: &mut Store,
    port: &mut SpotifyRemotePort,
    plan: &CompiledPlan,
    run: &RunRecord,
    previously_confirmed: &[bool],
    warnings: &mut Vec<String>,
) -> Result<()> {
    forget_unfollowed(store, plan, run)?;

    let observed_at = utc_now_iso();
    let mut unfollowed_ids: HashSet<String> = HashSet::new();
    let mut created_playlists: Vec<(String, String)> = Vec::new();
    let mut detail_updates: Vec<LocalDetailUpdate> = Vec::new();
    let mut mutated_playlists: Vec<String> = Vec::new();
    let mut mutated_seen: HashSet<String> = HashSet::new();

    let mut mark_mutated = |pid: String| {
        if mutated_seen.insert(pid.clone()) {
            mutated_playlists.push(pid);
        }
    };

    for (idx, step) in plan.steps.iter().enumerate() {
        if !matches!(run.step_states.get(idx), Some(StepState::Confirmed { .. })) {
            continue;
        }
        // Do not replay an old confirmation over more recent mirror changes on resume.
        if previously_confirmed.get(idx) == Some(&true) {
            continue;
        }
        match step {
            PlanStep::UnlikeTracks { uris, homes, .. } => store.record_unliked(uris, homes)?,
            PlanStep::SaveAlbums { uris } => store.record_album_state(uris, true)?,
            PlanStep::UnsaveAlbums { uris } => store.record_album_state(uris, false)?,
            PlanStep::SaveToLiked { uris, .. } => {
                let _ = store.record_saved_liked_uris(uris, &observed_at)?;
            }
            PlanStep::CreatePrivatePlaylist { temp_ref, name, .. } => {
                if let Some(pid) = run.resolved_refs.get(temp_ref) {
                    created_playlists.push((pid.clone(), name.clone()));
                    mark_mutated(pid.clone());
                }
            }
            PlanStep::UpdatePlaylistDetails {
                playlist_id,
                name,
                description,
                public,
                ..
            } => {
                let pid = run
                    .resolved_refs
                    .get(playlist_id)
                    .cloned()
                    .unwrap_or_else(|| playlist_id.clone());
                // Even metadata writes can change the snapshot. Read the corresponding
                // slots too so a concurrent edit cannot be attributed to the old view.
                mark_mutated(pid.clone());
                detail_updates.push(LocalDetailUpdate {
                    playlist_id: pid,
                    name: name.clone(),
                    description: description.clone(),
                    public: *public,
                });
            }
            PlanStep::DeleteUriFromPlaylist { playlist_id, .. }
            | PlanStep::ReinsertSurvivedDuplicates { playlist_id, .. }
            | PlanStep::LisRangeReorder { playlist_id, .. }
            | PlanStep::AppendItemsToPlaylist { playlist_id, .. } => {
                let pid = run
                    .resolved_refs
                    .get(playlist_id)
                    .cloned()
                    .unwrap_or_else(|| playlist_id.clone());
                mark_mutated(pid);
            }
            PlanStep::AddItemsAndVerify { target, .. } => {
                let pid = run
                    .resolved_refs
                    .get(target)
                    .cloned()
                    .unwrap_or_else(|| target.clone());
                mark_mutated(pid);
            }
            PlanStep::UnfollowPlaylist { playlist_id, .. } => {
                let pid = run
                    .resolved_refs
                    .get(playlist_id)
                    .cloned()
                    .unwrap_or_else(|| playlist_id.clone());
                unfollowed_ids.insert(pid);
            }
            PlanStep::FollowPlaylist { .. } => {}
        }
    }

    if !created_playlists.is_empty() {
        let existing_ids: HashSet<String> =
            store.list_playlists()?.into_iter().map(|p| p.id).collect();
        let mut resolved_user = port.user_id.clone();
        for (pid, name) in created_playlists {
            if unfollowed_ids.contains(&pid) || existing_ids.contains(&pid) {
                continue;
            }
            let owner_id = if let Some(ref user) = resolved_user {
                user.clone()
            } else {
                let fetched = port
                    .client
                    .current_user()
                    .await
                    .map_or_else(|_| "me".to_owned(), |u| u.id);
                resolved_user = Some(fetched.clone());
                fetched
            };
            store.upsert_playlist_meta(&PlaylistRecord {
                id: pid,
                short_ref: String::new(),
                name,
                description: String::new(),
                owner_id,
                owned_by_me: true,
                collaborative: false,
                public: Some(false),
                snapshot_id: None,
                coverage: Coverage::Unobserved,
                item_count: Some(0),
                latest_view_id: None,
                last_added_at: None,
            })?;
        }
    }

    for upd in detail_updates {
        if unfollowed_ids.contains(&upd.playlist_id) {
            continue;
        }
        store.update_playlist_details_local(
            &upd.playlist_id,
            upd.name.as_deref(),
            upd.description.as_deref(),
            upd.public,
        )?;
    }

    for pid in mutated_playlists {
        if unfollowed_ids.contains(&pid) {
            continue;
        }
        let verified = port
            .append
            .as_mut()
            .filter(|a| a.playlist_id == pid)
            .and_then(|a| a.pages.take());
        let result = match verified {
            Some(view) => Ok(view),
            None => port.client.fetch_playlist_state(&pid).await,
        };
        let failure = match result {
            Ok(RemotePlaylistItemsOutcome::Hydrated { snapshot_id, items }) => {
                let links = artist_links(&items);
                let releases = track_releases(&items);
                let ingest: Vec<IngestItem> = items.into_iter().map(remote_to_ingest).collect();
                store
                    .ingest_playlist_view(
                        &pid,
                        snapshot_id.as_deref(),
                        Coverage::Complete,
                        &observed_at,
                        &ingest,
                    )
                    .and_then(|_| store.record_releases(&releases))
                    .and_then(|()| store.record_track_artists(&links))
                    .err()
                    .map(|err| err.message)
            }
            Ok(RemotePlaylistItemsOutcome::Restricted) => Some("restricted playlist".to_owned()),
            Err(err) => Some(err.message),
        };
        if let Some(reason) = failure {
            store.mark_playlist_stale(&pid)?;
            warnings.push(format!(
                "W_MIRROR_STALE mirror refresh failed for `{pid}` ({reason}), run `spoticli sync`"
            ));
        }
    }

    Ok(())
}

fn track_releases(items: &[RemoteItem]) -> Vec<spoticli_core::model::TrackRelease> {
    items
        .iter()
        .filter_map(|item| item.release.clone())
        .collect()
}

/// Credits in the order supplied by Spotify.
fn artist_links(items: &[RemoteItem]) -> Vec<(String, ArtistCredits)> {
    items
        .iter()
        .filter(|item| !item.artist_credits.is_empty())
        .filter_map(|item| Some((item.track_id.clone()?, item.artist_credits.clone())))
        .collect()
}

/// Current UTC time as `YYYY-MM-DDTHH:MM:SSZ`.
fn utc_now_iso() -> String {
    utc_iso(auth::now_secs())
}

/// Unix seconds as `YYYY-MM-DDTHH:MM:SSZ`.
fn utc_iso(secs: u64) -> String {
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

fn fetch_import_tracks(
    cli: &Cli,
    store: &Store,
    ids: &[&str],
) -> Result<(Vec<CatalogTrack>, Option<RequestEstimate>, u64)> {
    if ids.is_empty() {
        return Ok((Vec::new(), None, 0));
    }
    let budget = request_budget(SPOTIFY_BUDGET_ENV, RequestBudget::SPOTIFY)?;
    let estimate = RequestEstimate::for_run(
        store,
        budget,
        RequestNeed {
            catalog_units: ids.len() as u64,
            catalog_requests: ids.len().div_ceil(TRACKS_BATCH_LIMIT) as u64,
            ..RequestNeed::default()
        },
    )?;
    // A selection has no resumable partial state. Even an import larger than
    // the entire daily budget must fail before the first request.
    if let Some((bucket, line)) = estimate.quota_24h.iter().find(|(_, q)| q.needed > q.cap) {
        return Err(SpotiError::new(
            ErrorCode::EQuota,
            format!("set import needs {} Spotify requests and {} {bucket} units, exceeding the daily cap of {}. No request sent", estimate.spotify_requests, line.needed, line.cap),
        ).with_fix("Use smaller manifests or --offline"));
    }
    eprintln!("spoticli set import: {}", estimate.summary());
    estimate.refuse_if_waiting_helps("set import")?;
    let client = live_session(cli, store)?.client;
    let mut fetched = Vec::with_capacity(ids.len());
    block_on_async(async {
        for batch in ids.chunks(TRACKS_BATCH_LIMIT) {
            for mut track in client.get_tracks(batch).await? {
                fetched.push(CatalogTrack {
                    artists: std::mem::take(&mut track.artist_credits),
                    release: track.release.take(),
                    item: remote_to_ingest(track),
                });
            }
        }
        Ok::<_, SpotiError>(())
    })??;
    Ok((fetched, Some(estimate), client.requests_sent()))
}

fn read_input_file(path: &Path) -> Result<String> {
    std::fs::read_to_string(path).map_err(|err| {
        SpotiError::new(
            ErrorCode::EBadArg,
            format!("read {}: {err}", path.display()),
        )
    })
}

fn import_history(store: &Store, files: &[PathBuf]) -> Result<serde_json::Value> {
    let catalog = store.history_catalog()?;
    let mut durations = BTreeMap::new();
    let mut names = BTreeMap::new();
    for track in &catalog {
        durations.insert(track.uri.as_str(), track.duration_ms);
        let primary = track.artist.split(", ").next().unwrap_or_default();
        for artist in [track.artist.as_str(), primary] {
            if artist.is_empty() || track.title.is_empty() {
                continue;
            }
            let key = (artist.to_lowercase(), track.title.to_lowercase());
            let entry = names.entry(key).or_insert(Some(&track.uri));
            if *entry != Some(&track.uri) {
                *entry = None;
            }
        }
    }
    let mut events = Vec::new();
    let mut skipped = 0usize;
    for file in files {
        for mut event in parse_history_events(&read_input_file(file)?)? {
            if event.spotify_track_uri.is_none()
                && let (Some(artist), Some(title)) = (&event.artist, &event.title)
            {
                event.spotify_track_uri = names
                    .get(&(artist.to_lowercase(), title.to_lowercase()))
                    .copied()
                    .flatten()
                    .cloned();
            }
            let Some(duration) = event
                .spotify_track_uri
                .as_deref()
                .and_then(|u| durations.get(u))
            else {
                skipped += 1;
                continue;
            };
            if event.ms_played.is_none_or(|ms| ms < 0)
                || event.ts.as_ref().is_none_or(|ts| ts.get(..16).is_none())
            {
                skipped += 1;
                continue;
            }
            event.duration_ms = *duration;
            events.push(event);
        }
    }
    // Account exports have minute precision. Prefer the Extended event when both files cover it.
    events.sort_by_key(|event| event.title.is_some());
    let mut precise = HashSet::new();
    let mut minutes = HashSet::new();
    let before = events.len();
    events.retain_mut(|e| {
        let ts = e.ts.as_mut().expect("checked timestamp");
        *ts = ts.replace(' ', "T");
        let key = (
            e.spotify_track_uri.clone(),
            ts[..16].to_owned(),
            e.ms_played,
        );
        if e.title.is_some() {
            minutes.insert(key)
        } else {
            minutes.insert(key);
            precise.insert((e.spotify_track_uri.clone(), ts.clone(), e.ms_played))
        }
    });
    let matched = events.len();
    let dates = events.iter().filter_map(|e| e.ts.as_deref()?.get(..10));
    let first = dates.clone().min().map(str::to_owned);
    let last = dates.max().map(str::to_owned);
    let stats: Vec<_> = history_statistics(events)
        .into_iter()
        .map(|s| (s.track_id, s.plays, s.skip_rate))
        .collect();
    store.apply_history(&stats, &utc_now_iso())?;
    Ok(serde_json::json!({
        "files_processed":files.len(), "track_stats_applied":stats.len(),
        "matched_events":matched, "skipped_events":skipped,
        "duplicate_events":before - matched, "first_date":first, "last_date":last
    }))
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
                // Every upstream limit spoticli relies on: value, status
                // (documented | observed | chosen) and source URL.
                "upstream_limits": limits::TABLE,
                "request_budgets": {
                    "spotify": budget_text(RequestBudget::SPOTIFY),
                    "spotify_env_override": SPOTIFY_BUDGET_ENV,
                    "reccobeats": budget_text(RequestBudget::RECCOBEATS),
                    "reccobeats_env_override": RECCOBEATS_BUDGET_ENV,
                    "daily_caps_env_override": DAILY_CAPS_ENV,
                    "on_429": "first: wait Retry-After, retry once at half speed; second, QUOTA_EXCEEDED, or Retry-After > 300 s: stop, record the block in the mirror, fail fast until it ends",
                    "on_daily_cap": "the request is not sent; sync, enrich and plan apply stop at a resumable point with E_QUOTA and retry_after",
                },
                "features": [
                    "sqlite_wal_fts5_mirror",
                    "snapshot_id_delta_sync",
                    "ordered_set_import",
                    "guarded_unlike",
                    "verified_album_save",
                    "track_release_identity",
                    "multi_file_streaming_history",
                    "danceability_acousticness_instrumentalness_filters",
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
            let mut root = Cli::command();
            root.build();
            let data = if let Some(raw) = command {
                let lower = raw.trim().to_ascii_lowercase();
                let canon = canonical_top_alias(&lower).unwrap_or(lower.as_str());
                let Some(sub) = root
                    .get_subcommands()
                    .find(|c| c.get_name() == canon && c.get_name() != "help")
                else {
                    let mut scored: Vec<(usize, &clap::Command)> = root
                        .get_subcommands()
                        .filter(|c| c.get_name() != "help")
                        .map(|c| (strsim::damerau_levenshtein(canon, c.get_name()), c))
                        .collect();
                    scored.sort_by_key(|(d, c)| (*d, c.get_name()));
                    let candidates: Vec<CandidateMatch> = scored
                        .iter()
                        .take(3)
                        .map(|(_, c)| CandidateMatch {
                            r#ref: c.get_name().to_owned(),
                            name: c.get_about().map(ToString::to_string).unwrap_or_default(),
                            owner: "spoticli".to_owned(),
                            items: None,
                        })
                        .collect();
                    let best_cmd = scored.first().map_or("triage", |(_, c)| c.get_name());
                    return Err(SpotiError::new(
                        ErrorCode::ENotFound,
                        format!("unknown command `{raw}`"),
                    )
                    .with_fix("spoticli introspect")
                    .with_examples(vec![
                        format!("spoticli introspect {best_cmd}"),
                        "spoticli introspect".to_owned(),
                    ])
                    .with_candidates(candidates));
                };
                serialize_clap_subcommand(sub)
            } else {
                let commands: Vec<serde_json::Value> = root
                    .get_subcommands()
                    .filter(|c| c.get_name() != "help")
                    .map(|c| {
                        serde_json::json!({
                            "name": c.get_name(),
                            "about": c.get_about().map(ToString::to_string).unwrap_or_default(),
                        })
                    })
                    .collect();
                let global_flags: Vec<serde_json::Value> = root
                    .get_arguments()
                    .filter(|a| !a.is_hide_set() && a.get_id() != "help" && a.get_id() != "version")
                    .map(serialize_clap_arg)
                    .collect();
                let error_codes: Vec<serde_json::Value> = ALL_ERROR_CODES
                    .iter()
                    .map(|ec| {
                        serde_json::json!({
                            "code": ec.as_str(),
                            "exit": ec.exit_code(),
                            "retryable": ec.retryable(),
                        })
                    })
                    .collect();
                serde_json::json!({
                    "commands": commands,
                    "global_flags": global_flags,
                    "error_codes": error_codes,
                })
            };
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
            // The block state comes from the mirror: `doctor` never calls an upstream.
            let spotify_limits = rate_limit_state(
                &store,
                SPOTIFY,
                request_budget(SPOTIFY_BUDGET_ENV, RequestBudget::SPOTIFY)?,
            )?;
            let reccobeats_limits = rate_limit_state(
                &store,
                RECCOBEATS,
                request_budget(RECCOBEATS_BUDGET_ENV, RequestBudget::RECCOBEATS)?,
            )?;
            let spotify_blocked_until = spotify_limits["until"].as_str().map(str::to_owned);
            let outcome_kind = if !logged_in {
                "needs_auth"
            } else if spotify_blocked_until.is_some() {
                "rate_limited"
            } else {
                "healthy"
            };
            let blocked_why = spotify_blocked_until.as_ref().map(|until| {
                format!("Spotify blocked until {until}; live commands fail fast until then")
            });
            let data = serde_json::json!({
                "outcome_kind": outcome_kind,
                "mirror_path": db_path.file_name().and_then(|s| s.to_str()).unwrap_or("mirror.sqlite3"),
                "sqlite_wal_fts5": "ok",
                "auth": auth_data,
                "rate_limits": {
                    "spotify": spotify_limits,
                    "spotify_quota_24h": daily_quota_state(&store)?,
                    "reccobeats": reccobeats_limits,
                    "genres_unavailable_since": store.get_meta(GENRES_UNAVAILABLE_KEY)?,
                },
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
            } else if let Some(why) = blocked_why.as_deref() {
                ("wait", "spoticli doctor", why)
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
                // Login reads `GET /me`, so it honours a recorded block too. A mirror that
                // does not exist yet has no block and is not created here.
                let mirror = db_path(cli);
                if mirror.exists() {
                    ensure_not_blocked(&Store::open(&mirror)?, SPOTIFY)?;
                }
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
                    on_rate_block: Some(rate_block_recorder(mirror)),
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
            let auth::LiveSession { client, user_id } = live_session(cli, &store)?;
            let budget = request_budget(SPOTIFY_BUDGET_ENV, RequestBudget::SPOTIFY)?;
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
            let prev_liked_count = store.triage()?.liked_total;
            let watermark = if *full {
                None
            } else {
                store.latest_liked_watermark()?
            };

            // Before the first request: what this sync costs when every playlist the mirror
            // knows has changed and Liked Songs is read in full. Playlists the mirror does not
            // know yet are not in it, and an empty mirror gives no estimate; the listing gives
            // the exact one below.
            let liked_pages = pages(prev_liked_count, SAVED_TRACKS_PAGE_LIMIT) as u64;
            let estimate_from_mirror = if existing.is_empty() {
                None
            } else {
                let item_pages: u64 = existing
                    .values()
                    .map(|p| pages(p.item_count.unwrap_or(0), PLAYLIST_ITEMS_READ_LIMIT) as u64)
                    .sum();
                let need = RequestNeed {
                    read: pages(existing.len(), PLAYLISTS_PAGE_LIMIT) as u64
                        + item_pages
                        + liked_pages,
                    ..RequestNeed::default()
                };
                let estimate = RequestEstimate::for_run(&store, budget, need)?;
                if progress || !estimate.fits_now {
                    eprintln!(
                        "spoticli sync: from the mirror, if every known playlist changed: {}",
                        estimate.summary()
                    );
                }
                Some(estimate)
            };
            let mut estimate_after_listing = None;

            let synced = block_on_async(async {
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

                // A playlist whose `snapshot_id` matches the mirrored one costs no request.
                let is_unchanged = |meta: &RemotePlaylistMeta| {
                    !*full
                        && existing.get(&meta.id).is_some_and(|prev| {
                            prev.coverage == Coverage::Complete
                                && prev.snapshot_id.is_some()
                                && prev.snapshot_id == meta.snapshot_id
                        })
                };
                let (to_fetch, planned_requests) = remote_lists
                    .iter()
                    .filter(|meta| !is_unchanged(meta))
                    .fold((0usize, 0u64), |(count, requests), meta| {
                        let item_pages =
                            pages(meta.tracks_total.unwrap_or(0), PLAYLIST_ITEMS_READ_LIMIT);
                        (count + 1, requests + item_pages as u64)
                    });
                // The listing is paid. What is left: one read per page of every changed
                // playlist, and Liked Songs (one page when the watermark is still on top).
                let need = RequestNeed {
                    read: planned_requests + if watermark.is_some() { 1 } else { liked_pages },
                    ..RequestNeed::default()
                };
                let estimate = RequestEstimate::for_run(&store, budget, need)?;
                if progress
                    || !estimate.fits_now
                    || estimate.spotify_requests > u64::from(budget.max_requests)
                {
                    eprintln!(
                        "spoticli sync: {to_fetch} playlists to fetch, {} unchanged: {}",
                        remote_lists.len() - to_fetch,
                        estimate.summary(),
                    );
                }
                estimate_after_listing = Some(estimate);

                for meta in remote_lists {
                    let owned_by_me = meta.owner_id.eq_ignore_ascii_case(&my_user);
                    let unchanged = is_unchanged(&meta);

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
                            let releases = track_releases(&items);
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
                            store.record_releases(&releases)?;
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
                let mut liked = client.fetch_liked_tracks(wm_pair).await?;
                if liked.hit_watermark && liked.total < prev_liked_count {
                    liked = client.fetch_liked_tracks(None).await?;
                }
                let releases = track_releases(&liked.items);
                let liked_links = artist_links(&liked.items);
                let (liked_count, pruned) = if *full || !liked.hit_watermark {
                    let count = liked.items.len();
                    let pairs: Vec<(IngestItem, String)> = liked
                        .items
                        .into_iter()
                        .map(|item| {
                            let added =
                                item.added_at.clone().unwrap_or_else(|| observed_at.clone());
                            (remote_to_ingest(item), added)
                        })
                        .collect();
                    let pruned = store.replace_liked(&pairs)?;
                    (count, pruned)
                } else {
                    let count = liked.items.len();
                    for item in liked.items {
                        let added = item.added_at.clone().unwrap_or_else(|| observed_at.clone());
                        let ing = remote_to_ingest(item);
                        store.upsert_liked(&ing, &added)?;
                    }
                    (count, 0)
                };
                store.record_releases(&releases)?;
                store.record_track_artists(&liked_links)?;

                Ok::<_, SpotiError>((
                    hydrated,
                    skipped,
                    restricted,
                    forgotten,
                    liked_count,
                    pruned,
                ))
            })?;
            let spotify_requests = client.requests_sent();
            let (
                playlists_hydrated,
                playlists_skipped,
                playlists_restricted,
                playlists_forgotten,
                liked_synced,
                liked_pruned,
            ) = synced.map_err(|err| {
                if matches!(
                    err.code,
                    ErrorCode::ERateLimited | ErrorCode::EQuota | ErrorCode::ENetwork
                ) {
                    resumable_error(
                        err,
                        &format!(
                            "{spotify_requests} Spotify requests sent; playlists already fetched stay mirrored, rerun to fetch the rest"
                        ),
                        "spoticli sync",
                    )
                } else {
                    err
                }
            })?;

            let env = ResponseEnvelope {
                meta: simple_meta("sync.completed", started),
                data: serde_json::json!({
                    "spotify_requests": spotify_requests,
                    "request_estimate": {
                        "from_mirror": estimate_from_mirror,
                        "after_listing": estimate_after_listing,
                    },
                    "user_id": my_user,
                    "playlists_hydrated": playlists_hydrated,
                    "playlists_unchanged_skipped": playlists_skipped,
                    "playlists_restricted": playlists_restricted,
                    "playlists_no_longer_followed": playlists_forgotten,
                    "liked_items_fetched": liked_synced,
                    "liked_items_pruned": liked_pruned,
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
            recheck_genres,
            artist_budget,
        } => {
            let mut store = open_store(cli)?;
            let progress = std::io::IsTerminal::is_terminal(&std::io::stderr());
            let mut out_warnings = warnings.to_vec();
            let mut features_looked_up = 0usize;
            let mut features_found = 0usize;
            let mut artists_fetched = 0usize;
            let mut track_tag_updates = 0usize;
            let mut reccobeats_requests = 0u64;
            let mut spotify_requests = 0u64;
            let mut stopped: Option<SpotiError> = None;

            // Plan both phases before the first request: a recorded block on an upstream this
            // run needs fails it here, and the planned request counts are printed.
            let pending_features = if *skip_features {
                Vec::new()
            } else {
                store.pending_feature_lookups()?
            };
            if !pending_features.is_empty() {
                ensure_not_blocked(&store, RECCOBEATS)?;
            }
            if *recheck_genres {
                store.delete_meta(GENRES_UNAVAILABLE_KEY)?;
            }
            let mut genres_unavailable_since = store.get_meta(GENRES_UNAVAILABLE_KEY)?;
            let pending_artists = if *skip_genres {
                Vec::new()
            } else {
                store.pending_artist_lookups()?
            };
            // Each artist costs one catalog quota unit. The ledger says how many are left in
            // the rolling 24 h; `--artist-budget` can only lower that.
            let caps = DailyCaps::from_env()?;
            let usage = QuotaUsage::load(&store, auth::now_secs())?;
            let artist_lookups_today = usage.used(Some(QuotaBucket::Catalog));
            let artist_cap = caps.catalog.min(*artist_budget);
            let artists_planned: &[String] = if genres_unavailable_since.is_some() {
                &[]
            } else {
                let allowed = artist_cap
                    .saturating_sub(artist_lookups_today)
                    .min(caps.total.saturating_sub(usage.used(None)));
                let allowed = usize::try_from(allowed).unwrap_or(usize::MAX);
                &pending_artists[..pending_artists.len().min(allowed)]
            };
            let artist_lookups_deferred = pending_artists.len() - artists_planned.len();
            if let Some(since) = genres_unavailable_since
                .as_deref()
                .filter(|_| artist_lookups_deferred > 0)
            {
                out_warnings.push(format!(
                    "W_GENRES_UNAVAILABLE: genre phase skipped, {artist_lookups_deferred} artist lookups not sent: Spotify returned no genres for a full batch of {GENRE_PROBE_BATCH} artists on {since} (`spoticli enrich --recheck-genres` probes again)"
                ));
            } else if artist_lookups_deferred > 0 {
                out_warnings.push(format!(
                    "W_ARTIST_BUDGET: {artist_lookups_deferred} artist lookups deferred: the cap is {artist_cap} catalog units per 24 h and {artist_lookups_today} are used (rerun later; `spoticli doctor` shows the quota ledger)"
                ));
            }
            let session = if artists_planned.is_empty() {
                None
            } else {
                Some(live_session(cli, &store)?)
            };
            let batches = pending_features.len().div_ceil(RECCOBEATS_BATCH_LIMIT);
            let reccobeats_budget =
                request_budget(RECCOBEATS_BUDGET_ENV, RequestBudget::RECCOBEATS)?;
            // Genres count as unavailable when the mirror has never seen one and the first
            // full probe batch of artists Spotify knows comes back without any. Until a
            // genre is seen, the first request carries only the probe batch.
            let genres_seen_before = store.artists_with_genres()? > 0;
            let probe = if genres_seen_before {
                0
            } else {
                GENRE_PROBE_BATCH.min(artists_planned.len())
            };
            let artist_requests = usize::from(probe > 0)
                + (artists_planned.len() - probe).div_ceil(ARTISTS_BATCH_LIMIT);
            let estimate = RequestEstimate::new(
                &usage,
                caps,
                request_budget(SPOTIFY_BUDGET_ENV, RequestBudget::SPOTIFY)?,
                RequestNeed {
                    catalog_requests: artist_requests as u64,
                    catalog_units: artists_planned.len() as u64,
                    ..RequestNeed::default()
                },
            );
            let reccobeats_duration_s = paced_secs(batches as u64, reccobeats_budget);
            if batches > 0 || !artists_planned.is_empty() {
                eprintln!(
                    "spoticli enrich: plan: {batches} ReccoBeats requests (audio features, {RECCOBEATS_BATCH_LIMIT} tracks each), {} at {}; up to {} ({ARTISTS_BATCH_LIMIT} artists per request; stops after {GENRE_PROBE_BATCH} artists when genres come back empty)",
                    duration_text(reccobeats_duration_s),
                    budget_text(reccobeats_budget),
                    estimate.summary(),
                );
            }

            if !pending_features.is_empty() {
                let pending = &pending_features;
                let recco = ReccoBeatsClient::new(
                    std::env::var("RECCOBEATS_BASE_URL")
                        .unwrap_or_else(|_| RECCOBEATS_BASE_URL.to_owned()),
                )?
                .with_budget(reccobeats_budget)
                .with_rate_block_hook(rate_block_recorder(db_path(cli)));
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
                reccobeats_requests = recco.requests_sent();
                stopped = outcome.err();
            }

            if stopped.is_none()
                && let Some(session) = &session
            {
                let mut probed = 0usize;
                let mut probed_with_genres = 0usize;
                let outcome = block_on_async(async {
                    let mut rest = artists_planned;
                    while !rest.is_empty() {
                        // The first request is the probe: no more artists than the verdict
                        // needs. After it, full batches.
                        let size = if probed == 0 && !genres_seen_before {
                            GENRE_PROBE_BATCH
                        } else {
                            ARTISTS_BATCH_LIMIT
                        };
                        let (batch, tail) = rest.split_at(size.min(rest.len()));
                        rest = tail;
                        let fetched_at = utc_now_iso();
                        for (artist_id, info) in
                            batch.iter().zip(session.client.get_artists(batch).await?)
                        {
                            // `None`: unknown to the catalog. Record it so reruns skip it.
                            let (name, genres) = info.map_or_else(Default::default, |info| {
                                probed += 1;
                                probed_with_genres += usize::from(!info.genres.is_empty());
                                (info.name, info.genres)
                            });
                            track_tag_updates += store.record_artist_genres(
                                artist_id,
                                &name,
                                &genres,
                                &fetched_at,
                            )?;
                            artists_fetched += 1;
                        }
                        if !genres_seen_before
                            && probed_with_genres == 0
                            && probed >= GENRE_PROBE_BATCH
                        {
                            return Ok(true);
                        }
                        if progress {
                            eprintln!(
                                "spoticli enrich: artists {artists_fetched}/{}",
                                artists_planned.len()
                            );
                        }
                    }
                    Ok::<_, SpotiError>(false)
                })?;
                spotify_requests = session.client.requests_sent();
                match outcome {
                    Ok(true) => {
                        let since = utc_now_iso();
                        store.set_meta(GENRES_UNAVAILABLE_KEY, &since)?;
                        let not_sent = pending_artists.len() - artists_fetched;
                        let warning = format!(
                            "W_GENRES_UNAVAILABLE: Spotify returned no genres for the first {GENRE_PROBE_BATCH} artists, so the genre phase stopped and {not_sent} artist lookups were not sent; recorded `{GENRES_UNAVAILABLE_KEY}` so later runs skip it (`spoticli enrich --recheck-genres` probes again; `cluster` falls back to audio features)"
                        );
                        eprintln!("spoticli enrich: {warning}");
                        out_warnings.push(warning);
                        genres_unavailable_since = Some(since);
                    }
                    Ok(false) => {}
                    // The batch endpoint itself is refused. Single lookups are what ended
                    // in the 2026-12-09 block, so the genre phase stops instead.
                    Err(err) if matches!(err.code, ErrorCode::EScope | ErrorCode::ENotFound) => {
                        let warning = format!(
                            "W_ARTIST_BATCH_UNAVAILABLE: Spotify refused `GET /artists?ids=` ({}); the genre phase stopped after {artists_fetched} artists and sends no single lookups (`cluster` falls back to audio features)",
                            err.message
                        );
                        eprintln!("spoticli enrich: {warning}");
                        out_warnings.push(warning);
                    }
                    Err(err) => stopped = Some(err),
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
                return Err(resumable_error(
                    err,
                    &format!(
                        "progress saved: {features_found} tracks with features, {artists_fetched} artists fetched; {reccobeats_requests} ReccoBeats and {spotify_requests} Spotify requests sent; rerun to resume"
                    ),
                    "spoticli enrich",
                ));
            }
            let summary = store.triage()?;
            let env = ResponseEnvelope {
                meta: simple_meta("enrich.completed", started),
                data: serde_json::json!({
                    "reccobeats_requests": reccobeats_requests,
                    "spotify_requests": spotify_requests,
                    "request_estimate": {
                        "reccobeats_requests": batches,
                        "reccobeats_duration_s": reccobeats_duration_s,
                        "reccobeats_budget": budget_text(reccobeats_budget),
                        "spotify": estimate,
                    },
                    "genres_unavailable": genres_unavailable_since.is_some(),
                    "artist_lookups_deferred": artist_lookups_deferred,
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
                warnings: out_warnings,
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
                let env = ResponseEnvelope {
                    meta: simple_meta("history.imported", started),
                    data: import_history(&store, files)?,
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
        Command::Ls {
            tree,
            where_expr,
            limit,
            offset,
        } => {
            let store = open_store(cli)?;
            let mut lists = store.list_playlists()?;
            if let Some(q) = where_expr {
                let terms = parse_ls_where(q)?;
                lists.retain(|p| terms.iter().all(|term| term.matches(p)));
            }
            let selected_count = lists.len();
            let paginated = limit.is_some() || *offset > 0;
            let (shown_lists, next_cursor) = if paginated {
                let start = (*offset).min(selected_count);
                let end = match limit {
                    Some(lim) => start.saturating_add(*lim).min(selected_count),
                    None => selected_count,
                };
                let cursor = (end < selected_count).then(|| format!("off_{end}"));
                (lists[start..end].to_vec(), cursor)
            } else {
                (lists, None)
            };
            let mut next_steps = Vec::new();
            if let Some(cur) = &next_cursor {
                let next_off = cur.strip_prefix("off_").unwrap_or("0");
                let lim_flag = limit.map_or_else(String::new, |lim| format!(" --limit {lim}"));
                next_steps.push(NextStep {
                    action: "next_page".to_owned(),
                    cmd: format!("spoticli ls --offset {next_off}{lim_flag}"),
                    why: format!("view playlists beyond {next_off} of {selected_count}"),
                });
            }
            if *tree {
                let grouped = group_virtual_folders(&shown_lists);
                let meta = if paginated {
                    EnvelopeMeta {
                        v: 1,
                        kind: "ls.tree".to_owned(),
                        took_ms: started.elapsed().as_millis() as u64,
                        view: None,
                        set: None,
                        coverage: None,
                        selected: Some(selected_count),
                        shown: Some(shown_lists.len()),
                        next_cursor,
                    }
                } else {
                    simple_meta("ls.tree", started)
                };
                let env = ResponseEnvelope {
                    meta,
                    data: grouped,
                    warnings: warnings.to_vec(),
                    next_steps,
                };
                render_value(&env, format)
            } else {
                let shown_count = shown_lists.len();
                let env = ResponseEnvelope {
                    meta: EnvelopeMeta {
                        v: 1,
                        kind: "playlists".to_owned(),
                        took_ms: started.elapsed().as_millis() as u64,
                        view: None,
                        set: None,
                        coverage: None,
                        selected: Some(selected_count),
                        shown: Some(shown_count),
                        next_cursor,
                    },
                    data: shown_lists,
                    warnings: warnings.to_vec(),
                    next_steps,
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
        Command::Set {
            sub:
                SetCmd::Import {
                    file,
                    save_as,
                    provenance,
                    keep_unplayable,
                    offline,
                },
        } => {
            let name = save_as.strip_prefix("s:").ok_or_else(|| {
                SpotiError::new(ErrorCode::EBadArg, "expected --save-as s:<name>")
            })?;
            let raw = read_input_file(file)?;
            let mut store = open_store(cli)?;
            let source = provenance.as_deref().unwrap_or("URI manifest");
            let manifest = store.prepare_set(name, &raw)?;
            let ids = if *offline {
                &[][..]
            } else {
                &manifest.missing_ids
            };
            let (fetched, estimate, requests) = fetch_import_tracks(cli, &store, ids)?;
            let report =
                store.import_set(manifest, &fetched, source, &utc_now_iso(), *keep_unplayable)?;
            let mut meta = simple_meta("set.imported", started);
            meta.set = Some(save_as.clone());
            meta.selected = Some(report.accepted);
            render_value(
                &ResponseEnvelope {
                    meta,
                    data: serde_json::json!({
                        "set": save_as, "provenance": source, "accepted": report.accepted,
                        "fetched": report.fetched, "fetched_count": report.fetched.len(),
                        "offline": offline, "request_estimate": estimate, "spotify_requests": requests,
                        "duplicates": report.duplicates, "absent": report.absent,
                        "unplayable": report.unplayable,
                        "keep_unplayable": keep_unplayable,
                    }),
                    warnings: warnings.to_vec(),
                    next_steps: Vec::new(),
                },
                format,
            )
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
            assign,
            label,
        } => {
            let mut store = open_store(cli)?;
            let overrides = parse_cluster_assigns(assign)?;
            let label_overrides = parse_cluster_labels(label)?;

            let (run, rows) = if let RefKind::Cluster {
                run: existing_id,
                group: None,
            } = parse_ref(source).kind
            {
                let (orig_source, run_json) = store.load_cluster_run_json(existing_id)?;
                let mut run: ClusterRun = serde_json::from_str(&run_json).map_err(|err| {
                    SpotiError::new(
                        ErrorCode::EInternal,
                        format!("corrupt cluster run json: {err}"),
                    )
                })?;
                let rows = store.load_cluster_occurrences(existing_id, None)?;
                if !overrides.is_empty() || !label_overrides.is_empty() {
                    apply_cluster_overrides(&mut run, &rows, &overrides, &label_overrides)?;
                    persist_cluster_run(&mut store, existing_id, &orig_source, &run, &rows)?;
                }
                (run, rows)
            } else {
                let (_, _, rows) = store.load_source_occurrences(source)?;
                ensure_enriched(source, &rows)?;
                let seed_data = load_seed_playlists(&store, seeds.as_deref())?;
                let run_id = store.allocate_cluster_run_id()?;
                let mut run = cluster_occurrences(run_id, source, &rows, *k, &seed_data);
                if !overrides.is_empty() || !label_overrides.is_empty() {
                    apply_cluster_overrides(&mut run, &rows, &overrides, &label_overrides)?;
                }
                persist_cluster_run(&mut store, run_id, source, &run, &rows)?;
                (run, rows)
            };

            let boundary_prompts = ask_boundary.map(|lim| boundary_candidates(&run, &rows, lim));
            let mut next_steps = Vec::new();
            if let Some(first_card) = run.clusters.first() {
                next_steps.push(NextStep {
                    action: "inspect_cluster".to_owned(),
                    cmd: format!(
                        "spoticli items c:{}.{} --limit 10",
                        run.run_id, first_card.group
                    ),
                    why: "preview occurrences assigned to a cluster group".to_owned(),
                });
            }
            next_steps.push(NextStep {
                action: "compile_split".to_owned(),
                cmd: format!("spoticli split c:{}", run.run_id),
                why: "compile a verified Audition-Before-Retirement split plan".to_owned(),
            });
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
                next_steps,
            };
            render_value(&env, format)
        }
        Command::Split {
            source,
            k,
            seeds,
            prefix,
            full,
        } => {
            let mut store = open_store(cli)?;
            let (run, rows) = if let RefKind::Cluster {
                run: existing_id,
                group: None,
            } = parse_ref(source).kind
            {
                let (_, run_json) = store.load_cluster_run_json(existing_id)?;
                let run: ClusterRun = serde_json::from_str(&run_json).map_err(|err| {
                    SpotiError::new(
                        ErrorCode::EInternal,
                        format!("corrupt cluster run json: {err}"),
                    )
                })?;
                let rows = store.load_cluster_occurrences(existing_id, None)?;
                (run, rows)
            } else {
                let (_, _, rows) = store.load_source_occurrences(source)?;
                ensure_enriched(source, &rows)?;
                let seed_data = load_seed_playlists(&store, seeds.as_deref())?;
                let run_id = store.allocate_cluster_run_id()?;
                let run = cluster_occurrences(run_id, source, &rows, *k, &seed_data);
                persist_cluster_run(&mut store, run_id, source, &run, &rows)?;
                (run, rows)
            };
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_split_plan(plan_id, &run, &rows, prefix))
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let (data, full_step) = render_plan_data(&plan, *full)?;
            let mut next_steps = vec![NextStep {
                action: "apply".to_owned(),
                cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                why: "execute verified split plan (keeps source intact for audition)".to_owned(),
            }];
            if let Some(step) = full_step {
                next_steps.push(step);
            }
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data,
                warnings: warnings.to_vec(),
                next_steps,
            };
            render_value(&env, format)
        }
        Command::Create {
            name,
            from,
            description,
            public,
            full,
        } => {
            let mut store = open_store(cli)?;
            let rows = match from {
                Some(src) => store.load_source_occurrences(src)?.2,
                None => Vec::new(),
            };
            let source_label = from.as_deref().unwrap_or("(empty)");
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_create_playlist_plan(
                    plan_id,
                    name,
                    description.as_deref(),
                    *public,
                    source_label,
                    &rows,
                )?)
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let (data, full_step) = render_plan_data(&plan, *full)?;
            let mut next_steps = vec![NextStep {
                action: "apply".to_owned(),
                cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                why: "create the playlist and verify added items".to_owned(),
            }];
            if let Some(step) = full_step {
                next_steps.push(step);
            }
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data,
                warnings: warnings.to_vec(),
                next_steps,
            };
            render_value(&env, format)
        }
        Command::Add { source, to, full } => {
            let mut store = open_store(cli)?;
            let target = store.resolve_playlist(to)?;
            let target_occs = store.load_playlist_occurrences(&target)?;
            let (_, _, src_rows) = store.load_source_occurrences(source)?;
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_add_items_plan(
                    plan_id,
                    &target,
                    target_occs.len(),
                    source,
                    &src_rows,
                )?)
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let (data, full_step) = render_plan_data(&plan, *full)?;
            let mut next_steps = vec![NextStep {
                action: "apply".to_owned(),
                cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                why: "append items with snapshot guard and readback verification".to_owned(),
            }];
            if let Some(step) = full_step {
                next_steps.push(step);
            }
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data,
                warnings: warnings.to_vec(),
                next_steps,
            };
            render_value(&env, format)
        }
        Command::Move {
            occurrences,
            from,
            to,
            full,
        } => {
            let mut store = open_store(cli)?;
            let src_pl = store.resolve_playlist(from)?;
            let dst_pl = store.resolve_playlist(to)?;
            let src_occs = store.load_playlist_occurrences(&src_pl)?;
            let dst_occs = store.load_playlist_occurrences(&dst_pl)?;
            let move_set: HashSet<String> = occurrences.iter().cloned().collect();
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_move_items_plan(
                    plan_id,
                    &src_pl,
                    &src_occs,
                    &move_set,
                    &dst_pl,
                    dst_occs.len(),
                )?)
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let (data, full_step) = render_plan_data(&plan, *full)?;
            let mut next_steps = vec![NextStep {
                action: "apply".to_owned(),
                cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                why: "copy & verify into destination before removing from source".to_owned(),
            }];
            if let Some(step) = full_step {
                next_steps.push(step);
            }
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data,
                warnings: warnings.to_vec(),
                next_steps,
            };
            render_value(&env, format)
        }
        Command::Rename {
            playlist,
            name,
            description,
            public,
        } => {
            let mut store = open_store(cli)?;
            let pl = store.resolve_playlist(playlist)?;
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_rename_playlist_plan(
                    plan_id,
                    &pl,
                    name.as_deref(),
                    description.as_deref(),
                    *public,
                )?)
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let (data, _) = render_plan_data(&plan, false)?;
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data,
                warnings: warnings.to_vec(),
                next_steps: vec![NextStep {
                    action: "apply".to_owned(),
                    cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                    why: "update playlist details (`spoticli run undo <run>` restores them)"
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
            full,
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
            let (data, full_step) = render_plan_data(&plan, *full)?;
            let mut next_steps = vec![NextStep {
                action: "apply".to_owned(),
                cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                why: "apply occurrence-safe deduplication plan".to_owned(),
            }];
            if let Some(step) = full_step {
                next_steps.push(step);
            }
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data,
                warnings: warnings.to_vec(),
                next_steps,
            };
            render_value(&env, format)
        }
        Command::Rm {
            occurrences,
            from,
            orphans,
            full,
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
            let (data, full_step) = render_plan_data(&plan, *full)?;
            let mut next_steps = vec![NextStep {
                action: "apply".to_owned(),
                cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                why: "apply occurrence-safe removal plan".to_owned(),
            }];
            if let Some(step) = full_step {
                next_steps.push(step);
            }
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data,
                warnings: warnings.to_vec(),
                next_steps,
            };
            render_value(&env, format)
        }
        Command::Sort { playlist, by, full } => {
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
            let (data, full_step) = render_plan_data(&plan, *full)?;
            let mut next_steps = vec![NextStep {
                action: "apply".to_owned(),
                cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                why: "execute minimal LIS range-move reorder preserving added_at".to_owned(),
            }];
            if let Some(step) = full_step {
                next_steps.push(step);
            }
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data,
                warnings: warnings.to_vec(),
                next_steps,
            };
            render_value(&env, format)
        }
        Command::Unlike { .. } | Command::SaveAlbum { .. } => {
            let mut store = open_store(cli)?;
            let mut out_warnings = warnings.to_vec();
            let mut seen = HashSet::new();
            let (source, risk, steps, held) = match cmd {
                Command::Unlike {
                    source,
                    allow_unplayable,
                } => {
                    let homes = store.permanent_homes()?;
                    let (_, coverage, rows) = store.load_source_occurrences(source)?;
                    if coverage != Coverage::Complete {
                        return Err(SpotiError::new(
                            ErrorCode::EStale,
                            "unlike requires a complete source",
                        ));
                    }
                    let mut accepted = Vec::new();
                    let mut held = 0;
                    for row in rows {
                        let Some(uri) = row
                            .uri
                            .filter(|u| row.liked && u.starts_with("spotify:track:"))
                        else {
                            held += 1;
                            continue;
                        };
                        if !seen.insert(uri.clone())
                            || (!allow_unplayable && row.playable == Some(false))
                        {
                            held += 1;
                            continue;
                        }
                        let home = homes.get(&uri).ok_or_else(|| {
                            SpotiError::new(
                                ErrorCode::EWouldOrphan,
                                format!(
                                    "{uri} has no exact owned playlist or verified saved album home"
                                ),
                            )
                        })?;
                        accepted.push((uri, home.clone()));
                    }
                    let steps = accepted
                        .chunks(LIBRARY_URIS_BATCH_LIMIT)
                        .map(|batch| {
                            let (uris, homes) = batch.iter().cloned().unzip();
                            PlanStep::UnlikeTracks {
                                uris,
                                homes,
                                allow_unplayable: *allow_unplayable,
                            }
                        })
                        .collect();
                    (source.as_str(), "unlike", steps, held)
                }
                Command::SaveAlbum { uris } => {
                    let mut albums = Vec::new();
                    for uri in uris {
                        if !uri.strip_prefix("spotify:album:").is_some_and(|id| {
                            !id.is_empty() && id.bytes().all(|b| b.is_ascii_alphanumeric())
                        }) {
                            return Err(SpotiError::new(
                                ErrorCode::EBadArg,
                                format!("invalid album URI: {uri}"),
                            ));
                        }
                        if seen.insert(uri.clone()) {
                            albums.push(uri.clone());
                        }
                    }
                    let steps = albums
                        .chunks(LIBRARY_URIS_BATCH_LIMIT)
                        .map(|batch| PlanStep::SaveAlbums {
                            uris: batch.to_vec(),
                        })
                        .collect();
                    ("albums", "save_albums", steps, uris.len() - albums.len())
                }
                _ => unreachable!(),
            };
            if held > 0 {
                out_warnings.push(format!("{held} duplicate or ineligible entries excluded"));
            }
            let plan = store.compile_and_save_plan(&utc_now_iso(), |id| {
                encode_compiled_plan(spoticli_tx::library_plan(id, source, risk, steps, held)?)
            })?;
            render_value(
                &ResponseEnvelope {
                    meta: simple_meta("plan.compiled", started),
                    data: &plan,
                    warnings: out_warnings,
                    next_steps: vec![NextStep {
                        action: "review".to_owned(),
                        cmd: format!("spoticli plan show {}", plan.plan_id),
                        why: "review exact membership, digest and quota before applying".to_owned(),
                    }],
                },
                format,
            )
        }
        Command::Unfollow {
            playlists,
            orphans,
            full,
        } => {
            let mut store = open_store(cli)?;
            let policy = OrphanPolicy::parse_str(orphans)?;
            let mut extra_warnings = warnings.to_vec();
            let mut targets = Vec::with_capacity(playlists.len());
            for raw in playlists {
                let pl = store.resolve_playlist(raw)?;
                let occs = if pl.coverage == Coverage::Restricted {
                    extra_warnings.push(format!(
                        "restricted playlist `{}` ({}) items could not be inspected before unfollow",
                        pl.name, pl.short_ref
                    ));
                    Vec::new()
                } else {
                    store.load_playlist_occurrences(&pl)?
                };
                targets.push((pl, occs));
            }
            let plan = store.compile_and_save_plan(&utc_now_iso(), |plan_id| {
                encode_compiled_plan(compile_unfollow_plan(plan_id, &targets, policy)?)
            })?;
            let plan_id = plan.plan_id.clone();
            let digest = plan.digest.clone();
            let (data, full_step) = render_plan_data(&plan, *full)?;
            let mut next_steps = vec![NextStep {
                action: "apply".to_owned(),
                cmd: format!("spoticli plan apply {plan_id} --expect {digest}"),
                why: "unfollow the playlists (`spoticli run undo <run>` re-follows them)"
                    .to_owned(),
            }];
            if let Some(step) = full_step {
                next_steps.push(step);
            }
            let env = ResponseEnvelope {
                meta: simple_meta("plan.compiled", started),
                data,
                warnings: extra_warnings,
                next_steps,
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
                PlanCmd::Show { plan_id, full } => {
                    let (_, json_str) = store.load_plan_json(plan_id)?;
                    let plan: CompiledPlan = serde_json::from_str(&json_str).map_err(|err| {
                        SpotiError::new(ErrorCode::EInternal, format!("corrupt plan json: {err}"))
                    })?;
                    let (mut data, full_step) = render_plan_data(&plan, *full)?;
                    // What `plan apply` would cost now: requests, duration, daily quota.
                    let mut out_warnings = warnings.to_vec();
                    let estimate = plan_estimate(&store, &plan, |_| false, &mut out_warnings)?;
                    if let Some(fields) = data.as_object_mut() {
                        fields.insert(
                            "request_estimate".to_owned(),
                            serde_json::to_value(&estimate).map_err(|err| {
                                SpotiError::new(
                                    ErrorCode::EInternal,
                                    format!("encode estimate: {err}"),
                                )
                            })?,
                        );
                    }
                    let next_steps = full_step.into_iter().collect();
                    let env = ResponseEnvelope {
                        meta: simple_meta("plan.show", started),
                        data,
                        warnings: out_warnings,
                        next_steps,
                    };
                    render_value(&env, format)
                }
                PlanCmd::Check { plan_id, expect } => {
                    let (_, json_str) = store.load_plan_json(plan_id)?;
                    let plan: CompiledPlan = serde_json::from_str(&json_str).map_err(|err| {
                        SpotiError::new(ErrorCode::EInternal, format!("corrupt plan json: {err}"))
                    })?;
                    verify_expected_digest(&plan, expect.as_deref().unwrap_or(&plan.digest))?;
                    check_plan_inputs(&store, &plan, None)?;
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
                    check_plan_inputs(&store, &plan, None)?;

                    // Before the first request: what the plan costs, against the window
                    // budget and the daily caps. A plan that fits after a wait is refused
                    // here; a plan larger than one day runs in daily slices.
                    let mut out_warnings = warnings.to_vec();
                    let estimate = plan_estimate(&store, &plan, |_| false, &mut out_warnings)?;
                    estimate.refuse_if_waiting_helps("plan apply")?;
                    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
                        eprintln!("spoticli plan apply: {}", estimate.summary());
                    }

                    let mut port =
                        SpotifyRemotePort::new(live_session(cli, &store)?, &store, &plan)?;
                    let run_id = next_run_id(&store)?;
                    let mut run = RunRecord::new(run_id.clone(), &plan);

                    execute_and_refresh(
                        &mut store,
                        &mut port,
                        &plan,
                        &mut run,
                        &[],
                        &mut out_warnings,
                    )?;

                    let env = ResponseEnvelope {
                        meta: simple_meta("plan.applied", started),
                        data: run_data(&run, &estimate, port.client.requests_sent())?,
                        warnings: out_warnings,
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

                    // The same guard as `plan apply`, for the steps that are still open.
                    let mut out_warnings = warnings.to_vec();
                    let confirmed: Vec<bool> = run
                        .step_states
                        .iter()
                        .map(|state| matches!(state, StepState::Confirmed { .. }))
                        .collect();
                    verify_expected_digest(&plan, &run.plan_digest)?;
                    check_plan_inputs(&store, &plan, Some(&run))?;
                    let estimate = plan_estimate(
                        &store,
                        &plan,
                        |idx| confirmed.get(idx).copied().unwrap_or(false),
                        &mut out_warnings,
                    )?;
                    estimate.refuse_if_waiting_helps("run resume")?;
                    if std::io::IsTerminal::is_terminal(&std::io::stderr()) {
                        eprintln!("spoticli run resume: {}", estimate.summary());
                    }

                    let mut port =
                        SpotifyRemotePort::new(live_session(cli, &store)?, &store, &plan)?;

                    execute_and_refresh(
                        &mut store,
                        &mut port,
                        &plan,
                        &mut run,
                        &confirmed,
                        &mut out_warnings,
                    )?;

                    let env = ResponseEnvelope {
                        meta: simple_meta("run.resumed", started),
                        data: run_data(&run, &estimate, port.client.requests_sent())?,
                        warnings: out_warnings,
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

                    for (step, state) in orig_plan.steps.iter().zip(&run.step_states) {
                        if matches!(state, StepState::Confirmed { .. }) {
                            check_step_playlist(&store, step, Some(&run))?;
                        }
                    }
                    let undo_plan = store.compile_and_save_plan(&utc_now_iso(), |undo_id| {
                        encode_compiled_plan(compile_undo_plan(undo_id, &run, &orig_plan)?)
                    })?;
                    let undo_id = undo_plan.plan_id.clone();
                    let digest = undo_plan.digest.clone();
                    let (data, full_step) = render_plan_data(&undo_plan, false)?;
                    let mut next_steps = vec![NextStep {
                        action: "apply_undo".to_owned(),
                        cmd: format!("spoticli plan apply {undo_id} --expect {digest}"),
                        why: "execute compensating undo plan".to_owned(),
                    }];
                    if let Some(step) = full_step {
                        next_steps.push(step);
                    }

                    let env = ResponseEnvelope {
                        meta: simple_meta("plan.undo_compiled", started),
                        data,
                        warnings: warnings.to_vec(),
                        next_steps,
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

fn check_step_playlist(store: &Store, step: &PlanStep, run: Option<&RunRecord>) -> Result<()> {
    let id = match step {
        PlanStep::AppendItemsToPlaylist { playlist_id, .. }
        | PlanStep::UpdatePlaylistDetails { playlist_id, .. }
        | PlanStep::DeleteUriFromPlaylist { playlist_id, .. }
        | PlanStep::ReinsertSurvivedDuplicates { playlist_id, .. }
        | PlanStep::LisRangeReorder { playlist_id, .. }
        | PlanStep::UnfollowPlaylist { playlist_id, .. }
        | PlanStep::FollowPlaylist { playlist_id, .. } => playlist_id,
        PlanStep::AddItemsAndVerify { target, .. } => target,
        PlanStep::CreatePrivatePlaylist { temp_ref, .. } => temp_ref,
        _ => return Ok(()),
    };
    store.ensure_playlist_observed(run.and_then(|r| r.resolved_refs.get(id)).unwrap_or(id))
}

fn check_plan_inputs(store: &Store, plan: &CompiledPlan, run: Option<&RunRecord>) -> Result<()> {
    spoticli_tx::check_home_retirements(plan)?;
    let mut current = None;
    for (idx, step) in plan.steps.iter().enumerate() {
        if matches!(
            run.and_then(|r| r.step_states.get(idx)),
            Some(StepState::Confirmed { .. })
        ) {
            continue;
        }
        check_step_playlist(store, step, run)?;
        match step {
            PlanStep::UnsaveAlbums { uris } => {
                for uri in uris {
                    store.ensure_album_removable(uri)?;
                }
            }
            PlanStep::UnlikeTracks {
                uris,
                homes,
                allow_unplayable,
            } => {
                let (available, liked) = if let Some(data) = current.as_ref() {
                    data
                } else {
                    let liked: BTreeMap<_, _> = store
                        .load_liked_occurrences()?
                        .into_iter()
                        .filter_map(|row| Some((row.uri?, row.playable)))
                        .collect();
                    current.insert((store.permanent_homes()?, liked))
                };
                for (track, home) in uris.iter().zip(homes) {
                    if available.get(track) != Some(home) {
                        return Err(SpotiError::new(
                            ErrorCode::EWouldOrphan,
                            format!("home changed for {track}"),
                        ));
                    }
                    if liked
                        .get(track)
                        .is_none_or(|playable| !allow_unplayable && *playable == Some(false))
                    {
                        return Err(SpotiError::new(
                            ErrorCode::EStale,
                            format!("like or playability changed for {track}"),
                        ));
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

fn render_plan_data(
    plan: &CompiledPlan,
    full: bool,
) -> Result<(serde_json::Value, Option<NextStep>)> {
    let mut val = serde_json::to_value(plan).map_err(|err| {
        SpotiError::new(
            ErrorCode::EInternal,
            format!("plan serialization failed: {err}"),
        )
    })?;
    if full {
        return Ok((val, None));
    }

    let mut truncated = false;
    if let Some(steps) = val
        .get_mut("steps")
        .and_then(serde_json::Value::as_array_mut)
    {
        for step in steps {
            let Some(obj) = step.as_object_mut() else {
                continue;
            };
            for (field, total_key, trunc_key) in [
                ("uris", "uris_total", "uris_truncated"),
                ("moves", "moves_total", "moves_truncated"),
                ("items", "items_total", "items_truncated"),
            ] {
                let total = obj
                    .get(field)
                    .and_then(serde_json::Value::as_array)
                    .map(Vec::len);
                if let Some(total) = total
                    && total > PLAN_COMPACT_THRESHOLD
                {
                    if let Some(arr) = obj.get_mut(field).and_then(serde_json::Value::as_array_mut)
                    {
                        arr.truncate(PLAN_COMPACT_PREVIEW);
                    }
                    obj.insert(total_key.to_owned(), serde_json::json!(total));
                    obj.insert(trunc_key.to_owned(), serde_json::json!(true));
                    truncated = true;
                }
            }
        }
    }

    let full_step = truncated.then(|| NextStep {
        action: "show_full_plan".to_owned(),
        cmd: format!("spoticli plan show {} --full", plan.plan_id),
        why: "view full untruncated plan steps".to_owned(),
    });
    Ok((val, full_step))
}

fn persist_cluster_run(
    store: &mut Store,
    run_id: u64,
    source_desc: &str,
    run: &ClusterRun,
    rows: &[OccurrenceRow],
) -> Result<()> {
    let payload_json = serde_json::to_string(run).map_err(|err| {
        SpotiError::new(
            ErrorCode::EInternal,
            format!("encode cluster run failed: {err}"),
        )
    })?;
    let members: Vec<(usize, &OccurrenceRow)> = rows
        .iter()
        .map(|row| (run.assignments.get(&row.occ).copied().unwrap_or(0), row))
        .collect();
    store.save_cluster_run(run_id, source_desc, &payload_json, &utc_now_iso(), &members)
}

fn parse_cluster_assigns(raw: &[String]) -> Result<Vec<(String, usize)>> {
    let mut out = Vec::with_capacity(raw.len());
    for entry in raw {
        let Some((occ, grp_raw)) = entry.split_once('=') else {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!(
                    "invalid `--assign` value `{entry}` (expected `<occ>=<group>`, e.g. `v1/4=2`)"
                ),
            )
            .with_fix("spoticli cluster c:1 --assign v1/4=2"));
        };
        let occ = occ.trim();
        let grp = grp_raw.trim().parse::<usize>().map_err(|_| {
            SpotiError::new(
                ErrorCode::EBadArg,
                format!(
                    "invalid group index in `--assign {entry}` (expected non-negative integer)"
                ),
            )
            .with_fix("spoticli cluster c:1 --assign v1/4=2")
        })?;
        if occ.is_empty() {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("empty occurrence ID in `--assign {entry}`"),
            )
            .with_fix("spoticli cluster c:1 --assign v1/4=2"));
        }
        out.push((occ.to_owned(), grp));
    }
    Ok(out)
}

fn parse_cluster_labels(raw: &[String]) -> Result<BTreeMap<usize, String>> {
    let mut out = BTreeMap::new();
    for entry in raw {
        let Some((grp_raw, name_raw)) = entry.split_once('=') else {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("invalid `--label` value `{entry}` (expected `<group>=<name>`, e.g. `1=French House`)"),
            )
            .with_fix("spoticli cluster c:1 --label \"1=French House\""));
        };
        let grp = grp_raw.trim().parse::<usize>().map_err(|_| {
            SpotiError::new(
                ErrorCode::EBadArg,
                format!("invalid group index in `--label {entry}` (expected positive integer)"),
            )
            .with_fix("spoticli cluster c:1 --label \"1=French House\"")
        })?;
        let name = name_raw.trim();
        if grp == 0 || name.is_empty() {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!(
                    "invalid `--label {entry}` (group must be >= 1 and label must not be empty)"
                ),
            )
            .with_fix("spoticli cluster c:1 --label \"1=French House\""));
        }
        out.insert(grp, name.to_owned());
    }
    Ok(out)
}

#[derive(Debug)]
enum LsItemsMatch {
    Eq(usize),
    Gt(usize),
    Ge(usize),
    Lt(usize),
    Le(usize),
    Range(usize, usize),
}

impl LsItemsMatch {
    const fn matches(&self, count: usize) -> bool {
        match *self {
            Self::Eq(n) => count == n,
            Self::Gt(n) => count > n,
            Self::Ge(n) => count >= n,
            Self::Lt(n) => count < n,
            Self::Le(n) => count <= n,
            Self::Range(low, high) => count >= low && count <= high,
        }
    }
}

#[derive(Debug)]
enum LsPredicate {
    Owned(bool),
    Collab(bool),
    Public(bool),
    Coverage(String),
    Owner(String),
    Name(String),
    Items(LsItemsMatch),
    Text(String),
}

#[derive(Debug)]
struct LsTerm {
    negated: bool,
    pred: LsPredicate,
}

impl LsTerm {
    fn matches(&self, pl: &PlaylistRecord) -> bool {
        let hit = match &self.pred {
            LsPredicate::Owned(val) => pl.owned_by_me == *val,
            LsPredicate::Collab(val) => pl.collaborative == *val,
            LsPredicate::Public(val) => pl.public == Some(*val),
            LsPredicate::Coverage(cov) => pl.coverage.as_str() == cov.as_str(),
            LsPredicate::Owner(sub) => pl.owner_id.to_ascii_lowercase().contains(sub),
            LsPredicate::Name(sub) => pl.name.to_ascii_lowercase().contains(sub),
            LsPredicate::Items(matcher) => pl.item_count.is_some_and(|c| matcher.matches(c)),
            LsPredicate::Text(sub) => {
                pl.name.to_ascii_lowercase().contains(sub)
                    || pl.description.to_ascii_lowercase().contains(sub)
            }
        };
        if self.negated { !hit } else { hit }
    }
}

fn parse_ls_where(raw: &str) -> Result<Vec<LsTerm>> {
    let mut terms = Vec::new();
    let mut chars = raw.chars().peekable();

    while let Some(&ch) = chars.peek() {
        if ch.is_whitespace() {
            chars.next();
            continue;
        }
        let mut negated = false;
        if ch == '-' {
            chars.next();
            if chars.peek().is_some_and(|c| !c.is_whitespace()) {
                negated = true;
            } else {
                terms.push(LsTerm {
                    negated: false,
                    pred: LsPredicate::Text("-".to_owned()),
                });
                continue;
            }
        }
        let whole_quoted = chars.peek() == Some(&'"');
        let mut buf = String::new();
        let mut in_quotes = false;
        while let Some(&c) = chars.peek() {
            if in_quotes && c == '\\' {
                chars.next();
                if let Some(&escaped) = chars.peek() {
                    buf.push(escaped);
                    chars.next();
                } else {
                    buf.push('\\');
                }
                continue;
            }
            if c == '"' {
                in_quotes = !in_quotes;
                chars.next();
                continue;
            }
            if !in_quotes && c.is_whitespace() {
                break;
            }
            buf.push(c);
            chars.next();
        }
        if in_quotes {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                "unterminated double quote in `ls --where` expression",
            )
            .with_fix("spoticli ls --where \"owned:true name:\\\"French House\\\"\""));
        }
        if buf.is_empty() {
            continue;
        }
        let pred = parse_ls_predicate(&buf, whole_quoted)?;
        terms.push(LsTerm { negated, pred });
    }

    Ok(terms)
}

fn parse_ls_predicate(token: &str, whole_quoted: bool) -> Result<LsPredicate> {
    if !whole_quoted && let Some((raw_key, raw_val)) = token.split_once(':') {
        let key = raw_key.to_ascii_lowercase();
        match key.as_str() {
            "owned" => return Ok(LsPredicate::Owned(parse_ls_bool("owned", raw_val)?)),
            "collab" | "collaborative" => {
                return Ok(LsPredicate::Collab(parse_ls_bool(&key, raw_val)?));
            }
            "public" => return Ok(LsPredicate::Public(parse_ls_bool("public", raw_val)?)),
            "coverage" => {
                let cov = raw_val.trim().to_ascii_lowercase();
                if matches!(
                    cov.as_str(),
                    "complete" | "restricted" | "unobserved" | "partial"
                ) {
                    return Ok(LsPredicate::Coverage(cov));
                }
                return Err(SpotiError::new(
                    ErrorCode::EBadArg,
                    format!(
                        "invalid `coverage:` value `{raw_val}` (expected complete|restricted|unobserved|partial)"
                    ),
                )
                .with_fix("spoticli ls --where coverage:complete"));
            }
            "owner" => return Ok(LsPredicate::Owner(raw_val.to_ascii_lowercase())),
            "name" => return Ok(LsPredicate::Name(raw_val.to_ascii_lowercase())),
            "items" => return Ok(LsPredicate::Items(parse_ls_items_match(raw_val)?)),
            _ => {}
        }
    }
    Ok(LsPredicate::Text(token.to_ascii_lowercase()))
}

fn parse_ls_bool(field: &str, raw: &str) -> Result<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "true" => Ok(true),
        "false" => Ok(false),
        other => Err(SpotiError::new(
            ErrorCode::EBadArg,
            format!("invalid `{field}:` boolean `{other}` (expected true|false)"),
        )
        .with_fix(format!("spoticli ls --where {field}:true"))),
    }
}

fn parse_ls_items_match(raw: &str) -> Result<LsItemsMatch> {
    let trimmed = raw.trim();
    let parse_num = |s: &str| {
        s.trim().parse::<usize>().map_err(|_| {
            SpotiError::new(
                ErrorCode::EBadArg,
                format!("invalid `items:` filter `{raw}` (expected >N, >=N, <N, <=N, =N, or A..B)"),
            )
            .with_fix("spoticli ls --where \"items:>20\"")
        })
    };
    if let Some((a, b)) = trimmed.split_once("..") {
        let low = parse_num(a)?;
        let high = parse_num(b)?;
        if low > high {
            return Err(SpotiError::new(
                ErrorCode::EBadArg,
                format!("inverted `items:` range `{raw}` ({low} > {high})"),
            )
            .with_fix(format!("spoticli ls --where \"items:{high}..{low}\"")));
        }
        return Ok(LsItemsMatch::Range(low, high));
    }
    if let Some(rest) = trimmed.strip_prefix(">=") {
        return Ok(LsItemsMatch::Ge(parse_num(rest)?));
    }
    if let Some(rest) = trimmed.strip_prefix("<=") {
        return Ok(LsItemsMatch::Le(parse_num(rest)?));
    }
    if let Some(rest) = trimmed.strip_prefix('>') {
        return Ok(LsItemsMatch::Gt(parse_num(rest)?));
    }
    if let Some(rest) = trimmed.strip_prefix('<') {
        return Ok(LsItemsMatch::Lt(parse_num(rest)?));
    }
    if let Some(rest) = trimmed.strip_prefix('=') {
        return Ok(LsItemsMatch::Eq(parse_num(rest)?));
    }
    Ok(LsItemsMatch::Eq(parse_num(trimmed)?))
}

fn serialize_clap_arg(arg: &clap::Arg) -> serde_json::Value {
    let default_val = arg
        .get_default_values()
        .first()
        .and_then(|v| v.to_str())
        .map(str::to_owned);
    serde_json::json!({
        "id": arg.get_id().as_str(),
        "long": arg.get_long(),
        "short": arg.get_short().map(|c| c.to_string()),
        "positional": arg.is_positional(),
        "required": arg.is_required_set(),
        "default": default_val,
        "help": arg.get_help().map(ToString::to_string).unwrap_or_default(),
    })
}

fn serialize_clap_subcommand(cmd: &clap::Command) -> serde_json::Value {
    let name = cmd.get_name().to_owned();
    let about = cmd.get_about().map(ToString::to_string).unwrap_or_default();
    let usage = {
        let mut cloned = cmd.clone();
        let raw = cloned.render_usage().to_string();
        raw.strip_prefix("Usage: ")
            .unwrap_or(&raw)
            .trim()
            .to_owned()
    };
    let args: Vec<serde_json::Value> = cmd
        .get_arguments()
        .filter(|a| {
            !a.is_hide_set()
                && !a.is_global_set()
                && a.get_id() != "help"
                && a.get_id() != "version"
        })
        .map(serialize_clap_arg)
        .collect();
    let subcommands: Vec<serde_json::Value> = cmd
        .get_subcommands()
        .filter(|s| s.get_name() != "help")
        .map(|s| {
            let sub_usage = {
                let mut cloned = s.clone();
                let raw = cloned.render_usage().to_string();
                raw.strip_prefix("Usage: ")
                    .unwrap_or(&raw)
                    .trim()
                    .to_owned()
            };
            let sub_args: Vec<serde_json::Value> = s
                .get_arguments()
                .filter(|a| {
                    !a.is_hide_set()
                        && !a.is_global_set()
                        && a.get_id() != "help"
                        && a.get_id() != "version"
                })
                .map(serialize_clap_arg)
                .collect();
            serde_json::json!({
                "name": s.get_name(),
                "about": s.get_about().map(ToString::to_string).unwrap_or_default(),
                "usage": sub_usage,
                "args": sub_args,
            })
        })
        .collect();
    let mut obj = serde_json::json!({
        "name": name,
        "about": about,
        "usage": usage,
        "args": args,
        "examples": examples_for_command(&name),
    });
    if !subcommands.is_empty()
        && let Some(map) = obj.as_object_mut()
    {
        map.insert(
            "subcommands".to_owned(),
            serde_json::Value::Array(subcommands),
        );
    }
    obj
}

fn group_virtual_folders<'a>(
    playlists: &'a [PlaylistRecord],
) -> BTreeMap<String, Vec<&'a PlaylistRecord>> {
    let mut tree: BTreeMap<String, Vec<&'a PlaylistRecord>> = BTreeMap::new();
    for pl in playlists {
        let candidate = if let Some(rest) = pl.name.strip_prefix('[')
            && let Some((grp, _)) = rest.split_once(']')
        {
            Some(grp.trim())
        } else if let Some((grp, _)) = pl.name.split_once(" / ") {
            Some(grp.trim())
        } else if let Some((grp, _)) = pl.name.split_once(" \u{00b7} ") {
            Some(grp.trim())
        } else {
            None
        };
        let folder = candidate
            .filter(|g| !g.is_empty())
            .map_or_else(|| "(root)".to_owned(), str::to_owned);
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

fn format_error(err: &SpotiError, format: OutputFormat, warnings: &[String]) -> CliOutput {
    let mut env = serde_json::json!({
        "error": err.to_envelope(),
    });
    if !warnings.is_empty()
        && let Some(map) = env.as_object_mut()
    {
        map.insert("warnings".to_owned(), serde_json::json!(warnings));
    }
    let rendered = render_value(&env, format).unwrap_or_else(|_| format!("error: {}", err.message));
    let stderr = if format.resolve() == OutputFormat::Human && !warnings.is_empty() {
        let warn_lines = warnings
            .iter()
            .map(|w| format!("warning: {w}"))
            .collect::<Vec<_>>()
            .join("\n");
        format!("{rendered}\n{warn_lines}\n")
    } else {
        format!("{rendered}\n")
    };
    CliOutput {
        stdout: String::new(),
        stderr,
        exit_code: err.code.exit_code(),
    }
}

pub fn seed_demo_store(path: &Path) -> Result<()> {
    let _ = parse_query("bpm:120..130")?;
    let _ = Store::open(path)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const HOUR: u64 = QUOTA_HOUR_SECS;
    const DAY: u64 = limits::DAILY_WINDOW_SECS;

    /// The quota ledger depends on the clock, and the binary reads the system clock. This
    /// test drives the real store and ledger code with chosen times instead.
    #[test]
    fn quota_ledger_counts_a_rolling_24_hours_and_says_when_a_run_fits() {
        let db = std::env::temp_dir().join(format!(
            "spoticli_quota_ledger_{}_{}.sqlite3",
            std::process::id(),
            auth::now_secs()
        ));
        let store = Store::open(&db).expect("open test mirror");
        let caps = DailyCaps::BUILT_IN;
        let (write, read) = (QuotaBucket::Write.as_str(), QuotaBucket::Read.as_str());
        let add = |bucket, hour, units| {
            store
                .add_quota_units(QUOTA_UPSTREAM, bucket, hour, units)
                .expect("count units");
        };
        let at = |now| QuotaUsage::load(&store, now).expect("load ledger");

        // 250 writes in hour 0 (two counts into one counter), 50 writes and 200 reads in hour 5.
        let t0 = 1_800_000_000 / HOUR * HOUR;
        add(write, t0, 200);
        add(write, t0, 50);
        add(write, t0 + 5 * HOUR, 50);
        add(read, t0 + 5 * HOUR, 200);

        // Hour 6: the write cap of 300 is full; the total cap of 600 has room for 100.
        let usage = at(t0 + 6 * HOUR);
        assert_eq!(usage.used(Some(QuotaBucket::Write)), 300);
        assert_eq!(usage.used(None), 500);
        assert_eq!(
            usage.wait_secs(Some(QuotaBucket::Write), caps.write, 1),
            19 * HOUR,
            "one more write fits when hour 0 is 24 h old"
        );
        assert_eq!(
            usage.wait_secs(Some(QuotaBucket::Write), caps.write, 251),
            DAY,
            "251 more writes need hour 5 gone too"
        );
        assert_eq!(usage.wait_secs(None, caps.total, 100), 0);
        assert_eq!(usage.wait_secs(None, caps.total, 101), 19 * HOUR);

        // Removing 7,900 Liked Songs is 198 requests of 40 URIs: one day of writes, but not
        // this day.
        let liked_removal = RequestNeed {
            write: 198,
            ..RequestNeed::default()
        };
        let busy = RequestEstimate::new(&usage, caps, RequestBudget::SPOTIFY, liked_removal);
        assert!(!busy.fits_now);
        assert_eq!(busy.fits_in_s, Some(19 * HOUR));
        assert_eq!(busy.days_needed, 1);
        assert!(busy.refuse_if_waiting_helps("plan apply").is_err());

        // A counter stays until its whole hour is 24 h old, then leaves the mirror.
        assert_eq!(at(t0 + DAY + HOUR - 1).used(Some(QuotaBucket::Write)), 300);
        assert_eq!(at(t0 + DAY + HOUR).used(Some(QuotaBucket::Write)), 50);
        assert_eq!(at(t0 + DAY + 6 * HOUR).used(None), 0);
        assert!(
            store
                .quota_units_since(QUOTA_UPSTREAM, 0)
                .expect("read ledger")
                .is_empty()
        );

        // The planned reorganization on an empty ledger: 198 Liked Songs removals, 7 album
        // saves, 100 renames and 10 adds are 315 writes; about 80 reads verify the adds and
        // refresh the mirror (assumed: 300 tracks into 10 playlists of 100).
        let empty = at(t0 + 3 * DAY);
        let reorganization = RequestNeed {
            read: 80,
            write: 315,
            ..RequestNeed::default()
        };
        let plan = RequestEstimate::new(&empty, caps, RequestBudget::SPOTIFY, reorganization);
        assert_eq!(plan.spotify_requests, 395);
        assert_eq!(plan.duration_s, 237, "395 requests, one per 600 ms");
        assert_eq!(
            plan.days_needed, 2,
            "315 writes against a cap of 300 per 24 h"
        );
        assert_eq!(
            plan.fits_in_s, None,
            "waiting does not make it fit in one day"
        );
        assert!(plan.refuse_if_waiting_helps("plan apply").is_ok());
        let liked_only = RequestEstimate::new(&empty, caps, RequestBudget::SPOTIFY, liked_removal);
        assert!(liked_only.fits_now);
        assert_eq!(liked_only.days_needed, 1);
    }
}
