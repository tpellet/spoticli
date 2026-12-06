# AGENTS.md — `spoticli`

## Quick Orientation for AI Agents

- **Binary & Workspace**: Rust 2024 workspace producing `spoticli` (`crates/spoticli-{core,store,api,search,graph,tx,cli}`).
- **Safety Invariant (`#!(forbid(unsafe_code))`)**: Enforced across every crate via `[workspace.lints.rust]`.
- **Self-Describing CLI**: Run `spoticli`, `spoticli capabilities`, or `spoticli robot-docs guide` to inspect commands, query predicates, exit codes, and 2026 Spotify API limits.
- **Issue Tracking**: Managed via `br` (`beads_rust`) under `.beads/`. Use `br ready --json` and `bv --robot-triage --brief` (never bare `bv`).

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
