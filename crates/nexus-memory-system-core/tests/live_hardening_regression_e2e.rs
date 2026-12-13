//! Real-World Live Hardening Regression Suite (Bugs #13 through #19):
//! - Bug #13: Guarded live sibling projection & target-aware `OsGuiProcessProbe` + auto-flush
//! - Bug #14: Real OpenCode SQLite schema (`session`/`message`/`part`) compatibility
//! - Bug #15: Deferred projection cooldown (`is_deferred_recently` & `flush_deferred_projections_with_min_age`)
//! - Bug #16 & #17: Zero mid-turn sibling clobber while locked, zero false quarantine on paired
//!   T3 Code ↔ Claude turns, and clean T3 tool-wrapper prefix stripping in Claude ingest
//! - Bug #18: In-flight T3 Code run excluded from premature orphan mesh discovery & 1-session unification
//! - Bug #19: Warm-process live hot-sync delta injection (`sync_warm_process_delta`) with 0 cold-resume overhead

use nexus_memory_system_core::coordinator::{AcquireMode, AcquireRequest, ProcessLivenessProbe};
use nexus_memory_system_core::onboarding::{execute_zero_downtime_onboard, OnboardOptions};
use nexus_memory_system_core::runtime_guards::{
    verify_external_sqlite_schema, GuardedProjectOutcome, GuiProcessProbe, NoGuiRunningProbe,
};
use nexus_memory_system_core::store::{EventDraft, EventStore};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::PathBuf;
use std::time::{SystemTime, UNIX_EPOCH};

struct AlwaysAliveProbe;
impl ProcessLivenessProbe for AlwaysAliveProbe {
    fn is_process_alive(&self, _pid: u32, _tag: Option<&str>) -> bool {
        true
    }
}

struct MockGuiRunningProbe {
    running: bool,
}
impl GuiProcessProbe for MockGuiRunningProbe {
    fn is_gui_running(&self, _harness_id: &str) -> bool {
        self.running
    }
}

