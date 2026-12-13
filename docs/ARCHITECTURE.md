# `spoticli` Architecture & Protocol Specification

## 1. Layered Workspace Boundaries

`spoticli` enforces strict top-down crate dependencies (`#![forbid(unsafe_code)]` workspace-wide):

- **`spoticli-core`**: Pure data structures, BLAKE3 `PlanDigest`, short-reference parser (`p:`, `t:`, `s:`, `c:<run>[.<group>]`, `v<view>/<pos>`, `liked`, `open.spotify.com` URL normalization), unified boolean/range Query AST with three-valued (`True | False | Unknown`) evaluation (including case-/hyphen-insensitive `isrc:` matching), typed `ErrorCode` + exit-code mapping (`0`, `1` = `E_INTERNAL`, `2`–`9`), `tru` (`toon_rust`) TOON serialization, and a dedicated `OutputFormat::Human` TTY renderer (aligned tables with Unicode char-width truncation, priority column ordering, nested key-value blocks, and structured error/warning/next-step rendering).
- **`spoticli-store`**: Embedded SQLite (`WAL` mode, `FTS5` with `unicode61 remove_diacritics 2`) storing immutable `views`, ordered playlist `occurrences`, `tracks`, `audio_features`, `feature_lookups`, `artists`, `track_artists`, `track_tags`, `liked_tracks`, named `sets` / `set_members`, persisted `cluster_runs` / `cluster_members`, `mirror_meta`, `plans`, `runs`, and `id_sequences`.
- **`spoticli-api`**: 2026 Spotify Web API adapter (`POST /me/playlists`, `/playlists/{id}/items`, `PUT /playlists/{id}`, `/me/library`, `GET /me`, batch `GET /artists?ids=`), RFC 7636 PKCE S256 login with `127.0.0.1` loopback validation and 15 default Web API scopes (`DEFAULT_SCOPES`), automatic mid-run HTTP `401` token refresh via `TokenRefresher` + serialized `refresh_lock`, ReccoBeats batch audio-feature enrichment (`40` Spotify Track IDs/request), one request budget per upstream plus a daily quota gate (see §3), and the `limits` module, which holds every upstream limit as a constant with its status and source URL (see §4).
- **`spoticli-search`**: Two-tier retrieval combining SQLite FTS5 BM25 lexical ranking with deterministic 256-dim signed feature-hashing cosine similarity via Reciprocal Rank Fusion ($k = 60$), full structured predicate & `in:<ref>` filtering (`p:`, `liked`, `s:`, `c:`), plus token-budgeted `EvidencePack` construction.
- **`spoticli-graph`**: Library-wide Jaccard/containment DAG for dead-playlist triage (`empty`, `tiny`, `default-name`, `stale`, history-gated `unplayed`, `rot`, `twin`, `subsumed`, `foreign`), Shannon entropy scoring across tags/decades/artists for potpourri detection, hybrid tag/acoustic clustering with deterministic 3D acoustic k-means++ fallback and manual override refinement, occurrence-safe deduplication (`uri|isrc|fuzzy` × `first|last|oldest`), DJ energy-arc sequencing (`sequence_energy_arc`), and Longest Increasing Subsequence (LIS) minimal range-move reordering.
- **`spoticli-tx`**: Conservation-of-Music `Plan` compiler (`create`, `add`, `move`, `rename`, `split`, `dedupe`, `rm`, `sort`, `unfollow`, `undo`), `E_WOULD_ORPHAN` guard, `[A, B, A]` duplicate-safe occurrence removal via URI delete + positional re-insert, `E_LOCAL_UNREPRESENTABLE` guard for `spotify:local:` tracks, BLAKE3 `--expect` digest verification, `StepProgress` mid-step checkpointing + partial reorder undo, `Vec<Option<String>>` slot-aligned playlist readback, and 40-URI batched follow/unfollow execution.
- **`spoticli-cli`**: Fast `< 3 ms` zero-IO startup, forgiving alias/typo pre-parser (`W_NORMALIZED`), live clap schema introspection (`introspect [cmd]`), compact >200-item plan summaries (`plan show --full` for raw arrays), post-apply mirror refresh, and structured `robot-docs` / `capabilities` / `doctor` commands.

