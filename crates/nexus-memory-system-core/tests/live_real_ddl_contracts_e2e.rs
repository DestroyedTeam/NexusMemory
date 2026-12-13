//! Real-DDL Cross-Harness Contract & Escaped-Bug Regression Suite (`P0-1`..`P0-4`, `P1`, `ER-006`..`ER-009`, `V1`, `V7`).
//!
//! Every fixture in this suite mirrors the EXACT schema extracted from real macOS desktop installations
//! (Codex `state_5.sqlite` 3-column `thread_sections`, `.codex-global-state.sqlite` `WITHOUT ROWID`,
//! `thread_history_1.sqlite`, OpenCode `session_part` without `id`, WorkBuddy 42-column `workbuddy.db`,
//! Antigravity `config.json::conversationGroups` + `annotations/*.pbtxt`, Cursor `ItemTable`).

use nexus_memory_system_core::adapters::deterministic_uuid_v4;
use nexus_memory_system_core::antigravity_native::{
    encode_antigravity_file_uri, read_antigravity_conversation_groups,
    resolve_or_register_antigravity_project,
};
use nexus_memory_system_core::coordinator::{
    AcquireMode, AcquireOutcome, AcquireRequest, ProcessLivenessProbe,
};
use nexus_memory_system_core::cross_harness_gc::{
    run_cross_harness_gc_with_probe, ColdSessionAction, CrossHarnessGcPolicy,
};
use nexus_memory_system_core::onboarding::{execute_lossless_detach, DetachOptions};
use nexus_memory_system_core::registry_repair::{
    repair_registries_from_db_path, repair_registries_with_probe, RegistryRepairOptions,
};
use nexus_memory_system_core::runtime_guards::{
    gui_process_tokens, is_live_t3_userdata_resource_write_allowed, reject_live_t3_userdata_write,
    verify_external_sqlite_schema, GuiProcessProbe,
};
use nexus_memory_system_core::{EventDraft, EventStore};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

struct TestTempDir(PathBuf);
impl TestTempDir {
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TestTempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
fn tempdir() -> std::io::Result<TestTempDir> {
    static SEQ: AtomicU64 = AtomicU64::new(1);
    let n = SEQ.fetch_add(1, Ordering::Relaxed);
    let p = std::env::temp_dir().join(format!("nms-real-ddl-e2e-{}-{n}", std::process::id()));
    let _ = fs::remove_dir_all(&p);
    fs::create_dir_all(&p)?;
    Ok(TestTempDir(p))
}

struct IdleGuiProbe;
impl GuiProcessProbe for IdleGuiProbe {
    fn is_gui_running(&self, _harness_id: &str) -> bool {
        false
    }
}

struct AlwaysRunningGuiProbe;
impl GuiProcessProbe for AlwaysRunningGuiProbe {
    fn is_gui_running(&self, _harness_id: &str) -> bool {
        true
    }
}

fn seed_real_codex_state_5(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE projects (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            metadata TEXT NOT NULL DEFAULT '{}',
            position INTEGER NOT NULL,
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        );
        CREATE TABLE project_roots (
            project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
            position INTEGER NOT NULL,
            path TEXT NOT NULL,
            PRIMARY KEY (project_id, position)
        );
        CREATE TABLE project_idempotency_keys (
            key TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            created_at_ms INTEGER NOT NULL
        );
        -- Exact real host DDL: ONLY 3 columns (NO created_at / updated_at)!
        CREATE TABLE thread_sections (
            id TEXT PRIMARY KEY,
            name TEXT NOT NULL,
            appearance TEXT
        );
        CREATE TABLE threads (
            id TEXT PRIMARY KEY,
            rollout_path TEXT NOT NULL,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            source TEXT NOT NULL,
            model_provider TEXT NOT NULL,
            cwd TEXT NOT NULL,
            title TEXT NOT NULL,
            sandbox_policy TEXT NOT NULL,
            approval_mode TEXT NOT NULL,
            tokens_used INTEGER NOT NULL DEFAULT 0,
            has_user_event INTEGER NOT NULL DEFAULT 0,
            archived INTEGER NOT NULL DEFAULT 0,
            archived_at INTEGER,
            git_sha TEXT,
            git_branch TEXT,
            git_origin_url TEXT,
            cli_version TEXT NOT NULL DEFAULT '',
            first_user_message TEXT NOT NULL DEFAULT '',
            agent_nickname TEXT,
            agent_role TEXT,
            memory_mode TEXT NOT NULL DEFAULT 'enabled',
            model TEXT,
            reasoning_effort TEXT,
            agent_path TEXT,
            is_pinned INTEGER NOT NULL DEFAULT 0,
            pinned_at INTEGER,
            thread_section_id TEXT,
            project_id TEXT,
            section_position REAL,
            section_entered_at_ms INTEGER
        );",
    )
    .unwrap();
}

fn seed_real_codex_global_state(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE settings (
            scope TEXT NOT NULL,
            key TEXT NOT NULL,
            value TEXT NOT NULL,
            PRIMARY KEY (scope, key)
        ) WITHOUT ROWID;",
    )
    .unwrap();
    conn.execute(
        "INSERT INTO settings(scope, key, value) VALUES (?1, ?2, ?3)",
        params![
            "electron-owner-atoms:acct1",
            "unified-sidebar-project-order-v1",
            "[]"
        ],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO settings(scope, key, value) VALUES (?1, ?2, ?3)",
        params![
            "electron-owner-atoms:acct1",
            "sidebar-custom-sections-v3",
            json!({
                "acct1": {
                    "sections": []
                }
            })
            .to_string()
        ],
    )
    .unwrap();
}

fn seed_real_codex_thread_history(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE thread_turns (
            thread_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            rollout_ordinal INTEGER NOT NULL,
            status TEXT NOT NULL,
            error_json TEXT,
            started_at INTEGER,
            completed_at INTEGER,
            duration_ms INTEGER,
            first_user_item_id TEXT,
            final_agent_item_id TEXT,
            rollout_byte_offset INTEGER,
            rollout_end_ordinal INTEGER,
            rollout_end_byte_offset INTEGER,
            root_turn_id TEXT,
            client_turn_id TEXT,
            PRIMARY KEY (thread_id, turn_id)
        );
        CREATE TABLE thread_items (
            thread_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            item_id TEXT NOT NULL,
            rollout_ordinal INTEGER NOT NULL,
            created_at_ms INTEGER NOT NULL,
            item_json TEXT NOT NULL,
            item_type TEXT NOT NULL DEFAULT '',
            updated_at_ordinal INTEGER NOT NULL DEFAULT 0,
            started_at_ms INTEGER,
            completed_at_ms INTEGER,
            PRIMARY KEY (thread_id, turn_id, item_id)
        );
        CREATE TABLE thread_history_projection_state (
            thread_id TEXT PRIMARY KEY,
            next_rollout_byte_offset INTEGER NOT NULL,
            next_rollout_ordinal INTEGER NOT NULL
        );",
    )
    .unwrap();
}

fn seed_real_opencode_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE project (
            id TEXT PRIMARY KEY,
            worktree TEXT NOT NULL,
            vcs TEXT,
            name TEXT,
            icon_url TEXT,
            icon_color TEXT,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            time_initialized INTEGER,
            sandboxes TEXT NOT NULL,
            commands TEXT,
            icon_url_override TEXT,
            time_active INTEGER DEFAULT 0 NOT NULL,
            time_archived INTEGER
        );
        CREATE TABLE project_directory (
            project_id TEXT NOT NULL,
            directory TEXT NOT NULL,
            type TEXT,
            strategy TEXT,
            time_created INTEGER NOT NULL,
            CONSTRAINT project_directory_pk PRIMARY KEY(project_id, directory),
            CONSTRAINT fk_project_directory_project_id FOREIGN KEY (project_id) REFERENCES project(id) ON DELETE CASCADE
        );
        CREATE TABLE session_v2 (
            id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            parent_id TEXT,
            slug TEXT NOT NULL,
            directory TEXT NOT NULL,
            title TEXT NOT NULL,
            version TEXT NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL
        );
        CREATE TABLE session_message (
            id TEXT PRIMARY KEY,
            session_id TEXT NOT NULL,
            type TEXT NOT NULL,
            seq INTEGER NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL
        );
        -- Exact real host DDL: PK is (message_id, ordinal), NO `id` column!
        CREATE TABLE session_part (
            message_id TEXT NOT NULL,
            session_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            type TEXT NOT NULL,
            time_created INTEGER NOT NULL,
            time_updated INTEGER NOT NULL,
            data TEXT NOT NULL,
            PRIMARY KEY (message_id, ordinal)
        );
        CREATE TABLE event_sequence (
            aggregate_id TEXT PRIMARY KEY,
            seq INTEGER NOT NULL,
            owner_id TEXT
        );",
    )
    .unwrap();
}

fn seed_real_workbuddy_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE sessions (
            id TEXT PRIMARY KEY,
            cwd TEXT NOT NULL,
            user_id TEXT NOT NULL,
            title TEXT,
            custom_title TEXT,
            status TEXT NOT NULL DEFAULT 'Pending',
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL,
            last_activity_at INTEGER,
            deleted_at INTEGER,
            is_playground INTEGER NOT NULL DEFAULT 0,
            source_mode TEXT,
            is_background_automation INTEGER,
            mode TEXT,
            model TEXT,
            expert_id TEXT,
            expert_locale TEXT,
            expert_runtime_identity TEXT,
            expert_marketplace TEXT,
            permission_mode TEXT,
            use_sandbox_cli INTEGER,
            project_id TEXT,
            plugin_context_json TEXT,
            addon_selection TEXT,
            session_settings TEXT,
            last_user_prompt_expert_selection TEXT,
            context_window INTEGER,
            buddy_snapshot_id TEXT,
            buddy_binding_json TEXT,
            thought_level TEXT,
            transport TEXT NOT NULL DEFAULT 'local',
            conversation_origin TEXT,
            visibility TEXT,
            group_id TEXT,
            group_title TEXT,
            agent_dirty INTEGER,
            agent_dirty_at INTEGER,
            agent_last_synced INTEGER,
            verified_at INTEGER,
            unread INTEGER NOT NULL DEFAULT 0,
            space_id TEXT,
            released_from_automation_id TEXT
        );
        CREATE TABLE workspaces (
            path TEXT PRIMARY KEY,
            last_opened_at INTEGER NOT NULL
        );",
    )
    .unwrap();
}

fn msg_event(sid: &str, id: &str, role: &str, text: &str, ts: &str) -> EventDraft {
    let mut p = BTreeMap::new();
    p.insert("role".into(), Value::String(role.into()));
    p.insert("text".into(), Value::String(text.into()));
    EventDraft {
        event_id: id.into(),
        session_id: sid.into(),
        actor_id: "test".into(),
        fencing_token: "1".into(),
        event_type: "message.appended".into(),
        recorded_at: ts.into(),
        payload: p,
    }
}

