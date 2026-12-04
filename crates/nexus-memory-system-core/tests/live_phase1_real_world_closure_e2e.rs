//! Phase 1 Real-World Closure E2E Suite (`v0.8.0`):
//! 1. Real `nexus_central` subprocess schedule executor: FIFO queue promotion (`queued_on_lock` ->
//!    `claimed` -> `dispatched` -> `completed`), bounded timeout, invalid `workspace_cwd` rejection,
//!    output secret redaction, bound-session fencing & lease release, plus `nexus workspace-check`
//!    and `nexus-hook` `NMS_STRICT_WORKSPACE_GUARD=1` Exit-2 enforcement.
//! 2. Multi-process Desktop GUI SQLite WAL concurrency & hot-reload safety across:
//!    - Codex `state_5.sqlite` (busy-lock clean `Conflict` + post-commit upsert + `integrity_check`)
//!    - OpenCode `opencode.db` (busy-lock clean `Conflict` + post-commit `session_v2` mirror + `integrity_check`)
//!    - T3 Code `statev2.sqlite` (in-flight `running` run blocks blind write + post-completion projection)
//!    - Warp `warp.sqlite` (read-only WAL snapshot isolation during active writer + 0-byte mutation)
//! 3. Real installed CLI Gate 1 compatibility suite (100% isolated `HOME=/tmp/...`, ZERO `$HOME` access):
//!    - Real `codex` (`mcp list`, `migrate-rollouts --apply`, `state_5.sqlite` sync, `doctor` 0 scan errors)
//!    - Real `gemini` (`skills list`, `mcp list`, `--list-sessions`)
//!    - Real `claude` (`mcp list` + LIVE `claude -p --session-id <locked>` blocked by real `nexusd` + `nexus-hook`!)
//!    - Real `opencode` (`--standalone session list` reading `opencode.db` `session_v2`)
//!    - Real `goose` (`session list` + `session import` on Claude/Codex/Pi JSONLs)
//!    - Real `amp` (`threads import detect` finding Codex, Claude Code, Cursor, OpenCode, and Pi)

#![cfg(unix)]

use nexus_memory_system_core::adapters::{
    canonicalize_workspace_cwd, deterministic_uuid_v4, is_valid_uuid, upsert_codex_state_5_thread,
};
use nexus_memory_system_core::adapters_tier1::upsert_opencode_v2_db_session;
use nexus_memory_system_core::coordinator::{
    AcquireMode, AcquireOutcome, AcquireRequest, OsProcessProbe, DEFAULT_LEASE_TTL_MS,
    DEFAULT_WAIT_TIMEOUT_MS,
};
use nexus_memory_system_core::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use nexus_memory_system_core::scheduler::{ScheduleDefinition, SlotClaimOutcome};
use nexus_memory_system_core::store::{EventDraft, EventStore, StoreError};
use nexus_memory_system_core::time_util::now_epoch_ms;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::Duration;

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nxm-p1c-{tag}-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn short_sock(tag: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/nxmp1c-{tag}-{}.sock", std::process::id()))
}

fn msg_draft(sid: &str, eid: &str, role: &str, text: &str, cwd: Option<&str>) -> EventDraft {
    let mut payload = BTreeMap::new();
    payload.insert("role".into(), Value::String(role.into()));
    payload.insert("text".into(), Value::String(text.into()));
    if let Some(c) = cwd {
        payload.insert("cwd".into(), Value::String(c.into()));
    }
    EventDraft {
        event_id: eid.into(),
        session_id: sid.into(),
        actor_id: "test:p1c".into(),
        fencing_token: "1".into(),
        event_type: "message.appended".into(),
        recorded_at: "2026-12-01T12:00:00Z".into(),
        payload,
    }
}

struct DaemonGuard {
    child: Child,
    sock: PathBuf,
}

impl Drop for DaemonGuard {
    fn drop(&mut self) {
        let _ = send_ipc_unix(&self.sock, &IpcRequest::Shutdown);
        let _ = self.child.kill();
        let _ = self.child.wait();
        let _ = fs::remove_file(&self.sock);
    }
}

