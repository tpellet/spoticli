# `spoticli`

**Blazingly fast, agent-first Rust CLI and local SQLite + FTS5 + vector mirror for Spotify library surgery, dead-playlist cleanup, and potpourri playlist reclustering.**

`spoticli` turns a sprawling Spotify account—hundreds of stale playlists, thousands of Liked Songs, and multi-thousand-track "potpourri" playlists—into a fast, local, transactional workspace that AI coding/personal agents (Claude Code, Codex, Gemini/AGY) and humans can inspect, search, cluster, and reorganize without context blowup or lost music.

---

## Why `spoticli` Exists

Standard SaaS chat connectors cap playlist reads at 20–50 items, omit bulk write/reorder/unfollow operations, or dump hundreds of kilobytes of raw JSON into an LLM's context window. Meanwhile, Spotify's 2024–2026 Web API changes broke legacy Python scripts (`GET /audio-features` removed for Development Mode apps, `http://localhost` redirect URIs banned in favor of `http://127.0.0.1`, `POST /users/{id}/playlists` replaced by `POST /me/playlists`, `/tracks` replaced by `/items`, and asymmetric `50 / 100 / 40 / 10` Development Mode batch limits).

`spoticli` solves this from first principles in pure, `#![forbid(unsafe_code)]` Rust:

