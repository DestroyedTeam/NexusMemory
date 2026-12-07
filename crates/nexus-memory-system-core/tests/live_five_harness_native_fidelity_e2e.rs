//! End-to-End Native Fidelity Tests for the Strict 5-Harness Live Sync Engine:
//! 1. `codex` (0.173+ paginated `thread_history_1.sqlite` + `state_5.sqlite` + sequential `ordinal`
//!    + `event_msg` lifecycle + live `codex app-server thread/read(includeTurns=true)` verification);
//! 2. `antigravity` (native 5-component protobuf `conversations/<uuid>.db` + non-NULL `raw_summary`
//!    BLOB + `conversations_fts` + `~/.gemini/config/projects/*.json` + `annotations/*.pbtxt`);
//! 3. `claude-code` & `claude-desktop` (real auto-detected `<org>/<user>` dirs under `Claude` &
//!    `Claude-3p`, strict RFC 4122 UUIDv4 turn IDs, unified canonical session with zero duplication);
//! 4. `gemini-cli` (per-project slug under `tmp/<slug>/chats/`, zero `"default"` pollution);
//! 5. Strict 5-harness onboarding scope, Magpie Hub guard, zero `mesh-*` IDs, zero T3 Code touch,
//!    and automatic filtering of subagents & `/.t3/scratch/` ephemeral threads.

use nexus_memory_system_core::adapters::{is_valid_uuid, read_codex_runtime_profile};
use nexus_memory_system_core::antigravity_native::{
    decode_pb_fields, read_antigravity_conv_db_turns,
};
use nexus_memory_system_core::mesh_sync::LIVE_FIVE_HARNESSES;
use nexus_memory_system_core::onboarding::{execute_zero_downtime_onboard, OnboardOptions};
use nexus_memory_system_core::runtime_guards::NoGuiRunningProbe;
use nexus_memory_system_core::store::{EventDraft, EventStore};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static TEST_SEQ: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let n = TEST_SEQ.fetch_add(1, Ordering::Relaxed);
        let p = std::env::temp_dir().join(format!("{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&p);
        fs::create_dir_all(&p).unwrap();
        Self(p)
    }
    fn path(&self) -> &Path {
        &self.0
    }
}
impl Drop for TempDirGuard {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn init_codex_0173_dbs(codex_home: &Path, project_id: &str, project_root: &str) {
    fs::create_dir_all(codex_home).unwrap();
    let s5 = Connection::open(codex_home.join("state_5.sqlite")).unwrap();
    s5.execute_batch(
        "CREATE TABLE threads (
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
            cli_version TEXT NOT NULL DEFAULT '',
            first_user_message TEXT NOT NULL DEFAULT '',
            model TEXT,
            created_at_ms INTEGER,
            updated_at_ms INTEGER,
            thread_source TEXT,
            preview TEXT NOT NULL DEFAULT '',
            recency_at INTEGER NOT NULL DEFAULT 0,
            recency_at_ms INTEGER NOT NULL DEFAULT 0,
            history_mode TEXT NOT NULL DEFAULT 'legacy',
            name TEXT,
            project_id TEXT,
            originator TEXT,
            creator_user_id TEXT,
            creator_account_id TEXT
         );
         CREATE TABLE project_roots (
            project_id TEXT NOT NULL,
            position INTEGER NOT NULL,
            path TEXT NOT NULL
         );",
    )
    .unwrap();
    s5.execute(
        "INSERT INTO project_roots(project_id, position, path) VALUES (?1, 0, ?2)",
        params![project_id, project_root],
    )
    .unwrap();

    let h1 = Connection::open(codex_home.join("thread_history_1.sqlite")).unwrap();
    h1.execute_batch(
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
            rollout_byte_offset INTEGER NOT NULL,
            rollout_end_ordinal INTEGER NOT NULL,
            rollout_end_byte_offset INTEGER NOT NULL,
            root_turn_id TEXT,
            PRIMARY KEY(thread_id, turn_id)
         );
         CREATE TABLE thread_items (
            thread_id TEXT NOT NULL,
            turn_id TEXT NOT NULL,
            item_id TEXT NOT NULL,
            rollout_ordinal INTEGER NOT NULL,
            created_at_ms INTEGER NOT NULL,
            item_json TEXT NOT NULL,
            item_type TEXT NOT NULL,
            updated_at_ordinal INTEGER NOT NULL,
            started_at_ms INTEGER,
            completed_at_ms INTEGER,
            PRIMARY KEY(thread_id, turn_id, item_id)
         );
         CREATE TABLE thread_history_projection_state (
            thread_id TEXT PRIMARY KEY,
            next_rollout_byte_offset INTEGER NOT NULL,
            next_rollout_ordinal INTEGER NOT NULL
         );",
    )
    .unwrap();
}

