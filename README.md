# `spoticli`

**Blazingly fast, agent-first Rust CLI and local SQLite + FTS5 + vector mirror for Spotify library surgery, dead-playlist cleanup, and potpourri playlist reclustering.**

`spoticli` turns a sprawling Spotify account—hundreds of stale playlists, thousands of Liked Songs, and multi-thousand-track "potpourri" playlists—into a fast, local, transactional workspace that AI coding/personal agents (Claude Code, Codex, Gemini/AGY) and humans can inspect, search, cluster, and reorganize without context blowup or lost music.

---

## Why `spoticli` Exists

Standard SaaS chat connectors cap playlist reads at 20–50 items, omit bulk write/reorder/unfollow operations, or dump hundreds of kilobytes of raw JSON into an LLM's context window. Meanwhile, Spotify's 2024–2026 Web API changes broke legacy Python scripts (`GET /audio-features` removed for Development Mode apps, `http://localhost` redirect URIs banned in favor of `http://127.0.0.1`, `POST /users/{id}/playlists` replaced by `POST /me/playlists`, `/tracks` replaced by `/items`, and asymmetric `50 / 100 / 40 / 10` Development Mode batch limits).

`spoticli` solves this from first principles in pure, `#![forbid(unsafe_code)]` Rust:

1. **Zero-Latency Local Mirror (`SQLite WAL + FTS5`)**: Incremental `snapshot_id` delta syncs keep playlists, Liked Songs, ISRCs, and enrichment local so reads, audits, and clustering execute in milliseconds with zero network calls.
2. **Token-Optimal Output (`TOON`) & Progressive Disclosure**: Built directly on [`tru` (`toon_rust`)](https://github.com/Dicklesworthstone/toon_rust), emitting Token-Oriented Object Notation automatically when piped. Inspect 300 playlists in ~180 tokens (`triage`), profile a 4,000-track playlist in ~250 tokens (`show`), or partition it into ~60-token Cluster Cards (`cluster`) without ever passing 4,000 track IDs through an LLM context window.
3. **`--limit` (Preview) vs. `--take` (Membership) Separation**: Previewing 6 sample rows (`spoticli select p:37i9 --where "bpm:120..132" --limit 6 --save-as s:house`) still binds `s:house` to **all** matching occurrences. Display pagination can never accidentally truncate a batch operation.
4. **Occurrence-Exact Fidelity (`v7/184`)**: Playlists are modeled as ordered sequences of occurrences—preserving duplicate tracks (`[A, B, A]`), `spotify:local:` files, episodes, and unavailable slots.
5. **Conservation of Music & Verified Plans**:
   - Destructive or structural edits compile to a BLAKE3-digested `Plan` first (`spoticli plan apply <id> --expect <digest>`).
   - **Orphan Guard (`E_WOULD_ORPHAN`)**: Refuses to remove or unfollow the last copy of a track across your playlists and Liked Songs unless `--orphans liked` (salvage) or `--orphans allow` is explicit.
   - **LIS Minimal Range-Move Reordering**: Sorting compiles to minimal Longest Increasing Subsequence `PUT /playlists/{id}/items` range moves so original `added_at` timestamps and `spotify:local:` items survive untouched.
   - **Audition Before Retirement**: Splitting a potpourri playlist creates and verifies private target playlists while leaving the original untouched (`source_removals = 0`) until you listen and approve retirement.
6. **Two-Tier Hybrid Search & Post-2024 Enrichment**: Fuses SQLite FTS5 BM25 lexical search with pure-Rust 256-dim n-gram/tag vector projections via Reciprocal Rank Fusion (`--mode lexical|hybrid|semantic`). `spoticli enrich` adds tempo, energy and valence from ReccoBeats (40 Spotify track IDs per call) and tags each track with its artists' Spotify genres; `spoticli history import` adds play and skip counts from Spotify Extended Streaming History. Enrichment saves after every batch, so an interrupted run resumes where it stopped.
7. **Rate limits handled in the client**: every request to Spotify and ReccoBeats goes through one throttle. A `429` holds all requests for its `Retry-After`, doubles the spacing between requests (250 ms up to 5 s), and the spacing shrinks again as calls succeed. Reads and idempotent writes also retry `5xx` answers and dropped connections with backoff; adds, deletes, reorders and creates are never resent blindly, because the plan ledger verifies and resumes them. `sync`, `enrich` and `plan apply` wait up to 5 minutes per pause and say so on the terminal; a longer wait stops with `E_RATE_LIMITED` and the command to resume.
8. **Self-Describing Robot Mode**: `< 3 ms` zero-IO quickstart card on bare `spoticli`, `robot-docs`, `capabilities`, `introspect`, `doctor`, and forgiving CLI typo/alias normalization (`W_NORMALIZED`).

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
│   ├── spoticli-core/    # Domain types (Occurrences, ShortRefs, Sets), unified Query AST, ErrorEnvelope, TOON (`tru`) formatter
│   ├── spoticli-store/   # Embedded SQLite (WAL + FTS5 + JSON1) mirror, Views, selection persistence, statistical profiles
│   ├── spoticli-api/     # 2026 Spotify Web API client, 127.0.0.1 PKCE S256, 50/100/40/10 limits, ReccoBeats adapter
│   ├── spoticli-search/  # Two-tier FTS5 BM25 + 256-dim vector Reciprocal Rank Fusion (RRF) & token-budgeted `pack`
│   ├── spoticli-graph/   # Dead-playlist containment DAG, Shannon entropy potpourri scorer, seeded clustering, LIS solver
│   ├── spoticli-tx/      # Conservation-checked Plan compiler, `[A,B,A]` duplicate-safe deletes, BLAKE3 `--expect` verifier
│   └── spoticli-cli/     # `spoticli` binary, forgiving parser, `robot-docs`, `capabilities`, `introspect`, `doctor`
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

### Zero-Arg Orientation (~95 Tokens, Zero Disk/Network IO)

```bash
spoticli
```

```text
spoticli 0.1.0 — FrankenSuite-inspired Spotify mirror, hybrid search & safe library editor
Setup:     spoticli auth login --client-id <id> | spoticli sync | spoticli enrich
Start:     spoticli triage | spoticli ls [--tree] | spoticli show <pl> | spoticli items <pl>
Search:    spoticli find "<query>" [--mode hybrid] | spoticli pack "<query>" --max-tokens 2000
Select:    spoticli select <src> --where "<expr>" [--take N] [--limit N] [--save-as s:name]
Audit:     spoticli audit [dead|potpourri]
Recluster: spoticli cluster <src> [--k N] [--seeds p:a,p:b] | spoticli split <src> [--seeds ...]
Mutate:    spoticli rm <occ...> --from <pl> | spoticli sort <pl> --by bpm|year|title|added
Cleanup:   spoticli unfollow <pl...> [--orphans forbid|liked|allow]
Plans:     spoticli plan ls | spoticli plan show <id> | spoticli plan apply <id> --expect <digest>
Auth/Diag: spoticli auth status | spoticli doctor | spoticli capabilities | spoticli introspect
Docs:      spoticli robot-docs [guide|commands|query|selectors|cluster|tx|errors|api-2026|recipes]
Formats:   auto-TOON when piped; --robot-format toon|json|jsonl|compact|human
```

### Typical Agentic Library Reorganization Loop

```bash
# 0. Mirror the library (read-only), then add audio features and genre tags
spoticli sync
spoticli enrich

# 1. Check mirror readiness and library counts
spoticli triage

# 2. Rank dead/subsumed playlists and high-entropy potpourri playlists
spoticli audit dead
spoticli audit potpourri

# 3. Inspect a 3,000-track potpourri playlist in ~250 tokens (zero raw track dump)
spoticli show p:37i9

# 4. Bind all 120-132 BPM house tracks into named set `s:house` while previewing only 6 rows
spoticli select p:37i9 --where 'bpm:120..132 tag:"french house"' --limit 6 --save-as s:house

# 5. Partition into ~60-token Cluster Cards (optionally anchored to existing playlists)
spoticli cluster p:37i9 --seeds p:jazz,p:club

# 6. Compile an Audition-Before-Retirement split Plan (0 source removals, 0 orphans)
spoticli split p:37i9 --seeds p:jazz,p:club --prefix "[Split]"

# 7. Verify and execute with exact BLAKE3 plan digest
spoticli plan apply p_0001 --expect b3_...

# 8. Unfollow dead playlists; tracks found nowhere else go to Liked Songs first
spoticli unfollow p:old1 p:old2 --orphans liked
spoticli plan apply p_0002 --expect b3_...
spoticli run undo r_0002   # compiles a plan that follows them again
```

### Spotify Developer App Setup (2026 OAuth Rules)

1. Open the [Spotify Developer Dashboard](https://developer.spotify.com/dashboard) (requires an active Spotify Premium subscription for Development Mode).
2. Create an app, select the Web API, and register **`http://127.0.0.1:8888/callback`** as the Redirect URI (`http://localhost` is rejected by Spotify with `INVALID_CLIENT`).
3. Log in with the app's Client ID. `spoticli` uses PKCE, so it needs no client secret:
   ```bash
   spoticli auth login --client-id <your app's client id>
   ```
   It prints the authorize URL, opens it in the browser, and waits on `127.0.0.1:8888` for Spotify's redirect. Over SSH, or with the browser on another machine, open the URL anywhere, approve, and paste the `http://127.0.0.1:8888/callback?code=…` URL the browser lands on into the terminal.
4. `spoticli auth status` and `spoticli doctor` report the login without printing tokens. The tokens live in `auth.json` in the platform data directory (mode `0600`), and `spoticli` refreshes the access token before it expires. `SPOTIFY_ACCESS_TOKEN` overrides the stored login for one command.

---

## Self-Describing Agent Surface

AI agents driving `spoticli` from Bash should start with:

```bash
spoticli capabilities
spoticli robot-docs guide
spoticli robot-docs query
spoticli robot-docs api-2026
```

---

## License

MIT — see [LICENSE](LICENSE).
