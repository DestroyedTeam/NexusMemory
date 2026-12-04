//! Real-Format & Live-Binary E2E Verification Suite for **Antigravity** (Standalone & T3-Embedded ACP),
//! **T3 Code v0.1.13** (`t3 serve` / `t3 project add` / `t3 thread start|list|show|send`), and
//! **ChatGPT Cold-Export Bridge**, cross-relayed with real `claude`, `codex`, and `pi`.
//!
//! Zero external network access. Zero touch on real `$HOME`. Every live CLI call runs inside an
//! isolated `/tmp/nxm-t3ag-*` directory against a pure-Rust `127.0.0.1` multi-protocol Mock LLM
//! HTTP/SSE server and cleans up automatically via RAII guards.

#![cfg(unix)]

use nexus_memory_system_core::coordinator::OsProcessProbe;
use nexus_memory_system_core::runtime_guards::{
    verify_external_sqlite_schema, GuardedProjectOutcome, GuiProcessProbe,
};
use nexus_memory_system_core::store::{EventDraft, EventStore, StoreError};
use rusqlite::Connection;
use serde_json::{json, Value};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir in /tmp");
        Self(dir)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        for _ in 0..5 {
            if fs::remove_dir_all(&self.0).is_ok() || !self.0.exists() {
                break;
            }
            thread::sleep(Duration::from_millis(60));
        }
    }
}

struct ChildGuard(Option<Child>);
impl ChildGuard {
    fn new(c: Child) -> Self {
        Self(Some(c))
    }
    fn stop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.kill();
            let _ = c.wait();
        }
    }
}
impl Drop for ChildGuard {
    fn drop(&mut self) {
        self.stop();
    }
}

struct ToggleGuiProbe {
    running_harnesses: Arc<Mutex<HashSet<String>>>,
}
impl GuiProcessProbe for ToggleGuiProbe {
    fn is_gui_running(&self, harness_id: &str) -> bool {
        self.running_harnesses.lock().unwrap().contains(harness_id)
    }
}

fn sha256_bytes(b: &[u8]) -> String {
    let mut h = Sha256::new();
    h.update(b);
    format!("{:x}", h.finalize())
}

fn cli_available(bin: &str) -> bool {
    Command::new("which")
        .arg(bin)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn is_macos_keychain_responsive() -> bool {
    static CACHED: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *CACHED.get_or_init(|| {
        if !cfg!(target_os = "macos") {
            return true;
        }
        let Ok(mut child) = Command::new("/usr/bin/security")
            .args(["show-keychain-info"])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
        else {
            return true;
        };
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(3) {
            if let Ok(Some(st)) = child.try_wait() {
                return st.success();
            }
            thread::sleep(Duration::from_millis(25));
        }
        let _ = child.kill();
        let _ = child.wait();
        false
    })
}

fn free_loopback_port() -> u16 {
    let l = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    l.local_addr().unwrap().port()
}

/// Real Antigravity `conversation_summaries.db` DDL captured verbatim from Antigravity.app.
fn init_real_antigravity_summaries_db(db_path: &Path) {
    if let Some(p) = db_path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS conversation_summaries (
            conversation_id TEXT PRIMARY KEY,
            title TEXT NOT NULL DEFAULT '',
            preview TEXT NOT NULL DEFAULT '',
            step_count INTEGER NOT NULL DEFAULT 0,
            last_modified_time DATETIME NOT NULL,
            workspace_uris TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT '',
            source TEXT NOT NULL DEFAULT '',
            project_id TEXT NOT NULL DEFAULT '',
            agent_name TEXT NOT NULL DEFAULT '',
            parent_conversation_id TEXT NOT NULL DEFAULT '',
            nesting_depth INTEGER NOT NULL DEFAULT 0,
            battle_id TEXT NOT NULL DEFAULT '',
            winning_conversation_id TEXT NOT NULL DEFAULT '',
            not_fully_idle NUMERIC NOT NULL DEFAULT 0,
            killed NUMERIC NOT NULL DEFAULT 0,
            last_user_input_time DATETIME NOT NULL,
            last_user_input_step_index INTEGER NOT NULL DEFAULT -1,
            app_data_dir TEXT NOT NULL DEFAULT '',
            raw_summary BLOB,
            group_id TEXT NOT NULL DEFAULT ''
         );",
    )
    .unwrap();
}

/// Real T3 Code v0.1.13 `statev2.sqlite` core tables.
fn init_real_t3code_statev2_db(db_path: &Path, project_id: &str, workspace_root: &str) {
    if let Some(p) = db_path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode = WAL;
         CREATE TABLE IF NOT EXISTS projection_projects (
            project_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            workspace_root TEXT NOT NULL,
            scripts_json TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            deleted_at TEXT,
            default_model_selection_json TEXT,
            default_thread_env_mode TEXT,
            favicon_path TEXT,
            auto_pull INTEGER NOT NULL DEFAULT 0,
            project_icon_json TEXT,
            pinned_at TEXT,
            archived_at TEXT,
            has_custom_title INTEGER NOT NULL DEFAULT 0,
            tracked_folders_json TEXT NOT NULL DEFAULT '[]'
         );
         CREATE TABLE IF NOT EXISTS orchestration_events (
            sequence INTEGER PRIMARY KEY AUTOINCREMENT,
            event_id TEXT NOT NULL UNIQUE,
            aggregate_kind TEXT NOT NULL,
            stream_id TEXT NOT NULL,
            stream_version INTEGER NOT NULL,
            event_type TEXT NOT NULL,
            occurred_at TEXT NOT NULL,
            command_id TEXT,
            causation_event_id TEXT,
            correlation_id TEXT,
            actor_kind TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            metadata_json TEXT NOT NULL,
            application_event_version INTEGER NOT NULL DEFAULT 2
         );
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_metadata (
            projection_name TEXT PRIMARY KEY,
            schema_version INTEGER NOT NULL,
            last_sequence INTEGER NOT NULL,
            updated_at TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            title TEXT NOT NULL,
            default_provider TEXT NOT NULL,
            runtime_mode TEXT NOT NULL,
            interaction_mode TEXT NOT NULL,
            active_provider_thread_id TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            archived_at TEXT,
            deleted_at TEXT,
            payload_json TEXT NOT NULL,
            provider_instance_id TEXT,
            fork_run_ids_json TEXT
         );
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_runs (
            run_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            provider TEXT NOT NULL,
            provider_thread_id TEXT,
            status TEXT NOT NULL,
            requested_at TEXT NOT NULL,
            completed_at TEXT,
            payload_json TEXT NOT NULL,
            provider_instance_id TEXT
         );
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_nodes (
            node_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            parent_node_id TEXT,
            root_node_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            status TEXT NOT NULL,
            provider_thread_id TEXT,
            provider_turn_id TEXT,
            runtime_request_id TEXT,
            checkpoint_scope_id TEXT,
            started_at TEXT,
            completed_at TEXT,
            payload_json TEXT NOT NULL
         );
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_messages (
            message_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            node_id TEXT,
            role TEXT NOT NULL,
            streaming INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            search_text TEXT
         );
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_turn_items (
            turn_item_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            node_id TEXT,
            provider_thread_id TEXT,
            provider_turn_id TEXT,
            parent_item_id TEXT,
            ordinal INTEGER NOT NULL,
            type TEXT NOT NULL,
            status TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            inline_work_output INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE IF NOT EXISTS orchestration_v2_turn_item_positions (
            thread_id TEXT NOT NULL,
            turn_item_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            PRIMARY KEY (thread_id, turn_item_id),
            UNIQUE (thread_id, ordinal)
         );
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_thread_item_counts (
            thread_id TEXT PRIMARY KEY,
            item_count INTEGER NOT NULL
         );
         CREATE TABLE IF NOT EXISTS orchestration_v2_projection_provider_threads (
            provider_thread_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            owner_node_id TEXT,
            provider TEXT NOT NULL,
            provider_session_id TEXT NOT NULL,
            status TEXT NOT NULL,
            first_run_ordinal INTEGER NOT NULL,
            last_run_ordinal INTEGER NOT NULL,
            updated_at TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            driver TEXT,
            provider_instance_id TEXT
         );",
    )
    .unwrap();
    conn.execute(
        "INSERT OR REPLACE INTO projection_projects (
            project_id, title, workspace_root, scripts_json, created_at, updated_at,
            deleted_at, auto_pull, has_custom_title, tracked_folders_json
         ) VALUES (?1, 'repo', ?2, '[]', '2026-12-01T10:00:00.000Z', '2026-12-01T10:00:00.000Z', NULL, 0, 0, '[]')",
        rusqlite::params![project_id, workspace_root],
    )
    .unwrap();
}

