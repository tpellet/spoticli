use serde::Serialize;
use spoticli_core::{ErrorCode, Result, SpotiError};

pub const QUICKSTART_CARD: &str = "\
spoticli 0.1.0 — FrankenSuite-inspired Spotify mirror, hybrid search & safe library editor
Setup:    auth login --client-id <id>, sync, enrich, history import <files...>, export --dir <d>
Inspect:  triage, ls [--tree] [--where <expr>], show <pl>, items <src>
Select:   select <src> --where <expr> [--take N] [--limit N] [--save-as s:name]
Search:   find \"<query>\" [--mode lexical|hybrid|semantic], pack \"<query>\" --max-tokens N
Audit:    audit [dead|potpourri]
Cluster:  cluster <src|c:N> [--k N] [--seeds ...] [--assign occ=g] [--label g=name], split <src|c:N>
Build:    create <name> [--from <src>], add <src> --to <pl>, move <occ...> --from <pl> --to <pl>, rename <pl> <name>
Edit:     dedupe <pl>, rm <occ...> --from <pl>, sort <pl> --by bpm|year|title|artist|added|arc
Cleanup:  unfollow <pl...> [--orphans forbid|liked|allow]
Library:  set import <file> --save-as s:name [--offline], save-album <uri...>, unlike <src>
Plans:    plan {ls|show|check|apply}, run {ls|show|resume|undo}
Diag:     auth status, doctor, capabilities, introspect [cmd], spoticli robot-docs [guide|commands|query|selectors|cluster|tx|schemas|errors|api-2026|recipes]
Formats:  auto-TOON when piped, human on TTY; --json | --robot-format toon|json|jsonl|compact|human";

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
                        "Destructive and structural edits compile to a BLAKE3-digested Plan (`p_...`) first; execution requires `spoticli plan apply <id> --expect <digest>`, and successful applies refresh the local mirror automatically.".to_owned(),
                        "Conservation of Music: removing or unfollowing the last copy of a track across playlists + Liked Songs fails with `E_WOULD_ORPHAN` unless `--orphans liked|allow` is explicit.".to_owned(),
                        "Read `request_estimate` on `sync`, `enrich`, `set import`, `plan show`, `plan apply` and `run resume` for request counts, duration and remaining quota. For `E_RATE_LIMITED` or `E_QUOTA`, observe `retry_after_s` when present. Check blocks and quota with `spoticli doctor`.".to_owned(),
                    ],
                },
                DocSection {
                    heading: "progressive_disclosure_ladder".to_owned(),
                    lines: vec![
                        "0. `spoticli auth login`, `spoticli sync`, `spoticli enrich`: log in once, mirror the library (read-only), add ReccoBeats audio features and Spotify artist genre tags.".to_owned(),
                        "1. `spoticli triage` (~180 tokens): mirror health, counts, enrichment coverage, unfinished runs.".to_owned(),
                        "2. `spoticli audit dead` / `spoticli audit potpourri`: ranked cleanup targets and high-entropy breakup targets.".to_owned(),
                        "3. `spoticli show p:<prefix>` (~250 tokens): statistical profile, decades, top tags/artists, unique_at_risk — 0 raw rows.".to_owned(),
                        "4. `spoticli cluster <src> [--seeds p:a,p:b]` (~60 tokens/cluster): persists `c:<run>` Cluster Cards + boundary items; inspect with `items c:<run>.<group>` and refine with `cluster c:<run> --assign ... --label ...`.".to_owned(),
                        "5. `spoticli split c:<run>` (or `create`/`add`/`move`/`rename`/`sort`/`unfollow`) -> `spoticli plan show <id>` -> `spoticli plan apply <id> --expect <digest>`.".to_owned(),
                    ],
                },
            ],
        }),
        "commands" => Ok(RobotDocPayload {
            topic: "commands".to_owned(),
            summary: "All 32 canonical subcommands and forgiving read-only aliases".to_owned(),
            sections: vec![
                DocSection {
                    heading: "setup_and_mirror".to_owned(),
                    lines: vec![
                        "1. auth {login [--client-id <id>] [--redirect-uri <uri>] [--no-browser] [--timeout-secs N] | status} — OAuth PKCE S256 login (no client secret) with automatic proactive and mid-run 401 refresh".to_owned(),
                        "2. sync [--full] — read-only snapshot_id delta mirror of playlists and Liked Songs; prunes unfollowed playlists and unliked tracks; a playlist with an unchanged `snapshot_id` costs no request; estimates its requests from the mirror before the first call (`request_estimate`), stops with `E_QUOTA` at the daily read cap (rerun continues), and reports `spotify_requests`".to_owned(),
                        "3. enrich [--skip-features] [--skip-genres] [--recheck-genres] [--artist-budget N] — ReccoBeats audio features (40/batch) + Spotify artist genres as tags (batch `GET /artists?ids=`, 50 artists per request, one catalog quota unit per artist; at most `--artist-budget` artists per rolling 24 h, default 300, never above the daily catalog cap); resumable; stops the genre phase and records `genres_unavailable` when the first 20 artists have no genres; prints the plan on stderr and reports `request_estimate`, `spotify_requests`, and `reccobeats_requests`".to_owned(),
                        "4. history import <files...> — combine Extended Streaming History and Account data JSON files in one invocation. Reports matched_events, skipped_events, duplicate_events, first_date and last_date.".to_owned(),
                        "5. export --dir <dir> — export deterministic one-file-per-playlist TOON archives".to_owned(),
                    ],
                },
                DocSection {
                    heading: "inspect_search_and_audit".to_owned(),
                    lines: vec![
                        "6. triage (aliases: status, state) — mirror health, counts, enrichment coverage, unfinished runs".to_owned(),
                        "7. ls [--tree] [--where <expr>] [--limit N] [--offset N] (aliases: list, playlists) — list playlists or virtual folder hierarchy (`[Group]`, `Group /`, `Group ·`); e.g. `ls --where owned:true --limit 25`".to_owned(),
                        "8. show <ref> (alias: profile) — ~250-token playlist statistical profile (0 raw track dump)".to_owned(),
                        "9. items <src> [--where <expr>] [--limit N] [--offset N] [--all] [--save-as s:<name>] (alias: tracks) — inspect ordered occurrences of `p:`, `liked`, `s:`, or `c:<run>[.<group>]`".to_owned(),
                        "10. select <src> [--where <expr>] [--take N] [--limit N] [--save-as s:<name>] — freeze occurrence membership (`--take`) independently of preview size (`--limit`)".to_owned(),
                        "11. find <query> [--mode lexical|hybrid|semantic] [--limit N] (alias: search) — two-tier FTS5 BM25 + 256-dim vector RRF search (supports `in:<ref>`, `isrc:`, ranges)".to_owned(),
                        "12. pack <query> [--mode lexical|hybrid|semantic] [--max-tokens N] — token-budgeted extractive evidence bundle".to_owned(),
                        "13. audit [dead|potpourri] [--stale-before YYYY-MM-DD] [--min-items N] — containment/staleness/history-gated unplayed triage and Shannon entropy ranking".to_owned(),
                    ],
                },
                DocSection {
                    heading: "cluster_and_playlist_surgery".to_owned(),
                    lines: vec![
                        "14. cluster <src|c:N> [--k N] [--seeds p:a,p:b] [--ask-boundary N] [--assign occ=g ...] [--label g=name ...] — persist `c:<run>` hybrid tag/acoustic clusters (k-means++ acoustic fallback) or refine an existing `c:<run>`".to_owned(),
                        "15. split <src|c:N> [--k N] [--seeds ...] [--prefix <text>] — compile additive Audition-Before-Retirement split plan (`source_removals = 0`)".to_owned(),
                        "16. create <name> [--from <src>] [--description <text>] [--public] — compile plan to create a playlist and optionally populate it from `p:`, `s:`, `c:<run>.<group>`, or `liked`".to_owned(),
                        "17. add <src> --to <pl> — compile snapshot-guarded, readback-verified append plan from `p:`, `s:`, `c:<run>.<group>`, or `liked` into `<pl>`".to_owned(),
                        "18. move <occ...> --from <pl> --to <pl> (alias: mv) — compile zero-orphan move plan (append & verify in target first, then duplicate-safe delete from source)".to_owned(),
                        "19. rename <pl> [name] [--description <text>] [--public true|false] — compile undoable playlist metadata update plan".to_owned(),
                        "20. dedupe <pl> [--by uri|isrc|fuzzy] [--keep first|last|oldest] [--orphans forbid|liked|allow] (alias: dedup) — compile occurrence-safe deduplication plan".to_owned(),
                        "21. rm <occ...> --from <pl> [--orphans forbid|liked|allow] (aliases: remove, delete, del) — compile duplicate-safe occurrence removal plan".to_owned(),
                        "22. sort <pl> --by bpm|year|title|artist|added|arc — compile minimal LIS range-move plan (including DJ warmup->peak->cooldown `arc` sequencing)".to_owned(),
                        "23. unfollow <pl...> [--orphans forbid|liked|allow] — compile set-wide orphan-checked unfollow plan (supports owned, collaborative, and `Coverage::Restricted` playlists; `run undo` re-follows)".to_owned(),
                    ],
                },
                DocSection {
                    heading: "plans_runs_and_diagnostics".to_owned(),
                    lines: vec![
                        "24. plan {ls | show <id> [--full] | check <id> [--expect <digest>] | apply <id> --expect <digest>} — inspect (compact >200-item summaries by default; `--full` for raw arrays), verify, and execute plans; `show` and `apply` carry `request_estimate` (requests, duration, daily quota, `days_needed`); `apply` sends nothing and fails with `E_QUOTA` when the plan fits only after a wait".to_owned(),
                        "25. run {ls | show <id> | resume <id> | undo <id>} — inspect run ledgers, resume partial runs mid-step without duplicates (same `request_estimate` and `E_QUOTA` rule as `plan apply`), or compile compensating undo plans".to_owned(),
                        "26. doctor — mirror health, SQLite WAL/FTS5, auth status, recorded rate-limit blocks with their end time and the rolling 24 h quota ledger (`rate_limits`, read from the mirror: no network call), and next-step diagnostics".to_owned(),
                        "27. capabilities — machine-readable contract version, every upstream limit with value, status, and source URL (`upstream_limits`), request budgets and their environment overrides (`request_budgets`), and enabled features".to_owned(),
                        "28. introspect [cmd] — clap-derived command, argument, flag, and error-code schema introspection".to_owned(),
                        "29. robot-docs [topic] (alias: docs) — progressive-disclosure agent documentation (`guide|commands|query|selectors|cluster|tx|schemas|errors|api-2026|recipes`)".to_owned(),
                    ],
                },
                DocSection {
                    heading: "sets_and_library".to_owned(),
                    lines: vec![
                        "30. set import <file> --save-as s:<name> [--provenance <text>] [--keep-unplayable] [--offline] — keep the first occurrence of each track URI in file order. Ignore blank lines and # comments. Fetch missing tracks from the catalog unless --offline. Keep reported unplayable tracks only with --keep-unplayable.".to_owned(),
                        "31. save-album <spotify:album:ID>... — compile a library save plan. Undo removes only newly saved albums.".to_owned(),
                        "32. unlike <src> [--allow-unplayable] — compile a removal plan with an exact permanent home for every selected like. The flag permits unplayable tracks and retains the home check.".to_owned(),
                    ],
                },
            ],
        }),
        "query" | "selectors" => Ok(RobotDocPayload {
            topic: topic.to_owned(),
            summary: "Unified query grammar, short reference selectors, and `ls --where` playlist filters".to_owned(),
            sections: vec![
                DocSection {
                    heading: "selectors".to_owned(),
                    lines: vec![
                        "`liked` — Liked Songs collection".to_owned(),
                        "`p:<prefix>` — unique Spotify playlist ID prefix (e.g. `p:37i9`)".to_owned(),
                        "`t:<prefix>` — track ID prefix".to_owned(),
                        "`v<view>/<pos>` — exact playlist occurrence (distinguishes duplicate URIs `[A, B, A]`)".to_owned(),
                        "`s:<name>` — persisted selection set created via `--save-as`".to_owned(),
                        "`c:<run>` / `c:<run>.<group>` — persisted cluster run or specific cluster group (usable in `items`, `select`, `cluster`, `split`, `create --from`, `add`, and `in:`)".to_owned(),
                        "`name:\"<exact>\"`, Spotify URIs (`spotify:playlist:...`, `spotify:track:...`), and `open.spotify.com` URLs".to_owned(),
                    ],
                },
                DocSection {
                    heading: "track_predicates".to_owned(),
                    lines: vec![
                        "Boolean: space = AND, `|` or `or` = OR, `-` or `not` = NOT, `(...)` grouping".to_owned(),
                        "Fields: `artist:`, `title:`, `album:`, `tag:`, `isrc:` (case- and hyphen-insensitive normalized matching; `Unknown` if missing), `kind:track|episode|local|unavailable`".to_owned(),
                        "Membership (`in:<ref>`): supported in `items`, `select`, `find`, and `pack` against playlists (`in:p:37i9`), `in:liked`, saved sets (`in:s:house`), and persisted clusters (`in:c:1` or `in:c:1.2`); negate with `-in:<ref>`".to_owned(),
                        "Ranges & comparisons: `year:1990..1999`, `bpm:118..130` (alias `tempo:`), `energy:>0.7`, `valence:<0.4`, `plays:>=5`, `skip_rate:<0.2`, `n_pl:>=2`, `added:<2021-01-01`".to_owned(),
                        "For `select` and `items`, try `danceability:>=0.65 acousticness:<0.3 instrumentalness:0.4..1`. A missing value stays unknown under negation.".to_owned(),
                        "Flags (3-valued unknown-safe): `liked:true`, `playable:false`, `local:true`, `unique:true`".to_owned(),
                    ],
                },
                DocSection {
                    heading: "playlist_filters_ls_where".to_owned(),
                    lines: vec![
                        "`ls --where <expr>` supports boolean/negated (`-`) expressions over playlist attributes plus free-text name matching:".to_owned(),
                        "Boolean flags: `owned:true|false`, `collab:true|false`, `public:true|false`".to_owned(),
                        "Metadata & counts: `coverage:complete|partial|restricted|unobserved`, `owner:<user_id>`, `name:<text>`, `items:<N|opN|min..max>` (e.g. `items:>=50`, `items:10..100`)".to_owned(),
                        "Example: `spoticli ls --where \"owned:true coverage:complete items:>=20\" --limit 25`".to_owned(),
                    ],
                },
            ],
        }),
        "cluster" | "tx" | "recipes" => Ok(RobotDocPayload {
            topic: topic.to_owned(),
            summary: "Potpourri clustering, playlist surgery, dead-playlist cleanup, and transactional safety recipes".to_owned(),
            sections: vec![
                DocSection {
                    heading: "cluster_refine_and_split_workflow".to_owned(),
                    lines: vec![
                        "1. `spoticli audit potpourri` -> pick high-entropy target `p:37i9`.".to_owned(),
                        "2. `spoticli show p:37i9` -> inspect tag/decade/BPM distribution and `local_items`.".to_owned(),
                        "3. `spoticli cluster p:37i9 --seeds p:jazz,p:club --ask-boundary 5` -> persists `c:<run>`, emits ~60-token Cluster Cards + boundary occurrences. When Spotify Dev Mode returns empty artist genres or tags are sparse, unsupervised clustering automatically falls back to deterministic 3D `(bpm, energy, valence)` farthest-point k-means++ + Lloyd refinement.".to_owned(),
                        "4. Inspect persisted cluster groups (`spoticli items c:1.1`, `spoticli select c:1.2 --where bpm:>120`) and refine labels or boundary assignments (`spoticli cluster c:1 --assign v1/4=2 --label 1=\"Late Trip-Hop\"`).".to_owned(),
                        "5. `spoticli split c:1 --prefix \"[Split]\"` -> emits conservation-verified Plan `p_...` (`source_removals = 0`, `orphaned_tracks = 0`).".to_owned(),
                        "6. `spoticli plan apply <plan_id> --expect <digest>` -> creates private target playlists while keeping `p:37i9` intact for audition and refreshes the local mirror.".to_owned(),
                        "`cluster` and `split` need `spoticli enrich` first; on a source with no audio features or tags they fail with `E_NOT_ENRICHED`.".to_owned(),
                    ],
                },
                DocSection {
                    heading: "playlist_surgery_recipes".to_owned(),
                    lines: vec![
                        "Materialize a saved set or cluster into a new playlist: `spoticli create \"Crate · House\" --from s:house` (or `--from c:1.1`; optional `--description`, `--public`).".to_owned(),
                        "Merge/append items into an existing playlist (snapshot-guarded with post-write readback verification): `spoticli add s:house --to p:crate`.".to_owned(),
                        "Safe zero-orphan move across playlists (appends & verifies in target first, then duplicate-safe deletes from source): `spoticli move v1/0 v1/4 --from p:a --to p:b`.".to_owned(),
                        "Rename or update visibility/description (undoable via `run undo`): `spoticli rename p:a \"Crate · House\"`.".to_owned(),
                        "Deduplicate safely (`uri|isrc|fuzzy` × `first|last|oldest`): `spoticli dedupe p:a --by isrc --keep oldest`.".to_owned(),
                        "Sequence a playlist by BPM/year/title/artist/added or DJ warmup->peak->cooldown energy arc: `spoticli sort p:a --by arc`.".to_owned(),
                    ],
                },
                DocSection {
                    heading: "guarded_library_changes".to_owned(),
                    lines: vec![
                        "Run `set import focus.txt --save-as s:focus`, inspect fetched and absent URIs, then use `create Focus --from s:focus` or `add s:focus --to p:target`. Import caches metadata and saves the local set without changing playlists or Liked Songs.".to_owned(),
                        "Apply and verify any required album saves or owned playlist additions first. Run `unlike s:focus` only once the mirror has each exact URI in a complete owned playlist or a verified saved release. Liked Songs and followed playlists never qualify.".to_owned(),
                        "Review each digest separately. Apply and resume check homes again before removal. A home retired in the same plan is ineligible. Undo compiles a re-like plan. Restore dependent likes before undoing album saves.".to_owned(),
                    ],
                },
                DocSection {
                    heading: "dead_playlist_cleanup".to_owned(),
                    lines: vec![
                        "1. `spoticli audit dead` -> ranked candidates with `unique_at_risk` and a suggested command (`unplayed` flag activates only after `history import`).".to_owned(),
                        "2. `spoticli unfollow p:a p:b p:c --orphans liked` -> one plan: save tracks found nowhere else to Liked Songs, then unfollow every playlist (including `Coverage::Restricted` foreign playlists) in 40-URI batches.".to_owned(),
                        "3. `spoticli plan apply <plan_id> --expect <digest>`; `spoticli run undo <run_id>` compiles a plan that re-follows them.".to_owned(),
                    ],
                },
                DocSection {
                    heading: "tx_durability_and_mid_step_recovery".to_owned(),
                    lines: vec![
                        "Guarded scans bracket pages with snapshots and retry up to three times on change. Metadata edits refresh the snapshot and items. Standalone adds check the preflight snapshot, use the final POST snapshot when available to open verification and reuse confirmed pages for refresh. Extra reads on drift count toward quota. Bulk sync uses the listing snapshot.".to_owned(),
                        "Inspect warnings on completed runs. W_MIRROR_STALE means refresh failed after a confirmed write. Further edits to that playlist fail with E_STALE until `spoticli sync` succeeds. Do not repeat the write.".to_owned(),
                        "Sorting compiles to minimal LIS `PUT /playlists/{id}/items` range moves (`LisRangeReorder`) so `added_at` dates and `spotify:local:` items survive.".to_owned(),
                        "Removing `v1/2` from `[A, B, A]` compiles to `DeleteUriFromPlaylist` + journaled `ReinsertSurvivedDuplicates` at exact post-removal indices so surviving duplicates are never lost.".to_owned(),
                        "Mid-step checkpointing: `DeleteUriFromPlaylist` (per 100-URI chunk) and `LisRangeReorder` (per range move) persist `StepProgress { completed_units, last_snapshot }` in `RunRecord.step_progress`, so `run resume <id>` continues from the next unapplied chunk/move and `run undo <id>` algebraically inverts even a partially completed reorder.".to_owned(),
                    ],
                },
            ],
        }),
        "schemas" => Ok(RobotDocPayload {
            topic: "schemas".to_owned(),
            summary: "Wire-level response, error, plan, run, and cluster payload schemas".to_owned(),
            sections: vec![
                DocSection {
                    heading: "envelopes".to_owned(),
                    lines: vec![
                        "ResponseEnvelope (stdout): `{ meta: EnvelopeMeta, data: T, warnings?: [String], next_steps?: [NextStep] }`".to_owned(),
                        "EnvelopeMeta: `{ v: 1, kind, took_ms, view?, set?, coverage?, selected?, shown?, next_cursor? }` (`selected` = full membership; `shown` = rendered slice)".to_owned(),
                        "NextStep: `{ action, cmd, why }`".to_owned(),
                        "ErrorEnvelope (stderr as `{ error: ErrorEnvelope }`): `{ code, exit, retryable, msg, fix?, retry_after_s?, examples?, candidates?: [{ ref, name, owner, items? }] }`".to_owned(),
                    ],
                },
                DocSection {
                    heading: "plans_and_runs".to_owned(),
                    lines: vec![
                        "CompiledPlan: `{ plan_id, digest (\"b3_<16-hex>\"), risk, source, accounting: ConservationAccounting, steps: [PlanStep] }`".to_owned(),
                        "Library steps use `unlike_tracks { uris, homes, allow_unplayable }`, `save_albums { uris }` and `unsave_albums { uris }`. The optional RunRecord `new_albums` maps step indices to albums absent before the save.".to_owned(),
                        "ConservationAccounting: `{ input_occurrences, assigned_occurrences, held_in_source, source_removals, orphaned_tracks, local_preserved, estimated_api_calls }`".to_owned(),
                        "Compact plan summaries: steps with >200 URIs/moves are truncated with item counts by default to protect agent context; run `spoticli plan show <id> --full` for raw unabridged arrays (BLAKE3 `digest` always hashes the full canonical plan).".to_owned(),
                        "RunRecord: `{ run_id, plan_id, plan_digest, status (\"running\"|\"partial\"|\"completed\"|\"undone\"), resolved_refs: { temp_ref -> playlist_id }, step_states: [Pending | InFlight | Confirmed { snapshot_id? } | Failed { code, message }], step_progress?: { step_idx -> { completed_units, last_snapshot? } } }`".to_owned(),
                    ],
                },
                DocSection {
                    heading: "live_command_costs_and_rate_limits".to_owned(),
                    lines: vec![
                        "`set.imported` data includes set, provenance, accepted, fetched_count, fetched, duplicates, absent, unplayable, keep_unplayable, offline, spotify_requests and request_estimate. The four URI lists follow manifest order. Fetched tracks may also be unplayable. The estimate is null when no network is needed.".to_owned(),
                        "RequestEstimate: `{ spotify_requests, duration_s, window_budget, quota_24h: { catalog|read|write|total: { needed, used_24h, cap, left } }, fits_now, fits_in_s?, days_needed }`. `duration_s` is the time the requests take at the window budget. `fits_in_s` is absent when the run fits now and when it needs more than one 24 h window (`days_needed` > 1).".to_owned(),
                        "`sync.completed` data: `{ spotify_requests, request_estimate: { from_mirror: RequestEstimate | null, after_listing: RequestEstimate }, user_id, playlists_hydrated, playlists_unchanged_skipped, playlists_restricted, playlists_no_longer_followed, liked_items_fetched, liked_items_pruned }`. `from_mirror` is computed before the first request as if every known playlist had changed (null on an empty mirror); `after_listing` counts only the playlists whose `snapshot_id` changed.".to_owned(),
                        "`enrich.completed` data: `{ reccobeats_requests, spotify_requests, request_estimate: { reccobeats_requests, reccobeats_duration_s, reccobeats_budget, spotify: RequestEstimate }, genres_unavailable, artist_lookups_deferred, features_looked_up, features_found, artists_fetched, track_tag_updates, tracks_total, tracks_with_audio_features, tracks_with_tags, remaining_feature_lookups?, remaining_artist_lookups? }`; warnings `W_GENRES_UNAVAILABLE`, `W_ARTIST_BUDGET`, and `W_ARTIST_BATCH_UNAVAILABLE` appear in `warnings`.".to_owned(),
                        "`plan show` data: the plan summary plus `request_estimate: RequestEstimate`; warning `W_PLAYLIST_SIZE` when a step grows a playlist above 10,000 items (observed Spotify cap). `plan apply` / `run resume` data: the RunRecord plus `request_estimate` and `spotify_requests` (requests this invocation sent). Their stderr stays free of estimate text in non-TTY sessions.".to_owned(),
                        "`doctor` data `rate_limits`: `{ spotify: RateLimitState, reccobeats: RateLimitState, spotify_quota_24h: { catalog|read|write|total: { used_24h, cap, left } }, genres_unavailable_since?: \"YYYY-MM-DDTHH:MM:SSZ\" }`; `outcome_kind` is `rate_limited` while Spotify is blocked.".to_owned(),
                        "RateLimitState: `{ blocked: false, budget }` or `{ blocked: true, until (UTC), retry_after_s, kind (\"pause\"|\"quota_exceeded\"|\"long_retry_after\"|\"repeated_429\"), context, recorded_at, requests_sent_before_block, budget }`.".to_owned(),
                        "`capabilities` data `upstream_limits`: `[{ name, upstream (\"spotify\"|\"spotify-accounts\"|\"reccobeats\"|\"all\"), value, status (\"documented\"|\"observed\"|\"chosen\"), what, source (URL) }]`.".to_owned(),
                        "`mirror_meta` keys: `rate_block.spotify`, `rate_block.reccobeats` (JSON block record), `genres_unavailable` (UTC time of detection), `quota.spotify.<catalog|read|write>.<hour as Unix seconds>` (quota units sent in that clock hour; dropped after 24 h).".to_owned(),
                    ],
                },
                DocSection {
                    heading: "clusters_and_introspection".to_owned(),
                    lines: vec![
                        "ClusterCard: `{ group, handle (\"c:<run>.<group>\"), count, cohesion, label_hint, top_tags, top_artists, median_bpm?, exemplars }`".to_owned(),
                        "ClusterRun: `{ run_id, source, input_occurrences, assigned_occurrences, held_occurrences, boundary_occurrences, clusters: [ClusterCard], assignments }`".to_owned(),
                        "Run `spoticli introspect [cmd]` to inspect live clap-derived argument, flag, and subcommand schemas.".to_owned(),
                    ],
                },
            ],
        }),
        "errors" => Ok(RobotDocPayload {
            topic: "errors".to_owned(),
            summary: "Typed error codes and deterministic exit statuses".to_owned(),
            sections: vec![
                DocSection {
                    heading: "exit_codes".to_owned(),
                    lines: vec![
                        "0 = Success (including previews and plan compilation)".to_owned(),
                        "1 = E_INTERNAL (unexpected local storage, serialization, or runtime error)".to_owned(),
                        "2 = E_BAD_ARG | E_UNKNOWN_CMD".to_owned(),
                        "3 = E_NOT_FOUND (includes fuzzy candidates)".to_owned(),
                        "4 = E_AMBIGUOUS (includes disambiguating table)".to_owned(),
                        "5 = E_AUTH | E_SCOPE | E_PREMIUM_REQUIRED".to_owned(),
                        "6 = E_RATE_LIMITED | E_QUOTA | E_NETWORK (wait `retry_after_s` when present, then rerun)".to_owned(),
                        "7 = E_STALE | E_NOT_ENRICHED | E_SNAPSHOT_CONFLICT | E_EXPECT_MISMATCH".to_owned(),
                        "8 = E_WOULD_ORPHAN | E_LOCAL_UNREPRESENTABLE | E_RESTRICTED_SOURCE".to_owned(),
                        "9 = E_OUTCOME_UNKNOWN | E_RUN_PARTIAL | E_VERIFY_FAILED (resumable)".to_owned(),
                    ],
                },
                DocSection {
                    heading: "rate_limit_errors".to_owned(),
                    lines: vec![
                        "`E_RATE_LIMITED` (`retryable: true`, `retry_after_s`): Spotify or ReccoBeats answered `429` and the run stopped. Causes: `Retry-After` above 300 s; or the second `429` of one run (`retry_after_s` is then at least 30).".to_owned(),
                        "`E_QUOTA` (`retryable: false`, `retry_after_s`): Spotify answered `429` with `\"reason\": \"QUOTA_EXCEEDED\"`. Never retried, whatever the `Retry-After`.".to_owned(),
                        "Local caps can cause `E_QUOTA` before any 429. Check `rate_limits.spotify_quota_24h` in `doctor`. A set import must fit entirely. If it exceeds a full daily cap, reduce the manifest or use --offline. A quota refusal preserves the prior set.".to_owned(),
                        "Both stops are recorded in the mirror (`Spotify blocked until <UTC>`). Until that time every command that would call the blocked upstream fails at once with the same code and the remaining `retry_after_s`, and sends zero requests (no token refresh either). `spoticli doctor` reports the block without a network call.".to_owned(),
                        "Do not loop on these errors: wait `retry_after_s`, then rerun the command in `fix`. Progress is saved: `sync` skips playlists already fetched, `enrich` skips tracks and artists already looked up, `plan apply` continues with `run resume <id>`.".to_owned(),
                        "Offline commands keep working during a block; `spoticli enrich --skip-genres` still runs the ReccoBeats phase while Spotify is blocked.".to_owned(),
                    ],
                },
            ],
        }),
        "api-2026" => Ok(RobotDocPayload {
            topic: "api-2026".to_owned(),
            summary: "Verified 2026 Spotify Web API Development Mode protocol limits and runtime behavior".to_owned(),
            sections: vec![DocSection {
                heading: "spotify_2026_limits".to_owned(),
                lines: vec![
                    "OAuth Redirect URI & Scopes: `http://localhost` banned; must use `http://127.0.0.1:<port>/callback` + PKCE S256 (no client secret); active Premium required; `auth login` requests the 15 default Web API scopes covering playlists, library, follows, profile, playback, and top/recent reads.".to_owned(),
                    "Automatic Token Refresh: tokens expiring within 60 s refresh proactively before requests, AND `SpotifyClient` automatically refreshes on mid-run HTTP `401` (serialized under a refresh lock, persisting rotated refresh tokens to `auth.json` mode `0600`) so long runs never die mid-flight.".to_owned(),
                    "Playlist create: `POST /me/playlists` (`POST /users/{id}/playlists` removed).".to_owned(),
                    "`GET /playlists/{id}/items` reads up to 100 items per page for owned or collaborative playlists. A 403 yields `Coverage::Restricted`. `unfollow` supports restricted playlists directly. Unobserved playlists need `sync` first.".to_owned(),
                    "Playlist items write (`POST/PUT/DELETE /playlists/{id}/items`): max 100/request; `DELETE` is URI-wide.".to_owned(),
                    "`PUT/DELETE /me/library` batches up to 40 URIs for tracks, albums and playlists. Album checks use `GET /me/library/contains`. All requests count toward the daily ledger.".to_owned(),
                    "Request budgets (proactive, before any `429`): Spotify 60 requests per rolling 30 s (10 back to back, then one every 600 ms); ReccoBeats 120 per 30 s. Spotify publishes no number; 60 is two thirds of the rate a full sync sustained without a `429`. Override with `SPOTICLI_SPOTIFY_BUDGET=<requests per 30 s>` / `SPOTICLI_RECCOBEATS_BUDGET=<n>`.".to_owned(),
                    "`429` rule: the first `429` of a run is waited out (`Retry-After`, else 1 s) and retried once, then the run continues at half speed with no burst; the second `429`, a `QUOTA_EXCEEDED` body, or a `Retry-After` above 300 s stops the run (`E_RATE_LIMITED` / `E_QUOTA` + `retry_after_s`), and the block is recorded in the mirror so later commands fail fast. Wait notices go to `stderr`, also in non-TTY sessions.".to_owned(),
                    "Quotas (Personal tier / Development Mode): counted per developer account across all its apps since July 2026, in unpublished buckets; a multi-ID catalog request costs one unit per item. A quota `429` carries `\"reason\": \"QUOTA_EXCEEDED\"` and a `Retry-After` that can be about 24 h.".to_owned(),
                    "Rolling 24 h caps are local margins. `catalog` allows 300 units (one per artist or track ID), `read` 600 requests, `write` 300 requests and `total` 600 units. The gate checks every attempt including retries and returns E_QUOTA before crossing a cap. Override any subset with `SPOTICLI_SPOTIFY_DAILY_CAPS=\"catalog=300,read=600,write=300,total=600\"`. Accounts and ReccoBeats requests are excluded.".to_owned(),
                    "`set import` batches distinct missing IDs with GET /tracks?ids= (Personal tier, up to 100 IDs). The estimate goes to stderr before fetching. A quota failure leaves the selection intact. Use --offline to skip catalog calls.".to_owned(),
                    "`sync`, `enrich`, `set import`, `plan show`, `plan apply`, and `run resume` compute `request_estimate` from the mirror before the first request (`robot-docs schemas`). A plan that needs more than one 24 h window (`days_needed` > 1) starts, stops at the cap with the run `partial`, and continues with `run resume <id>` the next day.".to_owned(),
                    "Limit registry: `spoticli capabilities` prints `upstream_limits`, one row per limit with value, status (`documented` | `observed` | `chosen`), and source URL. Unpublished by Spotify: the request count per 30 s window, the quota buckets, and their limits.".to_owned(),
                    "Audio features: native `/audio-features` removed in Dev Mode; `spoticli enrich` fetches them from ReccoBeats (40 Spotify IDs/call, no key).".to_owned(),
                    "Genre tags: `spoticli enrich` calls batch `GET /artists?ids=` (Get Several Artists, max 50 IDs, available on the Personal tier since December 2026), at most 300 artists per rolling 24 h by default (`--artist-budget`, bounded by the daily catalog cap). A `403` or `404` on the batch stops the genre phase with `W_ARTIST_BATCH_UNAVAILABLE`; spoticli never falls back to one request per artist. When the first 20 artists come back with `genres: []` and the mirror has never seen a genre, the genre phase stops, `mirror_meta.genres_unavailable` is set, and later runs skip the phase until `enrich --recheck-genres` (`cluster` falls back to acoustic k-means++).".to_owned(),
                    "`history import` accepts Extended Streaming History and Account data JSON. A positive completed play can count even under 30 seconds. Import all files together to deduplicate them.".to_owned(),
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
            "spoticli robot-docs commands".to_owned(),
            "spoticli robot-docs schemas".to_owned(),
            "spoticli robot-docs api-2026".to_owned(),
        ])),
    }
}
