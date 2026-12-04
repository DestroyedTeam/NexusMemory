---
name: nexus-memory
description: Nexus Memory System (v1.x) live cross-Harness sync daemon, FTS5 session search, session fork/lock management, and concurrent optimistic-CAS single (`file-op`) & transactional batch (`file-batch`) workspace file operations (create, update, upsert, delete, rename, mkdir).
---

# Nexus Memory System Agent Skill

Use this skill for live cross-Harness operations with **`nexus`** / **`nexusd`**:
- Inspecting canonical sessions, origin provenance, active per-session FIFO locks, and FTS5 full-text search
- Executing **concurrent, optimistic-CAS single (`file-op`) or transactional batch (`file-batch`) workspace file mutations** (`create`, `update`, `upsert`, `delete`, `rename`, `mkdir`) without global file locks

## Concurrency & Choosing Single vs Batch File Operations

Normal OS file writes and distinct sessions run **100% concurrently** — there is no global file lock.

- **Use `nexus file-op` (Single / Sequential)** for small, occasional, exploratory, or step-dependent single-file actions (`create`, `update`, `upsert`, `delete`, `rename`, `mkdir`).
- **Use `nexus file-batch` (Batch)** when creating, updating, renaming, or deleting **multiple files** in one coherent refactor (avoids 10+ sequential tool/hook round-trips):
  - **`--mode atomic` (default — 2PC + Optimistic CAS + Automatic Rollback)**:
    - Validates every path, workspace boundary, and `expected_sha256` precondition before touching any target file.
    - Stages all writes to same-directory temp files (`sync_all`), re-verifies CAS before commit, and automatically **rolls back every committed op in reverse order** if any mid-commit failure occurs.
    - Output statuses: `committed` (exit `0`), `dry_run` (exit `0`), `aborted` / `rolled_back` (exit `1`).
  - **`--mode best_effort` (Independent Per-File CAS — Partial Failure Allowed)**:
    - Each operation commits independently with atomic replacement; if 1 of 10 files hits `concurrent_modification`, the other 9 stay committed.
    - Output returns exact `succeeded_paths`, `skipped_paths`, `failed_paths`, and per-item `current_sha256` so you only re-read and retry the conflicted file(s).
    - Output statuses: `committed` (exit `0`), `partial_failure` (exit `2`), `failed` (exit `1`).

## Commands

```bash
# 1. Single / Sequential file operations (create, update, upsert, delete, rename, mkdir)
scripts/nexus_cli.sh file-op --workspace /path/to/repo --op create --path src/new_mod.rs --content "pub fn hi() {}"
scripts/nexus_cli.sh file-op --workspace /path/to/repo --op update --path src/lib.rs \
  --old-text "mod old;" --new-text "mod new_mod;" --expected-sha256 <64-hex-sha256>
scripts/nexus_cli.sh file-op --workspace /path/to/repo --op rename --path src/old.rs --dest src/archive/old.rs
scripts/nexus_cli.sh file-op --workspace /path/to/repo --op delete --path src/deprecated.rs --ignore-missing
scripts/nexus_cli.sh file-op --workspace /path/to/repo --op mkdir --path src/features/batch

# 2. Transactional batch operations (dry-run preview -> atomic commit or best_effort)
scripts/nexus_cli.sh file-batch --workspace /path/to/repo --mode atomic --dry-run --stdin <<'JSON'
{
  "ops": [
    { "op": "mkdir",  "path": "src/batch" },
    { "op": "create", "path": "src/batch/mod.rs", "content": "pub const READY: bool = true;\n" },
    { "op": "update", "path": "src/lib.rs", "old_text": "// modules", "new_text": "// modules\npub mod batch;", "expected_sha256": "<sha256>" },
    { "op": "rename", "path": "src/legacy.rs", "destination": "src/batch/legacy.rs" },
    { "op": "delete", "path": "src/obsolete.rs", "ignore_missing": true }
  ]
}
JSON

# Partial-failure-tolerant batch (returns exit code 2 + structured succeeded/failed + current_sha256)
scripts/nexus_cli.sh file-batch --workspace /path/to/repo --mode best_effort --spec /tmp/changes.json

# 3. Live Session Mesh, Search, Locks & Diagnostics
scripts/nexus_cli.sh doctor
scripts/nexus_cli.sh sessions 30
scripts/nexus_cli.sh search "FTS5"
scripts/nexus_cli.sh locks
scripts/nexus_cli.sh fork <session_id> --title "Parallel Experiment"

# 4. Non-Append Authoritative Convergence & Cross-Harness GC (Magpie-Safe by Default)
scripts/nexus_cli.sh converge
scripts/nexus_cli.sh gc --cross-harness --dry-run
scripts/nexus_cli.sh gc --cross-harness --cold-days 120 --max-per-project 100 --max-archived 50 --archived-days 90
```

## Safety Rules

1. **Workspace containment is always enforced**: `..` path traversal, out-of-workspace paths, and external symlinks are rejected with `path_escape`.
2. **Never commit raw secrets**: `--session-id` audit events record paths, op kinds, and SHA-256 hashes only — never raw file contents.
3. **Pass `--expected-sha256` on shared files**: whenever two sessions may edit the same file, supply its last-read SHA-256 so CAS catches concurrent edits cleanly instead of silently clobbering.