fn seed_canonical_session(
    store: &mut EventStore,
    sid: &str,
    title: &str,
    cwd: &str,
    u: &str,
    a: &str,
) {
    let mut p0 = BTreeMap::new();
    p0.insert("title".into(), Value::String(title.into()));
    p0.insert("cwd".into(), Value::String(cwd.into()));
    p0.insert("source_harness".into(), Value::String("claude-code".into()));
    store
        .append_next(EventDraft {
            event_id: format!("{sid}-ev0"),
            session_id: sid.into(),
            actor_id: "test:seed".into(),
            fencing_token: "1".into(),
            event_type: "session.created".into(),
            recorded_at: "2026-12-01T11:00:00.000Z".into(),
            payload: p0,
        })
        .unwrap();

    let mut p1 = BTreeMap::new();
    p1.insert("role".into(), Value::String("user".into()));
    p1.insert("text".into(), Value::String(u.into()));
    p1.insert("source_harness".into(), Value::String("claude-code".into()));
    store
        .append_next(EventDraft {
            event_id: format!("{sid}-ev1"),
            session_id: sid.into(),
            actor_id: "test:seed".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-12-01T11:00:05.000Z".into(),
            payload: p1,
        })
        .unwrap();

    let mut p2 = BTreeMap::new();
    p2.insert("role".into(), Value::String("assistant".into()));
    p2.insert("text".into(), Value::String(a.into()));
    p2.insert("source_harness".into(), Value::String("claude-code".into()));
    store
        .append_next(EventDraft {
            event_id: format!("{sid}-ev2"),
            session_id: sid.into(),
            actor_id: "test:seed".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-12-01T11:00:10.000Z".into(),
            payload: p2,
        })
        .unwrap();
}

// ── Test 1: Deterministic Pure-Rust Guard, Concurrency, Schema, & Resource Plane E2E ──

