# `nexus-memory-system-core` — Nexus Memory System Native Rust Live Engine

Ultra-low-overhead, zero-AI, single-source-of-truth live synchronization, exclusive FIFO lock arbitration, unified Resource Plane (Skills / secret-stripped MCP / Rules / Plugins), Mode A on-demand WebDAV VFS, local MCP process-pool multiplexing (`nms-mcp-broker`), Pre-Flight Schema & Running-GUI Guards, zero-downtime one-click `onboard` / `0600` pristine snapshots / lossless `detach`, open Declarative Adapter SDK (`nexus.adapter/v1`), FTS5 search, bounded storage GC & Magpie-safe cross-harness GC, transactional CAS `file-op`/`file-batch`, and hardened `127.0.0.1` Control Center for AI coding Harnesses.

> **Namespace Isolation:** Nexus Memory System uses `nexus-memory-system` (`nms`), `nexus-memory-systemd` (`nmsd`), `nms-hook`, `nms-acp-proxy`, `nms-mcp-broker`, `~/.nexus-memory-system`, and `Nexus Memory System.app` (`io.nexusmemory.system.desktop`), leaving bare `nexus`/`nexusd`/`Nexus.app` vacated for the standalone Nexus AI Harness and `nexus-memory-migrate`/`nmm` distinct for offline migration.

## Binaries

| Binary | Role |
|---|---|
| `nexus-memory-systemd` (`nmsd`) | Authoritative local daemon: SQLite WAL Schema v7 (`canonical.sqlite`, cloud-sync directory guard), single-threaded FIFO write-lock arbiter with monotonic fencing tokens, native `kqueue`/`inotify` watcher, auto-tail & projection mesh across all 22 Harnesses (23 storage targets), deferred desktop-GUI projection queue, authoritative convergence, and bounded GC. |
| `nexus-memory-system` (`nms`) | Operator CLI (`--version`, `onboard`, `snapshots`, `detach`, `adapter`, `bootstrap`, `watch-mesh`, `sessions`, `search`, `fork`, `conflicts`, `conflict-resolve`, `skills`/`mcp`/`rules`/`plugins`, `schedule`, `workspace-check`, `schema-check`, `deferred-list`/`deferred-flush`, `vfs-serve`, `file-op`, `file-batch`, `vault`, `mcp-exec`, `rollback`, `install-hooks`, `service-manifest`/`service-install`, `dashboard`, `doctor`, `converge`, `gc`). |
| `nms-hook` | Sub-millisecond pre-LLM/pre-tool lifecycle hook gate for Claude Code, Codex, Antigravity, and Gemini CLI (Exit Code `2` synchronous lock & strict workspace-guard blocking before LLM API calls; fenced lease-aware `Stop` ingestion). |
| `nms-acp-proxy` | Stdio ACP JSON-RPC 2.0 proxy for Zed, Kiro, OpenCode, and Goose (proactive `session/load` catch-up via `SyncIfStale`; blocks concurrent `session/prompt` with `-32001` when exclusively write-locked). |
| `nms-mcp-broker` | Local multi-Harness MCP process-pool multiplexer (`--serve` + `--connect` stdio drop-in proxy): shares 1 upstream MCP subprocess across concurrent Harnesses with in-memory Vault secret resolution, `initialize` caching, JSON-RPC `id` demultiplexing, and automatic crash restart. |

## Quickstart (Build & Test)

```bash
# Format, lint (zero warnings), and run the full Rust verification suite
cargo fmt --manifest-path crates/nexus-memory-system-core/Cargo.toml --check
cargo clippy --offline --manifest-path crates/nexus-memory-system-core/Cargo.toml --all-targets -- -D warnings
cargo test --offline --manifest-path crates/nexus-memory-system-core/Cargo.toml

# Build optimized release binaries
cargo build --offline --release --manifest-path crates/nexus-memory-system-core/Cargo.toml
```

## Zero-Downtime Onboard, Lossless Detach & Open Adapter SDK

```bash
# Dry-run detection + Pre-Flight Schema Guard (0 disk writes)
./crates/nexus-memory-system-core/target/release/nms onboard --home "$HOME" --project "$PWD" --dry-run

# One-click onboard (captures 0600 SHA-256 snapshot first, registers mesh + resource sync)
./crates/nexus-memory-system-core/target/release/nms onboard --home "$HOME" --project "$PWD" --project-id my-repo

# Lossless detach (restores backed-up configs, removes hooks/service, NEVER deletes user history!)
./crates/nexus-memory-system-core/target/release/nms detach --restore-configs

# Declarative Adapter SDK (nexus.adapter/v1)
./crates/nexus-memory-system-core/target/release/nms adapter validate examples/adapters/custom-jsonl-harness.adapter.json
./crates/nexus-memory-system-core/target/release/nms adapter install examples/adapters/custom-jsonl-harness.adapter.json
```

## Running Locally

```bash
# 1. Start the local daemon (defaults to ~/.nexus-memory-system/canonical.sqlite; auto-migrates legacy ~/.nexus-memory)
./crates/nexus-memory-system-core/target/release/nmsd

# 2. Bootstrap automatic discovery & sync for a workspace
./crates/nexus-memory-system-core/target/release/nms bootstrap \
  --home "$HOME" --project "$PWD" --project-id my-repo

# 3. Launch the hardened 127.0.0.1 Control Center (per-session Bearer token)
./crates/nexus-memory-system-core/target/release/nms dashboard --port 17333 --token "$(openssl rand -hex 16)"
```

## Environment Variables

- `NEXUS_MEMORY_SYSTEM_HOME` / `NMS_HOME` (legacy fallback `NEXUS_MEMORY_HOME`): Override Nexus Memory System data directory (default `~/.nexus-memory-system`).
- `NEXUS_MEMORY_SYSTEM_SOCKET` / `NMS_SOCKET` (legacy fallback `NEXUS_MEMORY_SOCKET`): Override `nmsd` IPC socket path (honored by `nms`, `nmsd`, `nms-hook`, and `nms-acp-proxy`).
- `NMS_STRICT_WORKSPACE_GUARD=1`: Enforce Exit Code `2` blocking when resuming a session from a mismatched repository working directory.
- `NMS_SCHEDULE_RUNNER_BIN`: Deterministic executable for `nexus_central` scheduled runs (or opt-in `NMS_SCHEDULE_ALLOW_LIVE_CLI=1` for live CLI dispatch).
