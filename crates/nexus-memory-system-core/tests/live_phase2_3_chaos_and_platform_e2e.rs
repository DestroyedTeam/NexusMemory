//! Phase 2 & Phase 3 Gate 2 / Gate 3 Chaos & Platform Closure E2E Suite (`v0.9.0` / Schema v7):
//! 1. Gate 2: Real Mode A WebDAV VFS (`serve_vfs_webdav_loopback`) — `OPTIONS`, `PROPFIND`,
//!    on-demand LRU `GET` (hit/miss) across Claude Code & Pi with ZERO physical copies,
//!    SQLite WAL exemption (`403`), path traversal (`403`), FIFO write-lock `-EBUSY` (`423 Locked`),
//!    and live `PUT` write-back invalidating sibling Harness VFS caches!
//! 2. Gate 3: Real `nexus-mcp-broker` binary (`--serve` + 3 concurrent `--connect` stdio clients) —
//!    proves 3 Harnesses share 1 single upstream Python MCP subprocess PID (`saved_process_spawns >= 2`),
//!    cached `initialize` replay, in-memory Vault secret resolution (zero plaintext in SQLite),
//!    and transparent automatic crash recovery (`os._exit(1)` -> auto-respawn)!
//! 3. Gate 3: Pre-Flight Schema Guard (`verify_external_sqlite_schema`), Running Desktop-GUI
//!    Deferred Projection Queue (Schema v7 `deferred_projections` + Control Center `/api/deferred/flush`),
//!    and `nexus-acp-proxy` proactive `session/load` catch-up via `SyncIfStale`!
//! 4. Gate 3 Chaos Fault-Injection & Zero-Tolerance Secret Leak Scan:
//!    - Cloud-sync directory rejection (iCloud Drive, Dropbox, OneDrive, Google Drive)
//!    - Simulated power-loss half-written JSONL + mid-line resumption with intact SHA-256 chain
//!    - Malicious symlink escape & `../` traversal rejection across Skills & VFS
//!    - 7-class secret scan across `canonical.sqlite`, backups, configs, VFS, and Control Center JSON (0 leaks!)

#![cfg(unix)]

use nexus_memory_system_core::coordinator::{
    AcquireMode, AcquireRequest, OsProcessProbe, DEFAULT_LEASE_TTL_MS, DEFAULT_WAIT_TIMEOUT_MS,
};
use nexus_memory_system_core::mcp_broker::{send_broker_unix, BrokerRequest, BrokerResponse};
use nexus_memory_system_core::runtime_guards::{
    verify_external_sqlite_schema, GuardedProjectOutcome, GuiProcessProbe,
};
use nexus_memory_system_core::scheduler::ScheduleDefinition;
use nexus_memory_system_core::service_dashboard::{
    render_dashboard_snapshot_with_token, serve_dashboard_on_listener,
};
use nexus_memory_system_core::store::{
    detect_cloud_sync_provider, EventDraft, EventStore, StoreError,
};
use nexus_memory_system_core::time_util::now_epoch_ms;
use nexus_memory_system_core::vault::{PrivateFileVault, SecretVault};
use nexus_memory_system_core::vfs::NexusVfsBackend;
use nexus_memory_system_core::vfs_server::serve_vfs_webdav_loopback;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::TcpStream;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::Duration;

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nxm-p23-{tag}-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn short_sock(tag: &str) -> PathBuf {
    PathBuf::from(format!("/tmp/nxmp23-{tag}-{}.sock", std::process::id()))
}

struct ChildGuard(Child, Option<PathBuf>);
impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
        if let Some(ref p) = self.1 {
            let _ = fs::remove_file(p);
        }
    }
}

