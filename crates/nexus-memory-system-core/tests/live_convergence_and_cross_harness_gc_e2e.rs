//! End-to-End Verification for:
//! 1. T3 Code settled (auto & manual), archived, deleted, delegated/subagent/mcp, and scheduled
//!    ephemeral session exclusion across ALL providers AND live `nexus-hook` IPC guard.
//! 2. Non-append Authoritative Lifecycle Convergence (T3 settling/archiving convergence preserving
//!    pre-existing native history, plus standalone deletion/archive propagation across 5 harnesses).
//! 3. Cross-Harness GC Engine (generous cold/project-overflow thresholds, bounded archive caps,
//!    orphan artifact sweep, SQLite VACUUM, dry-run invariance, and Magpie-protected vs standalone
//!    Resource GC).

use nexus_memory_system_core::antigravity_native::{
    encode_antigravity_file_uri, encode_raw_summary_blob, upsert_agyhub_summaries_proto,
    upsert_antigravity_summary_and_fts, write_antigravity_conv_db,
};
use nexus_memory_system_core::convergence::run_authoritative_convergence_pass;
use nexus_memory_system_core::coordinator::OsProcessProbe;
use nexus_memory_system_core::cross_harness_gc::{
    run_cross_harness_gc_with_probe, ColdSessionAction, CrossHarnessGcPolicy,
};
use nexus_memory_system_core::ipc::{dispatch_ipc_request, IpcRequest, IpcResponse};
use nexus_memory_system_core::mesh_sync::LIVE_FIVE_HARNESSES;
use nexus_memory_system_core::runtime_guards::GuiProcessProbe;
use nexus_memory_system_core::store::EventStore;
use rusqlite::{params, Connection};
use serde_json::json;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