fn init_antigravity_summaries_db(db_path: &Path) {
    fs::create_dir_all(db_path.parent().unwrap()).unwrap();
    let conn = Connection::open(db_path).unwrap();
    conn.execute_batch(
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
}

#[test]
fn five_harness_native_fidelity_codex_0173_antigravity_claude_desktop_and_gemini_cli() {
    let tmp = TempDirGuard::new("nxm-five-harness");
    let home = tmp.path().join("home");
    let repo_a = tmp.path().join("Repo Alpha");
    let repo_b = tmp.path().join("Repo Beta");
    let nexus_home = tmp.path().join("nexus-home");
    fs::create_dir_all(&repo_a).unwrap();
    fs::create_dir_all(&repo_b).unwrap();
    let repo_a_str = fs::canonicalize(&repo_a)
        .unwrap()
        .to_string_lossy()
        .into_owned();
    let repo_b_str = fs::canonicalize(&repo_b)
        .unwrap()
        .to_string_lossy()
        .into_owned();

    // 1. Seed Codex 0.173 home (config.toml + auth.json JWT + state_5.sqlite + thread_history_1.sqlite)
    let codex_home = home.join(".codex");
    let codex_proj_id = "01a0482f-7154-7fb2-bc7c-7ff7c1a831b0";
    init_codex_0173_dbs(&codex_home, codex_proj_id, &repo_a_str);
    fs::write(
        codex_home.join("config.toml"),
        "model = \"auto/deepseek-v4.1-flash\"\nmodel_provider = \"openai\"\n",
    )
    .unwrap();
    // Minimal synthetic JWT (`header.payload.sig`, payload = {"https://api.openai.com/auth":{"chatgpt_user_id":"user-TestFiveHarness123"}})
    // base64url({"https://api.openai.com/auth":{"chatgpt_user_id":"user-TestFiveHarness123"}})
    let jwt_payload_b64 = "eyJodHRwczovL2FwaS5vcGVuYWkuY29tL2F1dGgiOnsiY2hhdGdwdF91c2VyX2lkIjoidXNlci1UZXN0Rml2ZUhhcm5lc3MxMjMifX0";
    fs::write(
        codex_home.join("auth.json"),
        json!({
            "tokens": {
                "account_id": "373d18be-4d1e-4a72-9617-0fbf2ad74555",
                "id_token": format!("eyJhbGciOiJub25lIn0.{jwt_payload_b64}.sig")
            }
        })
        .to_string(),
    )
    .unwrap();
    let prof = read_codex_runtime_profile(Some(&codex_home));
    assert_eq!(prof.model, "auto/deepseek-v4.1-flash");
    assert_eq!(prof.model_provider, "openai");
    assert_eq!(
        prof.creator_user_id.as_deref(),
        Some("user-TestFiveHarness123")
    );
    assert_eq!(
        prof.creator_account_id.as_deref(),
        Some("373d18be-4d1e-4a72-9617-0fbf2ad74555")
    );

    // 2. Seed real Antigravity summaries DB
    let ag_summaries = home
        .join(".gemini")
        .join("antigravity")
        .join("conversation_summaries.db");
    init_antigravity_summaries_db(&ag_summaries);

    // 3. Seed real Claude Desktop & Claude-3p `<org>/<user>` directories
    let claude_official_dir = home
        .join("Library/Application Support/Claude/claude-code-sessions")
        .join("03977648-0f7b-45e1-a178-41ac0088a722")
        .join("383695e3-e1c9-46a9-abb4-aa4c4c944314");
    let claude_3p_dir = home
        .join("Library/Application Support/Claude-3p/claude-code-sessions")
        .join("3420b44c-eadd-41e2-8444-514a1e424422")
        .join("00000000-0000-4000-8000-000000000001");
    fs::create_dir_all(&claude_official_dir).unwrap();
    fs::create_dir_all(&claude_3p_dir).unwrap();

    // 4. Seed Magpie directory (must disable user auto-sync for skills/mcp/rules!)
    fs::create_dir_all(home.join(".magpie")).unwrap();

    // 5. Seed real Claude Code origin session + noise that MUST be filtered out (sidechain, scratch, subagent, mesh-*, T3 Code!)
    let cc_uuid = "55555555-6666-4777-8888-999999999999";
    let cc_slug_a = repo_a_str
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect::<String>();
    let cc_file = home
        .join(".claude/projects")
        .join(&cc_slug_a)
        .join(format!("{cc_uuid}.jsonl"));
    fs::create_dir_all(cc_file.parent().unwrap()).unwrap();
    fs::write(
        &cc_file,
        format!(
            "{}\n{}\n",
            json!({"type":"user","uuid":"11111111-1111-4111-8111-111111111111","parentUuid":Value::Null,"isSidechain":false,"userType":"external","cwd":repo_a_str,"sessionId":cc_uuid,"version":"2.1.335","timestamp":"2026-12-03T10:00:00Z","message":{"role":"user","content":"Five harness native canary ALPHA_777"}}),
            json!({"type":"assistant","uuid":"22222222-2222-4222-8222-222222222222","parentUuid":"11111111-1111-4111-8111-111111111111","isSidechain":false,"userType":"external","cwd":repo_a_str,"sessionId":cc_uuid,"version":"2.1.335","timestamp":"2026-12-03T10:00:05Z","message":{"id":"msg_a","type":"message","role":"assistant","model":"claude-sonnet-4-5","content":[{"type":"text","text":"Confirmed ALPHA_777 across all 5 native harnesses!"}],"stop_reason":"end_turn"}}),
        ),
    )
    .unwrap();

    // Sidechain & scratch & mesh-* noise that MUST NEVER be ingested!
    let sidechain_file = cc_file
        .parent()
        .unwrap()
        .join("subagents")
        .join("agent-sub1.jsonl");
    fs::create_dir_all(sidechain_file.parent().unwrap()).unwrap();
    fs::write(
        &sidechain_file,
        format!("{}\n", json!({"type":"user","isSidechain":true,"cwd":repo_a_str,"sessionId":"sub1","message":{"role":"user","content":"NOISE_SIDECHAIN"}})),
    )
    .unwrap();
    let scratch_file = home
        .join(".claude/projects/-Users-u--t3-scratch-ephemeral-1/aaaa1111-2222-4333-8444-555566667777.jsonl");
    fs::create_dir_all(scratch_file.parent().unwrap()).unwrap();
    fs::write(
        &scratch_file,
        format!("{}\n", json!({"type":"user","isSidechain":false,"cwd":"/Users/u/.t3/scratch/ephemeral-1","sessionId":"aaaa1111-2222-4333-8444-555566667777","message":{"role":"user","content":"NOISE_SCRATCH"}})),
    )
    .unwrap();
    let mesh_junk = cc_file
        .parent()
        .unwrap()
        .join("mesh-deadbeef00112233.jsonl");
    fs::write(
        &mesh_junk,
        format!("{}\n", json!({"type":"user","isSidechain":false,"cwd":repo_a_str,"sessionId":"mesh-deadbeef00112233","message":{"role":"user","content":"NOISE_MESH"}})),
    )
    .unwrap();
    // Seed Gemini CLI config so gemini-cli is detected too
    fs::create_dir_all(home.join(".gemini")).unwrap();
    fs::write(home.join(".gemini/settings.json"), "{}\n").unwrap();
    // Seed T3 Code DB — MUST NOT BE TOUCHED!
    let t3_db = home.join(".t3/userdata/statev2.sqlite");
    fs::create_dir_all(t3_db.parent().unwrap()).unwrap();
    let t3_sentinel = "DO_NOT_TOUCH_T3";
    fs::write(&t3_db, t3_sentinel).unwrap();

    // 6. Execute zero-downtime onboard with default auto-detection!
    let mut store = EventStore::open(nexus_home.join("canonical.sqlite")).unwrap();
    let now_ms = 1_796_305_000_000i64;
    let rep = execute_zero_downtime_onboard(
        &mut store,
        &OnboardOptions {
            home_root: home.clone(),
            project_root: None,
            project_id: "default".into(),
            nexus_home: nexus_home.clone(),
            harnesses: None,
            install_hooks: false,
            nexus_hook_bin: None,
            socket_path: None,
            install_service: false,
            service_platform: None,
            nexusd_bin: None,
            service_target_dir: None,
            dry_run: false,
            recent_hours: None,
            all_history: true,
        },
        now_ms,
        &NoGuiRunningProbe,
    )
    .unwrap();

    // Verify ONLY the 5 live harnesses were enabled (ZERO t3code!)
    assert_eq!(
        rep.enabled_harnesses,
        LIVE_FIVE_HARNESSES
            .iter()
            .map(|s| s.to_string())
            .collect::<Vec<_>>()
    );
    assert_eq!(
        fs::read_to_string(&t3_db).unwrap(),
        t3_sentinel,
        "T3 Code statev2.sqlite must NEVER be touched by 5-harness live sync!"
    );

    // Verify Magpie Hub guard disabled user-scope skills/mcp/rules auto-sync
    let rw = store
        .list_resource_watch_roots()
        .unwrap()
        .into_iter()
        .find(|r| r.watch_id == "onboard-res-user")
        .unwrap();
    assert!(!rw.auto_sync_skills);
    assert!(!rw.auto_sync_mcp);
    assert!(!rw.auto_sync_rules);

    // Verify EXACTLY 1 clean canonical session with native UUID (ZERO mesh-*, ZERO noise!)
    let sessions = store.list_all_sessions(20).unwrap();
    assert_eq!(
        sessions.len(),
        1,
        "expected exactly 1 clean session, got {sessions:?}"
    );
    assert_eq!(sessions[0].session_id, cc_uuid);
    assert!(is_valid_uuid(&sessions[0].session_id));
    assert!(!sessions[0].session_id.starts_with("mesh-"));

    // Verify Codex 0.173+ native paginated schema (`state_5.sqlite` + `thread_history_1.sqlite` + `rollout-*.jsonl`)
    let cdx_binding = store.get_binding(cc_uuid, "codex").unwrap().unwrap();
    assert!(is_valid_uuid(&cdx_binding.native_session_id));
    let rollout_raw = fs::read_to_string(&cdx_binding.native_locator).unwrap();
    let rollout_lines: Vec<Value> = rollout_raw
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    for (idx, v) in rollout_lines.iter().enumerate() {
        assert_eq!(
            v.get("ordinal").and_then(Value::as_u64),
            Some(idx as u64),
            "every Codex 0.173 rollout line must carry sequential ordinal"
        );
    }
    assert!(rollout_lines
        .iter()
        .any(|v| v.pointer("/payload/type").and_then(Value::as_str) == Some("task_started")));
    assert!(rollout_lines
        .iter()
        .any(
            |v| v.pointer("/payload/type").and_then(Value::as_str) == Some("item_completed")
                && v.pointer("/payload/item/type").and_then(Value::as_str) == Some("UserMessage")
        ));
    assert!(rollout_lines
        .iter()
        .any(
            |v| v.pointer("/payload/type").and_then(Value::as_str) == Some("item_completed")
                && v.pointer("/payload/item/type").and_then(Value::as_str) == Some("AgentMessage")
        ));
    assert!(rollout_lines
        .iter()
        .any(|v| v.pointer("/payload/type").and_then(Value::as_str) == Some("task_complete")));

    {
        let s5 = Connection::open(codex_home.join("state_5.sqlite")).unwrap();
        let (hmode, cli_ver, proj, uid, aid): (String, String, Option<String>, Option<String>, Option<String>) = s5
            .query_row(
                "SELECT history_mode, cli_version, project_id, creator_user_id, creator_account_id FROM threads WHERE id = ?1",
                [&cdx_binding.native_session_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .unwrap();
        assert_eq!(hmode, "paginated");
        assert_eq!(cli_ver, "0.173.0");
        assert_eq!(proj.as_deref(), Some(codex_proj_id));
        assert_eq!(uid.as_deref(), Some("user-TestFiveHarness123"));
        assert_eq!(aid.as_deref(), Some("373d18be-4d1e-4a72-9617-0fbf2ad74555"));

        let h1 = Connection::open(codex_home.join("thread_history_1.sqlite")).unwrap();
        let turn_cnt: i64 = h1
            .query_row(
                "SELECT COUNT(*) FROM thread_turns WHERE thread_id = ?1 AND status = 'completed'",
                [&cdx_binding.native_session_id],
                |r| r.get(0),
            )
            .unwrap();
        let item_cnt: i64 = h1
            .query_row(
                "SELECT COUNT(*) FROM thread_items WHERE thread_id = ?1",
                [&cdx_binding.native_session_id],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(turn_cnt, 1);
        assert_eq!(item_cnt, 2);
    }

    // Verify Antigravity 2.x 5-component native projection + reverse conv.db ingestion!
    let ag_binding = store.get_binding(cc_uuid, "antigravity").unwrap().unwrap();
    assert_eq!(ag_binding.native_session_id, cc_uuid);
    let ag_conv_db = home
        .join(".gemini/antigravity/conversations")
        .join(format!("{cc_uuid}.db"));
    assert!(
        ag_conv_db.is_file(),
        "Antigravity conversations/<uuid>.db must be created!"
    );
    {
        let c = Connection::open(&ag_conv_db).unwrap();
        let uv: i64 = c
            .query_row("PRAGMA user_version;", [], |r| r.get(0))
            .unwrap();
        assert_eq!(
            uv, 1,
            "Antigravity trajectory DB must set PRAGMA user_version=1!"
        );
    }
    let (decoded_turns, max_idx) = read_antigravity_conv_db_turns(&ag_conv_db, -1, now_ms).unwrap();
    assert_eq!(max_idx, 1);
    assert_eq!(decoded_turns.len(), 2);
    assert_eq!(decoded_turns[0].role, "user");
    assert!(decoded_turns[0].text.contains("ALPHA_777"));
    assert_eq!(decoded_turns[1].role, "assistant");
    assert!(decoded_turns[1].text.contains("Confirmed ALPHA_777"));

    let ag_ann = home
        .join(".gemini/antigravity/annotations")
        .join(format!("{cc_uuid}.pbtxt"));
    assert!(
        ag_ann.is_file(),
        "Antigravity annotation pbtxt must be created!"
    );

    let proj_files: Vec<PathBuf> = fs::read_dir(home.join(".gemini/config/projects"))
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .collect();
    assert_eq!(
        proj_files.len(),
        1,
        "Antigravity config/projects/<uuid>.json must be created!"
    );
    let proj_json: Value =
        serde_json::from_str(&fs::read_to_string(&proj_files[0]).unwrap()).unwrap();
    let ag_proj_id = proj_json
        .get("id")
        .and_then(Value::as_str)
        .unwrap()
        .to_string();
    assert!(is_valid_uuid(&ag_proj_id));
    assert_eq!(
        proj_json
            .pointer("/projectConversations/conversations/0/conversationId")
            .and_then(Value::as_str),
        Some(cc_uuid)
    );
    assert!(
        proj_json
            .pointer("/projectResources/resources/0/folderUri")
            .and_then(Value::as_str)
            .unwrap()
            .contains("Repo%20Alpha"),
        "spaces in folderUri must be percent-encoded"
    );

    {
        let ag_con = Connection::open(&ag_summaries).unwrap();
        let (pid, raw_blob): (String, Vec<u8>) = ag_con
            .query_row(
                "SELECT project_id, raw_summary FROM conversation_summaries WHERE conversation_id = ?1",
                [cc_uuid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(pid, ag_proj_id);
        assert!(!raw_blob.is_empty());
        assert!(decode_pb_fields(&raw_blob).is_ok());
        let fts_cnt: i64 = ag_con
            .query_row(
                "SELECT COUNT(*) FROM conversations_fts WHERE conversation_id = ?1",
                [cc_uuid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(fts_cnt, 1);
    }

    // Verify Claude Desktop wrote real `<org>/<user>/local_<uuid>.json` in BOTH `Claude` & `Claude-3p`
    // (NEVER fake `ant-did-nexus-staged`!)
    let official_idx = claude_official_dir.join(format!("local_{cc_uuid}.json"));
    let three_p_idx = claude_3p_dir.join(format!("local_{cc_uuid}.json"));
    assert!(
        official_idx.is_file(),
        "official Claude Desktop index JSON must exist"
    );
    assert!(three_p_idx.is_file(), "Claude-3p index JSON must exist");
    assert!(
        !home
            .join("Library/Application Support/Claude-3p/claude-code-sessions/ant-did-nexus-staged")
            .exists(),
        "fake staged dir must never be created when real org/user dirs exist"
    );
    let idx_val: Value = serde_json::from_str(&fs::read_to_string(&official_idx).unwrap()).unwrap();
    assert_eq!(
        idx_val.get("cliSessionId").and_then(Value::as_str),
        Some(cc_uuid)
    );
    assert_eq!(
        idx_val.get("cwd").and_then(Value::as_str),
        Some(repo_a_str.as_str())
    );

    // Verify Gemini CLI used clean per-project slug (`repo-alpha`), NEVER `"default"`!
    let gem_binding = store.get_binding(cc_uuid, "gemini-cli").unwrap().unwrap();
    assert!(
        gem_binding
            .native_locator
            .replace('\\', "/")
            .contains("/tmp/repo-alpha/chats/"),
        "expected per-project slug 'repo-alpha', got {}",
        gem_binding.native_locator
    );
    assert!(!home.join(".gemini/tmp/default").exists());
    let pj_val: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".gemini/projects.json")).unwrap())
            .unwrap();
    assert_eq!(
        pj_val
            .get("projects")
            .and_then(|p| p.get(&repo_a_str))
            .and_then(Value::as_str),
        Some("repo-alpha")
    );

    // Also project a second repo (`Repo Beta`) to verify distinct per-project slugs without clobbering!
    let sid_b = "77777777-8888-4999-8aaa-bbbbbbbbbbbb";
    let mut mp = BTreeMap::new();
    mp.insert("title".into(), Value::String("Beta Repo Task".into()));
    mp.insert("cwd".into(), Value::String(repo_b_str.clone()));
    store
        .append_next(EventDraft {
            event_id: format!("ev-{sid_b}-1"),
            session_id: sid_b.into(),
            actor_id: "test".into(),
            fencing_token: "1".into(),
            event_type: "session.created".into(),
            recorded_at: "2026-12-03T10:10:00Z".into(),
            payload: mp,
        })
        .unwrap();
    store
        .append_next(EventDraft {
            event_id: format!("ev-{sid_b}-2"),
            session_id: sid_b.into(),
            actor_id: "test".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-12-03T10:10:01Z".into(),
            payload: BTreeMap::from([
                ("role".into(), Value::String("user".into())),
                ("text".into(), Value::String("Beta repo hello".into())),
            ]),
        })
        .unwrap();
    let (gem_b_path, gem_b_home) =
        nexus_memory_system_core::mesh_sync::derive_sibling_target_paths(
            &home,
            "gemini-cli",
            sid_b,
            &repo_b_str,
            "default",
        )
        .unwrap();
    assert!(gem_b_path
        .to_string_lossy()
        .replace('\\', "/")
        .contains("/tmp/repo-beta/chats/"));
    store
        .project_to_gemini_cli(
            sid_b,
            sid_b,
            &gem_b_path,
            gem_b_home.as_deref(),
            &repo_b_str,
            now_ms + 10_000,
        )
        .unwrap();
    let pj_val2: Value =
        serde_json::from_str(&fs::read_to_string(home.join(".gemini/projects.json")).unwrap())
            .unwrap();
    let projs_obj = pj_val2.get("projects").and_then(Value::as_object).unwrap();
    assert!(
        !projs_obj.values().any(|v| v.as_str() == Some("default")),
        "projects.json must NEVER contain 'default' slug: {pj_val2}"
    );
    assert_eq!(
        projs_obj.get(&repo_a_str).and_then(Value::as_str),
        Some("repo-alpha")
    );
    assert_eq!(
        projs_obj.get(&repo_b_str).and_then(Value::as_str),
        Some("repo-beta")
    );
}

#[test]
fn lossless_claude_code_origin_codex_rollout_reuse_and_t3_antigravity_acp_read_only_live_sync() {
    let tmp = TempDirGuard::new("lossless-acp-live");
    let home = tmp.path().join("home");
    let main_repo = tmp.path().join("MainRepo");
    let worktree_dir = home.join(".t3/worktrees/MainRepo/t3-wt-live-01");
    fs::create_dir_all(main_repo.join(".git/worktrees/t3-wt-live-01")).unwrap();
    fs::create_dir_all(&worktree_dir).unwrap();
    let main_repo_canon = fs::canonicalize(&main_repo).unwrap();
    let main_repo_str = main_repo_canon.to_string_lossy().into_owned();
    // Realistic git worktree `.git` pointer file!
    fs::write(
        worktree_dir.join(".git"),
        format!(
            "gitdir: {}/.git/worktrees/t3-wt-live-01\n",
            main_repo_canon.display()
        ),
    )
    .unwrap();

    // Seed native 5-harness directories
    let claude_official_dir =
        home.join("Library/Application Support/Claude/claude-code-sessions/org-1111/user-2222");
    fs::create_dir_all(&claude_official_dir).unwrap();
    init_codex_0173_dbs(&home.join(".codex"), "proj-main", &main_repo_str);
    init_antigravity_summaries_db(&home.join(".gemini/antigravity/conversation_summaries.db"));
    fs::create_dir_all(home.join(".gemini/config/projects")).unwrap();
    fs::write(
        home.join(".gemini/projects.json"),
        serde_json::to_string_pretty(&json!({"projects": {}})).unwrap(),
    )
    .unwrap();

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let probe = nexus_memory_system_core::coordinator::OsProcessProbe;
    let now_ms = 1_796_320_000_000i64;
    let harnesses: Vec<String> = LIVE_FIVE_HARNESSES.iter().map(|s| s.to_string()).collect();
    store
        .register_session_watch_mesh("live-5", &home, None, "", &harnesses, true, now_ms)
        .unwrap();

    // ── 1. Lossless Claude Code origin `.jsonl` MUST stay byte-for-byte untouched! ──
    let cc_sid = "12345678-90ab-4cde-8f01-23456789abcd";
    let enc_repo =
        nexus_memory_system_core::adapters_tier1::claude_project_directory_name(&main_repo_str);
    let cc_path = home
        .join(".claude/projects")
        .join(&enc_repo)
        .join(format!("{cc_sid}.jsonl"));
    fs::create_dir_all(cc_path.parent().unwrap()).unwrap();
    let native_cc_payload = format!(
        "{}\n{}\n{}\n",
        json!({
            "type": "user",
            "uuid": "aaaaaaaa-1111-4111-8111-111111111111",
            "parentUuid": Value::Null,
            "isSidechain": false,
            "sessionId": cc_sid,
            "cwd": main_repo_str,
            "timestamp": "2026-12-03T12:00:00.000Z",
            "message": {"role": "user", "content": "Preserve native Claude thinking blocks"}
        }),
        json!({
            "type": "assistant",
            "uuid": "bbbbbbbb-2222-4222-8222-222222222222",
            "parentUuid": "aaaaaaaa-1111-4111-8111-111111111111",
            "isSidechain": false,
            "sessionId": cc_sid,
            "cwd": main_repo_str,
            "timestamp": "2026-12-03T12:00:01.000Z",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "LOSS_GUARD_NATIVE_THINKING_MARKER"},
                    {"type": "text", "text": "Confirmed native Claude reply."}
                ]
            }
        }),
        json!({
            "type": "custom-native-cost-state",
            "sessionId": cc_sid,
            "marker": "MUST_NOT_BE_STRIPPED_BY_CLAUDE_DESKTOP_PROJECTION"
        }),
    );
    fs::write(&cc_path, &native_cc_payload).unwrap();
    let orig_bytes = fs::read(&cc_path).unwrap();

    // Also pre-create an existing Codex rollout for `cc_sid` to verify rollout reuse!
    let existing_codex_rollout = home.join(format!(
        ".codex/sessions/2026/11/19/rollout-2026-11-19T08-00-00-{cc_sid}.jsonl"
    ));
    fs::create_dir_all(existing_codex_rollout.parent().unwrap()).unwrap();
    fs::write(&existing_codex_rollout, "").unwrap();
    let (derived_codex_path, _) = nexus_memory_system_core::mesh_sync::derive_sibling_target_paths(
        &home,
        "codex",
        cc_sid,
        &main_repo_str,
        "mainrepo",
    )
    .unwrap();
    assert_eq!(
        derived_codex_path, existing_codex_rollout,
        "must reuse existing rollout file instead of creating duplicate rollout-<now>-<uuid>.jsonl"
    );

    // Run mesh discovery -> projects `claude-desktop` sibling without modifying `cc_path`!
    let disc1 = store
        .run_session_mesh_discovery_pass(now_ms + 1_000, &probe)
        .unwrap();
    assert!(disc1.new_sessions_discovered >= 1);
    assert_eq!(
        fs::read(&cc_path).unwrap(),
        orig_bytes,
        "claude-desktop sibling projection MUST NEVER overwrite or truncate native claude-code .jsonl!"
    );
    assert!(
        claude_official_dir
            .join(format!("local_{cc_sid}.json"))
            .is_file(),
        "claude-desktop lightweight index JSON must still be written"
    );

    // ── 2. T3 Code Antigravity ACP strict read-only concurrent ingest + worktree resolution ──
    let acp_root = home.join(".t3/userdata/providers/antigravity/deadbeef1234/antigravity-acp");
    let acp_conv_id = "abcdef01-2345-4678-89ab-cdef01234567";
    let acp_conv_db = acp_root.join(format!("conversations/{acp_conv_id}.db"));
    let acp_sum_db = acp_root.join("conversation_summaries.db");
    init_antigravity_summaries_db(&acp_sum_db);

    let wt_uri = nexus_memory_system_core::antigravity_native::encode_antigravity_file_uri(
        &worktree_dir.to_string_lossy(),
    );
    let wrapped_prompt = "<t3_code_instructions>\n## T3 Code Mode\n</t3_code_instructions>\n\n<user_request>\nCheck live concurrent read of T3 Antigravity session\n</user_request>";
    let t1 = vec![
        (
            "user".to_string(),
            wrapped_prompt.to_string(),
            "2026-12-03T12:00:00Z".to_string(),
        ),
        (
            "assistant".to_string(),
            "Live T3 Antigravity response turn 1".to_string(),
            "2026-12-03T12:00:01Z".to_string(),
        ),
    ];
    let _ = nexus_memory_system_core::antigravity_native::write_antigravity_conv_db(
        &acp_conv_db,
        acp_conv_id,
        acp_conv_id,
        "proj-wt",
        &wt_uri,
        &t1,
        now_ms,
        now_ms + 500,
    )
    .unwrap();
    let raw_sum = nexus_memory_system_core::antigravity_native::encode_raw_summary_blob(
        "Live T3 Long Session",
        2,
        now_ms,
        now_ms + 500,
        now_ms,
        0,
        acp_conv_id,
        &wt_uri,
        &[],
    );
    nexus_memory_system_core::antigravity_native::upsert_antigravity_summary_and_fts(
        &acp_sum_db,
        acp_conv_id,
        "Live T3 Long Session",
        "Check live concurrent read",
        &wt_uri,
        &worktree_dir.to_string_lossy(),
        "proj-wt",
        "MainRepo",
        "",
        "",
        &t1,
        0,
        now_ms,
        now_ms + 500,
        &raw_sum,
    )
    .unwrap();
    let acp_db_bytes_before = fs::read(&acp_conv_db).unwrap();

    // Mesh discovery must ingest `antigravity-acp` read-only and project ONE-WAY to all 5 harnesses!
    let disc2 = store
        .run_session_mesh_discovery_pass(now_ms + 5_000, &probe)
        .unwrap();
    assert!(disc2.new_sessions_discovered >= 1);

    let acp_binding = store
        .get_binding(acp_conv_id, "antigravity-acp")
        .unwrap()
        .expect("antigravity-acp binding must exist");
    assert_eq!(acp_binding.sync_mode, "read_only_source");
    // Architecturally refuse any projection back into `antigravity-acp`!
    assert!(
        store
            .project_harness_session(
                acp_conv_id,
                "antigravity-acp",
                acp_conv_id,
                &acp_conv_db,
                None,
                &main_repo_str,
                now_ms + 6_000,
            )
            .is_err(),
        "project_harness_session must refuse writing back to antigravity-acp"
    );
    // Clean user prompt unwrapped (no `<t3_code_instructions>` XML) & worktree resolved to MainRepo!
    let evs = store.list_session(acp_conv_id).unwrap();
    let joined_texts: String = evs
        .iter()
        .filter_map(|e| e.payload.get("text").and_then(Value::as_str))
        .collect::<Vec<_>>()
        .join("\n");
    assert!(joined_texts.contains("Check live concurrent read of T3 Antigravity session"));
    assert!(!joined_texts.contains("<t3_code_instructions>"));
    let meta = store.session_metadata(acp_conv_id).unwrap().unwrap();
    assert_eq!(
        meta.workspace_cwd.as_deref(),
        Some(main_repo_str.as_str()),
        "T3 git worktree cwd must resolve cleanly to main repo root"
    );

    // Projected ONE-WAY to standalone Antigravity + Codex + Claude Code + Claude Desktop + Gemini CLI!
    assert!(home
        .join(format!(
            ".gemini/antigravity/conversations/{acp_conv_id}.db"
        ))
        .is_file());
    assert!(store.get_binding(acp_conv_id, "codex").unwrap().is_some());
    assert!(store
        .get_binding(acp_conv_id, "claude-code")
        .unwrap()
        .is_some());
    assert!(store
        .get_binding(acp_conv_id, "claude-desktop")
        .unwrap()
        .is_some());
    assert!(store
        .get_binding(acp_conv_id, "gemini-cli")
        .unwrap()
        .is_some());
    assert_eq!(
        fs::read(&acp_conv_db).unwrap(),
        acp_db_bytes_before,
        "T3 Antigravity ACP DB must stay strictly read-only (zero writes)!"
    );

    // Simulate live T3 Antigravity turn 2 appended to ACP DB -> watch tick dynamically propagates!
    let t2 = vec![
        (
            "user".to_string(),
            wrapped_prompt.to_string(),
            "2026-12-03T12:00:00Z".to_string(),
        ),
        (
            "assistant".to_string(),
            "Live T3 Antigravity response turn 1".to_string(),
            "2026-12-03T12:00:01Z".to_string(),
        ),
        (
            "user".to_string(),
            "Turn 2 appended live while T3 executes".to_string(),
            "2026-12-03T12:00:10Z".to_string(),
        ),
        (
            "assistant".to_string(),
            "Turn 2 dynamic sync verified".to_string(),
            "2026-12-03T12:00:11Z".to_string(),
        ),
    ];
    let _ = nexus_memory_system_core::antigravity_native::write_antigravity_conv_db(
        &acp_conv_db,
        acp_conv_id,
        acp_conv_id,
        "proj-wt",
        &wt_uri,
        &t2,
        now_ms,
        now_ms + 10_500,
    )
    .unwrap();
    let tick = store
        .run_watch_tick_with_discovery(true, false, now_ms + 12_000, &probe)
        .unwrap();
    assert!(tick.events_appended >= 2);
    assert!(tick.siblings_projected >= 4);
    let cc_projected_loc = store
        .get_binding(acp_conv_id, "claude-code")
        .unwrap()
        .unwrap()
        .native_locator;
    assert!(fs::read_to_string(&cc_projected_loc)
        .unwrap()
        .contains("Turn 2 dynamic sync verified"));
}

#[test]
fn t3_takeover_lineage_unifies_migrated_origin_and_appends_in_place_without_duplicates() {
    // 1. Cryptographic RFC 4122 UUIDv5 parity with Python `uuid.uuid5(uuid.NAMESPACE_URL, ...)`
    let orig_uuid = "01a0b8fc-631c-7cc0-bbeb-c8681babfabf";
    let t3_migrated_tid = nexus_memory_system_core::adapters::uuid5_namespace_url(&format!(
        "nexus-t3code:antigravity_transcript:{orig_uuid}:1"
    ));
    assert_eq!(t3_migrated_tid, "c1f46ab0-b458-5dd9-b2f0-8186801355c3");

    let tmp = TempDirGuard::new("t3-takeover-lineage");
    let home = tmp.path().join("home");
    let repo_dir = tmp.path().join("Real World Interaction");
    let wt_dir = home.join(".t3/worktrees/Real World Interaction/t3-wt-rwi");
    fs::create_dir_all(&repo_dir).unwrap();
    fs::create_dir_all(&wt_dir).unwrap();
    let main_repo_str =
        nexus_memory_system_core::adapters::canonicalize_workspace_cwd(&repo_dir.to_string_lossy());
    fs::write(
        wt_dir.join(".git"),
        format!("gitdir: {main_repo_str}/.git/worktrees/t3-wt-rwi\n"),
    )
    .unwrap();
    fs::create_dir_all(repo_dir.join(".git/worktrees/t3-wt-rwi")).unwrap();

    let now_ms = 1_796_360_000_000i64;
    let probe = nexus_memory_system_core::coordinator::OsProcessProbe;
    let store_path = tmp.path().join("canonical.sqlite");
    let mut store = EventStore::open(&store_path).unwrap();

    // 2. Seed pre-existing standalone Antigravity DB under `orig_uuid` with 5 native steps
    //    (including a non-14/15 native tool step at idx=2 that MUST survive untouched!)
    let ag_root = home.join(".gemini/antigravity");
    let ag_sum_db = ag_root.join("conversation_summaries.db");
    init_antigravity_summaries_db(&ag_sum_db);
    let ag_orig_db = ag_root.join(format!("conversations/{orig_uuid}.db"));
    let orig_uri =
        nexus_memory_system_core::antigravity_native::encode_antigravity_file_uri(&main_repo_str);
    let orig_ag_turns = vec![
        (
            "user".to_string(),
            "Original native AG turn 0".to_string(),
            "2026-10-01T10:00:00Z".to_string(),
        ),
        (
            "assistant".to_string(),
            "Original native AG reply 1".to_string(),
            "2026-10-01T10:00:05Z".to_string(),
        ),
    ];
    let orig_traj_blob = nexus_memory_system_core::antigravity_native::write_antigravity_conv_db(
        &ag_orig_db,
        orig_uuid,
        "11111111-2222-4333-8444-555555555555",
        "proj-rwi-orig",
        &orig_uri,
        &orig_ag_turns,
        now_ms - 86_400_000,
        now_ms - 86_400_000,
    )
    .unwrap();
    // Insert 3 extra native steps (idx 2 = tool step_type 9, idx 3 = user, idx 4 = assistant)
    {
        let conn = Connection::open(&ag_orig_db).unwrap();
        conn.execute(
            "INSERT INTO steps(idx, step_type, status, has_subtrajectory, metadata, step_payload, step_format)
             VALUES (2, 9, 3, 0, X'0102', X'deadbeef', 0)",
            [],
        )
        .unwrap();
        let (um, up) = nexus_memory_system_core::antigravity_native::encode_user_step_blobs(
            "Original native AG turn 3",
            "33333333-3333-4333-8333-333333333333",
            now_ms - 86_000_000,
        );
        let (am, ap) = nexus_memory_system_core::antigravity_native::encode_planner_step_blobs(
            "Original native AG reply 4",
            "44444444-4444-4444-8444-444444444444",
            now_ms - 85_995_000,
        );
        conn.execute(
            "INSERT INTO steps(idx, step_type, status, has_subtrajectory, metadata, step_payload, step_format)
             VALUES (3, 14, 3, 0, ?1, ?2, 0)",
            rusqlite::params![um, up],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO steps(idx, step_type, status, has_subtrajectory, metadata, step_payload, step_format)
             VALUES (4, 15, 3, 0, ?1, ?2, 0)",
            rusqlite::params![am, ap],
        )
        .unwrap();
    }
    let orig_raw_sum = nexus_memory_system_core::antigravity_native::encode_raw_summary_blob(
        "Real World Interaction：Mac端",
        5,
        now_ms - 86_400_000,
        now_ms - 85_995_000,
        now_ms - 86_000_000,
        3,
        "11111111-2222-4333-8444-555555555555",
        &orig_uri,
        &orig_traj_blob,
    );
    nexus_memory_system_core::antigravity_native::upsert_antigravity_summary_and_fts(
        &ag_sum_db,
        orig_uuid,
        "Real World Interaction：Mac端",
        "Original native AG reply 4",
        &orig_uri,
        &main_repo_str,
        "proj-rwi-orig",
        "Real World Interaction",
        "",
        "",
        &orig_ag_turns,
        3,
        now_ms - 86_000_000,
        now_ms - 85_995_000,
        &orig_raw_sum,
    )
    .unwrap();
    // Also seed Antigravity's `agyhub_summaries_proto.pb` with the stale 5-step summary + an
    // unrelated conversation so we prove Nexus updates `orig_uuid` in-place while preserving others!
    let agyhub_pb = ag_root.join("agyhub_summaries_proto.pb");
    fs::write(&agyhub_pb, b"").unwrap();
    nexus_memory_system_core::antigravity_native::upsert_agyhub_summaries_proto(
        &ag_root,
        "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        &orig_raw_sum,
    )
    .unwrap();
    nexus_memory_system_core::antigravity_native::upsert_agyhub_summaries_proto(
        &ag_root,
        orig_uuid,
        &orig_raw_sum,
    )
    .unwrap();

    // 3. Seed pre-existing Codex paginated `state_5.sqlite` + `thread_history_1.sqlite` under
    //    `orig_uuid` with 2 native turns AND NO `.jsonl` on disk (compressed/archived rollout!)
    let codex_home = home.join(".codex");
    fs::create_dir_all(codex_home.join("sessions/2026/10/08")).unwrap();
    let state5 = codex_home.join("state_5.sqlite");
    let hist_db = codex_home.join("thread_history_1.sqlite");
    init_codex_0173_dbs(&codex_home, "proj-rwi-orig", &main_repo_str);
    let missing_rollout = codex_home.join(format!(
        "sessions/2026/10/08/rollout-2026-10-08T15-10-37-{orig_uuid}.jsonl"
    ));
    {
        let s5 = Connection::open(&state5).unwrap();
        s5.execute(
            "INSERT INTO threads(id, rollout_path, created_at, updated_at, source, model_provider, cwd, title, sandbox_policy, approval_mode, history_mode, recency_at, recency_at_ms)
             VALUES (?1, ?2, 1790000000, 1790000100, 'cli', 'openai', ?3, 'Original Codex RWI Title', '{}', 'on-request', 'paginated', 1790000100, 1790000100000)",
            rusqlite::params![orig_uuid, missing_rollout.to_string_lossy().as_ref(), &main_repo_str],
        )
        .unwrap();
        let ch = Connection::open(&hist_db).unwrap();
        ch.execute(
            "INSERT INTO thread_turns(thread_id, turn_id, rollout_ordinal, status, started_at, completed_at, duration_ms, first_user_item_id, final_agent_item_id, rollout_byte_offset, rollout_end_ordinal, rollout_end_byte_offset, root_turn_id)
             VALUES (?1, 'orig-turn-1', 1, 'completed', 1790000000, 1790000010, 10000, 'u1', 'a1', 100, 5, 500, 'orig-turn-1'),
                    (?1, 'orig-turn-2', 6, 'completed', 1790000020, 1790000030, 10000, 'u2', 'a2', 500, 10, 1000, 'orig-turn-2')",
            [orig_uuid],
        )
        .unwrap();
        ch.execute(
            "INSERT INTO thread_items(thread_id, turn_id, item_id, rollout_ordinal, created_at_ms, item_json, item_type, updated_at_ordinal, started_at_ms, completed_at_ms)
             VALUES (?1, 'orig-turn-1', 'u1', 2, 1790000000000, '{\"type\":\"userMessage\",\"id\":\"u1\"}', 'userMessage', 2, 1790000000000, 1790000000000),
                    (?1, 'orig-turn-2', 'u2', 7, 1790000020000, '{\"type\":\"userMessage\",\"id\":\"u2\"}', 'userMessage', 7, 1790000020000, 1790000020000)",
            [orig_uuid],
        )
        .unwrap();
        ch.execute(
            "INSERT INTO thread_history_projection_state(thread_id, next_rollout_byte_offset, next_rollout_ordinal)
             VALUES (?1, 1024, 11)",
            [orig_uuid],
        )
        .unwrap();
    }

    // 4. Seed pre-existing Claude Code `.jsonl` under an older project dir alias with native `thinking`!
    let cc_old_dir = home.join(".claude/projects/-old-alias-rwi");
    fs::create_dir_all(&cc_old_dir).unwrap();
    let cc_orig_jsonl = cc_old_dir.join(format!("{orig_uuid}.jsonl"));
    let orig_cc_uuid = "99999999-8888-4777-8666-555555555555";
    let orig_cc_content = format!(
        "{}\n{}\n",
        serde_json::json!({
            "parentUuid": Value::Null,
            "isSidechain": false,
            "cwd": &main_repo_str,
            "sessionId": orig_uuid,
            "uuid": "88888888-7777-4666-8555-444444444444",
            "timestamp": "2026-10-01T10:00:00Z",
            "type": "user",
            "message": {"role": "user", "content": "Original native CC turn"}
        }),
        serde_json::json!({
            "parentUuid": "88888888-7777-4666-8555-444444444444",
            "isSidechain": false,
            "cwd": &main_repo_str,
            "sessionId": orig_uuid,
            "uuid": orig_cc_uuid,
            "timestamp": "2026-10-01T10:00:05Z",
            "type": "assistant",
            "message": {
                "id": "msg_orig_cc",
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "Native thinking block preserved forever"},
                    {"type": "text", "text": "Original native CC reply"}
                ]
            }
        })
    );
    fs::write(&cc_orig_jsonl, &orig_cc_content).unwrap();
    let cd_dir = home.join("Library/Application Support/Claude/claude-code-sessions/org-1/usr-1");
    fs::create_dir_all(&cd_dir).unwrap();
    // Seed a pre-existing Claude Desktop index whose filename (`local_<desktop_uuid>.json`)
    // differs from `cliSessionId` (`orig_uuid`) — Nexus MUST update it in-place with zero duplicate!
    let cd_existing_idx = cd_dir.join("local_8db1feef-170d-4718-ba5e-772eebf81e37.json");
    fs::write(
        &cd_existing_idx,
        serde_json::to_string_pretty(&serde_json::json!({
            "sessionId": "local_8db1feef-170d-4718-ba5e-772eebf81e37",
            "cliSessionId": orig_uuid,
            "sessionMode": "code",
            "title": "RWI Mac 端：本地服务进程与启动恢复",
            "cwd": &main_repo_str,
            "originCwd": &main_repo_str,
            "createdAt": now_ms - 86_400_000,
            "lastActivityAt": now_ms - 86_400_000,
            "isArchived": false,
            "importedFrom": "codex"
        }))
        .unwrap(),
    )
    .unwrap();

    // 5. Seed T3 Code `statev2.sqlite` (read-only!) linking migrated `t3_migrated_tid` ->
    //    active `antigravity-acp` UUID `acp_uuid` + transient empty Codex peer `transient_cx_uuid`
    let acp_uuid = "eee14a11-4278-4a1d-bb7c-176226e22ba9";
    let transient_cx_uuid = "01a2361c-74ef-7811-9954-084ae4be2689";
    let transient_cx_rollout = codex_home.join(format!(
        "sessions/2026/12/02/rollout-2026-12-02T17-36-04-{transient_cx_uuid}.jsonl"
    ));
    fs::create_dir_all(transient_cx_rollout.parent().unwrap()).unwrap();
    fs::write(
        &transient_cx_rollout,
        format!(
            "{}\n",
            serde_json::json!({
                "timestamp": "2026-12-02T17:36:04Z",
                "type": "session_meta",
                "payload": {"id": transient_cx_uuid, "cwd": &main_repo_str}
            })
        ),
    )
    .unwrap();

    let t3_db = home.join(".t3/userdata/statev2.sqlite");
    fs::create_dir_all(t3_db.parent().unwrap()).unwrap();
    {
        let t3 = Connection::open(&t3_db).unwrap();
        t3.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads (
                 thread_id TEXT PRIMARY KEY,
                 title TEXT,
                 updated_at TEXT,
                 deleted_at TEXT
             );
             CREATE TABLE orchestration_v2_projection_provider_threads (
                 id TEXT PRIMARY KEY,
                 thread_id TEXT NOT NULL,
                 provider TEXT NOT NULL,
                 first_run_ordinal INTEGER,
                 payload_json TEXT NOT NULL
             );",
        )
        .unwrap();
        t3.execute(
            "INSERT INTO orchestration_v2_projection_threads(thread_id, title, updated_at, deleted_at)
             VALUES (?1, 'Real World Interaction：Mac端', '2026-12-03T17:00:00Z', NULL)",
            [&t3_migrated_tid],
        )
        .unwrap();
        t3.execute(
            "INSERT INTO orchestration_v2_projection_provider_threads(id, thread_id, provider, first_run_ordinal, payload_json)
             VALUES ('pt-1', ?1, 'antigravity', 1, ?2),
                    ('pt-2', ?1, 'magpie-codex', 21, ?3)",
            rusqlite::params![
                &t3_migrated_tid,
                serde_json::json!({"nativeThreadRef": {"driver": "antigravity", "nativeId": acp_uuid}}).to_string(),
                serde_json::json!({"nativeThreadRef": {"driver": "codex", "nativeId": transient_cx_uuid}}).to_string(),
            ],
        )
        .unwrap();
    }

    // 6. Seed active T3 embedded `antigravity-acp` DB with a T3 Context handoff preamble + real turn 1
    let acp_root = home.join(".t3/userdata/providers/antigravity/prof-test/antigravity-acp");
    let acp_sum_db = acp_root.join("conversation_summaries.db");
    init_antigravity_summaries_db(&acp_sum_db);
    let acp_conv_db = acp_root.join(format!("conversations/{acp_uuid}.db"));
    let wt_uri = nexus_memory_system_core::antigravity_native::encode_antigravity_file_uri(
        &wt_dir.to_string_lossy(),
    );
    let handoff_wrapped = "<t3_code_instructions>\nT3 rules\n</t3_code_instructions>\n\n<user_request>\nContext handoff (manual_context):\nProvider context handoff. Thread: c1f46ab0.\nLong prior summary...\n\nUser message:\nLive T3 takeover continuation prompt 1\n</user_request>";
    let acp_t1 = vec![
        (
            "user".to_string(),
            handoff_wrapped.to_string(),
            "2026-12-03T17:00:00Z".to_string(),
        ),
        (
            "assistant".to_string(),
            "Live T3 takeover reply 1".to_string(),
            "2026-12-03T17:00:05Z".to_string(),
        ),
    ];
    nexus_memory_system_core::antigravity_native::write_antigravity_conv_db(
        &acp_conv_db,
        acp_uuid,
        acp_uuid,
        "proj-wt",
        &wt_uri,
        &acp_t1,
        now_ms,
        now_ms + 500,
    )
    .unwrap();
    let acp_raw_sum = nexus_memory_system_core::antigravity_native::encode_raw_summary_blob(
        "Reviewing RWI Sessions fragment",
        2,
        now_ms,
        now_ms + 500,
        now_ms,
        0,
        acp_uuid,
        &wt_uri,
        &[],
    );
    nexus_memory_system_core::antigravity_native::upsert_antigravity_summary_and_fts(
        &acp_sum_db,
        acp_uuid,
        "Reviewing RWI Sessions fragment",
        "Live T3 takeover reply 1",
        &wt_uri,
        &wt_dir.to_string_lossy(),
        "proj-wt",
        "Real World Interaction",
        "",
        "",
        &acp_t1,
        0,
        now_ms,
        now_ms + 500,
        &acp_raw_sum,
    )
    .unwrap();
    let acp_bytes_before = fs::read(&acp_conv_db).unwrap();
    let t3_db_bytes_before = fs::read(&t3_db).unwrap();

    // 7. Register strict 5-harness mesh (NO `t3code` write target!) & run discovery
    store
        .register_session_watch_mesh(
            "mesh-t3-takeover",
            &home,
            None,
            "",
            &LIVE_FIVE_HARNESSES
                .iter()
                .map(|s| s.to_string())
                .collect::<Vec<_>>(),
            true,
            now_ms,
        )
        .unwrap();
    let disc = store
        .run_session_mesh_discovery_pass(now_ms + 1_000, &probe)
        .unwrap();
    assert!(disc.new_sessions_discovered >= 1);

    // ZERO duplicate sessions under `acp_uuid` or `transient_cx_uuid`!
    assert!(store.session_metadata(acp_uuid).unwrap().is_none());
    assert!(store.session_metadata(transient_cx_uuid).unwrap().is_none());
    assert!(!ag_root
        .join(format!("conversations/{acp_uuid}.db"))
        .exists());

    // Unified under exact migrated origin `orig_uuid` with authentic T3 thread title!
    let meta = store
        .session_metadata(orig_uuid)
        .unwrap()
        .expect("migrated origin canonical session must exist");
    assert_eq!(meta.title, "Real World Interaction：Mac端");
    assert_eq!(
        store
            .get_binding(orig_uuid, "antigravity-acp")
            .unwrap()
            .unwrap()
            .sync_mode,
        "read_only_source"
    );
    // Strict read-only invariant on `~/.t3/userdata/`!
    assert_eq!(fs::read(&acp_conv_db).unwrap(), acp_bytes_before);
    assert_eq!(fs::read(&t3_db).unwrap(), t3_db_bytes_before);

    // Standalone Antigravity: all 5 original steps (including step_type=9 at idx=2!) INTACT + 2 new continuation steps!
    {
        let conn = Connection::open(&ag_orig_db).unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM steps", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 7, "5 original native steps + 2 T3 continuation steps");
        let tool_type: i64 = conn
            .query_row("SELECT step_type FROM steps WHERE idx = 2", [], |r| {
                r.get(0)
            })
            .unwrap();
        assert_eq!(
            tool_type, 9,
            "native non-14/15 tool step must remain untouched"
        );
        let (decoded_turns, _) =
            nexus_memory_system_core::antigravity_native::read_antigravity_conv_db_turns(
                &ag_orig_db,
                -1,
                now_ms,
            )
            .unwrap();
        assert_eq!(decoded_turns.len(), 6);
        assert_eq!(decoded_turns[0].text, "Original native AG turn 0");
        assert_eq!(
            decoded_turns[4].text,
            "Live T3 takeover continuation prompt 1"
        );
        assert_eq!(decoded_turns[5].text, "Live T3 takeover reply 1");
        let sconn = Connection::open(&ag_sum_db).unwrap();
        let (stitle, scnt): (String, i64) = sconn
            .query_row(
                "SELECT title, step_count FROM conversation_summaries WHERE conversation_id = ?1",
                [orig_uuid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(stitle, "Real World Interaction：Mac端");
        assert_eq!(scnt, 7);
        // Verify `agyhub_summaries_proto.pb` ALSO updated `orig_uuid` to step_count=7 while keeping other entries!
        let hub_bytes = fs::read(&agyhub_pb).unwrap();
        let hub_fields = decode_pb_fields(&hub_bytes).unwrap();
        assert_eq!(
            hub_fields.len(),
            2,
            "must preserve unrelated hub entry + updated orig_uuid"
        );
        let mut saw_orig_7 = false;
        let mut saw_other = false;
        for (fn_num, val) in hub_fields {
            if fn_num == 1 {
                if let nexus_memory_system_core::antigravity_native::PbValue::Bytes(eb) = val {
                    let sub = decode_pb_fields(&eb).unwrap();
                    let id = sub.iter().find_map(|(k, v)| {
                        if *k == 1 {
                            if let nexus_memory_system_core::antigravity_native::PbValue::Bytes(b) =
                                v
                            {
                                return String::from_utf8(b.clone()).ok();
                            }
                        }
                        None
                    });
                    let summary_b = sub.iter().find_map(|(k, v)| {
                        if *k == 2 {
                            if let nexus_memory_system_core::antigravity_native::PbValue::Bytes(b) =
                                v
                            {
                                return Some(b.clone());
                            }
                        }
                        None
                    });
                    if id.as_deref() == Some("aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee") {
                        saw_other = true;
                    } else if id.as_deref() == Some(orig_uuid) {
                        let sf = decode_pb_fields(&summary_b.unwrap()).unwrap();
                        let sc = sf.iter().find_map(|(k, v)| {
                            if *k == 2 {
                                if let nexus_memory_system_core::antigravity_native::PbValue::Varint(n) = v {
                                    return Some(*n);
                                }
                            }
                            None
                        });
                        assert_eq!(
                            sc,
                            Some(7),
                            "agyhub_summaries_proto.pb must reflect updated step_count=7"
                        );
                        saw_orig_7 = true;
                    }
                }
            }
        }
        assert!(saw_orig_7 && saw_other);
    }

    // Standalone Codex: 2 original turns UNTOUCHED + 1 continuation turn appended in `thread_history_1.sqlite`
    // AND missing archived `.jsonl` was NOT created as a truncated stub!
    assert!(
        !missing_rollout.exists(),
        "must not create truncated rollout file when original paginated rollout was compressed/removed"
    );
    {
        let ch = Connection::open(&hist_db).unwrap();
        let tcnt: i64 = ch
            .query_row(
                "SELECT COUNT(*) FROM thread_turns WHERE thread_id = ?1",
                [orig_uuid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(tcnt, 3, "2 original native turns + 1 T3 continuation turn");
        let orig_exists: i64 = ch
            .query_row(
                "SELECT COUNT(*) FROM thread_turns WHERE thread_id = ?1 AND turn_id IN ('orig-turn-1', 'orig-turn-2')",
                [orig_uuid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(orig_exists, 2);
    }

    // Standalone Claude Code + Desktop: exact original bytes preserved + continuation chained onto `orig_cc_uuid`!
    let cc_after_1 = fs::read_to_string(&cc_orig_jsonl).unwrap();
    assert!(cc_after_1.starts_with(&orig_cc_content));
    assert!(cc_after_1.contains("Native thinking block preserved forever"));
    assert!(cc_after_1.contains("Live T3 takeover continuation prompt 1"));
    assert!(cc_after_1.contains(&format!("\"parentUuid\":\"{orig_cc_uuid}\"")));
    assert!(!cc_after_1.contains("Context handoff (manual_context)"));
    assert!(
        !cd_dir.join(format!("local_{orig_uuid}.json")).exists(),
        "must update existing local_<desktop_uuid>.json in-place instead of creating duplicate local_<cli_sid>.json"
    );
    let cd_val: Value =
        serde_json::from_str(&fs::read_to_string(&cd_existing_idx).unwrap()).unwrap();
    assert_eq!(
        cd_val.get("sessionId").and_then(Value::as_str),
        Some("local_8db1feef-170d-4718-ba5e-772eebf81e37")
    );
    assert_eq!(
        cd_val.get("title").and_then(Value::as_str),
        Some("RWI Mac 端：本地服务进程与启动恢复")
    );
    assert_eq!(
        cd_val.get("encodedProjectDir").and_then(Value::as_str),
        Some("-old-alias-rwi")
    );
    assert!(
        cd_val
            .get("lastActivityAt")
            .and_then(Value::as_i64)
            .unwrap_or(0)
            >= now_ms
    );

    // 8. Simulate live Turn 2 appended to `acp_uuid.db` -> watch tick appends cleanly with ZERO duplication!
    let acp_t2 = vec![
        acp_t1[0].clone(),
        acp_t1[1].clone(),
        (
            "user".to_string(),
            "Live T3 takeover turn 2".to_string(),
            "2026-12-03T17:01:00Z".to_string(),
        ),
        (
            "assistant".to_string(),
            "Live T3 takeover reply 2".to_string(),
            "2026-12-03T17:01:05Z".to_string(),
        ),
    ];
    nexus_memory_system_core::antigravity_native::write_antigravity_conv_db(
        &acp_conv_db,
        acp_uuid,
        acp_uuid,
        "proj-wt",
        &wt_uri,
        &acp_t2,
        now_ms,
        now_ms + 65_000,
    )
    .unwrap();
    let tick = store
        .run_watch_tick_with_discovery(true, false, now_ms + 70_000, &probe)
        .unwrap();
    assert!(tick.events_appended >= 2);

    // Verify Turn 1 was NOT duplicated and Turn 2 was appended cleanly across Antigravity, Codex, Claude!
    {
        let conn = Connection::open(&ag_orig_db).unwrap();
        let cnt: i64 = conn
            .query_row("SELECT COUNT(*) FROM steps", [], |r| r.get(0))
            .unwrap();
        assert_eq!(cnt, 9, "5 original + 4 continuation steps (no duplicates!)");
    }
    {
        let ch = Connection::open(&hist_db).unwrap();
        let tcnt: i64 = ch
            .query_row(
                "SELECT COUNT(*) FROM thread_turns WHERE thread_id = ?1",
                [orig_uuid],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(
            tcnt, 4,
            "2 original + 2 continuation turns (no duplicates!)"
        );
    }
    let cc_after_2 = fs::read_to_string(&cc_orig_jsonl).unwrap();
    assert!(cc_after_2.starts_with(&orig_cc_content));
    assert_eq!(
        cc_after_2
            .matches("Live T3 takeover continuation prompt 1")
            .count(),
        1
    );
    assert_eq!(cc_after_2.matches("Live T3 takeover reply 2").count(), 1);
}

#[test]
fn antigravity_and_antigravity_acp_shared_session_zero_conflict_and_prefix_dedup() {
    let tmp = TempDirGuard::new("ag-acp-dedup");
    let store_path = tmp.path().join("canonical.sqlite");
    let mut store = EventStore::open(&store_path).unwrap();
    let probe = nexus_memory_system_core::coordinator::OsProcessProbe;
    let now_ms = 1_796_553_000_000i64;

    let ag_convs = tmp.path().join("ag/conversations");
    let acp_convs = tmp.path().join("t3/antigravity-acp/conversations");
    fs::create_dir_all(&ag_convs).unwrap();
    fs::create_dir_all(&acp_convs).unwrap();

    // Case 1: `antigravity` ingests first (`agdb-<sid>-meta`, `agdb-<sid>-u-0`, `agdb-<sid>-a-1`),
    // then `antigravity-acp` binds to the SAME `session_id` at `ingest_byte_offset == 0` with
    // overlapping prefix turns PLUS 2 brand-new tail turns.
    // Must succeed with ZERO `StoreError::Conflict`, ZERO duplicate turns, and offset == 4!
    let sid1 = "01a1f46a-8be3-7560-a3ee-9dc215f93feb";
    let acp_id1 = "998341c3-28ab-4263-a140-72b2a6ae0f41";
    let ag_db1 = ag_convs.join(format!("{sid1}.db"));
    let acp_db1 = acp_convs.join(format!("{acp_id1}.db"));

    let base_turns = vec![
        (
            "user".to_string(),
            "Shared turn 0 prompt".to_string(),
            "2026-12-06T09:00:00Z".to_string(),
        ),
        (
            "assistant".to_string(),
            "Shared turn 0 reply".to_string(),
            "2026-12-06T09:00:05Z".to_string(),
        ),
    ];
    let mut acp_turns1 = base_turns.clone();
    acp_turns1.push((
        "user".to_string(),
        "ACP new turn 1 prompt".to_string(),
        "2026-12-06T09:05:00Z".to_string(),
    ));
    acp_turns1.push((
        "assistant".to_string(),
        "ACP new turn 1 reply".to_string(),
        "2026-12-06T09:05:05Z".to_string(),
    ));

    nexus_memory_system_core::antigravity_native::write_antigravity_conv_db(
        &ag_db1,
        sid1,
        "Shared AG Session",
        "proj-1",
        "file:///tmp/proj-1",
        &base_turns,
        now_ms,
        now_ms + 5_000,
    )
    .unwrap();
    let ag_sum_db = tmp.path().join("ag/conversation_summaries.db");
    let acp_sum_db = tmp
        .path()
        .join("t3/antigravity-acp/conversation_summaries.db");
    init_antigravity_summaries_db(&ag_sum_db);
    init_antigravity_summaries_db(&acp_sum_db);
    nexus_memory_system_core::antigravity_native::upsert_antigravity_summary_and_fts(
        &ag_sum_db,
        sid1,
        "Shared AG Session",
        "Shared turn 0 reply",
        "file:///tmp/proj-1",
        "/tmp/proj-1",
        "proj-1",
        "proj-1",
        "",
        "",
        &base_turns,
        0,
        now_ms,
        now_ms + 5_000,
        &[],
    )
    .unwrap();
    nexus_memory_system_core::antigravity_native::write_antigravity_conv_db(
        &acp_db1,
        acp_id1,
        "Shared AG Session",
        "proj-1",
        "file:///tmp/proj-1",
        &acp_turns1,
        now_ms,
        now_ms + 305_000,
    )
    .unwrap();
    nexus_memory_system_core::antigravity_native::upsert_antigravity_summary_and_fts(
        &acp_sum_db,
        acp_id1,
        "Shared AG Session",
        "ACP new turn 1 reply",
        "file:///tmp/proj-1",
        "/tmp/proj-1",
        "proj-1",
        "proj-1",
        "",
        "",
        &acp_turns1,
        0,
        now_ms,
        now_ms + 305_000,
        &[],
    )
    .unwrap();

    let rep_ag = store
        .ingest_antigravity_conv_db(sid1, "antigravity", sid1, &ag_db1, None, now_ms, &probe)
        .unwrap();
    assert_eq!(rep_ag.events_appended, 3); // meta + 2 turns

    let rep_acp = store
        .ingest_antigravity_conv_db(
            sid1,
            "antigravity-acp",
            acp_id1,
            &acp_db1,
            None,
            now_ms + 310_000,
            &probe,
        )
        .expect("antigravity-acp sibling ingest must NEVER fail with StoreError::Conflict");
    assert_eq!(
        rep_acp.events_appended, 2,
        "only the 2 genuinely new tail turns should be appended"
    );
    assert_eq!(rep_acp.new_byte_offset, 4);

    let msg_texts: Vec<String> = store
        .list_session(sid1)
        .unwrap()
        .into_iter()
        .filter(|e| e.event_type == "message.appended")
        .filter_map(|e| {
            e.payload
                .get("text")
                .and_then(Value::as_str)
                .map(ToString::to_string)
        })
        .collect();
    assert_eq!(
        msg_texts,
        vec![
            "Shared turn 0 prompt",
            "Shared turn 0 reply",
            "ACP new turn 1 prompt",
            "ACP new turn 1 reply",
        ]
    );

    // Case 2: 100% overlapping prefix (zero new turns) — `ingest_byte_offset` MUST still advance
    // from 0 -> 2 so subsequent watcher ticks never stay wedged at offset 0!
    let sid2 = "02b2f46a-8be3-7560-a3ee-9dc215f93feb";
    let acp_id2 = "888341c3-28ab-4263-a140-72b2a6ae0f41";
    let ag_db2 = ag_convs.join(format!("{sid2}.db"));
    let acp_db2 = acp_convs.join(format!("{acp_id2}.db"));
    nexus_memory_system_core::antigravity_native::write_antigravity_conv_db(
        &ag_db2,
        sid2,
        "Identical Peer Session",
        "proj-2",
        "file:///tmp/proj-2",
        &base_turns,
        now_ms,
        now_ms + 5_000,
    )
    .unwrap();
    nexus_memory_system_core::antigravity_native::write_antigravity_conv_db(
        &acp_db2,
        acp_id2,
        "Identical Peer Session",
        "proj-2",
        "file:///tmp/proj-2",
        &base_turns,
        now_ms,
        now_ms + 5_000,
    )
    .unwrap();
    store
        .ingest_antigravity_conv_db(sid2, "antigravity", sid2, &ag_db2, None, now_ms, &probe)
        .unwrap();
    let rep_acp2 = store
        .ingest_antigravity_conv_db(
            sid2,
            "antigravity-acp",
            acp_id2,
            &acp_db2,
            None,
            now_ms + 10_000,
            &probe,
        )
        .unwrap();
    assert_eq!(rep_acp2.events_appended, 0);
    assert_eq!(rep_acp2.new_byte_offset, 2);
    let b2 = store.get_binding(sid2, "antigravity-acp").unwrap().unwrap();
    assert_eq!(
        b2.ingest_byte_offset, 2,
        "cursor must advance even when all turns deduplicated to empty"
    );
}

#[test]
fn full_fidelity_steps_thinking_tools_markdown_projects_and_sections_across_four_harnesses() {
    use nexus_memory_system_core::antigravity_native::{
        read_antigravity_conv_db_steps, write_antigravity_conv_db_steps_with_preserve,
        AntigravityDecodedStepKind, AntigravityToolCallSpec, AntigravityWriteGenericTool,
        AntigravityWriteStep,
    };

    let tmp = TempDirGuard::new("full-fidelity-4h");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();
    let ws = tmp.path().join("workspace/demo-repo");
    fs::create_dir_all(&ws).unwrap();
    let ws_str = ws.to_string_lossy().to_string();
    let ws_uri = nexus_memory_system_core::antigravity_native::encode_antigravity_file_uri(&ws_str);

    let mut store = EventStore::open(tmp.path().join("canonical.sqlite")).unwrap();
    let probe = nexus_memory_system_core::coordinator::OsProcessProbe;
    let now_ms = 1_796_600_000_000i64;

    // ── 1. Seed rich Antigravity 2.x ACP `.db` (thinking + run_command ok/err + MCP + Markdown) ──
    let sid = "01a9f001-1111-7000-8000-000000000001";
    let acp_db = home.join(format!("acp/conversations/{sid}.db"));
    let final_md = "## 审计结论\n\n- 状态：**通过**\n\n```rust\nfn ok() -> bool { true }\n```\n\n| 项 | 结果 |\n|---|---|\n| 同步 | 100% |";
    let rich_steps = vec![
        AntigravityWriteStep::UserInput {
            text: "请检查仓库并运行测试\n- 保留所有中间步骤".into(),
            timestamp: "2026-12-07T08:00:00Z".into(),
        },
        AntigravityWriteStep::PlannerResponse {
            text: "我先检查 Git 状态、运行测试并拉取项目列表。".into(),
            thinking: Some("**Planning checks**\n1. Inspect git status\n2. Run failing test\n3. Query MCP projects".into()),
            tool_calls: vec![
                AntigravityToolCallSpec {
                    call_id: "call_cmd_ok".into(),
                    tool_name: "run_command".into(),
                    arguments_json: json!({"CommandLine": "git status -sb", "cwd": ws_str}).to_string(),
                },
                AntigravityToolCallSpec {
                    call_id: "call_cmd_err".into(),
                    tool_name: "run_command".into(),
                    arguments_json: json!({"CommandLine": "cargo test broken", "cwd": ws_str}).to_string(),
                },
                AntigravityToolCallSpec {
                    call_id: "call_mcp_proj".into(),
                    tool_name: "mcp_t3-code_t3_project_list".into(),
                    arguments_json: json!({"limit": 10}).to_string(),
                },
            ],
            phase_code: 1,
            timestamp: "2026-12-07T08:00:02Z".into(),
        },
        AntigravityWriteStep::GenericTool(AntigravityWriteGenericTool {
            call_id: "call_cmd_ok".into(),
            tool_name: "run_command".into(),
            arguments_json: json!({"CommandLine": "git status -sb", "cwd": ws_str}).to_string(),
            output: "## main...origin/main\n M src/lib.rs\n".into(),
            command: Some("git status -sb".into()),
            cwd: Some(ws_str.clone()),
            exit_code: Some(0),
            is_error: false,
            summary: Some("Check git status".into()),
            verb: Some("Ran".into()),
            icon: Some("terminal".into()),
            category: Some("terminal".into()),
            timestamp: "2026-12-07T08:00:03Z".into(),
        }),
        AntigravityWriteStep::GenericTool(AntigravityWriteGenericTool {
            call_id: "call_cmd_err".into(),
            tool_name: "run_command".into(),
            arguments_json: json!({"CommandLine": "cargo test broken", "cwd": ws_str}).to_string(),
            output: "error: test `broken` failed (exit code 2)\n".into(),
            command: Some("cargo test broken".into()),
            cwd: Some(ws_str.clone()),
            exit_code: Some(2),
            is_error: true,
            summary: Some("Run broken test".into()),
            verb: Some("Ran".into()),
            icon: Some("terminal".into()),
            category: Some("terminal".into()),
            timestamp: "2026-12-07T08:00:04Z".into(),
        }),
        AntigravityWriteStep::GenericTool(AntigravityWriteGenericTool {
            call_id: "call_mcp_proj".into(),
            tool_name: "mcp_t3-code_t3_project_list".into(),
            arguments_json: json!({"limit": 10}).to_string(),
            output: "{\"projects\":[{\"title\":\"demo-repo\"}]}".into(),
            command: None,
            cwd: None,
            exit_code: None,
            is_error: false,
            summary: Some("List T3 projects".into()),
            verb: Some("Executed".into()),
            icon: Some("build".into()),
            category: Some("actions".into()),
            timestamp: "2026-12-07T08:00:05Z".into(),
        }),
        AntigravityWriteStep::PlannerResponse {
            text: final_md.into(),
            thinking: Some("All tool outputs collected; writing Markdown summary.".into()),
            tool_calls: Vec::new(),
            phase_code: 2,
            timestamp: "2026-12-07T08:00:08Z".into(),
        },
    ];
    write_antigravity_conv_db_steps_with_preserve(
        &acp_db,
        sid,
        sid,
        "proj-demo",
        &ws_uri,
        &rich_steps,
        now_ms,
        now_ms + 8_000,
        None,
    )
    .unwrap();

    // Ingest into canonical store
    let ing = store
        .ingest_antigravity_conv_db(
            sid,
            "antigravity-acp",
            sid,
            &acp_db,
            None,
            now_ms + 9_000,
            &probe,
        )
        .unwrap();
    assert!(
        ing.events_appended >= 9,
        "must ingest user, thinking, commentary, 3 tool_calls, 3 tool_results, final_md; got {}",
        ing.events_appended
    );

    // Attach canonical Project + Section Group
    store
        .upsert_project("proj-demo", &ws_str, "demo-repo", None, now_ms + 9_000)
        .unwrap();
    store
        .assign_session_project(sid, "proj-demo", Some(&ws_str), now_ms + 9_000)
        .unwrap();
    store
        .upsert_section_membership(
            "sec-destruction",
            "Destruction Era",
            "codex",
            sid,
            Some(sid),
            now_ms + 9_000,
        )
        .unwrap();

    // ── 2. Project to Standalone Antigravity 2.x and verify ZERO loss of steps/thinking/tools/group_id ──
    let ag_root = home.join(".gemini/antigravity");
    let ag_sum_db = ag_root.join("conversation_summaries.db");
    init_antigravity_summaries_db(&ag_sum_db);
    let ag_brain_dir = ag_root.join("brain").join(sid);
    store
        .project_to_antigravity(sid, sid, &ag_brain_dir, &ws_str, now_ms + 10_000)
        .unwrap();

    let ag_proj_db = ag_root.join("conversations").join(format!("{sid}.db"));
    let (decoded_ag, _) = read_antigravity_conv_db_steps(&ag_proj_db, -1, now_ms).unwrap();
    assert_eq!(
        decoded_ag
            .iter()
            .filter(|s| s.kind == AntigravityDecodedStepKind::UserInput)
            .count(),
        1
    );
    assert_eq!(
        decoded_ag
            .iter()
            .filter(|s| s.kind == AntigravityDecodedStepKind::Thinking)
            .count(),
        2,
        "both thinking blocks must survive Antigravity projection"
    );
    assert_eq!(
        decoded_ag
            .iter()
            .filter(|s| s.kind == AntigravityDecodedStepKind::ToolCall)
            .count(),
        3,
        "all 3 tool calls must survive Antigravity step_type=15/132 projection"
    );
    let trs: Vec<_> = decoded_ag
        .iter()
        .filter(|s| s.kind == AntigravityDecodedStepKind::ToolResult)
        .collect();
    assert_eq!(trs.len(), 3);
    assert_eq!(trs[0].command.as_deref(), Some("git status -sb"));
    assert_eq!(trs[0].exit_code, Some(0));
    assert!(trs[0].text.contains("M src/lib.rs"));
    assert_eq!(trs[1].exit_code, Some(2));
    assert!(trs[1].is_error);
    assert!(trs[2].text.contains("demo-repo"));
    assert!(
        decoded_ag
            .iter()
            .any(|s| s.kind == AntigravityDecodedStepKind::Assistant && s.text == final_md),
        "exact Markdown formatting must survive verbatim"
    );
    {
        let sconn = Connection::open(&ag_sum_db).unwrap();
        let (scnt, gid): (i64, String) = sconn
            .query_row(
                "SELECT step_count, group_id FROM conversation_summaries WHERE conversation_id = ?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(scnt, 6, "step_count must include all 14/15/132 steps");
        assert_eq!(
            gid, "sec-destruction",
            "section group_id must propagate to Antigravity"
        );
    }

    // ── 3. Project to Codex (rollout + thread_history_1.sqlite + state_5.sqlite sections/projects) ──
    let codex_home = home.join(".codex");
    init_codex_0173_dbs(&codex_home, "existing-proj", "/tmp/other");
    // Add `thread_sections` + `thread_section_id` columns matching Codex 0.173+ live schema
    {
        let s5 = Connection::open(codex_home.join("state_5.sqlite")).unwrap();
        s5.execute_batch(
            "CREATE TABLE IF NOT EXISTS thread_sections (id TEXT PRIMARY KEY, name TEXT NOT NULL, appearance TEXT);
             CREATE TABLE IF NOT EXISTS projects (id TEXT PRIMARY KEY, name TEXT NOT NULL, metadata TEXT NOT NULL DEFAULT '{}', position INTEGER NOT NULL, created_at_ms INTEGER NOT NULL, updated_at_ms INTEGER NOT NULL);
             ALTER TABLE threads ADD COLUMN thread_section_id TEXT;",
        )
        .unwrap();
    }
    let rollout_path = codex_home.join(format!(
        "sessions/2026/12/07/rollout-2026-12-07T08-00-00-{sid}.jsonl"
    ));
    store
        .project_to_codex(
            sid,
            sid,
            &rollout_path,
            Some(&codex_home),
            &ws_str,
            now_ms + 11_000,
        )
        .unwrap();
    {
        let hconn = Connection::open(codex_home.join("thread_history_1.sqlite")).unwrap();
        let types: Vec<String> = hconn
            .prepare("SELECT item_type FROM thread_items WHERE thread_id = ?1 ORDER BY rollout_ordinal ASC")
            .unwrap()
            .query_map([sid], |r| r.get(0))
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            types.contains(&"userMessage".to_string()),
            "missing userMessage: {types:?}"
        );
        assert!(
            types.contains(&"reasoning".to_string()),
            "missing reasoning: {types:?}"
        );
        assert_eq!(
            types
                .iter()
                .filter(|t| t.as_str() == "commandExecution")
                .count(),
            2,
            "both shell commands must appear as native commandExecution items: {types:?}"
        );
        assert_eq!(
            types.iter().filter(|t| t.as_str() == "mcpToolCall").count(),
            1,
            "MCP call must appear as native mcpToolCall item: {types:?}"
        );
        assert!(types.contains(&"agentMessage".to_string()));

        let s5 = Connection::open(codex_home.join("state_5.sqlite")).unwrap();
        let sec_name: String = s5
            .query_row(
                "SELECT name FROM thread_sections WHERE id = 'sec-destruction'",
                [],
                |r| r.get(0),
            )
            .unwrap();
        assert_eq!(sec_name, "Destruction Era");
        let (t_sec, t_proj): (Option<String>, Option<String>) = s5
            .query_row(
                "SELECT thread_section_id, project_id FROM threads WHERE id = ?1",
                [sid],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .unwrap();
        assert_eq!(t_sec.as_deref(), Some("sec-destruction"));
        assert!(
            t_proj.is_some(),
            "Codex project_id must be auto-registered for workspace"
        );
    }

    // ── 4. Project to Claude Code and verify chronological thinking + tool_use + tool_result + Markdown ──
    let cc_path = home.join(format!(".claude/projects/-demo/{sid}.jsonl"));
    store
        .project_to_claude_code(sid, sid, &cc_path, &ws_str, now_ms + 12_000)
        .unwrap();
    let cc_raw = fs::read_to_string(&cc_path).unwrap();
    let cc_recs: Vec<Value> = cc_raw
        .lines()
        .filter(|l| !l.trim().is_empty())
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    // Expect chronological order: user -> assistant(thinking+text+3 tool_use) -> user(3 tool_result) -> assistant(thinking+final_md) -> custom-title
    assert_eq!(cc_recs[0]["type"], "user");
    assert_eq!(cc_recs[1]["type"], "assistant");
    assert_eq!(cc_recs[1]["message"]["stop_reason"], "tool_use");
    let b1 = cc_recs[1]["message"]["content"].as_array().unwrap();
    assert!(b1.iter().any(|b| b["type"] == "thinking"));
    assert_eq!(b1.iter().filter(|b| b["type"] == "tool_use").count(), 3);
    assert_eq!(cc_recs[2]["type"], "user");
    let b2 = cc_recs[2]["message"]["content"].as_array().unwrap();
    assert_eq!(b2.iter().filter(|b| b["type"] == "tool_result").count(), 3);
    assert_eq!(b2[1]["is_error"], true);
    assert_eq!(cc_recs[3]["type"], "assistant");
    let b3 = cc_recs[3]["message"]["content"].as_array().unwrap();
    assert!(b3
        .iter()
        .any(|b| b["type"] == "text" && b["text"] == final_md));

    // ── 5. Reverse check: Codex reasoning + custom_tool_call + web_search_call -> Canonical -> Antigravity ──
    let sid_rev = "01a9f002-2222-7000-8000-000000000002";
    let cx_src = codex_home.join(format!(
        "sessions/2026/12/07/rollout-2026-12-07T09-00-00-{sid_rev}.jsonl"
    ));
    let cx_lines = [
        json!({"timestamp":"2026-12-07T09:00:00Z","type":"session_meta","payload":{"id":sid_rev,"cwd":ws_str,"title":"Codex Rich Source"}}).to_string(),
        json!({"timestamp":"2026-12-07T09:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Patch file and search docs"}]}}).to_string(),
        json!({"timestamp":"2026-12-07T09:00:02Z","type":"response_item","payload":{"type":"reasoning","summary":[{"type":"summary_text","text":"Checking patch target first"}]}}).to_string(),
        json!({"timestamp":"2026-12-07T09:00:03Z","type":"response_item","payload":{"type":"custom_tool_call","call_id":"ct_1","name":"apply_patch","input":"*** Begin Patch\n*** End Patch"}}).to_string(),
        json!({"timestamp":"2026-12-07T09:00:04Z","type":"response_item","payload":{"type":"custom_tool_call_output","call_id":"ct_1","output":"Success. Updated 1 file."}}).to_string(),
        json!({"timestamp":"2026-12-07T09:00:05Z","type":"response_item","payload":{"type":"web_search_call","id":"ws_1","action":{"query":"rust rusqlite wal"}}}).to_string(),
        json!({"timestamp":"2026-12-07T09:00:06Z","type":"response_item","payload":{"type":"message","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"Done patching!"}]}}).to_string(),
    ];
    fs::write(&cx_src, cx_lines.join("\n") + "\n").unwrap();
    store
        .ingest_jsonl_delta(
            sid_rev,
            "codex",
            sid_rev,
            &cx_src,
            None,
            now_ms + 20_000,
            &probe,
        )
        .unwrap();
    let rev_events = store.list_session(sid_rev).unwrap();
    assert!(rev_events
        .iter()
        .any(|e| e.payload.get("role").and_then(Value::as_str) == Some("thinking")));
    assert!(rev_events
        .iter()
        .any(|e| e.payload.get("tool_name").and_then(Value::as_str) == Some("apply_patch")));
    assert!(rev_events
        .iter()
        .any(|e| e.payload.get("tool_name").and_then(Value::as_str) == Some("web_search")));
    assert!(rev_events
        .iter()
        .any(
            |e| e.payload.get("role").and_then(Value::as_str) == Some("tool_result")
                && e.payload.get("text").and_then(Value::as_str)
                    == Some("Success. Updated 1 file.")
        ));

    // ── 6. T3 Code `orchestration_v2_projection_turn_items` read-only ingest ──
    let t3_db = home.join(".t3/userdata/statev2.sqlite");
    fs::create_dir_all(t3_db.parent().unwrap()).unwrap();
    let t3_tid = "01a9f003-3333-7000-8000-000000000003";
    {
        let tc = Connection::open(&t3_db).unwrap();
        tc.execute_batch(
            "CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT);
             CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, created_at TEXT, deleted_at TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, role TEXT, streaming INTEGER, created_at TEXT, payload_json TEXT);
             CREATE TABLE orchestration_v2_projection_turn_items (turn_item_id TEXT PRIMARY KEY, thread_id TEXT, ordinal INTEGER, \"type\" TEXT, status TEXT, updated_at TEXT, payload_json TEXT);",
        ).unwrap();
        tc.execute(
            "INSERT INTO projection_projects VALUES ('p1', 'demo-repo', ?1)",
            [&ws_str],
        )
        .unwrap();
        tc.execute("INSERT INTO orchestration_v2_projection_threads VALUES (?1, 'p1', 'T3 Rich Thread', '2026-12-07T09:10:00Z', NULL, '{\"tags\":[\"Sprint-1\"]}')", [t3_tid]).unwrap();
        tc.execute("INSERT INTO orchestration_v2_projection_turn_items VALUES ('ti1', ?1, 1, 'user_message', 'completed', '2026-12-07T09:10:01Z', '{\"text\":\"Check build\"}')", [t3_tid]).unwrap();
        tc.execute("INSERT INTO orchestration_v2_projection_turn_items VALUES ('ti2', ?1, 2, 'reasoning', 'completed', '2026-12-07T09:10:02Z', '{\"text\":\"Inspecting Cargo.toml\"}')", [t3_tid]).unwrap();
        tc.execute("INSERT INTO orchestration_v2_projection_turn_items VALUES ('ti3', ?1, 3, 'command_execution', 'completed', '2026-12-07T09:10:03Z', '{\"title\":\"Build\",\"input\":\"cargo check\",\"output\":\"Finished dev\",\"exitCode\":0}')", [t3_tid]).unwrap();
        tc.execute("INSERT INTO orchestration_v2_projection_turn_items VALUES ('ti4', ?1, 4, 'assistant_message', 'completed', '2026-12-07T09:10:04Z', '{\"text\":\"Build is green!\"}')", [t3_tid]).unwrap();
    }
    store
        .ingest_t3code_thread(t3_tid, t3_tid, &t3_db, None, now_ms + 30_000, &probe)
        .unwrap();
    let t3_evs = store.list_session(t3_tid).unwrap();
    assert!(t3_evs
        .iter()
        .any(|e| e.payload.get("role").and_then(Value::as_str) == Some("thinking")));
    assert!(t3_evs
        .iter()
        .any(|e| e.payload.get("tool_name").and_then(Value::as_str) == Some("run_command")));
    assert!(t3_evs
        .iter()
        .any(
            |e| e.payload.get("role").and_then(Value::as_str) == Some("tool_result")
                && e.payload.get("text").and_then(Value::as_str) == Some("Finished dev")
        ));
    assert!(t3_evs
        .iter()
        .any(
            |e| e.payload.get("role").and_then(Value::as_str) == Some("assistant")
                && e.payload.get("text").and_then(Value::as_str) == Some("Build is green!")
        ));
}