---

## 2. Key Safety Invariants & Subsystem Mechanics

### Display (`--limit`) vs. Membership (`--take`)
In agentic workflows, previewing a handful of tracks must never silently shrink the set operated on by downstream clustering or playlist mutations:
- `--limit N` controls how many rows are rendered to `stdout`.
- `--take N` truncates the underlying selection membership before saving to `s:<name>`.
- Every response envelope explicitly reports both `meta.selected` and `meta.shown`.

### Storage, Mirror Pruning & FTS5 Consistency (`spoticli-store`)
- `set import <file> --save-as s:<name> [--provenance <text>] [--keep-unplayable] [--offline]` validates every URI before spending quota. It ignores blank lines and text after `#`, keeps first occurrences in order, and resolves distinct mirror misses through `GET /tracks?ids=`. Offline imports skip that lookup. Only an exact ID and URI match is cached. Null results and relinked substitutes leave the requested URI in `absent`. The report lists newly cached URIs in `fetched`, repeated URIs in `duplicates` and known unplayable URIs in `unplayable`. Only `--keep-unplayable` retains greyed-out tracks in the selection.
- All catalog reads finish before the transaction that writes tracks, the search index, artist credits, release information and the ordered set. Import never adds occurrences or likes. A failed batch, quota refusal, malformed manifest or entirely ineligible selection leaves the old set intact. The independent quota ledger retains charges for attempted requests. Saved selections preserve `added_at` when available.
- Opening an existing mirror adds `track_releases`, `saved_albums`, `album_homes` and the nullable set member date. Playlist and liked-track payloads supply album ID, album type, release track count, disc number, track number and duration. Use `sync --full` to backfill unchanged playlists. There are no per-track requests.
- `select` and `items` read danceability, acousticness and instrumentalness from `audio_features` for comparisons and ranges. Absent values evaluate to Unknown, including under negation.
- **Persisted Clusters & Mirror Metadata**: `cluster_runs` stores serialized `ClusterRun` payloads keyed by monotonic `run_id` (`id_sequences` prefix `c`), and `cluster_members` stores indexed `(run_id, grp, ord)` rows so `c:<run>` and `c:<run>.<group>` act as first-class sources and `in:` targets across `items`, `select`, `find`, `cluster`, `split`, `create --from`, and `add`. `mirror_meta` records mirror-level markers (such as streaming-history import state).
- **Atomic Liked Pruning (`replace_liked`)**: Full syncs reconcile `liked_tracks` inside a single SQLite transaction—upserting every currently saved track and deleting tracks no longer present in `/me/tracks`—so unliked tracks do not linger and skew orphan counts.
- **FTS5 Tag Preservation & Liked-Only Indexing**: Both `ingest_playlist_view` and `upsert_liked` / `replace_liked` refresh `tracks_fts` via `refresh_track_fts`, which re-reads `tracks` joined with `GROUP_CONCAT(track_tags.tag, ' ')` before replacing the FTS row. Re-syncing playlists never wipes existing genre tags from `tracks_fts`, and liked-only tracks (tracks not in any playlist) are immediately searchable in lexical and hybrid `find` / `pack`.

### Clustering Fallback & History-Gated Audit (`spoticli-graph`)
- Import all Extended Streaming History and Account data JSON files together. The importer resolves Account artist/title pairs only when unambiguous, deduplicates by URI, timestamp and milliseconds played, then writes per-track totals in one transaction. Account timestamps have minute precision. Matching Extended events take priority. The report separates matched, skipped and duplicate events and gives the first and last matched dates. A positive `trackdone` or at least 90% of a known duration can qualify below 30 seconds. An explicit `fwdbtn` is a skip.
- **Acoustic k-means++ Fallback**: When Spotify Development Mode returns empty artist genres or tags leave fewer than `k` distinct prototypes, `build_tag_or_acoustic_prototypes` automatically supplements remaining clusters via `build_acoustic_prototypes`: deterministic farthest-point seeding (no RNG) in normalized 3D `(bpm, energy, valence)` space followed by up to 10 iterations of Lloyd's k-means refinement and deterministic energy/BPM label generation.
- **History-Gated `unplayed` Flag**: `audit_dead_playlists` checks `store.has_history_imported()` (backed by `mirror_meta` / recorded play counts) before emitting the `unplayed` flag on stale playlists with zero plays, preventing false positives when a user has never run `spoticli history import`.

