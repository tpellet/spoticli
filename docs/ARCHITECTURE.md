# `spoticli` Architecture & Protocol Specification

## 1. Layered Workspace Boundaries

`spoticli` enforces strict top-down crate dependencies (`#!(forbid(unsafe_code))` workspace-wide):

- **`spoticli-core`**: Pure data structures, BLAKE3 `PlanDigest`, short-reference parser (`p:`, `t:`, `s:`, `c:`, `v<view>/<pos>`, `liked`, `open.spotify.com` URL normalization), unified boolean/range Query AST with three-valued (`True | False | Unknown`) evaluation, typed `ErrorCode` + exit-code mapping, and `tru` (`toon_rust`) serialization.
- **`spoticli-store`**: Embedded SQLite (`WAL` mode, `FTS5` with `unicode61 remove_diacritics 2`) storing immutable `views`, ordered playlist `occurrences`, `tracks`, `audio_features`, `track_tags`, `liked_tracks`, named `sets`, `plans`, and `runs`.
- **`spoticli-api`**: 2026 Spotify Web API adapter (`POST /me/playlists`, `/playlists/{id}/items`, `/me/library`), RFC 7636 PKCE S256 challenge builder with `127.0.0.1` loopback validation, asymmetric Development Mode batch constants (`50` item reads, `100` item writes, `40` library URIs, `10` catalog search), and ReccoBeats batch audio-feature enrichment (`40` Spotify Track IDs/request).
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
