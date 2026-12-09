use serde::Serialize;
use spoticli_core::{ErrorCode, Result, SpotiError};

pub const QUICKSTART_CARD: &str = "\
spoticli 0.1.0 — FrankenSuite-inspired Spotify mirror, hybrid search & safe library editor
Setup:     spoticli auth login --client-id <id> | spoticli sync | spoticli enrich
Start:     spoticli triage | spoticli ls [--tree] | spoticli show <pl> | spoticli items <pl>
Search:    spoticli find \"<query>\" [--mode hybrid] | spoticli pack \"<query>\" --max-tokens 2000
Select:    spoticli select <src> --where \"<expr>\" [--take N] [--limit N] [--save-as s:name]
Audit:     spoticli audit [dead|potpourri]
Recluster: spoticli cluster <src> [--k N] [--seeds p:a,p:b] | spoticli split <src> [--seeds ...]
Mutate:    spoticli rm <occ...> --from <pl> | spoticli sort <pl> --by bpm|year|title|added
Cleanup:   spoticli unfollow <pl...> [--orphans forbid|liked|allow]
Plans:     spoticli plan ls | spoticli plan show <id> | spoticli plan apply <id> --expect <digest>
Auth/Diag: spoticli auth status | spoticli doctor | spoticli capabilities | spoticli introspect
Docs:      spoticli robot-docs [guide|commands|query|selectors|cluster|tx|errors|api-2026|recipes]
Formats:   auto-TOON when piped; --robot-format toon|json|jsonl|compact|human";

#[derive(Debug, Serialize)]
pub struct RobotDocPayload {
    pub topic: String,
    pub summary: String,
    pub sections: Vec<DocSection>,
}

#[derive(Debug, Serialize)]
pub struct DocSection {
    pub heading: String,
    pub lines: Vec<String>,
}