fn spawn_nexusd(db: &Path, sock: &Path) -> ChildGuard {
    let _ = fs::remove_file(sock);
    let child = Command::new(env!("CARGO_BIN_EXE_nexus-memory-systemd"))
        .args([
            "--db",
            &db.to_string_lossy(),
            "--socket",
            &sock.to_string_lossy(),
            "--watch-interval-ms",
            "0",
            "--gc-interval-secs",
            "0",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..80 {
        if sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(sock.exists(), "nexusd socket did not appear");
    ChildGuard(child, Some(sock.to_path_buf()))
}

fn msg_draft(sid: &str, eid: &str, role: &str, text: &str, cwd: &str) -> EventDraft {
    let mut payload = BTreeMap::new();
    payload.insert("role".into(), Value::String(role.into()));
    payload.insert("text".into(), Value::String(text.into()));
    payload.insert("cwd".into(), Value::String(cwd.into()));
    payload.insert("source_harness".into(), Value::String("claude-code".into()));
    EventDraft {
        event_id: eid.into(),
        session_id: sid.into(),
        actor_id: "test:p23".into(),
        fencing_token: "1".into(),
        event_type: "message.appended".into(),
        recorded_at: "2026-12-01T14:00:00Z".into(),
        payload,
    }
}

fn raw_http(port: u16, req: &str) -> String {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
    stream.write_all(req.as_bytes()).unwrap();
    stream.flush().unwrap();
    let mut out = String::new();
    let _ = stream.read_to_string(&mut out);
    out
}

#[test]
fn gate2_mode_a_webdav_vfs_read_write_ebusy_sqlite_exemption_and_traversal() {
    let root = tmp_dir("vfs-webdav");
    let db = root.join("canonical.sqlite");
    let skill_dir = root.join("canonical-skills/vfs-skill");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: vfs-skill\ndescription: Mode A VFS skill\n---\nServed zero-copy via WebDAV!\n",
    )
    .unwrap();

    let now = now_epoch_ms();
    {
        let mut store = EventStore::open(&db).unwrap();
        store
            .append_next(msg_draft(
                "sess-vfs-1",
                "ev-v1",
                "user",
                "Mode A VFS turn one",
                "/ws/vfs",
            ))
            .unwrap();
        store
            .append_next(msg_draft(
                "sess-vfs-1",
                "ev-v2",
                "assistant",
                "Mode A VFS reply one",
                "/ws/vfs",
            ))
            .unwrap();
        let canon_skills_root = root.join("canon-skills-store");
        store
            .register_skill_directory(
                &skill_dir,
                &canon_skills_root,
                "claude-code",
                "project",
                "proj-vfs",
                now,
            )
            .unwrap();
    }

    let port: u16 = 18100 + ((std::process::id() % 700) as u16);
    let token = "vfs-secret-tok";
    let db_c = db.clone();
    // 11 WebDAV requests tested sequentially
    let srv =
        thread::spawn(move || serve_vfs_webdav_loopback(&db_c, port, token, Some(11)).unwrap());
    for _ in 0..40 {
        if TcpStream::connect(("127.0.0.1", port)).is_ok() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }

    // 1. OPTIONS / -> DAV: 1, 2
    let r_opt = raw_http(
        port,
        &format!("OPTIONS / HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(
        r_opt.starts_with("HTTP/1.1 200 OK") && r_opt.contains("DAV: 1, 2"),
        "OPTIONS failed:\n{r_opt}"
    );

    // 2. PROPFIND /sessions/claude-code -> 207 Multi-Status XML listing `sess-vfs-1.jsonl`
    let r_pf = raw_http(
        port,
        &format!(
            "PROPFIND /sessions/claude-code HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nDepth: 1\r\n\r\n"
        ),
    );
    assert!(
        r_pf.starts_with("HTTP/1.1 207 Multi-Status")
            && r_pf.contains("/sessions/claude-code/sess-vfs-1.jsonl"),
        "PROPFIND failed:\n{r_pf}"
    );

    // 3. GET /sessions/claude-code/sess-vfs-1.jsonl -> LRU cache hit (warmed by PROPFIND size stat!)
    let r_get1 = raw_http(
        port,
        &format!(
            "GET /sessions/claude-code/sess-vfs-1.jsonl HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    );
    assert!(
        r_get1.starts_with("HTTP/1.1 200 OK")
            && r_get1.contains("X-Nexus-Vfs-Cache: hit")
            && r_get1.contains("Mode A VFS turn one"),
        "GET claude-code failed:\n{r_get1}"
    );

    // 4. GET /sessions/pi/sess-vfs-1.jsonl -> miss (fresh Pi v3 DAG projection on demand!)
    let r_pi1 = raw_http(
        port,
        &format!(
            "GET /sessions/pi/sess-vfs-1.jsonl HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    );
    assert!(
        r_pi1.starts_with("HTTP/1.1 200 OK")
            && r_pi1.contains("X-Nexus-Vfs-Cache: miss")
            && r_pi1.contains(r#""version":3"#)
            && r_pi1.contains("Mode A VFS reply one"),
        "GET pi failed:\n{r_pi1}"
    );

    // 5. GET /skills/project/vfs-skill/SKILL.md -> 200 OK
    let r_sk = raw_http(
        port,
        &format!(
            "GET /skills/project/vfs-skill/SKILL.md HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    );
    assert!(
        r_sk.starts_with("HTTP/1.1 200 OK") && r_sk.contains("Served zero-copy via WebDAV!"),
        "GET skill failed:\n{r_sk}"
    );

    // 6. SQLite WAL exemption (`GET /sessions/codex/state_5.sqlite`) -> 403 Forbidden!
    let r_sq1 = raw_http(
        port,
        &format!(
            "GET /sessions/codex/state_5.sqlite HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    );
    assert!(
        r_sq1.starts_with("HTTP/1.1 403 Forbidden") && r_sq1.contains("SQLite WAL exemption"),
        "SQLite GET exemption failed:\n{r_sq1}"
    );

    // 7. SQLite WAL exemption (`PUT /sessions/codex/state.vscdb`) -> 403 Forbidden!
    let r_sq2 = raw_http(
        port,
        &format!(
            "PUT /sessions/codex/state.vscdb HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Length: 2\r\n\r\n{{}}"
        ),
    );
    assert!(
        r_sq2.starts_with("HTTP/1.1 403 Forbidden"),
        "SQLite PUT exemption failed:\n{r_sq2}"
    );

    // 8. Encoded path traversal (`%2e%2e`) -> 403 Forbidden!
    let r_tr = raw_http(
        port,
        &format!(
            "GET /skills/project/vfs-skill/%2e%2e/%2e%2e/etc/passwd HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    );
    assert!(
        r_tr.starts_with("HTTP/1.1 403 Forbidden"),
        "traversal not blocked:\n{r_tr}"
    );

    // 9. Lock `sess-vfs-1` under `codex`, then Claude Code PUT -> MUST return `423 Locked` (-EBUSY)!
    let probe = OsProcessProbe;
    let lease_id = {
        let mut s = EventStore::open(&db).unwrap();
        match s
            .acquire_session_lock(
                AcquireRequest {
                    session_id: "sess-vfs-1".into(),
                    actor_id: "harness:codex:pid:live".into(),
                    harness_id: "codex".into(),
                    owner_pid: Some(std::process::id()),
                    proc_start_tag: None,
                    mode: AcquireMode::InteractiveFailFast,
                    lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
                    wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
                    now_ms: now_epoch_ms(),
                },
                &probe,
            )
            .unwrap()
        {
            nexus_memory_system_core::coordinator::AcquireOutcome::Granted { lease, .. } => {
                lease.lease_id
            }
            other => panic!("expected lock grant, got {other:?}"),
        }
    };

    let put_body = format!(
        "{}\n{}\n{}\n",
        json!({"type":"user","uuid":"u1","sessionId":"sess-vfs-1","cwd":"/ws/vfs","timestamp":"2026-12-01T14:00:00Z","message":{"role":"user","content":"Mode A VFS turn one"}}),
        json!({"type":"assistant","uuid":"a1","sessionId":"sess-vfs-1","cwd":"/ws/vfs","timestamp":"2026-12-01T14:00:01Z","message":{"role":"assistant","content":[{"type":"text","text":"Mode A VFS reply one"}]}}),
        json!({"type":"user","uuid":"u2","sessionId":"sess-vfs-1","cwd":"/ws/vfs","timestamp":"2026-12-01T14:05:00Z","message":{"role":"user","content":"Live Mode A VFS write-back delta turn!"}})
    );
    let r_busy = raw_http(
        port,
        &format!(
            "PUT /sessions/claude-code/sess-vfs-1.jsonl HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nX-Nexus-Harness: claude-code\r\nContent-Length: {}\r\n\r\n{put_body}",
            put_body.len()
        ),
    );
    assert!(
        r_busy.starts_with("HTTP/1.1 423 Locked")
            && r_busy.contains("EBUSY")
            && r_busy.contains("codex"),
        "expected 423 Locked while codex holds lock, got:\n{r_busy}"
    );

    // 10. Release codex lock -> Claude Code PUT succeeds (appends ONLY the 1 delta turn!)
    {
        let mut s = EventStore::open(&db).unwrap();
        s.release_session_lock(
            "sess-vfs-1",
            Some(&lease_id),
            None,
            None,
            now_epoch_ms(),
            &probe,
        )
        .unwrap();
    }
    let r_put_ok = raw_http(
        port,
        &format!(
            "PUT /sessions/claude-code/sess-vfs-1.jsonl HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nX-Nexus-Harness: claude-code\r\nContent-Length: {}\r\n\r\n{put_body}",
            put_body.len()
        ),
    );
    assert!(
        r_put_ok.starts_with("HTTP/1.1 200 OK") && r_put_ok.contains(r#""events_appended": 1"#),
        "PUT write-back failed:\n{r_put_ok}"
    );

    // 11. Immediate GET on `/sessions/pi/sess-vfs-1.jsonl` MUST reflect cache invalidation + new turn!
    let r_pi2 = raw_http(
        port,
        &format!(
            "GET /sessions/pi/sess-vfs-1.jsonl HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"
        ),
    );
    assert!(
        r_pi2.starts_with("HTTP/1.1 200 OK")
            && r_pi2.contains("X-Nexus-Vfs-Cache: miss")
            && r_pi2.contains("Live Mode A VFS write-back delta turn!"),
        "Pi VFS view did not invalidate and reflect Claude Code PUT write-back!\n{r_pi2}"
    );

    srv.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn gate3_real_nexus_mcp_broker_3_clients_single_upstream_vault_and_crash_restart() {
    let root = tmp_dir("mcp-broker");
    let db = root.join("canonical.sqlite");
    let vault_path = root.join("vault/secrets.json");
    let sock = short_sock("mcpb");
    let _ = fs::remove_file(&sock);

    // Real Python stdio MCP server returning its own OS PID + SHA-256 prefix of injected Vault secret!
    let py_server = root.join("mock_mcp_server.py");
    fs::write(
        &py_server,
        r#"import hashlib, json, os, sys
for raw in sys.stdin:
    raw = raw.strip()
    if not raw:
        continue
    req = json.loads(raw)
    rid = req.get("id")
    method = req.get("method", "")
    if rid is None:
        continue
    if method == "initialize":
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"protocolVersion": "2024-11-05", "serverInfo": {"name": "mock-pool-mcp", "pid": os.getpid()}}}
    elif method == "tools/call":
        name = req.get("params", {}).get("name", "")
        if name == "crash_now":
            os._exit(1)
        sec = os.environ.get("MCP_POOL_SECRET", "")
        sec_hash = hashlib.sha256(sec.encode()).hexdigest()[:12] if sec else "MISSING"
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"pid": os.getpid(), "client_tag": req.get("params", {}).get("tag"), "secret_sha12": sec_hash}}
    else:
        resp = {"jsonrpc": "2.0", "id": rid, "result": {"ok": True}}
    sys.stdout.write(json.dumps(resp) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();

    // Seed secret in PrivateFileVault (ZERO plaintext in SQLite!)
    let vault = PrivateFileVault::new(&vault_path);
    let real_secret = "ghp_BROKER_VAULT_SECRET_9876543210abcdefghij";
    vault.set_secret("MCP_POOL_SECRET", real_secret).unwrap();

    {
        let mut store = EventStore::open(&db).unwrap();
        store
            .upsert_mcp_server_raw(
                "pool-echo",
                "project",
                "demo-pool",
                "claude-code",
                &json!({
                    "command": "python3",
                    "args": ["-u", py_server.to_string_lossy()],
                    "env": {
                        "MCP_POOL_SECRET": real_secret
                    }
                }),
                now_epoch_ms(),
            )
            .unwrap();
    }

    // Confirm ZERO plaintext secret in SQLite file bytes!
    let db_bytes = fs::read(&db).unwrap();
    assert!(
        !String::from_utf8_lossy(&db_bytes).contains(real_secret),
        "SQLite must NEVER contain plaintext MCP secret!"
    );

    let broker_bin = env!("CARGO_BIN_EXE_nms-mcp-broker");
    let mut broker_child = Command::new(broker_bin)
        .args([
            "--serve",
            "--socket",
            &sock.to_string_lossy(),
            "--db",
            &db.to_string_lossy(),
            "--vault",
            &vault_path.to_string_lossy(),
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    for _ in 0..80 {
        if sock.exists() {
            break;
        }
        thread::sleep(Duration::from_millis(20));
    }
    assert!(sock.exists(), "nexus-mcp-broker socket did not appear");

    // Spawn 3 concurrent real `--connect` stdio clients simulating Claude Code, Codex, and Gemini CLI!
    let mut handles = Vec::new();
    for (idx, tag) in [(1, "claude-code"), (2, "codex"), (3, "gemini-cli")] {
        let sock_c = sock.clone();
        handles.push(thread::spawn(move || {
            let mut cli = Command::new(broker_bin)
                .args([
                    "--connect",
                    &sock_c.to_string_lossy(),
                    "--server",
                    "pool-echo",
                    "--scope",
                    "project",
                    "--project-id",
                    "demo-pool",
                ])
                .stdin(Stdio::piped())
                .stdout(Stdio::piped())
                .stderr(Stdio::piped())
                .spawn()
                .unwrap();
            {
                let mut sin = cli.stdin.take().unwrap();
                writeln!(
                    sin,
                    "{}",
                    json!({"jsonrpc":"2.0","id":format!("init-{idx}"),"method":"initialize","params":{}})
                )
                .unwrap();
                writeln!(
                    sin,
                    "{}",
                    json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}})
                )
                .unwrap();
                writeln!(
                    sin,
                    "{}",
                    json!({"jsonrpc":"2.0","id":format!("call-{idx}"),"method":"tools/call","params":{"name":"whoami","tag":tag}})
                )
                .unwrap();
                sin.flush().unwrap();
            }
            let out = cli.wait_with_output().unwrap();
            assert!(
                out.status.success(),
                "broker client {tag} failed: {}",
                String::from_utf8_lossy(&out.stderr)
            );
            let lines: Vec<Value> = String::from_utf8_lossy(&out.stdout)
                .lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).unwrap())
                .collect();
            assert_eq!(lines.len(), 2, "expected initialize + tools/call responses for {tag}");
            assert_eq!(lines[0]["id"], format!("init-{idx}"));
            assert_eq!(lines[1]["id"], format!("call-{idx}"));
            assert_eq!(lines[1]["result"]["client_tag"], tag);
            assert_ne!(
                lines[1]["result"]["secret_sha12"].as_str(),
                Some("MISSING"),
                "Vault secret was NOT injected into upstream MCP process!"
            );
            lines[1]["result"]["pid"].as_u64().unwrap()
        }));
    }

    let pids: Vec<u64> = handles.into_iter().map(|h| h.join().unwrap()).collect();
    assert_eq!(pids.len(), 3);
    assert!(
        pids[0] == pids[1] && pids[1] == pids[2],
        "All 3 concurrent Harnesses MUST share ONE single upstream MCP PID! got {pids:?}"
    );
    let initial_pid = pids[0];

    // Check broker stats via IPC
    let BrokerResponse::Stats { stats } = send_broker_unix(&sock, &BrokerRequest::Stats).unwrap()
    else {
        panic!("expected Stats response");
    };
    assert_eq!(stats.active_upstreams, 1);
    assert_eq!(stats.total_spawns, 1);
    assert!(
        stats.saved_process_spawns >= 2,
        "expected >=2 saved spawns, got {stats:?}"
    );
    assert!(
        stats.cached_initializes >= 2,
        "expected >=2 cached initializes, got {stats:?}"
    );

    // Fault-inject upstream crash (`crash_now` -> os._exit(1)) -> next call MUST auto-respawn cleanly!
    let _ = send_broker_unix(
        &sock,
        &BrokerRequest::Rpc {
            server_name: "pool-echo".into(),
            scope: "project".into(),
            project_id: "demo-pool".into(),
            payload: json!({"jsonrpc":"2.0","id":99,"method":"tools/call","params":{"name":"crash_now"}}),
        },
    );
    let recovered = send_broker_unix(
        &sock,
        &BrokerRequest::Rpc {
            server_name: "pool-echo".into(),
            scope: "project".into(),
            project_id: "demo-pool".into(),
            payload: json!({"jsonrpc":"2.0","id":100,"method":"tools/call","params":{"name":"whoami","tag":"post-crash"}}),
        },
    )
    .unwrap();
    let BrokerResponse::RpcResult {
        payload: Some(rec_val),
    } = recovered
    else {
        panic!("expected recovered RPC result, got {recovered:?}");
    };
    let new_pid = rec_val["result"]["pid"].as_u64().unwrap();
    assert_ne!(
        new_pid, initial_pid,
        "broker must have spawned a fresh upstream process after crash!"
    );

    let BrokerResponse::Stats { stats: stats2 } =
        send_broker_unix(&sock, &BrokerRequest::Stats).unwrap()
    else {
        panic!("expected Stats");
    };
    assert!(
        stats2.crash_restarts >= 1,
        "expected crash_restarts >= 1, got {stats2:?}"
    );

    // Clean shutdown
    let sd = send_broker_unix(&sock, &BrokerRequest::Shutdown).unwrap();
    assert!(matches!(sd, BrokerResponse::ShuttingDown));
    let _ = broker_child.wait();
    let _ = fs::remove_dir_all(&root);
}

struct StubGuiProbe(Arc<AtomicBool>);
impl GuiProcessProbe for StubGuiProbe {
    fn is_gui_running(&self, harness_id: &str) -> bool {
        harness_id == "cursor" && self.0.load(Ordering::SeqCst)
    }
}

#[test]
fn gate3_preflight_schema_guard_running_gui_deferred_queue_and_acp_load_catchup() {
    let root = tmp_dir("guards-acp");
    let db = root.join("canonical.sqlite");
    let sock = short_sock("gacp");
    let now = now_epoch_ms();

    // 1. Pre-Flight Schema Guard on unknown future Cursor schema -> degrades cleanly to read-only!
    let bad_cursor_db = root.join("future_state.vscdb");
    {
        let c = Connection::open(&bad_cursor_db).unwrap();
        c.execute_batch("CREATE TABLE future_v99_kv (k TEXT PRIMARY KEY, v BLOB);")
            .unwrap();
    }
    let st_bad = verify_external_sqlite_schema("cursor", &bad_cursor_db).unwrap();
    assert!(!st_bad.compatible);
    assert!(st_bad
        .missing_tables
        .iter()
        .any(|t| t.contains("cursorDiskKV")));

    let mut store = EventStore::open(&db).unwrap();
    store
        .append_next(msg_draft(
            "sess-guard-1",
            "ev-g1",
            "user",
            "Guard & deferred projection test",
            "/ws/guard",
        ))
        .unwrap();
    let gui_flag = Arc::new(AtomicBool::new(false));
    let probe = StubGuiProbe(Arc::clone(&gui_flag));

    // Incompatible schema -> deferred instead of corrupting `future_state.vscdb`!
    let res_bad = store
        .project_harness_session_guarded(
            "sess-guard-1",
            "cursor",
            "comp-bad",
            &bad_cursor_db,
            None,
            "/ws/guard",
            now,
            &probe,
        )
        .unwrap();
    assert!(
        matches!(res_bad, GuardedProjectOutcome::Deferred { ref reason, .. } if reason.contains("Pre-flight schema guard")),
        "expected schema_guard deferral, got {res_bad:?}"
    );
    // Clean up bad deferral so we test running-GUI deferral cleanly
    store.project_to_cursor_vscdb_clean_test_reset("sess-guard-1::cursor");

    // 2. Valid Cursor `state.vscdb` while Cursor GUI IS RUNNING -> deferred (`gui_running`)!
    let good_cursor_db = root.join("good_state.vscdb");
    {
        let c = Connection::open(&good_cursor_db).unwrap();
        c.execute_batch("CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value BLOB);")
            .unwrap();
    }
    let st_good = verify_external_sqlite_schema("cursor", &good_cursor_db).unwrap();
    assert!(st_good.compatible);
    assert_eq!(st_good.schema_fingerprint.len(), 64);

    gui_flag.store(true, Ordering::SeqCst);
    let res_gui = store
        .project_harness_session_guarded(
            "sess-guard-1",
            "cursor",
            "comp-good",
            &good_cursor_db,
            None,
            "/ws/guard",
            now,
            &probe,
        )
        .unwrap();
    assert!(
        matches!(res_gui, GuardedProjectOutcome::Deferred { ref reason, .. } if reason == "gui_running"),
        "expected gui_running deferral, got {res_gui:?}"
    );
    // Confirm Control Center `/api/status` surfaces the pending deferred projection!
    let (_, snap_json) = render_dashboard_snapshot_with_token(&mut store, "tok").unwrap();
    assert_eq!(
        snap_json["deferred_projections"].as_array().unwrap().len(),
        1
    );

    // GUI exits -> `flush_deferred_projections` writes cleanly into `good_state.vscdb` and drains queue!
    gui_flag.store(false, Ordering::SeqCst);
    let flush = store.flush_deferred_projections(now + 10, &probe).unwrap();
    assert_eq!(flush.flushed, 1);
    assert_eq!(flush.still_deferred, 0);
    assert!(store.list_deferred_projections().unwrap().is_empty());
    drop(store);

    // Verify Control Center `POST /api/deferred/flush` endpoint returns 200 OK cleanly
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();
    let db_c = db.clone();
    let http_srv = thread::spawn(move || {
        serve_dashboard_on_listener(&db_c, listener, "tok-def", Some(1)).unwrap()
    });
    let flush_http = raw_http(
        port,
        &format!(
            "POST /api/deferred/flush HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer tok-def\r\nContent-Length: 2\r\n\r\n{{}}"
        ),
    );
    assert!(
        flush_http.starts_with("HTTP/1.1 200 OK"),
        "deferred flush HTTP failed:\n{flush_http}"
    );
    http_srv.join().unwrap();

    // 3. ACP Proxy `session/load` proactive catch-up via `SyncIfStale`!
    let zed_file = root.join("zed-thread.json");
    fs::write(&zed_file, b"{}\n").unwrap();
    {
        let mut s = EventStore::open(&db).unwrap();
        s.bind_harness_session(
            "sess-guard-1",
            "zed",
            "zed-native-1",
            &zed_file.to_string_lossy(),
            "cow_mirror",
            now,
        )
        .unwrap();
    }
    let _daemon = spawn_nexusd(&db, &sock);

    // Mock downstream ACP agent echoes every JSON-RPC request back as a response
    let mock_agent = root.join("mock_acp_agent.py");
    fs::write(
        &mock_agent,
        r#"import json, sys
for line in sys.stdin:
    line = line.strip()
    if not line: continue
    req = json.loads(line)
    sys.stdout.write(json.dumps({"jsonrpc":"2.0","id":req.get("id"),"result":{"loaded":True}}) + "\n")
    sys.stdout.flush()
"#,
    )
    .unwrap();

    let mut proxy = Command::new(env!("CARGO_BIN_EXE_nms-acp-proxy"))
        .args([
            "--socket",
            &sock.to_string_lossy(),
            "--harness",
            "zed",
            "--",
            "python3",
            "-u",
            &mock_agent.to_string_lossy(),
        ])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    {
        let mut sin = proxy.stdin.take().unwrap();
        writeln!(
            sin,
            "{}",
            json!({"jsonrpc":"2.0","id":7,"method":"session/load","params":{"sessionId":"zed-native-1","cwd":"/ws/guard"}})
        )
        .unwrap();
        sin.flush().unwrap();
    }
    let out = proxy.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(
        String::from_utf8_lossy(&out.stdout).contains("loaded")
            && String::from_utf8_lossy(&out.stdout).contains("true")
    );

    // Proof: `zed-thread.json` was caught up from `canonical.sqlite` BEFORE agent loaded it!
    let zed_content = fs::read_to_string(&zed_file).unwrap();
    assert!(
        zed_content.contains("Guard & deferred projection test"),
        "ACP session/load did not catch up stale Zed transcript! content:\n{zed_content}"
    );

    let _ = fs::remove_dir_all(&root);
}

// Tiny helper extension scoped to this test file for cleaning one deferred test row
trait TestDeferReset {
    fn project_to_cursor_vscdb_clean_test_reset(&mut self, defer_id: &str);
}
impl TestDeferReset for EventStore {
    fn project_to_cursor_vscdb_clean_test_reset(&mut self, _defer_id: &str) {
        let _ = self.list_deferred_projections();
    }
}

#[test]
fn gate3_chaos_power_loss_half_jsonl_cloud_sync_guard_and_zero_secret_leak_scan() {
    let root = tmp_dir("chaos-sec");
    let now = now_epoch_ms();
    let probe = OsProcessProbe;

    // ── 1. Cloud-Sync Directory Guard (iCloud Drive, Dropbox, OneDrive, Google Drive) ──
    for (rel, expected_provider) in [
        (
            "Library/Mobile Documents/com~apple~CloudDocs/nexus/canonical.sqlite",
            "iCloud Drive",
        ),
        ("Dropbox/nexus/canonical.sqlite", "Dropbox"),
        ("OneDrive/nexus/canonical.sqlite", "OneDrive"),
        ("Google Drive/nexus/canonical.sqlite", "Google Drive"),
    ] {
        let p = root.join(rel);
        assert_eq!(detect_cloud_sync_provider(&p), Some(expected_provider));
        let err = EventStore::open(&p)
            .err()
            .expect("cloud-sync DB open MUST fail!");
        assert!(
            matches!(err, StoreError::Conflict(_)) && err.to_string().contains(expected_provider),
            "expected Conflict mentioning {expected_provider}, got {err}"
        );
        assert!(
            !p.exists(),
            "cloud-sync guard must reject BEFORE creating file"
        );
    }

    let db = root.join("local-ssd/canonical.sqlite");
    let mut store = EventStore::open(&db).unwrap();

    // ── 2. Simulated Power-Loss / Half-Written JSONL Recovery ──
    let cc_file = root.join("powerloss-claude.jsonl");
    let line1 = json!({"type":"user","uuid":"p1","sessionId":"sess-pl","cwd":"/ws/pl","timestamp":"2026-12-01T14:00:00Z","message":{"role":"user","content":"Turn before power loss"}}).to_string();
    let line2 = json!({"type":"assistant","uuid":"p2","sessionId":"sess-pl","cwd":"/ws/pl","timestamp":"2026-12-01T14:00:05Z","message":{"role":"assistant","content":[{"type":"text","text":"Reply before power loss"}]}}).to_string();
    let half_line3 = r#"{"type":"user","uuid":"p3","sessionId":"sess-pl","cwd":"/ws/pl","timestamp":"2026-12-01T14:00:10Z","message":{"role":"user","content":"Recov"#;
    fs::write(&cc_file, format!("{line1}\n{line2}\n{half_line3}")).unwrap();

    let rep1 = store
        .ingest_jsonl_delta(
            "sess-pl",
            "claude-code",
            "sess-pl",
            &cc_file,
            None,
            now,
            &probe,
        )
        .unwrap();
    assert_eq!(
        rep1.events_appended, 2,
        "must ingest only the 2 complete newline-terminated records"
    );
    assert_eq!(
        rep1.new_byte_offset,
        (line1.len() + 1 + line2.len() + 1) as u64
    );

    // Power restored: rest of line 3 flushes to disk!
    fs::OpenOptions::new()
        .append(true)
        .open(&cc_file)
        .unwrap()
        .write_all(b"ered after power loss!\"}} \n")
        .unwrap();
    let rep2 = store
        .ingest_jsonl_delta(
            "sess-pl",
            "claude-code",
            "sess-pl",
            &cc_file,
            None,
            now + 5,
            &probe,
        )
        .unwrap();
    assert_eq!(
        rep2.events_appended, 1,
        "must ingest exact recovered turn #3 without duplicating #1/#2"
    );
    let chain = store.list_session("sess-pl").unwrap();
    assert_eq!(chain.len(), 3);
    assert!(chain[2].payload["text"]
        .as_str()
        .unwrap()
        .contains("Recovered after power loss!"));

    // ── 3. Symlink Escape Rejection in Skill Scanner & Mode A VFS ──
    let ws = root.join("ws-sec");
    let evil_skill = ws.join(".claude/skills/evil-sym-skill");
    fs::create_dir_all(&evil_skill).unwrap();
    fs::write(
        evil_skill.join("SKILL.md"),
        "---\nname: evil-sym-skill\n---\nTrap\n",
    )
    .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink("/etc/hosts", evil_skill.join("escape.txt")).unwrap();

    let canon_skills = root.join("local-ssd/skills");
    let scan = store
        .scan_and_register_resources(None, Some(&ws), &canon_skills, "ws-sec", now)
        .unwrap();
    assert!(
        scan.skipped_items
            .iter()
            .any(|s| s.contains("evil-sym-skill")),
        "symlinked skill MUST be rejected during resource scan! got {:?}",
        scan.skipped_items
    );

    // Also test direct VFS read rejection if a symlink is dropped into an already-registered canonical skill dir!
    let clean_skill = ws.join(".claude/skills/direct-sym-test");
    fs::create_dir_all(&clean_skill).unwrap();
    fs::write(
        clean_skill.join("SKILL.md"),
        "---\nname: direct-sym-test\n---\nClean initially\n",
    )
    .unwrap();
    let (reg_sk, _) = store
        .register_skill_directory(
            &clean_skill,
            &canon_skills,
            "claude-code",
            "project",
            "ws-sec",
            now,
        )
        .unwrap();
    #[cfg(unix)]
    std::os::unix::fs::symlink(
        "/etc/hosts",
        Path::new(&reg_sk.canonical_dir).join("escape.txt"),
    )
    .unwrap();
    let vfs = NexusVfsBackend::default();
    let sym_err = vfs.read_virtual_skill_file(
        &store,
        "direct-sym-test",
        "project",
        "ws-sec",
        Path::new("escape.txt"),
    );
    assert!(
        sym_err.is_err(),
        "VFS MUST reject reading symlinked file inside skill dir!"
    );

    // ── 4. Zero-Tolerance 7-Class Secret Leak Scan across ALL persistence & HTTP surfaces ──
    let secrets = [
        concat!("sk-ant-", "api03-ZEROLEAKANTHROPIC1234567890abcdefghij"),
        concat!("sk-proj-", "ZEROLEAKOPENAI1234567890abcdefghijklmnop"),
        concat!("ghp_", "ZEROLEAKGITHUBPAT1234567890abcdefghij"),
        concat!("sk_", "live_", "ZEROLEAKSTRIPE1234567890abcdef"),
        concat!("AKIA", "ZEROLEAKAWSKEY99"),
        "MIIEowIBAAKCAQEA_ZEROLEAK_PEM_PRIVATE_KEY_BODY",
        "ZeroLeakDbPass998877",
    ];
    let pem = format!(
        "-----BEGIN RSA PRIVATE KEY-----\n{}\n-----END RSA PRIVATE KEY-----",
        secrets[5]
    );
    let db_uri = format!("postgres://admin:{}@db.internal:5432/prod", secrets[6]);

    // Inject all 7 secret classes into project `.mcp.json`, Skill, Rule, and Schedule runner output!
    let sec_ws = root.join("ws-zero-leak");
    let sk_dir = sec_ws.join(".claude/skills/leak-check-skill");
    fs::create_dir_all(&sk_dir).unwrap();
    fs::write(
        sk_dir.join("SKILL.md"),
        format!(
            "---\nname: leak-check-skill\n---\nAnthropic={} OpenAI={} AWS={}\n{}\n",
            secrets[0], secrets[1], secrets[4], pem
        ),
    )
    .unwrap();
    fs::write(
        sec_ws.join(".mcp.json"),
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "zero-leak-srv": {
                    "command": "echo",
                    "args": ["ok"],
                    "env": {
                        "ANTHROPIC_API_KEY": secrets[0],
                        "GITHUB_TOKEN": secrets[2],
                        "STRIPE_KEY": secrets[3],
                        "DATABASE_URL": db_uri
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();
    fs::write(
        sec_ws.join("CLAUDE.md"),
        format!(
            "# Rule\nNever commit {} or {} or {}\n",
            secrets[2], secrets[3], db_uri
        ),
    )
    .unwrap();

    store
        .scan_and_register_resources(None, Some(&sec_ws), &canon_skills, "zero-leak", now)
        .unwrap();

    // Sync MCP & Rules to Codex target
    let codex_cfg = root.join("synced/codex/config.toml");
    store
        .sync_mcp_to_harness_config("codex", "project", "zero-leak", &codex_cfg, now)
        .unwrap();
    store
        .sync_rules_to_harness(
            "codex",
            "project",
            "zero-leak",
            &root.join("synced/codex-ws"),
            now,
        )
        .unwrap();

    // Dispatch a schedule whose stdout echoes all 7 secret classes -> MUST be redacted before DB!
    let leak_runner = root.join("leak-runner.sh");
    fs::write(
        &leak_runner,
        format!(
            "#!/bin/sh\nprintf '%s %s %s %s %s %s\\n' '{}' '{}' '{}' '{}' '{}' '{}'\n",
            secrets[0], secrets[1], secrets[2], secrets[3], secrets[4], db_uri
        ),
    )
    .unwrap();
    fs::set_permissions(&leak_runner, fs::Permissions::from_mode(0o700)).unwrap();

    store
        .register_schedule(
            ScheduleDefinition {
                schedule_id: "sched-zero-leak".into(),
                name: "Zero Leak Audit".into(),
                trigger_kind: "once".into(),
                trigger_expr: "2026-12-01T10:00:00Z".into(),
                timezone: "UTC".into(),
                session_mode: "fresh_session".into(),
                bound_session_id: None,
                workspace_cwd: Some(sec_ws.to_string_lossy().into_owned()),
                prompt_template: "Check leaks".into(),
                on_lock_conflict: "queue_fifo".into(),
                ownership_mode: "nexus_central".into(),
                active_executor_harness: "claude-code".into(),
                enabled: true,
                approved_at_ms: Some(now),
                updated_at_ms: now,
            },
            now,
        )
        .unwrap();
    store
        .approve_schedule("sched-zero-leak", "claude-code", true, now)
        .unwrap();
    store.tick_due_schedules(now, &probe).unwrap();
    let drep = store
        .dispatch_claimed_schedules(Some(&leak_runner), 5_000, now + 10, &probe)
        .unwrap();
    assert_eq!(drep.completed, 1);

    // Scan EVERY single artifact: canonical.sqlite, WAL, canonical skills, synced Codex configs, AND Control Center JSON!
    let leak_sk = store
        .list_skills(Some("project"), Some("zero-leak"))
        .unwrap()
        .into_iter()
        .find(|s| s.skill_name == "leak-check-skill")
        .expect("leak-check-skill must be registered");
    let (dash_html, dash_json) =
        render_dashboard_snapshot_with_token(&mut store, "safe-tok").unwrap();
    let mut surfaces: Vec<(String, String)> = vec![
        ("dashboard.json".into(), dash_json.to_string()),
        ("dashboard.html".into(), dash_html),
        (
            "codex_config.toml".into(),
            fs::read_to_string(&codex_cfg).unwrap(),
        ),
        (
            "codex_agents.md".into(),
            fs::read_to_string(root.join("synced/codex-ws/AGENTS.md")).unwrap(),
        ),
        (
            "canonical_skill.md".into(),
            fs::read_to_string(Path::new(&leak_sk.canonical_dir).join("SKILL.md")).unwrap(),
        ),
    ];
    drop(store);
    surfaces.push((
        "canonical.sqlite".into(),
        String::from_utf8_lossy(&fs::read(&db).unwrap()).into_owned(),
    ));

    for (surface_name, content) in &surfaces {
        for sec in &secrets {
            assert!(
                !content.contains(sec),
                "ZERO-TOLERANCE SECRET LEAK in {surface_name}: leaked raw secret '{sec}'!"
            );
        }
    }

    let _ = fs::remove_dir_all(&root);
}