fn fresh_tmp_dir(tag: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("nxm-harden-{tag}-{}-{nonce}", std::process::id()));
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn make_t3_db(path: &std::path::Path) -> Connection {
    if let Some(p) = path.parent() {
        fs::create_dir_all(p).unwrap();
    }
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         CREATE TABLE projection_projects (
             project_id TEXT PRIMARY KEY,
             workspace_root TEXT NOT NULL,
             title TEXT NOT NULL,
             default_model_selection_json TEXT,
             scripts_json TEXT,
             auto_pull INTEGER NOT NULL DEFAULT 0,
             created_at TEXT,
             updated_at TEXT,
             deleted_at TEXT
         );
         CREATE TABLE orchestration_v2_projection_threads (
             thread_id TEXT PRIMARY KEY,
             project_id TEXT NOT NULL,
             title TEXT NOT NULL,
             payload_json TEXT NOT NULL,
             active_provider_thread_id TEXT,
             created_at TEXT,
             updated_at TEXT,
             deleted_at TEXT
         );
         CREATE TABLE orchestration_v2_projection_messages (
             message_id TEXT PRIMARY KEY,
             thread_id TEXT NOT NULL,
             role TEXT NOT NULL,
             streaming INTEGER NOT NULL DEFAULT 0,
             created_at TEXT,
             updated_at TEXT,
             payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_turn_items (
             turn_item_id TEXT PRIMARY KEY,
             thread_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL,
             type TEXT NOT NULL,
             created_at TEXT,
             payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_turn_item_positions (
             thread_id TEXT NOT NULL,
             turn_item_id TEXT NOT NULL,
             ordinal INTEGER NOT NULL,
             PRIMARY KEY(thread_id, turn_item_id)
         );
         CREATE TABLE orchestration_v2_projection_thread_item_counts (
             thread_id TEXT PRIMARY KEY,
             item_count INTEGER NOT NULL DEFAULT 0
         );
         CREATE TABLE orchestration_v2_projection_runs (
             run_id TEXT PRIMARY KEY,
             thread_id TEXT NOT NULL,
             status TEXT NOT NULL,
             payload_json TEXT
         );
         CREATE TABLE orchestration_v2_projection_provider_threads (
             id TEXT PRIMARY KEY,
             thread_id TEXT NOT NULL,
             provider TEXT NOT NULL,
             payload_json TEXT NOT NULL
         );",
    )
    .unwrap();
    conn
}

#[test]
fn bug14_opencode_real_session_message_part_schema_is_compatible_and_projectable() {
    let dir = fresh_tmp_dir("opencode");
    let oc_root = dir.join(".local/share/opencode");
    fs::create_dir_all(&oc_root).unwrap();
    let oc_db = oc_root.join("opencode.db");
    {
        let conn = Connection::open(&oc_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE project (id TEXT PRIMARY KEY, worktree TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE session (id TEXT PRIMARY KEY, project_id TEXT, slug TEXT, directory TEXT, title TEXT, version TEXT, time_created INTEGER, time_updated INTEGER);
             CREATE TABLE message (id TEXT PRIMARY KEY, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);
             CREATE TABLE part (id TEXT PRIMARY KEY, message_id TEXT, session_id TEXT, time_created INTEGER, time_updated INTEGER, data TEXT);",
        )
        .unwrap();
    }

    let status = verify_external_sqlite_schema("opencode", &oc_db).unwrap();
    assert!(
        status.compatible,
        "Real OpenCode session/message/part schema must pass pre-flight guard: {status:?}"
    );
    assert!(status.missing_tables.is_empty());
    assert!(status.missing_columns.is_empty());

    let mut store = EventStore::open_in_memory().unwrap();
    let now = 1_796_210_000_000i64;
    let mut p = BTreeMap::new();
    p.insert("role".into(), Value::String("user".into()));
    p.insert(
        "text".into(),
        Value::String("Verify OpenCode real schema projection".into()),
    );
    store
        .append_next(EventDraft {
            event_id: "ev-oc-1".into(),
            session_id: "sess-oc-1".into(),
            actor_id: "test".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-12-02T11:00:00Z".into(),
            payload: p,
        })
        .unwrap();

    let target_json = oc_root.join("storage/session/proj/ses_oc_real_01.json");
    let out = store
        .project_harness_session_guarded(
            "sess-oc-1",
            "opencode",
            "ses_oc_real_01",
            &target_json,
            None,
            dir.to_str().unwrap(),
            now,
            &NoGuiRunningProbe,
        )
        .unwrap();
    assert!(
        matches!(out, GuardedProjectOutcome::Projected { .. }),
        "Expected OpenCode real schema projection to succeed, got {out:?}"
    );

    let ro = Connection::open(&oc_db).unwrap();
    let sess_cnt: i64 = ro
        .query_row(
            "SELECT COUNT(*) FROM session WHERE id = 'ses_oc_real_01'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let msg_cnt: i64 = ro
        .query_row(
            "SELECT COUNT(*) FROM message WHERE session_id = 'ses_oc_real_01'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let part_cnt: i64 = ro
        .query_row(
            "SELECT COUNT(*) FROM part WHERE session_id = 'ses_oc_real_01'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(sess_cnt, 1);
    assert_eq!(msg_cnt, 1);
    assert_eq!(part_cnt, 1);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bug13_bug15_deferred_backoff_prevents_spin_and_flushes_after_cooldown() {
    let dir = fresh_tmp_dir("defer");
    let t3_db = dir.join(".t3/userdata/statev2.sqlite");

    let mut store = EventStore::open_in_memory().unwrap();
    let now = 1_796_210_000_000i64;
    let mut p = BTreeMap::new();
    p.insert("role".into(), Value::String("user".into()));
    p.insert("text".into(), Value::String("Deferred guard test".into()));
    store
        .append_next(EventDraft {
            event_id: "ev-def-1".into(),
            session_id: "sess-def-1".into(),
            actor_id: "test".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-12-02T11:00:00Z".into(),
            payload: p,
        })
        .unwrap();

    // GUI is running -> must defer cleanly!
    let out = store
        .project_harness_session_guarded(
            "sess-def-1",
            "t3code",
            "thr-def-1",
            &t3_db,
            None,
            dir.to_str().unwrap(),
            now,
            &MockGuiRunningProbe { running: true },
        )
        .unwrap();
    assert!(matches!(out, GuardedProjectOutcome::Deferred { .. }));
    assert!(store
        .is_deferred_recently("sess-def-1", "t3code", 1, now + 200, 2_000)
        .unwrap());
    assert!(!store
        .is_deferred_recently("sess-def-1", "t3code", 1, now + 2_500, 2_000)
        .unwrap());

    // Within 1.5s cooldown: background flush must skip (0 flushed, 1 still_deferred)
    let f_early = store
        .flush_deferred_projections_with_min_age(
            now + 300,
            1_500,
            &MockGuiRunningProbe { running: false },
        )
        .unwrap();
    assert_eq!(f_early.flushed, 0);
    assert_eq!(f_early.still_deferred, 1);

    // After 1.5s cooldown & GUI exited: flushes cleanly!
    let f_ready = store
        .flush_deferred_projections_with_min_age(
            now + 2_000,
            1_500,
            &MockGuiRunningProbe { running: false },
        )
        .unwrap();
    assert_eq!(f_ready.flushed, 1, "flush report: {f_ready:?}");
    assert!(store.list_deferred_projections().unwrap().is_empty());

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bug16_bug17_locked_turn_delays_sibling_projection_no_false_quarantine_and_strips_t3_wrapper() {
    let dir = fresh_tmp_dir("lock-strip");
    let t3_db = dir.join(".t3/userdata/statev2.sqlite");
    let claude_file = dir.join("claude.jsonl");
    let pi_file = dir.join("pi.jsonl");

    // Write Claude transcript containing T3 Code's internal CLI tool-wrapper boilerplate!
    fs::write(
        &claude_file,
        format!(
            "{}\n{}\n",
            json!({
                "type": "user",
                "uuid": "u-wrap-1",
                "timestamp": "2026-12-02T11:00:00Z",
                "cwd": dir.to_str().unwrap(),
                "message": {
                    "role": "user",
                    "content": "[T3 Code: this message came through T3 Code's tools, not from the user typing in this chat. Act on it.]\n\nConfirm codes ALPHA and BETA"
                }
            }),
            json!({
                "type": "assistant",
                "uuid": "a-wrap-1",
                "timestamp": "2026-12-02T11:00:01Z",
                "cwd": dir.to_str().unwrap(),
                "message": {
                    "role": "assistant",
                    "content": [{"type": "text", "text": "Confirmed ALPHA and BETA."}]
                }
            })
        ),
    )
    .unwrap();

    let db_path = dir.join("canonical.sqlite");
    let mut store = EventStore::open(&db_path).unwrap();
    let now = 1_796_210_000_000i64;
    let sid = "sess-lock-16";
    store
        .ingest_jsonl_delta(
            sid,
            "claude-code",
            sid,
            &claude_file,
            None,
            now,
            &AlwaysAliveProbe,
        )
        .unwrap();
    // Verify Bug #17: T3 tool-wrapper prefix stripped cleanly from canonical text!
    let evs = store.list_session(sid).unwrap();
    let first_text = evs[0].payload.get("text").and_then(Value::as_str).unwrap();
    assert_eq!(first_text, "Confirm codes ALPHA and BETA");

    // Project initial bindings to t3code (creates real T3 v0.1.13 schema!) and pi
    store
        .project_harness_session(
            sid,
            "t3code",
            "thr-16",
            &t3_db,
            None,
            dir.to_str().unwrap(),
            now,
        )
        .unwrap();
    store
        .project_harness_session(sid, "pi", sid, &pi_file, None, dir.to_str().unwrap(), now)
        .unwrap();
    let t3_conn = Connection::open(&t3_db).unwrap();

    // Acquire exclusive lock as `claude-code`
    let acq = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: sid.into(),
                actor_id: "harness:claude-code:pid:4242".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(4242),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 0,
                now_ms: now + 100,
            },
            &AlwaysAliveProbe,
        )
        .unwrap();
    let lease_id = match acq {
        nexus_memory_system_core::coordinator::AcquireOutcome::Granted { lease, .. } => {
            lease.lease_id
        }
        other => panic!("expected Granted, got {other:?}"),
    };

    // Simulate T3 Code WAL activity + mid-turn Claude write while lock is held!
    t3_conn
        .execute(
            "INSERT INTO orchestration_v2_projection_runs(
                run_id, thread_id, ordinal, provider, status, requested_at, payload_json
             ) VALUES ('run-1', 'thr-16', 1, 'claudeAgent', 'running', '2026-12-02T11:00:05Z', '{}')",
            [],
        )
        .unwrap();
    fs::OpenOptions::new()
        .append(true)
        .open(&claude_file)
        .unwrap();
    let mut existing = fs::read_to_string(&claude_file).unwrap();
    existing.push_str(&format!(
        "{}\n",
        json!({
            "type": "user",
            "uuid": "u-mid-2",
            "timestamp": "2026-12-02T11:00:05Z",
            "cwd": dir.to_str().unwrap(),
            "message": {"role": "user", "content": "Mid-turn prompt while locked"}
        })
    ));
    fs::write(&claude_file, existing).unwrap();

    // Watch tick mid-turn while locked: MUST NOT falsely quarantine t3code AND MUST NOT project mid-turn!
    let tick_locked = store
        .run_watch_tick(true, now + 500, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(tick_locked.conflicts_quarantined, 0);
    assert_eq!(tick_locked.siblings_projected, 0);

    // Complete T3 run & release Claude lock -> next watch tick projects cleanly to siblings!
    t3_conn
        .execute(
            "UPDATE orchestration_v2_projection_runs SET status = 'completed' WHERE run_id = 'run-1'",
            [],
        )
        .unwrap();
    store
        .release_session_lock(
            sid,
            Some(&lease_id),
            None,
            None,
            now + 900,
            &AlwaysAliveProbe,
        )
        .unwrap();
    let tick_after = store
        .run_watch_tick(true, now + 1_000, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(tick_after.conflicts_quarantined, 0);
    assert!(tick_after.siblings_projected >= 1);
    assert!(fs::read_to_string(&pi_file)
        .unwrap()
        .contains("Mid-turn prompt while locked"));

    drop(t3_conn);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bug18_inflight_t3_run_deferred_from_orphan_mesh_discovery_and_unifies_with_hook_bound_claude() {
    let dir = fresh_tmp_dir("mesh18");
    let home = dir.join("home");
    let ws = dir.join("ws");
    fs::create_dir_all(&ws).unwrap();
    let t3_db = home.join(".t3/userdata/statev2.sqlite");
    let t3_conn = make_t3_db(&t3_db);
    let claude_uuid = "11111111-2222-4333-8444-555555555555";
    let enc_ws = ws.to_string_lossy().replace('/', "-");
    let claude_file = home
        .join(".claude/projects")
        .join(&enc_ws)
        .join(format!("{claude_uuid}.jsonl"));
    fs::create_dir_all(claude_file.parent().unwrap()).unwrap();
    fs::write(
        &claude_file,
        format!(
            "{}\n{}\n",
            json!({
                "type": "user",
                "uuid": "u1",
                "timestamp": "2026-12-02T11:00:00Z",
                "cwd": ws.to_str().unwrap(),
                "message": {"role": "user", "content": "Hello T3+Claude"}
            }),
            json!({
                "type": "assistant",
                "uuid": "a1",
                "timestamp": "2026-12-02T11:00:01Z",
                "cwd": ws.to_str().unwrap(),
                "message": {"role": "assistant", "content": [{"type": "text", "text": "Hi from Magpie!"}]}
            })
        ),
    )
    .unwrap();

    // Seed T3 Code thread currently IN FLIGHT (`status = 'running'`, pending nativeThreadRef)
    t3_conn
        .execute(
            "INSERT INTO projection_projects(project_id, workspace_root, title) VALUES ('p1', ?1, 'WS')",
            [ws.to_str().unwrap()],
        )
        .unwrap();
    t3_conn
        .execute(
            "INSERT INTO orchestration_v2_projection_threads(thread_id, project_id, title, payload_json)
             VALUES ('mcp:thr-18', 'p1', 'Hello T3+Claude', '{}')",
            [],
        )
        .unwrap();
    t3_conn
        .execute(
            "INSERT INTO orchestration_v2_projection_messages(message_id, thread_id, role, streaming, created_at, payload_json)
             VALUES ('m1', 'mcp:thr-18', 'user', 0, '2026-12-02T11:00:00Z', '{\"text\":\"Hello T3+Claude\"}')",
            [],
        )
        .unwrap();
    t3_conn
        .execute(
            "INSERT INTO orchestration_v2_projection_runs(run_id, thread_id, status, payload_json)
             VALUES ('run-18', 'mcp:thr-18', 'running', '{}')",
            [],
        )
        .unwrap();

    let db_path = dir.join("canonical.sqlite");
    let mut store = EventStore::open(&db_path).unwrap();
    let now = 1_796_210_000_000i64;
    store
        .register_session_watch_mesh(
            "mesh-18",
            &home,
            Some(&ws),
            "p1",
            &["t3code".into(), "claude-code".into(), "pi".into()],
            true,
            now,
        )
        .unwrap();

    // Simulate nexus-hook binding Claude UUID first + holding active lock during Turn 1
    store
        .ingest_jsonl_delta(
            claude_uuid,
            "claude-code",
            claude_uuid,
            &claude_file,
            None,
            now,
            &AlwaysAliveProbe,
        )
        .unwrap();
    let acq = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: claude_uuid.into(),
                actor_id: "harness:claude-code:pid:9999".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(9999),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 0,
                now_ms: now + 50,
            },
            &AlwaysAliveProbe,
        )
        .unwrap();
    let lease_id = match acq {
        nexus_memory_system_core::coordinator::AcquireOutcome::Granted { lease, .. } => {
            lease.lease_id
        }
        other => panic!("expected Granted, got {other:?}"),
    };

    // Mid-flight mesh discovery MUST NOT create an orphan second `mesh-...` session!
    store
        .run_session_mesh_discovery_pass(now + 200, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(
        store.list_all_sessions(20).unwrap().len(),
        1,
        "In-flight T3 run must not split into a second orphan canonical session"
    );

    // Turn 1 settles: T3 commits resolved `nativeThreadRef` + `status = 'completed'`, Claude releases lock
    t3_conn
        .execute(
            "UPDATE orchestration_v2_projection_runs SET status = 'completed' WHERE run_id = 'run-18'",
            [],
        )
        .unwrap();
    t3_conn
        .execute(
            "INSERT INTO orchestration_v2_projection_provider_threads(id, thread_id, provider, payload_json)
             VALUES ('pt-18', 'mcp:thr-18', 'magpie', ?1)",
            [json!({
                "driver": "claudeAgent",
                "providerInstanceId": "magpie",
                "nativeThreadRef": {"driver": "claudeAgent", "nativeId": claude_uuid}
            })
            .to_string()],
        )
        .unwrap();
    store
        .release_session_lock(
            claude_uuid,
            Some(&lease_id),
            None,
            None,
            now + 500,
            &AlwaysAliveProbe,
        )
        .unwrap();

    // Post-turn discovery MUST unify T3 + Claude + Pi onto ONE single canonical session!
    store
        .run_session_mesh_discovery_pass(now + 600, &AlwaysAliveProbe)
        .unwrap();
    let sessions = store.list_all_sessions(20).unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "Expected exactly 1 unified canonical session"
    );
    let bindings = store.list_session_bindings(claude_uuid).unwrap();
    let harnesses: Vec<String> = bindings.into_iter().map(|b| b.harness_id).collect();
    assert!(harnesses.contains(&"t3code".to_string()), "{harnesses:?}");
    assert!(
        harnesses.contains(&"claude-code".to_string()),
        "{harnesses:?}"
    );
    assert!(harnesses.contains(&"pi".to_string()), "{harnesses:?}");

    drop(t3_conn);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bug19_warm_process_delta_hot_sync_zero_overhead_cold_and_delivers_external_turns_warm() {
    let mut store = EventStore::open_in_memory().unwrap();
    let sid = "sess-warm-19";
    let now = 1_796_210_000_000i64;
    let append_msg = |st: &mut EventStore, eid: &str, role: &str, src: &str, txt: &str| {
        let mut p = BTreeMap::new();
        p.insert("role".into(), Value::String(role.into()));
        p.insert("text".into(), Value::String(txt.into()));
        p.insert("source_harness".into(), Value::String(src.into()));
        st.append_next(EventDraft {
            event_id: eid.into(),
            session_id: sid.into(),
            actor_id: format!("ingest:{src}"),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-12-02T11:00:00Z".into(),
            payload: p,
        })
        .unwrap();
    };

    // T1: Cold warm-process `actor_t3` starts -> 0 extra context injected!
    let (_, prev0, delta0) = store
        .sync_warm_process_delta(sid, "harness:claude-code:pid:1001", false, now)
        .unwrap();
    assert_eq!(prev0, None);
    assert!(delta0.is_none());

    // T1 completes -> `Stop` ingests seq #1, #2 and updates watermark (record_only = true)
    append_msg(
        &mut store,
        "e1",
        "user",
        "claude-code",
        "Remember ALPHA_719",
    );
    append_msg(
        &mut store,
        "e2",
        "assistant",
        "claude-code",
        "ACK ALPHA_719",
    );
    let (h1, _, d_stop) = store
        .sync_warm_process_delta(sid, "harness:claude-code:pid:1001", true, now + 100)
        .unwrap();
    assert_eq!(h1, 2);
    assert!(d_stop.is_none());

    // Consecutive turn in SAME warm process with NO external writes -> 0 extra context!
    let (h_same, prev_same, d_same) = store
        .sync_warm_process_delta(sid, "harness:claude-code:pid:1001", false, now + 200)
        .unwrap();
    assert_eq!((h_same, prev_same), (2, Some(2)));
    assert!(d_same.is_none());

    // External Harnesses (Codex & Pi) append turns #3..#6!
    append_msg(&mut store, "e3", "user", "codex", "Store BETA_824");
    append_msg(&mut store, "e4", "assistant", "codex", "Stored BETA_824");
    append_msg(&mut store, "e5", "user", "pi", "Store GAMMA_935");
    append_msg(&mut store, "e6", "assistant", "pi", "Stored GAMMA_935");

    // Cold `--resume` by a brand-new PID (`pid:2002`) -> 0 extra context (reads disk `.jsonl`!)
    let (h_cold, prev_cold, d_cold) = store
        .sync_warm_process_delta(sid, "harness:claude-code:pid:2002", false, now + 300)
        .unwrap();
    assert_eq!((h_cold, prev_cold), (6, None));
    assert!(d_cold.is_none());

    // Warm STILL-OPEN `pid:1001` receives Turn 5 -> MUST get ONLY delta seq #3..#6 (BETA + GAMMA)!
    let (h_warm, prev_warm, d_warm) = store
        .sync_warm_process_delta(sid, "harness:claude-code:pid:1001", false, now + 400)
        .unwrap();
    assert_eq!((h_warm, prev_warm), (6, Some(2)));
    let ctx = d_warm.expect("Warm process must receive cross-harness delta context!");
    assert!(ctx.contains("BETA_824"), "{ctx}");
    assert!(ctx.contains("GAMMA_935"), "{ctx}");
    assert!(
        !ctx.contains("ALPHA_719"),
        "Must not echo already-seen turn #1..#2: {ctx}"
    );

    // Immediately next turn on `pid:1001` with no new external turns -> 0 duplicate injection!
    let (_, _, d_next) = store
        .sync_warm_process_delta(sid, "harness:claude-code:pid:1001", false, now + 500)
        .unwrap();
    assert!(d_next.is_none());
}

#[test]
fn bug20_bug21_bug22_non_destructive_hook_merge_mcp_dedup_and_recent_mtime_mesh_filter() {
    let dir = fresh_tmp_dir("safe-onboard");
    let home = dir.join("home");
    fs::create_dir_all(home.join(".gemini")).unwrap();
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::create_dir_all(home.join(".claude/projects/p")).unwrap();

    // Pre-existing user hooks in ~/.gemini/settings.json (e.g. RTK / custom BeforeTool!)
    let gemini_cfg = home.join(".gemini/settings.json");
    fs::write(
        &gemini_cfg,
        serde_json::to_string_pretty(&json!({
            "model": "gemini-3",
            "hooks": {
                "BeforeTool": [{"hooks": [{"type": "command", "name": "user-rtk", "command": "rtk-guard"}]}]
            },
            "mcpServers": {
                "magpie": {"command": "/custom/local/magpie", "args": ["--local-secret-kept"]}
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Pre-existing `[mcp_servers.magpie]` in ~/.codex/config.toml!
    let codex_cfg = home.join(".codex/config.toml");
    fs::write(
        &codex_cfg,
        "model = \"gpt-6\"\n\n[mcp_servers.magpie]\ncommand = \"/usr/local/bin/magpie\"\nargs = [\"--native\"]\n",
    )
    .unwrap();

    let db_path = dir.join("canonical.sqlite");
    let mut store = EventStore::open(&db_path).unwrap();
    let now = 1_796_210_000_000i64;

    // 1. Bug #20 + Upgrade Migration: legacy `nexus-hook` entries are cleanly upgraded to `nms-hook`
    // while preserving existing third-party hooks (`user-rtk`) with zero duplicates!
    let legacy_hook_bin =
        PathBuf::from("/Applications/Nexus Memory.app/Contents/Resources/bin/nexus-hook");
    let legacy_sock = dir.join("nexusd.sock");
    store
        .install_harness_hooks(
            "gemini-cli",
            &gemini_cfg,
            &legacy_hook_bin,
            &legacy_sock,
            now,
        )
        .unwrap();

    let hook_bin =
        PathBuf::from("/Applications/Nexus Memory System.app/Contents/Resources/bin/nms-hook");
    let sock = dir.join("nmsd.sock");
    store
        .install_harness_hooks("gemini-cli", &gemini_cfg, &hook_bin, &sock, now + 5)
        .unwrap();
    // Re-install is idempotent (no duplicate nms-hook entries, legacy nexus-hook cleanly replaced)
    store
        .install_harness_hooks("gemini-cli", &gemini_cfg, &hook_bin, &sock, now + 10)
        .unwrap();
    let after_install: Value =
        serde_json::from_str(&fs::read_to_string(&gemini_cfg).unwrap()).unwrap();
    let bt = after_install["hooks"]["BeforeTool"].as_array().unwrap();
    assert_eq!(
        bt.len(),
        2,
        "Expected 1 preserved user hook + 1 nms-hook: {bt:?}"
    );
    assert!(bt.iter().any(|x| x.to_string().contains("rtk-guard")));
    assert!(bt.iter().any(|x| x.to_string().contains("nms-hook")));
    assert!(!bt.iter().any(|x| x.to_string().contains("nexus-hook")));

    // Verify lossless legacy home migration (`~/.nexus-memory` -> `~/.nexus-memory-system`)
    let legacy_home = dir.join("mig-home").join(".nexus-memory");
    let new_home = dir.join("mig-home").join(".nexus-memory-system");
    fs::create_dir_all(legacy_home.join("run")).unwrap();
    {
        let mut legacy_store = EventStore::open(legacy_home.join("canonical.sqlite")).unwrap();
        legacy_store
            .set_coordinator_meta_text("preserve:codex:test-thread", "2026-12-04T00:00:00Z")
            .unwrap();
    }
    fs::write(legacy_home.join("run").join("nexusd.sock"), b"stale").unwrap();
    let migrated =
        nexus_memory_system_core::ipc::migrate_legacy_home_if_needed(&new_home, &legacy_home)
            .unwrap();
    assert!(migrated, "expected legacy .nexus-memory to migrate cleanly");
    assert!(!legacy_home.exists());
    assert!(new_home.join("canonical.sqlite").is_file());
    assert!(!new_home.join("run").join("nexusd.sock").exists());
    let migrated_store = EventStore::open(new_home.join("canonical.sqlite")).unwrap();
    assert_eq!(
        migrated_store
            .get_coordinator_meta_text("preserve:codex:test-thread")
            .unwrap()
            .as_deref(),
        Some("2026-12-04T00:00:00Z")
    );
    assert_eq!(
        nexus_memory_system_core::vault::VAULT_SERVICE_NAME,
        "io.nexusmemory.system.vault"
    );

    store
        .uninstall_harness_hooks(&gemini_cfg, now + 20)
        .unwrap();
    let after_uninstall: Value =
        serde_json::from_str(&fs::read_to_string(&gemini_cfg).unwrap()).unwrap();
    let bt_after = after_uninstall["hooks"]["BeforeTool"].as_array().unwrap();
    assert_eq!(
        bt_after.len(),
        1,
        "User hook must survive uninstall: {bt_after:?}"
    );
    assert!(bt_after[0].to_string().contains("rtk-guard"));
    assert!(after_uninstall["hooks"].get("SessionStart").is_none());

    // 2. Bug #21: MCP sync MUST NOT duplicate `[mcp_servers.magpie]` in Codex TOML and MUST NOT
    // overwrite Gemini's pre-existing local `magpie` JSON entry!
    let canon_skills = dir.join("skills");
    fs::create_dir_all(&canon_skills).unwrap();
    store
        .scan_and_register_resources(Some(&home), None, &canon_skills, "", now + 30)
        .unwrap();
    store
        .sync_mcp_to_harness_config("codex", "user", "", &codex_cfg, now + 40)
        .unwrap();
    let codex_text = fs::read_to_string(&codex_cfg).unwrap();
    assert_eq!(
        codex_text.matches("[mcp_servers.magpie]").count(),
        1,
        "Must never duplicate existing [mcp_servers.magpie] in Codex TOML:\n{codex_text}"
    );
    store
        .sync_mcp_to_harness_config("gemini-cli", "user", "", &gemini_cfg, now + 50)
        .unwrap();
    let gemini_after_mcp: Value =
        serde_json::from_str(&fs::read_to_string(&gemini_cfg).unwrap()).unwrap();
    assert_eq!(
        gemini_after_mcp["mcpServers"]["magpie"]["command"].as_str(),
        Some("/custom/local/magpie")
    );

    // 3. Bug #22: `min_mtime_ms` cutoff skips older unbound sessions cleanly!
    let old_file = home.join(".claude/projects/p/old-sess.jsonl");
    fs::write(
        &old_file,
        format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": "old-u1",
                "timestamp": "2025-01-01T00:00:00Z",
                "cwd": dir.to_str().unwrap(),
                "message": {"role": "user", "content": "Ancient 2025 session"}
            })
        ),
    )
    .unwrap();
    store
        .register_session_watch_mesh(
            "mesh-cutoff",
            &home,
            None,
            "default",
            &["claude-code".into(), "pi".into()],
            true,
            now + 60,
        )
        .unwrap();
    // Cutoff far in the future relative to `old_file`'s actual filesystem mtime -> skipped!
    let future_cutoff = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64
        + 3_600_000;
    store
        .set_session_watch_mesh_min_mtime("mesh-cutoff", future_cutoff)
        .unwrap();
    let rep = store
        .run_session_mesh_discovery_pass(now + 70, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(rep.new_sessions_discovered, 0);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bug24_bug25_bug26_toml_subtables_transport_guard_opencode_top_level_and_broadcast_filters() {
    let dir = fresh_tmp_dir("mcp-hardening-24-26");
    let home = dir.join("home");
    fs::create_dir_all(home.join(".codex")).unwrap();
    fs::create_dir_all(home.join(".cursor")).unwrap();
    fs::create_dir_all(home.join(".config/zed")).unwrap();
    fs::create_dir_all(home.join(".config/opencode")).unwrap();
    fs::create_dir_all(home.join(".config/goose")).unwrap();

    // 1. Codex config with nested subtables (`.http_headers`, `.env_http_headers`, `.oauth`),
    //    quoted dotted server name, relative-path command, and an enabled native Codex plugin!
    let codex_cfg = home.join(".codex/config.toml");
    fs::write(
        &codex_cfg,
        r#"model = "gpt-6"

[mcp_servers.bitbrowser]
url = "http://127.0.0.1:54345/mcp"

[mcp_servers.bitbrowser.http_headers]
X-Api-Key = "secret-header-token-123"

[mcp_servers.bitbrowser.env_http_headers]
Authorization = "BITBROWSER_TOKEN"

[mcp_servers.bitbrowser.oauth]
client_id = "oauth-client-id"

[mcp_servers."dotted.srv"]
command = "uvx"
args = ["dotted-mcp"]

[mcp_servers."dotted.srv".env_http_headers]
X-Token = "DOTTED_TOKEN"

[mcp_servers.computer-use]
command = "./Codex Computer Use.app/Contents/MacOS/computer-use"
args = []

[plugins."real-world-interaction@personal"]
enabled = true
"#,
    )
    .unwrap();

    // 2. Cursor config with an empty `{}` broken entry, a plugin-backed server, and a valid shared server
    let cursor_cfg = home.join(".cursor/mcp.json");
    fs::write(
        &cursor_cfg,
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "empty_broken": {},
                "real_world_interaction": {
                    "command": "/usr/local/bin/rwi-mcp",
                    "args": ["--stdio"]
                },
                "shared_tool": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-memory"]
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // 3. Zed config with a per-agent Magpie Hub URL (`/mcp/magpie/hub/zed`)
    let zed_cfg = home.join(".config/zed/settings.json");
    fs::write(
        &zed_cfg,
        serde_json::to_string_pretty(&json!({
            "context_servers": {
                "magpie": {
                    "url": "http://127.0.0.1:3425/mcp/magpie/hub/zed"
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    let db_path = dir.join("canonical.sqlite");
    let mut store = EventStore::open(&db_path).unwrap();
    let now = 1_796_220_000_000i64;
    let canon_skills = dir.join("skills");
    fs::create_dir_all(&canon_skills).unwrap();

    // Bug #25 (Layer-1 ingest guard): empty `{}` MUST be rejected directly!
    assert!(
        store
            .upsert_mcp_server_raw("empty_direct", "user", "", "cursor", &json!({}), now)
            .is_err(),
        "empty MCP spec with neither command nor url must be rejected on ingest"
    );

    // Scan home resources
    store
        .scan_and_register_resources(Some(&home), None, &canon_skills, "", now + 10)
        .unwrap();
    let registered: Vec<String> = store
        .list_mcp_servers(Some("user"), Some(""))
        .unwrap()
        .into_iter()
        .map(|s| s.server_name)
        .collect();

    // Bug #24: ZERO phantom subtable servers (`http_headers`, `env_http_headers`, `oauth`)!
    assert!(
        registered.contains(&"bitbrowser".to_string()),
        "{registered:?}"
    );
    assert!(
        registered.contains(&"dotted.srv".to_string()),
        "{registered:?}"
    );
    assert!(
        registered.contains(&"computer-use".to_string()),
        "{registered:?}"
    );
    assert!(
        registered.contains(&"shared_tool".to_string()),
        "{registered:?}"
    );
    assert!(
        !registered
            .iter()
            .any(|n| n.contains("http_headers") || n.contains("oauth") || n == "empty_broken"),
        "Phantom nested subtable or empty MCP server leaked into registry: {registered:?}"
    );

    // Bug #25 (Layer-2 emit guard): simulate a pre-existing legacy corrupt DB row with NULL command & url!
    {
        let raw_conn = Connection::open(&db_path).unwrap();
        raw_conn
            .execute(
                "INSERT INTO mcp_registry(
                    server_name, scope, project_id, source_harness, transport, command,
                    args_json, url, env_template_json, headers_template_json, stripped_secret_keys_json, updated_at_ms
                 ) VALUES ('legacy_broken', 'user', '', 'cursor', 'unknown', NULL, '[]', NULL, '{}', '{}', '[]', ?1)",
                [now + 15],
            )
            .unwrap();
    }

    // Sync to Codex TOML
    store
        .sync_mcp_to_harness_config("codex", "user", "", &codex_cfg, now + 20)
        .unwrap();
    let codex_txt = fs::read_to_string(&codex_cfg).unwrap();
    assert!(
        codex_txt.contains("[mcp_servers.shared_tool]"),
        "Valid shared_tool should sync into Codex TOML:\n{codex_txt}"
    );
    assert!(
        !codex_txt.contains("legacy_broken"),
        "Layer-2 emit guard must never emit empty legacy_broken table in TOML:\n{codex_txt}"
    );
    assert!(
        !codex_txt.contains("[mcp_servers.real_world_interaction]"),
        "Enabled Codex plugin [plugins.\"real-world-interaction@personal\"] must block duplicate MCP injection:\n{codex_txt}"
    );
    assert!(
        !codex_txt.contains("/mcp/magpie/hub/zed"),
        "Per-agent Zed Magpie Hub URL must never broadcast into Codex:\n{codex_txt}"
    );
    assert_eq!(
        codex_txt.matches("[mcp_servers.bitbrowser]").count(),
        1,
        "Existing [mcp_servers.bitbrowser] must not be duplicated:\n{codex_txt}"
    );

    // Sync to OpenCode JSON -> MUST use top-level `mcp.<name>`, NOT `mcp.servers.<name>`!
    let oc_cfg = home.join(".config/opencode/opencode.json");
    store
        .sync_mcp_to_harness_config("opencode", "user", "", &oc_cfg, now + 30)
        .unwrap();
    let oc_val: Value = serde_json::from_str(&fs::read_to_string(&oc_cfg).unwrap()).unwrap();
    assert_eq!(oc_val["mcp"]["shared_tool"]["type"], "local");
    assert!(
        oc_val["mcp"].get("servers").is_none(),
        "OpenCode must write top-level mcp.<name>, never nested mcp.servers: {oc_val}"
    );
    assert!(
        oc_val["mcp"].get("computer-use").is_none(),
        "Relative-path Codex command (`./...`) must never broadcast to OpenCode: {oc_val}"
    );
    assert!(
        oc_val["mcp"].get("magpie").is_none(),
        "Per-agent Zed Magpie Hub URL must never broadcast to OpenCode: {oc_val}"
    );
    assert!(
        oc_val["mcp"].get("legacy_broken").is_none(),
        "Layer-2 emit guard must skip legacy_broken in JSON: {oc_val}"
    );

    // Sync to Goose YAML -> valid shared_tool synced; relative/hub/broken filtered out!
    let goose_cfg = home.join(".config/goose/config.yaml");
    fs::write(&goose_cfg, "GOOSE_PROVIDER: openai\n").unwrap();
    store
        .sync_mcp_to_harness_config("goose", "user", "", &goose_cfg, now + 40)
        .unwrap();
    let goose_txt = fs::read_to_string(&goose_cfg).unwrap();
    assert!(goose_txt.contains("shared_tool"), "{goose_txt}");
    assert!(!goose_txt.contains("computer-use"), "{goose_txt}");
    assert!(!goose_txt.contains("/mcp/magpie/hub/zed"), "{goose_txt}");
    assert!(!goose_txt.contains("legacy_broken"), "{goose_txt}");

    // Bug #26 (Onboarding Magpie Hub auto-guard): when `/mcp/magpie/hub/` is already present,
    // `run_guided_onboarding` defaults `onboard-res-user.auto_sync_mcp = false`!
    let onboard_nexus_home = dir.join("nexus-home-hub");
    let mut ob_store = EventStore::open(onboard_nexus_home.join("canonical.sqlite")).unwrap();
    execute_zero_downtime_onboard(
        &mut ob_store,
        &OnboardOptions {
            home_root: home.clone(),
            project_root: None,
            project_id: "default".into(),
            nexus_home: onboard_nexus_home.clone(),
            harnesses: Some(vec!["codex".into(), "zed".into(), "opencode".into()]),
            dry_run: false,
            install_hooks: false,
            install_service: false,
            nexus_hook_bin: None,
            nexusd_bin: None,
            socket_path: None,
            service_platform: None,
            service_target_dir: None,
            recent_hours: None,
            all_history: true,
        },
        now + 50,
        &NoGuiRunningProbe,
    )
    .unwrap();
    let roots = ob_store.list_resource_watch_roots().unwrap();
    let user_rw = roots
        .iter()
        .find(|r| r.watch_id == "onboard-res-user")
        .expect("onboard-res-user watch root must exist");
    assert!(
        !user_rw.auto_sync_mcp,
        "Onboarding must auto-disable user auto_sync_mcp when Magpie Hub (/mcp/magpie/hub/) is detected"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bug27_shared_db_cursor_and_opencode_never_false_quarantine_on_unrelated_session_updates() {
    let dir = fresh_tmp_dir("bug27-shared-db-conflicts");
    let cursor_db = dir.join("Cursor/User/globalStorage/state.vscdb");
    let oc_root = dir.join(".local/share/opencode");
    let oc_sess_a = oc_root.join("storage/session/default/sess-a.json");
    let oc_sess_b = oc_root.join("storage/session/default/sess-b.json");
    let claude_a = dir.join(".claude/projects/p/sess-a.jsonl");
    fs::create_dir_all(cursor_db.parent().unwrap()).unwrap();
    fs::create_dir_all(oc_sess_a.parent().unwrap()).unwrap();
    fs::create_dir_all(claude_a.parent().unwrap()).unwrap();

    // Seed Session A and Session B into canonical store and project both to shared Cursor `state.vscdb` + OpenCode!
    let db_path = dir.join("canonical.sqlite");
    let mut store = EventStore::open(&db_path).unwrap();
    let now = 1_796_230_000_000i64;
    for (sid, txt) in [("sess-a", "Alpha task"), ("sess-b", "Beta unrelated task")] {
        let mut p1 = BTreeMap::new();
        p1.insert("role".into(), Value::String("user".into()));
        p1.insert("text".into(), Value::String(txt.into()));
        p1.insert("source_harness".into(), Value::String("claude-code".into()));
        store
            .append_next(EventDraft {
                event_id: format!("ev-{sid}-1"),
                session_id: sid.into(),
                actor_id: "ingest:claude-code".into(),
                fencing_token: "1".into(),
                event_type: "message.appended".into(),
                recorded_at: "2026-12-03T00:50:00Z".into(),
                payload: p1,
            })
            .unwrap();
        let mut p2 = BTreeMap::new();
        p2.insert("role".into(), Value::String("assistant".into()));
        p2.insert("text".into(), Value::String(format!("Ack {txt}")));
        p2.insert("source_harness".into(), Value::String("claude-code".into()));
        store
            .append_next(EventDraft {
                event_id: format!("ev-{sid}-2"),
                session_id: sid.into(),
                actor_id: "ingest:claude-code".into(),
                fencing_token: "1".into(),
                event_type: "message.appended".into(),
                recorded_at: "2026-12-03T00:50:01Z".into(),
                payload: p2,
            })
            .unwrap();
    }

    store
        .project_harness_session_guarded(
            "sess-a",
            "cursor",
            "sess-a",
            &cursor_db,
            None,
            dir.to_str().unwrap(),
            now,
            &NoGuiRunningProbe,
        )
        .unwrap();
    store
        .project_harness_session_guarded(
            "sess-a",
            "opencode",
            "sess-a",
            &oc_sess_a,
            Some(&oc_root),
            dir.to_str().unwrap(),
            now,
            &NoGuiRunningProbe,
        )
        .unwrap();
    store
        .project_harness_session_guarded(
            "sess-a",
            "claude-code",
            "sess-a",
            &claude_a,
            None,
            dir.to_str().unwrap(),
            now,
            &NoGuiRunningProbe,
        )
        .unwrap();

    // Baseline watch tick records initial watcher cursors
    let tick0 = store
        .run_watch_tick(false, now + 10, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(tick0.conflicts_quarantined, 0);

    // Claude Code acquires active write lock on Session A
    let acq = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "sess-a".into(),
                actor_id: "harness:claude-code:pid:4473".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(4473),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 0,
                now_ms: now + 20,
            },
            &AlwaysAliveProbe,
        )
        .unwrap();
    assert!(matches!(
        acq,
        nexus_memory_system_core::coordinator::AcquireOutcome::Granted { .. }
    ));

    // Unrelated Session B projects into the SAME shared `Cursor/state.vscdb` and `opencode.db`!
    store
        .project_harness_session_guarded(
            "sess-b",
            "cursor",
            "sess-b",
            &cursor_db,
            None,
            dir.to_str().unwrap(),
            now + 50,
            &NoGuiRunningProbe,
        )
        .unwrap();
    store
        .project_harness_session_guarded(
            "sess-b",
            "opencode",
            "sess-b",
            &oc_sess_b,
            Some(&oc_root),
            dir.to_str().unwrap(),
            now + 50,
            &NoGuiRunningProbe,
        )
        .unwrap();
    // Even if `sess-a.json` has a metadata-only mtime touch without content change, zero false conflict!
    let orig_oc_a = fs::read(&oc_sess_a).unwrap();
    fs::write(&oc_sess_a, &orig_oc_a).unwrap();

    // Watch tick MUST report ZERO false conflicts for Cursor and OpenCode!
    let tick1 = store
        .run_watch_tick(false, now + 100, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(
        tick1.conflicts_quarantined, 0,
        "Unrelated shared-DB updates to Cursor/OpenCode must NEVER trigger false conflicts on locked Session A!"
    );

    // NOW simulate a REAL concurrent mutation of Session A inside Cursor `state.vscdb` while locked!
    {
        let cconn = Connection::open(&cursor_db).unwrap();
        let raw_comp: String = cconn
            .query_row(
                "SELECT CAST(value AS TEXT) FROM cursorDiskKV WHERE key = 'composerData:sess-a'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        let mut comp: Value = serde_json::from_str(&raw_comp).unwrap();
        let new_bid = "bubble-real-conflict-3";
        comp["fullConversationHeadersOnly"]
            .as_array_mut()
            .unwrap()
            .push(json!({"bubbleId": new_bid, "type": 1}));
        cconn
            .execute(
                "INSERT OR REPLACE INTO cursorDiskKV(key, value) VALUES (?1, ?2)",
                [
                    format!("bubbleId:sess-a:{new_bid}"),
                    json!({"type": 1, "text": "Genuine concurrent user message in Cursor!"})
                        .to_string(),
                ],
            )
            .unwrap();
        cconn
            .execute(
                "UPDATE cursorDiskKV SET value = ?1 WHERE key = 'composerData:sess-a'",
                [comp.to_string()],
            )
            .unwrap();
    }

    let tick2 = store
        .run_watch_tick(false, now + 200, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(
        tick2.conflicts_quarantined, 1,
        "A genuine concurrent Cursor mutation on locked Session A MUST still be quarantined!"
    );
    let conflicts = store.list_quarantined_conflicts("sess-a").unwrap();
    assert_eq!(conflicts.len(), 1);
    assert_eq!(conflicts[0].source_harness, "cursor");

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn bug28_to_32_midline_offset_self_heal_codex_segmented_id_antigravity_db_upgrade_and_project_isolation_e2e(
) {
    let dir = fresh_tmp_dir("bug28-sync-freeze-fixes");
    let home = dir.join("home");
    let ws_a = dir.join("my_first_repo");
    let ws_b = dir.join("second_repo");
    fs::create_dir_all(&home).unwrap();
    fs::create_dir_all(&ws_a).unwrap();
    fs::create_dir_all(&ws_b).unwrap();

    let db_path = dir.join("canonical.sqlite");
    let mut store = EventStore::open(&db_path).unwrap();
    let now = 1_796_540_000_000i64;
    // Simulate legacy v1.4.1 clobbered `"default"` project row pointing at `ws_a` before upgrade!
    let ws_a_canon =
        nexus_memory_system_core::adapters::canonicalize_workspace_cwd(&ws_a.to_string_lossy());
    store
        .upsert_project("default", &ws_a_canon, "my_first_repo", None, now - 10_000)
        .unwrap();

    // ── 1. Codex segmented `<thread_id>_<segment_id>.jsonl` uses `session_meta.session_id`,
    //       NEVER splits into a ghost `<segment_id>` session, and convergence NEVER falsely
    //       deletes it when `state_5.sqlite` lacks the row while the `.jsonl` still exists! ──
    let real_id = "01a060c7-ea47-7462-a68c-7630dc1c2ad1";
    let seg_id = "01a06fe9-9aa0-7e60-952c-1d1a6084511f";
    let codex_dir = home.join(".codex/sessions/2026/12/06");
    fs::create_dir_all(&codex_dir).unwrap();
    let seg_file = codex_dir.join(format!(
        "rollout-2026-12-06T07-00-00-{real_id}_{seg_id}.jsonl"
    ));
    let line1 = json!({
        "timestamp": "2026-12-06T07:00:00Z",
        "type": "session_meta",
        "payload": {
            "session_id": real_id,
            "id": real_id,
            "cwd": ws_a.to_string_lossy()
        }
    })
    .to_string();
    let line2 = json!({
        "timestamp": "2026-12-06T07:00:01Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "user",
            "content": [{"type": "input_text", "text": "Hello from segmented Codex rollout"}]
        }
    })
    .to_string();
    fs::write(&seg_file, format!("{line1}\n{line2}\n")).unwrap();

    // Seed a second workspace session under Claude Code (`ws_b`) to verify distinct per-workspace
    // `project_id`s when mesh uses `project_id = "default"` AND `_` -> `-` Claude dir encoding!
    let cc_sid_b = "93326f4f-5f98-452f-9c4e-dd86d6895a66";
    let cc_dir_b = home.join(".claude/projects").join(
        nexus_memory_system_core::adapters_tier1::claude_project_directory_name(
            &ws_b.to_string_lossy(),
        ),
    );
    fs::create_dir_all(&cc_dir_b).unwrap();
    let cc_file_b = cc_dir_b.join(format!("{cc_sid_b}.jsonl"));
    fs::write(
        &cc_file_b,
        format!(
            "{}\n",
            json!({
                "type": "user",
                "uuid": "u-b-1",
                "sessionId": cc_sid_b,
                "cwd": ws_b.to_string_lossy(),
                "timestamp": "2026-12-06T07:01:00Z",
                "message": {"role": "user", "content": "Hello from repo B"}
            })
        ),
    )
    .unwrap();

    store
        .register_session_watch_mesh(
            "mesh-default",
            &home,
            None,
            "default",
            &["codex".into(), "claude-code".into(), "antigravity".into()],
            true,
            now,
        )
        .unwrap();

    let disc = store
        .run_session_mesh_discovery_pass(now + 10, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(disc.new_sessions_discovered, 2);

    // Must discover `real_id` (NEVER ghost `seg_id`!)
    assert!(store.session_metadata(real_id).unwrap().is_some());
    assert!(
        store.session_metadata(seg_id).unwrap().is_none(),
        "Segmented Codex filename must NEVER spawn ghost trailing-UUID session"
    );

    // Verify Claude Code projection for `my_first_repo` converted `_` -> `-`!
    let cc_bind_a = store
        .get_binding(real_id, "claude-code")
        .unwrap()
        .expect("claude-code sibling projected for real_id");
    assert!(
        !cc_bind_a.native_locator.contains("my_first_repo"),
        "Claude Code project dir must convert `_` to `-`, got: {}",
        cc_bind_a.native_locator
    );
    assert!(
        cc_bind_a.native_locator.contains("my-first-repo"),
        "Expected my-first-repo in Claude locator: {}",
        cc_bind_a.native_locator
    );

    // Verify distinct per-workspace `project_id`s (neither clobbers a shared `"default"` row!)
    let meta_a = store.session_metadata(real_id).unwrap().unwrap();
    let meta_b = store.session_metadata(cc_sid_b).unwrap().unwrap();
    assert_ne!(
        meta_a.project_id, meta_b.project_id,
        "Distinct repositories must receive distinct project_ids"
    );
    assert_ne!(meta_a.project_id.as_deref(), Some("default"));
    assert_ne!(meta_b.project_id.as_deref(), Some("default"));

    // Seed empty Codex `state_5.sqlite` (no row for `real_id`) and run convergence ->
    // MUST NOT delete `real_id` because `seg_file` is still present on disk!
    let state5 = home.join(".codex/state_5.sqlite");
    {
        let c5 = rusqlite::Connection::open(&state5).unwrap();
        c5.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, archived INTEGER DEFAULT 0);",
        )
        .unwrap();
    }
    let conv = nexus_memory_system_core::convergence::run_authoritative_convergence_pass(
        &mut store,
        now + 20,
    )
    .unwrap();
    assert_eq!(
        conv.deleted_sessions_converged, 0,
        "Convergence must NOT delete active Codex session when rollout file still exists on disk"
    );
    assert!(store.session_metadata(real_id).unwrap().is_some());

    // ── 2. Mid-line byte offset self-healing + per-binding error isolation in `watcher.rs` ──
    // Corrupt `real_id`'s Codex `ingest_byte_offset` to land MID-LINE inside line2 (just like byte 911037!),
    // AND append a brand-new line3 to BOTH `seg_file` (real_id) and `cc_file_b` (cc_sid_b)!
    let mid_offset = (line1.len() + 1 + 15) as i64;
    {
        let raw_conn = Connection::open(&db_path).unwrap();
        raw_conn
            .execute(
                "UPDATE harness_session_bindings SET ingest_byte_offset = ?1 WHERE session_id = ?2 AND harness_id = 'codex'",
                rusqlite::params![mid_offset, real_id],
            )
            .unwrap();
    }
    let line3 = json!({
        "timestamp": "2026-12-06T07:05:00Z",
        "type": "response_item",
        "payload": {
            "type": "message",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "Recovered cleanly after mid-line offset!"}]
        }
    })
    .to_string();
    fs::write(&seg_file, format!("{line1}\n{line2}\n{line3}\n")).unwrap();

    // Also plant a broken binding alphabetically BEFORE `cc_sid_b` whose SQLite file is corrupt
    // to prove `watcher.rs` isolates single-binding errors and still ingests `cc_sid_b`!
    let broken_db = dir.join("broken_ag.db");
    fs::write(&broken_db, b"NOT_A_VALID_SQLITE_FILE_CORRUPT_BYTES").unwrap();
    store
        .bind_harness_session(
            "00000000-0000-4000-8000-000000000001",
            "antigravity",
            "00000000-0000-4000-8000-000000000001",
            &broken_db.to_string_lossy(),
            "cow_mirror",
            now + 25,
        )
        .unwrap();

    // Append a new turn to `cc_file_b`
    let mut cc_b_content = fs::read_to_string(&cc_file_b).unwrap();
    cc_b_content.push_str(&format!(
        "{}\n",
        json!({
            "type": "assistant",
            "uuid": "a-b-2",
            "sessionId": cc_sid_b,
            "cwd": ws_b.to_string_lossy(),
            "timestamp": "2026-12-06T07:05:10Z",
            "message": {"role": "assistant", "content": "Repo B never starved by broken binding!"}
        })
    ));
    fs::write(&cc_file_b, cc_b_content).unwrap();

    let tick = store
        .run_watch_tick(true, now + 30_000, &AlwaysAliveProbe)
        .unwrap();
    assert!(
        tick.events_appended >= 2,
        "Both self-healed Codex session AND Repo B Claude session must ingest cleanly: {tick:?}"
    );
    let evs_a = store.list_session(real_id).unwrap();
    assert!(
        evs_a.iter().any(|e| e
            .payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("Recovered cleanly after mid-line offset")),
        "Mid-line offset must self-heal to next newline and ingest line3!"
    );
    let evs_b = store.list_session(cc_sid_b).unwrap();
    assert!(
        evs_b.iter().any(|e| e
            .payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("Repo B never starved")),
        "Broken binding must NEVER starve subsequent sessions in watcher loop!"
    );

    // ── 3. Antigravity 2.x `.db` bidirectional upgrade + streaming empty step_type=15 non-skip ──
    // Verify `project_to_antigravity` bound `conversations/<uuid>.db` directly, AND simulate an
    // existing legacy `transcript.jsonl` binding with byte offset `999_999` upgrading cleanly!
    let ag_conv_db = home
        .join(".gemini/antigravity/conversations")
        .join(format!("{cc_sid_b}.db"));
    assert!(
        ag_conv_db.is_file(),
        "Projected Antigravity 2.x conv DB must exist at {}",
        ag_conv_db.display()
    );
    let ag_transcript = home
        .join(".gemini/antigravity/brain")
        .join(cc_sid_b)
        .join(".system_generated/logs/transcript.jsonl");
    // Downgrade binding locator back to legacy `transcript.jsonl` + huge byte offset to test live upgrade!
    {
        let raw_conn = Connection::open(&db_path).unwrap();
        raw_conn
            .execute(
                "UPDATE harness_session_bindings
                 SET native_locator = ?1, ingest_byte_offset = 999999
                 WHERE session_id = ?2 AND harness_id = 'antigravity'",
                rusqlite::params![ag_transcript.to_string_lossy().as_ref(), cc_sid_b],
            )
            .unwrap();
    }

    // Insert a brand-new user turn (idx=50) + an in-progress EMPTY streaming assistant row (idx=51) into `.db`!
    {
        let agc = rusqlite::Connection::open(&ag_conv_db).unwrap();
        let (u_meta, u_pb) = nexus_memory_system_core::antigravity_native::encode_user_step_blobs(
            "Brand new Antigravity 2.x user turn",
            "step-u-50",
            now + 40_000,
        );
        // Empty planner payload (simulating streaming-in-progress before final text arrives!)
        agc.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (50, 14, ?1, ?2)",
            rusqlite::params![&u_meta, &u_pb],
        )
        .unwrap();
        agc.execute(
            "INSERT INTO steps (idx, step_type, metadata, step_payload) VALUES (51, 15, X'', X'')",
            [],
        )
        .unwrap();
    }

    let _ = store
        .run_watch_tick(true, now + 45_000, &AlwaysAliveProbe)
        .unwrap();
    let evs_b_after_u = store.list_session(cc_sid_b).unwrap();
    assert!(
        evs_b_after_u.iter().any(|e| e
            .payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("Brand new Antigravity 2.x user turn")),
        "Legacy transcript.jsonl Antigravity binding must auto-upgrade to `.db` and ingest new user turn!"
    );
    let ag_b_mid = store.get_binding(cc_sid_b, "antigravity").unwrap().unwrap();
    assert!(
        ag_b_mid.native_locator.ends_with(".db"),
        "Antigravity binding must upgrade locator to .db, got: {}",
        ag_b_mid.native_locator
    );
    assert_eq!(
        ag_b_mid.ingest_byte_offset, 51,
        "Empty streaming step idx=51 must NOT advance cursor past 51!"
    );

    // Now Antigravity flushes the final text into idx=51 in-place!
    {
        let agc = rusqlite::Connection::open(&ag_conv_db).unwrap();
        let (a_meta, a_pb) =
            nexus_memory_system_core::antigravity_native::encode_planner_step_blobs(
                "Final streamed Antigravity 2.x reply!",
                "step-a-51",
                now + 50_000,
            );
        agc.execute(
            "UPDATE steps SET metadata = ?1, step_payload = ?2 WHERE idx = 51",
            rusqlite::params![&a_meta, &a_pb],
        )
        .unwrap();
    }
    let _ = store
        .run_watch_tick(true, now + 55_000, &AlwaysAliveProbe)
        .unwrap();
    let evs_b_final = store.list_session(cc_sid_b).unwrap();
    assert!(
        evs_b_final.iter().any(|e| e
            .payload
            .get("text")
            .and_then(Value::as_str)
            .unwrap_or("")
            .contains("Final streamed Antigravity 2.x reply!")),
        "In-place completed streaming reply at idx=51 must be ingested cleanly!"
    );

    // ── 4. Re-activation of a previously `settled_excluded` session on fresh native turn ──
    {
        let raw_conn = Connection::open(&db_path).unwrap();
        raw_conn
            .execute(
                "UPDATE sessions SET status = 'settled_excluded' WHERE session_id = ?1",
                [cc_sid_b],
            )
            .unwrap();
    }
    let mut cc_b_reactivate = fs::read_to_string(&cc_file_b).unwrap();
    cc_b_reactivate.push_str(&format!(
        "{}\n",
        json!({
            "type": "user",
            "uuid": "u-b-reactivate",
            "sessionId": cc_sid_b,
            "cwd": ws_b.to_string_lossy(),
            "timestamp": "2026-12-06T07:08:00Z",
            "message": {"role": "user", "content": "Reactivating settled session!"}
        })
    ));
    fs::write(&cc_file_b, cc_b_reactivate).unwrap();
    let _ = store
        .run_watch_tick(true, now + 65_000, &AlwaysAliveProbe)
        .unwrap();
    let reactivated_status: String = Connection::open(&db_path)
        .unwrap()
        .query_row(
            "SELECT status FROM sessions WHERE session_id = ?1",
            [cc_sid_b],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        reactivated_status, "active",
        "Appending new turns to a previously settled_excluded session must reactivate it to 'active'!"
    );

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn streaming_preserve_projections_backups_and_fast_chain_keep_rss_bounded() {
    let dir = fresh_tmp_dir("streaming_rss_regression");
    let db_path = dir.join("canonical.sqlite");
    let backups_root = dir.join("backups");
    let ws = dir.join("workspace");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().to_string();
    let now = 1_796_634_000_000i64;

    let mut store = EventStore::open(&db_path).unwrap();
    let sid = "01a99999-1111-7222-8333-444455556666";

    // Seed a session with 40 turns + large raw_jsonl_line blobs to exercise projection reads,
    // O(1) title derivation, in-memory raw_jsonl_line stripping, and O(N) chain validation.
    let mut drafts = Vec::new();
    for i in 0..40usize {
        let role = if i % 2 == 0 { "user" } else { "assistant" };
        let mut p = BTreeMap::new();
        p.insert("role".into(), Value::String(role.into()));
        p.insert(
            "text".into(),
            Value::String(if i == 0 {
                "Investigate sustained_high_rss watchdog report".into()
            } else {
                format!("Turn {i} payload body")
            }),
        );
        p.insert("source_harness".into(), Value::String("claude-code".into()));
        p.insert(
            "raw_jsonl_line".into(),
            Value::String(format!("{{\"pad\":\"{}\"}}", "x".repeat(4096))),
        );
        drafts.push(EventDraft {
            event_id: format!("ev-rss-{i}"),
            session_id: sid.into(),
            actor_id: "ingest:claude-code".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: format!("2026-12-07T08:{:02}:00Z", i % 60),
            payload: p,
        });
    }
    for d in drafts {
        store.append_next(d).unwrap();
    }
    // O(1) first_user_message_text title derivation
    assert_eq!(
        store.session_title(sid).unwrap().as_deref(),
        Some("Investigate sustained_high_rss watchdog report")
    );

    // In-memory `raw_jsonl_line` stripping on `list_session_unchecked_fast` must NOT alter SQLite
    let fast_events = store.list_session_unchecked_fast(sid).unwrap();
    assert_eq!(fast_events.len(), 40);
    assert!(
        fast_events
            .iter()
            .all(|e| !e.payload.contains_key("raw_jsonl_line")),
        "list_session_unchecked_fast must strip unread raw_jsonl_line blobs in memory"
    );
    let verified_events = store.list_session(sid).unwrap();
    assert_eq!(verified_events.len(), 40);
    assert!(
        verified_events
            .iter()
            .all(|e| e.payload.contains_key("raw_jsonl_line")),
        "SQLite canonical storage must retain raw_jsonl_line intact"
    );

    // 1. Pre-existing Claude Code `.jsonl` WITHOUT trailing newline (tests separator + streaming copy)
    let cc_path = dir.join("claude").join(format!("{sid}.jsonl"));
    fs::create_dir_all(cc_path.parent().unwrap()).unwrap();
    let cc_prefix_line = json!({
        "type": "user",
        "uuid": "orig-cc-uuid-1",
        "sessionId": sid,
        "cwd": ws_str,
        "timestamp": "2026-12-07T07:00:00Z",
        "message": {"role": "user", "content": "x".repeat(512 * 1024)}
    })
    .to_string();
    // Intentionally omit trailing '\n'
    fs::write(&cc_path, cc_prefix_line.as_bytes()).unwrap();
    let cc_orig_len = cc_prefix_line.len();

    let cc_rep = store
        .project_to_claude_code(sid, sid, &cc_path, &ws_str, now)
        .unwrap();
    let cc_disk = fs::read(&cc_path).unwrap();
    assert_eq!(cc_rep.written_bytes, cc_disk.len());
    assert_eq!(&cc_disk[..cc_orig_len], cc_prefix_line.as_bytes());
    assert_eq!(cc_disk[cc_orig_len], b'\n');
    let cc_disk_sha = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&cc_disk));
    assert_eq!(cc_rep.content_sha256, cc_disk_sha);
    // Echo guard must suppress re-ingesting the projected Claude Code file
    let cc_reingest = store
        .ingest_jsonl_delta(
            sid,
            "claude-code",
            sid,
            &cc_path,
            None,
            now + 1000,
            &AlwaysAliveProbe,
        )
        .unwrap();
    assert!(cc_reingest.echo_suppressed);
    assert_eq!(cc_reingest.events_appended, 0);

    // Claude Desktop sibling must reuse current Claude Code transcript via streaming SHA-256
    // and streaming `ingest_claude_desktop_3p_code` must suppress echo without full-file `fs::read`
    let cd_rep = store
        .project_to_claude_desktop_code(
            sid,
            "claude-desktop",
            sid,
            &cc_path,
            None,
            &ws_str,
            now + 2000,
        )
        .unwrap();
    assert_eq!(cd_rep.content_sha256, cc_rep.content_sha256);
    assert_eq!(cd_rep.written_bytes, cc_rep.written_bytes);
    let cd_reingest = store
        .ingest_claude_desktop_3p_code(
            sid,
            "claude-desktop",
            sid,
            &cc_path,
            None,
            now + 3000,
            &AlwaysAliveProbe,
        )
        .unwrap();
    assert!(cd_reingest.echo_suppressed);
    assert_eq!(cd_reingest.events_appended, 0);

    // 2. Pre-existing Codex rollout `.jsonl` WITH trailing newline + large prefix
    let codex_home = dir.join("codex");
    let codex_rollout = codex_home
        .join("sessions")
        .join("2026")
        .join("12")
        .join("07")
        .join(format!("rollout-2026-12-07T07-00-00-{sid}.jsonl"));
    fs::create_dir_all(codex_rollout.parent().unwrap()).unwrap();
    let codex_prefix = format!(
        "{}\n",
        json!({
            "timestamp": "2026-12-07T07:00:00Z",
            "type": "session_meta",
            "payload": {"id": sid, "cwd": ws_str, "pad": "y".repeat(512 * 1024)}
        })
    );
    fs::write(&codex_rollout, codex_prefix.as_bytes()).unwrap();
    let codex_rep = store
        .project_to_codex(
            sid,
            sid,
            &codex_rollout,
            Some(&codex_home),
            &ws_str,
            now + 4000,
        )
        .unwrap();
    let codex_disk = fs::read(&codex_rollout).unwrap();
    assert_eq!(codex_rep.written_bytes, codex_disk.len());
    assert_eq!(&codex_disk[..codex_prefix.len()], codex_prefix.as_bytes());
    let codex_disk_sha = format!("{:x}", <sha2::Sha256 as sha2::Digest>::digest(&codex_disk));
    assert_eq!(codex_rep.content_sha256, codex_disk_sha);

    // 3. Streaming pristine backup & streaming restore must produce identical SHA-256 and bytes
    let gc_policy = nexus_memory_system_core::storage_gc::GcPolicy::default();
    let bak = store
        .record_pristine_backup(&codex_rollout, &backups_root, &gc_policy, now + 5000)
        .unwrap()
        .expect("backup snapshot created");
    assert_eq!(bak.content_sha256, codex_rep.content_sha256);
    assert_eq!(bak.size_bytes, codex_disk.len() as u64);
    assert_eq!(fs::read(&bak.backup_path).unwrap(), codex_disk);
    // Corrupt the on-disk target and verify streaming `restore_latest_backup` restores exact bytes
    fs::write(&codex_rollout, b"corrupted\n").unwrap();
    assert!(store.restore_latest_backup(&codex_rollout).unwrap());
    assert_eq!(fs::read(&codex_rollout).unwrap(), codex_disk);

    // 4. O(N) chain verification via `list_session` / `list_session_since` (`parse_with_trusted_prev`)
    // must still detect tampering in the hash chain
    let since_events = store.list_session_since(sid, 35).unwrap();
    assert_eq!(since_events.len(), 5);
    {
        let raw_conn = Connection::open(&db_path).unwrap();
        let ev20: String = raw_conn
            .query_row(
                "SELECT event_json FROM session_events WHERE session_id = ?1 AND sequence = 20",
                [sid],
                |r| r.get(0),
            )
            .unwrap();
        let tampered = ev20.replace("Turn 19 payload body", "TAMPERED payload body");
        raw_conn
            .execute(
                "UPDATE session_events SET event_json = ?1 WHERE session_id = ?2 AND sequence = 20",
                rusqlite::params![tampered, sid],
            )
            .unwrap();
    }
    assert!(
        store.list_session(sid).is_err(),
        "list_session must still reject tampered events in the hash chain!"
    );
    assert!(
        store.list_session_since(sid, 19).is_err(),
        "list_session_since must still reject tampered events in the hash chain!"
    );

    // 5. SQLite + OS allocator memory reclaim hook executes cleanly
    store.shrink_memory();

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn issue23_unfenced_sibling_ingest_must_not_poison_active_lease_fencing_token() {
    use nexus_memory_system_core::coordinator::AcquireOutcome;
    use nexus_memory_system_core::store::StoreError;
    use nexus_memory_system_core::vfs::NexusVfsBackend;
    use std::io::Write;

    let dir = fresh_tmp_dir("issue23-active-lease-fencing");
    let db_path = dir.join("canonical.sqlite");
    let mut store = EventStore::open(&db_path).unwrap();
    let now = 1_797_010_568_000_i64;
    let sid = "11111111-2222-4333-8444-555555555523";

    // 1. Claude Code acquires an active exclusive lease and binds its JSONL transcript
    let lease = match store
        .acquire_session_lock(
            AcquireRequest {
                session_id: sid.into(),
                actor_id: "harness:claude-code:pid:4242".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(4242),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 5_000,
                now_ms: now,
            },
            &AlwaysAliveProbe,
        )
        .unwrap()
    {
        AcquireOutcome::Granted {
            lease,
            reentrant_renewed,
        } => {
            assert!(!reentrant_renewed);
            lease
        }
        other => panic!("expected initial lease grant, got {other:?}"),
    };

    let cc_path = dir.join("claude").join(format!("{sid}.jsonl"));
    fs::create_dir_all(cc_path.parent().unwrap()).unwrap();
    let turn1 = format!(
        "{}\n",
        json!({
            "type": "user",
            "uuid": "cc-turn-1",
            "sessionId": sid,
            "timestamp": "2026-12-11T17:36:08.100Z",
            "message": {"role": "user", "content": "Initial Claude turn under active lease"}
        })
    );
    fs::write(&cc_path, turn1.as_bytes()).unwrap();

    store
        .bind_harness_session(
            sid,
            "claude-code",
            sid,
            &cc_path.to_string_lossy(),
            "cow_mirror",
            now,
        )
        .unwrap();

    let tick1 = store
        .run_watch_tick_with_discovery(false, false, now + 1_000, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(tick1.binding_errors, 0);
    assert!(tick1.binding_error_samples.is_empty());
    assert!(tick1.events_appended >= 1);

    // 2. While Claude Code STILL holds `lease`, mesh discovery performs an unfenced
    // sibling backfill (`lease_id = None`) from a linked Codex transcript.
    let codex_path = dir.join("codex").join(format!("rollout-{sid}.jsonl"));
    fs::create_dir_all(codex_path.parent().unwrap()).unwrap();
    let codex_lines = format!(
        "{}\n{}\n",
        json!({
            "timestamp": "2026-12-11T17:33:00.000Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "user",
                "content": [{"type": "input_text", "text": "Historical Codex sibling turn"}]
            }
        }),
        json!({
            "timestamp": "2026-12-11T17:33:01.000Z",
            "type": "response_item",
            "payload": {
                "type": "message",
                "role": "assistant",
                "content": [{"type": "output_text", "text": "Historical Codex sibling reply"}]
            }
        })
    );
    fs::write(&codex_path, codex_lines.as_bytes()).unwrap();

    let sibling_ing = store
        .ingest_jsonl_delta(
            sid,
            "codex",
            sid,
            &codex_path,
            None,
            now + 2_000,
            &AlwaysAliveProbe,
        )
        .unwrap();
    assert_eq!(sibling_ing.events_appended, 2);

    // The unfenced sibling backfill must reuse the live lease's fencing token so it does
    // not advance `session_events.fencing_token` past `lease.fencing_token`.
    let events_after_sibling = store.list_session(sid).unwrap();
    assert_eq!(
        events_after_sibling.last().unwrap().fencing_token,
        lease.fencing_token
    );

    // 3. Re-entrant lease renewal + VFS write-back by the active lock holder must also
    // keep the active lease's fencing token unpoisoned.
    let renewed = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: sid.into(),
                actor_id: "harness:claude-code:pid:4242".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(4242),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 5_000,
                now_ms: now + 5_000,
            },
            &AlwaysAliveProbe,
        )
        .unwrap();
    assert!(matches!(
        renewed,
        AcquireOutcome::Granted {
            reentrant_renewed: true,
            ..
        }
    ));

    let mut vfs = NexusVfsBackend::default();
    let vfs_payload = serde_json::to_vec(&json!({
        "messages": [
            {"role": "user", "text": "Initial Claude turn under active lease"},
            {"role": "user", "text": "Historical Codex sibling turn"},
            {"role": "assistant", "text": "Historical Codex sibling reply"},
            {"role": "assistant", "text": "VFS write-back turn while lock held"}
        ]
    }))
    .unwrap();
    let vfs_rep = vfs
        .write_virtual_session(
            &mut store,
            std::path::Path::new("/sessions/portable.json"),
            sid,
            "portable",
            "claude-code",
            Some(4242),
            &vfs_payload,
            now + 6_000,
            &AlwaysAliveProbe,
        )
        .unwrap();
    assert_eq!(vfs_rep.events_appended, 1);
    assert_eq!(
        store
            .list_session(sid)
            .unwrap()
            .last()
            .unwrap()
            .fencing_token,
        lease.fencing_token
    );

    // 4. Claude Code appends a new turn while STILL holding the same re-entrant lease.
    // Previously this failed on every watch tick with `ProtocolError("stale fencing_token")`!
    {
        let mut f = fs::OpenOptions::new().append(true).open(&cc_path).unwrap();
        let turn2 = format!(
            "{}\n",
            json!({
                "type": "assistant",
                "uuid": "cc-turn-2",
                "sessionId": sid,
                "timestamp": "2026-12-11T17:36:22.672Z",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "Follow-up turn under same active lease"}]}
            })
        );
        f.write_all(turn2.as_bytes()).unwrap();
    }

    let tick2 = store
        .run_watch_tick_with_discovery(false, false, now + 10_000, &AlwaysAliveProbe)
        .unwrap();
    assert_eq!(
        tick2.binding_errors, 0,
        "active lease holder must not fail with stale fencing_token after sibling backfill: {:?}",
        tick2.binding_error_samples
    );
    assert!(tick2.binding_error_samples.is_empty());
    assert!(tick2.events_appended >= 1);

    // 5. Fencing security invariant preserved: once `lease` expires and a new lease is granted
    // with a strictly higher fencing token, writes using the old lease are still rejected.
    let lease2 = match store
        .acquire_session_lock(
            AcquireRequest {
                session_id: sid.into(),
                actor_id: "harness:codex:pid:9999".into(),
                harness_id: "codex".into(),
                owner_pid: Some(9999),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 5_000,
                now_ms: now + 60_000,
            },
            &AlwaysAliveProbe,
        )
        .unwrap()
    {
        AcquireOutcome::Granted { lease, .. } => lease,
        other => panic!("expected post-expiry lease grant, got {other:?}"),
    };
    assert!(
        lease2.fencing_token.parse::<u64>().unwrap() > lease.fencing_token.parse::<u64>().unwrap()
    );
    let mut zombie_payload = BTreeMap::new();
    zombie_payload.insert("role".into(), Value::String("user".into()));
    zombie_payload.insert("text".into(), Value::String("stale write".into()));
    let zombie_err = store
        .append_fenced(
            &lease.lease_id,
            EventDraft {
                event_id: format!("zombie-{sid}"),
                session_id: sid.into(),
                actor_id: lease.actor_id.clone(),
                fencing_token: lease.fencing_token.clone(),
                event_type: "message.appended".into(),
                recorded_at: "2026-12-11T17:37:08.000Z".into(),
                payload: zombie_payload,
            },
            now + 61_000,
            &AlwaysAliveProbe,
        )
        .unwrap_err();
    assert!(matches!(zombie_err, StoreError::FencedOut(_)));

    let _ = fs::remove_dir_all(&dir);
}