pub fn render_topic(topic: &str) -> Result<RobotDocPayload> {
    match topic.trim().to_ascii_lowercase().as_str() {
        "guide" => Ok(RobotDocPayload {
            topic: "guide".to_owned(),
            summary: "Agent operating contract for spoticli: local mirror reads, progressive disclosure, conservation-checked plans".to_owned(),
            sections: vec![
                DocSection {
                    heading: "core_invariants".to_owned(),
                    lines: vec![
                        "All read/search/audit/cluster commands execute 100% offline against the local SQLite WAL + FTS5 mirror.".to_owned(),
                        "`--limit N` bounds display rows ONLY; `--take N` bounds selection membership. Previewing 6 rows still binds `s:<name>` to all matching occurrences.".to_owned(),
                        "Destructive and structural edits compile to a BLAKE3-digested Plan (`p_...`) first; execution requires `spoticli plan apply <id> --expect <digest>`.".to_owned(),
                        "Conservation of Music: removing the last copy of a track across playlists + Liked Songs fails with `E_WOULD_ORPHAN` unless `--orphans liked|allow` is explicit.".to_owned(),
                    ],
                },
                DocSection {
                    heading: "progressive_disclosure_ladder".to_owned(),
                    lines: vec![
                        "0. `spoticli auth login`, `spoticli sync`, `spoticli enrich`: log in once, mirror the library (read-only), add audio features and genre tags.".to_owned(),
                        "1. `spoticli triage` (~180 tokens): mirror health, counts, unfinished runs.".to_owned(),
                        "2. `spoticli audit dead` / `spoticli audit potpourri`: ranked cleanup and high-entropy breakup targets.".to_owned(),
                        "3. `spoticli show p:<prefix>` (~250 tokens): statistical profile, decades, top tags/artists, unique_at_risk — 0 raw rows.".to_owned(),
                        "4. `spoticli cluster <src> --seeds p:a,p:b` (~60 tokens/cluster): Cluster Cards + boundary occurrences.".to_owned(),
                        "5. `spoticli split <src>` -> `spoticli plan show <id>`: two-phase audition-before-retirement split.".to_owned(),
                    ],
                },
            ],
        }),
        "commands" => Ok(RobotDocPayload {
            topic: "commands".to_owned(),
            summary: "Canonical subcommands and forgiving aliases".to_owned(),
            sections: vec![DocSection {
                heading: "command_map".to_owned(),
                lines: vec![
                    "auth {login|status} — OAuth PKCE login (no client secret); tokens refresh automatically".to_owned(),
                    "sync [--full] — read-only snapshot_id delta mirror of playlists and Liked Songs".to_owned(),
                    "enrich [--skip-features] [--skip-genres] — ReccoBeats audio features + Spotify artist genres as tags; resumable".to_owned(),
                    "triage (alias: status) — mirror health, counts, enrichment coverage".to_owned(),
                    "ls [--tree] [--where] — list playlists or virtual folder hierarchy".to_owned(),
                    "show <ref> — 250-token playlist statistical profile".to_owned(),
                    "items <src> [--where] [--limit] [--offset] [--all] [--save-as] — inspect ordered occurrences".to_owned(),
                    "select <src> [--where] [--take] [--limit] [--save-as] — freeze occurrence set without context blowup".to_owned(),
                    "find <query> [--mode lexical|hybrid|semantic] — two-tier FTS5 BM25 + vector RRF search".to_owned(),
                    "pack <query> [--max-tokens N] — token-budgeted extractive evidence bundle".to_owned(),
                    "audit [dead|potpourri] — containment/staleness flags and Shannon entropy ranking".to_owned(),
                    "cluster <src> [--k N] [--seeds p:a,p:b] — hybrid tag/acoustic cluster cards".to_owned(),
                    "split <src> [--k N] [--seeds ...] — compile additive Audition-Before-Retirement split plan".to_owned(),
                    "rm <occ...> --from <pl> [--orphans forbid|liked|allow] — compile duplicate-safe occurrence removal plan".to_owned(),
                    "sort <pl> --by bpm|year|title|added — compile Longest Increasing Subsequence (LIS) range-move plan".to_owned(),
                    "unfollow <pl...> [--orphans forbid|liked|allow] — compile a plan that unfollows playlists; orphans are computed across the whole set; `run undo` re-follows".to_owned(),
                    "plan {ls|show|check|apply} — inspect, verify, and execute plans".to_owned(),
                    "doctor | capabilities | introspect | robot-docs — self-describing automation surface".to_owned(),
                ],
            }],
        }),
        "query" | "selectors" => Ok(RobotDocPayload {
            topic: topic.to_owned(),
            summary: "Unified query grammar and short reference selectors".to_owned(),
            sections: vec![
                DocSection {
                    heading: "selectors".to_owned(),
                    lines: vec![
                        "`liked` — Liked Songs collection".to_owned(),
                        "`p:<prefix>` — unique Spotify playlist ID prefix (e.g. `p:37i9`)".to_owned(),
                        "`t:<prefix>` — track ID prefix".to_owned(),
                        "`v<view>/<pos>` — exact playlist occurrence (distinguishes duplicate URIs `[A, B, A]`)".to_owned(),
                        "`s:<name>` — persisted selection set created via `--save-as`".to_owned(),
                        "`name:\"<exact>\"`, Spotify URIs (`spotify:playlist:...`), and `open.spotify.com` URLs".to_owned(),
                    ],
                },
                DocSection {
                    heading: "predicates".to_owned(),
                    lines: vec![
                        "Boolean: space = AND, `|` or `or` = OR, `-` or `not` = NOT, `(...)` grouping".to_owned(),
                        "Fields: `artist:`, `title:`, `album:`, `tag:`, `in:<ref>`, `kind:track|episode|local|unavailable`".to_owned(),
                        "Ranges & comparisons: `year:1990..1999`, `bpm:118..130`, `energy:>0.7`, `valence:<0.4`, `plays:>=5`, `added:<2021-01-01`".to_owned(),
                        "Flags (3-valued unknown-safe): `liked:true`, `playable:false`, `local:true`, `unique:true`".to_owned(),
                    ],
                },
            ],
        }),
        "cluster" | "tx" | "recipes" => Ok(RobotDocPayload {
            topic: topic.to_owned(),
            summary: "Potpourri breakup, dead-playlist cleanup, and transactional safety recipes".to_owned(),
            sections: vec![
                DocSection {
                    heading: "split_potpourri_workflow".to_owned(),
                    lines: vec![
                        "1. `spoticli audit potpourri` -> pick high-entropy target `p:37i9`.".to_owned(),
                        "2. `spoticli show p:37i9` -> inspect tag/decade/BPM distribution and `local_items`.".to_owned(),
                        "3. `spoticli cluster p:37i9 --seeds p:jazz,p:club` -> review ~60-token Cluster Cards + boundary occurrences.".to_owned(),
                        "4. `spoticli split p:37i9 --seeds p:jazz,p:club --prefix \"[Split]\"` -> emits conservation-verified Plan `p_...` (`source_removals = 0`).".to_owned(),
                        "5. `spoticli plan apply <plan_id> --expect <digest>` -> creates private target playlists while keeping `p:37i9` intact for audition.".to_owned(),
                        "`cluster` and `split` need `spoticli enrich` first; on a source with no audio features or tags they fail with `E_NOT_ENRICHED`.".to_owned(),
                    ],
                },
                DocSection {
                    heading: "dead_playlist_cleanup".to_owned(),
                    lines: vec![
                        "1. `spoticli audit dead` -> ranked candidates with `unique_at_risk` and a suggested command.".to_owned(),
                        "2. `spoticli unfollow p:a p:b p:c --orphans liked` -> one plan: save tracks found nowhere else to Liked Songs, then unfollow every playlist.".to_owned(),
                        "3. `spoticli plan apply <plan_id> --expect <digest>`; `spoticli run undo <run_id>` re-follows the playlists.".to_owned(),
                    ],
                },
                DocSection {
                    heading: "lis_and_duplicate_safety".to_owned(),
                    lines: vec![
                        "Sorting compiles to minimal LIS `PUT /playlists/{id}/items` range moves so `added_at` dates and `spotify:local:` items survive.".to_owned(),
                        "Removing `v1/2` from `[A, B, A]` compiles to URI delete + journaled positional re-insert of `v1/0` so surviving duplicates are never lost.".to_owned(),
                    ],
                },
            ],
        }),
        "errors" => Ok(RobotDocPayload {
            topic: "errors".to_owned(),
            summary: "Typed error codes and deterministic exit statuses".to_owned(),
            sections: vec![DocSection {
                heading: "exit_codes".to_owned(),
                lines: vec![
                    "0 = Success (including previews and plan compilation)".to_owned(),
                    "2 = E_BAD_ARG | E_UNKNOWN_CMD".to_owned(),
                    "3 = E_NOT_FOUND (includes fuzzy candidates)".to_owned(),
                    "4 = E_AMBIGUOUS (includes disambiguating table)".to_owned(),
                    "5 = E_AUTH | E_SCOPE | E_PREMIUM_REQUIRED".to_owned(),
                    "6 = E_RATE_LIMITED | E_QUOTA | E_NETWORK (retryable)".to_owned(),
                    "7 = E_STALE | E_NOT_ENRICHED | E_SNAPSHOT_CONFLICT | E_EXPECT_MISMATCH".to_owned(),
                    "8 = E_WOULD_ORPHAN | E_LOCAL_UNREPRESENTABLE | E_RESTRICTED_SOURCE".to_owned(),
                    "9 = E_OUTCOME_UNKNOWN | E_RUN_PARTIAL | E_VERIFY_FAILED (resumable)".to_owned(),
                ],
            }],
        }),
        "api-2026" | "schemas" => Ok(RobotDocPayload {
            topic: topic.to_owned(),
            summary: "Verified 2026 Spotify Web API Development Mode protocol limits".to_owned(),
            sections: vec![DocSection {
                heading: "spotify_2026_limits".to_owned(),
                lines: vec![
                    "OAuth Redirect URI: `http://localhost` banned; must use `http://127.0.0.1:<port>/callback` + PKCE S256; active Premium required.".to_owned(),
                    "Playlist create: `POST /me/playlists` (`POST /users/{id}/playlists` removed).".to_owned(),
                    "Playlist items read (`GET /playlists/{id}/items`): max 50/page, owned or collaborative playlists only (`403` -> `coverage=restricted`).".to_owned(),
                    "Playlist items write (`POST/PUT/DELETE /playlists/{id}/items`): max 100/request; `DELETE` is URI-wide.".to_owned(),
                    "Unified library (`PUT/DELETE/GET /me/library`): max 40 URIs/request; quota pooled at developer-account level.".to_owned(),
                    "Audio features: native `/audio-features` removed in Dev Mode; `spoticli enrich` fetches them from ReccoBeats (40 Spotify IDs/call, no key).".to_owned(),
                    "Genre tags: batch `GET /artists` removed in Dev Mode; `spoticli enrich` calls `GET /artists/{id}` once per artist and tags each track with its artists' genres.".to_owned(),
                    "Play counts: `spoticli history import` reads Extended Streaming History JSON.".to_owned(),
                    "Follow/unfollow playlists: `PUT/DELETE /me/library?uris=spotify:playlist:<id>` (`/playlists/{id}/followers` removed).".to_owned(),
                ],
            }],
        }),
        other => Err(SpotiError::new(
            ErrorCode::EBadArg,
            format!("unknown robot-docs topic `{other}`"),
        )
        .with_fix("spoticli robot-docs guide")
        .with_examples(vec![
            "spoticli robot-docs guide".to_owned(),
            "spoticli robot-docs query".to_owned(),
            "spoticli robot-docs api-2026".to_owned(),
        ])),
    }
}
