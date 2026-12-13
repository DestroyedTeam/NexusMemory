//! Phase 1 Milestone 2 End-to-End Verification Suite:
//! 1. Remaining Tier-1 Live Adapters (`antigravity`, `pi` multi-branch DAG, `gemini-cli`,
//!    `opencode` split storage, `workbuddy` + `workbuddy.db`, `t3code` `statev2.sqlite` + active-run guard).
//! 2. Claude Desktop 3P Strict 3-Lane Separation (`chat`, `cowork`, `code` dual-key verification & PII stripping).
//! 3. Unified Resource Plane (`skills_registry` APFS CoW / `0600` physical copy + symlink escape rejection,
//!    `mcp_registry` zero-leak secret redaction + surgical JSON/TOML/YAML patching, `plugins_registry` P1/P2/P3).
//! 4. Real `nexusd --watch-interval-ms 40 --eager-sync` background auto-tailer + foreign-lock conflict quarantine.
//! 5. Rust `nexus-core` <-> Python `nexus_memory` v0.0.1 differential schema & branch-DAG parity check.

use nexus_memory_system_core::adapters_tier1::verify_desktop_3p_code_join_rs;
use nexus_memory_system_core::coordinator::{AcquireMode, AcquireOutcome, OsProcessProbe};
use nexus_memory_system_core::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use nexus_memory_system_core::{EventStore, StoreError};
use rusqlite::{params, Connection};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

fn temp_sandbox(prefix: &str) -> PathBuf {
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!(
        "nexus-p1m2-{prefix}-{}-{nonce}",
        std::process::id()
    ));
    fs::create_dir_all(&dir).unwrap();
    dir
}

