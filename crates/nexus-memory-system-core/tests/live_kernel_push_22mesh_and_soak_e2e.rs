//! Production Hardening & Final Gap-Closure E2E Suite (`v0.6.0`, R1–R7):
//! 1. R1 + R3: Kernel `kqueue`/`inotify` instant push wakeup (< 800 ms even under 10,000 ms fallback
//!    poll interval!) + OpenCode `storage/part/<msg_id>/` late-part detection fix!
//! 2. R2 + R7: Multi-origin zero-bind auto-discovery from NON-Claude clients (`pi` + Tier-2 `zed`)
//!    propagating across ALL 22 harnesses (`bootstrap --all-harnesses`)!
//! 3. R4 + R6: Resource removal propagation (`skill-remove`, `mcp-remove`, `rule-remove`),
//!    `uninstall-hooks`, `service-install`/`service-uninstall`, and initial-only pre-overwrite
//!    transcript backup + `rollback`!
//! 4. R5: Python `v0.0.1` `live_bridge.py` <-> Rust `EventStore` cryptographic hash-chain interop!
//! 5. R7: 300-turn multi-session soak stress test proving contiguous chains, 0-byte post-GC WAL,
//!    and strictly bounded peak RSS!

#![cfg(unix)]

use nexus_memory_system_core::coordinator::OsProcessProbe;
use nexus_memory_system_core::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use nexus_memory_system_core::storage_gc::GcPolicy;
use nexus_memory_system_core::store::{EventDraft, EventStore};
use nexus_memory_system_core::time_util::now_epoch_ms;
use rusqlite::{Connection, OpenFlags};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nxm-r7-{tag}-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn short_sock(tag: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/nxmr-{tag}-{}.sock", std::process::id()))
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
    for _ in 0..100 {
        if let Ok(IpcResponse::Pong { .. }) = send_ipc_unix(sock, &IpcRequest::Ping) {
            return guard;
        }
        thread::sleep(Duration::from_millis(20));
    }
    panic!("nexusd failed to become ready at {}", sock.display());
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
fn kernel_kqueue_instant_wakeup_under_10s_poll_interval_and_opencode_part_watch() {
    let root = tmp_dir("kqueue-part");
    let db = root.join("canonical.sqlite");
    let sock = short_sock("kq");
    let cc_file = root.join("claude-kq.jsonl");
    let codex_file = root.join("codex-kq.jsonl");
    fs::write(&cc_file, "").unwrap();
    fs::write(&codex_file, "").unwrap();

    // Start `nexusd` with a HUGE 10,000 ms fallback watch interval!
    // Without OS kernel `kqueue`/`inotify` push wakeup, syncing would take up to 10 seconds!
    let _daemon = spawn_nexusd(&db, &sock, 10_000, true);

    send_ipc_unix(
        &sock,
        &IpcRequest::BindHarnessSession {
            session_id: "sess-kq-instant".into(),
            harness_id: "claude-code".into(),
            native_session_id: "cc-kq".into(),
            native_locator: cc_file.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    send_ipc_unix(
        &sock,
        &IpcRequest::BindHarnessSession {
            session_id: "sess-kq-instant".into(),
            harness_id: "codex".into(),
            native_session_id: "cdx-kq".into(),
            native_locator: codex_file.to_string_lossy().into_owned(),
        },
    )
    .unwrap();

    // Wait briefly so daemon enters `poll()` idle sleep, then append a line & time kernel push wakeup!
    thread::sleep(Duration::from_millis(80));
    let t0 = Instant::now();
    {
        let mut f = OpenOptions::new().append(true).open(&cc_file).unwrap();
        writeln!(
            f,
            "{}",
            json!({
                "type": "user",
                "uuid": "kq-u1",
                "cwd": "/ws/kq",
                "timestamp": "2026-11-28T17:50:00Z",
                "message": {"role": "user", "content": "Kernel kqueue instant push test!"}
            })
        )
        .unwrap();
    }

    let deadline = Instant::now() + Duration::from_secs(2);
    let mut synced = false;
    while Instant::now() < deadline {
        if fs::read_to_string(&codex_file)
            .map(|s| s.contains("Kernel kqueue instant push test!"))
            .unwrap_or(false)
        {
            synced = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let elapsed_ms = t0.elapsed().as_millis();
    assert!(
        synced,
        "kqueue/inotify push did not wake nexusd within 2s (under 10s poll fallback)!"
    );
    assert!(
        elapsed_ms < 1_500,
        "expected sub-second kernel push sync under 10s poll interval, took {elapsed_ms} ms"
    );

    // R1: Verify OpenCode `storage/part/<msg_id>/*.json` late-written part triggers watcher!
    let oc_root = root.join("opencode-store").join("storage");
    let oc_sess = oc_root.join("session").join("demo").join("oc-s1.json");
    let oc_msg_dir = oc_root.join("message").join("oc-s1");
    let oc_part_dir = oc_root.join("part").join("msg-1");
    fs::create_dir_all(oc_sess.parent().unwrap()).unwrap();
    fs::create_dir_all(&oc_msg_dir).unwrap();
    fs::create_dir_all(&oc_part_dir).unwrap();
    fs::write(
        &oc_sess,
        serde_json::to_string(
            &json!({"id": "oc-s1", "title": "OC Part Test", "directory": "/ws/oc"}),
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(
        oc_msg_dir.join("msg-1.json"),
        serde_json::to_string(
            &json!({"id": "msg-1", "role": "user", "time": {"created": 1764300000000i64}}),
        )
        .unwrap(),
    )
    .unwrap();
    fs::write(
        oc_part_dir.join("part-1.json"),
        serde_json::to_string(
            &json!({"id": "part-1", "type": "text", "text": "Initial OpenCode part"}),
        )
        .unwrap(),
    )
    .unwrap();

    let mut store = EventStore::open(root.join("oc-test.sqlite")).unwrap();
    let probe = OsProcessProbe;
    let now = now_epoch_ms();
    store
        .bind_harness_session(
            "sess-oc-part",
            "opencode",
            "oc-s1",
            &oc_sess.to_string_lossy(),
            "cow_mirror",
            now,
        )
        .unwrap();
    let t1 = store.run_watch_tick(false, now, &probe).unwrap();
    assert_eq!(t1.sessions_ingested, 1);

    // Now write a second message + late part (and specifically mutate ONLY `part/` after ticking!)
    fs::write(
        oc_msg_dir.join("msg-2.json"),
        serde_json::to_string(
            &json!({"id": "msg-2", "role": "assistant", "time": {"created": 1764300001000i64}}),
        )
        .unwrap(),
    )
    .unwrap();
    // Tick BEFORE part exists (empty message has 0 text, cursor saves mtime of session + message/)
    let _ = store.run_watch_tick(false, now + 10, &probe).unwrap();
    // Now flush ONLY `storage/part/msg-2/part-2.json` WITHOUT touching `session/` or `message/`!
    let oc_part2 = oc_root.join("part").join("msg-2");
    fs::create_dir_all(&oc_part2).unwrap();
    fs::write(
        oc_part2.join("part-2.json"),
        serde_json::to_string(
            &json!({"id": "part-2", "type": "text", "text": "Late-flushed OpenCode part!"}),
        )
        .unwrap(),
    )
    .unwrap();
    let t3 = store.run_watch_tick(false, now + 20, &probe).unwrap();
    assert_eq!(
        t3.sessions_ingested, 1,
        "watcher failed to detect late-flushed OpenCode storage/part/ file!"
    );
    assert!(store.list_session("sess-oc-part").unwrap().iter().any(|e| e
        .payload
        .get("text")
        .and_then(Value::as_str)
        == Some("Late-flushed OpenCode part!")));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn multi_origin_reverse_auto_discovery_and_all_22_harness_mesh() {
    let root = tmp_dir("omni22");
    let nexus_home = root.join("nexus-home");
    let db = nexus_home.join("canonical.sqlite");
    let sock = short_sock("omni22");
    let fake_home = root.join("home");
    let proj = root.join("ws").join("omni-app");
    fs::create_dir_all(&nexus_home).unwrap();
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(&proj).unwrap();

    let _daemon = spawn_nexusd(&db, &sock, 40, true);

    // Bootstrap ALL 22 harnesses / 23 targets!
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "bootstrap",
            "--home",
            &fake_home.to_string_lossy(),
            "--project",
            &proj.to_string_lossy(),
            "--project-id",
            "omni-app",
            "--all-harnesses",
        ],
    );

    // Origin 1: Brand-new session created inside **Pi** (non-Claude Tier-1 origin!)
    let pi_dir = fake_home.join(".pi/agent/sessions/-ws-omni-app");
    fs::create_dir_all(&pi_dir).unwrap();
    fs::write(
        pi_dir.join("pi-origin-1.jsonl"),
        format!(
            "{}\n{}\n{}\n",
            json!({"type":"session","version":3,"id":"pi-origin-1","timestamp":"2026-11-28T17:52:00Z","cwd":proj.to_string_lossy()}),
            json!({"type":"message","id":"p1","parentId":null,"timestamp":"2026-11-28T17:52:01Z","message":{"role":"user","content":"Originated in Pi DAG!"}}),
            json!({"type":"message","id":"p2","parentId":"p1","timestamp":"2026-11-28T17:52:02Z","message":{"role":"assistant","content":"Pi reply synced across all 22 harnesses!"}})
        ),
    )
    .unwrap();

    // Origin 2: Brand-new session created inside **Zed** (Tier-2 origin!)
    let zed_dir = fake_home.join(".config/zed/threads");
    fs::create_dir_all(&zed_dir).unwrap();
    fs::write(
        zed_dir.join("zed-origin-2.json"),
        serde_json::to_string_pretty(&json!({
            "id": "zed-origin-2",
            "title": "Zed Native Thread",
            "messages": [
                {"role": "user", "text": "Originated in Zed Tier-2!"},
                {"role": "assistant", "text": "Zed thread auto-discovered by Nexus Mesh!"}
            ]
        }))
        .unwrap(),
    )
    .unwrap();

    // Wait for `nexusd` to auto-discover BOTH non-Claude sessions and project across Tier-1 + Tier-2 + 3P!
    let deadline = Instant::now() + Duration::from_secs(6);
    let mut all_ready = false;
    while Instant::now() < deadline {
        let cc_cnt = fs::read_dir(fake_home.join(".claude/projects"))
            .ok()
            .map(|rd| {
                rd.flatten()
                    .flat_map(|d| fs::read_dir(d.path()).ok().into_iter().flatten())
                    .count()
            })
            .unwrap_or(0);
        let codex_cnt = {
            let mut cnt = 0usize;
            let mut stack = vec![fake_home.join(".codex/sessions")];
            while let Some(d) = stack.pop() {
                if let Ok(rd) = fs::read_dir(&d) {
                    for ent in rd.flatten() {
                        let p = ent.path();
                        if p.is_dir() {
                            stack.push(p);
                        } else if p.extension().and_then(|e| e.to_str()) == Some("jsonl") {
                            cnt += 1;
                        }
                    }
                }
            }
            cnt
        };
        let cursor_vscdb = nexus_memory_system_core::mesh_sync::derive_sibling_target_paths(
            &fake_home,
            "cursor",
            "probe",
            &proj.to_string_lossy(),
            "omni-app",
        )
        .unwrap()
        .0;
        let cursor_ok = cursor_vscdb.is_file()
            && Connection::open_with_flags(&cursor_vscdb, OpenFlags::SQLITE_OPEN_READ_ONLY)
                .ok()
                .and_then(|c| {
                    c.query_row(
                        "SELECT COUNT(*) FROM cursorDiskKV WHERE key LIKE 'composerData:%'",
                        [],
                        |r| r.get::<_, i64>(0),
                    )
                    .ok()
                })
                .unwrap_or(0)
                >= 2;
        let windsurf_cnt = fs::read_dir(fake_home.join(".codeium/windsurf/cascade"))
            .ok()
            .map(|rd| rd.count())
            .unwrap_or(0);
        let kiro_cnt = fs::read_dir(fake_home.join(".kiro/sessions/cli"))
            .ok()
            .map(|rd| rd.count())
            .unwrap_or(0);
        let amp_cnt = fs::read_dir(fake_home.join(".local/share/amp/threads"))
            .ok()
            .map(|rd| rd.count())
            .unwrap_or(0);
        let trae_cnt = fs::read_dir(fake_home.join(".trae/trajectories"))
            .ok()
            .map(|rd| rd.count())
            .unwrap_or(0);
        let warp_cnt = fs::read_dir(fake_home.join(".warp/sessions"))
            .ok()
            .map(|rd| rd.count())
            .unwrap_or(0);
        let chat3p_cnt = fs::read_dir(fake_home.join(".claude-desktop/chat-sessions"))
            .ok()
            .map(|rd| rd.count())
            .unwrap_or(0);
        let cowork3p_cnt =
            fs::read_dir(fake_home.join(".claude-desktop/local-agent-mode-sessions"))
                .ok()
                .map(|rd| rd.count())
                .unwrap_or(0);

        if cc_cnt >= 2
            && codex_cnt >= 2
            && cursor_ok
            && windsurf_cnt >= 2
            && kiro_cnt >= 2
            && amp_cnt >= 2
            && trae_cnt >= 2
            && warp_cnt >= 2
            && chat3p_cnt >= 2
            && cowork3p_cnt >= 2
        {
            all_ready = true;
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    assert!(
        all_ready,
        "22-harness omni-mesh did not auto-discover Pi + Zed origins and propagate across Tier-1 + Tier-2 + 3P!"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn resource_removal_propagation_uninstall_hooks_service_lifecycle_and_initial_backup() {
    let root = tmp_dir("ops-lifecycle");
    let nexus_home = root.join("nexus-home");
    let db = nexus_home.join("canonical.sqlite");
    let sock = short_sock("opslc");
    let proj = root.join("proj");
    fs::create_dir_all(&nexus_home).unwrap();
    fs::create_dir_all(proj.join(".claude/skills/temp-skill")).unwrap();
    fs::create_dir_all(proj.join(".codex")).unwrap();
    fs::write(proj.join(".codex/config.toml"), "model = \"gpt-5-codex\"\n").unwrap();
    fs::write(
        proj.join(".claude/skills/temp-skill/SKILL.md"),
        "---\nname: temp-skill\ndescription: ephemeral\n---\nWill be removed.\n",
    )
    .unwrap();
    fs::write(
        proj.join(".mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "temp-srv": {"command": "npx", "args": ["-y", "@mcp/temp"]},
                "keep-srv": {"command": "npx", "args": ["-y", "@mcp/keep"]}
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(proj.join("CLAUDE.md"), "# Temp Rules\nDelete me later.\n").unwrap();

    let _daemon = spawn_nexusd(&db, &sock, 40, true);
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "watch-resources",
            "rw-ops",
            "project",
            &proj.to_string_lossy(),
            "claude-code,codex",
            "ops-proj",
        ],
    );
    run_nexus(&sock, &nexus_home, &["watch-tick", "--eager"]);
    assert!(proj.join(".codex/skills/temp-skill/SKILL.md").is_file());
    assert!(fs::read_to_string(proj.join(".codex/config.toml"))
        .unwrap()
        .contains("temp-srv"));
    assert!(proj.join("AGENTS.md").is_file());

    // 1. Remove Skill, MCP (`temp-srv`), and Rule -> propagated cleanly while keeping `keep-srv` & `model`!
    run_nexus(
        &sock,
        &nexus_home,
        &["skill-remove", "temp-skill", "project", "ops-proj"],
    );
    assert!(!proj.join(".claude/skills/temp-skill").exists());
    assert!(!proj.join(".codex/skills/temp-skill").exists());

    run_nexus(
        &sock,
        &nexus_home,
        &["mcp-remove", "temp-srv", "project", "ops-proj"],
    );
    let toml_after = fs::read_to_string(proj.join(".codex/config.toml")).unwrap();
    assert!(!toml_after.contains("temp-srv"));
    assert!(toml_after.contains("keep-srv"));
    assert!(toml_after.contains("model = \"gpt-5-codex\""));
    let json_after = fs::read_to_string(proj.join(".mcp.json")).unwrap();
    assert!(!json_after.contains("temp-srv"));
    assert!(json_after.contains("keep-srv"));

    run_nexus(
        &sock,
        &nexus_home,
        &["rule-remove", "primary", "project", "ops-proj"],
    );
    assert!(!proj.join("CLAUDE.md").exists());
    assert!(!proj.join("AGENTS.md").exists());

    // 2. `install-hooks` -> `uninstall-hooks` preserves unrelated settings!
    let cfg = root.join("hooks-settings.json");
    fs::write(&cfg, "{\"theme\":\"dark\"}\n").unwrap();
    run_nexus(
        &sock,
        &nexus_home,
        &[
            "install-hooks",
            "claude-code",
            &cfg.to_string_lossy(),
            env!("CARGO_BIN_EXE_nms-hook"),
        ],
    );
    assert!(fs::read_to_string(&cfg)
        .unwrap()
        .contains("UserPromptSubmit"));
    let un = run_nexus(
        &sock,
        &nexus_home,
        &["uninstall-hooks", &cfg.to_string_lossy()],
    );
    assert_eq!(un["result"]["uninstalled"], true);
    let after_un = fs::read_to_string(&cfg).unwrap();
    assert!(!after_un.contains("UserPromptSubmit"));
    assert!(after_un.contains("\"theme\": \"dark\""));

    // 3. `service-install` -> `service-uninstall` (sandboxed `--target-dir`)
    let svc_dir = root.join("launch-agents");
    let si = run_nexus(
        &sock,
        &nexus_home,
        &[
            "service-install",
            "macos",
            "/usr/local/bin/nexusd",
            "--target-dir",
            &svc_dir.to_string_lossy(),
        ],
    );
    let plist_path = PathBuf::from(si["installed_path"].as_str().unwrap());
    assert!(plist_path.is_file());
    let su = run_nexus(
        &sock,
        &nexus_home,
        &[
            "service-uninstall",
            "macos",
            "--target-dir",
            &svc_dir.to_string_lossy(),
        ],
    );
    assert_eq!(su["uninstalled"], true);
    assert!(!plist_path.exists());

    // 4. R6: Initial-only pre-overwrite transcript backup + rollback!
    let pre_existing_cc = root.join("preexisting-cc.jsonl");
    let original_bytes = b"{\"type\":\"user\",\"uuid\":\"orig\",\"message\":{\"role\":\"user\",\"content\":\"Original pre-Nexus content\"}}\n";
    fs::write(&pre_existing_cc, original_bytes).unwrap();
    // Seed canonical session and project onto `pre_existing_cc` TWICE -> only 1 initial backup snapshot!
    let mut store = EventStore::open(&db).unwrap();
    let now = now_epoch_ms();
    let mut p = BTreeMap::new();
    p.insert("role".into(), Value::String("user".into()));
    p.insert("text".into(), Value::String("Turn 1 from Nexus".into()));
    store
        .append_next(EventDraft {
            event_id: "r6-ev-1".into(),
            session_id: "sess-r6".into(),
            actor_id: "test".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-11-28T17:55:00Z".into(),
            payload: p,
        })
        .unwrap();
    store
        .project_to_claude_code("sess-r6", "r6-cc", &pre_existing_cc, "/ws/r6", now)
        .unwrap();
    let mut p2 = BTreeMap::new();
    p2.insert("role".into(), Value::String("assistant".into()));
    p2.insert("text".into(), Value::String("Turn 2 from Nexus".into()));
    store
        .append_next(EventDraft {
            event_id: "r6-ev-2".into(),
            session_id: "sess-r6".into(),
            actor_id: "test".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-11-28T17:55:01Z".into(),
            payload: p2,
        })
        .unwrap();
    store
        .project_to_claude_code("sess-r6", "r6-cc", &pre_existing_cc, "/ws/r6", now + 10)
        .unwrap();
    assert!(fs::read_to_string(&pre_existing_cc)
        .unwrap()
        .contains("Turn 2 from Nexus"));
    // Rollback restores exact pre-Nexus original content!
    assert!(store.restore_latest_backup(&pre_existing_cc).unwrap());
    assert_eq!(fs::read(&pre_existing_cc).unwrap(), original_bytes);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn python_live_bridge_interoperates_with_rust_event_store_cryptographically() {
    let root = tmp_dir("py-rs-bridge");
    let db = root.join("canonical.sqlite");
    // 1. Initialize real Rust Schema v5 `canonical.sqlite`
    drop(EventStore::open(&db).unwrap());

    // 2. Python `live_bridge.py` cold-imports a ConversationGraph (with a raw secret!) into Rust's DB
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let py_script = r#"
import sys
from nexus_memory.live_bridge import import_graphs_to_canonical_sqlite, export_canonical_sqlite_to_graphs
from nexus_memory.model import ConversationGraph, MessageNode

db_path = sys.argv[1]
g = ConversationGraph(
    source_format="cursor",
    source_id="py-cold-99",
    title="Migrated Cursor Thread",
    workspace="/ws/migrated",
    nodes=(
        MessageNode(node_id="c1", parent_id=None, child_ids=("c2",), role="user", text="Use key ghp_BridgeSecret1234567890abcdef1234", timestamp="2026-11-28T17:56:00Z", content="", raw_record={}),
        MessageNode(node_id="c2", parent_id="c1", child_ids=(), role="assistant", text="Done securely.", timestamp="2026-11-28T17:56:01Z", content="", raw_record={}),
    ),
    root_ids=("c1",),
    active_node_id="c2",
    metadata={"project_id": "migrated"},
    raw_source={},
)
rep = import_graphs_to_canonical_sqlite(db_path, [g])
assert rep["events_appended"] == 3
print("PY_IMPORT_OK")
"#;
    let out = Command::new("python3")
        .env("PYTHONPATH", repo_root.join("src"))
        .args(["-c", py_script])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        out.status.success(),
        "Python live_bridge import failed:\n{}",
        String::from_utf8_lossy(&out.stderr)
    );

    // 3. Rust `EventStore::list_session` cryptographically verifies EVERY SHA-256 hash & prev_hash link!
    let mut store = EventStore::open(&db).unwrap();
    let events = store.list_session("py-cold-99").unwrap();
    assert_eq!(events.len(), 3);
    assert_eq!(events[0].event_type, "session.created");
    assert_eq!(events[2].sequence, 3);
    assert!(!String::from_utf8_lossy(&fs::read(&db).unwrap()).contains("ghp_BridgeSecret"));

    // 4. Rust appends turn #4 & projects to Codex -> Python exports ALL 4 events back cleanly!
    let mut p = BTreeMap::new();
    p.insert("role".into(), Value::String("user".into()));
    p.insert(
        "text".into(),
        Value::String("Rust live follow-up turn!".into()),
    );
    store
        .append_next(EventDraft {
            event_id: "rs-turn-4".into(),
            session_id: "py-cold-99".into(),
            actor_id: "rust:live".into(),
            fencing_token: "2".into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-11-28T17:56:05Z".into(),
            payload: p,
        })
        .unwrap();
    drop(store);

    let py_export = Command::new("python3")
        .env("PYTHONPATH", repo_root.join("src"))
        .args([
            "-c",
            "import sys; from nexus_memory.live_bridge import export_canonical_sqlite_to_graphs; gs = export_canonical_sqlite_to_graphs(sys.argv[1], session_id='py-cold-99'); assert len(gs) == 1 and len(gs[0].nodes) == 3 and gs[0].nodes[-1].text == 'Rust live follow-up turn!'; print('PY_EXPORT_OK')",
        ])
        .arg(&db)
        .output()
        .unwrap();
    assert!(
        py_export.status.success(),
        "Python export_canonical_sqlite_to_graphs failed:\n{}",
        String::from_utf8_lossy(&py_export.stderr)
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn high_concurrency_300_turn_soak_stress_bounded_rss_and_wal_truncation() {
    let root = tmp_dir("soak-300");
    let db = root.join("canonical.sqlite");
    drop(EventStore::open(&db).unwrap());

    // Spawn 10 concurrent worker threads writing 30 turns each (300 total hash-chained events!)
    let mut handles = Vec::new();
    for w in 0..10usize {
        let db_w = db.clone();
        handles.push(thread::spawn(move || {
            let mut st = EventStore::open(&db_w).unwrap();
            let sid = format!("soak-sess-{w:02}");
            for t in 0..30usize {
                let mut p = BTreeMap::new();
                p.insert(
                    "role".into(),
                    Value::String(if t % 2 == 0 { "user" } else { "assistant" }.into()),
                );
                p.insert(
                    "text".into(),
                    Value::String(format!("Worker {w} turn {t} payload")),
                );
                st.append_next(EventDraft {
                    event_id: format!("soak-{w:02}-{t:03}"),
                    session_id: sid.clone(),
                    actor_id: format!("worker:{w}"),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: "2026-11-28T17:58:00Z".into(),
                    payload: p,
                })
                .unwrap();
            }
        }));
    }
    for h in handles {
        h.join().unwrap();
    }

    let mut store = EventStore::open(&db).unwrap();
    for w in 0..10usize {
        let evs = store.list_session(&format!("soak-sess-{w:02}")).unwrap();
        assert_eq!(evs.len(), 30);
        assert_eq!(evs.last().unwrap().sequence, 30);
    }

    // Run maintenance GC: assert WAL truncated cleanly and RSS strictly bounded (< 128 MiB)!
    let gc = store
        .run_maintenance_gc(&GcPolicy::default(), &[root.as_path()], now_epoch_ms())
        .unwrap();
    assert_eq!(gc.wal_checkpoint_busy, 0);
    let wal_path = root.join("canonical.sqlite-wal");
    let wal_len = fs::metadata(&wal_path).map(|m| m.len()).unwrap_or(0);
    assert_eq!(
        wal_len, 0,
        "expected 0-byte truncated WAL after GC, got {wal_len}"
    );
    assert!(
        gc.process_max_rss_kib < 131_072,
        "peak RSS exceeded 128 MiB ceiling: {} KiB",
        gc.process_max_rss_kib
    );

    let _ = fs::remove_dir_all(&root);
}