### Playlist Surgery, Slot Alignment & Mid-Step Recovery (`spoticli-tx`)
- Guarded scans bracket item pages with snapshots from `GET /playlists/{id}?fields=snapshot_id`. A difference discards the entire read and starts again at offset zero, with up to three retries. A missing snapshot or persistent churn fails with `E_SNAPSHOT_CONFLICT`. Metadata changes including renames refresh both snapshot and slots. Bulk sync uses the snapshot from `GET /me/playlists`.
- Apply and resume keep the same HTTP runtime and wait for the same rolling budget through refresh. If refresh fails after confirmation, the run retains its execution status and the response warns with `W_MIRROR_STALE`. The mirror detaches the old view and snapshot and marks the playlist unobserved. This excludes it from permanent homes and blocks new edits and persisted plans with `E_STALE` until sync hydrates it.
- A standalone add can reuse a complete local view when its snapshot, the plan and the live preflight match. Otherwise the guard pages the current contents and checks for an already appended prefix. The last POST snapshot can open the verification scan. A missing POST snapshot requires an extra metadata read. The confirmed pages and closing snapshot supply the mirror refresh.
- **Playlist Surgery Steps**: `PlanStep::AppendItemsToPlaylist` guards appends with `expected_snapshot` and `base_len`, verifying prefix alignment on retry so crash recovery never appends duplicate chunks (`add` and the copy-first phase of `move`). `PlanStep::UpdatePlaylistDetails` records `prev_name`, `prev_description`, and `prev_public` alongside new values so `compile_undo_plan` restores prior metadata cleanly (`rename` and `create --description/--public`).
- **`Unavailable` Slot Alignment (`Vec<Option<String>>`)**: `RemotePort::fetch_playlist_state` returns `(Option<String>, Vec<Option<String>>)` where `None` preserves `ItemKind::Unavailable` (`item: null`) slots. Readback verification (`AddItemsAndVerify`, `AppendItemsToPlaylist`) and `ReinsertSurvivedDuplicates` never shift indices past unavailable slots.
- **`[A, B, A]` Duplicate Occurrence Deletion**: Spotify's `DELETE /v1/playlists/{id}/items` deletes **all** occurrences of a URI. Removing only `v1/2` (`A`) from `[A, B, A]` compiles to `DeleteUriFromPlaylist` pinned to `expected_snapshot` followed by `ReinsertSurvivedDuplicates` restoring `v1/0` at index `0`.
- **Longest Increasing Subsequence (LIS) Reordering**: Overwriting a playlist via `PUT /v1/playlists/{id}/items` resets `added_at` timestamps and fails on `spotify:local:` entries. `spoticli-graph::compute_lis_range_moves` keeps the LIS in place and emits only minimal `range_start / insert_before / range_length` moves (`LisRangeReorder`).
- **Mid-Step Checkpointing & Partial Reorder Undo**: `RunRecord.step_progress` maps `step_idx -> StepProgress { completed_units, last_snapshot }`. Both `DeleteUriFromPlaylist` (per 100-URI chunk) and `LisRangeReorder` (per range move) verify `last_snapshot` and advance `completed_units` after each call, so `run resume` skips already-applied chunks/moves and `compile_undo_reorder_lis` algebraically inverts `&moves[..completed_units]` even when a sort halted midway.
- **Batched Follow / Unfollow**: `execute_or_resume_plan` coalesces consecutive pending `UnfollowPlaylist` or `FollowPlaylist` steps up to `LIBRARY_URIS_BATCH_LIMIT` (`40`) into a single `DELETE /me/library` or `PUT /me/library` call via `RemotePort::unfollow_uris` / `follow_uris`.