struct TempDir(PathBuf);
impl TempDir {
    fn new(prefix: &str) -> Self {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let p = std::env::temp_dir().join(format!("{prefix}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct NoGuiProbe;
impl GuiProcessProbe for NoGuiProbe {
    fn is_gui_running(&self, _harness_id: &str) -> bool {
        false
    }
}

fn init_codex_dbs(codex_dir: &Path) {
    fs::create_dir_all(codex_dir.join("sessions")).unwrap();
    let s5 = Connection::open(codex_dir.join("state_5.sqlite")).unwrap();
    s5.execute_batch(
        "CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            rollout_path TEXT NOT NULL DEFAULT '',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            source TEXT NOT NULL DEFAULT 'cli',
            model_provider TEXT NOT NULL DEFAULT 'openai',
            cwd TEXT NOT NULL DEFAULT '',
            title TEXT NOT NULL DEFAULT '',
            sandbox_policy TEXT NOT NULL DEFAULT '{}',
            approval_mode TEXT NOT NULL DEFAULT 'never',
            tokens_used INTEGER NOT NULL DEFAULT 0,
            has_user_event INTEGER NOT NULL DEFAULT 1,
            archived INTEGER NOT NULL DEFAULT 0,
            archived_at INTEGER,
            git_sha TEXT,
            git_branch TEXT,
            git_origin_url TEXT,
            cli_version TEXT NOT NULL DEFAULT '0.173.0',
            first_user_message TEXT NOT NULL DEFAULT '',
            agent_nickname TEXT,
            agent_role TEXT,
            memory_mode TEXT NOT NULL DEFAULT 'enabled',
            model TEXT,
            reasoning_effort TEXT,
            agent_path TEXT,
            forked_from_id TEXT
         );",
    )
    .unwrap();
    let th = Connection::open(codex_dir.join("thread_history_1.sqlite")).unwrap();
    th.execute_batch(
        "CREATE TABLE thread_turns (
            thread_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            rollout_ordinal INTEGER NOT NULL,
            status TEXT NOT NULL,
            error_json TEXT,
            started_at INTEGER NOT NULL,
            completed_at INTEGER,
            duration_ms INTEGER,
            first_user_item_id TEXT,
            final_agent_item_id TEXT,
            rollout_byte_offset INTEGER NOT NULL DEFAULT 0,
            rollout_end_ordinal INTEGER NOT NULL DEFAULT 0,
            rollout_end_byte_offset INTEGER NOT NULL DEFAULT 0,
            root_turn_id TEXT,
            PRIMARY KEY (thread_id, turn_id)
         );
         CREATE TABLE thread_items (
            thread_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            item_id TEXT NOT NULL,
            rollout_ordinal INTEGER NOT NULL,
            created_at_ms INTEGER NOT NULL,
            item_json TEXT NOT NULL,
            item_type TEXT NOT NULL,
            updated_at_ordinal INTEGER NOT NULL DEFAULT 0,
            started_at_ms INTEGER,
            completed_at_ms INTEGER,
            PRIMARY KEY (thread_id, item_id)
         );
         CREATE TABLE thread_history_projection_state (
            thread_id TEXT PRIMARY KEY,
            next_rollout_byte_offset INTEGER NOT NULL DEFAULT 0,
            next_rollout_ordinal INTEGER NOT NULL DEFAULT 0
         );",
    )
    .unwrap();
}

fn init_antigravity_dbs(ag_root: &Path) {
    fs::create_dir_all(ag_root.join("conversations")).unwrap();
    fs::create_dir_all(ag_root.join("annotations")).unwrap();
    fs::create_dir_all(ag_root.join("brain")).unwrap();
    let db = Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
    db.execute_batch(
        "CREATE TABLE conversation_summaries (
            conversation_id text PRIMARY KEY,
            title text NOT NULL DEFAULT '',
            preview text NOT NULL DEFAULT '',
            step_count integer NOT NULL DEFAULT 0,
            last_modified_time datetime NOT NULL,
            workspace_uris text NOT NULL,
            status text NOT NULL DEFAULT '',
            source text NOT NULL DEFAULT '',
            project_id text NOT NULL DEFAULT '',
            agent_name text NOT NULL DEFAULT '',
            parent_conversation_id text NOT NULL DEFAULT '',
            nesting_depth integer NOT NULL DEFAULT 0,
            battle_id text NOT NULL DEFAULT '',
            winning_conversation_id text NOT NULL DEFAULT '',
            not_fully_idle numeric NOT NULL DEFAULT false,
            killed numeric NOT NULL DEFAULT false,
            last_user_input_time datetime NOT NULL,
            last_user_input_step_index integer NOT NULL DEFAULT -1,
            app_data_dir text NOT NULL DEFAULT '',
            raw_summary blob,
            group_id text NOT NULL DEFAULT ''
         );
         CREATE VIRTUAL TABLE conversations_fts USING fts5(
            conversation_id UNINDEXED,
            chunk_index UNINDEXED,
            chunk_first_step UNINDEXED,
            chunk_last_step UNINDEXED,
            last_modified_time UNINDEXED,
            step_count UNINDEXED,
            last_step_created_at UNINDEXED,
            archived UNINDEXED,
            user_step_byte_offsets UNINDEXED,
            agent_step_byte_offsets UNINDEXED,
            title, workspace, project, user_body, agent_body
         );",
    )
    .unwrap();
    fs::write(ag_root.join("agyhub_summaries_proto.pb"), []).unwrap();
}

fn init_t3_db(home: &Path) -> Connection {
    let p = home.join(".t3/userdata/statev2.sqlite");
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    let conn = Connection::open(&p).unwrap();
    conn.execute_batch(
        "CREATE TABLE projection_projects (
            project_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            workspace_root TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            title TEXT NOT NULL,
            default_provider TEXT,
            runtime_mode TEXT,
            interaction_mode TEXT,
            active_provider_thread_id TEXT,
            created_at TEXT,
            updated_at TEXT,
            archived_at TEXT,
            deleted_at TEXT,
            payload_json TEXT NOT NULL
         );
         CREATE TABLE orchestration_v2_projection_provider_threads (
            provider_thread_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            provider TEXT NOT NULL,
            first_run_ordinal INTEGER DEFAULT 1,
            payload_json TEXT NOT NULL
         );
         CREATE TABLE scheduled_tasks (
            task_id TEXT PRIMARY KEY,
            thread_id TEXT,
            thread_mode TEXT
         );",
    )
    .unwrap();
    conn
}