#[test]
fn antigravity_and_t3code_guards_schema_concurrency_and_resources_e2e() {
    let tmp = TempDirGuard::new("nxm-ag-t3-guards");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let repo_str = repo.to_string_lossy().into_owned();
    let repo_real = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let db_path = tmp.path().join("canonical.sqlite");
    let mut store = EventStore::open(&db_path).unwrap();
    let now_ms = 1_764_600_000_000i64;

    // Seed canonical session + real Claude JSONL sibling so T3 Code auto-links provider_threads!
    let sid = "sess-guard-001";
    let claude_uuid = "11111111-2222-4333-8444-555555555555";
    seed_canonical_session(
        &mut store,
        sid,
        "Guard & Resource Verification",
        &repo_str,
        "Remember GUARD_CANARY_ALPHA for Antigravity and T3 Code.",
        "Stored GUARD_CANARY_ALPHA safely.",
    );
    let claude_jsonl = home
        .join(".claude")
        .join("projects")
        .join("-repo")
        .join(format!("{claude_uuid}.jsonl"));
    store
        .project_to_claude_code(sid, claude_uuid, &claude_jsonl, &repo_str, now_ms)
        .unwrap();

    // ── 1. Antigravity Active-Run Guard (`CASCADE_RUN_STATUS_RUNNING`) + summaries.db Mirror ──
    let ag_root = home.join(".gemini").join("antigravity");
    let ag_summaries = ag_root.join("conversation_summaries.db");
    init_real_antigravity_summaries_db(&ag_summaries);
    let ag_conv_id = "ag-conv-busy-1";
    let ag_transcript = ag_root
        .join("brain")
        .join(ag_conv_id)
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    fs::create_dir_all(ag_transcript.parent().unwrap()).unwrap();
    fs::write(&ag_transcript, "{\"sentinel\":\"untouched\"}\n").unwrap();

    // Mark conversation RUNNING in Antigravity's conversation_summaries.db
    {
        let conn = Connection::open(&ag_summaries).unwrap();
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, status, last_user_input_time, not_fully_idle
             ) VALUES (?1, 'Live Running Conv', '', 1, '2026-12-01T11:00:00Z',
                       '[]', 'CASCADE_RUN_STATUS_RUNNING', '2026-12-01T11:00:00Z', 1)",
            [ag_conv_id],
        )
        .unwrap();
    }
    let err = store
        .project_to_antigravity(sid, ag_conv_id, &ag_transcript, &repo_str, now_ms)
        .expect_err("must refuse overwriting active CASCADE_RUN_STATUS_RUNNING conversation");
    assert!(
        matches!(err, StoreError::Conflict(_)),
        "expected Conflict for running Antigravity conv, got {err:?}"
    );
    assert_eq!(
        fs::read_to_string(&ag_transcript).unwrap(),
        "{\"sentinel\":\"untouched\"}\n",
        "existing Antigravity transcript must remain untouched on active-run conflict"
    );

    // Flip Antigravity status to IDLE -> projection succeeds & mirrors into conversation_summaries.db!
    {
        let conn = Connection::open(&ag_summaries).unwrap();
        conn.execute(
            "UPDATE conversation_summaries SET status = 'CASCADE_RUN_STATUS_IDLE', not_fully_idle = 0
             WHERE conversation_id = ?1",
            [ag_conv_id],
        )
        .unwrap();
    }
    store
        .project_to_antigravity(sid, ag_conv_id, &ag_transcript, &repo_str, now_ms + 1000)
        .expect("projection must succeed once Antigravity conversation is IDLE");
    {
        let conn = Connection::open(&ag_summaries).unwrap();
        let (title, steps, status): (String, i64, String) = conn
            .query_row(
                "SELECT title, step_count, status FROM conversation_summaries WHERE conversation_id = ?1",
                [ag_conv_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(title, "Guard & Resource Verification");
        assert_eq!(steps, 2);
        assert_eq!(status, "CASCADE_RUN_STATUS_IDLE");
    }

    // ── 2. T3 Code Active-Run Guard + Canonical Workspace Dedup + Native Provider Thread Link ──
    let t3_db = home.join(".t3").join("userdata").join("statev2.sqlite");
    // Deliberately store `/private/tmp/...` (canonicalized) in projection_projects while passing
    // `/tmp/...` to project_to_t3code -> MUST NOT create a duplicate project row!
    init_real_t3code_statev2_db(&t3_db, "proj-real-t3-01", &repo_real);
    let t3_tid = "t3-busy-thread-1";
    {
        let conn = Connection::open(&t3_db).unwrap();
        conn.execute(
            "INSERT INTO orchestration_v2_projection_runs (
                run_id, thread_id, ordinal, provider, provider_thread_id, status, requested_at, payload_json
             ) VALUES ('run-1', ?1, 1, 'claudeAgent', NULL, 'running', '2026-12-01T11:05:00Z', '{}')",
            [t3_tid],
        )
        .unwrap();
    }
    let t3_err = store
        .project_to_t3code(sid, t3_tid, &t3_db, &repo_str, now_ms)
        .expect_err("must refuse projecting into T3 Code thread with active running run");
    assert!(matches!(t3_err, StoreError::Conflict(_)));

    // Mark run completed -> projection succeeds cleanly!
    {
        let conn = Connection::open(&t3_db).unwrap();
        conn.execute(
            "UPDATE orchestration_v2_projection_runs SET status = 'completed' WHERE run_id = 'run-1'",
            [],
        )
        .unwrap();
    }
    store
        .project_to_t3code(sid, t3_tid, &t3_db, &repo_str, now_ms + 2000)
        .expect("projection must succeed once T3 Code run completes");

    // Verify exact T3 Code v0.1.13 Effect Schema, 1 single project (0 /tmp duplicate!), item_counts,
    // AND automatic `orchestration_v2_projection_provider_threads` binding to `claude_uuid`!
    {
        let conn = Connection::open(&t3_db).unwrap();
        let proj_cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM projection_projects", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            proj_cnt, 1,
            "macOS /tmp vs /private/tmp must not duplicate projection_projects"
        );

        let (pid, apt, pj_str): (String, Option<String>, String) = conn
            .query_row(
                "SELECT project_id, active_provider_thread_id, payload_json
                 FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                [t3_tid],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .unwrap();
        assert_eq!(pid, "proj-real-t3-01");
        let expected_pt_id = format!("provider-thread:nexus:{claude_uuid}");
        assert_eq!(apt.as_deref(), Some(expected_pt_id.as_str()));
        let pj: Value = serde_json::from_str(&pj_str).unwrap();
        assert!(pj.get("pullRequests").unwrap().is_array());
        assert!(pj.get("linkedPullRequest").is_none());
        assert_eq!(pj.get("titleRenamed").and_then(Value::as_bool), Some(true));
        assert!(pj.get("settledOverride").unwrap().is_null());

        let item_cnt: i64 = conn
            .query_row(
                "SELECT item_count FROM orchestration_v2_projection_thread_item_counts WHERE thread_id = ?1",
                [t3_tid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(item_cnt, 2);

        let pt_pj: String = conn
            .query_row(
                "SELECT payload_json FROM orchestration_v2_projection_provider_threads WHERE provider_thread_id = ?1",
                [&expected_pt_id],
                |r| r.get(0),
            )
            .unwrap();
        let pt_v: Value = serde_json::from_str(&pt_pj).unwrap();
        assert_eq!(
            pt_v.pointer("/nativeThreadRef/driver")
                .and_then(Value::as_str),
            Some("claudeAgent")
        );
        assert_eq!(
            pt_v.pointer("/nativeThreadRef/nativeId")
                .and_then(Value::as_str),
            Some(claude_uuid)
        );
        assert_eq!(
            pt_v.pointer("/nativeThreadRef/strength")
                .and_then(Value::as_str),
            Some("strong")
        );
    }

    // Same-store ingest immediately after projection MUST hit echo-loop immunity (`echo_skipped=true`),
    // while a fresh read-only observer store MUST cleanly ingest all turns from `statev2.sqlite`!
    let ing_echo = store
        .ingest_t3code_thread(
            "sess-t3-ro-check",
            t3_tid,
            &t3_db,
            None,
            now_ms + 2500,
            &OsProcessProbe,
        )
        .unwrap();
    assert!(
        ing_echo.echo_suppressed,
        "re-ingesting immediately projected T3 thread on same store must hit echo guard"
    );
    let mut ro_observer = EventStore::open(tmp.path().join("observer.sqlite")).unwrap();
    let ing_fresh = ro_observer
        .ingest_t3code_thread(
            "sess-t3-ro-check",
            t3_tid,
            &t3_db,
            None,
            now_ms + 2500,
            &OsProcessProbe,
        )
        .unwrap();
    assert!(
        ing_fresh.events_appended >= 2,
        "fresh observer read-only ingest must capture >=2 events, got {ing_fresh:?}"
    );

    // ── 3. Pre-Flight Schema Guard (Pass on valid + Clean Degrade on Mutated Future Schema) ──
    let ok_t3 = verify_external_sqlite_schema("t3code", &t3_db).unwrap();
    assert!(ok_t3.compatible, "real T3 schema must pass: {ok_t3:?}");
    let ok_ag = verify_external_sqlite_schema("antigravity", &ag_summaries).unwrap();
    assert!(
        ok_ag.compatible,
        "real Antigravity schema must pass: {ok_ag:?}"
    );

    let broken_t3_db = tmp.path().join("future_broken_t3.sqlite");
    {
        let conn = Connection::open(&broken_t3_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY);",
        )
        .unwrap();
    }
    let bad_t3 = verify_external_sqlite_schema("t3code", &broken_t3_db).unwrap();
    assert!(!bad_t3.compatible);
    assert!(!bad_t3.missing_tables.is_empty() || !bad_t3.missing_columns.is_empty());

    let broken_ag_root = tmp.path().join("broken_ag");
    let broken_ag_db = broken_ag_root.join("conversation_summaries.db");
    fs::create_dir_all(&broken_ag_root).unwrap();
    {
        let conn = Connection::open(&broken_ag_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE conversation_summaries (conversation_id TEXT PRIMARY KEY);",
        )
        .unwrap();
    }
    let bad_ag = verify_external_sqlite_schema("antigravity", &broken_ag_db).unwrap();
    assert!(!bad_ag.compatible);
    assert!(!bad_ag.missing_columns.is_empty());

    let probe_state = Arc::new(Mutex::new(HashSet::<String>::new()));
    let gui_probe = ToggleGuiProbe {
        running_harnesses: Arc::clone(&probe_state),
    };
    let degraded_t3 = store
        .project_harness_session_guarded(
            sid,
            "t3code",
            "t3-broken-1",
            &broken_t3_db,
            None,
            &repo_str,
            now_ms + 3000,
            &gui_probe,
        )
        .unwrap();
    assert!(
        matches!(degraded_t3, GuardedProjectOutcome::Deferred { ref reason, .. } if reason.contains("Pre-flight schema guard")),
        "expected schema_guard degradation for broken T3 DB, got {degraded_t3:?}"
    );
    let broken_ag_transcript = broken_ag_root
        .join("brain")
        .join("ag-broken-1")
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let degraded_ag = store
        .project_harness_session_guarded(
            sid,
            "antigravity",
            "ag-broken-1",
            &broken_ag_transcript,
            None,
            &repo_str,
            now_ms + 3001,
            &gui_probe,
        )
        .unwrap();
    assert!(
        matches!(degraded_ag, GuardedProjectOutcome::Deferred { ref reason, .. } if reason.contains("Pre-flight schema guard")),
        "expected schema_guard degradation for broken Antigravity DB, got {degraded_ag:?}"
    );
    assert!(
        !broken_ag_transcript.exists(),
        "broken Antigravity schema must block transcript mutation before writing"
    );

    // ── 4. Running-GUI Defer Guard & Flush for BOTH Antigravity & T3 Code ──
    let sid_gui = "sess-gui-defer-002";
    seed_canonical_session(
        &mut store,
        sid_gui,
        "GUI Defer Session",
        &repo_str,
        "Defer while Antigravity & T3 Code GUIs are open.",
        "Deferred safely until GUIs close.",
    );
    {
        let mut set = probe_state.lock().unwrap();
        set.insert("antigravity".into());
        set.insert("t3code".into());
    }
    let ag_defer_tr = ag_root
        .join("brain")
        .join("ag-defer-2")
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    let out_ag = store
        .project_harness_session_guarded(
            sid_gui,
            "antigravity",
            "ag-defer-2",
            &ag_defer_tr,
            None,
            &repo_str,
            now_ms + 4000,
            &gui_probe,
        )
        .unwrap();
    assert!(
        matches!(out_ag, GuardedProjectOutcome::Deferred { ref reason, .. } if reason == "gui_running")
    );
    assert!(!ag_defer_tr.exists());

    let out_t3 = store
        .project_harness_session_guarded(
            sid_gui,
            "t3code",
            "t3-defer-2",
            &t3_db,
            None,
            &repo_str,
            now_ms + 4001,
            &gui_probe,
        )
        .unwrap();
    assert!(
        matches!(out_t3, GuardedProjectOutcome::Deferred { ref reason, .. } if reason == "gui_running")
    );

    // Close GUIs -> flush deferred projections!
    probe_state.lock().unwrap().clear();
    let flush_rep = store
        .flush_deferred_projections(now_ms + 5000, &gui_probe)
        .unwrap();
    assert!(
        flush_rep.flushed >= 2,
        "expected both antigravity and t3code deferred projections to flush: {flush_rep:?}"
    );
    assert!(
        ag_defer_tr.is_file(),
        "flushed Antigravity transcript must exist"
    );
    {
        let conn = Connection::open(&t3_db).unwrap();
        let exists: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM orchestration_v2_projection_threads WHERE thread_id = 't3-defer-2'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            exists, 1,
            "flushed T3 Code thread must exist in statev2.sqlite"
        );
    }

    // ── 5. Unified Resource Plane: Standalone + T3-Embedded Antigravity + T3 Code + Secret Stripping + Concurrency ──
    let t3_ag_profile = home
        .join(".t3")
        .join("userdata")
        .join("providers")
        .join("antigravity")
        .join("deadbeef0123456789abcdef");
    fs::create_dir_all(t3_ag_profile.join("config").join("skills")).unwrap();
    fs::create_dir_all(t3_ag_profile.join("antigravity-acp").join("brain")).unwrap();

    // Seed pre-existing unrelated settings in standalone Antigravity, T3-embedded Antigravity, and T3 Code!
    fs::create_dir_all(&ag_root).unwrap();
    fs::write(
        ag_root.join("mcp_config.json"),
        json!({"unrelatedStandaloneKey": "keep-me-1", "mcpServers": {}}).to_string(),
    )
    .unwrap();
    fs::write(
        t3_ag_profile.join("config").join("mcp_config.json"),
        json!({"unrelatedT3AgKey": "keep-me-2", "mcpServers": {}}).to_string(),
    )
    .unwrap();
    fs::create_dir_all(home.join(".t3")).unwrap();
    fs::write(
        home.join(".t3").join("settings.json"),
        json!({"theme": "midnight", "mcpServers": {}}).to_string(),
    )
    .unwrap();

    // Author a Skill with binary asset + MCP with raw fake secret + Rule in Claude Code!
    let claude_skill = home
        .join(".claude")
        .join("skills")
        .join("shared-deploy-skill");
    fs::create_dir_all(claude_skill.join("assets")).unwrap();
    fs::write(
        claude_skill.join("SKILL.md"),
        "---\nname: shared-deploy-skill\ndescription: Cross-harness skill with binary asset\n---\n# Deploy\nRun checks.\n",
    )
    .unwrap();
    let bin_blob: Vec<u8> = (0u8..=255u8).cycle().take(4096).collect();
    let bin_sha = sha256_bytes(&bin_blob);
    fs::write(claude_skill.join("assets").join("logo.bin"), &bin_blob).unwrap();

    let fake_secret = "sk-ant-api03-TESTSECRETVALUE1234567890ABCDEF";
    fs::create_dir_all(home.join(".claude")).unwrap();
    fs::write(
        home.join(".claude").join("settings.json"),
        json!({
            "mcpServers": {
                "nexus-demo-mcp": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-memory"],
                    "env": {
                        "ANTHROPIC_API_KEY": fake_secret,
                        "SAFE_MODE": "strict"
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        home.join(".claude").join("CLAUDE.md"),
        "# Universal Engineering Rules\nAlways preserve deterministic zero-secret sync.\n",
    )
    .unwrap();

    // Also author a Skill directly inside T3-embedded Antigravity profile -> must reverse-sync!
    let t3ag_skill = t3_ag_profile
        .join("config")
        .join("skills")
        .join("t3ag-origin-skill");
    fs::create_dir_all(&t3ag_skill).unwrap();
    fs::write(
        t3ag_skill.join("SKILL.md"),
        "---\nname: t3ag-origin-skill\ndescription: Authored inside T3-embedded Antigravity\n---\n# T3-AG Skill\n",
    )
    .unwrap();

    // Register user-scope resource watch root across Claude Code + Antigravity + T3 Code
    let canon_skills = tmp.path().join("canonical_skills");
    store
        .register_resource_watch_root(
            "res-user-ag-t3",
            "user",
            "",
            &home,
            &canon_skills,
            &["claude-code".into(), "antigravity".into(), "t3code".into()],
            true,
            true,
            true,
            now_ms + 6000,
        )
        .unwrap();

    // Spawn concurrent readers reading MCP JSON configs while watch-tick performs atomic live sync!
    let stop_readers = Arc::new(AtomicBool::new(false));
    let reader_paths = vec![
        ag_root.join("mcp_config.json"),
        t3_ag_profile.join("config").join("mcp_config.json"),
        home.join(".t3").join("settings.json"),
    ];
    let reader_handles: Vec<_> = reader_paths
        .into_iter()
        .map(|p| {
            let stop = Arc::clone(&stop_readers);
            thread::spawn(move || {
                let mut reads = 0usize;
                while !stop.load(Ordering::Relaxed) {
                    if let Ok(raw) = fs::read_to_string(&p) {
                        let parsed: Value = serde_json::from_str(&raw)
                            .expect("concurrent reader must never observe torn/partial JSON");
                        assert!(parsed.is_object());
                        reads += 1;
                    }
                    thread::yield_now();
                }
                reads
            })
        })
        .collect();

    let tick1 = store
        .run_watch_tick(true, now_ms + 7000, &OsProcessProbe)
        .unwrap();
    assert!(tick1.resource_skills_synced >= 1);
    assert!(tick1.resource_mcp_synced >= 1);
    assert!(tick1.resource_rules_synced >= 1);

    // Second tick must hit O(1) unchanged skip (ZERO echo churn!)
    let tick2 = store
        .run_watch_tick(true, now_ms + 8000, &OsProcessProbe)
        .unwrap();
    assert_eq!(tick2.resource_skills_synced, 0);
    assert_eq!(tick2.resource_mcp_synced, 0);
    assert_eq!(tick2.resource_rules_synced, 0);

    stop_readers.store(true, Ordering::Relaxed);
    for h in reader_handles {
        assert!(h.join().unwrap() > 0);
    }

    // Verify Skill + binary asset deployed as REGULAR FILES (NEVER symlinks!) to BOTH
    // standalone `~/.agents/skills` AND T3-embedded `<profile>/config/skills`!
    for dst_skill_root in [
        home.join(".agents").join("skills"),
        t3_ag_profile.join("config").join("skills"),
    ] {
        let dst_bin = dst_skill_root
            .join("shared-deploy-skill")
            .join("assets")
            .join("logo.bin");
        assert!(
            dst_bin.is_file(),
            "missing deployed binary asset at {}",
            dst_bin.display()
        );
        assert!(
            !fs::symlink_metadata(&dst_bin)
                .unwrap()
                .file_type()
                .is_symlink(),
            "Antigravity skill asset must NEVER be a symlink"
        );
        assert_eq!(sha256_bytes(&fs::read(&dst_bin).unwrap()), bin_sha);
    }
    // Verify T3-embedded Antigravity authored skill reverse-synced to Claude Code & ~/.agents/skills!
    assert!(home
        .join(".claude")
        .join("skills")
        .join("t3ag-origin-skill")
        .join("SKILL.md")
        .is_file());
    assert!(home
        .join(".agents")
        .join("skills")
        .join("t3ag-origin-skill")
        .join("SKILL.md")
        .is_file());

    // Verify MCP synced to standalone Antigravity, T3-embedded Antigravity, and T3 Code with
    // ZERO plaintext secret and preserved unrelated keys!
    for (cfg_path, keep_key, keep_val) in [
        (
            ag_root.join("mcp_config.json"),
            "unrelatedStandaloneKey",
            "keep-me-1",
        ),
        (
            t3_ag_profile.join("config").join("mcp_config.json"),
            "unrelatedT3AgKey",
            "keep-me-2",
        ),
        (home.join(".t3").join("settings.json"), "theme", "midnight"),
    ] {
        let raw = fs::read_to_string(&cfg_path).unwrap();
        assert!(
            !raw.contains(fake_secret),
            "SECURITY VIOLATION: plaintext secret leaked into {}",
            cfg_path.display()
        );
        let parsed: Value = serde_json::from_str(&raw).unwrap();
        assert_eq!(parsed.get(keep_key).and_then(Value::as_str), Some(keep_val));
        assert_eq!(
            parsed
                .pointer("/mcpServers/nexus-demo-mcp/env/ANTHROPIC_API_KEY")
                .and_then(Value::as_str),
            Some("${ANTHROPIC_API_KEY}")
        );
        assert_eq!(
            parsed
                .pointer("/mcpServers/nexus-demo-mcp/env/SAFE_MODE")
                .and_then(Value::as_str),
            Some("strict")
        );
    }

    // Verify Rules synced to standalone Antigravity, T3-embedded Antigravity `GEMINI.md`, and T3 Code `AGENTS.md`!
    for rpath in [
        ag_root.join("RULES.md"),
        t3_ag_profile.join("GEMINI.md"),
        home.join(".t3").join("AGENTS.md"),
    ] {
        let text = fs::read_to_string(&rpath).unwrap();
        assert!(
            text.contains("Universal Engineering Rules"),
            "missing rule at {}",
            rpath.display()
        );
    }

    // Verify clean removal propagates across BOTH standalone AND T3-embedded Antigravity + T3 Code!
    store
        .remove_skill_and_propagate("shared-deploy-skill", "user", "")
        .unwrap();
    assert!(!home
        .join(".agents")
        .join("skills")
        .join("shared-deploy-skill")
        .exists());
    assert!(!t3_ag_profile
        .join("config")
        .join("skills")
        .join("shared-deploy-skill")
        .exists());

    store
        .remove_mcp_and_propagate("nexus-demo-mcp", "user", "", now_ms + 9000)
        .unwrap();
    for cfg_path in [
        ag_root.join("mcp_config.json"),
        t3_ag_profile.join("config").join("mcp_config.json"),
        home.join(".t3").join("settings.json"),
    ] {
        let parsed: Value = serde_json::from_str(&fs::read_to_string(&cfg_path).unwrap()).unwrap();
        assert!(
            parsed.pointer("/mcpServers/nexus-demo-mcp").is_none(),
            "removed MCP server still present in {}",
            cfg_path.display()
        );
    }

    store
        .remove_rule_and_propagate("primary", "user", "")
        .unwrap();
    assert!(!ag_root.join("RULES.md").exists());
    assert!(!t3_ag_profile.join("GEMINI.md").exists());
    assert!(!home.join(".t3").join("AGENTS.md").exists());
}

// ── Test 2: Real Installed Binaries (`t3 v0.1.13`, `claude`, `codex`, `pi`) + Antigravity + ChatGPT Live Relay ──

struct MockLlmServer {
    port: u16,
    captured: Arc<Mutex<Vec<(String, String)>>>,
    stop: Arc<AtomicBool>,
    handle: Option<thread::JoinHandle<()>>,
}

impl MockLlmServer {
    fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind mock LLM port");
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let captured = Arc::new(Mutex::new(Vec::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let cap_c = Arc::clone(&captured);
        let stop_c = Arc::clone(&stop);

        let handle = thread::spawn(move || {
            while !stop_c.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let cap_req = Arc::clone(&cap_c);
                        thread::spawn(move || handle_mock_llm_conn(stream, cap_req));
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });

        Self {
            port,
            captured,
            stop,
            handle: Some(handle),
        }
    }

    fn base_url(&self) -> String {
        format!("http://127.0.0.1:{}", self.port)
    }

    fn snapshot_bodies(&self) -> Vec<(String, String)> {
        self.captured.lock().unwrap().clone()
    }
}

impl Drop for MockLlmServer {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        let _ = TcpStream::connect(("127.0.0.1", self.port));
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        }
    }
}

fn handle_mock_llm_conn(mut stream: TcpStream, captured: Arc<Mutex<Vec<(String, String)>>>) {
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let mut reader = BufReader::new(stream.try_clone().unwrap());
    let mut req_line = String::new();
    if reader.read_line(&mut req_line).unwrap_or(0) == 0 {
        return;
    }
    let path = req_line
        .split_whitespace()
        .nth(1)
        .unwrap_or("/")
        .to_string();
    let mut content_len = 0usize;
    let mut is_chunked = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" || line == "\n" {
            break;
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            content_len = v.trim().parse().unwrap_or(0);
        } else if lower.starts_with("transfer-encoding:") && lower.contains("chunked") {
            is_chunked = true;
        }
    }
    let mut body = Vec::new();
    if is_chunked {
        loop {
            let mut sz_line = String::new();
            if reader.read_line(&mut sz_line).unwrap_or(0) == 0 {
                break;
            }
            let sz = usize::from_str_radix(sz_line.trim(), 16).unwrap_or(0);
            if sz == 0 {
                let mut trail = String::new();
                let _ = reader.read_line(&mut trail);
                break;
            }
            let mut chunk = vec![0u8; sz];
            if reader.read_exact(&mut chunk).is_err() {
                break;
            }
            body.extend_from_slice(&chunk);
            let mut crlf = [0u8; 2];
            let _ = reader.read_exact(&mut crlf);
        }
    } else if content_len > 0 {
        body.resize(content_len, 0);
        let _ = reader.read_exact(&mut body);
    }
    let body_str = String::from_utf8_lossy(&body).into_owned();
    captured
        .lock()
        .unwrap()
        .push((path.clone(), body_str.clone()));

    let parsed: Value = serde_json::from_str(&body_str).unwrap_or(Value::Null);
    let wants_stream = parsed
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let model = parsed
        .get("model")
        .and_then(Value::as_str)
        .unwrap_or("claude-sonnet-5-5");

    // Detect which canary appeared in the incoming conversation history so the mock reply echoes it!
    let reply_text = if body_str.contains("T3_ORIGIN_CANARY_42") {
        "MOCK_ACK_T3_ORIGIN_CANARY_42"
    } else if body_str.contains("AG_ORIGIN_CANARY_77") && body_str.contains("CODEX_TURN2_CANARY_78")
    {
        "MOCK_ACK_AG_PLUS_CODEX_FULL_CHAIN"
    } else if body_str.contains("AG_ORIGIN_CANARY_77") {
        "MOCK_ACK_AG_ORIGIN_CANARY_77 CODEX_TURN2_CANARY_78"
    } else if body_str.contains("CGPT_ORIGIN_CANARY_99") {
        "MOCK_ACK_CGPT_ORIGIN_CANARY_99"
    } else if body_str.contains("CLAUDE_ORIGIN_CANARY_88") {
        "MOCK_ACK_CLAUDE_ORIGIN_CANARY_88"
    } else {
        "MOCK_GENERIC_ACK"
    };

    if path.contains("/v1/messages") {
        if wants_stream {
            let sse = format!(
                "event: message_start\ndata: {}\n\n\
                 event: content_block_start\ndata: {}\n\n\
                 event: content_block_delta\ndata: {}\n\n\
                 event: content_block_stop\ndata: {}\n\n\
                 event: message_delta\ndata: {}\n\n\
                 event: message_stop\ndata: {}\n\n",
                json!({"type":"message_start","message":{"id":"msg_mock_1","type":"message","role":"assistant","model":model,"content":[],"stop_reason":Value::Null,"usage":{"input_tokens":16,"output_tokens":1}}}),
                json!({"type":"content_block_start","index":0,"content_block":{"type":"text","text":""}}),
                json!({"type":"content_block_delta","index":0,"delta":{"type":"text_delta","text":reply_text}}),
                json!({"type":"content_block_stop","index":0}),
                json!({"type":"message_delta","delta":{"stop_reason":"end_turn"},"usage":{"output_tokens":8}}),
                json!({"type":"message_stop"}),
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
            );
            let _ = stream.write_all(resp.as_bytes());
        } else {
            let out = json!({
                "id": "msg_mock_1",
                "type": "message",
                "role": "assistant",
                "model": model,
                "content": [{"type": "text", "text": reply_text}],
                "stop_reason": "end_turn",
                "usage": {"input_tokens": 16, "output_tokens": 8}
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    } else if path.contains("/responses") {
        // OpenAI Responses API SSE for Codex CLI
        let resp_id = "resp_mock_1";
        let item_id = "msg_mock_oa_1";
        let sse = format!(
            "event: response.created\ndata: {}\n\n\
             event: response.output_item.added\ndata: {}\n\n\
             event: response.output_text.delta\ndata: {}\n\n\
             event: response.output_text.done\ndata: {}\n\n\
             event: response.output_item.done\ndata: {}\n\n\
             event: response.completed\ndata: {}\n\n",
            json!({"type":"response.created","response":{"id":resp_id,"status":"in_progress","output":[]}}),
            json!({"type":"response.output_item.added","output_index":0,"item":{"id":item_id,"type":"message","role":"assistant","status":"in_progress","content":[]}}),
            json!({"type":"response.output_text.delta","item_id":item_id,"output_index":0,"content_index":0,"delta":reply_text}),
            json!({"type":"response.output_text.done","item_id":item_id,"output_index":0,"content_index":0,"text":reply_text}),
            json!({"type":"response.output_item.done","output_index":0,"item":{"id":item_id,"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":reply_text}]}}),
            json!({"type":"response.completed","response":{"id":resp_id,"status":"completed","output":[{"id":item_id,"type":"message","role":"assistant","status":"completed","content":[{"type":"output_text","text":reply_text}]}],"usage":{"input_tokens":20,"output_tokens":10,"total_tokens":30}}}),
        );
        let resp = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n\r\n{sse}"
        );
        let _ = stream.write_all(resp.as_bytes());
    } else if path.contains("/chat/completions") {
        if wants_stream {
            let sse = format!(
                "data: {}\n\ndata: {}\n\ndata: [DONE]\n\n",
                json!({"id":"chatcmpl_1","object":"chat.completion.chunk","created":1764600000,"model":model,"choices":[{"index":0,"delta":{"role":"assistant","content":reply_text},"finish_reason":Value::Null}]}),
                json!({"id":"chatcmpl_1","object":"chat.completion.chunk","created":1764600000,"model":model,"choices":[{"index":0,"delta":{},"finish_reason":"stop"}]}),
            );
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{sse}"
            );
            let _ = stream.write_all(resp.as_bytes());
        } else {
            let out = json!({
                "id": "chatcmpl_1",
                "object": "chat.completion",
                "created": 1764600000,
                "model": model,
                "choices": [{"index": 0, "message": {"role": "assistant", "content": reply_text}, "finish_reason": "stop"}],
                "usage": {"prompt_tokens": 12, "completion_tokens": 6, "total_tokens": 18}
            })
            .to_string();
            let resp = format!(
                "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{out}",
                out.len()
            );
            let _ = stream.write_all(resp.as_bytes());
        }
    } else {
        let _ = stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}");
    }
    let _ = stream.flush();
}