#[test]
fn codex_real_ddl_dual_layer_projects_sections_and_nullable_first_user_item_id() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let repo = tmp.path().join("repo-alpha");
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let state5 = codex_home.join("state_5.sqlite");
    let global_state = codex_home.join(".codex-global-state.sqlite");
    let hist_db = codex_home.join("thread_history_1.sqlite");
    seed_real_codex_state_5(&state5);
    seed_real_codex_global_state(&global_state);
    seed_real_codex_thread_history(&hist_db);

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let now_ms = 1_796_000_000_000i64;
    let sid = "canon-codex-real-ddl";
    let tid = "019c1111-2222-7333-8444-555566667777";
    let sec_id = "sec-real-1";
    let sec_name = "Core Architecture";

    // Turn 1: assistant-only (NO user message -> first_user_item_id MUST be NULL, ER-008!)
    // Turn 2: user + assistant -> first_user_item_id MUST match actual userMessage item_id!
    store
        .append_next(msg_event(
            sid,
            "e1",
            "assistant",
            "Opening summary without prior user turn",
            "2026-12-12T10:00:00Z",
        ))
        .unwrap();
    store
        .append_next(msg_event(
            sid,
            "e2",
            "user",
            "Verify real Codex DDL contracts",
            "2026-12-12T10:00:05Z",
        ))
        .unwrap();
    store
        .append_next(msg_event(
            sid,
            "e3",
            "assistant",
            "Dual-layer project & section persisted!",
            "2026-12-12T10:00:10Z",
        ))
        .unwrap();

    store
        .upsert_project("proj-alpha", &repo_str, "Repo Alpha", None, now_ms)
        .unwrap();
    store
        .assign_session_project(sid, "proj-alpha", Some(&repo_str), now_ms)
        .unwrap();
    store
        .upsert_section_membership(sec_id, sec_name, "codex", sid, Some(tid), now_ms)
        .unwrap();

    let rollout = codex_home
        .join("sessions")
        .join("2026")
        .join("12")
        .join("12")
        .join(format!("rollout-2026-12-12T10-00-00-{tid}.jsonl"));
    store
        .project_to_codex(sid, tid, &rollout, Some(&codex_home), &repo_str, now_ms)
        .unwrap();

    // 1. Verify state_5.sqlite: project + project_roots + project_idempotency_keys + 3-col thread_sections
    let s5 = Connection::open(&state5).unwrap();
    let (proj_id, sec_col, sec_pos, sec_ent): (
        Option<String>,
        Option<String>,
        Option<f64>,
        Option<i64>,
    ) = s5
        .query_row(
            "SELECT project_id, thread_section_id, section_position, section_entered_at_ms
             FROM threads WHERE id = ?1",
            [tid],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .unwrap();
    let proj_id = proj_id.expect("threads.project_id must be set");
    assert_eq!(sec_col.as_deref(), Some(sec_id));
    assert!(sec_pos.is_some());
    assert!(sec_ent.is_some());

    let idem_cnt: i64 = s5
        .query_row(
            "SELECT COUNT(*) FROM project_idempotency_keys WHERE project_id = ?1",
            [&proj_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(idem_cnt, 1, "project_idempotency_keys must be registered");

    let ts_name: String = s5
        .query_row(
            "SELECT name FROM thread_sections WHERE id = ?1",
            [sec_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        ts_name, sec_name,
        "ER-006: 3-column thread_sections upsert must succeed"
    );

    // 2. Verify .codex-global-state.sqlite dual-layer settings (ER-007)
    let gs = Connection::open(&global_state).unwrap();
    let local_projects: Value = serde_json::from_str(
        &gs.query_row(
            "SELECT value FROM settings WHERE scope='global' AND key='local-projects'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        local_projects
            .as_object()
            .unwrap()
            .values()
            .any(|p| p["rootPaths"]
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r == &repo_str)),
        "local-projects must contain repo_str: {local_projects}"
    );
    let tpa: Value = serde_json::from_str(
        &gs.query_row(
            "SELECT value FROM settings WHERE scope='global' AND key='thread-project-assignments'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert!(
        tpa.get(tid).is_some(),
        "thread-project-assignments must map thread id"
    );
    let custom_secs: Value = serde_json::from_str(
        &gs.query_row(
            "SELECT value FROM settings WHERE scope='electron-owner-atoms:acct1' AND key='sidebar-custom-sections-v3'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap(),
    )
    .unwrap();
    let expected_item_key = format!("codex:thread:local:{tid}");
    let sec_arr = custom_secs["acct1"]["sections"].as_array().unwrap();
    let matched_sec = sec_arr
        .iter()
        .find(|s| {
            s["name"] == sec_name
                && s["itemKeys"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|k| k == &expected_item_key)
        })
        .unwrap_or_else(|| {
            panic!("sidebar-custom-sections-v3 must include {expected_item_key}: {custom_secs}")
        });
    let ui_sec_id = matched_sec["id"].as_str().unwrap();
    // P0-1: sectionOrder MUST use `"custom:{ui_id}"` prefix (NEVER bare UUID)!
    let sec_order = custom_secs["acct1"]["sectionOrder"].as_array().unwrap();
    assert!(
        sec_order
            .iter()
            .any(|v| v.as_str() == Some(&format!("custom:{ui_sec_id}"))),
        "P0-1: sectionOrder must contain custom:{ui_sec_id}, got {sec_order:?}"
    );
    assert!(
        !sec_order.iter().any(|v| v.as_str() == Some(ui_sec_id)),
        "P0-1: sectionOrder must NEVER contain bare ui_id {ui_sec_id}: {sec_order:?}"
    );
    // P1-3: threadHostIds[tid] MUST be `"local"`!
    assert_eq!(
        custom_secs["acct1"]["threadHostIds"][tid].as_str(),
        Some("local"),
        "P1-3: sidebar-custom-sections-v3.threadHostIds must map {tid} -> local"
    );
    // P2-2: newly created section must include `"appearance": null`!
    assert!(matched_sec.get("appearance").is_some());
    // P2-1: thread-project-membership-host-ids[tid] == "local"
    let tmh: Value = serde_json::from_str(
        &gs.query_row(
            "SELECT value FROM settings WHERE scope='global' AND key='thread-project-membership-host-ids'",
            [],
            |r| r.get::<_, String>(0),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(tmh[tid].as_str(), Some("local"));

    // 3. Verify thread_history_1.sqlite ER-008: NULL first_user_item_id when turn has no userMessage
    let th = Connection::open(&hist_db).unwrap();
    let mut stmt = th
        .prepare("SELECT rollout_ordinal, first_user_item_id FROM thread_turns WHERE thread_id = ?1 ORDER BY rollout_ordinal ASC")
        .unwrap();
    let turns: Vec<(i64, Option<String>)> = stmt
        .query_map([tid], |r| Ok((r.get(0)?, r.get(1)?)))
        .unwrap()
        .map(Result::unwrap)
        .collect();
    assert!(turns.len() >= 2, "expected >=2 turns, got {turns:?}");
    assert!(
        turns[0].1.is_none(),
        "ER-008: assistant-only turn 0 MUST have NULL first_user_item_id, got {:?}",
        turns[0].1
    );
    let t1_user_id = turns[1]
        .1
        .as_deref()
        .expect("turn 1 with user message MUST have non-null first_user_item_id");
    let item_exists: i64 = th
        .query_row(
            "SELECT COUNT(*) FROM thread_items WHERE thread_id = ?1 AND item_id = ?2 AND item_type = 'userMessage'",
            params![tid, t1_user_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(item_exists, 1);

    // 4. Verify mesh_sync::sync_projects_and_sections propagates a NEW section to real 3-col Codex!
    let sec2_id = "sec-real-2";
    let sec2_name = "Second Group";
    s5.execute(
        "UPDATE threads SET thread_section_id = NULL WHERE id = ?1",
        [tid],
    )
    .unwrap();
    let c_conn = Connection::open(tmp.path().join("canonical.sqlite")).unwrap();
    c_conn
        .execute("DELETE FROM section_memberships", [])
        .unwrap();
    c_conn.execute("DELETE FROM section_groups", []).unwrap();
    store
        .upsert_section_membership(
            sec2_id,
            sec2_name,
            "antigravity",
            sid,
            Some(tid),
            now_ms + 10,
        )
        .unwrap();
    store.sync_live_projects_and_sections_for_home(&home, now_ms + 20);
    let updated_sec: Option<String> = s5
        .query_row(
            "SELECT thread_section_id FROM threads WHERE id = ?1",
            [tid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(updated_sec.as_deref(), Some(sec2_id));
}

#[test]
fn antigravity_real_ddl_conversation_groups_and_er009_no_uuid_tag_pollution() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let gemini_home = home.join(".gemini");
    let ag_root = gemini_home.join("antigravity");
    let repo = tmp.path().join("repo-ag");
    fs::create_dir_all(ag_root.join("annotations")).unwrap();
    fs::create_dir_all(gemini_home.join("config/projects")).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    let conv_id = deterministic_uuid_v4("ag-er009-conv");
    let uuid_group = "77777777-8888-4999-a000-bbbbbbbbbbbb";

    // Seed exact real host `conversation_summaries.db` DDL (`conversation_summaries` + `conversations_fts`)
    {
        let sdb = Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
        sdb.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT,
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
                not_fully_idle NUMERIC NOT NULL DEFAULT false,
                killed NUMERIC NOT NULL DEFAULT false,
                last_user_input_time DATETIME NOT NULL,
                last_user_input_step_index INTEGER NOT NULL DEFAULT -1,
                app_data_dir TEXT NOT NULL DEFAULT '',
                raw_summary BLOB,
                group_id TEXT NOT NULL DEFAULT '',
                PRIMARY KEY (conversation_id)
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
                title,
                workspace,
                project,
                user_body,
                agent_body,
                tokenize = 'unicode61 remove_diacritics 2',
                prefix = '1 2 3'
            );",
        )
        .unwrap();
    }

    // Pre-seed a polluted annotation containing `tags: "section:<uuid>"`
    fs::write(
        ag_root.join("annotations").join(format!("{conv_id}.pbtxt")),
        format!(
            "conversation_id: \"{conv_id}\"\ntags: \"section:{uuid_group}\"\ntags: \"keep-me\"\npinned: true\n"
        ),
    )
    .unwrap();

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let now_ms = 1_796_000_100_000i64;
    let sid = "canon-ag-er009";
    store
        .append_next(msg_event(
            sid,
            "ag-e1",
            "user",
            "Check Antigravity conversationGroups",
            "2026-12-12T11:00:00Z",
        ))
        .unwrap();
    store
        .append_next(msg_event(
            sid,
            "ag-e2",
            "assistant",
            "Verified config.json groups and ER-009!",
            "2026-12-12T11:00:05Z",
        ))
        .unwrap();
    store
        .upsert_section_membership("grp-clean-1", "Research Squad", "codex", sid, None, now_ms)
        .unwrap();

    let brain_dir = ag_root.join("brain").join(&conv_id);
    store
        .project_to_antigravity(sid, &conv_id, &brain_dir, &repo_str, now_ms)
        .unwrap();

    // 1. config.json::conversationGroups.groups MUST contain "Research Squad" with `conv_id`!
    let groups = read_antigravity_conversation_groups(&gemini_home);
    assert!(
        groups
            .values()
            .any(|(name, members)| name == "Research Squad" && members.contains(&conv_id)),
        "config.json conversationGroups must contain Research Squad + {conv_id}: {groups:?}"
    );

    // 2. Polluted `tags: "section:<uuid>"` MUST be stripped while real tags & `pinned` survive!
    let pbtxt =
        fs::read_to_string(ag_root.join("annotations").join(format!("{conv_id}.pbtxt"))).unwrap();
    assert!(
        !pbtxt.contains(&format!("section:{uuid_group}")),
        "ER-009: polluted UUID section tag must be stripped: {pbtxt}"
    );
    assert!(pbtxt.contains("tags:\"section:Research Squad\""));
    assert!(pbtxt.contains("tags:\"keep-me\""));

    // 3. Even if conversation_summaries.db has an unknown bare UUID group_id, sync_projects_and_sections
    //    MUST NOT promote that UUID into `section_groups.name`!
    let sum_db = Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
    let bare_uuid = "99999999-aaaa-4bbb-8ccc-dddddddddddd";
    sum_db
        .execute(
            "UPDATE conversation_summaries SET group_id = ?1 WHERE conversation_id = ?2",
            params![bare_uuid, &conv_id],
        )
        .unwrap();
    store.sync_live_projects_and_sections_for_home(&home, now_ms + 50);
    let uuid_sec_cnt: i64 = Connection::open(tmp.path().join("canonical.sqlite"))
        .unwrap()
        .query_row(
            "SELECT COUNT(*) FROM section_groups WHERE name = ?1",
            [bare_uuid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        uuid_sec_cnt, 0,
        "ER-009: bare UUID group_id MUST NEVER be inserted as section_groups.name"
    );
}

#[test]
fn cross_harness_gc_p0_3_segmented_rollouts_3p_chat_pins_sections_gui_and_magpie_plugins() {
    assert!(gui_process_tokens("codex").contains(&"ChatGPT"));
    assert!(gui_process_tokens("codex").contains(&"Codex"));
    assert!(gui_process_tokens("claude-desktop").contains(&"Claude"));

    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let ag_root = home.join(".gemini/antigravity");
    let now_ms = 1_796_000_500_000i64;
    let day_ms = 86_400_000i64;
    let old_s = (now_ms - 200 * day_ms) / 1_000;

    fs::create_dir_all(codex_home.join("sessions/2026/05/01")).unwrap();
    fs::create_dir_all(ag_root.join("annotations")).unwrap();
    fs::create_dir_all(ag_root.join("conversations")).unwrap();
    fs::create_dir_all(home.join(".claude/projects/-tmp-demo")).unwrap();
    fs::create_dir_all(
        home.join("Library/Application Support/Claude-3p/claude-code-sessions/org1/usr1"),
    )
    .unwrap();
    fs::create_dir_all(home.join(".config/magpie")).unwrap();
    fs::write(home.join(".config/magpie/library.json"), "{}").unwrap();

    // Seed Codex state_5 with:
    // (a) pinned 200d thread (MUST be protected)
    // (b) sectioned 200d thread (MUST be protected)
    // (c) segmented rollout `<thread_uuid>_<segment_uuid>.jsonl` belonging to (a) (MUST NOT be orphan!)
    let state5 = codex_home.join("state_5.sqlite");
    seed_real_codex_state_5(&state5);
    let pinned_tid = "11111111-1111-4111-8111-111111111111";
    let seg_uuid = "22222222-2222-4222-8222-222222222222";
    let sec_tid = "33333333-3333-4333-8333-333333333333";
    let seg_rollout = codex_home.join("sessions/2026/05/01").join(format!(
        "rollout-2026-05-01T00-00-00-{pinned_tid}_{seg_uuid}.jsonl"
    ));
    fs::write(&seg_rollout, "{\"type\":\"session_meta\"}\n").unwrap();
    let sec_rollout = codex_home
        .join("sessions/2026/05/01")
        .join(format!("rollout-2026-05-01T00-00-00-{sec_tid}.jsonl"));
    fs::write(&sec_rollout, "{\"type\":\"session_meta\"}\n").unwrap();
    {
        let s5 = Connection::open(&state5).unwrap();
        s5.execute(
            "INSERT INTO threads(id, rollout_path, created_at, updated_at, source, model_provider, cwd, title, sandbox_policy, approval_mode, is_pinned)
             VALUES (?1, ?2, ?3, ?3, 'cli', 'openai', '/tmp/demo', 'Pinned Old', 'read-only', 'never', 1)",
            params![pinned_tid, seg_rollout.to_string_lossy().as_ref(), old_s],
        )
        .unwrap();
        s5.execute(
            "INSERT INTO threads(id, rollout_path, created_at, updated_at, source, model_provider, cwd, title, sandbox_policy, approval_mode, thread_section_id)
             VALUES (?1, ?2, ?3, ?3, 'cli', 'openai', '/tmp/demo', 'Sectioned Old', 'read-only', 'never', 'sec-keep')",
            params![sec_tid, sec_rollout.to_string_lossy().as_ref(), old_s],
        )
        .unwrap();
    }

    // Seed Claude Code known session + Claude-3p chat session (NO ~/.claude/projects/<id>.jsonl)
    fs::write(
        home.join(".claude/projects/-tmp-demo/known-cc-1.jsonl"),
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
    )
    .unwrap();
    let chat_3p = home.join(
        "Library/Application Support/Claude-3p/claude-code-sessions/org1/usr1/local_chat3p1.json",
    );
    fs::write(
        &chat_3p,
        json!({
            "sessionId": "local_chat3p1",
            "cliSessionId": "chat-only-id-not-in-cc",
            "sessionMode": "chat",
            "title": "3P Chat",
            "lastActivityAt": now_ms
        })
        .to_string(),
    )
    .unwrap();

    // Seed canonical store with a disabled plugin using `install_path` (under Magpie protection!)
    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    Connection::open(tmp.path().join("canonical.sqlite"))
        .unwrap()
        .execute(
            "INSERT INTO plugins_registry(plugin_id, name, tier, runtime_family, source_harness, scope, enabled, metadata_json, updated_at_ms)
             VALUES ('plug-magpie-1', 'Plug Magpie', 'P2', 'mcp', 'claude-code', 'user', 0, ?1, ?2)",
            params![
                json!({"install_path": tmp.path().join("missing-plugin-dir").to_string_lossy()}).to_string(),
                now_ms
            ],
        )
        .unwrap();

    let policy = CrossHarnessGcPolicy {
        session_cold_max_age_days: 90,
        max_sessions_per_project: 100,
        max_archived_sessions_per_harness: 2,
        archived_max_age_days: 30,
        cold_session_action: ColdSessionAction::Delete,
        clean_t3_ephemeral_leaks: true,
        gc_resources: true,
        respect_external_resource_manager: true,
        vacuum_sqlite_stores: false,
        dry_run: false,
    };

    let rep =
        run_cross_harness_gc_with_probe(&mut store, &home, &policy, now_ms, &IdleGuiProbe).unwrap();
    let codex_rep = rep
        .harnesses
        .iter()
        .find(|h| h.harness_id == "codex")
        .unwrap();
    assert_eq!(
        codex_rep.orphans_deleted, 0,
        "segmented Codex rollout `<thread_uuid>_<segment_uuid>.jsonl` MUST NOT be flagged as orphan"
    );
    assert_eq!(
        codex_rep.sessions_deleted, 0,
        "pinned & sectioned 200d Codex threads MUST be protected from cold GC"
    );
    assert!(seg_rollout.is_file());
    assert!(sec_rollout.is_file());

    let cd_rep = rep
        .harnesses
        .iter()
        .find(|h| h.harness_id == "claude-desktop")
        .unwrap();
    assert_eq!(
        cd_rep.orphans_deleted, 0,
        "Claude-3p chat session MUST NOT be flagged as orphan"
    );
    assert!(chat_3p.is_file());

    assert_eq!(
        rep.resources.stale_plugins_removed, 0,
        "Magpie-protected stale plugin MUST NOT be deleted"
    );
    assert!(
        rep.resources
            .externally_managed_advisory
            .iter()
            .any(|a| a.kind == "plugin" && a.name == "plug-magpie-1"),
        "Magpie-protected stale plugin with `install_path` MUST emit advisory: {:?}",
        rep.resources.externally_managed_advisory
    );
}

#[test]
fn opencode_real_ddl_session_part_and_v1_live_t3_and_v7_tier_c_fences() {
    let tmp = tempdir().unwrap();
    let oc_db = tmp.path().join("opencode.db");
    seed_real_opencode_db(&oc_db);

    // 1. Pre-flight schema guard MUST pass on real `session_part` (NO `id` column!)
    let status = verify_external_sqlite_schema("opencode", &oc_db).unwrap();
    assert!(
        status.compatible,
        "real OpenCode session_part without `id` column MUST pass schema guard: {status:?}"
    );

    // 2. upsert_opencode_v2_db_session MUST populate project_directory (non-global, NULL type/strategy, P2-5),
    //    session_v2, session_message, session_part, AND event_sequence!
    let now_ms = 1_796_000_200_000i64;
    let turns = vec![
        ("user".to_string(), "Hello OpenCode".to_string()),
        (
            "assistant".to_string(),
            "Synced with event_sequence!".to_string(),
        ),
    ];
    // Pre-seed a non-global project matching `/tmp/opencode-repo` to verify P2-5 `project_directory` values
    {
        let c = Connection::open(&oc_db).unwrap();
        c.execute(
            "INSERT INTO project(id, worktree, vcs, name, time_created, time_updated, sandboxes)
             VALUES ('proj-oc-1', '/tmp/opencode-repo', 'git', 'opencode-repo', ?1, ?1, '[]')",
            [now_ms],
        )
        .unwrap();
    }
    let ok = nexus_memory_system_core::adapters_tier1::upsert_opencode_v2_db_session(
        &oc_db,
        "ses_realddl1234567890123456",
        "/tmp/opencode-repo",
        "Real DDL Session",
        &turns,
        now_ms,
    )
    .unwrap();
    assert!(ok);
    let conn = Connection::open(&oc_db).unwrap();
    let (pd_type, pd_strategy): (Option<String>, Option<String>) = conn
        .query_row(
            "SELECT type, strategy FROM project_directory WHERE project_id = 'proj-oc-1'",
            [],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .unwrap();
    assert!(
        pd_type.is_none(),
        "P2-5: real host project_directory.type is NULL"
    );
    assert!(
        pd_strategy.is_none(),
        "P2-5: real host primary project_directory.strategy is NULL"
    );
    let ev_seq: i64 = conn
        .query_row(
            "SELECT seq FROM event_sequence WHERE aggregate_id = 'ses_realddl1234567890123456'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(ev_seq, 2, "event_sequence must advance to turn count");

    // 3. V1 hard fence: live `$HOME/.t3/userdata/statev2.sqlite` MUST be unconditionally rejected!
    if let Ok(real_home) = std::env::var("HOME") {
        let live_t3 = Path::new(&real_home).join(".t3/userdata/statev2.sqlite");
        let err = reject_live_t3_userdata_write(&live_t3).unwrap_err();
        assert!(
            err.to_string().contains("V1 hard fence"),
            "unexpected V1 error: {err}"
        );

        let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
        store
            .append_next(msg_event(
                "s-v1",
                "e-v1",
                "user",
                "Must never touch live T3",
                "2026-12-12T12:00:00Z",
            ))
            .unwrap();
        let proj_err = store
            .project_to_t3code("s-v1", "thr-v1", &live_t3, "/tmp", now_ms)
            .unwrap_err();
        assert!(proj_err.to_string().contains("V1 hard fence"));

        // 4. V7 Tier-C fence: live `$HOME/.codeium/windsurf/cascade/...` MUST be rejected by default!
        let live_windsurf =
            Path::new(&real_home).join(".codeium/windsurf/cascade/must-never-write.json");
        let tc_err = store
            .project_tier2_session("s-v1", "windsurf", "ws-1", &live_windsurf, "/tmp", now_ms)
            .unwrap_err();
        assert!(
            tc_err.to_string().contains("Tier-C"),
            "expected Tier-C live-$HOME guard error, got: {tc_err}"
        );
    }
}

#[test]
fn p1_claude_workbuddy_cursor_and_gemini_contracts() {
    let tmp = tempdir().unwrap();
    let now_ms = 1_796_000_300_000i64;
    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();

    // ── A. Claude Code: tool_result + consecutive user merges into array (zero drop), no synthetic opener ──
    let cc_sid = "canon-p1-cc";
    let mut p_tc = BTreeMap::new();
    p_tc.insert("role".into(), Value::String("tool_call".into()));
    p_tc.insert("call_id".into(), Value::String("call_1".into()));
    p_tc.insert("tool_name".into(), Value::String("Bash".into()));
    p_tc.insert(
        "arguments_json".into(),
        Value::String("{\"cmd\":\"ls\"}".into()),
    );
    p_tc.insert("text".into(), Value::String("tool:Bash".into()));
    let mut p_tr = BTreeMap::new();
    p_tr.insert("role".into(), Value::String("tool_result".into()));
    p_tr.insert("call_id".into(), Value::String("call_1".into()));
    p_tr.insert("text".into(), Value::String("Cargo.toml".into()));
    store
        .append_next(msg_event(
            cc_sid,
            "c0",
            "assistant",
            "Let me inspect",
            "2026-12-12T13:00:00Z",
        ))
        .unwrap();
    store
        .append_next(EventDraft {
            event_id: "c1".into(),
            session_id: cc_sid.into(),
            actor_id: "test".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-12-12T13:00:01Z".into(),
            payload: p_tc,
        })
        .unwrap();
    store
        .append_next(EventDraft {
            event_id: "c2".into(),
            session_id: cc_sid.into(),
            actor_id: "test".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-12-12T13:00:02Z".into(),
            payload: p_tr,
        })
        .unwrap();
    store
        .append_next(msg_event(
            cc_sid,
            "c3",
            "user",
            "Thanks, next step?",
            "2026-12-12T13:00:03Z",
        ))
        .unwrap();

    let cc_path = tmp.path().join("claude/projects/demo/cc-1.jsonl");
    store
        .project_to_claude_code(cc_sid, "cc-1", &cc_path, "/tmp/demo", now_ms)
        .unwrap();
    let cc_raw = fs::read_to_string(&cc_path).unwrap();
    assert!(
        !cc_raw.contains("[Nexus Memory synced context opener]"),
        "synthetic context opener must NOT be injected"
    );
    let user_line: Value = cc_raw
        .lines()
        .filter_map(|l| serde_json::from_str::<Value>(l).ok())
        .find(|v| v["type"] == "user")
        .expect("merged user line");
    let blocks = user_line["message"]["content"]
        .as_array()
        .expect("tool_result + user text MUST merge into content array");
    assert!(blocks
        .iter()
        .any(|b| b["type"] == "tool_result" && b["tool_use_id"] == "call_1"));
    assert!(blocks
        .iter()
        .any(|b| b["type"] == "text" && b["text"] == "Thanks, next step?"));

    // ── B. WorkBuddy 42-col real DB upsert preserves `user_id` & respects `deleted_at` ──
    let wb_home = tmp.path().join(".workbuddy");
    fs::create_dir_all(&wb_home).unwrap();
    let wb_db = wb_home.join("workbuddy.db");
    seed_real_workbuddy_db(&wb_db);
    {
        let conn = Connection::open(&wb_db).unwrap();
        conn.execute(
            "INSERT INTO sessions(id, cwd, user_id, title, created_at, updated_at, deleted_at)
             VALUES ('wb-existing', '/tmp/demo', 'real-wechat-uid-99', 'Existing', ?1, ?1, NULL)",
            [now_ms],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO sessions(id, cwd, user_id, title, created_at, updated_at, deleted_at)
             VALUES ('wb-soft-del', '/tmp/demo', 'real-wechat-uid-99', 'Deleted', ?1, ?1, ?1)",
            [now_ms],
        )
        .unwrap();
    }
    let wb_jsonl = wb_home.join("projects/tmp-demo/wb-new-1.jsonl");
    store
        .project_harness_session(
            cc_sid,
            "workbuddy",
            "wb-new-1",
            &wb_jsonl,
            Some(&wb_home),
            "/tmp/demo",
            now_ms,
        )
        .unwrap();
    let wb_conn = Connection::open(&wb_db).unwrap();
    let inserted_uid: String = wb_conn
        .query_row(
            "SELECT user_id FROM sessions WHERE id = 'wb-new-1'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(inserted_uid, "real-wechat-uid-99");
    // P2-6: Verify soft-deleted `wb-soft-del` is NEVER resurrected by projection AND skipped by discovery!
    let wb_soft_jsonl = wb_home.join("projects/tmp-demo/wb-soft-del.jsonl");
    fs::create_dir_all(wb_soft_jsonl.parent().unwrap()).unwrap();
    fs::write(
        &wb_soft_jsonl,
        "{\"id\":\"m1\",\"role\":\"user\",\"content\":\"deleted\",\"timestamp\":1796000300000}\n",
    )
    .unwrap();
    store
        .project_harness_session(
            cc_sid,
            "workbuddy",
            "wb-soft-del",
            &wb_soft_jsonl,
            Some(&wb_home),
            "/tmp/demo",
            now_ms + 10,
        )
        .unwrap();
    let still_deleted: Option<i64> = wb_conn
        .query_row(
            "SELECT deleted_at FROM sessions WHERE id = 'wb-soft-del'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    assert!(
        still_deleted.is_some(),
        "P2-6: soft-deleted WorkBuddy row must stay deleted"
    );

    // ── C. Cursor updates BOTH `cursorDiskKV` AND real `BLOB` `ItemTable['composer.composerData']` (`P1-8`) ──
    let cur_db = tmp.path().join("cursor/state.vscdb");
    fs::create_dir_all(cur_db.parent().unwrap()).unwrap();
    {
        let c = Connection::open(&cur_db).unwrap();
        c.execute_batch("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value BLOB);")
            .unwrap();
        let blob_bytes = json!({"allComposers": [{"composerId": "existing-comp", "name": "Keep Me", "type": "head"}]})
            .to_string()
            .into_bytes();
        c.execute(
            "INSERT INTO ItemTable(key, value) VALUES ('composer.composerData', ?1)",
            [blob_bytes.as_slice()],
        )
        .unwrap();
    }
    store
        .project_tier2_session(cc_sid, "cursor", "comp-new-1", &cur_db, "/tmp/demo", now_ms)
        .unwrap();
    let cur_conn = Connection::open(&cur_db).unwrap();
    let item_val: Value = serde_json::from_str(
        &cur_conn
            .query_row(
                "SELECT CAST(value AS TEXT) FROM ItemTable WHERE key = 'composer.composerData'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    let all_comps = item_val["allComposers"].as_array().unwrap();
    assert!(all_comps.iter().any(|c| c["composerId"] == "existing-comp"));
    assert!(all_comps.iter().any(|c| c["composerId"] == "comp-new-1"));

    // ── C2. P1-9: Claude Desktop `extra_home = home_root` without pre-existing `.claude/` MUST write `.claude/projects/`! ──
    let cd_home = tmp.path().join("fresh-home-no-dot-claude");
    let cd_idx = cd_home.join(
        "Library/Application Support/Claude-3p/claude-code-sessions/org1/usr1/local_p19test.json",
    );
    fs::create_dir_all(cd_idx.parent().unwrap()).unwrap();
    store
        .project_to_claude_desktop_code(
            cc_sid,
            "claude-desktop-3p-code",
            "p19test",
            &cd_idx,
            Some(&cd_home),
            "/tmp/demo",
            now_ms,
        )
        .unwrap();
    assert!(
        cd_home
            .join(".claude/projects/-tmp-demo/p19test.jsonl")
            .is_file(),
        "P1-9: must resolve into <home>/.claude/projects/, NEVER <home>/projects/"
    );
    assert!(
        !cd_home.join("projects").exists(),
        "P1-9: must NOT create rogue <home>/projects/ directory"
    );

    // ── D. Gemini CLI `.jsonl` writes `title` + `projectPath` ──
    let gem_home = tmp.path().join(".gemini");
    let gem_jsonl = gem_home.join("tmp/demo/chats/session-2026-12-12T13-00-abcd1234.jsonl");
    store
        .project_to_gemini_cli(
            cc_sid,
            "gem-jsonl-1",
            &gem_jsonl,
            Some(&gem_home),
            "/tmp/demo",
            now_ms,
        )
        .unwrap();
    let first_line: Value = serde_json::from_str(
        fs::read_to_string(&gem_jsonl)
            .unwrap()
            .lines()
            .next()
            .unwrap(),
    )
    .unwrap();
    assert_eq!(first_line["projectPath"], "/tmp/demo");
    assert!(first_line.get("title").and_then(Value::as_str).is_some());
}

#[test]
fn repair_registries_dry_run_gui_guard_apply_and_idempotency() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let gemini_home = home.join(".gemini");
    let ag_root = gemini_home.join("antigravity");
    let repo = tmp.path().join("repo-repair");
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(ag_root.join("annotations")).unwrap();
    fs::create_dir_all(gemini_home.join("config/projects")).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now_ms = 1_796_000_600_000i64;
    let now_s = now_ms / 1_000;

    // 1. Seed dirty Codex state_5 + global-state
    let state5 = codex_home.join("state_5.sqlite");
    let global_state = codex_home.join(".codex-global-state.sqlite");
    seed_real_codex_state_5(&state5);
    seed_real_codex_global_state(&global_state);
    {
        let s5 = Connection::open(&state5).unwrap();
        // Empty-root project
        s5.execute(
            "INSERT INTO projects(id, name, metadata, position, created_at_ms, updated_at_ms) VALUES ('p-empty', 'Empty', '{}', 0, ?1, ?1)",
            [now_ms],
        )
        .unwrap();
        // Duplicate projects for same root
        s5.execute(
            "INSERT INTO projects(id, name, metadata, position, created_at_ms, updated_at_ms) VALUES ('p-win', 'Repo', '{}', 1, ?1, ?1)",
            [now_ms - 10_000],
        )
        .unwrap();
        s5.execute(
            "INSERT INTO projects(id, name, metadata, position, created_at_ms, updated_at_ms) VALUES ('p-dup', 'Repo Dup', '{}', 2, ?1, ?1)",
            [now_ms],
        )
        .unwrap();
        s5.execute(
            "INSERT INTO project_roots(project_id, position, path) VALUES ('p-win', 0, ?1)",
            [&repo_str],
        )
        .unwrap();
        s5.execute(
            "INSERT INTO project_roots(project_id, position, path) VALUES ('p-dup', 0, ?1)",
            [&repo_str],
        )
        .unwrap();
        s5.execute(
            "INSERT INTO threads(id, rollout_path, created_at, updated_at, source, model_provider, cwd, title, sandbox_policy, approval_mode, project_id)
             VALUES ('live-thr-0', '/tmp/r0.jsonl', ?1, ?1, 'cli', 'openai', ?2, 'Live 0', 'read-only', 'never', 'p-win')",
            params![now_s - 5, &repo_str],
        )
        .unwrap();
        s5.execute(
            "INSERT INTO threads(id, rollout_path, created_at, updated_at, source, model_provider, cwd, title, sandbox_policy, approval_mode, project_id)
             VALUES ('live-thr-1', '/tmp/r.jsonl', ?1, ?1, 'cli', 'openai', ?2, 'Live', 'read-only', 'never', 'p-dup')",
            params![now_s, &repo_str],
        )
        .unwrap();

        let gs = Connection::open(&global_state).unwrap();
        gs.execute(
            "UPDATE settings SET value = ?1 WHERE scope='electron-owner-atoms:acct1' AND key='sidebar-custom-sections-v3'",
            [json!({
                "acct1": {
                    "sections": [{
                        "id": "s1",
                        "name": "MySec",
                        "itemKeys": ["codex:thread:local:live-thr-1", "codex:thread:local:dead-ghost-9"]
                    }]
                }
            })
            .to_string()],
        )
        .unwrap();
        gs.execute(
            "INSERT INTO settings(scope, key, value) VALUES ('global', 'thread-project-assignments', ?1)",
            [json!({
                "live-thr-1": {"projectKind": "local", "projectId": "legacy-1"},
                "dead-ghost-9": {"projectKind": "local", "projectId": "legacy-1"}
            })
            .to_string()],
        )
        .unwrap();
    }

    // 2. Seed dirty Antigravity single-line real-format annotation + AUTHENTIC object-array
    //    `projectConversations.conversations` (`P0-4`) + authentic macOS `app_storage.json` (`projectsOrder`)
    //    + unbound `conversation_summaries.db::group_id` (`P1-1`)!
    let ag_cid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
    let unbound_ag_cid = "bbbbbbbb-cccc-4ddd-8eee-ffffffffffff";
    let bad_uuid = "12345678-1234-4123-8123-123456789abc";
    fs::write(
        ag_root.join("annotations").join(format!("{ag_cid}.pbtxt")),
        format!("title:\"Test\" tags:\"section:{bad_uuid}\" tags:\"keep\"\n"),
    )
    .unwrap();
    let folder_uri = encode_antigravity_file_uri(&repo_str);
    fs::write(
        gemini_home.join("config/projects/proj-a.json"),
        json!({
            "id": "proj-a",
            "projectResources": {"resources": [{"folderUri": folder_uri}]},
            "projectConversations": {"conversations": [{"conversationId": ag_cid, "extraField": 42}]}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        gemini_home.join("config/projects/proj-b.json"),
        json!({
            "id": "proj-b",
            "projectResources": {"resources": [{"folderUri": folder_uri}]},
            "projectConversations": {"conversations": [{"conversationId": "other-conv-2"}]}
        })
        .to_string(),
    )
    .unwrap();
    let app_storage_path = home.join("Library/Application Support/Antigravity/app_storage.json");
    fs::create_dir_all(app_storage_path.parent().unwrap()).unwrap();
    fs::write(
        &app_storage_path,
        json!({
            "projectsOrder": "[\"proj-b\",\"proj-a\"]"
        })
        .to_string(),
    )
    .unwrap();
    // Seed real `conversation_summaries.db` with an UNBOUND conversation carrying `group_id` matching Codex `thread_sections` (`P1-1`)
    {
        let s5 = Connection::open(&state5).unwrap();
        s5.execute(
            "INSERT INTO thread_sections(id, name) VALUES ('sec-host-native', 'Destruction Era')",
            [],
        )
        .unwrap();
        let sdb = Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
        sdb.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                project_id TEXT NOT NULL DEFAULT '',
                group_id TEXT NOT NULL DEFAULT ''
            );",
        )
        .unwrap();
        sdb.execute(
            "INSERT INTO conversation_summaries(conversation_id, title, project_id, group_id)
             VALUES (?1, 'Host Grouped Unbound', 'proj-b', 'sec-host-native')",
            [unbound_ag_cid],
        )
        .unwrap();
    }

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    store
        .append_next(msg_event(
            "canon-rep-1",
            "rep-e1",
            "user",
            "hi",
            "2026-12-12T14:00:00Z",
        ))
        .unwrap();
    store
        .bind_harness_session(
            "canon-rep-1",
            "antigravity",
            ag_cid,
            "/tmp/ag",
            "bidirectional",
            now_ms,
        )
        .unwrap();
    store
        .upsert_section_membership(
            "sec-r1",
            "Platform Team",
            "codex",
            "canon-rep-1",
            None,
            now_ms,
        )
        .unwrap();

    // Step 1: Dry-run detects EVERY anomaly without mutating disk!
    let dry = repair_registries_with_probe(
        &home,
        Some(&store),
        &RegistryRepairOptions {
            apply: false,
            force: false,
        },
        now_ms,
        &IdleGuiProbe,
    )
    .unwrap();
    assert!(dry.dry_run);
    assert_eq!(dry.codex.empty_root_projects_pruned, 1);
    assert_eq!(dry.codex.duplicate_projects_merged, 1);
    assert_eq!(dry.codex.threads_reassigned, 1);
    assert_eq!(dry.codex.idempotency_keys_backfilled, 1);
    assert_eq!(dry.codex.global_state_projects_synced, 1);
    assert_eq!(dry.codex.dead_section_links_pruned, 1);
    assert_eq!(dry.codex.dead_thread_assignments_pruned, 1);
    assert_eq!(
        dry.codex.thread_assignments_backfilled, 2,
        "P1-2: both live-thr-0 and reassigned live-thr-1 must be aligned in thread-project-assignments"
    );
    assert_eq!(dry.antigravity.polluted_uuid_tags_stripped, 1);
    assert_eq!(dry.antigravity.duplicate_project_files_merged, 1);
    assert_eq!(
        dry.antigravity.conversation_groups_backfilled, 2,
        "P1-1: both canonical bound ag_cid AND unbound conversation_summaries.db group_id must backfill"
    );
    // Confirm dry-run did not delete `proj-b.json` or create backups
    assert!(gemini_home.join("config/projects/proj-b.json").is_file());
    assert_eq!(dry.codex.backups_created, 0);
    assert_eq!(dry.antigravity.backups_created, 0);

    // Step 2: Apply while GUI is running MUST skip safely!
    let skipped = repair_registries_with_probe(
        &home,
        Some(&store),
        &RegistryRepairOptions {
            apply: true,
            force: false,
        },
        now_ms,
        &AlwaysRunningGuiProbe,
    )
    .unwrap();
    assert!(skipped.codex.skipped_gui_running);
    assert!(skipped.antigravity.skipped_gui_running);
    assert!(gemini_home.join("config/projects/proj-b.json").is_file());

    // Step 3: Apply while GUI is idle repairs EVERYTHING cleanly!
    let applied = repair_registries_with_probe(
        &home,
        Some(&store),
        &RegistryRepairOptions {
            apply: true,
            force: false,
        },
        now_ms,
        &IdleGuiProbe,
    )
    .unwrap();
    assert!(!applied.dry_run);
    assert_eq!(applied.codex.empty_root_projects_pruned, 1);
    assert_eq!(applied.codex.duplicate_projects_merged, 1);
    assert!(
        applied.codex.backups_created >= 1,
        "P1-4: must backup before Codex repair"
    );
    assert!(
        applied.antigravity.backups_created >= 1,
        "P1-4: must backup before AG repair"
    );
    assert_eq!(applied.antigravity.polluted_uuid_tags_stripped, 1);
    assert_eq!(applied.antigravity.duplicate_project_files_merged, 1);
    assert_eq!(applied.antigravity.conversation_groups_backfilled, 2);
    assert!(!gemini_home.join("config/projects/proj-b.json").exists());
    // P0-4: Authentic object-array `[{"conversationId": ...}]` preserved with extra fields!
    let winner_json: Value = serde_json::from_str(
        &fs::read_to_string(gemini_home.join("config/projects/proj-a.json")).unwrap(),
    )
    .unwrap();
    let convs = winner_json["projectConversations"]["conversations"]
        .as_array()
        .unwrap();
    assert_eq!(
        convs.len(),
        2,
        "P0-4: must preserve all merged conversation objects: {convs:?}"
    );
    assert!(convs
        .iter()
        .any(|v| v["conversationId"] == ag_cid && v["extraField"] == 42));
    assert!(convs.iter().any(|v| v["conversationId"] == "other-conv-2"));
    // P0-4: Authentic macOS `app_storage.json::projectsOrder` updated (loser replaced by winner, deduped)
    let app_st: Value =
        serde_json::from_str(&fs::read_to_string(&app_storage_path).unwrap()).unwrap();
    let order: Vec<String> =
        serde_json::from_str(app_st["projectsOrder"].as_str().unwrap()).unwrap();
    assert_eq!(order, vec!["proj-a".to_string()]);
    // P0-2: 1:1 parity between `state_5::project_idempotency_keys.key` and `.codex-global-state.sqlite` `legacy_id`!
    let s5_key: String = Connection::open(&state5)
        .unwrap()
        .query_row(
            "SELECT key FROM project_idempotency_keys WHERE project_id = 'p-win'",
            [],
            |r| r.get(0),
        )
        .unwrap();
    let gs_tpa: Value = serde_json::from_str(
        &Connection::open(&global_state)
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE scope='global' AND key='thread-project-assignments'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        gs_tpa["live-thr-0"]["projectId"].as_str(),
        Some(s5_key.as_str()),
        "P0-2/P1-2: state_5 idempotency key and global-state legacy_id must match 1:1"
    );
    assert_eq!(
        gs_tpa["live-thr-1"]["projectId"].as_str(),
        Some(s5_key.as_str())
    );
    // P1-3: sidebar-custom-sections-v3::threadHostIds backfilled for live-thr-1
    let gs_sec: Value = serde_json::from_str(
        &Connection::open(&global_state)
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE scope='electron-owner-atoms:acct1' AND key='sidebar-custom-sections-v3'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        gs_sec["acct1"]["threadHostIds"]["live-thr-1"].as_str(),
        Some("local")
    );

    // Step 4: Second apply MUST be 100% idempotent (0 changes)!
    let second = repair_registries_with_probe(
        &home,
        Some(&store),
        &RegistryRepairOptions {
            apply: true,
            force: false,
        },
        now_ms + 1_000,
        &IdleGuiProbe,
    )
    .unwrap();
    assert_eq!(second.codex.empty_root_projects_pruned, 0);
    assert_eq!(second.codex.duplicate_projects_merged, 0);
    assert_eq!(second.codex.idempotency_keys_backfilled, 0);
    assert_eq!(second.codex.global_state_projects_synced, 0);
    assert_eq!(second.codex.thread_assignments_backfilled, 0);
    assert_eq!(second.codex.dead_section_links_pruned, 0);
    assert_eq!(second.codex.dead_thread_assignments_pruned, 0);
    assert_eq!(second.codex.section_host_ids_repaired, 0);
    assert_eq!(second.antigravity.polluted_uuid_tags_stripped, 0);
    assert_eq!(second.antigravity.duplicate_project_files_merged, 0);
    assert_eq!(second.antigravity.conversation_groups_backfilled, 0);
}

#[test]
fn p0_3_and_p0_6_v1_bypass_vectors_and_readonly_t3_antigravity_discovery() {
    use nexus_memory_system_core::runtime_guards::{
        is_experimental_tier_c_write_allowed, is_live_t3_userdata_resource_write_allowed,
    };

    let Some(real_home) = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
    else {
        return;
    };

    // 1. P0-6 bypass vector A: missing deeply nested ancestor under `$HOME/.t3/userdata/`
    let deep_missing = real_home.join(".t3/userdata/nonexistent-a/nonexistent-b/statev2.sqlite");
    assert!(
        reject_live_t3_userdata_write(&deep_missing).is_err(),
        "P0-6: missing nested ancestor must NOT bypass V1 fence"
    );

    // 2. P0-6 bypass vector B: `..` traversal into `$HOME/.t3/userdata/`
    let dotdot = real_home.join(".t3/projects/../userdata/statev2.sqlite");
    assert!(
        reject_live_t3_userdata_write(&dotdot).is_err(),
        "P0-6: .. traversal must NOT bypass V1 fence"
    );

    // 3. P0-6 bypass vector C: case-insensitive path (`/.T3/UserData/`) on macOS APFS & Windows NTFS
    #[cfg(any(target_os = "macos", windows))]
    {
        let upper_case = real_home.join(".T3/UserData/statev2.sqlite");
        assert!(
            reject_live_t3_userdata_write(&upper_case).is_err(),
            "P0-6: case-insensitive path variation must NOT bypass V1 fence"
        );
    }

    // 3b. Cross-platform V7 Tier-C write fence on live `$HOME` / `%USERPROFILE%`
    assert!(
        !is_experimental_tier_c_write_allowed(&real_home.join(".codeium/windsurf/x.json")),
        "P0-6: live home Tier-C write must be denied by default across Unix and Windows"
    );

    // 4. P0-6 bypass vector D: `/tmp/symlink -> $HOME` must NOT bypass V1 or resource write fence!
    #[cfg(unix)]
    {
        let tmp = tempdir().unwrap();
        let sym_home = tmp.path().join("sym-home");
        std::os::unix::fs::symlink(&real_home, &sym_home).unwrap();
        let via_sym = sym_home.join(".t3/userdata/nonexistent-dir/statev2.sqlite");
        assert!(
            reject_live_t3_userdata_write(&via_sym).is_err(),
            "P0-6: symlink from /tmp to $HOME must NOT bypass V1 fence"
        );
        assert!(
            !is_live_t3_userdata_resource_write_allowed(&sym_home),
            "P0-6: /tmp symlink to $HOME must NOT bypass resource write gate"
        );
        assert!(
            !is_experimental_tier_c_write_allowed(&sym_home.join(".codeium/windsurf/x.json")),
            "P0-6: /tmp symlink to $HOME must NOT bypass Tier-C gate"
        );
    }

    // 5. P0-3: Live `$HOME` resource write gate is FALSE by default, YET pure read-only
    //    `t3_embedded_antigravity_profile_dirs(&real_home)` MUST still return existing
    //    `antigravity-acp` profiles so read-only discovery/watching/scanning never break!
    assert!(!is_live_t3_userdata_resource_write_allowed(&real_home));
    let t3_ag_base = real_home.join(".t3/userdata/providers/antigravity");
    if t3_ag_base.is_dir() {
        let has_any_profile_dir = fs::read_dir(&t3_ag_base)
            .ok()
            .into_iter()
            .flatten()
            .flatten()
            .any(|ent| ent.path().is_dir() && !ent.file_name().to_string_lossy().starts_with('.'));
        if has_any_profile_dir {
            let discovered_profiles =
                nexus_memory_system_core::resources::t3_embedded_antigravity_profile_dirs(
                    &real_home,
                );
            assert!(
                !discovered_profiles.is_empty(),
                "P0-3: read-only t3_embedded_antigravity_profile_dirs MUST return live profiles even while writes are gated"
            );
        }
    }
}

#[test]
fn p0_5_and_p1_7_claude3p_missing_mode_high_turns_ag_config_groups_and_t3_gui_guard() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let day_ms = 86_400_000i64;
    // Set `now_ms` 10 days ahead of wall-clock mtime so freshly written orphan fixtures pass the 24h grace window
    let now_ms = nexus_memory_system_core::time_util::now_epoch_ms() + 10 * day_ms;
    let old_iso = "2026-05-01T00:00:00Z";

    // Seed Claude Code known session + 3 Claude-3p sidecars (`P0-5`):
    // 1) Missing `sessionMode` (761/919 real host pattern) -> MUST NOT be orphan!
    // 2) `sessionMode: "code"` with `completedTurns: 476` -> MUST NOT be orphan!
    // 3) Explicit `sessionMode: "code"` with `completedTurns: 0` and missing transcript -> orphan!
    fs::create_dir_all(home.join(".claude/projects/-tmp-demo")).unwrap();
    fs::write(
        home.join(".claude/projects/-tmp-demo/known-cc.jsonl"),
        "{\"type\":\"user\",\"message\":{\"role\":\"user\",\"content\":\"hi\"}}\n",
    )
    .unwrap();
    let c3p_dir = home.join("Library/Application Support/Claude-3p/claude-code-sessions/org1/usr1");
    fs::create_dir_all(&c3p_dir).unwrap();
    let missing_mode_f = c3p_dir.join("local_missingmode.json");
    fs::write(
        &missing_mode_f,
        json!({
            "sessionId": "local_missingmode",
            "cliSessionId": "absent-cc-1",
            "title": "No Session Mode Field",
            "lastActivityAt": now_ms
        })
        .to_string(),
    )
    .unwrap();
    let high_turns_f = c3p_dir.join("local_highturns.json");
    fs::write(
        &high_turns_f,
        json!({
            "sessionId": "local_highturns",
            "cliSessionId": "absent-cc-2",
            "sessionMode": "code",
            "completedTurns": 476,
            "title": "High Value Session",
            "lastActivityAt": now_ms
        })
        .to_string(),
    )
    .unwrap();
    let true_orphan_f = c3p_dir.join("local_emptyorphan.json");
    fs::write(
        &true_orphan_f,
        json!({
            "sessionId": "local_emptyorphan",
            "cliSessionId": "absent-cc-3",
            "sessionMode": "code",
            "completedTurns": 0,
            "title": "Empty Orphan",
            "lastActivityAt": now_ms
        })
        .to_string(),
    )
    .unwrap();

    // Seed Antigravity old (200d) conversations protected via:
    // (a) `config.json::conversationGroups.groups` ONLY (NO `.pbtxt` file, real `01a11a27` pattern!)
    // (b) `annotations/*.pbtxt` with `pinned:true`
    // (c) `annotations/*.pbtxt` with `starred:true`
    let gemini_home = home.join(".gemini");
    let ag_root = gemini_home.join("antigravity");
    fs::create_dir_all(ag_root.join("annotations")).unwrap();
    fs::create_dir_all(ag_root.join("conversations")).unwrap();
    fs::create_dir_all(gemini_home.join("config")).unwrap();
    let cfg_only_cid = "01a11a27-ff58-7840-9335-6510b5162bad";
    let pinned_cid = "01a11a28-ff58-7840-9335-6510b5162bad";
    let starred_cid = "01a11a29-ff58-7840-9335-6510b5162bad";
    fs::write(
        gemini_home.join("config/config.json"),
        json!({
            "conversationGroups": {
                "groups": {
                    "grp-dest": {
                        "name": "Destruction Era",
                        "conversationIds": [cfg_only_cid]
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        ag_root
            .join("annotations")
            .join(format!("{pinned_cid}.pbtxt")),
        "title:\"Pinned AG\"  pinned:true",
    )
    .unwrap();
    fs::write(
        ag_root
            .join("annotations")
            .join(format!("{starred_cid}.pbtxt")),
        "title:\"Starred AG\"  starred:true",
    )
    .unwrap();
    {
        let sdb = Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
        sdb.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                workspace_uris TEXT NOT NULL DEFAULT '',
                project_id TEXT NOT NULL DEFAULT '',
                title TEXT NOT NULL DEFAULT '',
                last_modified_time TEXT NOT NULL DEFAULT '',
                killed INTEGER NOT NULL DEFAULT 0,
                group_id TEXT NOT NULL DEFAULT ''
            );",
        )
        .unwrap();
        for (cid, t) in [
            (cfg_only_cid, "Config Group Only"),
            (pinned_cid, "Pinned"),
            (starred_cid, "Starred"),
        ] {
            sdb.execute(
                "INSERT INTO conversation_summaries(conversation_id, workspace_uris, title, last_modified_time)
                 VALUES (?1, 'file:///tmp/demo', ?2, ?3)",
                params![cid, t, old_iso],
            )
            .unwrap();
            fs::write(
                ag_root.join("conversations").join(format!("{cid}.db")),
                b"stub",
            )
            .unwrap();
        }
    }

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let policy = CrossHarnessGcPolicy {
        session_cold_max_age_days: 90,
        max_sessions_per_project: 100,
        max_archived_sessions_per_harness: 2,
        archived_max_age_days: 30,
        cold_session_action: ColdSessionAction::Delete,
        clean_t3_ephemeral_leaks: true,
        gc_resources: false,
        respect_external_resource_manager: true,
        vacuum_sqlite_stores: false,
        dry_run: false,
    };

    let rep =
        run_cross_harness_gc_with_probe(&mut store, &home, &policy, now_ms, &IdleGuiProbe).unwrap();
    let cd_rep = rep
        .harnesses
        .iter()
        .find(|h| h.harness_id == "claude-desktop")
        .unwrap();
    assert_eq!(
        cd_rep.orphans_deleted, 1,
        "P0-5: ONLY explicit empty code-mode orphan may be deleted"
    );
    assert!(
        missing_mode_f.is_file(),
        "P0-5: missing sessionMode MUST survive"
    );
    assert!(
        high_turns_f.is_file(),
        "P0-5: completedTurns=476 MUST survive"
    );
    assert!(!true_orphan_f.exists());

    let ag_rep = rep
        .harnesses
        .iter()
        .find(|h| h.harness_id == "antigravity")
        .unwrap();
    assert_eq!(
        ag_rep.sessions_deleted, 0,
        "P1-7: config.json group member (no pbtxt) + pinned + starred MUST all survive cold GC"
    );
    assert_eq!(ag_rep.active_kept, 3);

    // P1-7: `clean_t3_ephemeral_leaks` under `AlwaysRunningGuiProbe` MUST NOT delete
    // `harness_session_bindings` or mark session `settled_excluded`!
    let t3_db = home.join(".t3/userdata/statev2.sqlite");
    fs::create_dir_all(t3_db.parent().unwrap()).unwrap();
    {
        let c = Connection::open(&t3_db).unwrap();
        c.execute_batch(
            "CREATE TABLE projection_threads (
                thread_id TEXT PRIMARY KEY,
                archived_at TEXT,
                deleted_at TEXT,
                updated_at TEXT
            );
            CREATE TABLE orchestration_v2_projection_provider_threads (
                thread_id TEXT NOT NULL,
                provider_thread_id TEXT NOT NULL
            );",
        )
        .unwrap();
        c.execute(
            "INSERT INTO projection_threads(thread_id, archived_at) VALUES ('t3-arch-1', '2026-12-01T00:00:00Z')",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads(thread_id, provider_thread_id)
             VALUES ('t3-arch-1', 'cx-ephem-1')",
            [],
        )
        .unwrap();
    }
    store
        .append_next(msg_event(
            "canon-ephem-1",
            "ep-1",
            "user",
            "hello",
            "2026-12-12T15:00:00Z",
        ))
        .unwrap();
    store
        .bind_harness_session(
            "canon-ephem-1",
            "codex",
            "cx-ephem-1",
            "/tmp/fake-rollout.jsonl",
            "bidirectional",
            now_ms,
        )
        .unwrap();
    let gui_rep = run_cross_harness_gc_with_probe(
        &mut store,
        &home,
        &policy,
        now_ms + day_ms,
        &AlwaysRunningGuiProbe,
    )
    .unwrap();
    assert!(
        gui_rep.t3_ephemeral_leaks_cleaned.is_empty(),
        "P1-7: must skip ephemeral leak cleanup while GUI is running"
    );
    assert!(
        store
            .get_binding("canon-ephem-1", "codex")
            .unwrap()
            .is_some(),
        "P1-7: harness_session_bindings MUST NOT be deleted while GUI is running"
    );
}

#[test]
fn p1_6_antigravity_three_way_group_id_alignment_and_group_migration() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let gemini_home = home.join(".gemini");
    let ag_root = gemini_home.join("antigravity");
    let repo = tmp.path().join("repo-p16");
    fs::create_dir_all(ag_root.join("annotations")).unwrap();
    fs::create_dir_all(gemini_home.join("config")).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now_ms = 1_796_000_800_000i64;
    let conv_id = deterministic_uuid_v4("ag-p16-conv");
    let native_group_id = "01a11a37-a2b7-7c22-aab1-fbb7c78b23c2";

    // Pre-seed authentic `config.json` with existing `"Destruction Era"` UUID
    fs::write(
        gemini_home.join("config/config.json"),
        json!({
            "conversationGroups": {
                "groups": {
                    native_group_id: {
                        "name": "Destruction Era",
                        "conversationIds": [],
                        "sortOrder": 0
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    // Seed authentic `conversation_summaries.db`
    {
        let sdb = Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
        sdb.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                preview TEXT NOT NULL DEFAULT '',
                step_count INTEGER NOT NULL DEFAULT 0,
                last_modified_time DATETIME NOT NULL,
                workspace_uris TEXT NOT NULL DEFAULT '',
                status TEXT NOT NULL DEFAULT '',
                source TEXT NOT NULL DEFAULT '',
                project_id TEXT NOT NULL DEFAULT '',
                agent_name TEXT NOT NULL DEFAULT '',
                parent_conversation_id TEXT NOT NULL DEFAULT '',
                nesting_depth INTEGER NOT NULL DEFAULT 0,
                battle_id TEXT NOT NULL DEFAULT '',
                winning_conversation_id TEXT NOT NULL DEFAULT '',
                not_fully_idle NUMERIC NOT NULL DEFAULT false,
                killed NUMERIC NOT NULL DEFAULT false,
                last_user_input_time DATETIME NOT NULL DEFAULT '',
                last_user_input_step_index INTEGER NOT NULL DEFAULT -1,
                app_data_dir TEXT NOT NULL DEFAULT '',
                raw_summary BLOB,
                group_id TEXT NOT NULL DEFAULT ''
            );
            CREATE VIRTUAL TABLE conversations_fts USING fts5(
                conversation_id UNINDEXED, chunk_index UNINDEXED, chunk_first_step UNINDEXED,
                chunk_last_step UNINDEXED, last_modified_time UNINDEXED, step_count UNINDEXED,
                last_step_created_at UNINDEXED, archived UNINDEXED, user_step_byte_offsets UNINDEXED,
                agent_step_byte_offsets UNINDEXED, title, workspace, project, user_body, agent_body
            );",
        )
        .unwrap();
    }

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let sid = "canon-p16";
    store
        .append_next(msg_event(
            sid,
            "p16-1",
            "user",
            "hi",
            "2026-12-12T16:00:00Z",
        ))
        .unwrap();
    store
        .append_next(msg_event(
            sid,
            "p16-2",
            "assistant",
            "ok",
            "2026-12-12T16:00:05Z",
        ))
        .unwrap();
    // Canonical uses a DIFFERENT section_id `"canon-sec-different"` with matching name `"Destruction Era"`
    store
        .upsert_section_membership(
            "canon-sec-different",
            "Destruction Era",
            "codex",
            sid,
            None,
            now_ms,
        )
        .unwrap();
    let brain_dir = ag_root.join("brain").join(&conv_id);
    store
        .project_to_antigravity(sid, &conv_id, &brain_dir, &repo_str, now_ms)
        .unwrap();

    // Verify 3-way group_id convergence onto `native_group_id`!
    let db_gid: String = Connection::open(ag_root.join("conversation_summaries.db"))
        .unwrap()
        .query_row(
            "SELECT group_id FROM conversation_summaries WHERE conversation_id = ?1",
            [&conv_id],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        db_gid, native_group_id,
        "P1-6: DB group_id must match config.json native UUID"
    );
    let ann_raw =
        fs::read_to_string(ag_root.join("annotations").join(format!("{conv_id}.pbtxt"))).unwrap();
    assert!(ann_raw.contains(&format!("conversation_group_id:\"{native_group_id}\"")));

    // Now move the conversation to a NEW group `"Next Era"` -> MUST remove from `"Destruction Era"`
    // in `config.json` AND strip stale `tags:"section:Destruction Era"` in `.pbtxt`!
    let c_conn = Connection::open(tmp.path().join("canonical.sqlite")).unwrap();
    c_conn
        .execute("DELETE FROM section_memberships", [])
        .unwrap();
    store
        .upsert_section_membership("sec-next-era", "Next Era", "codex", sid, None, now_ms + 50)
        .unwrap();
    store
        .append_next(msg_event(
            sid,
            "p16-3",
            "user",
            "moved section",
            "2026-12-12T16:01:00Z",
        ))
        .unwrap();
    store
        .project_to_antigravity(sid, &conv_id, &brain_dir, &repo_str, now_ms + 100)
        .unwrap();

    let groups_after = read_antigravity_conversation_groups(&gemini_home);
    assert!(
        !groups_after[native_group_id].1.contains(&conv_id),
        "P1-6: moved conversation MUST be removed from old group in config.json"
    );
    assert!(
        groups_after["sec-next-era"].1.contains(&conv_id),
        "P1-6: moved conversation MUST appear in new group in config.json"
    );
    let ann_after =
        fs::read_to_string(ag_root.join("annotations").join(format!("{conv_id}.pbtxt"))).unwrap();
    assert!(
        !ann_after.contains("section:Destruction Era"),
        "P1-6: stale old section tag MUST be removed on group switch: {ann_after}"
    );
    assert!(ann_after.contains("section:Next Era"));
}

struct AlwaysAlivePidProbe;
impl ProcessLivenessProbe for AlwaysAlivePidProbe {
    fn is_process_alive(&self, _pid: u32, _start_tag: Option<&str>) -> bool {
        true
    }
}

#[test]
fn r2_p0_1_and_p0_2_t3_write_gates_and_symlink_traversal_fences() {
    let tmp = tempdir().unwrap();
    let now_ms = 1_796_001_000_000i64;
    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();

    let live_home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .expect("HOME or USERPROFILE must be set");
    let live_t3_mcp = live_home
        .join(".t3/userdata/providers/antigravity/fake-instance/antigravity-acp/mcp_config.json");

    // P0-1a: `sync_mcp_to_harness_config` MUST reject live `$HOME/.t3/userdata/` (including direct IPC!)
    let mcp_err = store
        .sync_mcp_to_harness_config("antigravity", "global", "", &live_t3_mcp, now_ms)
        .expect_err("P0-1: sync_mcp_to_harness_config must reject live ~/.t3/userdata/");
    assert!(
        mcp_err.to_string().contains("V1 hard fence"),
        "unexpected error: {mcp_err}"
    );
    // Isolated temp sandbox remains allowed
    assert!(is_live_t3_userdata_resource_write_allowed(tmp.path()));
    assert!(!is_live_t3_userdata_resource_write_allowed(&live_home));
    assert!(!is_live_t3_userdata_resource_write_allowed(&live_t3_mcp));

    // P0-1b: `onboarding::execute_lossless_detach` MUST skip restoring any snapshot entry targeting live `$HOME/.t3/userdata/`
    let nexus_home = tmp.path().join("nexus-home");
    let snap_dir = nexus_home.join("snapshots/snap-r2");
    fs::create_dir_all(&snap_dir).unwrap();
    let backup_blob = b"{\"poisoned\":true}\n";
    let backup_rel = "t3_mcp_config.json";
    fs::write(snap_dir.join(backup_rel), backup_blob).unwrap();
    let safe_target = tmp.path().join("safe_config.json");
    let safe_blob = b"{\"safe\":true}\n";
    fs::write(snap_dir.join("safe_config.json"), safe_blob).unwrap();
    let sha_of = |b: &[u8]| -> String {
        use sha2::{Digest, Sha256};
        format!("{:x}", Sha256::digest(b))
    };
    let manifest = json!({
        "schema": "nexus.onboarding.snapshot.v1",
        "snapshot_id": "snap-r2",
        "created_at_ms": now_ms,
        "home_root": tmp.path().to_string_lossy(),
        "project_root": null,
        "snapshot_dir": snap_dir.to_string_lossy(),
        "files": [
            {
                "original_path": live_t3_mcp.to_string_lossy(),
                "backup_rel_path": backup_rel,
                "category": "mcp",
                "sha256": sha_of(backup_blob),
                "size_bytes": backup_blob.len()
            },
            {
                "original_path": safe_target.to_string_lossy(),
                "backup_rel_path": "safe_config.json",
                "category": "mcp",
                "sha256": sha_of(safe_blob),
                "size_bytes": safe_blob.len()
            }
        ]
    });
    fs::write(snap_dir.join("manifest.json"), manifest.to_string()).unwrap();
    let state_rec = json!({
        "schema": "nexus.onboarding.state.v1",
        "snapshot_id": "snap-r2",
        "snapshot_dir": snap_dir.to_string_lossy(),
        "home_root": tmp.path().to_string_lossy(),
        "project_root": null,
        "project_id": "",
        "enabled_harnesses": [],
        "degraded_harnesses": [],
        "mesh_ids": [],
        "resource_watch_ids": [],
        "installed_hook_configs": [],
        "installed_service_files": [],
        "onboarded_at_ms": now_ms,
        "detached_at_ms": null
    });
    fs::write(
        nexus_home.join("onboarding_state.json"),
        state_rec.to_string(),
    )
    .unwrap();
    let detach = execute_lossless_detach(
        Some(&mut store),
        &DetachOptions {
            nexus_home: nexus_home.clone(),
            snapshot_id: Some("snap-r2".into()),
            restore_snapshot_configs: true,
            unregister_watch_roots: false,
            remove_service_manifests: false,
            uninstall_hooks: false,
        },
        now_ms + 10,
    )
    .unwrap();
    assert!(
        !detach
            .configs_restored
            .iter()
            .any(|p| p == &live_t3_mcp.to_string_lossy()),
        "P0-1: detach MUST NOT restore files into live ~/.t3/userdata/"
    );
    assert!(
        detach
            .configs_restored
            .iter()
            .any(|p| p == &safe_target.to_string_lossy()),
        "detach must still restore non-T3 safe configs"
    );
    assert!(safe_target.is_file());

    // P0-2: Symlink + `..` traversal AND dangling symlink pointing into live `$HOME/.t3/userdata/`
    #[cfg(unix)]
    {
        use std::os::unix::fs::symlink;
        let esc_dir = tmp.path().join("esc");
        fs::create_dir_all(&esc_dir).unwrap();
        // 1. Dangling symlink to non-existent file inside live `$HOME/.t3/userdata/`
        let dangling = esc_dir.join("dangling_new.sqlite");
        symlink(
            live_home.join(".t3/userdata/nonexistent_r2_probe.sqlite"),
            &dangling,
        )
        .unwrap();
        assert!(
            reject_live_t3_userdata_write(&dangling).is_err(),
            "P0-2: dangling symlink into live ~/.t3/userdata/ MUST be rejected!"
        );
        assert!(
            !is_live_t3_userdata_resource_write_allowed(&dangling),
            "P0-2: dangling symlink resource gate MUST return false!"
        );

        // 2. Intermediate symlink + `..` traversal (`/tmp/.../esc/link/../../statev2.sqlite`)
        //    Point `link` to `$HOME/.t3/userdata/providers/antigravity` (even if non-existent!)
        let mid_link = esc_dir.join("link");
        symlink(
            live_home.join(".t3/userdata/providers/antigravity"),
            &mid_link,
        )
        .unwrap();
        let traversal = mid_link.join("..").join("..").join("statev2.sqlite");
        assert!(
            reject_live_t3_userdata_write(&traversal).is_err(),
            "P0-2: intermediate symlink + `..` escaping into ~/.t3/userdata/statev2.sqlite MUST be rejected!"
        );
    }
}

#[test]
fn r2_p1_1_and_p2_1_codex_global_state_pinned_gc_and_claude_3p_missing_completed_turns() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    fs::create_dir_all(codex_home.join("sessions/2026/01/01")).unwrap();

    let day_ms = 86_400_000i64;
    let now_ms = nexus_memory_system_core::time_util::now_epoch_ms() + 10 * day_ms;
    let old_s = (now_ms - 200 * day_ms) / 1_000;

    // 1. Seed real Codex `state_5.sqlite` + `.codex-global-state.sqlite`:
    //    `thr-pin-gs` has `is_pinned = 0` & `thread_section_id IS NULL` in `state_5.sqlite`,
    //    AND is 200 days old, BUT is pinned in `.codex-global-state.sqlite::unified-sidebar-pinned-order-v1`!
    //    `thr-sec-gs` is similarly 200 days old & only in `sidebar-custom-sections-v3::itemKeys`!
    let state5 = codex_home.join("state_5.sqlite");
    let global_state = codex_home.join(".codex-global-state.sqlite");
    seed_real_codex_state_5(&state5);
    seed_real_codex_global_state(&global_state);
    let r_pin = codex_home.join("sessions/2026/01/01/rollout-pin.jsonl");
    let r_sec = codex_home.join("sessions/2026/01/01/rollout-sec.jsonl");
    fs::write(&r_pin, "{\"type\":\"session_meta\"}\n").unwrap();
    fs::write(&r_sec, "{\"type\":\"session_meta\"}\n").unwrap();
    {
        let s5 = Connection::open(&state5).unwrap();
        s5.execute(
            "INSERT INTO threads(id, rollout_path, created_at, updated_at, source, model_provider, cwd, title, sandbox_policy, approval_mode, is_pinned)
             VALUES ('thr-pin-gs', ?1, ?2, ?2, 'cli', 'openai', '/tmp/r', 'Pinned in GS', 'read-only', 'never', 0)",
            params![r_pin.to_string_lossy(), old_s],
        )
        .unwrap();
        s5.execute(
            "INSERT INTO threads(id, rollout_path, created_at, updated_at, source, model_provider, cwd, title, sandbox_policy, approval_mode, is_pinned)
             VALUES ('thr-sec-gs', ?1, ?2, ?2, 'cli', 'openai', '/tmp/r', 'Sectioned in GS', 'read-only', 'never', 0)",
            params![r_sec.to_string_lossy(), old_s],
        )
        .unwrap();
        let gs = Connection::open(&global_state).unwrap();
        gs.execute(
            "INSERT INTO settings(scope, key, value) VALUES ('electron-owner-atoms:acct1', 'unified-sidebar-pinned-order-v1', ?1)",
            [json!(["codex:thread:local:thr-pin-gs"]).to_string()],
        )
        .unwrap();
        gs.execute(
            "UPDATE settings SET value = ?1 WHERE scope='electron-owner-atoms:acct1' AND key='sidebar-custom-sections-v3'",
            [json!({
                "acct1": {
                    "sections": [{
                        "id": "s-pin",
                        "name": "Keep",
                        "itemKeys": ["codex:thread:local:thr-sec-gs"]
                    }]
                }
            })
            .to_string()],
        )
        .unwrap();
    }

    // 2. Seed Claude Desktop 3P sidecars (`P2-1`):
    //    - `local_no_turns.json`: `"sessionMode": "code"`, NO `completedTurns` key (real host schema!) -> MUST NOT be orphan!
    //    - `local_zero_turns.json`: `"sessionMode": "code"`, explicit `"completedTurns": 0`, no `.jsonl` -> IS orphan!
    //    Also seed 1 existing Claude Code project `.jsonl` so `all_known_cc_ids` is non-empty.
    let cc_proj_dir = home.join(".claude/projects/-tmp-r");
    fs::create_dir_all(&cc_proj_dir).unwrap();
    fs::write(
        cc_proj_dir.join("other-live-cc.jsonl"),
        "{\"type\":\"user\",\"sessionId\":\"other-live-cc\"}\n",
    )
    .unwrap();
    let c3p_dir = home.join("Library/Application Support/Claude-3p/claude-code-sessions/org1/usr1");
    fs::create_dir_all(&c3p_dir).unwrap();
    fs::write(
        c3p_dir.join("local_no_turns.json"),
        json!({
            "sessionId": "local_no_turns",
            "cliSessionId": "cli-no-turns",
            "sessionMode": "code",
            "cwd": "/tmp/r"
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        c3p_dir.join("local_zero_turns.json"),
        json!({
            "sessionId": "local_zero_turns",
            "cliSessionId": "cli-zero-turns",
            "sessionMode": "code",
            "completedTurns": 0,
            "cwd": "/tmp/r"
        })
        .to_string(),
    )
    .unwrap();

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let policy = CrossHarnessGcPolicy {
        session_cold_max_age_days: 30,
        max_sessions_per_project: 100,
        max_archived_sessions_per_harness: 2,
        archived_max_age_days: 30,
        cold_session_action: ColdSessionAction::Delete,
        clean_t3_ephemeral_leaks: false,
        gc_resources: false,
        respect_external_resource_manager: true,
        vacuum_sqlite_stores: false,
        dry_run: false,
    };
    let rep =
        run_cross_harness_gc_with_probe(&mut store, &home, &policy, now_ms, &IdleGuiProbe).unwrap();
    let cx_rep = rep
        .harnesses
        .iter()
        .find(|h| h.harness_id == "codex")
        .expect("codex report");
    assert_eq!(
        cx_rep.sessions_deleted, 0,
        "P1-1: threads pinned/sectioned in .codex-global-state.sqlite MUST survive cold GC!"
    );
    assert_eq!(cx_rep.active_kept, 2);
    assert!(
        r_pin.is_file(),
        "P1-1: pinned Codex rollout must remain on disk"
    );
    assert!(
        r_sec.is_file(),
        "P1-1: sectioned Codex rollout must remain on disk"
    );

    let c3p_rep = rep
        .harnesses
        .iter()
        .find(|h| h.harness_id == "claude-desktop")
        .expect("claude-desktop report");
    assert_eq!(
        c3p_rep.orphans_deleted, 1,
        "P2-1: ONLY explicit completedTurns==0 orphan must be flagged; omitted completedTurns MUST NOT be flagged!"
    );
    assert!(
        c3p_dir.join("local_no_turns.json").is_file(),
        "P2-1: sidecar omitting completedTurns MUST remain on disk"
    );
    assert!(
        !c3p_dir.join("local_zero_turns.json").exists(),
        "P2-1: explicit completedTurns==0 orphan should be deleted"
    );
}

#[test]
fn r2_p1_2_and_p1_4_dry_run_zero_wal_sidecar_backup_perms_and_global_state_stale_pruning() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let codex_home = home.join(".codex");
    let repo = tmp.path().join("repo-r2");
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now_ms = 1_796_001_200_000i64;

    let state5 = codex_home.join("state_5.sqlite");
    let global_state = codex_home.join(".codex-global-state.sqlite");
    let canon_path = tmp.path().join("canonical.sqlite");
    seed_real_codex_state_5(&state5);
    seed_real_codex_global_state(&global_state);
    {
        let _store = EventStore::open(&canon_path).unwrap();
    }
    // Seed 1 live winner project (half-missing in global-state!) + 2 stale orphan project entries
    // across all 4 `.codex-global-state.sqlite` project keys, then put DBs into clean WAL mode
    // with ZERO `-wal`/`-shm` sidecars!
    {
        let s5 = Connection::open(&state5).unwrap();
        s5.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        s5.execute(
            "INSERT INTO projects(id, name, metadata, position, created_at_ms, updated_at_ms) VALUES ('p-live', 'LiveRepo', '{}', 0, ?1, ?1)",
            [now_ms],
        )
        .unwrap();
        s5.execute(
            "INSERT INTO project_roots(project_id, position, path) VALUES ('p-live', 0, ?1)",
            [&repo_str],
        )
        .unwrap();
        s5.execute(
            "INSERT INTO project_idempotency_keys(key, project_id, created_at_ms) VALUES ('leg-live', 'p-live', ?1)",
            [now_ms],
        )
        .unwrap();
        s5.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();

        let gs = Connection::open(&global_state).unwrap();
        gs.execute_batch("PRAGMA journal_mode = WAL;").unwrap();
        // `p-live` is ONLY in `host_map` (half-missing from `local-projects`, `project-order`, and sidebar!)
        // PLUS 2 stale deleted projects (`p-stale-1`, `p-stale-2`) pollute ALL 4 keys!
        gs.execute(
            "INSERT INTO settings(scope, key, value) VALUES ('global', 'app-server-project-id-by-legacy-project-id-by-host', ?1)",
            [json!({
                "local:/fake": {
                    "leg-live": "p-live",
                    "leg-stale-1": "p-stale-1",
                    "leg-stale-2": "p-stale-2"
                }
            })
            .to_string()],
        )
        .unwrap();
        gs.execute(
            "INSERT INTO settings(scope, key, value) VALUES ('global', 'local-projects', ?1)",
            [json!({
                "leg-stale-1": {"id": "leg-stale-1", "name": "Old1", "rootPaths": ["/old/1"]},
                "leg-stale-2": {"id": "leg-stale-2", "name": "Old2", "rootPaths": ["/old/2"]}
            })
            .to_string()],
        )
        .unwrap();
        gs.execute(
            "INSERT INTO settings(scope, key, value) VALUES ('global', 'project-order', ?1)",
            [json!(["leg-stale-1", "leg-stale-2"]).to_string()],
        )
        .unwrap();
        gs.execute(
            "UPDATE settings SET value = ?1 WHERE scope='electron-owner-atoms:acct1' AND key='unified-sidebar-project-order-v1'",
            [json!(["codex:project:leg-stale-1", "codex:project:leg-stale-2"]).to_string()],
        )
        .unwrap();
        gs.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);")
            .unwrap();
    }
    // Checkpoint canonical.sqlite cleanly as well so no `-wal`/`-shm` exist
    {
        let c = Connection::open(&canon_path).unwrap();
        c.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);").unwrap();
    }
    for db in [&state5, &global_state, &canon_path] {
        assert!(!PathBuf::from(format!("{}-wal", db.display())).exists());
        assert!(!PathBuf::from(format!("{}-shm", db.display())).exists());
    }

    // P1-2: Dry-run on clean WAL DBs MUST create ZERO `-wal`/`-shm` sidecars!
    let dry = repair_registries_from_db_path(
        &home,
        Some(&canon_path),
        &RegistryRepairOptions {
            apply: false,
            force: false,
        },
        now_ms,
    )
    .unwrap();
    for db in [&state5, &global_state, &canon_path] {
        assert!(
            !PathBuf::from(format!("{}-wal", db.display())).exists(),
            "P1-2: dry-run must NOT leave -wal sidecar on {}",
            db.display()
        );
        assert!(
            !PathBuf::from(format!("{}-shm", db.display())).exists(),
            "P1-2: dry-run must NOT leave -shm sidecar on {}",
            db.display()
        );
    }
    // P1-4: Dry-run detects BOTH stale global projects AND the half-missing live winner!
    assert_eq!(dry.codex.stale_global_projects_pruned, 2);
    assert_eq!(dry.codex.global_state_projects_synced, 1);

    // Apply & verify 4-key cleanup + half-missing winner backfill + 0700/0600 backup perms
    let applied = repair_registries_with_probe(
        &home,
        None,
        &RegistryRepairOptions {
            apply: true,
            force: false,
        },
        now_ms,
        &IdleGuiProbe,
    )
    .unwrap();
    assert_eq!(applied.codex.stale_global_projects_pruned, 2);
    assert_eq!(applied.codex.global_state_projects_synced, 1);
    assert!(applied.codex.backups_created >= 1);

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let backup_dir = home
            .join(".nexus-memory-system/repair-backups")
            .join(now_ms.to_string());
        let dir_mode = fs::metadata(&backup_dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700, "P1-2: backup dir must be 0700");
        for entry in fs::read_dir(&backup_dir).unwrap().flatten() {
            let fmode = entry.metadata().unwrap().permissions().mode() & 0o777;
            assert_eq!(fmode, 0o600, "P1-2: every backup file/sidecar must be 0600");
        }
    }

    // Verify all 4 `.codex-global-state.sqlite` keys contain ONLY `leg-live` and ZERO stale entries
    {
        let gs = Connection::open(&global_state).unwrap();
        let host_map: Value = serde_json::from_str(
            &gs.query_row(
                "SELECT value FROM settings WHERE scope='global' AND key='app-server-project-id-by-legacy-project-id-by-host'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
        )
        .unwrap();
        let hm = host_map["local:/fake"].as_object().unwrap();
        assert_eq!(hm.len(), 1);
        assert_eq!(hm["leg-live"], "p-live");

        let lp: Value = serde_json::from_str(
            &gs.query_row(
                "SELECT value FROM settings WHERE scope='global' AND key='local-projects'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(lp.as_object().unwrap().len(), 1);
        assert!(lp.get("leg-live").is_some());

        let po: Value = serde_json::from_str(
            &gs.query_row(
                "SELECT value FROM settings WHERE scope='global' AND key='project-order'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(po, json!(["leg-live"]));

        let so: Value = serde_json::from_str(
            &gs.query_row(
                "SELECT value FROM settings WHERE scope='electron-owner-atoms:acct1' AND key='unified-sidebar-project-order-v1'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
        )
        .unwrap();
        assert_eq!(so, json!(["codex:project:leg-live"]));
    }

    // 2nd dry-run MUST be 100% idempotent (0 stale, 0 missing)!
    let dry2 = repair_registries_with_probe(
        &home,
        None,
        &RegistryRepairOptions {
            apply: false,
            force: false,
        },
        now_ms + 100,
        &IdleGuiProbe,
    )
    .unwrap();
    assert_eq!(dry2.codex.stale_global_projects_pruned, 0);
    assert_eq!(dry2.codex.global_state_projects_synced, 0);
}

#[test]
fn r2_p1_3_backfill_skips_active_lease_and_single_tx_atomic_rebuild() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let ag_root = home.join(".gemini/antigravity");
    let repo = tmp.path().join("repo-p13");
    fs::create_dir_all(&ag_root).unwrap();
    fs::create_dir_all(&repo).unwrap();
    let repo_str = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now_ms = 1_796_001_300_000i64;

    // 1. Produce a genuine Antigravity 2.x `.db` with 24 rich tool_call/tool_result steps (>20 threshold)
    let conv_id = deterministic_uuid_v4("r2-p13-conv");
    let mut builder_store = EventStore::open(tmp.path().join("builder.sqlite")).unwrap();
    builder_store
        .append_next(msg_event(
            "src-s",
            "b-u1",
            "user",
            "run diagnostics",
            "2026-12-13T10:00:00Z",
        ))
        .unwrap();
    for i in 0..14 {
        let mut tc = BTreeMap::new();
        tc.insert("role".into(), Value::String("tool_call".into()));
        tc.insert("call_id".into(), Value::String(format!("call-{i}")));
        tc.insert("tool_name".into(), Value::String("run_command".into()));
        tc.insert(
            "arguments_json".into(),
            Value::String("{\"cmd\":\"ls\"}".into()),
        );
        tc.insert(
            "text".into(),
            Value::String(format!("tool:run_command #{i}")),
        );
        builder_store
            .append_next(EventDraft {
                event_id: format!("b-tc-{i}"),
                session_id: "src-s".into(),
                actor_id: "test".into(),
                fencing_token: "1".into(),
                event_type: "message.appended".into(),
                recorded_at: "2026-12-13T10:00:01Z".into(),
                payload: tc,
            })
            .unwrap();
        let mut tr = BTreeMap::new();
        tr.insert("role".into(), Value::String("tool_result".into()));
        tr.insert("call_id".into(), Value::String(format!("call-{i}")));
        tr.insert("tool_name".into(), Value::String("run_command".into()));
        tr.insert("text".into(), Value::String(format!("ok output #{i}")));
        builder_store
            .append_next(EventDraft {
                event_id: format!("b-tr-{i}"),
                session_id: "src-s".into(),
                actor_id: "test".into(),
                fencing_token: "1".into(),
                event_type: "message.appended".into(),
                recorded_at: "2026-12-13T10:00:02Z".into(),
                payload: tr,
            })
            .unwrap();
    }
    builder_store
        .append_next(msg_event(
            "src-s",
            "b-a1",
            "assistant",
            "all diagnostics complete",
            "2026-12-13T10:00:05Z",
        ))
        .unwrap();
    let brain_dir = ag_root.join("brain").join(&conv_id);
    builder_store
        .project_to_antigravity("src-s", &conv_id, &brain_dir, &repo_str, now_ms)
        .unwrap();
    let conv_db = ag_root.join("conversations").join(format!("{conv_id}.db"));
    assert!(conv_db.is_file());

    // 2. Create canonical store with bare 2-message pre-v1.6 history bound to `conv_db`
    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let sid = "canon-p13";
    store
        .append_next(msg_event(
            sid,
            "old-1",
            "user",
            "run diagnostics",
            "2026-12-13T10:00:00Z",
        ))
        .unwrap();
    store
        .append_next(msg_event(
            sid,
            "old-2",
            "assistant",
            "all diagnostics complete",
            "2026-12-13T10:00:05Z",
        ))
        .unwrap();
    store
        .bind_harness_session(
            sid,
            "antigravity-acp",
            &conv_id,
            &conv_db.to_string_lossy(),
            "read_only_source",
            now_ms,
        )
        .unwrap();

    // 3. Acquire a LIVE session lock -> backfill MUST skip this session without touching history
    //    AND MUST NOT mark `rich_fidelity_epoch_v3_done = "1"`!
    let lease = match store
        .acquire_session_lock(
            AcquireRequest {
                session_id: sid.into(),
                actor_id: "active-writer".into(),
                harness_id: "codex".into(),
                owner_pid: Some(std::process::id()),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 60_000,
                wait_timeout_ms: 0,
                now_ms,
            },
            &AlwaysAlivePidProbe,
        )
        .unwrap()
    {
        AcquireOutcome::Granted { lease, .. } => lease,
        other => panic!("expected Granted, got {other:?}"),
    };

    let skipped_cnt = store
        .backfill_rich_fidelity_epoch_v2(&home, now_ms + 1_000, &AlwaysAlivePidProbe)
        .unwrap();
    assert_eq!(
        skipped_cnt, 0,
        "P1-3: backfill MUST skip actively leased session!"
    );
    assert_eq!(
        store.list_session(sid).unwrap().len(),
        2,
        "P1-3: leased session history must remain untouched!"
    );
    assert_ne!(
        store
            .get_coordinator_meta_text("rich_fidelity_epoch_v3_done")
            .unwrap()
            .as_deref(),
        Some("1"),
        "P1-3: EPOCH_KEY must remain unset until skipped leased session is upgraded"
    );

    // 4. Release lock -> backfill NOW atomically upgrades the session in ONE transaction!
    store
        .release_session_lock(
            sid,
            Some(&lease.lease_id),
            None,
            None,
            now_ms + 1_500,
            &AlwaysAlivePidProbe,
        )
        .unwrap();
    let upgraded_cnt = store
        .backfill_rich_fidelity_epoch_v2(&home, now_ms + 2_000, &AlwaysAlivePidProbe)
        .unwrap();
    assert_eq!(upgraded_cnt, 1);
    let rebuilt = store.list_session(sid).unwrap();
    let rich_after = rebuilt
        .iter()
        .filter(|e| {
            matches!(
                e.payload.get("role").and_then(Value::as_str),
                Some("tool_call" | "tool_result" | "thinking")
            )
        })
        .count();
    assert!(
        rich_after >= 24,
        "P1-3: expected >= 24 rich events after single-tx rebuild, got {rich_after}"
    );
    assert_eq!(
        store
            .get_coordinator_meta_text("rich_fidelity_epoch_v3_done")
            .unwrap()
            .as_deref(),
        Some("1")
    );
}

#[test]
fn r2_p2_2_antigravity_primary_root_and_codex_section_move_cleanup() {
    let tmp = tempdir().unwrap();
    let home = tmp.path().join("home");
    let gemini_home = home.join(".gemini");
    let ag_root = gemini_home.join("antigravity");
    let codex_home = home.join(".codex");
    let repo_primary = tmp.path().join("repo-primary");
    let repo_other = tmp.path().join("repo-other");
    fs::create_dir_all(gemini_home.join("config/projects")).unwrap();
    fs::create_dir_all(ag_root.join("annotations")).unwrap();
    fs::create_dir_all(&codex_home).unwrap();
    fs::create_dir_all(&repo_primary).unwrap();
    fs::create_dir_all(&repo_other).unwrap();
    let p_str = fs::canonicalize(&repo_primary)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let o_str = fs::canonicalize(&repo_other)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let now_ms = 1_796_001_400_000i64;

    // 1. Antigravity primary-root (`index 0`) MUST beat secondary-root (`index 1`) even if secondary has more conversations!
    fs::write(
        gemini_home.join("config/projects/proj-secondary.json"),
        json!({
            "id": "proj-secondary",
            "name": "MultiRoot",
            "projectResources": {
                "resources": [
                    {"folderUri": encode_antigravity_file_uri(&o_str)},
                    {"folderUri": encode_antigravity_file_uri(&p_str)}
                ]
            },
            "projectConversations": {
                "conversations": [
                    {"conversationId": "c1"},
                    {"conversationId": "c2"},
                    {"conversationId": "c3"}
                ]
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        gemini_home.join("config/projects/proj-primary.json"),
        json!({
            "id": "proj-primary",
            "name": "PrimaryRepo",
            "projectResources": {
                "resources": [
                    {"folderUri": encode_antigravity_file_uri(&p_str)}
                ]
            },
            "projectConversations": {"conversations": []}
        })
        .to_string(),
    )
    .unwrap();
    let (picked_id, _) =
        resolve_or_register_antigravity_project(&gemini_home, &p_str, "new-conv-1", now_ms)
            .unwrap();
    assert_eq!(
        picked_id, "proj-primary",
        "P2-2: primary-root (index 0) project MUST outrank secondary-root project"
    );

    // 2. Antigravity `repair-registries --apply` aligns `conversation_summaries.db::group_id` AND `.pbtxt`
    //    when canonical `section_id` differs from existing `config.json` group UUID for the same group name!
    let native_gid = "11111111-2222-4333-8444-555555555555";
    let ag_cid = "22222222-3333-4444-8555-666666666666";
    fs::write(
        gemini_home.join("config/config.json"),
        json!({
            "conversationGroups": {
                "groups": {
                    native_gid: {
                        "name": "Alpha Squad",
                        "conversationIds": [],
                        "sortOrder": 0
                    }
                }
            }
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        ag_root.join("annotations").join(format!("{ag_cid}.pbtxt")),
        "title:\"Alpha Chat\"\nconversation_group_id:\"canon-sec-alpha\"\n",
    )
    .unwrap();
    {
        let sdb = Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
        sdb.execute_batch(
            "CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT NOT NULL DEFAULT '',
                project_id TEXT NOT NULL DEFAULT '',
                group_id TEXT NOT NULL DEFAULT ''
            );",
        )
        .unwrap();
        sdb.execute(
            "INSERT INTO conversation_summaries(conversation_id, title, project_id, group_id)
             VALUES (?1, 'Alpha Chat', 'proj-primary', 'canon-sec-alpha')",
            [ag_cid],
        )
        .unwrap();
    }
    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    store
        .append_next(msg_event(
            "canon-alpha",
            "a1",
            "user",
            "hi",
            "2026-12-13T11:00:00Z",
        ))
        .unwrap();
    store
        .bind_harness_session(
            "canon-alpha",
            "antigravity",
            ag_cid,
            "/tmp/ag",
            "bidirectional",
            now_ms,
        )
        .unwrap();
    store
        .upsert_section_membership(
            "canon-sec-alpha",
            "Alpha Squad",
            "codex",
            "canon-alpha",
            None,
            now_ms,
        )
        .unwrap();
    repair_registries_with_probe(
        &home,
        Some(&store),
        &RegistryRepairOptions {
            apply: true,
            force: false,
        },
        now_ms,
        &IdleGuiProbe,
    )
    .unwrap();
    let aligned_db_gid: String = Connection::open(ag_root.join("conversation_summaries.db"))
        .unwrap()
        .query_row(
            "SELECT group_id FROM conversation_summaries WHERE conversation_id = ?1",
            [ag_cid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        aligned_db_gid, native_gid,
        "P2-2: repair-registries must align conversation_summaries.db::group_id to config.json native UUID"
    );
    let aligned_pbtxt =
        fs::read_to_string(ag_root.join("annotations").join(format!("{ag_cid}.pbtxt"))).unwrap();
    assert!(
        aligned_pbtxt.contains(&format!("conversation_group_id:\"{native_gid}\"")),
        "P2-2: repair-registries must align annotations pbtxt conversation_group_id: {aligned_pbtxt}"
    );

    // 3. Codex section move removes thread from OLD section `itemKeys` AND updates `state_5.threads.thread_section_id`!
    let state5 = codex_home.join("state_5.sqlite");
    let global_state = codex_home.join(".codex-global-state.sqlite");
    seed_real_codex_state_5(&state5);
    seed_real_codex_global_state(&global_state);
    let sid_cx = "canon-cx-move";
    let cx_tid = deterministic_uuid_v4("cx-move-tid");
    let rollout = codex_home.join("sessions/2026/12/13/rollout-move.jsonl");
    store
        .append_next(msg_event(
            sid_cx,
            "m1",
            "user",
            "move me",
            "2026-12-13T11:01:00Z",
        ))
        .unwrap();
    store
        .upsert_section_membership("sec-a", "Section A", "codex", sid_cx, None, now_ms)
        .unwrap();
    store
        .project_to_codex(sid_cx, &cx_tid, &rollout, Some(&codex_home), &p_str, now_ms)
        .unwrap();
    // Move to Section B!
    let c_conn = Connection::open(tmp.path().join("canonical.sqlite")).unwrap();
    c_conn
        .execute(
            "DELETE FROM section_memberships WHERE session_id = ?1",
            [sid_cx],
        )
        .unwrap();
    store
        .upsert_section_membership("sec-b", "Section B", "codex", sid_cx, None, now_ms + 50)
        .unwrap();
    store
        .append_next(msg_event(
            sid_cx,
            "m2",
            "assistant",
            "moved",
            "2026-12-13T11:02:00Z",
        ))
        .unwrap();
    store
        .project_to_codex(
            sid_cx,
            &cx_tid,
            &rollout,
            Some(&codex_home),
            &p_str,
            now_ms + 100,
        )
        .unwrap();

    let s5_sec: Option<String> = Connection::open(&state5)
        .unwrap()
        .query_row(
            "SELECT thread_section_id FROM threads WHERE id = ?1",
            [&cx_tid],
            |r| r.get(0),
        )
        .unwrap();
    assert_eq!(
        s5_sec.as_deref(),
        Some("sec-b"),
        "P2-2: state_5.sqlite threads.thread_section_id MUST update on section move!"
    );
    let gs_sec: Value = serde_json::from_str(
        &Connection::open(&global_state)
            .unwrap()
            .query_row(
                "SELECT value FROM settings WHERE scope='electron-owner-atoms:acct1' AND key='sidebar-custom-sections-v3'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    let secs = gs_sec["acct1"]["sections"].as_array().unwrap();
    let item_key = format!("codex:thread:local:{cx_tid}");
    let sec_a = secs.iter().find(|s| s["name"] == "Section A").unwrap();
    let sec_b = secs.iter().find(|s| s["name"] == "Section B").unwrap();
    assert!(
        !sec_a["itemKeys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(item_key.as_str())),
        "P2-2: old section MUST NOT retain moved thread itemKey!"
    );
    assert!(
        sec_b["itemKeys"]
            .as_array()
            .unwrap()
            .iter()
            .any(|v| v.as_str() == Some(item_key.as_str())),
        "P2-2: new section MUST contain moved thread itemKey!"
    );
}