### Permanent homes for Liked Songs

`save-album` and `unlike` compile separate digest-gated plans with at most 40 URIs per step. Apply album saves or playlist additions first. Album saves check membership before writing and verify new saves afterward. The run records which albums it added so undo preserves prior saves.

Each unlike step binds every exact track URI to a complete owned playlist or a verified saved album joined by release ID. Neither Liked Songs nor followed playlists qualify. Unplayable tracks stay liked by default. `--allow-unplayable` retains the home requirement. Apply and resume check pending homes against the mirror and verify live ownership and playlist contents or saved album membership before removal. Retiring a required home in the same plan fails with `E_WOULD_ORPHAN`. Undo compiles a re-like plan. Restore any album-dependent likes before undoing the album save.

### Unfollow and the Orphan Guard
`spoticli unfollow <pl...>` compiles one plan for the whole set across owned, collaborative, and `Coverage::Restricted` playlists (`Coverage::Unobserved` fails with `E_STALE` until `sync` runs). A track is orphaned when it is not in Liked Songs and every mirrored playlist holding it is in the set, so unfollowing two playlists that share a track counts that track once, against both. `--orphans forbid` (default) refuses with `E_WOULD_ORPHAN`, `--orphans liked` saves orphans to Liked Songs before any unfollow, and `--orphans allow` accepts the loss. Unfollowed playlists keep their items on Spotify; `spoticli run undo <run>` compiles a plan that follows them again. Once a run confirms mutations, `plan apply` / `run resume` refreshes the local mirror (dropping confirmed unfollows and updating modified playlists), and `sync` drops any playlist missing from `/me/playlists`, so later orphan checks never count stale state.

### Rendering, Compact Plans & Schema Introspection (`spoticli-core` / `spoticli-cli`)
- **Adaptive Rendering**: `OutputFormat::Auto` checks `stdout.is_terminal()` and selects `OutputFormat::Human` on a TTY (clean headers `[kind] selected=… shown=…`, aligned Unicode-safe tables, empty-column elision, `next:` hints) and `OutputFormat::Toon` (`tru`) when piped.
- **Compact Plan Views**: Plans containing steps with >200 URIs or range moves render summarized step previews by default to keep agent context small; `plan show <id> --full` outputs raw unabridged arrays while the BLAKE3 digest always covers the complete plan.
- **Clap Introspection**: `spoticli introspect [cmd]` walks the live `clap::Command` definition (`Cli::command()`) to emit machine-readable subcommands, arguments, flags, defaults, and error codes so agents never guess CLI syntax.

---

## 3. Rate Limits, Automatic 401 Refresh & Transient Failures

Spotify counts requests in a rolling 30-second window and, on the Personal tier, in quota buckets per developer account. It publishes neither the window count nor the bucket limits, and a quota `429` can block the account for about 24 hours. `spoticli` therefore stays below limits it chose itself (§4) instead of probing for the real ones. Four layers sit between a command and the network, in this order:

- **Estimate before the first request.** `sync`, `enrich`, `plan apply`, and `run resume` compute their request count from the mirror, then compare it with the window budget and with what is left of each daily cap. The numbers appear as `request_estimate` in the command output (`spotify_requests`, `duration_s`, `window_budget`, `quota_24h.{catalog,read,write,total}.{needed,used_24h,cap,left}`, `fits_now`, `fits_in_s`, `days_needed`) and `plan show` carries the same field. `plan apply` and `run resume` refuse to start (`E_QUOTA` with `retry_after_s`, no request sent) when the run does not fit now but fits after a wait. A plan that needs more than one 24-hour window starts and stops at the cap. `sync` and `enrich` always start, because both resume from the mirror.
- **Daily quota gate.** `Channel::send` calls the `QuotaGate` before every attempt, retries included. The gate reads and writes the ledger in `mirror_meta` (keys `quota.spotify.<bucket>.<hour>`, one counter per bucket and clock hour, dropped once the hour is 24 hours old). The buckets are spoticli's own: `catalog` costs one unit per ID, as the Spotify docs state for multi-ID requests; `read` and `write` cost one unit per request. When a request would cross a bucket cap or the total cap, the gate refuses it, the request is not sent, and the command stops at a resumable point with `E_QUOTA`, `retry_after_s`, and exit code 6 (`plan apply` leaves the run `partial` for `run resume`). `SPOTICLI_SPOTIFY_DAILY_CAPS="catalog=300,read=600,write=300,total=600"` overrides any subset of the caps. `spoticli doctor` shows the ledger as `rate_limits.spotify_quota_24h` without a network call. ReccoBeats has no ledger: it publishes no daily limit and none was observed.
- **Window budget.** `Pacer` (GCRA) admits at most `RequestBudget::max_requests` request starts in any rolling window: 60 per 30 s for Spotify (10 back to back, then one every 600 ms) and 120 per 30 s for ReccoBeats. `SPOTICLI_SPOTIFY_BUDGET` and `SPOTICLI_RECCOBEATS_BUDGET` override the request count.
- **`429` rule.** The first `429` of a run is waited out (`Retry-After`, else 1 s) and retried once; the run then continues at half speed with no burst. The second `429`, a `"reason": "QUOTA_EXCEEDED"` body, or a `Retry-After` above the policy's longest wait stops the run with `E_RATE_LIMITED` or `E_QUOTA`. `RetryPolicy::PATIENT` (300 s) serves `sync`, `enrich`, `plan apply`, and `run resume`; `RetryPolicy::FAIL_FAST` (2 s) serves short commands. The stop is recorded in `mirror_meta` (`rate_block.<upstream>`), and until it ends every live command fails at once with the remaining `retry_after_s` and sends nothing, token refresh included. Wait notices go to `stderr`, also in non-TTY sessions.

Other rules of the HTTP layer:

- **Catalog import.** The [December Personal-tier changes](https://developer.spotify.com/personal/documentation/web-api/references/changes/december-2026) restored batch track lookup. `set import` uses the same patient client, quota gate and pacer as sync. It prints the estimate to stderr before fetching. The full import must fit both catalog and total caps. Cached and offline imports skip authentication and report zero requests and a null estimate.
- **Fewer requests.** `sync` skips playlists whose `snapshot_id` is unchanged. `enrich` fetches artists in batches of 50 with `GET /artists?ids=`; the first batch is a probe of 20 artists, and when it returns no genre the phase stops and `mirror_meta.genres_unavailable` keeps later runs from asking again until `enrich --recheck-genres`. A `403` or `404` on the batch endpoint stops the genre phase with `W_ARTIST_BATCH_UNAVAILABLE`; `enrich` never falls back to one request per artist.
- **Transient failures.** A `5xx` answer or a dropped connection is retried only for reads and idempotent writes (library save/remove, playlist details). Adds, deletes, reorders, and creates are never resent by the HTTP layer: a lost response can hide an applied change, so the run ledger verifies the remote state and `run resume` continues from there.
- **Proactive & Mid-Run 401 Token Refresh**: `auth::live_session` proactively refreshes stored OAuth tokens within 60 s of expiry and wires a `TokenRefresher` closure onto `SpotifyClient`. If an access token expires mid-run (e.g. during a long `sync`, `enrich`, or `plan apply`), `SpotifyClient::send_with_backoff` catches HTTP `401`, serializes one refresh under `refresh_lock`, saves any rotated refresh token atomically to `auth.json` (mode `0600`), updates the shared bearer token, and retries the request once cleanly.

---

## 4. Upstream limits

Every upstream limit `spoticli` relies on is a constant in `crates/spoticli-api/src/limits.rs`. Each constant carries its value, its status, and one source URL, in its doc comment and as a row of `limits::TABLE`, which `spoticli capabilities` prints as `upstream_limits`. The tables below mirror that module. The status column means:

- **documented**: the upstream's own documentation states the number.
- **observed**: no official number exists; a live run or a public report showed it.
- **chosen**: a safety margin picked by `spoticli`. The upstream publishes no number, or `spoticli` stays below the published one on purpose.

The evidence behind the chosen Spotify numbers is one live run on 2026-12-09: a full `sync` (about 865 requests in 4 min 47 s) met no `429`; 601 single-artist lookups then ended in a `429` with `Retry-After: 86331`.

### Request rate and `429` handling

| Constant | Value | Status | What it is | Source |
|---|---|---|---|---|
| `SPOTIFY_WINDOW_SECS` | 30 | documented | Rolling window in which Spotify counts requests | [rate limits](https://developer.spotify.com/documentation/web-api/concepts/rate-limits) |
| `SPOTIFY_REQUESTS_PER_WINDOW` | 60 | chosen | Most request starts per window; two thirds of the rate of the 2026-12-09 sync (about 90 per 30 s) | [rate limits, Personal](https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal) |
| `SPOTIFY_BURST` | 10 | chosen | Requests that may start back to back before pacing begins | same |
| `RECCOBEATS_WINDOW_SECS` | 30 | chosen | Window used to pace ReccoBeats | [ReccoBeats rate limiting](https://reccobeats.com/docs/documentation/rate-limiting) |
| `RECCOBEATS_REQUESTS_PER_WINDOW` | 120 | chosen | Most request starts per window; 737 back-to-back batches ran clean on 2026-12-09 | same |
| `RECCOBEATS_BURST` | 10 | chosen | Requests that may start back to back | same |
| `RATE_LIMIT_RETRIES_PER_RUN` | 1 | chosen | `429` responses one run waits out; Spotify allows three to five retries per request | [rate limits, Personal](https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal) |
| `PATIENT_MAX_WAIT_SECS` | 300 | chosen | Longest `Retry-After` a long run waits out | same |
| `FAIL_FAST_MAX_WAIT_SECS` | 2 | chosen | Longest `Retry-After` a short command waits out | same |
| `QUOTA_FALLBACK_WAIT_SECS` | 3,600 | chosen | Block recorded for a `QUOTA_EXCEEDED` answer without `Retry-After` | same |

### Daily quota (spoticli's own ledger)

| Constant | Value | Status | What it is | Source |
|---|---|---|---|---|
| `DAILY_WINDOW_SECS` | 86,400 | chosen | Period of the ledger; the 2026-12-09 block lasted 86,331 s | [rate limits, Personal](https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal) |
| `SPOTIFY_DAILY_CAP_CATALOG` | 300 | chosen | Artist and track IDs per rolling 24 h, one unit per requested ID including unavailable results | same |
| `SPOTIFY_DAILY_CAP_READ` | 600 | chosen | Library and playlist read requests per rolling 24 h; kept at the total cap, since the 2026-12-12 block came after 622 reads and 184 writes | same |
| `SPOTIFY_DAILY_CAP_WRITE` | 300 | chosen | `POST`, `PUT`, and `DELETE` requests per rolling 24 h; no evidence exists for writes | same |
| `SPOTIFY_DAILY_CAP_TOTAL` | 600 | chosen | All units per rolling 24 h; 75% of the 806 requests (18 minutes, no other traffic in the previous 24 h) after which Spotify answered `QUOTA_EXCEEDED` on 2026-12-12, with a `Retry-After` ending 24 h after the first of them | same |
| `GENRE_PROBE_BATCH` | 20 | chosen | Artists `enrich` fetches before it decides that Spotify serves no genres | [February 2026 changes](https://developer.spotify.com/personal/documentation/web-api/references/changes/february-2026) |

### Page and batch sizes

| Constant | Value | Status | What it is | Source |
|---|---|---|---|---|
| `PLAYLISTS_PAGE_LIMIT` | 50 | documented | Maximum `limit` of `GET /me/playlists` | [read playlists](https://developer.spotify.com/personal/documentation/web-api/tutorials/read-playlists) |
| `SAVED_TRACKS_PAGE_LIMIT` | 50 | documented | Maximum `limit` of `GET /me/tracks` | [Personal OpenAPI spec](https://developer.spotify.com/reference/web-api/open-api-schema-personal.yaml) |
| `PLAYLIST_ITEMS_READ_LIMIT` | 100 | documented | Maximum `limit` of `GET /playlists/{id}/items` | [Personal OpenAPI spec](https://developer.spotify.com/reference/web-api/open-api-schema-personal.yaml) |
| `PLAYLIST_ITEMS_WRITE_LIMIT` | 100 | documented | Maximum items per `POST` or `DELETE /playlists/{id}/items` | same |
| `PLAYLIST_MAX_ITEMS` | 10,000 | observed | Largest playlist Spotify accepts; the Web API docs state no cap | [community thread](https://community.spotify.com/t5/Spotify-for-Developers/Hard-limit-on-playlist-changes/m-p/5822415) |
| `LIBRARY_URIS_BATCH_LIMIT` | 40 | documented | Maximum URIs per `PUT` or `DELETE /me/library` | [Personal OpenAPI spec](https://developer.spotify.com/reference/web-api/open-api-schema-personal.yaml) |
| `ARTISTS_BATCH_LIMIT` | 50 | documented | Maximum IDs per `GET /artists`; each ID costs one quota unit | [December 2026 changes](https://developer.spotify.com/personal/documentation/web-api/references/changes/december-2026) |
| `TRACKS_BATCH_LIMIT` | 100 | documented | Maximum IDs per `GET /tracks`, one catalog unit per ID | [Get Several Tracks](https://developer.spotify.com/personal/documentation/web-api/reference/get-several-tracks) |
| `CATALOG_SEARCH_DEV_LIMIT` | 10 | documented | Maximum `limit` of `GET /search` | [February 2026 changes](https://developer.spotify.com/personal/documentation/web-api/references/changes/february-2026) |
| `RECCOBEATS_BATCH_LIMIT` | 40 | observed | Track IDs per `GET /audio-features`; 737 batches of 40 were accepted on 2026-12-09 | [ReccoBeats audio features](https://reccobeats.com/docs/apis/get-audio-features) |

### Tokens and transport

| Constant | Value | Status | What it is | Source |
|---|---|---|---|---|
| `ACCESS_TOKEN_LIFETIME_SECS` | 3,600 | documented | Lifetime of an access token; `spoticli` reads `expires_in` from each token response | [access token](https://developer.spotify.com/personal/documentation/web-api/concepts/access-token) |
| `TOKEN_REFRESH_MARGIN_SECS` | 60 | chosen | How long before expiry `spoticli` refreshes the token | [refresh tokens](https://developer.spotify.com/personal/documentation/web-api/concepts/refresh-tokens) |
| `REFRESH_TOKEN_LIFETIME_DAYS` | 180 | documented | Lifetime of a refresh token, counted from `spoticli auth login`; a refresh does not extend it | same |
| `HTTP_TIMEOUT_SECS` | 20 | chosen | Client-side timeout of one HTTP request | [API calls](https://developer.spotify.com/personal/documentation/web-api/concepts/api-calls) |

### What the upstreams do not publish

| Upstream | Unknown | What the docs say | Source |
|---|---|---|---|
| Spotify Web API | Requests allowed per 30 s window | "Short period" on the Personal page; no number on any page | [rate limits, Personal](https://developer.spotify.com/personal/documentation/web-api/concepts/rate-limits-personal) |
| Spotify Web API | Quota buckets, their limits, and their period | Endpoints are grouped into quota buckets; groupings and limits are not published. Quotas count per developer account across all its apps. A quota `429` carries `"reason": "QUOTA_EXCEEDED"` and must not be retried | same, and [July 2026 changes](https://developer.spotify.com/personal/documentation/web-api/references/changes/july-2026) |
| Spotify Web API | Longest `Retry-After` | Not stated. Observed: 86,331 s (own run) and 68,167 s (public report) | [community report](https://community.spotify.com/t5/Spotify-for-Developers/Spotify-API-returning-extremely-high-Retry-After-value-68167/td-p/7502369) |
| Spotify Accounts (`/api/token`) | Rate limit of the token endpoint | Not stated | [refresh tokens](https://developer.spotify.com/personal/documentation/web-api/concepts/refresh-tokens) |
| ReccoBeats | Every limit | Limits are "configured internally"; a `429` carries `Retry-After` | [ReccoBeats rate limiting](https://reccobeats.com/docs/documentation/rate-limiting) |

The quota ledger counts every Web API request of `sync`, `enrich`, `set import`, `plan apply`, and `run resume`. It does not count requests to the Accounts service (login, token refresh) or the single `GET /me` of `spoticli auth login`. Other apps of the same developer account draw on the same Spotify quota and are invisible to the ledger.

### Documented Spotify facts that need no constant

- A `snapshot_id` stays valid for up to 20 later changes of the playlist ([playlists](https://developer.spotify.com/personal/documentation/web-api/concepts/playlists)). A snapshot-guarded plan step reads the current snapshot before it writes and fails with `E_SNAPSHOT_CONFLICT` on a mismatch, so `spoticli` never sends an old one.
- A user is "generally limited to a maximum of 11000 playlists", and `GET /search` accepts an `offset` up to 1,000 ([Personal OpenAPI spec](https://developer.spotify.com/reference/web-api/open-api-schema-personal.yaml)).
- A Personal-tier app serves its owner and up to five other users, and the owner needs Premium ([access tiers](https://developer.spotify.com/personal/documentation/web-api/concepts/access-tiers)).

### Other genre sources (not called today)

Spotify returned `genres: []` for all 601 artists on 2026-12-09. These services could supply genres; their limits are listed so a future adapter starts inside them.

- **MusicBrainz**: 1 request per second per IP on average, and a meaningful `User-Agent` is required; documented ([rate limiting](https://musicbrainz.org/doc/MusicBrainz_API/Rate_Limiting)).
- **Last.fm**: 2 requests per second on average over any rolling 5 minutes and 50,000 requests per calendar month; documented ([API terms of service](https://www.last.fm/api/tos)).
- **Discogs**: 60 requests per minute authenticated, 25 unauthenticated, with `X-Discogs-Ratelimit` headers; observed, because the official page ([developers](https://www.discogs.com/developers/)) refused an automated fetch and the numbers come from a [client-library mirror](https://python3-discogs-client.readthedocs.io/en/v2.3.12/requests_rate_limit.html).
- **Wikidata Query Service**: 60 s of processing time per 60 s per client, 30 error queries per minute, and 5 parallel queries per IP; documented ([user manual](https://www.mediawiki.org/wiki/Wikidata_Query_Service/User_Manual)).

### What the caps mean for a large reorganization

Removing 7,900 likes (198 requests), saving 270 new albums (7), renaming 100 playlists (100) and adding 300 tracks evenly to 10 existing playlists (10) takes 315 writes. Budget at least two rolling 24 h windows under the default 300-write cap. Check `plan show` for each digest. Ownership, playlist contents, album membership, verification and mirror refresh also consume the read and total budgets. A quota stop requires waiting for capacity before resuming.

Estimate a full sync by counting listing and liked pages at 50 each and rounding up the item pages separately for each readable playlist at 100 each. The 213-playlist mock needs 220 reads including 5 listing pages, 214 item pages and 1 liked page. Later syncs skip unchanged snapshots.

With a matching mirror and a snapshot in the write response, a standalone add of up to 100 tracks to a playlist of up to 100 costs four or five requests. These cover preflight, one write, one or two verification pages and the closing snapshot. Adding 250 to 10 costs eight requests. Estimates assume the normal path. The ledger counts extra reads on drift, missing write snapshots and retries.
