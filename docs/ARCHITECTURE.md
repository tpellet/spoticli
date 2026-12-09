# `spoticli` Architecture & Protocol Specification

## 1. Layered Workspace Boundaries

`spoticli` enforces strict top-down crate dependencies (`#!(forbid(unsafe_code))` workspace-wide):

- **`spoticli-core`**: Pure data structures, BLAKE3 `PlanDigest`, short-reference parser (`p:`, `t:`, `s:`, `c:`, `v<view>/<pos>`, `liked`, `open.spotify.com` URL normalization), unified boolean/range Query AST with three-valued (`True | False | Unknown`) evaluation, typed `ErrorCode` + exit-code mapping, and `tru` (`toon_rust`) serialization.
- **`spoticli-store`**: Embedded SQLite (`WAL` mode, `FTS5` with `unicode61 remove_diacritics 2`) storing immutable `views`, ordered playlist `occurrences`, `tracks`, `audio_features`, `track_tags`, `liked_tracks`, named `sets`, `plans`, and `runs`.
- **`spoticli-api`**: 2026 Spotify Web API adapter (`POST /me/playlists`, `/playlists/{id}/items`, `/me/library`, `GET /me`, `GET /artists/{id}`), RFC 7636 PKCE S256 login with `127.0.0.1` loopback validation and the accounts token endpoint (code exchange and refresh), asymmetric Development Mode batch constants (`50` item reads, `100` item writes, `40` library URIs, `10` catalog search), ReccoBeats batch audio-feature enrichment (`40` Spotify Track IDs/request), and one request throttle per upstream (see §3).
- **`spoticli-search`**: Two-tier retrieval combining SQLite FTS5 BM25 lexical ranking with deterministic 256-dim signed feature-hashing cosine similarity via Reciprocal Rank Fusion ($k = 60$), plus token-budgeted `EvidencePack` construction.
- **`spoticli-graph`**: Library-wide Jaccard/containment DAG for dead-playlist triage (`empty`, `tiny`, `default-name`, `stale`, `unplayed`, `rot`, `twin`, `subsumed`, `foreign`), Shannon entropy scoring across tags/decades/artists for potpourri detection, seeded prototype clustering, and Longest Increasing Subsequence (LIS) minimal range-move reordering.
- **`spoticli-tx`**: Conservation-of-Music `Plan` compiler (`E_WOULD_ORPHAN` guard, `[A, B, A]` duplicate-safe occurrence removal via URI delete + positional re-insert, `E_LOCAL_UNREPRESENTABLE` guard for `spotify:local:` tracks, and BLAKE3 `--expect` digest verification).
- **`spoticli-cli`**: Fast `< 3 ms` zero-IO startup, forgiving alias/typo pre-parser (`W_NORMALIZED`), and structured `robot-docs` / `capabilities` / `introspect` / `doctor` commands.

---

## 2. Key Safety Invariants

### Display (`--limit`) vs. Membership (`--take`)
In agentic workflows, previewing a handful of tracks must never silently shrink the set operated on by downstream clustering or playlist mutations:
- `--limit N` controls how many rows are rendered to `stdout`.
- `--take N` truncates the underlying selection membership before saving to `s:<name>`.
- Every response envelope explicitly reports both `meta.selected` and `meta.shown`.

### `[A, B, A]` Duplicate Occurrence Deletion
Spotify's `DELETE /v1/playlists/{id}/items` endpoint deletes **all** occurrences of a given track URI when invoked with URI entries. When a user or agent requests removing only `v1/2` (`A`) from `[A, B, A]`, `spoticli-tx` compiles a two-step plan:
1. `delete_uri_from_playlist` for `A` pinned to `expected_snapshot`.
2. `reinsert_survived_duplicates` restoring `v1/0` at index `0`.

### Longest Increasing Subsequence (LIS) Reordering
Overwriting a playlist via `PUT /v1/playlists/{id}/items` resets `added_at` timestamps on every track and fails on `spotify:local:` entries. `spoticli-graph::compute_lis_range_moves` identifies the longest subsequence already in target order and emits only the minimal `range_start / insert_before / range_length` moves needed to sort the remaining items in place.

### Unfollow and the Orphan Guard
`spoticli unfollow <pl...>` compiles one plan for the whole set. A track is orphaned when it is not in Liked Songs and every mirrored playlist holding it is in the set, so unfollowing two playlists that share a track counts that track once, against both. `--orphans forbid` (default) refuses with `E_WOULD_ORPHAN`, `--orphans liked` saves orphans to Liked Songs before any unfollow, and `--orphans allow` accepts the loss. Unfollowed playlists keep their items on Spotify; `spoticli run undo <run>` compiles a plan that follows them again. Once a run confirms an unfollow, `plan apply` drops that playlist from the mirror, and `sync` drops any playlist missing from `/me/playlists`, so later orphan checks never count a playlist the user no longer follows.

---

## 3. Rate Limits and Transient Failures

Spotify limits each app over a rolling 30-second window and answers `429` with `Retry-After`. Every request to one upstream (Spotify or ReccoBeats) goes through a shared throttle:

- A `429` holds every later request until `Retry-After` has passed (1 s, 2 s, 4 s … when the header is missing) and doubles the spacing between request starts, from 250 ms up to 5 s. Each success shrinks the spacing by 1%, so a long `sync` settles just under the limit instead of hitting it again and again.
- A `429` is always retried, because the server rejected the request without applying it. A `5xx` answer or a dropped connection is retried only for reads and idempotent writes (library save/remove, playlist details). Adds, deletes, reorders and creates are never resent by the HTTP layer: a lost response can hide an applied change, so the run ledger verifies the remote state and `run resume` continues from there.
- `RetryPolicy::FAIL_FAST` (2 retries, 2 s longest pause) serves short interactive commands. `RetryPolicy::PATIENT` (8 retries, 300 s longest pause) serves `sync`, `enrich`, `plan apply` and `run resume`, and prints each pause of 2 s or more on a terminal. A longer `Retry-After` fails with `E_RATE_LIMITED` and `retry_after`; `sync` skips playlists whose `snapshot_id` is unchanged and `enrich` skips tracks and artists already looked up, so rerunning resumes the work.
