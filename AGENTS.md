# AGENTS.md — `spoticli`

## Quick Orientation for AI Agents

- **Binary & Workspace**: Rust 2024 workspace producing `spoticli` (`crates/spoticli-{core,store,api,search,graph,tx,cli}`).
- **Safety Invariant (`#![forbid(unsafe_code)]`)**: Enforced across every crate via `[workspace.lints.rust]`.
- **Self-Describing CLI**: Run `spoticli`, `spoticli capabilities`, `spoticli introspect [cmd]`, or `spoticli robot-docs [guide|commands|query|selectors|cluster|tx|schemas|errors|api-2026|recipes]` to inspect commands, schemas, query predicates, exit codes, and 2026 Spotify API limits.
- **Issue Tracking**: Managed via `br` (`beads_rust`) under `.beads/`. Use `br ready --json` and `bv --robot-triage --brief` (never bare `bv`).

## Driving `spoticli` as an AI Agent

- **Output & Discovery**:
  - Piped invocations default to token-compact TOON (`tru`); interactive TTYs render aligned human tables (`OutputFormat::Human`). Pass `--json` when you need strict JSON parsing, or `--robot-format toon|json|jsonl|compact|human`.
  - Never guess flags or error shapes: run `spoticli introspect <cmd>` for live clap schemas, `spoticli robot-docs schemas` for envelopes/payloads, and `spoticli capabilities` for API limits.
  - Read-only aliases and minor typos normalize automatically with `W_NORMALIZED` on `stderr`; mutations never guess silently (`--strict` disables normalization).
- **Selectors & `--limit` vs. `--take`**:
  - Core selectors: `p:<prefix>` (playlist), `t:<prefix>` (track), `s:<name>` (saved set), `c:<run>` / `c:<run>.<group>` (persisted cluster), `v<view>/<pos>` (exact occurrence in duplicate-bearing playlists), and `liked`.
  - `--limit N` bounds display rows ONLY; `--take N` bounds selection membership. Always use `--save-as s:<name>` with a small `--limit` to bind full matches without blowing up context.
  - Filter playlists cleanly with `spoticli ls --where "owned:true coverage:complete items:>=20" --limit 25` (`owned:`, `collab:`, `public:`, `coverage:`, `owner:`, `items:`).
- **Safe Mutation Lifecycle**:
  - Every mutating command (`create`, `add`, `move`, `rename`, `split`, `dedupe`, `rm`, `sort`, `unfollow`) is **compile-only**—it persists a BLAKE3-digested Plan (`p_...`) without touching Spotify.
  - Inspect the summary with `spoticli plan show <id>` (steps with >200 items summarize counts by default; add `--full` only when you need raw URI/move arrays).
  - Execute with the exact digest: `spoticli plan apply <id> --expect <digest>`. Successful applies refresh the local mirror automatically.
  - On interruption or partial failure (exit `9`), continue safely with `spoticli run resume <run_id>` (mid-step checkpointed for deletes and LIS reorders) or revert with `spoticli run undo <run_id>`.
- **Library Reorganization Loop**:
  1. Refresh offline mirror & features: `spoticli sync` -> `spoticli enrich` -> `spoticli triage` (optional `spoticli history import <files...>` for play/skip stats).
  2. Clean dead playlists: `spoticli audit dead` -> `spoticli unfollow p:a p:b --orphans liked` -> `plan apply`.
  3. Break up potpourri playlists: `spoticli audit potpourri` -> `spoticli show p:<ref>` -> `spoticli cluster p:<ref> [--seeds ...] [--ask-boundary 5]` (falls back to acoustic k-means++ if artist genres are empty) -> inspect `spoticli items c:1.1` -> refine `spoticli cluster c:1 --assign <occ>=<g> --label <g>="<name>"` -> `spoticli split c:1` -> `plan apply`.
  4. Curate & polish: materialize/merge/reorganize with `create --from`, `add --to`, `move --from --to`, `rename`, `dedupe`, and sequence listening flow with `sort <pl> --by arc`.

## Verification Gates

Run all three checks from the repository root before committing:

```bash
cargo fmt --all -- --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace
```

When `ubs` and `gitleaks` are installed locally, also run:

```bash
ubs --only=rust .
gitleaks detect --source . -v
```