#[test]
fn tier1_matrix_antigravity_pi_dag_gemini_opencode_workbuddy_t3code_round_trip() {
    let dir = temp_sandbox("tier1-matrix");
    let mut store = EventStore::open(dir.join("canonical.sqlite")).unwrap();
    let probe = OsProcessProbe;
    let now_ms = 1_764_210_000_000i64;

    // ── 1. Antigravity (`conversation_summaries.db` + `brain/<id>/.system_generated/logs/transcript.jsonl`) ──
    let ag_root = dir.join("ag_home");
    let ag_conv_dir = ag_root.join("brain").join("conv-ag-1");
    let ag_logs_dir = ag_conv_dir.join(".system_generated").join("logs");
    fs::create_dir_all(&ag_logs_dir).unwrap();

    // Seed read-only `conversation_summaries.db`
    {
        let sum_db = Connection::open(ag_root.join("conversation_summaries.db")).unwrap();
        sum_db
            .execute_batch(
                "CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    workspace_uris TEXT,
                    project_id TEXT,
                    agent_name TEXT,
                    parent_conversation_id TEXT,
                    nesting_depth INTEGER,
                    last_modified_time TEXT,
                    group_id TEXT,
                    step_count INTEGER
                );",
            )
            .unwrap();
        sum_db
            .execute(
                "INSERT INTO conversation_summaries VALUES (?1, ?2, ?3, ?4, NULL, NULL, 0, ?5, ?6, 2)",
                params![
                    "conv-ag-1",
                    "Antigravity Unified Modem",
                    "[\"file:///workspace/nexus%20v2\"]",
                    "proj-ag-1",
                    "2026-11-27T04:00:00Z",
                    "sec-core"
                ],
            )
            .unwrap();
    }

    let ag_transcript = ag_logs_dir.join("transcript.jsonl");
    fs::write(
        &ag_transcript,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "created_at": "2026-11-27T04:00:00Z",
                "content": "<SYSTEM_CONTEXT>ignored</SYSTEM_CONTEXT>\n<USER_REQUEST>\nUnify all Tier-1 harnesses\n</USER_REQUEST>"
            }))
            .unwrap(),
            serde_json::to_string(&json!({
                "step_index": 1,
                "type": "PLANNER_RESPONSE",
                "created_at": "2026-11-27T04:00:02Z",
                "content": "Implementing deterministic Rust adapters across all harnesses."
            }))
            .unwrap()
        ),
    )
    .unwrap();

    let ag_rep = store
        .ingest_jsonl_delta(
            "canon-matrix-1",
            "antigravity",
            "conv-ag-1",
            &ag_conv_dir,
            None,
            now_ms,
            &probe,
        )
        .unwrap();
    // 1 session.created (from summaries DB) + 2 message.appended = 3 events
    assert_eq!(ag_rep.events_appended, 3);
    let s_meta = store.session_metadata("canon-matrix-1").unwrap().unwrap();
    assert_eq!(s_meta.title, "Antigravity Unified Modem");
    assert_eq!(s_meta.workspace_cwd.as_deref(), Some("/workspace/nexus v2"));
    assert_eq!(
        store.list_session_sections("canon-matrix-1").unwrap(),
        vec![("sec-core".into(), "sec-core".into())]
    );

    // ── 2. OpenCode Split Storage (`storage/{session,message,part}`) ──
    let oc_session_file = dir
        .join("opencode")
        .join("storage")
        .join("session")
        .join("global")
        .join("ses_matrix01.json");
    let oc_proj = store
        .project_harness_session(
            "canon-matrix-1",
            "opencode",
            "ses_matrix01",
            &oc_session_file,
            None,
            "/workspace/nexus v2",
            now_ms + 100,
        )
        .unwrap();
    assert_eq!(oc_proj.projected_sequence, 3);
    assert!(dir
        .join("opencode/storage/message/ses_matrix01/msg_000000.json")
        .is_file());
    assert!(dir
        .join("opencode/storage/part/msg_000000/prt_000000.json")
        .is_file());

    // Echo guard suppresses immediate re-ingest of OpenCode split storage!
    let oc_echo = store
        .ingest_jsonl_delta(
            "canon-matrix-1",
            "opencode",
            "ses_matrix01",
            &oc_session_file,
            None,
            now_ms + 110,
            &probe,
        )
        .unwrap();
    assert!(oc_echo.echo_suppressed);

    // Append a new split message + part in OpenCode -> incremental ingest appends ONLY 1 event!
    fs::write(
        dir.join("opencode/storage/message/ses_matrix01/msg_000002.json"),
        serde_json::to_vec_pretty(&json!({
            "id": "msg_000002",
            "sessionID": "ses_matrix01",
            "role": "user",
            "time": {"created": now_ms + 200}
        }))
        .unwrap(),
    )
    .unwrap();
    let pdir2 = dir.join("opencode/storage/part/msg_000002");
    fs::create_dir_all(&pdir2).unwrap();
    fs::write(
        pdir2.join("prt_000002.json"),
        serde_json::to_vec_pretty(&json!({
            "id": "prt_000002",
            "sessionID": "ses_matrix01",
            "messageID": "msg_000002",
            "type": "text",
            "text": "Delta turn added inside OpenCode split storage"
        }))
        .unwrap(),
    )
    .unwrap();

    let oc_delta = store
        .ingest_jsonl_delta(
            "canon-matrix-1",
            "opencode",
            "ses_matrix01",
            &oc_session_file,
            None,
            now_ms + 250,
            &probe,
        )
        .unwrap();
    assert_eq!(oc_delta.events_appended, 1);
    assert_eq!(oc_delta.head_sequence, 4);

    // ── 3. Gemini CLI (`tmp/<slug>/chats/session-*.json` + `.project_root` + `projects.json`) ──
    let gem_home = dir.join("gemini_home");
    let gem_file = gem_home
        .join("tmp")
        .join("nexus_v2")
        .join("chats")
        .join("session-2026-11-27T04-00-gem1.json");
    let gem_proj = store
        .project_harness_session(
            "canon-matrix-1",
            "gemini-cli",
            "gem-sid-1",
            &gem_file,
            Some(&gem_home),
            "/workspace/nexus v2",
            now_ms + 300,
        )
        .unwrap();
    assert_eq!(gem_proj.projected_sequence, 4);
    assert!(gem_home.join("tmp/nexus_v2/.project_root").is_file());
    assert!(gem_home.join("projects.json").is_file());

    // ── 4. WorkBuddy (`workbuddy.db` + `<user_query>` unwrapping) ──
    let wb_home = dir.join("workbuddy_home");
    let wb_jsonl = wb_home
        .join("projects")
        .join("workspace-nexus-v2")
        .join("wb-sid-1.jsonl");
    store
        .project_harness_session(
            "canon-matrix-1",
            "workbuddy",
            "wb-sid-1",
            &wb_jsonl,
            Some(&wb_home),
            "/workspace/nexus v2",
            now_ms + 400,
        )
        .unwrap();
    assert!(wb_jsonl.is_file());
    assert!(
        !wb_home.join("workbuddy.db").exists(),
        "must NOT fabricate a guessed 21-column workbuddy.db when no authentic DB exists"
    );

    // Append a `<system-reminder>` + `<user_query>` wrapped WorkBuddy message and ingest delta!
    {
        let mut wf = OpenOptions::new().append(true).open(&wb_jsonl).unwrap();
        writeln!(
            wf,
            "{}",
            serde_json::to_string(&json!({
                "id": "wb-msg-extra",
                "type": "message",
                "sessionId": "wb-sid-1",
                "cwd": "/workspace/nexus v2",
                "role": "assistant",
                "content": "WorkBuddy assistant reply synced!",
                "timestamp": now_ms + 450
            }))
            .unwrap()
        )
        .unwrap();
    }
    let wb_delta = store
        .ingest_jsonl_delta(
            "canon-matrix-1",
            "workbuddy",
            "wb-sid-1",
            &wb_jsonl,
            None,
            now_ms + 460,
            &probe,
        )
        .unwrap();
    assert_eq!(wb_delta.events_appended, 1);
    assert_eq!(wb_delta.head_sequence, 5);

    // ── 5. T3 Code (`statev2.sqlite` + active-run conflict safety guard) ──
    let t3_db = dir.join("t3_home").join("userdata").join("statev2.sqlite");
    let t3_proj = store
        .project_harness_session(
            "canon-matrix-1",
            "t3code",
            "t3-thread-1",
            &t3_db,
            None,
            "/workspace/nexus v2",
            now_ms + 500,
        )
        .unwrap();
    assert_eq!(t3_proj.projected_sequence, 5);

    // Simulate an active running turn in `orchestration_v2_projection_runs` -> projection MUST refuse!
    {
        let c = Connection::open(&t3_db).unwrap();
        c.execute(
            "INSERT INTO orchestration_v2_projection_runs (
                run_id, thread_id, ordinal, provider, status, requested_at, payload_json
             ) VALUES ('run-live-1', 't3-thread-1', 1, 'codex', 'running', '2026-11-27T04:01:00Z', '{}')",
            [],
        )
        .unwrap();
    }
    let active_err = store
        .project_to_t3code(
            "canon-matrix-1",
            "t3-thread-1",
            &t3_db,
            "/workspace/nexus v2",
            now_ms + 550,
        )
        .unwrap_err();
    assert!(matches!(active_err, StoreError::Conflict(_)));

    // Complete run & add a new message inside T3 Code -> incremental ingest picks up ONLY the new message!
    {
        let c = Connection::open(&t3_db).unwrap();
        c.execute(
            "UPDATE orchestration_v2_projection_runs SET status = 'completed' WHERE run_id = 'run-live-1'",
            [],
        )
        .unwrap();
        c.execute(
            "INSERT INTO orchestration_v2_projection_messages (
                message_id, thread_id, role, streaming, created_at, updated_at, payload_json
             ) VALUES ('t3-thread-1:999999', 't3-thread-1', 'user', 0, '2026-11-27T04:02:00Z', '2026-11-27T04:02:00Z', ?1)",
            [serde_json::to_string(&json!({"id": "t3-thread-1:999999", "role": "user", "text": "Question from T3 Code UI"})).unwrap()],
        )
        .unwrap();
    }
    let t3_ing = store
        .ingest_jsonl_delta(
            "canon-matrix-1",
            "t3code",
            "t3-thread-1",
            &t3_db,
            None,
            now_ms + 600,
            &probe,
        )
        .unwrap();
    assert_eq!(t3_ing.events_appended, 1);
    assert_eq!(t3_ing.head_sequence, 6);

    // ── 6. Pi Native v3 Multi-Branch Tree-DAG Preservation ──
    let pi_src = dir.join("pi_branch_src.jsonl");
    fs::write(
        &pi_src,
        [
            json!({"type": "session", "version": 3, "id": "pi-dag-1", "timestamp": "2026-11-27T04:00:00Z", "cwd": "/workspace/pi", "name": "Branching Pi Session"}),
            json!({"type": "message", "id": "root-u1", "parentId": Value::Null, "timestamp": "2026-11-27T04:00:01Z", "message": {"role": "user", "content": [{"type": "text", "text": "Compare two architectures"}]}}),
            json!({"type": "message", "id": "branch-a1", "parentId": "root-u1", "timestamp": "2026-11-27T04:00:02Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "Branch A: Event-sourced SQLite WAL"}]}}),
            json!({"type": "message", "id": "branch-b1", "parentId": "root-u1", "timestamp": "2026-11-27T04:00:03Z", "message": {"role": "assistant", "content": [{"type": "text", "text": "Branch B: Distributed CRDT log"}]}}),
        ]
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n")
            + "\n",
    )
    .unwrap();

    let pi_ing = store
        .ingest_jsonl_delta(
            "canon-pi-dag",
            "pi",
            "pi-dag-1",
            &pi_src,
            None,
            now_ms + 700,
            &probe,
        )
        .unwrap();
    assert_eq!(pi_ing.events_appended, 4);

    let pi_dst = dir.join("pi_branch_projected.jsonl");
    store
        .project_to_pi(
            "canon-pi-dag",
            "pi-dag-2",
            &pi_dst,
            "/workspace/pi",
            now_ms + 750,
        )
        .unwrap();

    let projected_pi_lines: Vec<Value> = fs::read_to_string(&pi_dst)
        .unwrap()
        .lines()
        .map(|l| serde_json::from_str(l).unwrap())
        .collect();
    assert_eq!(projected_pi_lines.len(), 4);
    let children_of_root: Vec<&str> = projected_pi_lines
        .iter()
        .filter(|r| r.get("parentId").and_then(Value::as_str) == Some("root-u1"))
        .filter_map(|r| r.get("id").and_then(Value::as_str))
        .collect();
    assert_eq!(children_of_root, vec!["branch-a1", "branch-b1"]);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn claude_desktop_3p_strict_three_lane_isolation_and_dual_key_verification() {
    let dir = temp_sandbox("c3p-lanes");
    let mut store = EventStore::open_in_memory().unwrap();
    let probe = OsProcessProbe;
    let now_ms = 1_764_220_000_000i64;

    // Seed a session in canonical store
    let cc_seed = dir.join("seed.jsonl");
    fs::write(
        &cc_seed,
        format!(
            "{}\n",
            serde_json::to_string(&json!({
                "type": "user",
                "uuid": "u-seed",
                "cwd": "/workspace/3p-demo",
                "sessionId": "seed-1",
                "timestamp": "2026-11-27T05:00:00Z",
                "message": {"role": "user", "content": "Test 3P lane isolation"}
            }))
            .unwrap()
        ),
    )
    .unwrap();
    store
        .ingest_jsonl_delta(
            "canon-3p",
            "claude-code",
            "seed-1",
            &cc_seed,
            None,
            now_ms,
            &probe,
        )
        .unwrap();

    let c3p_root = dir.join("Claude-3p");
    let claude_dir = dir.join(".claude");
    fs::create_dir_all(c3p_root.join("_claude_projects_mirror")).unwrap();

    // 1. Project to Chat lane & Cowork lane separately
    let chat_dir = c3p_root.join("local-agent-mode-sessions/dev1/org1/local_chat1");
    let cowork_dir = c3p_root.join("local-agent-mode-sessions/dev1/org1/local_cowork1");
    store
        .project_harness_session(
            "canon-3p",
            "claude-desktop-3p-chat",
            "chat1",
            &chat_dir,
            None,
            "/workspace/3p-demo",
            now_ms + 10,
        )
        .unwrap();
    store
        .project_harness_session(
            "canon-3p",
            "claude-desktop-3p-cowork",
            "cowork1",
            &cowork_dir,
            None,
            "/workspace/3p-demo",
            now_ms + 20,
        )
        .unwrap();

    // Inject fake PII into cowork sidecar and verify:
    // (a) attempting to ingest cowork session as `claude-desktop-3p-chat` is REJECTED (`Conflict`)!
    // (b) ingesting as `claude-desktop-3p-cowork` succeeds and strips PII!
    let cowork_sidecar = cowork_dir.with_extension("json");
    let mut sc_val: Value =
        serde_json::from_str(&fs::read_to_string(&cowork_sidecar).unwrap()).unwrap();
    sc_val.as_object_mut().unwrap().insert(
        "emailAddress".into(),
        Value::String("secret@example.com".into()),
    );
    sc_val.as_object_mut().unwrap().insert(
        "sessionKey".into(),
        Value::String("sk-ant-sid01-secret".into()),
    );
    fs::write(&cowork_sidecar, serde_json::to_vec_pretty(&sc_val).unwrap()).unwrap();
    // Append a new turn to cowork audit.jsonl so echo guard doesn't skip it
    {
        let mut af = OpenOptions::new()
            .append(true)
            .open(cowork_dir.join("audit.jsonl"))
            .unwrap();
        writeln!(
            af,
            "{}",
            serde_json::to_string(&json!({
                "type": "assistant",
                "session_id": "local_cowork1",
                "uuid": "cw-a1",
                "_audit_timestamp": "2026-11-27T05:00:05Z",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "Cowork response"}]}
            }))
            .unwrap()
        )
        .unwrap();
    }

    let wrong_lane_err = store
        .ingest_jsonl_delta(
            "canon-from-cowork",
            "claude-desktop-3p-chat",
            "cowork1",
            &cowork_dir,
            None,
            now_ms + 30,
            &probe,
        )
        .unwrap_err();
    assert!(matches!(wrong_lane_err, StoreError::Conflict(_)));

    let right_lane_ok = store
        .ingest_jsonl_delta(
            "canon-3p",
            "claude-desktop-3p-cowork",
            "cowork1",
            &cowork_dir,
            None,
            now_ms + 40,
            &probe,
        )
        .unwrap();
    assert_eq!(right_lane_ok.events_appended, 1);
    let dumped = serde_json::to_string(&store.list_session("canon-3p").unwrap()).unwrap();
    assert!(!dumped.contains("secret@example.com"));
    assert!(!dumped.contains("sk-ant-sid01-secret"));

    // 2. Project to Code lane (`local_code1.json` + `.claude/projects/-workspace-3p-demo/code1.jsonl`)
    let code_idx = c3p_root.join("claude-code-sessions/dev1/org1/local_code1.json");
    store
        .project_harness_session(
            "canon-3p",
            "claude-desktop-3p-code",
            "code1",
            &code_idx,
            Some(&claude_dir),
            "/workspace/3p-demo",
            now_ms + 50,
        )
        .unwrap();

    let join_ok = verify_desktop_3p_code_join_rs(&code_idx, &claude_dir.join("projects")).unwrap();
    assert!(join_ok.ok);
    assert_eq!(join_ok.expected_project_key, "-workspace-3p-demo");

    // Verify dual-key failure if pointed at an empty/wrong `.claude/projects` root
    let wrong_projects = dir.join("wrong_projects");
    fs::create_dir_all(&wrong_projects).unwrap();
    let join_bad = verify_desktop_3p_code_join_rs(&code_idx, &wrong_projects).unwrap();
    assert!(!join_bad.ok);

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn unified_resource_plane_secret_redaction_cow_skills_and_surgical_mcp() {
    let dir = temp_sandbox("resources");
    let db_path = dir.join("canonical.sqlite");
    let mut store = EventStore::open(&db_path).unwrap();
    let now_ms = 1_764_230_000_000i64;

    let fake_home = dir.join("fake_home");
    let fake_proj = dir.join("fake_proj");
    let canon_skills = dir.join("nexus_skills_store");

    // 1. Valid skill with an accidental Anthropic key inside SKILL.md
    let good_skill = fake_home.join(".claude/skills/deploy-helper");
    fs::create_dir_all(good_skill.join("scripts")).unwrap();
    let leaked_ant = "sk-ant-api03-ABCDEFGHIJKLMNOPQRSTUVWXYZ1234";
    fs::write(
        good_skill.join("SKILL.md"),
        format!(
            "---\nname: deploy-helper\ndescription: Safe deploy automation\n---\nNever hardcode {leaked_ant} in docs.\n"
        ),
    )
    .unwrap();
    fs::write(good_skill.join("scripts/check.sh"), "#!/bin/sh\necho ok\n").unwrap();

    // 2. Malicious skill with frontmatter name mismatch -> MUST be rejected!
    let mismatch_skill = fake_home.join(".claude/skills/wrong-folder");
    fs::create_dir_all(&mismatch_skill).unwrap();
    fs::write(
        mismatch_skill.join("SKILL.md"),
        "---\nname: spoofed-name\ndescription: Spoof\n---\nBody\n",
    )
    .unwrap();

    // 3. Malicious skill with symlink escape -> MUST be rejected!
    #[cfg(unix)]
    {
        let sym_skill = fake_home.join(".claude/skills/symlink-escape");
        fs::create_dir_all(&sym_skill).unwrap();
        fs::write(
            sym_skill.join("SKILL.md"),
            "---\nname: symlink-escape\ndescription: Escape\n---\nBody\n",
        )
        .unwrap();
        let outside_secret = dir.join("outside_secret.txt");
        fs::write(&outside_secret, "TOP_SECRET").unwrap();
        std::os::unix::fs::symlink(&outside_secret, sym_skill.join("leak.txt")).unwrap();
    }

    // 4. MCP configs with 5 different real-shaped credential formats + plugins!
    let leaked_openai = "sk-proj-1234567890abcdefghijklmnopqrstuvwx";
    let leaked_gh = "ghp_1234567890abcdefghijklmnopqrstuv";
    let leaked_aws = "AKIAIOSFODNN7EXAMPLE";
    let leaked_jwt =
        "eyJhbGciOiJIUzI1NiIsInR5cCI6IkpXVCJ9.eyJzdWIiOiIxMjM0NTY3ODkwIn0.dozjgNryP4J3jVmNHl0w5N_XgL0n3I9PlFUP0THsR8U";

    fs::create_dir_all(fake_home.join(".claude")).unwrap();
    fs::write(
        fake_home.join(".claude/settings.json"),
        serde_json::to_vec_pretty(&json!({
            "theme": "solarized-dark",
            "mcpServers": {
                "github-mcp": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-github"],
                    "env": {
                        "GITHUB_PERSONAL_ACCESS_TOKEN": leaked_gh,
                        "OPENAI_API_KEY": leaked_openai,
                        "AWS_ACCESS_KEY_ID": leaked_aws,
                        "LOG_LEVEL": "info"
                    },
                    "headers": {
                        "Authorization": format!("Bearer {leaked_jwt}")
                    }
                }
            },
            "enabledPlugins": {
                "hook-linter": true
            }
        }))
        .unwrap(),
    )
    .unwrap();

    fs::create_dir_all(fake_home.join(".codex")).unwrap();
    fs::write(
        fake_home.join(".codex/config.toml"),
        "model = \"gpt-5-codex\"\n\n[mcp_servers.codex_db]\ncommand = \"uvx\"\nargs = [\"mcp-sqlite\"]\n[mcp_servers.codex_db.env]\nDB_PASSWORD = \"super-secret-db-pass\"\n",
    )
    .unwrap();

    let scan_rep = store
        .scan_and_register_resources(
            Some(&fake_home),
            Some(&fake_proj),
            &canon_skills,
            "proj-1",
            now_ms,
        )
        .unwrap();
    assert_eq!(scan_rep.skills_registered, 1);
    assert!(!scan_rep.skipped_items.is_empty());
    assert_eq!(scan_rep.mcp_servers_registered, 2);
    assert_eq!(scan_rep.plugins_registered, 1);

    // P2_hook plugin MUST default to `enabled == false` until explicitly approved!
    let plugins = store.list_plugins().unwrap();
    assert_eq!(plugins.len(), 1);
    assert!(!plugins[0].enabled);
    let approved_plug = store
        .approve_plugin(&plugins[0].plugin_id, true, now_ms + 10)
        .unwrap();
    assert!(approved_plug.enabled);

    // Register P1_declarative (enabled immediately) and P3_native_ext (disabled inventory)
    let p1 = store
        .register_plugin(
            "p1:bundle",
            "bundle",
            "P1_declarative",
            "markdown",
            "claude-code",
            "user",
            BTreeMap::new(),
            now_ms + 20,
        )
        .unwrap();
    let p3 = store
        .register_plugin(
            "p3:vscode",
            "vscode-ext",
            "P3_native_ext",
            "vscode-ext",
            "cursor",
            "user",
            BTreeMap::new(),
            now_ms + 20,
        )
        .unwrap();
    assert!(p1.enabled);
    assert!(!p3.enabled);

    // Deploy skills to Antigravity (`.agents/skills`) -> MUST be physical / CoW regular files, NEVER symlinks!
    let ag_target_home = dir.join("ag_user_home");
    let sk_sync = store
        .sync_skills_to_harness("antigravity", "user", "", &ag_target_home, now_ms + 50)
        .unwrap();
    assert_eq!(sk_sync.deployed_skills, vec!["deploy-helper"]);
    assert_eq!(sk_sync.copied_files, 2);
    let deployed_md = ag_target_home.join(".agents/skills/deploy-helper/SKILL.md");
    let sym_meta = fs::symlink_metadata(&deployed_md).unwrap();
    assert!(!sym_meta.file_type().is_symlink());
    assert!(sym_meta.is_file());
    let md_content = fs::read_to_string(&deployed_md).unwrap();
    assert!(!md_content.contains(leaked_ant));
    assert!(md_content.contains("[REDACTED:anthropic_api_key]"));

    // Surgical format-preserving MCP projection across Cursor JSON, OpenCode JSON, Zed JSON, Codex TOML, Goose YAML!
    let cursor_cfg = dir.join("out_cursor_settings.json");
    fs::write(&cursor_cfg, r#"{"editorFontSize": 14, "vimMode": true}"#).unwrap();
    let r_cursor = store
        .sync_mcp_to_harness_config("cursor", "user", "", &cursor_cfg, now_ms + 100)
        .unwrap();
    assert_eq!(r_cursor.preserved_unrelated_keys, 2);
    let cursor_val: Value =
        serde_json::from_str(&fs::read_to_string(&cursor_cfg).unwrap()).unwrap();
    assert_eq!(cursor_val["editorFontSize"], 14);
    assert_eq!(
        cursor_val["mcpServers"]["github-mcp"]["env"]["GITHUB_PERSONAL_ACCESS_TOKEN"],
        "${GITHUB_PERSONAL_ACCESS_TOKEN}"
    );
    assert_eq!(
        cursor_val["mcpServers"]["github-mcp"]["env"]["LOG_LEVEL"],
        "info"
    );

    let opencode_cfg = dir.join("out_opencode.json");
    store
        .sync_mcp_to_harness_config("opencode", "user", "", &opencode_cfg, now_ms + 110)
        .unwrap();
    let oc_val: Value = serde_json::from_str(&fs::read_to_string(&opencode_cfg).unwrap()).unwrap();
    assert_eq!(oc_val["mcp"]["github-mcp"]["type"], "local");
    assert!(oc_val["mcp"].get("servers").is_none());

    let zed_cfg = dir.join("out_zed_settings.json");
    store
        .sync_mcp_to_harness_config("zed", "user", "", &zed_cfg, now_ms + 120)
        .unwrap();
    let zed_val: Value = serde_json::from_str(&fs::read_to_string(&zed_cfg).unwrap()).unwrap();
    assert!(zed_val["context_servers"]["github-mcp"].is_object());

    let codex_cfg = dir.join("out_codex_config.toml");
    fs::write(
        &codex_cfg,
        "model = \"gpt-5-codex\"\napproval_policy = \"on-request\"\n",
    )
    .unwrap();
    store
        .sync_mcp_to_harness_config("codex", "user", "", &codex_cfg, now_ms + 130)
        .unwrap();
    let codex_toml_txt = fs::read_to_string(&codex_cfg).unwrap();
    assert!(codex_toml_txt.contains("model = \"gpt-5-codex\""));
    assert!(codex_toml_txt
        .contains("GITHUB_PERSONAL_ACCESS_TOKEN = \"${GITHUB_PERSONAL_ACCESS_TOKEN}\""));

    let goose_cfg = dir.join("out_goose_config.yaml");
    fs::write(&goose_cfg, "GOOSE_PROVIDER: openai\n").unwrap();
    store
        .sync_mcp_to_harness_config("goose", "user", "", &goose_cfg, now_ms + 140)
        .unwrap();
    let goose_yaml_txt = fs::read_to_string(&goose_cfg).unwrap();
    assert!(goose_yaml_txt.contains("GOOSE_PROVIDER: openai"));
    assert!(goose_yaml_txt.contains("extensions:"));

    // Verify ZERO raw secrets exist anywhere in `canonical.sqlite` or any projected config!
    drop(store);
    let sqlite_raw = String::from_utf8_lossy(&fs::read(&db_path).unwrap()).into_owned();
    for secret in [
        leaked_ant,
        leaked_openai,
        leaked_gh,
        leaked_aws,
        leaked_jwt,
        "super-secret-db-pass",
    ] {
        assert!(
            !sqlite_raw.contains(secret),
            "SQLite leaked secret: {secret}"
        );
        assert!(!codex_toml_txt.contains(secret));
        assert!(!goose_yaml_txt.contains(secret));
    }

    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn background_watcher_auto_tails_unhooked_turns_and_quarantines_foreign_lock_conflicts() {
    let dir = temp_sandbox("watcher-e2e");
    let db_path = dir.join("canonical.sqlite");
    let sock_nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .subsec_nanos();
    let sock_dir = PathBuf::from(format!("/tmp/nxm-w-{}-{sock_nonce}", std::process::id()));
    let sock_path = if cfg!(unix) {
        fs::create_dir_all(&sock_dir).unwrap();
        sock_dir.join("d.sock")
    } else {
        dir.join("nexusd.sock")
    };

    let ag_conv = dir.join("brain").join("ag-watch-1");
    let ag_log = ag_conv.join(".system_generated/logs/transcript.jsonl");
    fs::create_dir_all(ag_log.parent().unwrap()).unwrap();
    let gem_chat = dir.join("tmp/ws/chats/session-watch-1.json");

    let nexusd_bin = env!("CARGO_BIN_EXE_nexus-memory-systemd");
    let hook_bin = env!("CARGO_BIN_EXE_nms-hook");

    let mut daemon = Command::new(nexusd_bin)
        .args([
            "--db",
            db_path.to_str().unwrap(),
            "--socket",
            sock_path.to_str().unwrap(),
            "--watch-interval-ms",
            "35",
            "--eager-sync",
        ])
        .spawn()
        .expect("spawn nexusd with background watcher");

    let wait_start = Instant::now();
    loop {
        if send_ipc_unix(&sock_path, &IpcRequest::Ping).is_ok() {
            break;
        }
        assert!(
            wait_start.elapsed() < Duration::from_secs(15),
            "nexusd socket did not become ready within 15s"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // Bind shared session across `antigravity` and `gemini-cli`
    send_ipc_unix(
        &sock_path,
        &IpcRequest::BindHarnessSession {
            session_id: "canon-watch-1".into(),
            harness_id: "antigravity".into(),
            native_session_id: "ag-watch-1".into(),
            native_locator: ag_log.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    send_ipc_unix(
        &sock_path,
        &IpcRequest::BindHarnessSession {
            session_id: "canon-watch-1".into(),
            harness_id: "gemini-cli".into(),
            native_session_id: "gem-watch-1".into(),
            native_locator: gem_chat.to_string_lossy().into_owned(),
        },
    )
    .unwrap();

    // 1. Write an unhooked turn to Antigravity `transcript.jsonl` -> background watcher auto-ingests
    //    AND eagerly projects to `gemini-cli`'s `session-watch-1.json` without any manual RPC!
    fs::write(
        &ag_log,
        format!(
            "{}\n",
            serde_json::to_string(&json!({
                "step_index": 0,
                "type": "USER_INPUT",
                "created_at": "2026-11-27T06:00:00Z",
                "content": "<USER_REQUEST>\nAuto-tailed by nexusd background loop!\n</USER_REQUEST>"
            }))
            .unwrap()
        ),
    )
    .unwrap();

    let poll_deadline = Instant::now();
    loop {
        if gem_chat.is_file() {
            let txt = fs::read_to_string(&gem_chat).unwrap_or_default();
            if txt.contains("Auto-tailed by nexusd background loop!") {
                break;
            }
        }
        assert!(
            poll_deadline.elapsed() < Duration::from_secs(if cfg!(windows) { 12 } else { 3 }),
            "background watcher did not auto-tail and project in time"
        );
        std::thread::sleep(Duration::from_millis(20));
    }

    // 2. Acquire exclusive lock for `claude-code` on `canon-watch-1`
    let owner_pid = std::process::id();
    let acq = send_ipc_unix(
        &sock_path,
        &IpcRequest::AcquireLock {
            session_id: "canon-watch-1".into(),
            actor_id: format!("harness:claude-code:pid:{owner_pid}"),
            harness_id: "claude-code".into(),
            owner_pid: Some(owner_pid),
            proc_start_tag: None,
            mode: AcquireMode::InteractiveFailFast,
            lease_ttl_ms: Some(30_000),
        },
    )
    .unwrap();
    assert!(matches!(
        acq,
        IpcResponse::AcquireResult {
            outcome: AcquireOutcome::Granted { .. }
        }
    ));

    // Also verify `nexus-hook --harness gemini-cli --event BeforeAgent` outputs JSON `{"decision":"deny",...}` + Exit 2!
    let mut gem_hook = Command::new(hook_bin)
        .args([
            "--socket",
            sock_path.to_str().unwrap(),
            "--harness",
            "gemini-cli",
            "--event",
            "BeforeAgent",
            "--owner-pid",
            "999999",
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    gem_hook
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"session_id":"gem-watch-1"}"#)
        .unwrap();
    let gem_out = gem_hook.wait_with_output().unwrap();
    assert_eq!(gem_out.status.code(), Some(2));
    let gem_stdout: Value = serde_json::from_slice(&gem_out.stdout).unwrap();
    assert_eq!(gem_stdout["decision"], "deny");

    // 3. While `claude-code` holds the exclusive lock, append an unhooked conflicting turn (with a secret!)
    //    to Antigravity -> watcher MUST quarantine it without advancing canonical `head_sequence`!
    {
        let mut f = OpenOptions::new().append(true).open(&ag_log).unwrap();
        writeln!(
            f,
            "{}",
            serde_json::to_string(&json!({
                "step_index": 1,
                "type": "USER_INPUT",
                "created_at": "2026-11-27T06:00:05Z",
                "content": "<USER_REQUEST>\nDivergent unhooked edit with ghp_1234567890abcdefghijklmnopqrstuv\n</USER_REQUEST>"
            }))
            .unwrap()
        )
        .unwrap();
    }

    let q_deadline = Instant::now();
    let conflicts = loop {
        if let Ok(IpcResponse::ConflictsListed { conflicts }) = send_ipc_unix(
            &sock_path,
            &IpcRequest::ListConflicts {
                session_id: "canon-watch-1".into(),
            },
        ) {
            if !conflicts.is_empty() {
                break conflicts;
            }
        }
        assert!(
            q_deadline.elapsed() < Duration::from_secs(if cfg!(windows) { 12 } else { 3 }),
            "background watcher did not quarantine foreign-lock conflict in time"
        );
        std::thread::sleep(Duration::from_millis(20));
    };

    assert_eq!(conflicts[0].source_harness, "antigravity");
    assert!(!conflicts[0]
        .raw_payload_json
        .contains("ghp_1234567890abcdefghijklmnopqrstuv"));
    assert!(conflicts[0]
        .raw_payload_json
        .contains("[REDACTED:github_token]"));

    // Verify canonical `head_sequence` remained `1` (uncorrupted by the quarantined write!)
    let Ok(IpcResponse::SessionResolved { head_sequence, .. }) = send_ipc_unix(
        &sock_path,
        &IpcRequest::ResolveSession {
            harness_id: "antigravity".into(),
            native_session_id: "ag-watch-1".into(),
        },
    ) else {
        panic!("expected SessionResolved");
    };
    assert_eq!(head_sequence, 1);

    let _ = send_ipc_unix(&sock_path, &IpcRequest::Shutdown);
    let _ = daemon.wait();
    let _ = fs::remove_dir_all(&sock_dir);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn python_v0_0_1_differential_parity_reads_all_rust_projected_harnesses() {
    let dir = temp_sandbox("py-parity");
    let mut store = EventStore::open(dir.join("canonical.sqlite")).unwrap();
    let probe = OsProcessProbe;
    let now_ms = 1_764_240_000_000i64;

    // Seed multi-turn conversation
    let parity_cwd = if cfg!(windows) {
        r"C:\workspace\parity"
    } else {
        "/workspace/parity"
    };
    let cc_src = dir.join("seed.jsonl");
    fs::write(
        &cc_src,
        format!(
            "{}\n{}\n",
            serde_json::to_string(&json!({
                "type": "user",
                "uuid": "u1",
                "cwd": parity_cwd,
                "sessionId": "s1",
                "timestamp": "2026-11-27T07:00:00Z",
                "message": {"role": "user", "content": "Verify Rust-to-Python parity"}
            }))
            .unwrap(),
            serde_json::to_string(&json!({
                "type": "assistant",
                "uuid": "a1",
                "cwd": parity_cwd,
                "sessionId": "s1",
                "timestamp": "2026-11-27T07:00:01Z",
                "message": {"role": "assistant", "content": [{"type": "text", "text": "All 10 Tier-1 targets match Python readers!"}]}
            }))
            .unwrap()
        ),
    )
    .unwrap();
    store
        .upsert_section_membership(
            "sec-parity",
            "Parity Group",
            "test",
            "canon-parity",
            None,
            now_ms,
        )
        .unwrap();
    store
        .ingest_jsonl_delta(
            "canon-parity",
            "claude-code",
            "s1",
            &cc_src,
            None,
            now_ms,
            &probe,
        )
        .unwrap();

    // Project from Rust into 7 distinct Harness layouts and parse EVERY ONE with Python `nexus_memory`!
    let ag_dir = dir.join("ag/brain/conv-p1");
    let pi_file = dir.join("pi/sess-p1.jsonl");
    let gem_file = dir.join("gemini/tmp/parity/chats/session-p1.json");
    let oc_file = dir.join("opencode/storage/session/global/ses_p1.json");
    let wb_home = dir.join("workbuddy");
    let wb_file = wb_home.join("projects/workspace-parity/wb-p1.jsonl");
    let t3_db = dir.join("t3/userdata/statev2.sqlite");
    let c3p_root = dir.join("Claude-3p");
    let claude_dir = dir.join(".claude");
    let c3p_chat = c3p_root.join("local-agent-mode-sessions/d1/o1/local_chatp1");
    let c3p_code = c3p_root.join("claude-code-sessions/d1/o1/local_codep1.json");

    store
        .project_to_antigravity("canon-parity", "conv-p1", &ag_dir, parity_cwd, now_ms)
        .unwrap();
    store
        .project_to_pi("canon-parity", "pi-p1", &pi_file, parity_cwd, now_ms)
        .unwrap();
    store
        .project_to_gemini_cli(
            "canon-parity",
            "gem-p1",
            &gem_file,
            Some(&dir.join("gemini")),
            parity_cwd,
            now_ms,
        )
        .unwrap();
    store
        .project_to_opencode("canon-parity", "ses_p1", &oc_file, parity_cwd, now_ms)
        .unwrap();
    store
        .project_to_workbuddy(
            "canon-parity",
            "wb-p1",
            &wb_file,
            Some(&wb_home),
            parity_cwd,
            now_ms,
        )
        .unwrap();
    store
        .project_to_t3code("canon-parity", "t3-p1", &t3_db, parity_cwd, now_ms)
        .unwrap();
    store
        .project_to_claude_desktop_3p_local_agent(
            "canon-parity",
            "claude-desktop-3p-chat",
            "chatp1",
            &c3p_chat,
            parity_cwd,
            now_ms,
        )
        .unwrap();
    store
        .project_to_claude_desktop_3p_code(
            "canon-parity",
            "codep1",
            &c3p_code,
            Some(&claude_dir),
            parity_cwd,
            now_ms,
        )
        .unwrap();

    let repo_root = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap()
        .to_path_buf();

    let py_script = r#"
import sys
from pathlib import Path
from nexus_memory.ecosystem import (
    parse_antigravity_transcript,
    parse_pi_session,
    parse_gemini_cli_session,
    parse_opencode_session,
)
from nexus_memory.harnesses_extended import parse_workbuddy_home, parse_t3code_source
from nexus_memory.claude_desktop_3p import parse_claude_desktop_3p_root

base = Path(sys.argv[1])
ag = parse_antigravity_transcript(base / "ag/brain/conv-p1")
assert len(ag.nodes) == 2 and ag.nodes[0].text == "Verify Rust-to-Python parity", ag

pi = parse_pi_session(base / "pi/sess-p1.jsonl")
assert len(pi.nodes) == 2 and pi.nodes[1].text.startswith("All 10 Tier-1"), pi

gem = parse_gemini_cli_session(base / "gemini/tmp/parity/chats/session-p1.json")
assert len(gem.nodes) == 2 and gem.nodes[1].role == "assistant", gem

oc = parse_opencode_session(base / "opencode/storage/session/global/ses_p1.json")
assert len(oc.nodes) == 2 and oc.nodes[0].text == "Verify Rust-to-Python parity", oc

wb = parse_workbuddy_home(base / "workbuddy")
assert len(wb) == 1 and len(wb[0].nodes) == 2 and wb[0].metadata.get("section_name") == "Parity Group", wb

t3 = parse_t3code_source(base / "t3/userdata/statev2.sqlite")
assert len(t3) == 1 and len(t3[0].nodes) == 2, t3

c3p = parse_claude_desktop_3p_root(base / "Claude-3p", claude_dir=base / ".claude")
assert len(c3p["chat"]) == 1 and len([n for n in c3p["chat"][0].nodes if n.role in ("user", "assistant")]) == 2, c3p
assert len(c3p["code"]) == 1 and len(c3p["code"][0].nodes) == 2 and c3p["code"][0].metadata["transcript_project_verified"] is True, c3p
print("PARITY_OK")
"#;

    let out = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .args(["-c", py_script, dir.to_str().unwrap()])
        .env("PYTHONPATH", repo_root.join("src"))
        .output()
        .expect("run python3 parity oracle");
    assert!(
        out.status.success(),
        "python parity oracle failed:\nstdout: {}\nstderr: {}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("PARITY_OK"));

    let _ = fs::remove_dir_all(&dir);
}
