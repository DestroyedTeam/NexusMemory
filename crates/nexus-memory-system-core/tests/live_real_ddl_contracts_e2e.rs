//! Real-DDL Cross-Harness Contract & Escaped-Bug Regression Suite (`P0-1`..`P0-4`, `P1`, `ER-006`..`ER-009`, `V1`, `V7`).
//!
//! Every fixture in this suite mirrors the EXACT schema extracted from real macOS desktop installations
//! (Codex `state_5.sqlite` 3-column `thread_sections`, `.codex-global-state.sqlite` `WITHOUT ROWID`,
//! `thread_history_1.sqlite`, OpenCode `session_part` without `id`, WorkBuddy 42-column `workbuddy.db`,
//! Antigravity `config.json::conversationGroups` + `annotations/*.pbtxt`, Cursor `ItemTable`).

use nexus_memory_system_core::adapters::deterministic_uuid_v4;
use nexus_memory_system_core::antigravity_native::{
    encode_antigravity_file_uri, read_antigravity_conversation_groups,
};
use nexus_memory_system_core::cross_harness_gc::{
    run_cross_harness_gc_with_probe, ColdSessionAction, CrossHarnessGcPolicy,
};
use nexus_memory_system_core::registry_repair::{
    repair_registries_with_probe, RegistryRepairOptions,
};
use nexus_memory_system_core::runtime_guards::{
    gui_process_tokens, reject_live_t3_userdata_write, verify_external_sqlite_schema,
    GuiProcessProbe,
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
    assert!(
        sec_arr.iter().any(|s| {
            s["name"] == sec_name
                && s["itemKeys"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .any(|k| k == &expected_item_key)
        }),
        "sidebar-custom-sections-v3 must include {expected_item_key}: {custom_secs}"
    );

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

    // 2. upsert_opencode_v2_db_session MUST populate project, project_directory, session_v2,
    //    session_message, session_part, AND event_sequence!
    let now_ms = 1_796_000_200_000i64;
    let turns = vec![
        ("user".to_string(), "Hello OpenCode".to_string()),
        (
            "assistant".to_string(),
            "Synced with event_sequence!".to_string(),
        ),
    ];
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
    let pd_cnt: i64 = conn
        .query_row("SELECT COUNT(*) FROM project_directory", [], |r| r.get(0))
        .unwrap();
    assert_eq!(pd_cnt, 1, "project_directory must be populated");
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

    // ── C. Cursor updates BOTH `cursorDiskKV` AND `ItemTable['composer.composerData']` ──
    let cur_db = tmp.path().join("cursor/state.vscdb");
    fs::create_dir_all(cur_db.parent().unwrap()).unwrap();
    {
        let c = Connection::open(&cur_db).unwrap();
        c.execute_batch("CREATE TABLE ItemTable (key TEXT PRIMARY KEY, value TEXT);")
            .unwrap();
        c.execute(
            "INSERT INTO ItemTable(key, value) VALUES ('composer.composerData', ?1)",
            [json!({"allComposers": [{"composerId": "existing-comp", "name": "Keep Me", "type": "head"}]}).to_string()],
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
                "SELECT value FROM ItemTable WHERE key = 'composer.composerData'",
                [],
                |r| r.get::<_, String>(0),
            )
            .unwrap(),
    )
    .unwrap();
    let all_comps = item_val["allComposers"].as_array().unwrap();
    assert!(all_comps.iter().any(|c| c["composerId"] == "existing-comp"));
    assert!(all_comps.iter().any(|c| c["composerId"] == "comp-new-1"));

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

    // 2. Seed dirty Antigravity single-line real-format annotation + duplicate same-URI projects + canonical section
    let ag_cid = "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee";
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
            "projectResources": {"resources": [{"folderUri": folder_uri}]},
            "projectConversations": {"conversations": [ag_cid]}
        })
        .to_string(),
    )
    .unwrap();
    fs::write(
        gemini_home.join("config/projects/proj-b.json"),
        json!({
            "projectResources": {"resources": [{"folderUri": folder_uri}]},
            "projectConversations": {"conversations": ["other-conv-2"]}
        })
        .to_string(),
    )
    .unwrap();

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
    assert_eq!(dry.antigravity.polluted_uuid_tags_stripped, 1);
    assert_eq!(dry.antigravity.duplicate_project_files_merged, 1);
    assert_eq!(dry.antigravity.conversation_groups_backfilled, 1);
    // Confirm dry-run did not delete `proj-b.json`
    assert!(gemini_home.join("config/projects/proj-b.json").is_file());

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
    assert_eq!(applied.antigravity.polluted_uuid_tags_stripped, 1);
    assert_eq!(applied.antigravity.duplicate_project_files_merged, 1);
    assert_eq!(applied.antigravity.conversation_groups_backfilled, 1);
    assert!(!gemini_home.join("config/projects/proj-b.json").exists());
    let winner_json: Value = serde_json::from_str(
        &fs::read_to_string(gemini_home.join("config/projects/proj-a.json")).unwrap(),
    )
    .unwrap();
    let convs = winner_json["projectConversations"]["conversations"]
        .as_array()
        .unwrap();
    assert!(convs.iter().any(|v| v == ag_cid));
    assert!(convs.iter().any(|v| v == "other-conv-2"));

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
    assert_eq!(second.codex.dead_section_links_pruned, 0);
    assert_eq!(second.codex.dead_thread_assignments_pruned, 0);
    assert_eq!(second.antigravity.polluted_uuid_tags_stripped, 0);
    assert_eq!(second.antigravity.duplicate_project_files_merged, 0);
    assert_eq!(second.antigravity.conversation_groups_backfilled, 0);
}
