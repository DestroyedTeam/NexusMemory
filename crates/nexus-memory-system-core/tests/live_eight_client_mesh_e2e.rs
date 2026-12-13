//! 8-Client Live `nexusd` End-to-End Verification Suite (`v0.5.0`):
//! Proves real, zero-manual-bind automated synchronization across ALL 8 Tier-1 Clients:
//! (`claude-code`, `codex`, `antigravity`, `gemini-cli`, `opencode`, `pi`, `workbuddy`, `t3code`)
//! covering:
//! - Automatic Skills deployment across all 8 clients + Reverse-Edit LWW (Codex edit -> Claude Code!)
//! - Automatic MCP sync across all 8 clients (JSON / Codex TOML / OpenCode `mcp` / Antigravity /
//!   Gemini CLI / Pi / WorkBuddy / T3 Code) + Goose YAML scanning + ZERO plaintext secret leakage!
//! - Automatic Rules/Instructions sync (`CLAUDE.md` <-> `AGENTS.md` <-> `GEMINI.md` <-> `.agents/rules/nexus-rules.md`)
//! - Zero-bind auto-discovery of brand-new sessions + automatic Project registration + live
//!   7-sibling projection + follow-up turn reverse sync back across all 8 clients with 0 echo loops!
//! - Bidirectional `tool_use`/`tool_result` <-> `function_call`/`function_call_output` round-trip
//!   between Codex and Claude Code!

