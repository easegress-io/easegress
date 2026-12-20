# Easegress V3

## Communication

Begin the first reply with "I have followed the instructions in AGENTS.md."
Begin each final answer with one short, natural English refinement of the user's request.
Use the user's language for substantive answers and progress updates.

## Architecture

This branch contains the Rust implementation of Easegress V3.
Develop directly on `v3` unless the user requests another branch.
The workspace lives at the repository root.

- `crates/eg-core` defines listeners, targets, policies, flows, snapshots and decision records.
- `crates/eg-policy` compiles CEL expressions, redaction patterns and bounded Wasm components.
- `crates/eg-storage` persists local records and coordinates task state through SQLite or Redis.
- `crates/eg-gateway` owns traffic, MCP, control APIs, configuration providers and replay.
- `crates/eg-cli` builds the `eg` command.
- `desktop` packages the same gateway with Tauri.
- `ui` contains the control tower assets embedded in the gateway binary.
- `examples` contains runnable configurations and the Wasm component contract.
- `tests` exercises real CLI and traffic paths with task-owned loopback fixtures.

## Development

Inspect the current checkout and diff before editing.
Preserve unrelated staged, unstaged and untracked work.
Manage only processes and temporary files owned by the task.
Keep Apache 2.0 licensing.
Keep snapshots immutable after compilation.
Validate a complete candidate before publishing it and compare the expected revision at activation.
Keep task budgets, spent usage and revocations independent of configuration rollback.
Keep upstream secrets out of snapshots, task tokens, response bodies, decision records and logs.
Use `env:` or `keyring:` credential references.
Treat replay against captured requests as potentially sensitive and keep upstream side effects disabled by default.
Describe the scope of replay accurately.
Update examples and documentation for changes to the public configuration or CLI.
Preserve `CHANGELOG.md` as the historical V2 release record until an owning generation process is introduced.

## Verification

```sh
cargo fmt --all -- --check
cargo clippy --workspace --all-targets --features eg/wasm -- -D warnings
cargo test --workspace --features eg/wasm
cargo build -p eg --features wasm
python3 tests/e2e.py
CARGO_TARGET_DIR="$PWD/target" cargo check --manifest-path desktop/Cargo.toml
```

Verify changed behavior through the real `eg` CLI, HTTP/SSE/MCP endpoint or desktop runtime.
Add focused regression tests when they catch concurrency, stream framing, identity or recovery failures.
Use isolated ports, data directories and fixtures for integration checks.
Verify browser behavior with headless automation.
Open a visible browser only when the user requests it.
Record unavailable external-service and cross-platform checks explicitly.
After verification, rebuild the changed runtime and leave the task-owned local instance available for review.
Default control tower and gateway addresses are `127.0.0.1:19080` and `127.0.0.1:19081`.
Check port ownership before binding and preserve other services.

## Publishing

Commit or publish only when requested.
Use the user's signed-in GitHub CLI for authorized GitHub writes.
Keep GitHub-visible content free of agent attribution.
Never add an agent identity as a commit co-author.