fn spawn_nexusd(db: &Path, sock: &Path) -> DaemonGuard {
    let bin = env!("CARGO_BIN_EXE_nexus-memory-systemd");
    let child = Command::new(bin)
        .args([
            "--db",
            &db.to_string_lossy(),
            "--socket",
            &sock.to_string_lossy(),
            "--watch-interval-ms",
            "0",
            "--gc-interval-secs",
            "0",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nexusd");
    let guard = DaemonGuard {
        child,
        sock: sock.to_path_buf(),
    };
    for _ in 0..400 {
        if let Ok(IpcResponse::Pong { .. }) = send_ipc_unix(sock, &IpcRequest::Ping) {
            return guard;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("nexusd not ready at {}", sock.display());
}

fn run_nexus(sock: &Path, nexus_home: &Path, args: &[&str]) -> Value {
    let bin = env!("CARGO_BIN_EXE_nexus-memory-system");
    let out = Command::new(bin)
        .env("NEXUS_MEMORY_HOME", nexus_home)
        .arg("--socket")
        .arg(sock)
        .args(args)
        .output()
        .expect("run nexus");
    assert!(
        out.status.success(),
        "nexus {:?} failed:\nSTDOUT:\n{}\nSTDERR:\n{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("valid JSON from nexus CLI")
}

/// Spawn an external Python process that opens `db_path` in WAL mode and holds an active
/// `BEGIN IMMEDIATE` write lock until we send `"COMMIT\n"` on its stdin!
struct SqliteLockHolder {
    child: Child,
}

impl SqliteLockHolder {
    fn hold_write_lock(db_path: &Path) -> Self {
        let script = r#"
import sqlite3, sys
conn = sqlite3.connect(sys.argv[1], isolation_level=None)
conn.execute("PRAGMA journal_mode=WAL")
conn.execute("BEGIN IMMEDIATE")
sys.stdout.write("LOCKED\n")
sys.stdout.flush()
sys.stdin.readline()
conn.execute("COMMIT")
conn.close()
"#;
        let mut child = Command::new("python3")
            .args(["-c", script, &db_path.to_string_lossy()])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .expect("spawn python3 sqlite lock holder");
        let stdout = child.stdout.take().unwrap();
        let mut reader = BufReader::new(stdout);
        let mut line = String::new();
        reader.read_line(&mut line).unwrap();
        assert_eq!(
            line.trim(),
            "LOCKED",
            "python lock holder failed to acquire WAL lock"
        );
        Self { child }
    }

    fn release(mut self) {
        if let Some(mut stdin) = self.child.stdin.take() {
            let _ = stdin.write_all(b"COMMIT\n");
            let _ = stdin.flush();
        }
        let _ = self.child.wait();
    }
}

impl Drop for SqliteLockHolder {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn real_schedule_subprocess_executor_fifo_promotion_cwd_guard_and_redaction() {
    let root = tmp_dir("sched-exec");
    let nexus_home = root.join("nexus-home");
    let ws_a = root.join("repo-alpha");
    let ws_b = root.join("repo-beta");
    let ws_sub = ws_a.join("src");
    fs::create_dir_all(&nexus_home).unwrap();
    fs::create_dir_all(&ws_sub).unwrap();
    fs::create_dir_all(&ws_b).unwrap();

    let db = nexus_home.join("canonical.sqlite");
    let sock = short_sock("schedexec");
    let runner_log = root.join("runner-env.json");
    let runner_script = root.join("mock-sched-runner.py");
    let fake_secret = "sk-proj-SCHED_RUNNER_SECRET_99887766554433221100";

    fs::write(
        &runner_script,
        format!(
            r#"#!/usr/bin/env python3
import json, os, sys
prompt = sys.stdin.read()
with open({log_path:?}, "w") as f:
    json.dump({{
        "argv": sys.argv[1:],
        "schedule_id": os.environ.get("NMS_SCHEDULE_ID"),
        "run_id": os.environ.get("NMS_RUN_ID"),
        "slot_utc": os.environ.get("NMS_SLOT_UTC"),
        "executor": os.environ.get("NMS_EXECUTOR_HARNESS"),
        "session_id": os.environ.get("NMS_SESSION_ID"),
        "fencing_token": os.environ.get("NMS_FENCING_TOKEN"),
        "cwd": os.getcwd(),
        "prompt": prompt,
    }}, f)
print("Schedule executed cleanly! Ref secret={secret}")
"#,
            log_path = runner_log.to_string_lossy(),
            secret = fake_secret
        ),
    )
    .unwrap();
    let mut perms = fs::metadata(&runner_script).unwrap().permissions();
    perms.set_mode(0o755);
    fs::set_permissions(&runner_script, perms).unwrap();

    let probe = OsProcessProbe;
    let now = now_epoch_ms();

    {
        let mut store = EventStore::open(&db).unwrap();
        store
            .upsert_project(
                "repo-alpha",
                &ws_a.to_string_lossy(),
                "Alpha Repo",
                None,
                now,
            )
            .unwrap();
        store
            .append_next(msg_draft(
                "sess-sched-bound",
                "sb-1",
                "user",
                "Bound session for schedule FIFO test",
                Some(&ws_a.to_string_lossy()),
            ))
            .unwrap();
        store
            .assign_session_project(
                "sess-sched-bound",
                "repo-alpha",
                Some(&ws_a.to_string_lossy()),
                now,
            )
            .unwrap();

        // 1. Human acquires exclusive write lock on `sess-sched-bound`
        let human_lease = match store
            .acquire_session_lock(
                AcquireRequest {
                    session_id: "sess-sched-bound".into(),
                    actor_id: "harness:claude-code:pid:human".into(),
                    harness_id: "claude-code".into(),
                    owner_pid: Some(std::process::id()),
                    proc_start_tag: None,
                    mode: AcquireMode::InteractiveFailFast,
                    lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
                    wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
                    now_ms: now,
                },
                &probe,
            )
            .unwrap()
        {
            AcquireOutcome::Granted { lease, .. } => lease,
            other => panic!("expected Granted, got {other:?}"),
        };

        // 2. Register + approve bound schedule (FIFO queue on lock) AND an invalid-cwd schedule
        store
            .register_schedule(
                ScheduleDefinition {
                    schedule_id: "sched-bound-fifo".into(),
                    name: "Bound FIFO Audit".into(),
                    trigger_kind: "once".into(),
                    trigger_expr: "2026-12-01T00:00:00Z".into(),
                    timezone: "UTC".into(),
                    session_mode: "bound_session".into(),
                    bound_session_id: Some("sess-sched-bound".into()),
                    workspace_cwd: Some(ws_a.to_string_lossy().into_owned()),
                    prompt_template: "Run scheduled verification on alpha repo.".into(),
                    on_lock_conflict: "queue_fifo".into(),
                    ownership_mode: "nexus_central".into(),
                    active_executor_harness: "codex".into(),
                    enabled: false,
                    approved_at_ms: None,
                    updated_at_ms: now,
                },
                now,
            )
            .unwrap();
        store
            .approve_schedule("sched-bound-fifo", "codex", true, now + 1)
            .unwrap();

        store
            .register_schedule(
                ScheduleDefinition {
                    schedule_id: "sched-bad-cwd".into(),
                    name: "Missing CWD Schedule".into(),
                    trigger_kind: "once".into(),
                    trigger_expr: "2026-12-01T00:00:00Z".into(),
                    timezone: "UTC".into(),
                    session_mode: "fresh_session".into(),
                    bound_session_id: None,
                    workspace_cwd: Some("/nonexistent/nxm/missing/workspace".into()),
                    prompt_template: "Should fail CWD validation".into(),
                    on_lock_conflict: "skip".into(),
                    ownership_mode: "nexus_central".into(),
                    active_executor_harness: "codex".into(),
                    enabled: false,
                    approved_at_ms: None,
                    updated_at_ms: now,
                },
                now,
            )
            .unwrap();
        store
            .approve_schedule("sched-bad-cwd", "codex", true, now + 1)
            .unwrap();

        // Claim both slots: bound schedule enters FIFO queue (`queued_on_lock`) while human holds lock!
        let c_bound = store
            .claim_schedule_slot(
                "sched-bound-fifo",
                "2026-12-01T00:00:00Z",
                "codex",
                now + 2,
                &probe,
            )
            .unwrap();
        assert!(matches!(
            c_bound,
            SlotClaimOutcome::QueuedOnSessionLock { .. }
        ));

        let c_bad = store
            .claim_schedule_slot(
                "sched-bad-cwd",
                "2026-12-01T00:00:00Z",
                "codex",
                now + 2,
                &probe,
            )
            .unwrap();
        assert!(matches!(c_bad, SlotClaimOutcome::Claimed { .. }));

        // Release human lock -> next dispatch MUST promote FIFO ticket AND execute subprocess!
        store
            .release_session_lock(
                "sess-sched-bound",
                Some(&human_lease.lease_id),
                None,
                None,
                now + 3,
                &probe,
            )
            .unwrap();

        let rep = store
            .dispatch_claimed_schedules(Some(&runner_script), 10_000, now + 4, &probe)
            .unwrap();
        assert_eq!(rep.promoted_from_queue, 1);
        assert_eq!(rep.dispatched, 1);
        assert_eq!(rep.completed, 1);
        assert_eq!(rep.failed, 1); // sched-bad-cwd failed cleanly on workspace_cwd check!

        // Verify runner received real env vars + canonical cwd
        let captured: Value =
            serde_json::from_str(&fs::read_to_string(&runner_log).unwrap()).unwrap();
        assert_eq!(captured["schedule_id"], "sched-bound-fifo");
        assert_eq!(captured["executor"], "codex");
        assert_eq!(captured["session_id"], "sess-sched-bound");
        assert!(captured["fencing_token"].as_str().is_some());
        assert_eq!(
            canonicalize_workspace_cwd(captured["cwd"].as_str().unwrap()),
            canonicalize_workspace_cwd(&ws_a.to_string_lossy())
        );

        // Verify ZERO plaintext secret leaked into `schedule_runs` OR canonical `session_events`!
        let runs = store.list_schedule_runs(Some("sched-bound-fifo")).unwrap();
        assert_eq!(runs[0].state, "completed");
        assert!(!runs[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains(fake_secret));
        let bad_runs = store.list_schedule_runs(Some("sched-bad-cwd")).unwrap();
        assert_eq!(bad_runs[0].state, "failed");
        assert!(bad_runs[0]
            .detail
            .as_deref()
            .unwrap_or("")
            .contains("invalid workspace_cwd"));

        let events = store.list_session("sess-sched-bound").unwrap();
        assert_eq!(events.len(), 2);
        let audit_txt = events[1]
            .payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap();
        assert!(audit_txt.contains("Schedule executed cleanly!"));
        assert!(!audit_txt.contains(fake_secret));

        // Bound session lock MUST be released after schedule run completed!
        assert!(store
            .list_active_locks(now + 10, &probe)
            .unwrap()
            .is_empty());
    }

    // 3. Verify `nexus workspace-check` CLI AND `nexus-hook` `NMS_STRICT_WORKSPACE_GUARD=1`!
    let _daemon = spawn_nexusd(&db, &sock);
    let ok_sub = run_nexus(
        &sock,
        &nexus_home,
        &[
            "workspace-check",
            "sess-sched-bound",
            &ws_sub.to_string_lossy(),
        ],
    );
    assert_eq!(ok_sub["result"]["allowed"], true);

    let bad_repo = run_nexus(
        &sock,
        &nexus_home,
        &[
            "workspace-check",
            "sess-sched-bound",
            &ws_b.to_string_lossy(),
        ],
    );
    assert_eq!(bad_repo["result"]["allowed"], false);

    // Real `nexus-hook` blocks with Exit Code 2 when `NMS_STRICT_WORKSPACE_GUARD=1` and cwd mismatches!
    let hook_bin = env!("CARGO_BIN_EXE_nms-hook");
    let mut hook_child = Command::new(hook_bin)
        .env("NMS_STRICT_WORKSPACE_GUARD", "1")
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "--harness",
            "claude-code",
            "--event",
            "UserPromptSubmit",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    hook_child
        .stdin
        .take()
        .unwrap()
        .write_all(
            serde_json::to_string(&json!({
                "session_id": "sess-sched-bound",
                "cwd": ws_b.to_string_lossy(),
                "hook_event_name": "UserPromptSubmit"
            }))
            .unwrap()
            .as_bytes(),
        )
        .unwrap();
    let hook_out = hook_child.wait_with_output().unwrap();
    assert_eq!(
        hook_out.status.code(),
        Some(2),
        "strict workspace guard must block mismatched cwd with Exit 2! stderr={}",
        String::from_utf8_lossy(&hook_out.stderr)
    );
    assert!(String::from_utf8_lossy(&hook_out.stderr).contains("WORKSPACE GUARD"));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn gui_sqlite_wal_lock_concurrency_and_safety_across_desktop_harnesses() {
    let root = tmp_dir("wal-gui-lock");
    let db = root.join("canonical.sqlite");
    let mut store = EventStore::open(&db).unwrap();
    let probe = OsProcessProbe;
    let now = now_epoch_ms();

    store
        .append_next(msg_draft(
            "sess-wal-1",
            "w-1",
            "user",
            "Test desktop GUI SQLite WAL concurrency safety.",
            Some(&root.to_string_lossy()),
        ))
        .unwrap();

    // ── 1. Codex `state_5.sqlite` live WAL writer contention + recovery ──
    let codex_home = root.join(".codex");
    fs::create_dir_all(&codex_home).unwrap();
    let state5 = codex_home.join("state_5.sqlite");
    {
        let c = Connection::open(&state5).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE threads (
                id TEXT PRIMARY KEY, rollout_path TEXT NOT NULL, created_at INTEGER NOT NULL,
                updated_at INTEGER NOT NULL, source TEXT NOT NULL, model_provider TEXT NOT NULL,
                cwd TEXT NOT NULL, title TEXT NOT NULL, sandbox_policy TEXT NOT NULL,
                approval_mode TEXT NOT NULL, has_user_event INTEGER NOT NULL DEFAULT 0,
                cli_version TEXT NOT NULL DEFAULT '', first_user_message TEXT NOT NULL DEFAULT '',
                created_at_ms INTEGER, updated_at_ms INTEGER, preview TEXT NOT NULL DEFAULT '',
                recency_at INTEGER NOT NULL DEFAULT 0, recency_at_ms INTEGER NOT NULL DEFAULT 0,
                originator TEXT
             );",
        )
        .unwrap();
    }
    let codex_uuid = deterministic_uuid_v4("wal-test-codex");
    assert!(is_valid_uuid(&codex_uuid));
    let rollout = codex_home.join(format!(
        "sessions/2026/12/01/rollout-2026-12-01T12-00-00-{codex_uuid}.jsonl"
    ));

    // Hold active WAL write transaction in external process -> must reject cleanly as Conflict (no hang/corruption)!
    let holder = SqliteLockHolder::hold_write_lock(&state5);
    let busy_err = upsert_codex_state_5_thread(
        &state5,
        &codex_uuid,
        &rollout,
        &root.to_string_lossy(),
        "WAL Safe Thread",
        "Test desktop GUI SQLite WAL concurrency safety.",
        now,
        now,
    );
    assert!(
        matches!(busy_err, Err(StoreError::Conflict(_))),
        "expected Conflict while Codex holds WAL write lock, got {busy_err:?}"
    );
    holder.release();

    // After GUI commits -> projection updates `state_5.sqlite` cleanly & passes integrity_check!
    store
        .project_to_codex(
            "sess-wal-1",
            &codex_uuid,
            &rollout,
            Some(&codex_home),
            &root.to_string_lossy(),
            now,
        )
        .unwrap();
    {
        let ro = Connection::open_with_flags(&state5, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let integrity: String = ro
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let cnt: i64 = ro
            .query_row(
                "SELECT COUNT(*) FROM threads WHERE id = ?1",
                [&codex_uuid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(cnt, 1);
    }

    // ── 2. OpenCode `opencode.db` (`session_v2`) live WAL writer contention + recovery ──
    let oc_root = root.join(".local/share/opencode");
    fs::create_dir_all(&oc_root).unwrap();
    let oc_db = oc_root.join("opencode.db");
    {
        let c = Connection::open(&oc_db).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT NOT NULL, vcs TEXT, name TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, sandboxes TEXT NOT NULL);
             CREATE TABLE session_v2 (id TEXT PRIMARY KEY, project_id TEXT NOT NULL, slug TEXT NOT NULL, directory TEXT NOT NULL, title TEXT, version TEXT NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL);
             CREATE TABLE session_message (id TEXT PRIMARY KEY, session_id TEXT NOT NULL, type TEXT NOT NULL, seq INTEGER NOT NULL, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL);
             CREATE TABLE session_part (message_id TEXT NOT NULL, session_id TEXT NOT NULL, ordinal INTEGER NOT NULL, type TEXT NOT NULL, call_id TEXT, time_created INTEGER NOT NULL, time_updated INTEGER NOT NULL, data TEXT NOT NULL, PRIMARY KEY(message_id, ordinal));",
        )
        .unwrap();
    }
    let oc_holder = SqliteLockHolder::hold_write_lock(&oc_db);
    let oc_busy = upsert_opencode_v2_db_session(
        &oc_db,
        "sess-wal-1",
        &root.to_string_lossy(),
        "WAL OC",
        &[("user".into(), "hi".into())],
        now,
    );
    assert!(
        matches!(oc_busy, Err(StoreError::Conflict(_))),
        "expected Conflict while OpenCode holds WAL write lock, got {oc_busy:?}"
    );
    oc_holder.release();

    let oc_json = oc_root.join("storage/session/demo/sess-wal-1.json");
    store
        .project_to_opencode(
            "sess-wal-1",
            "sess-wal-1",
            &oc_json,
            &root.to_string_lossy(),
            now,
        )
        .unwrap();
    {
        let ro = Connection::open_with_flags(&oc_db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let integrity: String = ro
            .query_row("PRAGMA integrity_check", [], |r| r.get(0))
            .unwrap();
        assert_eq!(integrity, "ok");
        let cnt: i64 = ro
            .query_row("SELECT COUNT(*) FROM session_v2", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 1);
    }

    // ── 3. T3 Code `statev2.sqlite` in-flight run blocks blind write, succeeds after completion ──
    let t3_db = root.join("statev2.sqlite");
    store
        .project_to_t3code(
            "sess-wal-1",
            "t3-wal-1",
            &t3_db,
            &root.to_string_lossy(),
            now,
        )
        .unwrap();
    {
        let c = Connection::open(&t3_db).unwrap();
        c.execute(
            "INSERT INTO orchestration_v2_projection_runs(
                run_id, thread_id, ordinal, provider, status, requested_at, payload_json
             ) VALUES ('run-live-1', 't3-wal-1', 1, 'codex', 'running', '2026-12-01T12:00:00Z', '{}')",
            [],
        )
        .unwrap();
    }
    let t3_blocked = store.project_to_t3code(
        "sess-wal-1",
        "t3-wal-1",
        &t3_db,
        &root.to_string_lossy(),
        now + 5,
    );
    assert!(
        matches!(t3_blocked, Err(StoreError::Conflict(_))),
        "T3 Code active run MUST block blind SQLite projection! got {t3_blocked:?}"
    );
    {
        let c = Connection::open(&t3_db).unwrap();
        c.execute(
            "UPDATE orchestration_v2_projection_runs SET status = 'completed' WHERE run_id = 'run-live-1'",
            [],
        )
        .unwrap();
    }
    store
        .project_to_t3code(
            "sess-wal-1",
            "t3-wal-1",
            &t3_db,
            &root.to_string_lossy(),
            now + 6,
        )
        .unwrap();

    // ── 4. Warp `warp.sqlite` read-only snapshot isolation during active WAL writer ──
    let warp_db = root.join("warp.sqlite");
    {
        let c = Connection::open(&warp_db).unwrap();
        c.execute_batch(
            "PRAGMA journal_mode=WAL;
             CREATE TABLE agent_conversations (conversation_id TEXT PRIMARY KEY, active_task_list TEXT, conversation_data TEXT, last_modified_at TEXT);
             CREATE TABLE ai_queries (id INTEGER PRIMARY KEY, conversation_id TEXT, exchange_id TEXT, input TEXT, working_directory TEXT, start_ts TEXT, server_conversation_token TEXT);
             INSERT INTO agent_conversations VALUES ('warp-c1', '{}', '{}', '2026-12-01T12:00:00Z');
             INSERT INTO ai_queries VALUES (1, 'warp-c1', 'ex1', '[{\"Query\":{\"text\":\"Warp WAL snapshot test\"}}]', '/ws/warp', '2026-12-01T12:00:00Z', 'SECRET_WARP_TOK');",
        )
        .unwrap();
    }
    let warp_holder = SqliteLockHolder::hold_write_lock(&warp_db);
    let warp_ing = store
        .ingest_tier2_session(
            "sess-warp-ro",
            "warp-oz",
            "warp-c1",
            &warp_db,
            None,
            now,
            &probe,
        )
        .unwrap();
    assert_eq!(
        warp_ing.events_appended, 2,
        "SessionCreated + 1 UserMessage expected"
    );
    let warp_events = store.list_session("sess-warp-ro").unwrap();
    let warp_dump = serde_json::to_string(&warp_events).unwrap();
    assert!(warp_dump.contains("Warp WAL snapshot test"));
    assert!(
        !warp_dump.contains("SECRET_WARP_TOK"),
        "Warp server_conversation_token MUST never be ingested into canonical events!"
    );
    warp_holder.release();

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn real_installed_cli_gate1_sandbox_verification() {
    let root = tmp_dir("real-cli-gate1");
    let home = root.join("home");
    let proj = root.join("ws").join("demo-repo");
    let nexus_home = root.join("nexus-home");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&proj).unwrap();
    fs::create_dir_all(&nexus_home).unwrap();
    let canon_proj = fs::canonicalize(&proj).unwrap();

    // Initialize a real git repo in sandbox proj
    let git_ok = Command::new("git")
        .args(["init", "-q"])
        .current_dir(&canon_proj)
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    assert!(git_ok, "git init failed in sandbox");

    // Seed Claude Code source Skill + MCP (with secret!) + Rule + Session inside isolated HOME/PROJ
    let sk_dir = canon_proj.join(".claude/skills/gate1-skill");
    fs::create_dir_all(&sk_dir).unwrap();
    fs::write(
        sk_dir.join("SKILL.md"),
        "---\nname: gate1-skill\ndescription: Real Gate 1 CLI audit skill\n---\nVerify native harness ingestion.\n",
    )
    .unwrap();
    fs::write(
        canon_proj.join(".mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "demo-echo": {
                    "command": "echo",
                    "args": ["hello-mcp"],
                    "env": {
                        "DEMO_TOKEN": "ghp_SANDBOX_GATE1_1234567890abcdefghij",
                        "DATABASE_URL": "postgres://user:gate1secret@localhost:5432/db"
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        canon_proj.join("CLAUDE.md"),
        "# Gate 1 Rule\nNever leak credentials.\n",
    )
    .unwrap();

    let enc = canon_proj.to_string_lossy().replace('/', "-");
    let cc_dir = home.join(".claude/projects").join(&enc);
    fs::create_dir_all(&cc_dir).unwrap();
    let cc_uuid = "11111111-2222-4333-8444-555555555555";
    fs::write(
        cc_dir.join(format!("{cc_uuid}.jsonl")),
        format!(
            "{}\n{}\n",
            json!({
                "type": "user", "uuid": "u1", "sessionId": cc_uuid,
                "cwd": canon_proj.to_string_lossy(),
                "timestamp": "2026-12-01T10:00:00Z",
                "message": {"role": "user", "content": "Real Gate 1 CLI round-trip verification."}
            }),
            json!({
                "type": "assistant", "uuid": "a1", "parentUuid": "u1", "sessionId": cc_uuid,
                "cwd": canon_proj.to_string_lossy(),
                "timestamp": "2026-12-01T10:00:05Z",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "Confirmed across real installed CLIs!"}]}
            })
        ),
    )
    .unwrap();

    let db = nexus_home.join("canonical.sqlite");
    let sock = short_sock("gate1");
    let hook_bin = env!("CARGO_BIN_EXE_nms-hook");
    let _daemon = spawn_nexusd(&db, &sock);

    // Bootstrap ALL 22 harnesses in isolated sandbox!
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "bootstrap",
            "--home",
            &home.to_string_lossy(),
            "--project",
            &canon_proj.to_string_lossy(),
            "--project-id",
            "demo-repo",
            "--all-harnesses",
        ],
    );
    // Sync MCP & Skills to user homes as well so CLI tools pick them up cleanly
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "sync-mcp",
            "codex",
            "project",
            &home.join(".codex/config.toml").to_string_lossy(),
            "demo-repo",
        ],
    );
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "sync-mcp",
            "gemini-cli",
            "project",
            &home.join(".gemini/settings.json").to_string_lossy(),
            "demo-repo",
        ],
    );
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "install-hooks",
            "claude-code",
            &canon_proj.join(".claude/settings.json").to_string_lossy(),
            hook_bin,
        ],
    );
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "install-hooks",
            "gemini-cli",
            &canon_proj.join(".gemini/settings.json").to_string_lossy(),
            hook_bin,
        ],
    );

    // Verify ZERO duplicate `.jsonl` files inside `.claude/projects/<enc>/`!
    let cc_jsonls: Vec<_> = fs::read_dir(&cc_dir)
        .unwrap()
        .flatten()
        .filter(|e| e.path().extension().and_then(|x| x.to_str()) == Some("jsonl"))
        .collect();
    assert_eq!(
        cc_jsonls.len(),
        1,
        "claude-desktop-3p-code must reuse claude-code's JSONL instead of duplicating it!"
    );

    // Sandbox environment isolating ALL real CLIs away from real `$HOME`!
    let make_cmd = |prog: &str| -> Option<Command> {
        let found = Command::new("which")
            .arg(prog)
            .output()
            .ok()
            .filter(|o| o.status.success())?;
        let bin_path = String::from_utf8_lossy(&found.stdout).trim().to_string();
        if bin_path.is_empty() {
            return None;
        }
        let mut c = Command::new(bin_path);
        c.current_dir(&canon_proj)
            .env_clear()
            .env(
                "PATH",
                std::env::var("PATH").unwrap_or_else(|_| "/opt/homebrew/bin:/usr/bin:/bin".into()),
            )
            .env("HOME", &home)
            .env("USERPROFILE", &home)
            .env("XDG_CONFIG_HOME", home.join(".config"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("XDG_CACHE_HOME", home.join(".cache"))
            .env("XDG_STATE_HOME", home.join(".local/state"))
            .env("CODEX_HOME", home.join(".codex"))
            .env("CLAUDE_CONFIG_DIR", home.join(".claude"))
            .env("NEXUS_MEMORY_HOME", &nexus_home)
            .env("NEXUS_MEMORY_SOCKET", &sock)
            .env("HTTP_PROXY", "http://127.0.0.1:1")
            .env("HTTPS_PROXY", "http://127.0.0.1:1")
            .env("ALL_PROXY", "http://127.0.0.1:1")
            .env("NO_PROXY", "127.0.0.1,localhost")
            .env("GEMINI_API_KEY", "AIzaSyDUMMY_OFFLINE_SANDBOX_KEY_00000000")
            .env(
                "ANTHROPIC_API_KEY",
                "sk-ant-api03-DUMMY_OFFLINE_SANDBOX_000000000000000000000000000000",
            )
            .env("TERM", "dumb")
            .env("NO_COLOR", "1");
        Some(c)
    };

    // Detect whether macOS login Keychain responds without interactive lock prompt (2s probe).
    // External CLIs (`claude`, `codex doctor`) invoke `/usr/bin/security` unconditionally on macOS;
    // when the screen is locked they would hang on a GUI Keychain modal. Non-Keychain checks always run!
    let keychain_ready = {
        #[cfg(target_os = "macos")]
        {
            let mut ok = false;
            if let Ok(mut ch) = Command::new("/usr/bin/security")
                .arg("show-keychain-info")
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .spawn()
            {
                let deadline = std::time::Instant::now() + Duration::from_secs(2);
                loop {
                    if let Ok(Some(st)) = ch.try_wait() {
                        ok = st.success();
                        break;
                    }
                    if std::time::Instant::now() >= deadline {
                        let _ = ch.kill();
                        let _ = ch.wait();
                        break;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
            }
            if !ok {
                eprintln!("[Gate 1] macOS login Keychain is locked/prompting; skipping Keychain-bound claude/codex-doctor probes (7 other real CLIs still run!).");
            }
            ok
        }
        #[cfg(not(target_os = "macos"))]
        {
            true
        }
    };

    // ── REAL CLI 1: `codex` (`mcp list`, `migrate-rollouts --apply`, `doctor`, and `state_5.sqlite` upsert!) ──
    if let Some(mut c) = make_cmd("codex") {
        let out = c.args(["mcp", "list"]).output().unwrap();
        assert!(
            out.status.success(),
            "codex mcp list failed: {}",
            String::from_utf8_lossy(&out.stderr)
        );
        let stdout = String::from_utf8_lossy(&out.stdout);
        assert!(
            stdout.contains("demo-echo"),
            "codex mcp list missed demo-echo:\n{stdout}"
        );

        let mut c2 = make_cmd("codex").unwrap();
        let mig = c2.args(["migrate-rollouts", "--apply"]).output().unwrap();
        assert!(
            mig.status.success(),
            "REAL codex migrate-rollouts failed!\nSTDOUT:\n{}\nSTDERR:\n{}",
            String::from_utf8_lossy(&mig.stdout),
            String::from_utf8_lossy(&mig.stderr)
        );
        let mig_out = String::from_utf8_lossy(&mig.stdout);
        assert!(
            (mig_out.contains("1 migrated") || mig_out.contains("1 already paginated"))
                && mig_out.contains("0 failed"),
            "unexpected migrate output:\n{mig_out}"
        );
        assert!(
            home.join(".codex/state_5.sqlite").is_file(),
            "codex migrate-rollouts should create state_5.sqlite"
        );

        // Verify `codex doctor` reports 0 rollout scan errors & 0 malformed file names when Keychain is unlocked!
        if keychain_ready {
            let mut c3 = make_cmd("codex").unwrap();
            let doc = c3.args(["doctor", "--no-color"]).output().unwrap();
            let doc_out = String::from_utf8_lossy(&doc.stdout);
            assert!(
                doc_out.contains("rollout DB scan errors   0"),
                "codex doctor had scan errors:\n{doc_out}"
            );
            assert!(
                doc_out.contains("rollout DB malformed file names 0"),
                "codex doctor found malformed names:\n{doc_out}"
            );
        }
    }

    // ── REAL CLI 2: `gemini` (`skills list`, `mcp list`, `--list-sessions`, LIVE `BeforeAgent` hook block!) ──
    if let Some(mut c) = make_cmd("gemini") {
        fs::write(
            home.join(".gemini/trustedFolders.json"),
            serde_json::to_string_pretty(
                &json!({ canon_proj.to_string_lossy().to_string(): "TRUST_FOLDER" }),
            )
            .unwrap(),
        )
        .unwrap();
        // Preserve synced `mcpServers` while selecting offline API-key auth method in isolated sandbox HOME
        let gem_settings_path = home.join(".gemini/settings.json");
        let mut gem_cfg: Value = fs::read_to_string(&gem_settings_path)
            .ok()
            .and_then(|s| serde_json::from_str(&s).ok())
            .unwrap_or_else(|| json!({}));
        gem_cfg["security"] = json!({ "auth": { "selectedType": "gemini-api-key" } });
        fs::write(
            &gem_settings_path,
            serde_json::to_string_pretty(&gem_cfg).unwrap(),
        )
        .unwrap();

        let sk = c.args(["skills", "list"]).output().unwrap();
        assert!(sk.status.success());
        assert!(
            String::from_utf8_lossy(&sk.stdout).contains("gate1-skill"),
            "gemini skills list missed gate1-skill: {}",
            String::from_utf8_lossy(&sk.stdout)
        );

        let mut c2 = make_cmd("gemini").unwrap();
        let mc = c2.args(["mcp", "list"]).output().unwrap();
        let mc_all = format!(
            "{}{}",
            String::from_utf8_lossy(&mc.stdout),
            String::from_utf8_lossy(&mc.stderr)
        );
        assert!(
            mc_all.contains("demo-echo"),
            "gemini mcp list missed demo-echo:\n{mc_all}"
        );

        let mut c3 = make_cmd("gemini").unwrap();
        let ls = c3.arg("--list-sessions").output().unwrap();
        assert!(
            ls.status.success(),
            "gemini --list-sessions failed!\nSTDOUT:\n{}\nSTDERR:\n{}",
            String::from_utf8_lossy(&ls.stdout),
            String::from_utf8_lossy(&ls.stderr)
        );
        let ls_out = String::from_utf8_lossy(&ls.stdout);
        assert!(
            ls_out.contains("Real Gate 1 CLI round-trip verification."),
            "REAL gemini --list-sessions did not discover our projected session!\nSTDOUT:\n{ls_out}"
        );

        // Lock the canonical session under `codex` and run REAL `gemini --resume 1 -p "..."` ->
        // `BeforeAgent` hook MUST invoke `nexus-hook` -> resolve Gemini native ID to canonical session ->
        // DENY with Exit 2 BEFORE calling Google API!
        let sessions = run_nexus(&sock, &nexus_home, &["sessions", "10"]);
        let canon_sid = sessions["sessions"][0]["session_id"]
            .as_str()
            .unwrap()
            .to_string();
        let lock_res = run_nexus(
            &sock,
            &nexus_home,
            &[
                "acquire",
                &canon_sid,
                "codex",
                &std::process::id().to_string(),
            ],
        );
        let lease_id = lock_res["outcome"]["lease"]["lease_id"]
            .as_str()
            .unwrap()
            .to_string();
        let mut c4 = make_cmd("gemini").unwrap();
        let gem_blocked = c4
            .args([
                "--resume",
                "1",
                "-p",
                "concurrent gemini prompt on locked session",
            ])
            .output()
            .unwrap();
        let gem_combined = format!(
            "{}\n{}",
            String::from_utf8_lossy(&gem_blocked.stdout),
            String::from_utf8_lossy(&gem_blocked.stderr)
        );
        run_nexus(&sock, &nexus_home, &["release", &canon_sid, &lease_id]);
        assert!(
            gem_combined.contains("[Nexus Memory] BLOCKED")
                || gem_combined.contains("exclusively write-locked"),
            "REAL gemini BeforeAgent hook did not block locked session!\nOUTPUT:\n{gem_combined}"
        );
        assert!(
            !gem_combined.to_lowercase().contains("api_key_invalid"),
            "REAL gemini bypassed BeforeAgent hook and called Google API!\nOUTPUT:\n{gem_combined}"
        );
    }

    // ── REAL CLI 3: `claude` (`mcp list` + LIVE `claude -p --session-id` blocked by REAL `nexusd` + `nexus-hook`!) ──
    if keychain_ready {
        if let Some(mut c) = make_cmd("claude") {
            let mc = c.args(["mcp", "list"]).output().unwrap();
            assert!(mc.status.success());
            assert!(
                String::from_utf8_lossy(&mc.stdout).contains("demo-echo"),
                "claude mcp list missed demo-echo:\n{}",
                String::from_utf8_lossy(&mc.stdout)
            );

            // Lock a fresh UUID session in `nexusd` held by `codex` (live PID = current process),
            // then run REAL `claude -p --session-id <locked_uuid>` -> MUST be blocked by our REAL `nexus-hook`
            // BEFORE making any Anthropic API call (zero 401 auth error)!
            let locked_uuid = "99999999-8888-4777-8666-555555555555";
            run_nexus(
                &sock,
                &nexus_home,
                &[
                    "acquire",
                    locked_uuid,
                    "codex",
                    &std::process::id().to_string(),
                ],
            );
            let mut c2 = make_cmd("claude").unwrap();
            let blocked = c2
                .args([
                    "-p",
                    "--no-session-persistence",
                    "--session-id",
                    locked_uuid,
                    "attempt concurrent prompt on locked session",
                ])
                .output()
                .unwrap();
            let combined = format!(
                "{}\n{}",
                String::from_utf8_lossy(&blocked.stdout),
                String::from_utf8_lossy(&blocked.stderr)
            );
            assert!(
                combined.contains("[Nexus Memory] BLOCKED")
                    || combined.contains("exclusively write-locked"),
                "REAL claude UserPromptSubmit hook did not block locked session!\nOUTPUT:\n{combined}"
            );
            // Proof: Claude NEVER reached Anthropic API (would have emitted Invalid API Key / 401 error)!
            assert!(
                !combined.to_lowercase().contains("invalid x-api-key")
                    && !combined.to_lowercase().contains("authentication_error"),
                "REAL claude bypassed nexus-hook and hit the API! output:\n{combined}"
            );
        }
    }

    // ── REAL CLI 4: `opencode` (initialize `opencode.db`, project via Rust, verify `opencode --standalone session list`!) ──
    if let Some(mut c) = make_cmd("opencode") {
        // First run lets OpenCode create its migrated `opencode.db` inside our isolated sandbox
        let _ = c.args(["--standalone", "session", "list"]).output();
        let oc_db = home.join(".local/share/opencode/opencode.db");
        if oc_db.is_file() {
            // Re-project canonical session into OpenCode now that `opencode.db` exists!
            let sessions = run_nexus(&sock, &nexus_home, &["sessions", "10"]);
            let canon_sid = sessions["sessions"][0]["session_id"].as_str().unwrap();
            let oc_json = home
                .join(".local/share/opencode/storage/session/demo-repo")
                .join(format!("{canon_sid}.json"));
            run_nexus(
                &sock,
                &nexus_home,
                &[
                    "project",
                    canon_sid,
                    "opencode",
                    canon_sid,
                    &oc_json.to_string_lossy(),
                    &canon_proj.to_string_lossy(),
                ],
            );
            let mut c2 = make_cmd("opencode").unwrap();
            let ls = c2
                .args(["--standalone", "session", "list"])
                .output()
                .unwrap();
            assert!(ls.status.success());
            let ls_out = String::from_utf8_lossy(&ls.stdout);
            assert!(
                ls_out.contains("ses_"),
                "REAL opencode --standalone session list did not list our projected session_v2 row!\nSTDOUT:\n{ls_out}\nSTDERR:\n{}",
                String::from_utf8_lossy(&ls.stderr)
            );
        }
    }

    // ── REAL CLI 5: `goose` (`session list` + `session import` of projected Claude/Codex/Pi JSONLs!) ──
    if let Some(mut c) = make_cmd("goose") {
        let ls = c.args(["session", "list"]).output().unwrap();
        assert!(ls.status.success());
        let ls_txt = String::from_utf8_lossy(&ls.stdout);
        assert!(
            ls_txt.contains(cc_uuid) && !ls_txt.contains("mesh-"),
            "REAL goose session list must contain native UUID '{cc_uuid}' and zero synthetic 'mesh-' IDs:\n{ls_txt}"
        );

        // Find our Rust-projected Codex rollout & Pi v3 JSONL and verify real `goose session import`
        // natively parses & imports Claude Code, Codex, and Pi transcripts!
        let find_jsonl = |dir: PathBuf| -> Option<PathBuf> {
            let mut stack = vec![dir];
            while let Some(d) = stack.pop() {
                if let Ok(rd) = fs::read_dir(d) {
                    for ent in rd.flatten() {
                        let p = ent.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                            return Some(p);
                        }
                    }
                }
            }
            None
        };
        let cc_jsonl = cc_dir.join(format!("{cc_uuid}.jsonl"));
        let codex_jsonl = find_jsonl(home.join(".codex/sessions"))
            .expect("projected codex rollout jsonl should exist");
        let pi_jsonl = find_jsonl(home.join(".pi/agent/sessions"))
            .expect("projected pi v3 jsonl should exist");
        for (label, path) in [
            ("claude", cc_jsonl),
            ("codex", codex_jsonl),
            ("pi", pi_jsonl),
        ] {
            let mut imp = make_cmd("goose").unwrap();
            let out = imp.args(["session", "import"]).arg(&path).output().unwrap();
            assert!(
                out.status.success(),
                "REAL goose session import failed for {label} ({}):\nSTDOUT:\n{}\nSTDERR:\n{}",
                path.display(),
                String::from_utf8_lossy(&out.stdout),
                String::from_utf8_lossy(&out.stderr)
            );
        }
    }

    // ── REAL CLI 6: `amp` (`threads import detect` finds Codex, Claude Code, Cursor, OpenCode, Pi!) ──
    if let Some(mut c) = make_cmd("amp") {
        let det = c.args(["threads", "import", "detect"]).output().unwrap();
        assert!(det.status.success());
        let det_out = String::from_utf8_lossy(&det.stdout);
        for agent in ["Codex", "Claude Code", "Cursor", "OpenCode", "Pi"] {
            let line = det_out.lines().find(|l| l.contains(agent)).unwrap_or("");
            assert!(
                line.starts_with("found"),
                "REAL amp threads import detect did not mark '{agent}' as found!\nFULL OUTPUT:\n{det_out}"
            );
        }
    }

    // ── REAL CLI 7: `pi` (`--mode rpc --session` natively restores our Pi v3 DAG JSONL!) ──
    if let Some(mut c) = make_cmd("pi") {
        let mut pi_file: Option<PathBuf> = None;
        let mut stack = vec![home.join(".pi/agent/sessions")];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = fs::read_dir(d) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                        pi_file = Some(p);
                        break;
                    }
                }
            }
        }
        let pi_path = pi_file.expect("projected Pi v3 DAG JSONL must exist");
        let mut child = c
            .env("PI_OFFLINE", "1")
            .env("PI_TELEMETRY", "0")
            .env("PI_CODING_AGENT_DIR", home.join(".pi/agent"))
            .args(["--mode", "rpc", "--session"])
            .arg(&pi_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        if let Some(mut sin) = child.stdin.take() {
            let _ = writeln!(sin, r#"{{"id":"1","type":"get_state"}}"#);
            let _ = writeln!(sin, r#"{{"id":"2","type":"get_messages"}}"#);
            let _ = sin.flush();
        }
        let mut rpc_lines = Vec::new();
        if let Some(sout) = child.stdout.take() {
            let mut rdr = BufReader::new(sout);
            for _ in 0..8 {
                let mut ln = String::new();
                if rdr.read_line(&mut ln).unwrap_or(0) == 0 {
                    break;
                }
                rpc_lines.push(ln);
                if rpc_lines
                    .iter()
                    .any(|l| l.contains(r#""command":"get_messages""#))
                {
                    break;
                }
            }
        }
        let _ = child.kill();
        let _ = child.wait();
        let rpc_out = rpc_lines.join("");
        assert!(
            rpc_out.contains(r#""command":"get_messages""#)
                && rpc_out.contains(r#""success":true"#)
                && rpc_out.contains("Real Gate 1 CLI round-trip verification.")
                && rpc_out.contains("Confirmed across real installed CLIs!"),
            "REAL pi --mode rpc failed to restore projected Pi v3 DAG!\nSTDOUT:\n{rpc_out}"
        );
    }

    // ── REAL CLI 8: `aider` (`--restore-chat-history --exit` natively restores projected Markdown!) ──
    if let Some(mut c) = make_cmd("aider") {
        let mut aider_file: Option<PathBuf> = None;
        let mut stack = vec![home.join(".aider")];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = fs::read_dir(d) {
                for ent in rd.flatten() {
                    let p = ent.path();
                    if p.is_dir() {
                        stack.push(p);
                    } else if p
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(|n| n.ends_with(".aider.chat.history.md"))
                        .unwrap_or(false)
                    {
                        aider_file = Some(p);
                        break;
                    }
                }
            }
        }
        let aider_path = aider_file.expect("projected Aider chat history markdown must exist");
        // Ensure git repo has an initial commit so Aider starts cleanly in offline sandbox
        let _ = Command::new("git")
            .args(["config", "user.email", "test@nexus.local"])
            .current_dir(&canon_proj)
            .status();
        let _ = Command::new("git")
            .args(["config", "user.name", "Nexus Test"])
            .current_dir(&canon_proj)
            .status();
        let _ = Command::new("git")
            .args(["add", "CLAUDE.md"])
            .current_dir(&canon_proj)
            .status();
        let _ = Command::new("git")
            .args(["commit", "-qm", "seed"])
            .current_dir(&canon_proj)
            .status();

        let out = c
            .env("OPENAI_API_KEY", "sk-dummy-offline-sandbox")
            .stdin(Stdio::null())
            .args([
                "--yes-always",
                "--no-check-update",
                "--no-gitignore",
                "--no-analytics",
                "--no-show-release-notes",
                "--no-show-model-warnings",
                "--no-fancy-input",
                "--no-pretty",
                "--model",
                "gpt-4o",
                "--restore-chat-history",
                "--chat-history-file",
            ])
            .arg(&aider_path)
            .arg("--exit")
            .output()
            .unwrap();
        let aider_out = String::from_utf8_lossy(&out.stdout);
        assert!(
            out.status.success() && aider_out.contains("Restored previous conversation history."),
            "REAL aider --restore-chat-history failed!\nSTDOUT:\n{aider_out}\nSTDERR:\n{}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn dual_daemon_concurrency_stop_hook_fencing_and_http_hardening() {
    use nexus_memory_system_core::service_dashboard::serve_dashboard_on_listener;
    use std::io::Read;
    use std::net::{TcpListener, TcpStream};

    let root = tmp_dir("dual-hardening");
    let db = root.join("canonical.sqlite");
    let sock = short_sock("dual");
    let nexus_home = root.join("nx");
    let ws = root.join("repo");
    fs::create_dir_all(&nexus_home).unwrap();
    fs::create_dir_all(&ws).unwrap();

    // 1. Verify `--version` across all 7 built binaries (including `nms` & `nmsd` short aliases)!
    let pkg_ver = env!("CARGO_PKG_VERSION");
    for (bin, expected_name) in [
        (
            env!("CARGO_BIN_EXE_nexus-memory-system"),
            "nexus-memory-system",
        ),
        (env!("CARGO_BIN_EXE_nms"), "nexus-memory-system"),
        (
            env!("CARGO_BIN_EXE_nexus-memory-systemd"),
            "nexus-memory-systemd",
        ),
        (env!("CARGO_BIN_EXE_nmsd"), "nexus-memory-systemd"),
        (env!("CARGO_BIN_EXE_nms-hook"), "nms-hook"),
        (env!("CARGO_BIN_EXE_nms-acp-proxy"), "nms-acp-proxy"),
        (env!("CARGO_BIN_EXE_nms-mcp-broker"), "nms-mcp-broker"),
    ] {
        let out = Command::new(bin).arg("--version").output().unwrap();
        assert!(out.status.success());
        assert_eq!(
            String::from_utf8_lossy(&out.stdout).trim(),
            format!("{expected_name} {pkg_ver}")
        );
    }

    // Seed initial session + orphan `.tmp` file in `db_dir` (for `/api/gc` cleanup check)
    {
        let mut store = EventStore::open(&db).unwrap();
        store
            .append_next(msg_draft(
                "sess-dual-1",
                "ev-d1",
                "user",
                "Dual daemon test",
                Some(&ws.to_string_lossy()),
            ))
            .unwrap();
    }
    let orphan_tmp = root.join(".nexus-tmp-stale-gc-check");
    fs::write(&orphan_tmp, b"stale partial write").unwrap();
    let stale_time = std::time::SystemTime::now() - Duration::from_secs(3600);
    fs::OpenOptions::new()
        .write(true)
        .open(&orphan_tmp)
        .unwrap()
        .set_modified(stale_time)
        .unwrap();

    let _daemon = spawn_nexusd(&db, &sock);

    // 2. Verify `nexus schedule register` new flags (`--cwd`, `--session`, `--mode`)!
    let reg = run_nexus(
        &sock,
        &nexus_home,
        &[
            "schedule",
            "register",
            "sched-cli-flags",
            "Bound Workspace Audit",
            "interval",
            "600",
            "codex",
            "Audit bound session",
            "--cwd",
            &ws.to_string_lossy(),
            "--session",
            "sess-dual-1",
            "--mode",
            "bound_session",
            "--timezone",
            "Asia/Shanghai",
            "--on-conflict",
            "skip",
        ],
    );
    assert_eq!(
        reg["schedule"]["workspace_cwd"].as_str(),
        Some(ws.to_string_lossy().as_ref())
    );
    assert_eq!(
        reg["schedule"]["bound_session_id"].as_str(),
        Some("sess-dual-1")
    );
    assert_eq!(
        reg["schedule"]["session_mode"].as_str(),
        Some("bound_session")
    );
    assert_eq!(reg["schedule"]["timezone"].as_str(), Some("Asia/Shanghai"));
    assert_eq!(reg["schedule"]["on_lock_conflict"].as_str(), Some("skip"));

    // 3. Verify `nexus-hook --event Stop` fenced own-lease ingest + foreign-lock zombie protection!
    let cc_path = root.join("claude-stop.jsonl");
    let now_ts = "2026-12-01T12:00:00Z";
    fs::write(
        &cc_path,
        format!(
            "{}\n",
            json!({
                "type": "user", "uuid": "u-stop-1", "sessionId": "sess-stop-own",
                "cwd": ws.to_string_lossy(), "timestamp": now_ts,
                "message": {"role": "user", "content": "Own lease turn before Stop"}
            })
        ),
    )
    .unwrap();
    let hook_bin = env!("CARGO_BIN_EXE_nms-hook");
    let my_pid = std::process::id().to_string();
    let run_hook = |event: &str, sid: &str, harness: &str, pid: &str| -> std::process::Output {
        let mut child = Command::new(hook_bin)
            .args([
                "--socket",
                &sock.to_string_lossy(),
                "--harness",
                harness,
                "--event",
                event,
                "--owner-pid",
                pid,
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let payload = json!({
            "session_id": sid,
            "transcript_path": cc_path.to_string_lossy(),
            "cwd": ws.to_string_lossy(),
            "hook_event_name": event
        });
        child
            .stdin
            .take()
            .unwrap()
            .write_all(payload.to_string().as_bytes())
            .unwrap();
        child.wait_with_output().unwrap()
    };

    // Case A: Own lease acquired via UserPromptSubmit -> Stop ingests strictly under active lease & releases cleanly!
    let up = run_hook("UserPromptSubmit", "sess-stop-own", "claude-code", &my_pid);
    assert!(up.status.success());
    let locks_before = run_nexus(&sock, &nexus_home, &["locks"]);
    let fence_before = locks_before["locks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|l| l["session_id"] == "sess-stop-own")
        .unwrap()["fencing_token"]
        .as_str()
        .unwrap()
        .to_string();
    let st = run_hook("Stop", "sess-stop-own", "claude-code", &my_pid);
    assert!(st.status.success());
    let locks_after = run_nexus(&sock, &nexus_home, &["locks"]);
    assert!(
        !locks_after["locks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["session_id"] == "sess-stop-own"),
        "Stop hook must release its own lease"
    );
    {
        let ro = EventStore::open(&db).unwrap();
        let evs = ro.list_session("sess-stop-own").unwrap();
        assert!(
            !evs.is_empty(),
            "Stop hook should ingest own-lease transcript"
        );
        assert_eq!(
            evs.last().unwrap().fencing_token,
            fence_before,
            "Stop hook must ingest under its exact active lease fencing_token without bumping fencing_epoch!"
        );
    }

    // Case B: Zombie Stop from claude-code when codex holds the exclusive lock MUST NOT clobber or unlock codex!
    run_nexus(
        &sock,
        &nexus_home,
        &["acquire", "sess-stop-own", "codex", &my_pid],
    );
    fs::OpenOptions::new()
        .append(true)
        .open(&cc_path)
        .unwrap()
        .write_all(
            format!(
                "{}\n",
                json!({
                    "type": "user", "uuid": "u-zombie-2", "sessionId": "sess-stop-own",
                    "cwd": ws.to_string_lossy(), "timestamp": "2026-12-01T12:00:10Z",
                    "message": {"role": "user", "content": "ZOMBIE CLOBBER ATTEMPT"}
                })
            )
            .as_bytes(),
        )
        .unwrap();
    let zombie = run_hook("Stop", "sess-stop-own", "claude-code", &my_pid);
    assert!(zombie.status.success(), "Stop must never exit 2");
    assert!(
        String::from_utf8_lossy(&zombie.stderr).contains("skipped unguarded ingest"),
        "expected zombie Stop skip warning, got: {}",
        String::from_utf8_lossy(&zombie.stderr)
    );
    let locks_still = run_nexus(&sock, &nexus_home, &["locks"]);
    assert!(
        locks_still["locks"]
            .as_array()
            .unwrap()
            .iter()
            .any(|l| l["session_id"] == "sess-stop-own" && l["harness_id"] == "codex"),
        "Zombie claude-code Stop must NOT release codex's active lock!"
    );
    {
        let ro = EventStore::open(&db).unwrap();
        let dump = serde_json::to_string(&ro.list_session("sess-stop-own").unwrap()).unwrap();
        assert!(
            !dump.contains("ZOMBIE CLOBBER ATTEMPT"),
            "Zombie Stop MUST NOT overwrite foreign lock holder's canonical session!"
        );
    }

    // 4. Dual-daemon live concurrency (`nexusd` + `serve_dashboard_on_listener` on SAME DB) + HTTP hardening!
    let token = "dual-tok-123";
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let db_for_http = db.clone();
    // 5 HTTP requests: bad Host port (403), >64 headers (431), GET /api/status (200), POST /api/sessions/fork (200), POST /api/gc (200)
    let http_thread = thread::spawn(move || {
        serve_dashboard_on_listener(&db_for_http, listener, token, Some(5)).unwrap()
    });

    let send_raw_http = |req: &str| -> String {
        let mut s = TcpStream::connect(("127.0.0.1", port)).unwrap();
        s.write_all(req.as_bytes()).unwrap();
        s.flush().unwrap();
        let mut buf = String::new();
        let _ = s.read_to_string(&mut buf);
        buf
    };

    // Wait: the readiness probe above consumed 0 handled requests because it sent 0 bytes and closed.
    // Fire concurrent `nexusd` IPC ticks from a background thread while hammering HTTP!
    let sock_bg = sock.clone();
    let nh_bg = nexus_home.clone();
    let ipc_hammer = thread::spawn(move || {
        for _ in 0..6 {
            let r = run_nexus(&sock_bg, &nh_bg, &["watch-tick"]);
            assert_eq!(r["kind"], "watch_tick_completed");
        }
    });

    // Request 1: Evil Host port (`127.0.0.1:evil.com`) -> MUST return 403 Forbidden!
    let r1 = send_raw_http(&format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:evil.com\r\nAuthorization: Bearer {token}\r\n\r\n"
    ));
    assert!(
        r1.starts_with("HTTP/1.1 403 Forbidden"),
        "evil Host must be 403, got:\n{r1}"
    );

    // Request 2: >64 headers -> MUST return 431 Request Header Fields Too Large!
    let mut many_hdrs = format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n"
    );
    for i in 0..70 {
        many_hdrs.push_str(&format!("X-Pad-{i}: val\r\n"));
    }
    many_hdrs.push_str("\r\n");
    let r2 = send_raw_http(&many_hdrs);
    assert!(
        r2.starts_with("HTTP/1.1 431"),
        "excessive headers must be 431, got:\n{r2}"
    );

    // Request 3: Valid GET /api/status while nexusd is writing!
    let r3 = send_raw_http(&format!(
        "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
    ));
    assert!(r3.starts_with("HTTP/1.1 200 OK"), "status failed:\n{r3}");

    // Request 4: POST /api/sessions/fork concurrently with nexusd!
    let fork_body = r#"{"source_session_id":"sess-dual-1","title":"Dual Daemon Fork"}"#;
    let r4 = send_raw_http(&format!(
        "POST /api/sessions/fork HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{fork_body}",
        fork_body.len()
    ));
    assert!(
        r4.starts_with("HTTP/1.1 200 OK") && r4.contains("Dual Daemon Fork"),
        "fork failed:\n{r4}"
    );

    // Request 5: POST /api/gc sweeps orphan `.tmp` in `db_dir` while nexusd runs!
    let r5 = send_raw_http(&format!(
        "POST /api/gc HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: 0\r\n\r\n"
    ));
    assert!(r5.starts_with("HTTP/1.1 200 OK"), "gc failed:\n{r5}");

    ipc_hammer.join().unwrap();
    http_thread.join().unwrap();
    assert!(
        !orphan_tmp.exists(),
        "Dashboard POST /api/gc must sweep orphan .tmp files in db_dir!"
    );

    let ro = Connection::open_with_flags(&db, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
    let integrity: String = ro
        .query_row("PRAGMA integrity_check", [], |r| r.get(0))
        .unwrap();
    assert_eq!(integrity, "ok");

    let _ = fs::remove_dir_all(&root);
}