use nexus_memory_system_core::coordinator::OsProcessProbe;
use nexus_memory_system_core::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use nexus_memory_system_core::store::EventStore;
use nexus_memory_system_core::time_util::now_epoch_ms;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nxm-mesh8-{tag}-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn short_sock(tag: &str) -> PathBuf {
    if cfg!(unix) {
        PathBuf::from(format!("/tmp/nxm8-{tag}-{}.sock", std::process::id()))
    } else {
        std::env::temp_dir().join(format!("nxm8-{tag}-{}.sock", std::process::id()))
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

fn spawn_nexusd(db: &Path, sock: &Path, watch_ms: u64, eager: bool) -> DaemonGuard {
    let _ = fs::remove_file(sock);
    let bin = env!("CARGO_BIN_EXE_nexus-memory-systemd");
    let mut cmd = Command::new(bin);
    cmd.args([
        "--db",
        &db.to_string_lossy(),
        "--socket",
        &sock.to_string_lossy(),
        "--watch-interval-ms",
        &watch_ms.to_string(),
        "--gc-interval-secs",
        "0",
    ]);
    if eager {
        cmd.arg("--eager-sync");
    }
    let child = cmd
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
    panic!("nexusd failed to start within 15s at {}", sock.display());
}

fn run_nexus_cli(sock: &Path, nexus_home: &Path, args: &[&str]) -> Value {
    let bin = env!("CARGO_BIN_EXE_nexus-memory-system");
    let out = Command::new(bin)
        .env("NEXUS_MEMORY_HOME", nexus_home)
        .arg("--socket")
        .arg(sock)
        .args(args)
        .output()
        .expect("run nexus CLI");
    assert!(
        out.status.success(),
        "nexus {:?} failed:\nSTDOUT:\n{}\nSTDERR:\n{}",
        args,
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    serde_json::from_slice(&out.stdout).expect("nexus CLI valid JSON")
}

#[test]
fn eight_clients_live_nexusd_auto_discovery_skills_mcp_rules_projects_and_sessions() {
    let root = tmp_dir("all8-live");
    let nexus_home = root.join("nexus-home");
    let db = nexus_home.join("canonical.sqlite");
    let sock = short_sock("all8");
    let fake_home = root.join("home");
    let proj = root.join("ws").join("demo-app");
    fs::create_dir_all(&nexus_home).unwrap();
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(&proj).unwrap();

    // Pre-seed Codex user preference to confirm surgical TOML merge preserves unrelated settings
    fs::create_dir_all(proj.join(".codex")).unwrap();
    fs::write(
        proj.join(".codex").join("config.toml"),
        "model = \"gpt-5-codex\"\n",
    )
    .unwrap();

    // Start real `nexusd` with 35 ms auto-watch + eager sibling projection
    let _daemon = spawn_nexusd(&db, &sock, 35, true);

    // 1. One-shot `nexus bootstrap` with explicit 8-client override!
    let boot = run_nexus_cli(
        &sock,
        &nexus_home,
        &[
            "bootstrap",
            "--home",
            &fake_home.to_string_lossy(),
            "--project",
            &proj.to_string_lossy(),
            "--project-id",
            "demo-app",
            "--harnesses",
            "claude-code,codex,antigravity,gemini-cli,opencode,pi,workbuddy,t3code",
        ],
    );
    assert!(boot.get("mesh").is_some());
    assert!(boot.get("user_resources").is_some());

    // 2. User creates Skill + MCP (with raw secret) + Rule in Claude Code + Goose YAML MCP!
    let cc_skill = proj.join(".claude").join("skills").join("deploy-guard");
    fs::create_dir_all(&cc_skill).unwrap();
    fs::write(
        cc_skill.join("SKILL.md"),
        "---\nname: deploy-guard\ndescription: Safe release verifier\n---\nCheck tests before deploy (v1).\n",
    )
    .unwrap();

    let raw_secret = "ghp_EightClientLiveSecret9876543210abcdef";
    fs::write(
        proj.join(".mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "github": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-github"],
                    "env": {
                        "GITHUB_TOKEN": raw_secret,
                        "ENV_TAG": "staging"
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // Also add a Goose YAML MCP config to verify Goose YAML scanning works alongside the 8 clients!
    fs::create_dir_all(proj.join(".goose")).unwrap();
    fs::write(
        proj.join(".goose").join("config.yaml"),
        "extensions:\n  local_docs:\n    type: stdio\n    cmd: \"npx\"\n    args: [\"-y\", \"@mcp/docs\"]\n",
    )
    .unwrap();

    fs::write(
        proj.join("CLAUDE.md"),
        "# Project Rules\nAlways run deterministic tests before commit.\n",
    )
    .unwrap();

    // Wait for `nexusd` to auto-sync Skills + MCP + Rules across ALL 8 clients!
    let expected_skills = [
        proj.join(".claude/skills/deploy-guard/SKILL.md"),
        proj.join(".codex/skills/deploy-guard/SKILL.md"),
        proj.join(".agents/skills/deploy-guard/SKILL.md"), // Antigravity + T3 Code
        proj.join(".gemini/skills/deploy-guard/SKILL.md"),
        proj.join(".opencode/skills/deploy-guard/SKILL.md"),
        proj.join(".pi/skills/deploy-guard/SKILL.md"),
        proj.join(".workbuddy/skills/deploy-guard/SKILL.md"),
    ];
    let expected_mcps = [
        proj.join(".mcp.json"),               // claude-code
        proj.join(".codex/config.toml"),      // codex
        proj.join(".gemini/mcp_config.json"), // antigravity
        proj.join(".gemini/settings.json"),   // gemini-cli
        proj.join("opencode.json"),           // opencode
        proj.join(".pi/mcp.json"),            // pi
        proj.join(".workbuddy/mcp.json"),     // workbuddy
        proj.join(".t3/settings.json"),       // t3code
    ];
    let expected_rules = [
        proj.join("CLAUDE.md"),
        proj.join("AGENTS.md"),
        proj.join(".agents/rules/nexus-rules.md"),
        proj.join("GEMINI.md"),
        proj.join(".opencode/AGENTS.md"),
        proj.join(".pi/AGENTS.md"),
        proj.join(".workbuddy/AGENTS.md"),
        proj.join(".t3/AGENTS.md"),
    ];

    let wait_secs = if cfg!(windows) { 20 } else { 5 };
    let deadline = Instant::now() + Duration::from_secs(wait_secs);
    let mut resources_ready = false;
    while Instant::now() < deadline {
        let all_sk = expected_skills.iter().all(|p| p.is_file());
        let all_mcp = expected_mcps.iter().all(|p| {
            fs::read_to_string(p)
                .map(|s| s.contains("github") && s.contains("local_docs"))
                .unwrap_or(false)
        });
        let all_rules = expected_rules.iter().all(|p| {
            fs::read_to_string(p)
                .map(|s| s.contains("Always run deterministic tests"))
                .unwrap_or(false)
        });
        if all_sk && all_mcp && all_rules {
            resources_ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(35));
    }
    assert!(
        resources_ready,
        "nexusd did not auto-sync Skills + MCP + Rules across all 8 clients within 5s"
    );

    // Verify ZERO symlinks on skills & ZERO secret leakage across all 7 sibling MCP configs + canonical.sqlite!
    for sp in &expected_skills {
        assert!(!fs::symlink_metadata(sp).unwrap().file_type().is_symlink());
    }
    for mp in &expected_mcps[1..] {
        let txt = fs::read_to_string(mp).unwrap();
        assert!(
            !txt.contains(raw_secret),
            "raw secret leaked into {}",
            mp.display()
        );
        assert!(
            txt.contains("${GITHUB_TOKEN}"),
            "missing placeholder in {}",
            mp.display()
        );
    }
    assert!(fs::read_to_string(proj.join(".codex/config.toml"))
        .unwrap()
        .contains("model = \"gpt-5-codex\""));
    assert!(!String::from_utf8_lossy(&fs::read(&db).unwrap()).contains(raw_secret));

    // 3. REVERSE-EDIT LWW TEST: Edit the Skill in CODEX (newer mtime) -> must propagate back to CLAUDE CODE & ALL 8!
    thread::sleep(Duration::from_millis(if cfg!(windows) { 100 } else { 30 }));
    fs::write(
        proj.join(".codex/skills/deploy-guard/SKILL.md"),
        "---\nname: deploy-guard\ndescription: Safe release verifier\n---\nCheck tests before deploy (v2 edited in Codex!).\n",
    )
    .unwrap();

    let deadline_lww = Instant::now() + Duration::from_secs(if cfg!(windows) { 15 } else { 4 });
    let mut lww_ok = false;
    while Instant::now() < deadline_lww {
        if expected_skills.iter().all(|p| {
            fs::read_to_string(p)
                .map(|s| s.contains("v2 edited in Codex!"))
                .unwrap_or(false)
        }) {
            lww_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(35));
    }
    assert!(
        lww_ok,
        "Codex reverse Skill edit did not win LWW and propagate back to Claude Code & all 8 clients!"
    );

    // 4. ZERO-BIND AUTO-DISCOVERY: Create a brand-new Claude Code session under fake_home (ZERO `nexus bind` calls!)
    let cc_proj_dir = fake_home
        .join(".claude")
        .join("projects")
        .join("-ws-demo-app");
    fs::create_dir_all(&cc_proj_dir).unwrap();
    let cc_session_file = cc_proj_dir.join("cc-fresh-88.jsonl");
    let cc_seed = format!(
        "{}\n{}\n",
        json!({
            "type": "user",
            "uuid": "u-88-1",
            "cwd": proj.to_string_lossy(),
            "timestamp": "2026-11-28T17:15:00Z",
            "message": {"role": "user", "content": "Start zero-bind 8-client project session!"}
        }),
        json!({
            "type": "assistant",
            "uuid": "a-88-1",
            "cwd": proj.to_string_lossy(),
            "timestamp": "2026-11-28T17:15:01Z",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "Synced automatically to all 8 clients."}]}
        })
    );
    fs::write(&cc_session_file, cc_seed).unwrap();

    // Wait for `nexusd` mesh auto-discovery to auto-project to ALL 7 sibling clients!
    let deadline_mesh = Instant::now() + Duration::from_secs(if cfg!(windows) { 20 } else { 5 });
    let mut codex_rollout_found: Option<PathBuf> = None;
    let mut all7_ready = false;
    let find_first_jsonl = |root_dir: PathBuf| -> Option<PathBuf> {
        let mut stack = vec![root_dir];
        while let Some(d) = stack.pop() {
            if let Ok(rd) = fs::read_dir(&d) {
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
    while Instant::now() < deadline_mesh {
        let codex_s = find_first_jsonl(fake_home.join(".codex/sessions"));
        let ag_ready = fs::read_dir(fake_home.join(".gemini/antigravity/brain"))
            .ok()
            .and_then(|mut rd| {
                rd.find(|e| {
                    e.as_ref()
                        .map(|x| {
                            x.path()
                                .join(".system_generated/logs/transcript.jsonl")
                                .is_file()
                        })
                        .unwrap_or(false)
                })
            })
            .is_some();
        let gem_ready = fake_home.join(".gemini/projects.json").is_file()
            && fs::read_dir(fake_home.join(".gemini/tmp/demo-app/chats"))
                .ok()
                .map(|mut rd| rd.next().is_some())
                .unwrap_or(false);
        let oc_ready =
            fs::read_dir(fake_home.join(".local/share/opencode/storage/session/demo-app"))
                .ok()
                .map(|mut rd| rd.next().is_some())
                .unwrap_or(false);
        let pi_ready = fs::read_dir(fake_home.join(".pi/agent/sessions"))
            .ok()
            .map(|mut rd| rd.next().is_some())
            .unwrap_or(false);
        let wb_ready = find_first_jsonl(fake_home.join(".workbuddy/projects")).is_some();
        let t3_db = fake_home.join(".t3/userdata/statev2.sqlite");
        let t3_ready = t3_db.is_file()
            && Connection::open_with_flags(&t3_db, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()
                .and_then(|c| {
                    c.query_row(
                        "SELECT COUNT(*) FROM orchestration_v2_projection_messages",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .ok()
                })
                .unwrap_or(0)
                >= 2;

        if let Some(cr) = codex_s {
            if ag_ready && gem_ready && oc_ready && pi_ready && wb_ready && t3_ready {
                codex_rollout_found = Some(cr);
                all7_ready = true;
                break;
            }
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert!(
        all7_ready,
        "nexusd did not auto-discover and project new session to all 7 sibling clients within 5s"
    );

    // Verify Project `demo-app` was automatically registered in canonical `projects` table!
    let projects_resp = run_nexus_cli(&sock, &nexus_home, &["projects"]);
    let plist = projects_resp["projects"].as_array().unwrap();
    assert!(
        plist.iter().any(|p| p["project_id"] == "demo-app"),
        "expected auto-registered project demo-app, got {plist:?}"
    );
    // Verify Codex `session_index.jsonl` was populated too!
    assert!(fake_home.join(".codex/session_index.jsonl").is_file());

    // 5. LIVE FOLLOW-UP IN CODEX -> Auto-synced back to Claude Code + T3 Code + all 8 clients!
    let codex_rollout = codex_rollout_found.unwrap();
    {
        let mut f = OpenOptions::new()
            .append(true)
            .open(&codex_rollout)
            .unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "timestamp": "2026-11-28T17:16:00Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "user",
                    "content": [{"type": "input_text", "text": "Follow-up turn authored inside Codex!"}]
                }
            })
        )
        .unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "timestamp": "2026-11-28T17:16:01Z",
                "type": "response_item",
                "payload": {
                    "type": "message",
                    "role": "assistant",
                    "content": [{"type": "output_text", "text": "Codex reply synced back to all 8 clients!"}]
                }
            })
        )
        .unwrap();
    }

    let deadline_rev = Instant::now() + Duration::from_secs(if cfg!(windows) { 15 } else { 4 });
    let mut rev_ok = false;
    while Instant::now() < deadline_rev {
        let cc_txt = fs::read_to_string(&cc_session_file).unwrap_or_default();
        let t3_msgs: i64 = Connection::open_with_flags(
            fake_home.join(".t3/userdata/statev2.sqlite"),
            OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .ok()
        .and_then(|c| {
            c.query_row(
                "SELECT COUNT(*) FROM orchestration_v2_projection_messages",
                [],
                |r| r.get(0),
            )
            .ok()
        })
        .unwrap_or(0);
        if cc_txt.contains("Follow-up turn authored inside Codex!")
            && cc_txt.contains("Codex reply synced back to all 8 clients!")
            && t3_msgs >= 4
        {
            rev_ok = true;
            break;
        }
        thread::sleep(Duration::from_millis(40));
    }
    assert!(
        rev_ok,
        "Codex follow-up turn did not auto-sync back to Claude Code & T3 Code!"
    );

    // Confirm ZERO echo loop on subsequent watch tick!
    let tick = send_ipc_unix(&sock, &IpcRequest::WatchTick { eager_sync: true }).unwrap();
    match tick {
        IpcResponse::WatchTickCompleted { report } => {
            assert_eq!(report.events_appended, 0);
            assert_eq!(report.mesh_sessions_discovered, 0);
            assert_eq!(report.resource_skills_synced, 0);
            assert_eq!(report.resource_rules_synced, 0);
        }
        other => panic!("unexpected tick resp: {other:?}"),
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn bidirectional_tool_use_round_trip_codex_to_claude_code_and_back() {
    let root = tmp_dir("bidir-tools");
    let db = root.join("canonical.sqlite");
    let mut store = EventStore::open(&db).unwrap();
    let probe = OsProcessProbe;
    let now = now_epoch_ms();

    let codex_file = root.join("codex-tools.jsonl");
    let codex_lines = [
        json!({
            "timestamp": "2026-11-28T17:20:00Z",
            "type": "session_meta",
            "payload": {"id": "cdx-t1", "cwd": "/ws/demo", "title": "Codex Tool Session"}
        }),
        json!({
            "timestamp": "2026-11-28T17:20:01Z",
            "type": "response_item",
            "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "List open PRs using GitHub MCP."}]}
        }),
        json!({
            "timestamp": "2026-11-28T17:20:02Z",
            "type": "response_item",
            "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Calling GitHub MCP tool."}]}
        }),
        json!({
            "timestamp": "2026-11-28T17:20:03Z",
            "type": "response_item",
            "payload": {"type": "function_call", "name": "mcp__github__list_prs", "call_id": "call_gh_77", "arguments": "{\"state\":\"open\"}"}
        }),
        json!({
            "timestamp": "2026-11-28T17:20:04Z",
            "type": "response_item",
            "payload": {"type": "function_call_output", "call_id": "call_gh_77", "output": "[{\"number\":77,\"title\":\"Nexus v2\"}]"}
        }),
    ];
    let mut raw = codex_lines
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    raw.push('\n');
    fs::write(&codex_file, raw).unwrap();

    // 1. Ingest Codex -> canonical store
    let ing = store
        .ingest_jsonl_delta(
            "sess-tools-bidir",
            "codex",
            "cdx-t1",
            &codex_file,
            None,
            now,
            &probe,
        )
        .unwrap();
    assert!(ing.events_appended >= 4);

    // 2. Project canonical -> Claude Code `.jsonl` and verify strict Anthropic alternation + `tool_use` & `tool_result`!
    let cc_out = root.join("claude-projected.jsonl");
    store
        .project_to_claude_code(
            "sess-tools-bidir",
            "cc-proj-77",
            &cc_out,
            "/ws/demo",
            now + 10,
        )
        .unwrap();
    let cc_txt = fs::read_to_string(&cc_out).unwrap();
    assert!(cc_txt.contains("\"type\":\"tool_use\""));
    assert!(cc_txt.contains("\"name\":\"mcp__github__list_prs\""));
    assert!(cc_txt.contains("\"id\":\"call_gh_77\""));
    assert!(cc_txt.contains("\"type\":\"tool_result\""));
    assert!(cc_txt.contains("\"tool_use_id\":\"call_gh_77\""));

    // Verify strict role alternation across all user/assistant lines (no two consecutive same-role lines!)
    let mut prev_role: Option<String> = None;
    for ln in cc_txt.lines() {
        let v: Value = serde_json::from_str(ln).unwrap();
        let r = v.get("type").and_then(Value::as_str).unwrap_or("");
        if r == "user" || r == "assistant" {
            assert_ne!(
                prev_role.as_deref(),
                Some(r),
                "Anthropic role alternation violated in projected Claude Code JSONL: {cc_txt}"
            );
            prev_role = Some(r.to_string());
        }
    }

    // 3. Re-ingest projected Claude Code `.jsonl` into a fresh store -> tool_call & tool_result preserved!
    let mut store2 = EventStore::open(root.join("reingest.sqlite")).unwrap();
    store2
        .ingest_jsonl_delta(
            "re-77",
            "claude-code",
            "cc-proj-77",
            &cc_out,
            None,
            now + 20,
            &probe,
        )
        .unwrap();
    let evs = store2.list_session("re-77").unwrap();
    assert!(evs.iter().any(
        |e| e.payload.get("role").and_then(Value::as_str) == Some("tool_call")
            && e.payload.get("tool_name").and_then(Value::as_str) == Some("mcp__github__list_prs")
    ));
    assert!(evs
        .iter()
        .any(
            |e| e.payload.get("role").and_then(Value::as_str) == Some("tool_result")
                && e.payload.get("call_id").and_then(Value::as_str) == Some("call_gh_77")
        ));

    // 4. Python v0.0.1 `parse_claude_code_session` also parses the projected file cleanly!
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let py = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .env("PYTHONPATH", repo_root.join("src"))
        .args([
            "-c",
            "import sys; from nexus_memory.claude_code import parse_claude_code_session; g = parse_claude_code_session(sys.argv[1]); assert len(g.nodes) >= 2; print('OK')",
        ])
        .arg(&cc_out)
        .output()
        .unwrap();
    assert!(
        py.status.success(),
        "Python parse_claude_code_session failed: {}",
        String::from_utf8_lossy(&py.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}
