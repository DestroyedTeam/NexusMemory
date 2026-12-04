//! Real Binary & Gap Closure End-to-End Verification Suite (`v0.5.0`):
//! Covers every remaining Bucket A & Bucket B item with ZERO mocks of Nexus binaries:
//! - B1: Real `nexus-acp-proxy` binary wrapping a real mock Python stdio ACP Agent subprocess
//! - B2: Real `nexus-hook` binary covering Gemini CLI (`BeforeAgent`/`BeforeTool`/`AfterAgent` + deny JSON),
//!   Codex (`thread_id`/`rollout_path`), and `SessionStart` stale-session catch-up sync
//! - A5+A6+A7+A8+B3+B5: Real `nexus` CLI black-box suite (`projects`, `sections`, `install-hooks`,
//!   automatic pristine backup + `rollback`, `vault` + `mcp-exec` in-memory secret injection,
//!   `schedule register/list/approve/runs` with live `nexusd` automatic due-slot ticker, and
//!   real `nexusd --gc-interval-secs 1` background orphan-tmp automatic sweep!)
//! - B6: Real `warp.sqlite` read-only SQLite ingest + zero-mutation + Python `parse_warp_sqlite` parity!

use nexus_memory_system_core::coordinator::OsProcessProbe;
use nexus_memory_system_core::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use nexus_memory_system_core::store::EventStore;
use nexus_memory_system_core::time_util::now_epoch_ms;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nxm-bin-{tag}-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn short_sock(tag: &str) -> PathBuf {
    if cfg!(unix) {
        PathBuf::from(format!("/tmp/nxmb-{tag}-{}.sock", std::process::id()))
    } else {
        std::env::temp_dir().join(format!("nxmb-{tag}-{}.sock", std::process::id()))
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

fn spawn_nexusd(db: &Path, sock: &Path, watch_ms: u64, gc_secs: u64) -> DaemonGuard {
    let _ = fs::remove_file(sock);
    let bin = env!("CARGO_BIN_EXE_nexus-memory-systemd");
    let child = Command::new(bin)
        .args([
            "--db",
            &db.to_string_lossy(),
            "--socket",
            &sock.to_string_lossy(),
            "--watch-interval-ms",
            &watch_ms.to_string(),
            "--gc-interval-secs",
            &gc_secs.to_string(),
            "--eager-sync",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nexusd");
    let guard = DaemonGuard {
        child,
        sock: sock.to_path_buf(),
    };
    let deadline = Instant::now() + Duration::from_secs(15);
    while Instant::now() < deadline {
        if let Ok(IpcResponse::Pong { .. }) = send_ipc_unix(sock, &IpcRequest::Ping) {
            return guard;
        }
        thread::sleep(Duration::from_millis(25));
    }
    panic!("nexusd not ready within 15s at {}", sock.display());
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

#[test]
fn real_nexus_acp_proxy_binary_blocks_locked_session_and_forwards_when_unlocked() {
    let root = tmp_dir("acp-bin");
    let db = root.join("canonical.sqlite");
    let sock = short_sock("acpbin");
    let agent_log = root.join("agent-invocations.log");
    let _daemon = spawn_nexusd(&db, &sock, 0, 0);

    // Bind Zed native session `zed-live-1` -> canonical `canon-acp-bin`
    send_ipc_unix(
        &sock,
        &IpcRequest::BindHarnessSession {
            session_id: "canon-acp-bin".into(),
            harness_id: "zed".into(),
            native_session_id: "zed-live-1".into(),
            native_locator: root.join("zed-live-1.json").to_string_lossy().into_owned(),
        },
    )
    .unwrap();

    // Lock `canon-acp-bin` under Claude Code!
    let my_pid = std::process::id();
    send_ipc_unix(
        &sock,
        &IpcRequest::AcquireLock {
            session_id: "canon-acp-bin".into(),
            actor_id: "harness:claude-code".into(),
            harness_id: "claude-code".into(),
            owner_pid: Some(my_pid),
            proc_start_tag: None,
            mode: nexus_memory_system_core::coordinator::AcquireMode::InteractiveFailFast,
            lease_ttl_ms: Some(30_000),
        },
    )
    .unwrap();

    // Spawn REAL `nexus-acp-proxy` binary wrapping a Python stdio mock ACP agent!
    let mock_agent_py = r#"
import json, sys
log_path = sys.argv[1]
for line in sys.stdin:
    line = line.strip()
    if not line:
        continue
    msg = json.loads(line)
    with open(log_path, "a", encoding="utf-8") as f:
        f.write(line + "\n")
    print(json.dumps({"jsonrpc": "2.0", "id": msg.get("id"), "result": {"stopReason": "end_turn"}}), flush=True)
"#;
    let proxy_bin = env!("CARGO_BIN_EXE_nms-acp-proxy");
    let mut proxy = Command::new(proxy_bin)
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "--harness",
            "zed",
            "--",
            if cfg!(windows) { "python" } else { "python3" },
            "-u",
            "-c",
            mock_agent_py,
            &agent_log.to_string_lossy(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .expect("spawn nexus-acp-proxy");

    let mut proxy_in = proxy.stdin.take().unwrap();
    let mut proxy_out = BufReader::new(proxy.stdout.take().unwrap());

    // 1. Send `session/prompt` while locked -> proxy MUST synthesize JSON-RPC `-32001` WITHOUT invoking agent!
    writeln!(
        proxy_in,
        "{}",
        json!({"jsonrpc":"2.0","id":1,"method":"session/prompt","params":{"sessionId":"zed-live-1","prompt":[{"type":"text","text":"Blocked?"}]}})
    )
    .unwrap();
    proxy_in.flush().unwrap();

    let mut line1 = String::new();
    proxy_out.read_line(&mut line1).unwrap();
    let resp1: Value = serde_json::from_str(line1.trim()).unwrap();
    assert_eq!(resp1["error"]["code"].as_i64(), Some(-32001));
    assert!(resp1["error"]["message"]
        .as_str()
        .unwrap()
        .contains("claude-code"));
    assert!(
        !agent_log.exists(),
        "downstream ACP agent must NOT be invoked when session is write-locked!"
    );

    // 2. Release Claude Code lock -> send `session/prompt` #2 -> proxy forwards to agent AND releases Zed lock on response!
    send_ipc_unix(
        &sock,
        &IpcRequest::ReleaseLock {
            session_id: "canon-acp-bin".into(),
            lease_id: None,
            actor_id: Some("harness:claude-code".into()),
            owner_pid: None,
        },
    )
    .unwrap();

    writeln!(
        proxy_in,
        "{}",
        json!({"jsonrpc":"2.0","id":2,"method":"session/prompt","params":{"sessionId":"zed-live-1","prompt":[{"type":"text","text":"Allowed now!"}]}})
    )
    .unwrap();
    proxy_in.flush().unwrap();

    let mut line2 = String::new();
    proxy_out.read_line(&mut line2).unwrap();
    let resp2: Value = serde_json::from_str(line2.trim()).unwrap();
    assert_eq!(resp2["id"].as_i64(), Some(2));
    assert_eq!(resp2["result"]["stopReason"].as_str(), Some("end_turn"));

    // Cleanly close proxy stdin and wait for exit
    drop(proxy_in);
    let status = proxy.wait().unwrap();
    assert!(status.success());

    // Downstream agent saw ONLY prompt #2, and all locks are now released!
    let log_txt = fs::read_to_string(&agent_log).unwrap();
    assert_eq!(log_txt.lines().count(), 1);
    assert!(log_txt.contains("Allowed now!"));
    match send_ipc_unix(&sock, &IpcRequest::ListLocks).unwrap() {
        IpcResponse::ActiveLocks { locks } => assert!(locks.is_empty()),
        other => panic!("unexpected locks resp: {other:?}"),
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn real_nexus_hook_binary_covers_gemini_cli_codex_and_session_start_catchup() {
    let root = tmp_dir("hook-multi");
    let db = root.join("canonical.sqlite");
    let sock = short_sock("hkmul");
    let _daemon = spawn_nexusd(&db, &sock, 0, 0);

    let hook_bin = env!("CARGO_BIN_EXE_nms-hook");
    let my_pid = std::process::id().to_string();

    let codex_rollout = root.join("codex-r1.jsonl");
    let gemini_session = root.join("gemini-s1.json");
    fs::write(
        &codex_rollout,
        format!(
            "{}\n{}\n",
            json!({"timestamp":"2026-11-28T17:25:00Z","type":"session_meta","payload":{"id":"cdx-h1","cwd":"/ws/h"}}),
            json!({"timestamp":"2026-11-28T17:25:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"Codex turn 1 via hook"}]}})
        ),
    )
    .unwrap();
    fs::write(&gemini_session, "{}").unwrap();

    // Bind both Codex and Gemini CLI to canonical session `sess-hook-multi`
    send_ipc_unix(
        &sock,
        &IpcRequest::BindHarnessSession {
            session_id: "sess-hook-multi".into(),
            harness_id: "codex".into(),
            native_session_id: "cdx-h1".into(),
            native_locator: codex_rollout.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    send_ipc_unix(
        &sock,
        &IpcRequest::BindHarnessSession {
            session_id: "sess-hook-multi".into(),
            harness_id: "gemini-cli".into(),
            native_session_id: "gem-h1".into(),
            native_locator: gemini_session.to_string_lossy().into_owned(),
        },
    )
    .unwrap();

    let invoke_hook =
        |harness: &str, event: &str, pid: &str, stdin_json: Value| -> (i32, String, String) {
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
                .expect("spawn nexus-hook");
            {
                let mut sin = child.stdin.take().unwrap();
                sin.write_all(stdin_json.to_string().as_bytes()).unwrap();
            }
            let out = child.wait_with_output().unwrap();
            (
                out.status.code().unwrap_or(-1),
                String::from_utf8_lossy(&out.stdout).into_owned(),
                String::from_utf8_lossy(&out.stderr).into_owned(),
            )
        };

    // 1. Codex acquires lock via `UserPromptSubmit` using `thread_id` + `rollout_path`
    let (c1, _, _) = invoke_hook(
        "codex",
        "UserPromptSubmit",
        &my_pid,
        json!({"thread_id": "cdx-h1", "rollout_path": codex_rollout}),
    );
    assert_eq!(c1, 0);

    // 2. Gemini CLI attempts `BeforeAgent` AND `BeforeTool` while Codex holds lock -> MUST Exit 2 + deny JSON!
    let (c2, out2, err2) = invoke_hook(
        "gemini-cli",
        "BeforeAgent",
        &my_pid,
        json!({"session_id": "gem-h1", "transcript_path": gemini_session}),
    );
    assert_eq!(c2, 2, "Gemini BeforeAgent should exit 2 on lock contention");
    assert!(err2.contains("codex"));
    let deny_json: Value = serde_json::from_str(out2.trim()).expect("Gemini deny JSON");
    assert_eq!(deny_json["decision"].as_str(), Some("deny"));

    let (c3, out3, _) = invoke_hook(
        "gemini-cli",
        "BeforeTool",
        &my_pid,
        json!({"session_id": "gem-h1"}),
    );
    assert_eq!(c3, 2);
    assert_eq!(
        serde_json::from_str::<Value>(out3.trim()).unwrap()["decision"].as_str(),
        Some("deny")
    );

    // 3. Codex finishes turn (`Stop`) -> ingests `codex-r1.jsonl` & releases lock (Exit 0, NEVER Exit 2!)
    let (c4, _, _) = invoke_hook(
        "codex",
        "Stop",
        &my_pid,
        json!({"thread_id": "cdx-h1", "rollout_path": codex_rollout}),
    );
    assert_eq!(c4, 0);

    // 4. Gemini CLI starts session (`SessionStart`) -> automatically catches up stale `gemini-s1.json`!
    let (c5, out5, _) = invoke_hook(
        "gemini-cli",
        "SessionStart",
        &my_pid,
        json!({"session_id": "gem-h1", "transcript_path": gemini_session, "cwd": "/ws/h"}),
    );
    assert_eq!(c5, 0);
    assert!(
        out5.contains("Synchronized session sess-hook-multi"),
        "expected SessionStart catch-up notice, got: {out5}"
    );
    assert!(fs::read_to_string(&gemini_session)
        .unwrap()
        .contains("Codex turn 1 via hook"));

    // 5. Gemini CLI `AfterAgent` also exits 0 cleanly!
    let (c6, _, _) = invoke_hook(
        "gemini-cli",
        "AfterAgent",
        &my_pid,
        json!({"session_id": "gem-h1"}),
    );
    assert_eq!(c6, 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn real_nexus_cli_blackbox_suite_rollback_install_hooks_mcp_exec_schedule_and_auto_gc() {
    let root = tmp_dir("cli-all");
    let nexus_home = root.join("nexus-home");
    let db = nexus_home.join("canonical.sqlite");
    let sock = short_sock("cliall");
    fs::create_dir_all(&nexus_home).unwrap();

    // Start REAL `nexusd` with 50 ms watch + 1-second automatic periodic maintenance GC!
    let _daemon = spawn_nexusd(&db, &sock, 50, 1);

    // 1. `ping`, `doctor`, `project-add`, `projects`, `section-bind`, `sections`
    assert_eq!(run_nexus(&sock, &nexus_home, &["ping"])["kind"], "pong");
    assert_eq!(
        run_nexus(&sock, &nexus_home, &["doctor"])["report"]["schema_version"],
        nexus_memory_system_core::store::CURRENT_STORE_SCHEMA_VERSION
    );
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "project-add",
            "proj-alpha",
            "/ws/alpha",
            "Alpha App",
            "https://git.local/alpha",
        ],
    );
    let projs = run_nexus(&sock, &nexus_home, &["projects"]);
    assert_eq!(projs["projects"][0]["project_id"], "proj-alpha");
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "section-bind",
            "sec-work",
            "Work",
            "sess-cli-1",
            "antigravity",
        ],
    );
    let secs = run_nexus(&sock, &nexus_home, &["sections"]);
    assert_eq!(secs["sections"][0]["section_id"], "sec-work");

    // 2. `install-hooks` (auto-backup + surgical preserve) + `rollback` atomic restore!
    let claude_settings = root.join("settings.json");
    let orig_settings = "{\n  \"theme\": \"dark\",\n  \"fontSize\": 14\n}\n";
    fs::write(&claude_settings, orig_settings).unwrap();
    let hook_bin = env!("CARGO_BIN_EXE_nms-hook");
    let inst = run_nexus(
        &sock,
        &nexus_home,
        &[
            "install-hooks",
            "claude-code",
            &claude_settings.to_string_lossy(),
            hook_bin,
        ],
    );
    assert_eq!(inst["result"]["installed"], true);
    let after_inst = fs::read_to_string(&claude_settings).unwrap();
    assert!(after_inst.contains("\"theme\": \"dark\""));
    assert!(after_inst.contains("UserPromptSubmit"));

    // Now roll back to exact pre-install pristine original!
    let rb = run_nexus(
        &sock,
        &nexus_home,
        &["rollback", &claude_settings.to_string_lossy()],
    );
    assert_eq!(rb["restored"], true);
    assert_eq!(fs::read_to_string(&claude_settings).unwrap(), orig_settings);

    // 3. `vault` + `mcp-exec` in-memory secret injection (ZERO plaintext in SQLite!)
    let vault_file = root.join("vault.json");
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "vault",
            "--vault",
            &vault_file.to_string_lossy(),
            "set",
            "DEMO_API_TOKEN",
            "sk-VaultInjectedLive999",
        ],
    );
    let vlist = run_nexus(
        &sock,
        &nexus_home,
        &["vault", "--vault", &vault_file.to_string_lossy(), "list"],
    );
    assert_eq!(vlist["keys"][0], "DEMO_API_TOKEN");

    // Register a sanitized MCP server pointing to python3 printing `os.environ["DEMO_API_TOKEN"]`
    let proj_mcp = root.join("proj-mcp");
    fs::create_dir_all(&proj_mcp).unwrap();
    fs::write(
        proj_mcp.join(".mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "echo-secret": {
                    "command": if cfg!(windows) { "python" } else { "python3" },
                    "args": ["-c", "import os; print(os.environ.get('DEMO_API_TOKEN', 'MISSING'))"],
                    "env": {"DEMO_API_TOKEN": "${DEMO_API_TOKEN}"}
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "resources-scan",
            "--project",
            &proj_mcp.to_string_lossy(),
            "--project-id",
            "proj-alpha",
        ],
    );
    // Execute `nexus mcp-exec echo-secret` and assert secret is injected in memory ONLY!
    let exec_out = Command::new(env!("CARGO_BIN_EXE_nexus-memory-system"))
        .env("NEXUS_MEMORY_HOME", &nexus_home)
        .args([
            "mcp-exec",
            "echo-secret",
            "--db",
            &db.to_string_lossy(),
            "--vault",
            &vault_file.to_string_lossy(),
            "--scope",
            "project",
            "--project-id",
            "proj-alpha",
        ])
        .output()
        .expect("run nexus mcp-exec");
    assert!(
        exec_out.status.success(),
        "mcp-exec failed: {}",
        String::from_utf8_lossy(&exec_out.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&exec_out.stdout).trim(),
        "sk-VaultInjectedLive999"
    );
    // Verify canonical.sqlite contains ZERO plaintext secret!
    assert!(!String::from_utf8_lossy(&fs::read(&db).unwrap()).contains("sk-VaultInjectedLive999"));

    // 4. `schedule` CLI + live `nexusd` automatic due-slot ticker!
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "schedule",
            "register",
            "sched-auto-1",
            "Auto Interval Check",
            "interval",
            "10m",
            "claude-code",
            "Check health",
        ],
    );
    let slist = run_nexus(&sock, &nexus_home, &["schedule", "list"]);
    assert_eq!(slist["schedules"][0]["enabled"], false); // Mandatory disabled-by-default gate!
    run_nexus(
        &sock,
        &nexus_home,
        &["schedule", "approve", "sched-auto-1", "claude-code", "true"],
    );
    // Wait for `nexusd`'s background ticker to automatically claim the due 10m slot ONCE!
    let deadline_sched = Instant::now() + Duration::from_secs(if cfg!(windows) { 10 } else { 3 });
    let mut claimed_runs = 0usize;
    while Instant::now() < deadline_sched {
        let runs = run_nexus(&sock, &nexus_home, &["schedule", "runs", "sched-auto-1"]);
        claimed_runs = runs["runs"].as_array().map(|a| a.len()).unwrap_or(0);
        if claimed_runs >= 1 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(
        claimed_runs, 1,
        "expected exactly 1 idempotently auto-claimed schedule run"
    );
    // Project schedule for non-owner harness -> must be disabled shadow!
    let proj_s = run_nexus(
        &sock,
        &nexus_home,
        &["schedule", "project", "sched-auto-1", "codex"],
    );
    assert_eq!(proj_s["projection"]["enabled_in_target"], false);
    assert_eq!(proj_s["projection"]["is_shadow_projection"], true);

    // 5. Real `nexusd --gc-interval-secs 1` background periodic auto-GC deletes aged orphan `.nexus-tmp-*`!
    let orphan = nexus_home.join(".stale.jsonl.nexus-tmp-88888");
    fs::write(&orphan, b"crash-orphan").unwrap();
    // Backdate mtime by 30 minutes so default 10-minute `orphan_tmp_age_ms` reaps it!
    let backdate = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .args([
            "-c",
            "import os, sys, time; t = time.time() - 1800; os.utime(sys.argv[1], (t, t))",
        ])
        .arg(&orphan)
        .status()
        .unwrap();
    assert!(backdate.success());

    let deadline_gc = Instant::now() + Duration::from_secs(if cfg!(windows) { 10 } else { 4 });
    let mut orphan_reaped = false;
    while Instant::now() < deadline_gc {
        if !orphan.exists() {
            orphan_reaped = true;
            break;
        }
        thread::sleep(Duration::from_millis(100));
    }
    assert!(
        orphan_reaped,
        "nexusd --gc-interval-secs 1 did not automatically reap orphan temp file!"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn real_warp_sqlite_readonly_ingest_and_python_parity() {
    let root = tmp_dir("warp-sql");
    let warp_db = root.join("warp.sqlite");
    let raw_warp_token = "warp_server_conv_secret_token_99999";
    {
        let conn = Connection::open(&warp_db).unwrap();
        let summary_json = json!({
            "title": "Warp WAL Debug",
            "initial_working_directory": "/ws/warp-demo",
            "initial_query": "Inspect SQLite WAL"
        })
        .to_string();
        let input_json = json!([
            {"Query": {"text": "How do I inspect WAL size in SQLite?"}},
            {"ActionResult": {"id": "act-1", "result": "Run PRAGMA wal_checkpoint(TRUNCATE); to checkpoint and shrink WAL."}}
        ])
        .to_string();
        conn.execute_batch(
            "CREATE TABLE agent_conversations (
                conversation_id TEXT PRIMARY KEY,
                summary TEXT,
                last_modified_at TEXT,
                server_conversation_token TEXT
            );
            CREATE TABLE ai_queries (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                exchange_id TEXT,
                conversation_id TEXT NOT NULL,
                start_ts TEXT,
                input TEXT,
                working_directory TEXT,
                model_id TEXT
            );",
        )
        .unwrap();
        conn.execute(
            "INSERT INTO agent_conversations(conversation_id, summary, last_modified_at, server_conversation_token)
             VALUES (?1, ?2, ?3, ?4)",
            rusqlite::params!["warp-conv-1", summary_json, "2026-11-28T17:30:00Z", raw_warp_token],
        )
        .unwrap();
        conn.execute(
            "INSERT INTO ai_queries(exchange_id, conversation_id, start_ts, input, working_directory, model_id)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            rusqlite::params!["ex-1", "warp-conv-1", "2026-11-28T17:30:00Z", input_json, "/ws/warp-demo", "gpt-5"],
        )
        .unwrap();
    }
    let before_bytes = fs::read(&warp_db).unwrap();

    let canon_db = root.join("canonical.sqlite");
    let mut store = EventStore::open(&canon_db).unwrap();
    let probe = OsProcessProbe;
    let rep = store
        .ingest_jsonl_delta(
            "sess-warp-sql",
            "warp-oz",
            "warp-conv-1",
            &warp_db,
            None,
            now_epoch_ms(),
            &probe,
        )
        .unwrap();
    assert!(rep.events_appended >= 2);
    // Strict read-only invariant: `warp.sqlite` bytes are 100% unchanged!
    assert_eq!(fs::read(&warp_db).unwrap(), before_bytes);
    // Strict zero-credential-leakage invariant: `server_conversation_token` NEVER enters `canonical.sqlite`!
    assert!(!String::from_utf8_lossy(&fs::read(&canon_db).unwrap()).contains(raw_warp_token));

    let msgs: Vec<String> = store
        .list_session("sess-warp-sql")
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
    assert_eq!(msgs.len(), 2);
    assert!(msgs[0].contains("WAL size"));
    assert!(msgs[1].contains("wal_checkpoint"));

    // Differential parity with Python v0.0.1 `parse_warp_sqlite`!
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let py = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .env("PYTHONPATH", repo_root.join("src"))
        .args([
            "-c",
            "import sys; from nexus_memory.ecosystem import parse_warp_sqlite; gs = parse_warp_sqlite(sys.argv[1]); assert len(gs) == 1 and len(gs[0].nodes) == 2; assert 'warp_server_conv_secret_token_99999' not in str(gs[0].raw_source); print('OK_WARP_SQLITE')",
        ])
        .arg(&warp_db)
        .output()
        .unwrap();
    assert!(
        py.status.success(),
        "Python parse_warp_sqlite failed: {}",
        String::from_utf8_lossy(&py.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}
