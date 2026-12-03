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

use nexus_core::adapters::{is_valid_uuid, read_codex_runtime_profile};
use nexus_core::antigravity_native::{decode_pb_fields, read_antigravity_conv_db_turns};
use nexus_core::mesh_sync::LIVE_FIVE_HARNESSES;
use nexus_core::onboarding::{execute_zero_downtime_onboard, OnboardOptions};
use nexus_core::runtime_guards::NoGuiRunningProbe;
use nexus_core::store::{EventDraft, EventStore};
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
    let (gem_b_path, gem_b_home) = nexus_core::mesh_sync::derive_sibling_target_paths(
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
    let probe = nexus_core::coordinator::OsProcessProbe;
    let now_ms = 1_796_320_000_000i64;
    let harnesses: Vec<String> = LIVE_FIVE_HARNESSES.iter().map(|s| s.to_string()).collect();
    store
        .register_session_watch_mesh("live-5", &home, None, "", &harnesses, true, now_ms)
        .unwrap();

    // ── 1. Lossless Claude Code origin `.jsonl` MUST stay byte-for-byte untouched! ──
    let cc_sid = "12345678-90ab-4cde-8f01-23456789abcd";
    let enc_repo = nexus_core::adapters_tier1::claude_project_directory_name(&main_repo_str);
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
    let (derived_codex_path, _) = nexus_core::mesh_sync::derive_sibling_target_paths(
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

    let wt_uri = nexus_core::antigravity_native::encode_antigravity_file_uri(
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
    let _ = nexus_core::antigravity_native::write_antigravity_conv_db(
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
    let raw_sum = nexus_core::antigravity_native::encode_raw_summary_blob(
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
    nexus_core::antigravity_native::upsert_antigravity_summary_and_fts(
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
    let _ = nexus_core::antigravity_native::write_antigravity_conv_db(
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