1. **Zero-Latency Local Mirror (`SQLite WAL + FTS5`)**: Incremental `snapshot_id` delta syncs keep playlists, Liked Songs, ISRCs, artist links, and enrichment local so reads, audits, and clustering execute in milliseconds with zero network calls. Full syncs atomically prune unliked tracks from `liked_tracks` (`replace_liked`), drop unfollowed playlists, and successful `plan apply` / `run resume` executions refresh the local mirror automatically.
2. **Adaptive Output (`Human` TTY vs. Piped `TOON`) & Progressive Disclosure**: Renders structured, aligned human tables and key-value sections on interactive TTYs (`OutputFormat::Human`), and automatically switches to Token-Oriented Object Notation via [`tru` (`toon_rust`)](https://github.com/Dicklesworthstone/toon_rust) when piped to an agent or script (`--json` / `--robot-format toon|json|jsonl|compact|human`). Inspect 300 playlists in ~180 tokens (`triage`), filter playlists with `ls --where "owned:true items:>=20"`, profile a 4,000-track playlist in ~250 tokens (`show`), or partition it into ~60-token Cluster Cards (`cluster`).
3. **`--limit` (Preview) vs. `--take` (Membership) Separation**: Previewing 6 sample rows (`spoticli select p:37i9 --where "bpm:120..132" --limit 6 --save-as s:house`) still binds `s:house` to **all** matching occurrences. Display pagination can never accidentally truncate a batch operation.
4. **Occurrence-Exact Fidelity (`v7/184`)**: Playlists are modeled as ordered sequences of occurrences—preserving duplicate tracks (`[A, B, A]`), `spotify:local:` files, episodes, and `Unavailable` (`item: null`) slots without index drift.
5. **Full Playlist Surgery, Conservation of Music & Verified Plans**:
   - Destructive or structural edits (`create --from`, `add --to`, `move --from --to`, `rename`, `dedupe`, `rm`, `sort`, `split`, `unfollow`) compile to a BLAKE3-digested `Plan` first (`spoticli plan apply <id> --expect <digest>`).
   - **Compact Plan Summaries**: Plans with steps exceeding 200 items summarize long URI/move arrays by default so large edits never blow up agent context; pass `spoticli plan show <id> --full` for raw unabridged arrays (the BLAKE3 digest always hashes the full canonical plan).
   - **Orphan Guard (`E_WOULD_ORPHAN`)**: Refuses to remove or unfollow the last copy of a track across your playlists and Liked Songs unless `--orphans liked` (salvage) or `--orphans allow` is explicit—including batch unfollows across owned, collaborative, and `Coverage::Restricted` foreign playlists (sent in 40-URI `DELETE /me/library` batches).
   - **LIS Minimal Range-Move Reordering & DJ Energy Arc**: `sort --by bpm|year|title|artist|added|arc` compiles to minimal Longest Increasing Subsequence `PUT /playlists/{id}/items` range moves so original `added_at` timestamps and `spotify:local:` items survive untouched.
   - **Mid-Step Resumable & Undoable Execution**: `DeleteUriFromPlaylist` (per 100-URI chunk) and `LisRangeReorder` (per range move) checkpoint `StepProgress` mid-step, so `run resume <id>` continues from the exact next chunk/move without duplicates and `run undo <id>` algebraically inverts even a partially executed reorder.
   - **Persisted Clustering & Audition Before Retirement**: `cluster` persists `c:<run>` / `c:<run>.<group>` handles in SQLite—with automatic deterministic 3D `(bpm, energy, valence)` k-means++ fallback when Spotify Dev Mode returns empty artist genres—letting you inspect (`items c:1.1`), refine with active-learning overrides (`cluster c:1 --assign v1/4=2 --label 1="Late Trip-Hop"`), and compile an Audition-Before-Retirement split (`split c:1`) that leaves the source untouched (`source_removals = 0`).
6. **Two-Tier Hybrid Search & Post-2024 Enrichment**: Fuses SQLite FTS5 BM25 lexical search (including liked-only tracks and preserved tags) with pure-Rust 256-dim n-gram/tag vector projections via Reciprocal Rank Fusion (`--mode lexical|hybrid|semantic`), supporting `isrc:` normalized matching and `in:<ref>` across playlists, `liked`, `s:<name>`, and `c:<run>.<group>`. `spoticli enrich` adds tempo, energy, and valence from ReccoBeats (40 Spotify track IDs per call) and tags each track with its artists' Spotify genres; `spoticli history import` adds play and skip counts from Spotify Extended Streaming History (activating the `unplayed` flag in `audit dead`). Enrichment saves after every batch, so an interrupted run resumes where it stopped.
7. **Stays Inside Upstream Limits Instead of Hitting Them**: Spotify publishes neither its request rate nor its daily quotas, and a quota `429` can block a developer account for about 24 hours. `spoticli` therefore paces every request inside a budget (60 Spotify requests per rolling 30 s) and counts its own rolling 24-hour quota in the mirror (300 catalog items, 600 reads, 300 writes, 600 in total; all chosen margins, set with `SPOTICLI_SPOTIFY_DAILY_CAPS`). `sync`, `enrich`, and `plan apply` estimate their request count from the mirror before the first call and print it with the expected duration (`request_estimate` in robot output). A request that would cross a cap is not sent: the command stops at a resumable point with `E_QUOTA` and `retry_after_s`. The first `429` of a run is waited out and retried once; a second `429`, a `QUOTA_EXCEEDED` answer, or a `Retry-After` above 5 minutes stops the run, and the block is recorded so later commands send nothing until it ends (`spoticli doctor` shows it). Adds, deletes, reorders, and creates are never resent blindly, because the plan ledger verifies and resumes them. Stored OAuth tokens refresh before expiry and recover mid-run from HTTP `401` responses. Every limit, with its status (documented, observed, or chosen) and source URL, is in [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md#4-upstream-limits) and in `spoticli capabilities`.
8. **Self-Describing Robot Mode**: `< 3 ms` zero-IO quickstart card on bare `spoticli`, `robot-docs`, `capabilities`, clap-derived `introspect [cmd]`, `doctor`, and forgiving CLI typo/alias normalization (`W_NORMALIZED`).

---

## Acknowledgments

`spoticli` is deeply inspired by—and gratefully acknowledges—**Jeffrey Emanuel** ([@doodlestein](https://x.com/doodlestein) · [@Dicklesworthstone](https://github.com/Dicklesworthstone) · [jeffreyemanuel.com](https://jeffreyemanuel.com)) and his **FrankenSuite** & **Agentic Coding Flywheel** open-source Rust ecosystem:

- **[`toon_rust` (`tru`)](https://github.com/Dicklesworthstone/toon_rust)** — Reference Rust implementation of Token-Oriented Object Notation (TOON), used directly by `spoticli-core` for compact agent output.
- **[`frankensearch`](https://github.com/Dicklesworthstone/frankensearch)** — Inspiration for `spoticli-search`'s two-tier lexical BM25 + vector Reciprocal Rank Fusion (RRF) retrieval pipeline.
- **[`frankentui`](https://github.com/Dicklesworthstone/frankentui)** & **[`frankensqlite`](https://github.com/Dicklesworthstone/frankensqlite)** — Inspiration for strictly layered multi-crate Rust workspaces, `#![forbid(unsafe_code)]` discipline, deterministic execution, and WAL durability patterns.
- **[`coding_agent_session_search` (`cass`)](https://github.com/Dicklesworthstone/coding_agent_session_search)**, **[`beads_rust` (`br`)](https://github.com/Dicklesworthstone/beads_rust)**, and **[`beads_viewer` (`bv`)](https://github.com/Dicklesworthstone/beads_viewer)** — Inspiration for self-describing agent ergonomics (`triage`, `capabilities`, `introspect`, `pack`, `doctor`, `robot-docs`), digest-gated `--plan` / `--expect` safety, and Shannon-entropy / containment-graph triage.
- **[JeffreysPrompts.com](https://jeffreysprompts.com)** — Inspiration for robot-mode CLI contracts, forgiving agent error tolerance, and multi-model architectural synthesis.

Thank you, Jeffrey, for raising the bar on how fast, safe, and ergonomic Rust CLIs for humans and AI agents can be.

---

## Workspace Architecture

`spoticli` is organized as a strictly layered 7-crate Cargo workspace with unidirectional compile-time boundaries:

```text
spoticli/
├── crates/
│   ├── spoticli-core/    # Domain types (Occurrences, ShortRefs, Sets, Clusters), unified Query AST, ErrorEnvelope, Human TTY & TOON (`tru`) formatters
│   ├── spoticli-store/   # Embedded SQLite (WAL + FTS5 + JSON1) mirror, Views, sets, cluster_runs, mirror_meta, atomic replace_liked
│   ├── spoticli-api/     # 2026 Spotify Web API client, 127.0.0.1 PKCE S256 (15 scopes), mid-run 401 refresh, 50/100/40/10 limits, ReccoBeats adapter
│   ├── spoticli-search/  # Two-tier FTS5 BM25 + 256-dim vector Reciprocal Rank Fusion (RRF) & token-budgeted `pack`
│   ├── spoticli-graph/   # Dead-playlist containment DAG, Shannon entropy scorer, acoustic k-means++ fallback clustering, dedupe, arc & LIS solvers
│   ├── spoticli-tx/      # Conservation-checked Plan compiler (create/add/move/rename/split/dedupe/rm/sort/unfollow/undo), StepProgress checkpointing, BLAKE3 `--expect` verifier
│   └── spoticli-cli/     # `spoticli` binary, forgiving parser, `robot-docs`, `capabilities`, clap `introspect`, `doctor`
└── docs/
    └── ARCHITECTURE.md   # Deep dive into data model, 2026 Spotify API constraints, and safety proofs
```

---

## Quickstart

### Build & Test

```bash
cargo build --release
cargo test --workspace
```

### Zero-Arg Orientation (Zero Disk/Network IO)

```bash
spoticli
```

```text
spoticli 0.1.0 — FrankenSuite-inspired Spotify mirror, hybrid search & safe library editor
Setup:    auth login --client-id <id>, sync, enrich, history import <files...>, export --dir <d>
Inspect:  triage, ls [--tree] [--where <expr>], show <pl>, items <src>
Select:   select <src> --where <expr> [--take N] [--limit N] [--save-as s:name]
Search:   find "<query>" [--mode lexical|hybrid|semantic], pack "<query>" --max-tokens N
Audit:    audit [dead|potpourri]
Cluster:  cluster <src|c:N> [--k N] [--seeds ...] [--assign occ=g] [--label g=name], split <src|c:N>
Build:    create <name> [--from <src>], add <src> --to <pl>, move <occ...> --from <pl> --to <pl>, rename <pl> <name>
Edit:     dedupe <pl>, rm <occ...> --from <pl>, sort <pl> --by bpm|year|title|artist|added|arc
Cleanup:  unfollow <pl...> [--orphans forbid|liked|allow]
Library:  set import <file> --save-as s:name [--offline], save-album <uri...>, unlike <src>
Plans:    plan {ls|show|check|apply}, run {ls|show|resume|undo}
Diag:     auth status, doctor, capabilities, introspect [cmd], spoticli robot-docs [guide|commands|query|selectors|cluster|tx|schemas|errors|api-2026|recipes]
Formats:  auto-TOON when piped, human on TTY; --json | --robot-format toon|json|jsonl|compact|human
```

### Ordered selections and library changes

Import a UTF-8 file with one `spotify:track:` URI per line. Use `#` for optional comments. The first occurrence of each URI determines its position. By default, `set import` looks up missing tracks in the Spotify catalog and caches their metadata locally. It leaves playlists and Liked Songs unchanged. Use `--offline` to import only tracks already in the mirror.

Before fetching, the CLI prints the estimated cost to stderr. Each [batch](https://developer.spotify.com/personal/documentation/web-api/reference/get-several-tracks) holds up to 100 distinct missing IDs. For 50 new IDs, budget one request and 50 catalog units. A quota refusal leaves the previous set intact.

Review `fetched` for newly cached URIs and `absent` for unresolved ones. Known greyed-out tracks appear in `unplayable` even if newly fetched. Use `--keep-unplayable` to retain them for `create --from` and `add`.

```bash
spoticli set import focus.txt --save-as s:focus --provenance "Focus pilot"
spoticli set import archive.txt --save-as s:archive --offline --keep-unplayable
spoticli create Focus --from s:focus
spoticli select s:focus --where 'instrumentalness:>=0.8 acousticness:>0.55 danceability:<0.5'
```

Use `history import <files...>` with all Extended and Account data exports together. Use `sync --full` to populate release identities for an older mirror. Apply and verify any `save-album spotify:album:ID` or playlist additions before compiling `unlike s:focus`. Each unlike needs an exact track URI in a surviving owned playlist or verified saved release. Review each digest separately. Undo restores likes before a dependent album can be removed.

After a rename, the mirror refreshes the snapshot and items together so the next guarded edit can proceed without a sync. A standalone add reuses its verified readback for the mirror.

Check the response's `warnings` array even when the run is `completed`. A `W_MIRROR_STALE` warning means a write landed but refresh failed. Run `spoticli sync` before further edits to that playlist. Replaying the write could duplicate it.

### Typical Agentic Library Reorganization Loop

```bash
# 0. Mirror the library (read-only), then add audio features and genre tags
spoticli sync
spoticli enrich

# 1. Check mirror readiness and filter owned playlists
spoticli triage
spoticli ls --where "owned:true coverage:complete items:>=20" --limit 25

# 2. Rank dead/subsumed playlists and high-entropy potpourri playlists
spoticli audit dead
spoticli audit potpourri

# 3. Inspect a 3,000-track potpourri playlist in ~250 tokens (zero raw track dump)
spoticli show p:37i9

# 4. Bind all 120-132 BPM house tracks into named set `s:house` while previewing only 6 rows
spoticli select p:37i9 --where 'bpm:120..132 tag:"french house"' --limit 6 --save-as s:house

# 5. Materialize, merge, move, rename, deduplicate, or sequence playlists safely via compiled Plans
spoticli create "Crate · House" --from s:house
spoticli add s:house --to p:crate
spoticli move v1/0 v1/4 --from p:a --to p:b
spoticli rename p:a "Crate · Late Night"
spoticli dedupe p:a --by isrc --keep oldest
spoticli sort p:a --by arc

# 6. Partition a potpourri playlist into persisted `c:<run>` Cluster Cards (falls back to
#    acoustic k-means++ if artist genres are sparse/empty), inspect, refine, and split
spoticli cluster p:37i9 --seeds p:jazz,p:club --ask-boundary 5
spoticli items c:1.1
spoticli cluster c:1 --assign v1/4=2 --label 1="Late Trip-Hop"
spoticli split c:1 --prefix "[Split]"

# 7. Inspect summary (or `--full` for >200-item raw arrays) and apply with exact BLAKE3 digest
spoticli plan show p_0001
spoticli plan apply p_0001 --expect b3_...   # refreshes local mirror automatically

# 8. Unfollow dead playlists (owned or restricted/foreign); orphans go to Liked Songs first
spoticli unfollow p:old1 p:old2 --orphans liked
spoticli plan apply p_0002 --expect b3_...
spoticli run undo r_0002   # compiles a plan that follows them again
```

### Spotify Developer App Setup (2026 OAuth Rules)

1. Open the [Spotify Developer Dashboard](https://developer.spotify.com/dashboard) (requires an active Spotify Premium subscription for Development Mode).
2. Create an app, select the Web API, and register **`http://127.0.0.1:8888/callback`** as the Redirect URI (`http://localhost` is rejected by Spotify with `INVALID_CLIENT`).
3. Log in with the app's Client ID. `spoticli` uses PKCE with the 15 default Web API scopes, so it needs no client secret:
   ```bash
   spoticli auth login --client-id <your app's client id>
   ```
   It prints the authorize URL, opens it in the browser, and waits on `127.0.0.1:8888` for Spotify's redirect. Over SSH, or with the browser on another machine, open the URL anywhere, approve, and paste the `http://127.0.0.1:8888/callback?code=…` URL the browser lands on into the terminal.
4. `spoticli auth status` and `spoticli doctor` report the login without printing tokens. The tokens live in `auth.json` in the platform data directory (mode `0600`), and `spoticli` refreshes the access token proactively before expiry as well as automatically mid-run on HTTP `401`. `SPOTIFY_ACCESS_TOKEN` overrides the stored login for one command.

---

## Self-Describing Agent Surface

AI agents driving `spoticli` from Bash should start with:

```bash
spoticli capabilities
spoticli introspect
spoticli robot-docs guide
spoticli robot-docs commands
spoticli robot-docs query
spoticli robot-docs schemas
spoticli robot-docs api-2026
```

---

## License

MIT — see [LICENSE](LICENSE).
