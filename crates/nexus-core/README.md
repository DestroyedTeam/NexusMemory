# `nexus-core` — Nexus Memory v2 Native Rust Live Engine (`v1.0.0`)

Ultra-low-overhead, zero-AI, single-source-of-truth live synchronization, exclusive FIFO lock arbitration, unified Resource Plane (Skills / secret-stripped MCP / Rules / Plugins), Mode A on-demand WebDAV VFS, local MCP process-pool multiplexing (`nexus-mcp-broker`), Pre-Flight Schema & Running-GUI Guards, zero-downtime one-click `onboard` / `0600` pristine snapshots / lossless `detach`, open Declarative Adapter SDK (`nexus.adapter/v1`), FTS5 search, bounded storage GC, and hardened `127.0.0.1` Control Center for AI coding Harnesses.

## Binaries

| Binary | Role |
|---|---|
| `nexusd` | Authoritative local daemon: SQLite WAL Schema v7 (`canonical.sqlite`, cloud-sync directory guard), single-threaded FIFO write-lock arbiter with monotonic fencing tokens, native `kqueue`/`inotify` watcher, auto-tail & projection mesh across all 22 Harnesses (23 storage targets), deferred desktop-GUI projection queue, and bounded GC. |
| `nexus` | Operator CLI (`--version`, `onboard`, `snapshots`, `detach`, `adapter`, `bootstrap`, `watch-mesh`, `sessions`, `search`, `fork`, `conflicts`, `conflict-resolve`, `skills`/`mcp`/`rules`/`plugins`, `schedule`, `workspace-check`, `schema-check`, `deferred-list`/`deferred-flush`, `vfs-serve`, `vault`, `mcp-exec`, `rollback`, `install-hooks`, `service-manifest`/`service-install`, `dashboard`, `doctor`, `gc`). |
| `nexus-hook` | Sub-millisecond pre-LLM/pre-tool lifecycle hook gate for Claude Code, Codex, Antigravity, and Gemini CLI (Exit Code `2` synchronous lock & strict workspace-guard blocking before LLM API calls; fenced lease-aware `Stop` ingestion). |
| `nexus-acp-proxy` | Stdio ACP JSON-RPC 2.0 proxy for Zed, Kiro, OpenCode, and Goose (proactive `session/load` catch-up via `SyncIfStale`; blocks concurrent `session/prompt` with `-32001` when exclusively write-locked). |
| `nexus-mcp-broker` | Local multi-Harness MCP process-pool multiplexer (`--serve` + `--connect` stdio drop-in proxy): shares 1 upstream MCP subprocess across concurrent Harnesses with in-memory Vault secret resolution, `initialize` caching, JSON-RPC `id` demultiplexing, and automatic crash restart. |

## Quickstart (Build & Test)

```bash
# Format, lint (zero warnings), and run the full 51-test Rust verification suite
cargo fmt --manifest-path crates/nexus-core/Cargo.toml --check
cargo clippy --offline --manifest-path crates/nexus-core/Cargo.toml --all-targets -- -D warnings
cargo test --offline --manifest-path crates/nexus-core/Cargo.toml

# Build optimized release binaries
cargo build --offline --release --manifest-path crates/nexus-core/Cargo.toml
```

## Zero-Downtime Onboard, Lossless Detach & Open Adapter SDK

```bash
# Dry-run detection + Pre-Flight Schema Guard (0 disk writes)
./crates/nexus-core/target/release/nexus onboard --home "$HOME" --project "$PWD" --dry-run

# One-click onboard (captures 0600 SHA-256 snapshot first, registers mesh + resource sync)
./crates/nexus-core/target/release/nexus onboard --home "$HOME" --project "$PWD" --project-id my-repo

# Lossless detach (restores backed-up configs, removes hooks/service, NEVER deletes user history!)
./crates/nexus-core/target/release/nexus detach --restore-configs

# Declarative Adapter SDK (nexus.adapter/v1)
./crates/nexus-core/target/release/nexus adapter validate examples/adapters/custom-jsonl-harness.adapter.json
./crates/nexus-core/target/release/nexus adapter install examples/adapters/custom-jsonl-harness.adapter.json
```

## Running Locally

```bash
# 1. Start the local daemon (defaults to ~/.nexus-memory/canonical.sqlite)
./crates/nexus-core/target/release/nexusd

# 2. Bootstrap automatic discovery & sync for a workspace
./crates/nexus-core/target/release/nexus bootstrap \
  --home "$HOME" --project "$PWD" --project-id my-repo

# 3. Launch the hardened 127.0.0.1 Control Center (per-session Bearer token)
./crates/nexus-core/target/release/nexus dashboard --port 17333 --token "$(openssl rand -hex 16)"
```

## Environment Variables

- `NEXUS_MEMORY_HOME`: Override Nexus data directory (default `~/.nexus-memory`).
- `NEXUS_MEMORY_SOCKET` / `NEXUS_SOCKET`: Override `nexusd` IPC socket path (honored by `nexus`, `nexusd`, `nexus-hook`, and `nexus-acp-proxy`).
- `NEXUS_STRICT_WORKSPACE_GUARD=1`: Enforce Exit Code `2` blocking when resuming a session from a mismatched repository working directory.
- `NEXUS_SCHEDULE_RUNNER_BIN`: Deterministic executable for `nexus_central` scheduled runs (or opt-in `NEXUS_SCHEDULE_ALLOW_LIVE_CLI=1` for live CLI dispatch).