fn spawn_t3_serve(t3_base: &Path, repo: &Path, port: u16, envs: &[(&str, String)]) -> ChildGuard {
    let mut cmd = Command::new("t3");
    cmd.args([
        "serve",
        "--mode",
        "desktop",
        "--base-dir",
        &t3_base.to_string_lossy(),
        "--host",
        "127.0.0.1",
        "--port",
        &port.to_string(),
        "--no-browser",
        &repo.to_string_lossy(),
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::null())
    .stderr(Stdio::null());
    for (k, v) in envs {
        cmd.env(k, v);
    }
    let child = cmd.spawn().expect("spawn real t3 serve");
    let guard = ChildGuard::new(child);
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(15) {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            let ready = Command::new("t3")
                .args([
                    "thread",
                    "list",
                    "--base-dir",
                    &t3_base.to_string_lossy(),
                    "--project",
                    &repo.to_string_lossy(),
                    "--json",
                ])
                .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
                .stdin(Stdio::null())
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .map(|s| s.success())
                .unwrap_or(false);
            if ready {
                return guard;
            }
        }
        thread::sleep(Duration::from_millis(150));
    }
    panic!("t3 serve did not become RPC-ready on port {port} within 15s");
}

#[test]
fn real_t3_v0_1_13_antigravity_chatgpt_claude_codex_pi_live_relay_e2e() {
    if !cli_available("t3")
        || !cli_available("claude")
        || !cli_available("codex")
        || !cli_available("pi")
    {
        eprintln!(
            "Skipping real_t3_v0_1_13_antigravity_chatgpt_claude_codex_pi_live_relay_e2e: required CLI missing"
        );
        return;
    }
    if !is_macos_keychain_responsive() {
        eprintln!("Skipping real CLI test: macOS Keychain is locked");
        return;
    }

    let mock = MockLlmServer::start();
    let api_base = mock.base_url();

    let tmp = TempDirGuard::new("nxm-t3ag-live");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let t3_base = home.join(".t3");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&t3_base).unwrap();
    assert!(Command::new("git")
        .args(["init", "-q"])
        .current_dir(&repo)
        .status()
        .unwrap()
        .success());
    let repo_real = fs::canonicalize(&repo).unwrap();
    let repo_real_str = repo_real.to_string_lossy().into_owned();
    let home_str = home.to_string_lossy().into_owned();

    // Configure isolated Codex + Pi settings pointing strictly at our 127.0.0.1 Mock LLM API!
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::write(
        home.join(".codex").join("config.toml"),
        format!(
            "model = \"gpt-5.4\"\nmodel_provider = \"mock\"\n\n[model_providers.mock]\nname = \"Mock\"\nbase_url = \"{api_base}/v1\"\nwire_api = \"responses\"\nenv_key = \"OPENAI_API_KEY\"\n"
        ),
    )
    .unwrap();
    fs::create_dir_all(home.join(".pi").join("agent")).unwrap();
    fs::write(
        home.join(".pi").join("agent").join("models.json"),
        json!({
            "providers": {
                "mock": {
                    "baseUrl": format!("{api_base}/v1"),
                    "api": "openai-completions",
                    "apiKey": "OPENAI_API_KEY",
                    "models": [{
                        "id": "mock-model",
                        "name": "Mock Model",
                        "reasoning": false,
                        "input": ["text"],
                        "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0},
                        "contextWindow": 128000,
                        "maxTokens": 4096
                    }]
                }
            }
        })
        .to_string(),
    )
    .unwrap();

    let envs: Vec<(&str, String)> = vec![
        ("HOME", home_str.clone()),
        ("ANTHROPIC_BASE_URL", api_base.clone()),
        ("ANTHROPIC_API_KEY", "sk-ant-mock-live-test".into()),
        ("ANTHROPIC_AUTH_TOKEN", "sk-ant-mock-live-test".into()),
        ("OPENAI_API_KEY", "sk-openai-mock-live-test".into()),
        ("OPENAI_BASE_URL", format!("{api_base}/v1")),
        (
            "PI_CODING_AGENT_DIR",
            home.join(".pi")
                .join("agent")
                .to_string_lossy()
                .into_owned(),
        ),
    ];

    // ── 1. Register project cleanly, boot REAL `t3 serve v0.1.13`, & start a real T3+Claude thread ──
    let add_out = Command::new("t3")
        .args([
            "project",
            "add",
            "--base-dir",
            &t3_base.to_string_lossy(),
            &repo.to_string_lossy(),
        ])
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .expect("t3 project add");
    assert!(
        add_out.status.success(),
        "t3 project add failed: stdout={} stderr={}",
        String::from_utf8_lossy(&add_out.stdout),
        String::from_utf8_lossy(&add_out.stderr)
    );

    let t3_port = free_loopback_port();
    let mut t3_srv = spawn_t3_serve(&t3_base, &repo, t3_port, &envs);

    let start_out = Command::new("t3")
        .args([
            "thread",
            "start",
            "--base-dir",
            &t3_base.to_string_lossy(),
            "--title",
            "Real T3 Origin",
            "--provider",
            "claudeAgent",
            "--model",
            "claude-sonnet-5-5",
            "--wait",
            "--json",
            &repo.to_string_lossy(),
            "Remember T3_ORIGIN_CANARY_42 for live cross-harness relay.",
        ])
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .expect("t3 thread start");
    assert!(
        start_out.status.success(),
        "t3 thread start failed: stdout={} stderr={}",
        String::from_utf8_lossy(&start_out.stdout),
        String::from_utf8_lossy(&start_out.stderr)
    );
    let start_json: Value =
        serde_json::from_slice(&start_out.stdout).expect("parse t3 thread start JSON");
    let t3_origin_tid = start_json
        .get("threadId")
        .or_else(|| start_json.pointer("/thread/id"))
        .and_then(Value::as_str)
        .expect("threadId in t3 thread start output")
        .to_string();

    // Stop `t3 serve` cleanly before Nexus mesh projection writes to `statev2.sqlite`
    t3_srv.stop();

    // ── 2. Seed real T3-embedded Antigravity transcript (with <t3_code_instructions> wrapper),
    //       real-schema standalone Antigravity summaries DB, and a standalone Claude Code JSONL!
    let ag_summaries = home
        .join(".gemini")
        .join("antigravity")
        .join("conversation_summaries.db");
    init_real_antigravity_summaries_db(&ag_summaries);

    let t3ag_conv_id = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let t3ag_dir = home
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join(t3ag_conv_id);
    fs::create_dir_all(t3ag_dir.join(".system_generated").join("logs")).unwrap();
    fs::write(
        t3ag_dir.join("metadata.json"),
        json!({"conversation_id": t3ag_conv_id, "title": "Antigravity Origin Session", "workspace": repo_real_str}).to_string(),
    )
    .unwrap();
    let ag_wrapped_user = "<USER_REQUEST>\n<t3_code_instructions>\n## T3 Code boilerplate that must be stripped cleanly!\n</t3_code_instructions>\n<user_request>\nRemember AG_ORIGIN_CANARY_77 from Antigravity ACP.\n</user_request>\n</USER_REQUEST>";
    let ag_lines = format!(
        "{}\n{}\n",
        json!({"step_index":0,"type":"USER_INPUT","created_at":"2026-12-01T10:10:00.000Z","source":"user","status":"DONE","content":ag_wrapped_user}),
        json!({"step_index":1,"type":"PLANNER_RESPONSE","created_at":"2026-12-01T10:10:05.000Z","source":"planner","status":"DONE","content":"Stored AG_ORIGIN_CANARY_77 in Antigravity."}),
    );
    fs::write(
        t3ag_dir
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl"),
        ag_lines,
    )
    .unwrap();
    {
        let conn = Connection::open(&ag_summaries).unwrap();
        let ws_uri = format!("file://{repo_real_str}");
        let raw_sum = nexus_memory_system_core::antigravity_native::encode_raw_summary_blob(
            "Antigravity Origin Session",
            2,
            1_764_583_800_000,
            1_764_583_805_000,
            1_764_583_800_000,
            0,
            t3ag_conv_id,
            &ws_uri,
            &[],
        );
        conn.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, status, source, project_id, agent_name,
                parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                app_data_dir, raw_summary, group_id
             ) VALUES (?1, 'Antigravity Origin Session', 'Remember AG_ORIGIN_CANARY_77', 2, '2026-12-01 10:10:05.000000+00:00',
                       ?2, 'CASCADE_RUN_STATUS_IDLE', '', '', '', '', 0, '', '', 0, 0,
                       '2026-12-01 10:10:00.000000+00:00', 0, 'antigravity', ?3, '')",
            rusqlite::params![t3ag_conv_id, serde_json::to_string(&vec![ws_uri]).unwrap(), raw_sum],
        )
        .unwrap();
    }

    let claude_origin_uuid = "22222222-3333-4444-8555-666666666666";
    let claude_slug = repo_real_str.replace('/', "-");
    let claude_origin_path = home
        .join(".claude")
        .join("projects")
        .join(&claude_slug)
        .join(format!("{claude_origin_uuid}.jsonl"));
    fs::create_dir_all(claude_origin_path.parent().unwrap()).unwrap();
    let claude_origin_lines = format!(
        "{}\n{}\n",
        json!({"type":"user","uuid":"u-orig-1","parentUuid":Value::Null,"isSidechain":false,"userType":"external","cwd":repo_real_str,"sessionId":claude_origin_uuid,"version":"2.1.333","timestamp":"2026-12-01T10:20:00.000Z","message":{"role":"user","content":"Remember CLAUDE_ORIGIN_CANARY_88 for T3 Code native resume."}}),
        json!({"type":"assistant","uuid":"a-orig-1","parentUuid":"u-orig-1","isSidechain":false,"userType":"external","cwd":repo_real_str,"sessionId":claude_origin_uuid,"version":"2.1.333","timestamp":"2026-12-01T10:20:05.000Z","message":{"id":"msg_orig_1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Stored CLAUDE_ORIGIN_CANARY_88 safely."}],"stop_reason":"end_turn"}}),
    );
    fs::write(&claude_origin_path, claude_origin_lines).unwrap();

    // ── 3. Open Nexus Store, validate Pre-Flight Schema Guards, cold-import ChatGPT, & run Mesh Tick #1 ──
    let nx_db = tmp.path().join("canonical.sqlite");
    let t3_db = t3_base.join("userdata").join("statev2.sqlite");
    assert!(
        verify_external_sqlite_schema("t3code", &t3_db)
            .unwrap()
            .compatible
    );
    assert!(
        verify_external_sqlite_schema("antigravity", &ag_summaries)
            .unwrap()
            .compatible
    );

    let mut store = EventStore::open(&nx_db).unwrap();
    let now_ms = 1_764_610_000_000i64;
    // Cold-imported ChatGPT session (same canonical representation produced by `live_bridge.py` + `chatgpt.py`)
    seed_canonical_session(
        &mut store,
        "cgpt-live-001",
        "ChatGPT Export Session",
        &repo_real_str,
        "Remember CGPT_ORIGIN_CANARY_99 from ChatGPT export.",
        "Stored CGPT_ORIGIN_CANARY_99 from ChatGPT.",
    );

    store
        .register_session_watch_mesh(
            "mesh-all-6",
            &home,
            Some(&repo_real),
            "proj-live-6",
            &[
                "t3code".into(),
                "claude-code".into(),
                "antigravity".into(),
                "codex".into(),
                "pi".into(),
            ],
            true,
            now_ms,
        )
        .unwrap();

    // Also project the cold-imported ChatGPT session into all 5 live harnesses via mesh!
    let cgpt_pi_path = home
        .join(".pi")
        .join("agent")
        .join("sessions")
        .join(&claude_slug)
        .join("cgpt-live-001.jsonl");
    store
        .project_to_pi(
            "cgpt-live-001",
            "cgpt-live-001",
            &cgpt_pi_path,
            &repo_real_str,
            now_ms,
        )
        .unwrap();
    let cgpt_claude_uuid = "33333333-4444-4555-8666-777777777777";
    let cgpt_claude_path = home
        .join(".claude")
        .join("projects")
        .join(&claude_slug)
        .join(format!("{cgpt_claude_uuid}.jsonl"));
    store
        .project_to_claude_code(
            "cgpt-live-001",
            cgpt_claude_uuid,
            &cgpt_claude_path,
            &repo_real_str,
            now_ms,
        )
        .unwrap();
    store
        .project_to_t3code(
            "cgpt-live-001",
            "cgpt-live-001",
            &t3_db,
            &repo_real_str,
            now_ms,
        )
        .unwrap();
    let cgpt_ag_path = home
        .join(".gemini")
        .join("antigravity")
        .join("brain")
        .join("cgpt-live-001")
        .join(".system_generated")
        .join("logs")
        .join("transcript.jsonl");
    store
        .project_to_antigravity(
            "cgpt-live-001",
            "cgpt-live-001",
            &cgpt_ag_path,
            &repo_real_str,
            now_ms,
        )
        .unwrap();

    let tick1 = store
        .run_watch_tick(true, now_ms + 1000, &OsProcessProbe)
        .unwrap();
    assert_eq!(tick1.conflicts_quarantined, 0);

    // Verify Bug #11 FIXED: EXACTLY 4 canonical sessions (T3+Claude unified into 1, ZERO duplicate split!)
    let sessions = store.list_all_sessions(20).unwrap();
    assert_eq!(
        sessions.len(),
        4,
        "expected exactly 4 unified canonical sessions (T3+Claude unified, AG, Claude, ChatGPT), got {sessions:?}"
    );
    assert!(
        store
            .search_sessions_fts("t3_code_instructions", None, 10)
            .unwrap()
            .is_empty(),
        "Antigravity <t3_code_instructions> boilerplate must be stripped cleanly!"
    );
    assert!(
        !store
            .search_sessions_fts("AG_ORIGIN_CANARY_77", None, 10)
            .unwrap()
            .is_empty(),
        "Antigravity real user request canary must be indexed cleanly!"
    );

    // Locate canonical session IDs for each of the 4 origins
    let ag_sid = store
        .search_sessions_fts("AG_ORIGIN_CANARY_77", None, 5)
        .unwrap()
        .first()
        .expect("AG session")
        .session_id
        .clone();
    let claude_sid = store
        .search_sessions_fts("CLAUDE_ORIGIN_CANARY_88", None, 5)
        .unwrap()
        .first()
        .expect("Claude origin session")
        .session_id
        .clone();

    // Verify Antigravity `conversation_summaries.db` mirrored projected sessions as IDLE
    {
        let conn = Connection::open(&ag_summaries).unwrap();
        let mut stmt = conn
            .prepare(
                "SELECT conversation_id, title, step_count, status, length(raw_summary) FROM conversation_summaries",
            )
            .unwrap();
        let rows: Vec<(String, String, i64, String, Option<i64>)> = stmt
            .query_map([], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?))
            })
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        let cnt = rows
            .iter()
            .filter(|r| r.3 == "CASCADE_RUN_STATUS_IDLE" && r.4.unwrap_or(0) > 0)
            .count();
        assert!(
            cnt >= 3,
            "expected >=3 IDLE rows in Antigravity conversation_summaries.db, got {cnt}; rows={rows:?}; sessions={sessions:?}; t3_origin_tid={t3_origin_tid}; ag_sid={ag_sid}; claude_sid={claude_sid}"
        );
    }

    // ── 4. Execute REAL Cross-Harness Continuations (Claude resumes T3, Codex resumes AG, Pi resumes ChatGPT) ──
    let t3_canon_sid = store
        .resolve_canonical_session_id("t3code", &t3_origin_tid)
        .unwrap();
    let t3_claude_binding = store
        .get_binding(&t3_canon_sid, "claude-code")
        .unwrap()
        .expect("T3-origin thread must be unified with its claude-code binding");
    let before_claude = mock.snapshot_bodies().len();
    let claude_res = Command::new("claude")
        .args([
            "--resume",
            &t3_claude_binding.native_session_id,
            "-p",
            "Confirm T3_ORIGIN_CANARY_42 from Claude CLI.",
            "--output-format",
            "json",
        ])
        .current_dir(&repo_real)
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .expect("real claude --resume on T3-origin thread");
    assert!(
        claude_res.status.success(),
        "claude --resume failed: {}",
        String::from_utf8_lossy(&claude_res.stderr)
    );
    let claude_reqs: String = mock.snapshot_bodies()[before_claude..]
        .iter()
        .map(|(_, b)| b.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        claude_reqs.contains("T3_ORIGIN_CANARY_42"),
        "real Claude Code resume must carry Turn 1 T3_ORIGIN_CANARY_42 to Mock Anthropic API!"
    );

    let ag_codex_binding = store
        .get_binding(&ag_sid, "codex")
        .unwrap()
        .expect("AG-origin session must have a projected Codex binding");
    let before_codex = mock.snapshot_bodies().len();
    let codex_res = Command::new("codex")
        .args([
            "exec",
            "resume",
            &ag_codex_binding.native_session_id,
            "Confirm AG_ORIGIN_CANARY_77 and append CODEX_TURN2_CANARY_78.",
            "--skip-git-repo-check",
        ])
        .current_dir(&repo_real)
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .expect("real codex exec resume on Antigravity-origin session");
    assert!(
        codex_res.status.success(),
        "codex exec resume failed: stdout={} stderr={}",
        String::from_utf8_lossy(&codex_res.stdout),
        String::from_utf8_lossy(&codex_res.stderr)
    );
    let codex_reqs: String = mock.snapshot_bodies()[before_codex..]
        .iter()
        .map(|(_, b)| b.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        codex_reqs.contains("AG_ORIGIN_CANARY_77"),
        "real Codex resume must carry Turn 1 AG_ORIGIN_CANARY_77!"
    );
    assert!(
        !codex_reqs.contains("t3_code_instructions"),
        "real Codex resume must receive ZERO Antigravity T3 boilerplate noise!"
    );

    let before_pi = mock.snapshot_bodies().len();
    let pi_res = Command::new("pi")
        .args([
            "--provider",
            "mock",
            "--model",
            "mock-model",
            "--session",
            &cgpt_pi_path.to_string_lossy(),
            "-p",
            "Confirm CGPT_ORIGIN_CANARY_99 from Pi CLI.",
        ])
        .current_dir(&repo_real)
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .expect("real pi --session on ChatGPT-origin session");
    assert!(
        pi_res.status.success(),
        "pi --session failed: {}",
        String::from_utf8_lossy(&pi_res.stderr)
    );
    let pi_reqs: String = mock.snapshot_bodies()[before_pi..]
        .iter()
        .map(|(_, b)| b.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        pi_reqs.contains("CGPT_ORIGIN_CANARY_99"),
        "real Pi resume must carry ChatGPT export CGPT_ORIGIN_CANARY_99!"
    );

    // ── 5. Watch-Tick #2: Ingest Turn 2 from Claude, Codex & Pi -> Project to T3 Code & Antigravity! ──
    let tick2 = store
        .run_watch_tick(true, now_ms + 5000, &OsProcessProbe)
        .unwrap();
    assert!(
        tick2.sessions_ingested >= 3,
        "expected >=3 sessions ingested on tick2, got {tick2:?}"
    );
    assert_eq!(tick2.conflicts_quarantined, 0);

    // ── 6. Reboot REAL `t3 serve v0.1.13`: Verify `list`, `show`, AND NATIVE ZERO-TOKEN `thread send`! ──
    let t3_port2 = free_loopback_port();
    let mut t3_srv2 = spawn_t3_serve(&t3_base, &repo, t3_port2, &envs);

    let list_out = Command::new("t3")
        .args([
            "thread",
            "list",
            "--base-dir",
            &t3_base.to_string_lossy(),
            "--project",
            &repo.to_string_lossy(),
            "--json",
        ])
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .expect("t3 thread list");
    assert!(list_out.status.success());
    let list_json: Value = serde_json::from_slice(&list_out.stdout).unwrap();
    let threads_arr = list_json
        .as_array()
        .or_else(|| list_json.get("threads").and_then(Value::as_array))
        .or_else(|| list_json.get("items").and_then(Value::as_array))
        .unwrap_or_else(|| panic!("unexpected t3 thread list JSON shape: {list_json}"));
    assert_eq!(
        threads_arr.len(),
        4,
        "real t3 thread list must return all 4 cross-harness threads: {list_json}"
    );

    // Verify `t3 thread show` natively decodes & displays ALL 4 threads with RC=0!
    for (tid, expected_needle) in [
        (t3_origin_tid.as_str(), "T3_ORIGIN_CANARY_42"),
        (ag_sid.as_str(), "CODEX_TURN2_CANARY_78"),
        ("cgpt-live-001", "CGPT_ORIGIN_CANARY_99"),
        (claude_sid.as_str(), "CLAUDE_ORIGIN_CANARY_88"),
    ] {
        let show_out = Command::new("t3")
            .args([
                "thread",
                "show",
                "--base-dir",
                &t3_base.to_string_lossy(),
                tid,
                "--messages",
                "20",
                "--json",
            ])
            .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
            .output()
            .expect("t3 thread show");
        assert!(
            show_out.status.success(),
            "t3 thread show failed on {tid}: {}",
            String::from_utf8_lossy(&show_out.stderr)
        );
        let stdout_s = String::from_utf8_lossy(&show_out.stdout);
        assert!(
            stdout_s.contains(expected_needle),
            "t3 thread show on {tid} missing expected canary '{expected_needle}'"
        );
    }

    // KILLER ZERO-TOKEN PROOF: `t3 thread send` on the Antigravity -> Codex -> T3 Code thread
    // MUST resume its linked Claude SDK session carrying BOTH Turn 1 (AG_ORIGIN_CANARY_77)
    // AND Turn 2 (CODEX_TURN2_CANARY_78) straight into Mock Anthropic `/v1/messages`!
    let before_t3_ag = mock.snapshot_bodies().len();
    let send_ag = Command::new("t3")
        .args([
            "thread",
            "send",
            "--base-dir",
            &t3_base.to_string_lossy(),
            &ag_sid,
            "Turn 3 from real T3 Code: verify both Antigravity Turn 1 and Codex Turn 2 memory!",
            "--wait",
            "--json",
        ])
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .expect("t3 thread send on AG+Codex projected thread");
    assert!(
        send_ag.status.success(),
        "t3 thread send on AG+Codex thread failed: stdout={} stderr={}",
        String::from_utf8_lossy(&send_ag.stdout),
        String::from_utf8_lossy(&send_ag.stderr)
    );
    let t3_ag_reqs: String = mock.snapshot_bodies()[before_t3_ag..]
        .iter()
        .map(|(_, b)| b.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        t3_ag_reqs.contains("AG_ORIGIN_CANARY_77") && t3_ag_reqs.contains("CODEX_TURN2_CANARY_78"),
        "REAL `t3 thread send` MUST carry BOTH Turn 1 (Antigravity) AND Turn 2 (Codex) into Anthropic /v1/messages via native Claude SDK resume!"
    );

    // Also verify `t3 thread send` on the Claude-origin projected thread carries CLAUDE_ORIGIN_CANARY_88!
    let before_t3_cl = mock.snapshot_bodies().len();
    let send_cl = Command::new("t3")
        .args([
            "thread",
            "send",
            "--base-dir",
            &t3_base.to_string_lossy(),
            &claude_sid,
            "Turn 2 from real T3 Code on Claude-origin thread.",
            "--wait",
            "--json",
        ])
        .envs(envs.iter().map(|(k, v)| (*k, v.as_str())))
        .output()
        .expect("t3 thread send on Claude-origin projected thread");
    assert!(
        send_cl.status.success(),
        "t3 thread send on Claude-origin thread failed: {}",
        String::from_utf8_lossy(&send_cl.stderr)
    );
    let t3_cl_reqs: String = mock.snapshot_bodies()[before_t3_cl..]
        .iter()
        .map(|(_, b)| b.as_str())
        .collect::<Vec<_>>()
        .join("\n");
    assert!(
        t3_cl_reqs.contains("CLAUDE_ORIGIN_CANARY_88"),
        "REAL `t3 thread send` on Claude-origin thread must carry CLAUDE_ORIGIN_CANARY_88!"
    );

    t3_srv2.stop();
}
