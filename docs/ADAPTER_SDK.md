# Nexus Adapter SDK (`nexus.adapter/v1`)

The **Nexus Adapter SDK** lets you integrate any new JSONL or JSON AI coding Harness into **Nexus Memory v2** in minutes with **zero Rust recompilation** and **zero AI inference in runtime**.

## Schema & Reference Example

- JSON Schema (Draft 2020-12): [`schemas/nexus.adapter.v1.schema.json`](../schemas/nexus.adapter.v1.schema.json)
- Reference JSONL Adapter: [`examples/adapters/custom-jsonl-harness.adapter.json`](../examples/adapters/custom-jsonl-harness.adapter.json)

## CLI Quickstart

```bash
# 1. Validate a declarative adapter manifest (schema + path safety + zero-secret scan)
nexus adapter validate examples/adapters/custom-jsonl-harness.adapter.json

# 2. Install into ~/.nexus-memory/adapters/ (owner-only 0600 permissions)
nexus adapter install examples/adapters/custom-jsonl-harness.adapter.json

# 3. List all installed declarative adapters
nexus adapter list

# 4. Ingest a native transcript into Nexus Canonical EventStore (with Echo Guard & FTS5 indexing)
nexus adapter ingest custom-jsonl-harness sess-demo-1 native-1 ~/.custom-agent/sessions/native-1.jsonl

# 5. Project any canonical session (e.g. from Claude Code / Codex / T3 Code / Antigravity) into this Harness
nexus adapter project custom-jsonl-harness sess-demo-1 native-1 ~/.custom-agent/sessions/native-1.jsonl "$PWD"

# 6. Remove an adapter cleanly (never deletes canonical sessions or user history)
nexus adapter remove custom-jsonl-harness
```

## Security Guarantees

1. **Strict Path Containment**: `session_dir_rel`, `skills_rel_paths`, `mcp_config_rel_paths`, and `rules_rel_paths` reject absolute paths, `..` traversal, NUL bytes, and symlinks.
2. **Zero Credential Leakage**: Manifests containing raw credential patterns (`sk-ant-...`, `ghp_...`, `AKIA...`, etc.) are rejected at validation/install time, and ingested message text passes through Nexus's deterministic redactor.
3. **Echo-Loop Immunity**: Projections write atomically (`0600`) and record SHA-256 `sync_echo_guards` entries so re-ingestion of untouched projections never duplicates turns.