fn seed_antigravity_conv(
    ag_root: &Path,
    conv_id: &str,
    title: &str,
    ws_path: &str,
    proj_id: &str,
    ts_ms: i64,
    killed: i64,
) {
    let conv_db = ag_root.join(format!("conversations/{conv_id}.db"));
    let ws_uri = encode_antigravity_file_uri(ws_path);
    let turns = vec![
        (
            "user".into(),
            format!("Prompt for {title}"),
            "2026-10-01T00:00:00Z".into(),
        ),
        (
            "assistant".into(),
            format!("Reply for {title}"),
            "2026-10-01T00:00:05Z".into(),
        ),
    ];
    let _ = write_antigravity_conv_db(
        &conv_db,
        conv_id,
        conv_id,
        proj_id,
        &ws_uri,
        &turns,
        ts_ms,
        ts_ms + 500,
    )
    .unwrap();
    let raw_sum = encode_raw_summary_blob(
        title,
        2,
        ts_ms,
        ts_ms + 500,
        ts_ms,
        0,
        conv_id,
        &ws_uri,
        &[],
    );
    upsert_antigravity_summary_and_fts(
        &ag_root.join("conversation_summaries.db"),
        conv_id,
        title,
        title,
        &ws_uri,
        ws_path,
        proj_id,
        proj_id,
        "",
        "",
        &turns,
        0,
        ts_ms,
        ts_ms + 500,
        &raw_sum,
    )
    .unwrap();
    if killed != 0 {
        let rw = Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
        rw.execute(
            "UPDATE conversation_summaries SET killed = ?1 WHERE conversation_id = ?2",
            params![killed, conv_id],
        )
        .unwrap();
    }
    let _ = upsert_agyhub_summaries_proto(ag_root, conv_id, &raw_sum).unwrap();
    let bdir = ag_root.join("brain").join(conv_id);
    fs::create_dir_all(&bdir).unwrap();
    fs::write(bdir.join("artifact.bin"), vec![42u8; 4096]).unwrap();
}

#[test]
fn t3_settled_archived_delegated_and_scheduled_excluded_plus_safe_convergence() {
    let tmp = TempDir::new("nexus-t3-settled-conv");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("RepoMain");
    fs::create_dir_all(&repo).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now_ms = 1_796_360_000_000i64;

    init_codex_dbs(&home.join(".codex"));
    init_antigravity_dbs(&home.join(".gemini/antigravity"));
    fs::create_dir_all(home.join(".gemini/config/projects")).unwrap();
    fs::write(home.join(".gemini/projects.json"), r#"{"projects":{}}"#).unwrap();
    fs::create_dir_all(
        home.join("Library/Application Support/Claude/claude-code-sessions/org-1/usr-1"),
    )
    .unwrap();

    let t3 = init_t3_db(&home);
    t3.execute(
        "INSERT INTO projection_projects(project_id, title, workspace_root) VALUES ('p1', 'RepoMain', ?1)",
        [&repo_str],
    )
    .unwrap();

    // 1. Active user T3 thread (MUST sync)
    let active_t3 = "11111111-1111-4111-8111-111111111111";
    let active_acp = "aaaaaaaa-1111-4111-8111-111111111111";
    t3.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?1,'p1','Active Long Session','antigravity','full-access','default',NULL,'2026-12-01T00:00:00Z','2026-12-04T00:00:00Z',NULL,NULL,?2)",
        params![active_t3, json!({"settledAt": null, "settledOverride": null}).to_string()],
    )
    .unwrap();
    t3.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-active', ?1, 'antigravity', 1, ?2)",
        params![active_t3, json!({"driver":"antigravity","nativeThreadRef":{"driver":"antigravity","nativeId":active_acp}}).to_string()],
    )
    .unwrap();

    // 2. Settled T3 thread (MUST NOT sync)
    let settled_t3 = "22222222-2222-4222-8222-222222222222";
    let settled_acp = "bbbbbbbb-2222-4222-8222-222222222222";
    t3.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?1,'p1','Auto Settled Temp','antigravity','full-access','default',NULL,'2026-12-01T00:00:00Z','2026-12-04T00:00:00Z',NULL,NULL,?2)",
        params![settled_t3, json!({"settledAt": "2026-12-03T12:00:00Z", "settledOverride": "settled"}).to_string()],
    )
    .unwrap();
    t3.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-settled', ?1, 'antigravity', 1, ?2)",
        params![settled_t3, json!({"driver":"antigravity","nativeThreadRef":{"driver":"antigravity","nativeId":settled_acp}}).to_string()],
    )
    .unwrap();

    // 3. Archived T3 thread (MUST NOT sync)
    let archived_t3 = "33333333-3333-4333-8333-333333333333";
    let archived_acp = "cccccccc-3333-4333-8333-333333333333";
    t3.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?1,'p1','Archived Temp','antigravity','full-access','default',NULL,'2026-12-01T00:00:00Z','2026-12-04T00:00:00Z','2026-12-03T12:00:00Z',NULL,?2)",
        params![archived_t3, json!({"archivedAt": "2026-12-03T12:00:00Z"}).to_string()],
    )
    .unwrap();
    t3.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-archived', ?1, 'antigravity', 1, ?2)",
        params![archived_t3, json!({"driver":"antigravity","nativeThreadRef":{"driver":"antigravity","nativeId":archived_acp}}).to_string()],
    )
    .unwrap();

    // 4. Delegated Codex subagent thread (MUST be blocked even on direct `nexus-hook` IngestJsonl!)
    let delegated_t3 = "thread:delegated-task:smoke-test-01";
    let delegated_codex = "dddddddd-4444-4444-8444-444444444444";
    t3.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?1,'p1','Smoke check t3-delegate','magpie-codex','full-access','default',NULL,'2026-12-03T00:00:00Z','2026-12-04T00:00:00Z',NULL,NULL,?2)",
        params![delegated_t3, json!({"settledAt": "2026-12-03T17:59:55Z", "lineage": {"parentThreadId": active_t3}}).to_string()],
    )
    .unwrap();
    t3.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-del', ?1, 'magpie-codex', 1, ?2)",
        params![delegated_t3, json!({"driver":"codex","nativeThreadRef":{"driver":"codex","nativeId":delegated_codex}}).to_string()],
    )
    .unwrap();

    // 5. Scheduled fresh_session ephemeral thread (MUST NOT sync)
    let sched_t3 = "55555555-5555-4555-8555-555555555555";
    let sched_acp = "eeeeeeee-5555-4555-8555-555555555555";
    t3.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES (?1,'p1','8-Hour Digest','antigravity','full-access','default',NULL,'2026-12-03T00:00:00Z','2026-12-04T00:00:00Z',NULL,NULL,'{}')",
        [sched_t3],
    )
    .unwrap();
    t3.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-sched', ?1, 'antigravity', 1, ?2)",
        params![sched_t3, json!({"driver":"antigravity","nativeThreadRef":{"driver":"antigravity","nativeId":sched_acp}}).to_string()],
    )
    .unwrap();
    t3.execute(
        "INSERT INTO scheduled_tasks VALUES ('st-1', ?1, 'fresh_session')",
        [sched_t3],
    )
    .unwrap();

    // Seed ACP conversation DBs for active, settled, archived, scheduled
    let acp_root = home.join(".t3/userdata/providers/antigravity/prof1/antigravity-acp");
    init_antigravity_dbs(&acp_root);
    for (cid, ttl) in [
        (active_acp, "Active Long Session"),
        (settled_acp, "Auto Settled Temp"),
        (archived_acp, "Archived Temp"),
        (sched_acp, "8-Hour Digest"),
    ] {
        seed_antigravity_conv(&acp_root, cid, ttl, &repo_str, "p1", now_ms, 0);
    }

    // Seed delegated Codex rollout file
    let del_rollout = home.join(format!(
        ".codex/sessions/2026/12/04/rollout-2026-12-04T00-00-00-{delegated_codex}.jsonl"
    ));
    fs::create_dir_all(del_rollout.parent().unwrap()).unwrap();
    fs::write(
        &del_rollout,
        format!(
            "{}\n{}\n",
            json!({"type":"session_meta","payload":{"id":delegated_codex,"cwd":repo_str}}),
            json!({"type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"smoke"}]}})
        ),
    )
    .unwrap();

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let probe = OsProcessProbe;
    let harnesses: Vec<String> = LIVE_FIVE_HARNESSES.iter().map(|s| s.to_string()).collect();
    store
        .register_session_watch_mesh("live5", &home, None, "", &harnesses, true, now_ms)
        .unwrap();

    // Live `nexus-hook` IPC attempt on the delegated Codex subagent MUST be cleanly ignored!
    let (resp, _) = dispatch_ipc_request(
        &mut store,
        IpcRequest::IngestJsonl {
            session_id: delegated_codex.into(),
            harness_id: "codex".into(),
            native_session_id: delegated_codex.into(),
            path: del_rollout.to_string_lossy().into_owned(),
            lease_id: None,
        },
        &probe,
    );
    match resp {
        IpcResponse::Ingested { report } => {
            assert_eq!(report.events_appended, 0);
            assert!(report.echo_suppressed);
        }
        other => panic!("expected clean no-op Ingested response, got {other:?}"),
    }
    assert!(store
        .get_binding(delegated_codex, "codex")
        .unwrap()
        .is_none());

    // Run discovery: ONLY `active_acp` should be discovered and projected!
    let disc = store
        .run_session_mesh_discovery_pass(now_ms + 1_000, &probe)
        .unwrap();
    assert_eq!(disc.new_sessions_discovered, 1);
    assert!(store
        .get_binding(active_acp, "antigravity")
        .unwrap()
        .is_some());
    assert!(store
        .get_binding(settled_acp, "antigravity")
        .unwrap()
        .is_none());
    assert!(store
        .get_binding(archived_acp, "antigravity")
        .unwrap()
        .is_none());
    assert!(store
        .get_binding(sched_acp, "antigravity")
        .unwrap()
        .is_none());
    assert!(store
        .get_binding(delegated_codex, "codex")
        .unwrap()
        .is_none());
    assert!(home
        .join(format!(".gemini/antigravity/conversations/{active_acp}.db"))
        .is_file());

    // Now mark `active_t3` as `settled` in T3 Code -> convergence MUST remove pure Nexus-created
    // mirror copies across standalone harnesses AND purge canonical ghost, while leaving T3 ACP untouched!
    t3.execute(
        "UPDATE orchestration_v2_projection_threads SET payload_json = ?1 WHERE thread_id = ?2",
        params![
            json!({"settledAt":"2026-12-04T01:00:00Z","settledOverride":"settled"}).to_string(),
            active_t3
        ],
    )
    .unwrap();
    let conv = run_authoritative_convergence_pass(&mut store, now_ms + 5_000).unwrap();
    assert_eq!(conv.t3_ephemeral_converged, 1);
    assert!(conv.sibling_entries_deleted >= 3);
    assert!(
        !home
            .join(format!(".gemini/antigravity/conversations/{active_acp}.db"))
            .exists(),
        "pure Nexus mirror copy must be cleaned when T3 thread becomes settled"
    );
    assert!(
        acp_root
            .join(format!("conversations/{active_acp}.db"))
            .is_file(),
        "T3 ACP source DB must remain 100% read-only untouched"
    );
    assert!(store.session_metadata(active_acp).unwrap().is_none());
}

#[test]
fn standalone_deletion_and_archival_propagate_authoritatively_across_harnesses() {
    let tmp = TempDir::new("nexus-standalone-conv");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("AppProj");
    fs::create_dir_all(&repo).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now_ms = 1_796_360_000_000i64;

    init_codex_dbs(&home.join(".codex"));
    init_antigravity_dbs(&home.join(".gemini/antigravity"));
    fs::create_dir_all(home.join(".gemini/config/projects")).unwrap();
    fs::write(home.join(".gemini/projects.json"), r#"{"projects":{}}"#).unwrap();
    let cd_dir = home.join("Library/Application Support/Claude/claude-code-sessions/org-1/usr-1");
    fs::create_dir_all(&cd_dir).unwrap();

    // Seed a standalone Claude Code session
    let sid = "99999999-1111-4111-8111-111111111111";
    let enc = nexus_memory_system_core::adapters_tier1::claude_project_directory_name(&repo_str);
    let cc_path = home.join(format!(".claude/projects/{enc}/{sid}.jsonl"));
    fs::create_dir_all(cc_path.parent().unwrap()).unwrap();
    fs::write(
        &cc_path,
        format!(
            "{}\n{}\n",
            json!({"type":"user","uuid":"u1","parentUuid":null,"isSidechain":false,"sessionId":sid,"cwd":repo_str,"timestamp":"2026-12-04T00:00:00Z","message":{"role":"user","content":"Hello sync"}}),
            json!({"type":"assistant","uuid":"a1","parentUuid":"u1","isSidechain":false,"sessionId":sid,"cwd":repo_str,"timestamp":"2026-12-04T00:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"Synced ok"}]}})
        ),
    )
    .unwrap();

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let probe = OsProcessProbe;
    let harnesses: Vec<String> = LIVE_FIVE_HARNESSES.iter().map(|s| s.to_string()).collect();
    store
        .register_session_watch_mesh("live5", &home, None, "", &harnesses, true, now_ms)
        .unwrap();

    // Discover & project to all 5 harnesses
    let tick1 = store.run_watch_tick(true, now_ms + 1_000, &probe).unwrap();
    assert_eq!(tick1.mesh_sessions_discovered, 1);
    let ag_conv = home.join(format!(".gemini/antigravity/conversations/{sid}.db"));
    assert!(ag_conv.is_file());
    assert!(cd_dir.join(format!("local_{sid}.json")).is_file());

    // Delete the authoritative Claude Code transcript -> next full tick MUST propagate deletion!
    fs::remove_file(&cc_path).unwrap();
    let tick2 = store.run_watch_tick(true, now_ms + 5_000, &probe).unwrap();
    assert_eq!(tick2.sessions_converged, 1);
    assert!(
        !ag_conv.exists(),
        "Antigravity sibling must be removed on delete convergence"
    );
    assert!(
        !cd_dir.join(format!("local_{sid}.json")).exists(),
        "Claude Desktop sibling must be removed on delete convergence"
    );
    let s5 = Connection::open(home.join(".codex/state_5.sqlite")).unwrap();
    let codex_cnt: i64 = s5
        .query_row("SELECT COUNT(*) FROM threads WHERE id = ?1", [sid], |r| {
            r.get(0)
        })
        .unwrap();
    assert_eq!(
        codex_cnt, 0,
        "Codex sibling row must be deleted on delete convergence"
    );
    assert!(store.session_metadata(sid).unwrap().is_none());
}

#[test]
fn cross_harness_gc_enforces_cold_age_archive_caps_orphans_vacuum_and_magpie_guard() {
    let tmp = TempDir::new("nexus-cross-gc");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("BigProject");
    fs::create_dir_all(&repo).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now_ms = 1_796_360_000_000i64;
    let now_sec = now_ms / 1_000;

    init_codex_dbs(&home.join(".codex"));
    init_antigravity_dbs(&home.join(".gemini/antigravity"));
    fs::create_dir_all(home.join(".gemini/config/projects")).unwrap();

    // T3 DB protecting ONE very old (200d) but STILL ACTIVE long session!
    let t3 = init_t3_db(&home);
    let protected_long_id = "01a0b8fc-631c-7cc0-bbeb-c8681babfabf";
    t3.execute(
        "INSERT INTO orchestration_v2_projection_threads VALUES ('t3-active-long','p1','Active Long','antigravity','full-access','default',NULL,'2026-05-01T00:00:00Z','2026-12-04T00:00:00Z',NULL,NULL,'{}')",
        [],
    )
    .unwrap();
    t3.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('pt-long','t3-active-long','codex',1,?1)",
        [json!({"driver":"codex","nativeThreadRef":{"driver":"codex","nativeId":protected_long_id}}).to_string()],
    )
    .unwrap();

    // Seed Codex threads:
    // - 1 T3-active protected (200d old timestamp, MUST BE KEPT!)
    // - 2 normal active (10d & 60d old, MUST BE KEPT!)
    // - 1 cold active (160d old -> archived/purged)
    // - 5 already archived (20d..140d old, with max_archived=2 & archived_days=90 -> keeps 2, purges 3!)
    // - 1 orphan rollout .jsonl not in state_5.sqlite
    {
        let s5 = Connection::open(home.join(".codex/state_5.sqlite")).unwrap();
        let insert_codex = |id: &str, age_days: i64, arch: i64| {
            let rpath = home.join(format!(
                ".codex/sessions/rollout-2026-06-01T00-00-00-{id}.jsonl"
            ));
            fs::write(&rpath, format!("{{\"id\":\"{id}\"}}\n")).unwrap();
            let ts = now_sec - age_days * 86_400;
            s5.execute(
                "INSERT INTO threads(id, rollout_path, created_at, updated_at, cwd, title, archived)
                 VALUES (?1, ?2, ?3, ?3, ?4, ?1, ?5)",
                params![id, rpath.to_string_lossy().to_string(), ts, repo_str, arch],
            )
            .unwrap();
        };
        insert_codex(protected_long_id, 200, 0);
        insert_codex("10000000-0000-4000-8000-000000000001", 10, 0);
        insert_codex("10000000-0000-4000-8000-000000000002", 60, 0);
        insert_codex("10000000-0000-4000-8000-000000000003", 160, 0);
        insert_codex("20000000-0000-4000-8000-000000000001", 20, 1);
        insert_codex("20000000-0000-4000-8000-000000000002", 30, 1);
        insert_codex("20000000-0000-4000-8000-000000000003", 40, 1);
        insert_codex("20000000-0000-4000-8000-000000000004", 110, 1);
        insert_codex("20000000-0000-4000-8000-000000000005", 140, 1);
    }
    let orphan_rollout = home.join(
        ".codex/sessions/rollout-2026-06-01T00-00-00-ffffffff-ffff-4fff-8fff-ffffffffffff.jsonl",
    );
    fs::write(&orphan_rollout, "{\"orphan\":true}\n").unwrap();
    // Backdate orphan rollout mtime > 24h so recent-grace doesn't protect it
    let old_time = filetime_helper_set_old(&orphan_rollout);
    assert!(old_time);

    // Seed Antigravity: 1 recent (5d), 3 killed archived (15d, 25d, 130d) + 1 orphan brain dir
    let ag_root = home.join(".gemini/antigravity");
    seed_antigravity_conv(
        &ag_root,
        "30000000-0000-4000-8000-000000000001",
        "Recent AG",
        &repo_str,
        "p1",
        now_ms - 5 * DAY_MS,
        0,
    );
    seed_antigravity_conv(
        &ag_root,
        "30000000-0000-4000-8000-000000000002",
        "Killed AG 1",
        &repo_str,
        "p1",
        now_ms - 15 * DAY_MS,
        1,
    );
    seed_antigravity_conv(
        &ag_root,
        "30000000-0000-4000-8000-000000000003",
        "Killed AG 2",
        &repo_str,
        "p1",
        now_ms - 25 * DAY_MS,
        1,
    );
    seed_antigravity_conv(
        &ag_root,
        "30000000-0000-4000-8000-000000000004",
        "Killed AG 3",
        &repo_str,
        "p1",
        now_ms - 130 * DAY_MS,
        1,
    );

    // Seed Magpie manager + dangling skill symlink + dead MCP server in `.claude.json` + orphan Codex Nexus MCP block
    fs::create_dir_all(home.join(".config/magpie")).unwrap();
    fs::write(home.join(".config/magpie/library.json"), r#"{"skills":[]}"#).unwrap();
    let claude_skills = home.join(".claude/skills");
    fs::create_dir_all(&claude_skills).unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        home.join("does-not-exist-skill"),
        claude_skills.join("broken-skill-link"),
    )
    .unwrap();
    let missing_bin = tmp
        .path()
        .join("nonexistent_dead_mcp_bin")
        .to_string_lossy()
        .into_owned();
    fs::write(
        home.join(".claude.json"),
        json!({"mcpServers": {"dead_local": {"command": missing_bin}, "magpie": {"url": "http://127.0.0.1:41999/mcp/magpie/hub/"}}}).to_string(),
    )
    .unwrap();
    fs::write(
        home.join(".codex/config.toml"),
        "model = \"gpt-6\"\n# BEGIN NEXUS_MEMORY_MCP\n[mcp_servers.stale_nexus]\ncommand = \"/bin/false\"\n# END NEXUS_MEMORY_MCP\n",
    )
    .unwrap();

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let policy_dry = CrossHarnessGcPolicy {
        session_cold_max_age_days: 120,
        max_sessions_per_project: 100,
        max_archived_sessions_per_harness: 2,
        archived_max_age_days: 90,
        cold_session_action: ColdSessionAction::Archive,
        clean_t3_ephemeral_leaks: true,
        gc_resources: true,
        respect_external_resource_manager: true,
        vacuum_sqlite_stores: true,
        dry_run: true,
    };

    // 1. Dry-run MUST report exact candidates without mutating anything!
    let dry_rep =
        run_cross_harness_gc_with_probe(&mut store, &home, &policy_dry, now_ms, &NoGuiProbe)
            .unwrap();
    assert!(dry_rep.dry_run);
    assert_eq!(dry_rep.external_resource_manager.as_deref(), Some("magpie"));
    assert!(dry_rep.resources.external_manager_protected);
    assert_eq!(dry_rep.resources.externally_managed_advisory.len(), 1);
    assert_eq!(
        dry_rep.resources.externally_managed_advisory[0].name,
        "dead_local"
    );
    let codex_dry = dry_rep
        .harnesses
        .iter()
        .find(|h| h.harness_id == "codex")
        .unwrap();
    assert_eq!(codex_dry.total_scanned, 9);
    assert_eq!(
        codex_dry.active_kept, 3,
        "protected 200d T3 session + 10d + 60d must stay active"
    );
    assert_eq!(
        codex_dry.archived_kept, 2,
        "archive cap must keep newest 2 archived"
    );
    assert_eq!(
        codex_dry.sessions_deleted, 4,
        "3 excess/old archived + 1 cold 160d exceeding archive cap"
    );
    assert_eq!(codex_dry.orphans_deleted, 1);
    // Dry-run invariant: orphan file & dead MCP untouched!
    assert!(orphan_rollout.is_file());
    assert!(fs::read_to_string(home.join(".codex/config.toml"))
        .unwrap()
        .contains("BEGIN NEXUS_MEMORY_MCP"));

    // 2. Live execution (`dry_run: false`) with Magpie protection enabled!
    let mut policy_live = policy_dry.clone();
    policy_live.dry_run = false;
    let live_rep =
        run_cross_harness_gc_with_probe(&mut store, &home, &policy_live, now_ms, &NoGuiProbe)
            .unwrap();
    assert!(!live_rep.dry_run);
    let codex_live = live_rep
        .harnesses
        .iter()
        .find(|h| h.harness_id == "codex")
        .unwrap();
    assert_eq!(codex_live.sessions_deleted, 4);
    assert_eq!(codex_live.orphans_deleted, 1);
    assert!(codex_live.vacuumed);
    assert!(!orphan_rollout.exists());

    // Verify protected 200d T3 long session & 10d/60d sessions survived in Codex `state_5.sqlite`!
    let s5 = Connection::open(home.join(".codex/state_5.sqlite")).unwrap();
    let remaining_codex: i64 = s5
        .query_row("SELECT COUNT(*) FROM threads", [], |r| r.get(0))
        .unwrap();
    assert_eq!(remaining_codex, 5, "3 active + 2 archived kept");
    let protected_exists: i64 = s5
        .query_row(
            "SELECT COUNT(*) FROM threads WHERE id = ?1 AND archived = 0",
            [protected_long_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(protected_exists, 1);

    // Verify Antigravity purged oldest killed session (130d, beyond cap=2) including brain/ & agyhub!
    let ag_live = live_rep
        .harnesses
        .iter()
        .find(|h| h.harness_id == "antigravity")
        .unwrap();
    assert_eq!(ag_live.sessions_deleted, 1);
    assert!(ag_live.vacuumed);
    assert!(!ag_root
        .join("conversations/30000000-0000-4000-8000-000000000004.db")
        .exists());
    assert!(!ag_root
        .join("brain/30000000-0000-4000-8000-000000000004")
        .exists());
    assert!(ag_root
        .join("conversations/30000000-0000-4000-8000-000000000001.db")
        .is_file());

    // Verify Magpie guard:
    // - Dangling skill symlink cleaned (Unix)
    #[cfg(unix)]
    {
        assert_eq!(live_rep.resources.dangling_symlinks_removed, 1);
        assert!(fs::symlink_metadata(claude_skills.join("broken-skill-link")).is_err());
    }
    // - Orphan Nexus block stripped from `.codex/config.toml`, while user's `model = "gpt-6"` intact
    let toml_after = fs::read_to_string(home.join(".codex/config.toml")).unwrap();
    assert!(!toml_after.contains("BEGIN NEXUS_MEMORY_MCP"));
    assert!(toml_after.contains("model = \"gpt-6\""));
    // - `.claude.json` NOT mutated because Magpie manages external MCPs (reported in advisory!)
    assert!(fs::read_to_string(home.join(".claude.json"))
        .unwrap()
        .contains("dead_local"));

    // 3. Standalone mode (`respect_external_resource_manager: false`): dead non-Magpie MCP IS removed!
    let mut policy_standalone = policy_live.clone();
    policy_standalone.respect_external_resource_manager = false;
    let standalone_rep =
        run_cross_harness_gc_with_probe(&mut store, &home, &policy_standalone, now_ms, &NoGuiProbe)
            .unwrap();
    assert_eq!(standalone_rep.resources.stale_mcps_removed, 1);
    let claude_json_after = fs::read_to_string(home.join(".claude.json")).unwrap();
    assert!(!claude_json_after.contains("dead_local"));
    assert!(
        claude_json_after.contains("magpie"),
        "Magpie hub MCP itself is always preserved"
    );
}

#[cfg(unix)]
fn filetime_helper_set_old(path: &Path) -> bool {
    use std::ffi::CString;
    let Ok(cpath) = CString::new(path.to_string_lossy().as_bytes()) else {
        return false;
    };
    let old_sec = 1_700_000_000i64; // well over 24h ago
    let times = [
        libc::timeval {
            tv_sec: old_sec as libc::time_t,
            tv_usec: 0,
        },
        libc::timeval {
            tv_sec: old_sec as libc::time_t,
            tv_usec: 0,
        },
    ];
    unsafe { libc::utimes(cpath.as_ptr(), times.as_ptr()) == 0 }
}

#[cfg(not(unix))]
fn filetime_helper_set_old(path: &Path) -> bool {
    // On Windows, set LastWriteTime via std::fs::File::set_modified!
    if let Ok(f) = fs::OpenOptions::new().write(true).open(path) {
        let old = UNIX_EPOCH + std::time::Duration::from_secs(1_700_000_000);
        return f.set_modified(old).is_ok();
    }
    false
}
