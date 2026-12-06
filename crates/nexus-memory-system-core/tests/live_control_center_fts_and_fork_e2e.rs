//! Stage 1 Comprehensive E2E Suite (`v0.7.0` / Schema v6):
//! 1. SQLite FTS5 Full-Text Search (English, punctuated `"PR #42"`, CJK `"实时同步"` fallback,
//!    project filtering, and idempotent v5 -> v6 FTS5 backfill migration).
//! 2. Safe One-Click Session Fork (`relation_kind = "fork"`) on locked sessions & Quarantined
//!    Conflict Resolution (`promote_fork` with secret redaction + `dismiss`).
//! 3. Hardened Local Control Center (`127.0.0.1`) HTTP REST API & Security Defenses
//!    (401 unauthenticated, 403 DNS-rebinding Host, 403 cross-origin POST CSRF, 405 Method,
//!    204 `/favicon.ico`, CSP/X-Frame-Options/nosniff/no-store headers, and all interactive
//!    `GET`/`POST` endpoints with zero secret leakage).
//! 4. Real `nexusd` + `nexus` CLI Black-Box Suite (`sessions`, `search`, `fork`, `conflicts`,
//!    `conflict-resolve`).

use nexus_memory_system_core::coordinator::{
    AcquireMode, AcquireOutcome, AcquireRequest, OsProcessProbe, DEFAULT_LEASE_TTL_MS,
    DEFAULT_WAIT_TIMEOUT_MS,
};
use nexus_memory_system_core::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use nexus_memory_system_core::scheduler::ScheduleDefinition;
use nexus_memory_system_core::service_dashboard::serve_dashboard_on_listener;
use nexus_memory_system_core::store::{EventDraft, EventStore};
use nexus_memory_system_core::time_util::now_epoch_ms;
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

fn tmp_dir(tag: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!(
        "nxm-s1-{tag}-{}-{}",
        std::process::id(),
        now_epoch_ms()
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn short_sock(tag: &str) -> PathBuf {
    if cfg!(unix) {
        PathBuf::from(format!("/tmp/nxms1-{tag}-{}.sock", std::process::id()))
    } else {
        std::env::temp_dir().join(format!("nxms1-{tag}-{}.sock", std::process::id()))
    }
}

fn msg_draft(sid: &str, eid: &str, role: &str, text: &str, title: Option<&str>) -> EventDraft {
    let mut payload = BTreeMap::new();
    payload.insert("role".into(), Value::String(role.into()));
    payload.insert("text".into(), Value::String(text.into()));
    if let Some(t) = title {
        payload.insert("title".into(), Value::String(t.into()));
    }
    EventDraft {
        event_id: eid.into(),
        session_id: sid.into(),
        actor_id: "test:seed".into(),
        fencing_token: "1".into(),
        event_type: "message.appended".into(),
        recorded_at: "2026-12-01T10:00:00Z".into(),
        payload,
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

fn spawn_nexusd(db: &Path, sock: &Path) -> DaemonGuard {
    let _ = fs::remove_file(sock);
    let bin = env!("CARGO_BIN_EXE_nexus-memory-systemd");
    let child = Command::new(bin)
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

fn send_raw_http(port: u16, raw_req: &str) -> (String, String) {
    for _ in 0..40 {
        if let Ok(mut s) = TcpStream::connect(("127.0.0.1", port)) {
            s.set_read_timeout(Some(Duration::from_secs(3))).unwrap();
            s.write_all(raw_req.as_bytes()).unwrap();
            s.flush().unwrap();
            let mut resp = String::new();
            let _ = s.read_to_string(&mut resp);
            if let Some((head, body)) = resp.split_once("\r\n\r\n") {
                return (head.to_string(), body.to_string());
            }
            return (resp, String::new());
        }
        thread::sleep(Duration::from_millis(15));
    }
    panic!("HTTP server on 127.0.0.1:{port} did not respond");
}

#[test]
fn fts5_search_english_cjk_punctuation_project_filter_and_v5_backfill() {
    let root = tmp_dir("fts5");
    let db = root.join("canonical.sqlite");
    let now = now_epoch_ms();

    {
        let mut store = EventStore::open(&db).unwrap();
        assert_eq!(
            store.doctor_report().unwrap().schema_version,
            nexus_memory_system_core::store::CURRENT_STORE_SCHEMA_VERSION
        );

        store
            .upsert_project("proj-core", "/ws/core", "Core Engine", None, now)
            .unwrap();
        store
            .upsert_project("proj-sec", "/ws/sec", "Security Vault", None, now)
            .unwrap();

        store
            .append_next(msg_draft(
                "sess-en",
                "e-en-1",
                "user",
                "Investigate wal_checkpoint truncation in PR #42 before shipping.",
                Some("WAL Truncation Audit"),
            ))
            .unwrap();
        store
            .assign_session_project("sess-en", "proj-core", Some("/ws/core"), now)
            .unwrap();

        store
            .append_next(msg_draft(
                "sess-cjk",
                "e-cjk-1",
                "assistant",
                "已完成多客户端实时同步架构验证与加密审计。",
                Some("中文实时同步验证"),
            ))
            .unwrap();
        store
            .assign_session_project("sess-cjk", "proj-sec", Some("/ws/sec"), now)
            .unwrap();

        // 1. English FTS5 bm25 query
        let hits_en = store
            .search_sessions_fts("wal_checkpoint", None, 20)
            .unwrap();
        assert_eq!(hits_en.len(), 1);
        assert_eq!(hits_en[0].session_id, "sess-en");
        assert_eq!(hits_en[0].match_mode, "fts5");
        assert!(hits_en[0].snippet.contains("[wal_checkpoint]"));

        // 2. Punctuated token query (`PR #42`)
        let hits_pr = store.search_sessions_fts("PR #42", None, 20).unwrap();
        assert_eq!(hits_pr.len(), 1);
        assert_eq!(hits_pr[0].session_id, "sess-en");

        // 3. Chinese substring query (`实时同步`)
        let hits_cjk = store.search_sessions_fts("实时同步", None, 20).unwrap();
        assert_eq!(hits_cjk.len(), 1);
        assert_eq!(hits_cjk[0].session_id, "sess-cjk");
        assert!(hits_cjk[0].snippet.contains("[实时同步]"));

        // 4. Project filtering isolates results cleanly
        let hits_filtered_miss = store
            .search_sessions_fts("wal_checkpoint", Some("proj-sec"), 20)
            .unwrap();
        assert!(hits_filtered_miss.is_empty());
        let hits_filtered_ok = store
            .search_sessions_fts("实时同步", Some("proj-sec"), 20)
            .unwrap();
        assert_eq!(hits_filtered_ok.len(), 1);
    }

    // 5. Simulate an existing Schema v5 DB (wipe FTS table + set version=5) and prove
    //    `EventStore::open` upgrades cleanly to v6 and backfills every existing event!
    {
        let raw = Connection::open(&db).unwrap();
        raw.execute("DELETE FROM session_events_fts", []).unwrap();
        raw.execute_batch("PRAGMA user_version = 5;").unwrap();
    }
    {
        let store = EventStore::open(&db).unwrap();
        assert_eq!(
            store.doctor_report().unwrap().schema_version,
            nexus_memory_system_core::store::CURRENT_STORE_SCHEMA_VERSION
        );
        let backfilled_en = store
            .search_sessions_fts("wal_checkpoint", None, 10)
            .unwrap();
        assert_eq!(backfilled_en.len(), 1);
        let backfilled_cjk = store.search_sessions_fts("加密审计", None, 10).unwrap();
        assert_eq!(backfilled_cjk.len(), 1);
    }

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn session_fork_and_quarantined_conflict_promote_and_dismiss() {
    let root = tmp_dir("fork-conflict");
    let db = root.join("canonical.sqlite");
    let mut store = EventStore::open(&db).unwrap();
    let probe = OsProcessProbe;
    let now = now_epoch_ms();

    store
        .upsert_project("proj-main", "/ws/main", "Main App", None, now)
        .unwrap();
    store
        .append_next(msg_draft(
            "sess-parent",
            "p-1",
            "user",
            "Initial architecture plan for Nexus Memory.",
            Some("Parent Locked Session"),
        ))
        .unwrap();
    store
        .append_next(msg_draft(
            "sess-parent",
            "p-2",
            "assistant",
            "Locked by Claude Code while executing refactor.",
            None,
        ))
        .unwrap();
    store
        .assign_session_project("sess-parent", "proj-main", Some("/ws/main"), now)
        .unwrap();

    // Acquire live write lock on parent session
    let lock = store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "sess-parent".into(),
                actor_id: "harness:claude-code:pid:live".into(),
                harness_id: "claude-code".into(),
                owner_pid: Some(std::process::id()),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
                wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
                now_ms: now,
            },
            &probe,
        )
        .unwrap();
    assert!(matches!(lock, AcquireOutcome::Granted { .. }));

    // Fork the locked parent session -> produces an UNLOCKED child with full lineage & history!
    let fork_rep = store
        .fork_session(
            "sess-parent",
            Some("sess-fork-custom"),
            Some("Safe Parallel Branch"),
            now + 10,
        )
        .unwrap();
    assert_eq!(fork_rep.new_session_id, "sess-fork-custom");
    assert_eq!(fork_rep.root_session_id, "sess-parent");
    assert_eq!(fork_rep.copied_events, 2);
    assert_eq!(fork_rep.head_sequence, 3); // 1 session.forked + 2 copied message.appended

    let summaries = store.list_all_sessions(50).unwrap();
    let fork_sum = summaries
        .iter()
        .find(|s| s.session_id == "sess-fork-custom")
        .expect("fork summary present");
    assert!(!fork_sum.is_locked);
    assert_eq!(fork_sum.relation_kind.as_deref(), Some("fork"));
    assert_eq!(fork_sum.parent_session_id.as_deref(), Some("sess-parent"));
    assert_eq!(fork_sum.project_id.as_deref(), Some("proj-main"));

    // Quarantined conflicts with a secret embedded in divergent delta preview -> MUST be redacted!
    let fake_secret = "sk-proj-FAKE_SECRET_TOKEN_9876543210abcdef";
    let mut c_payload = BTreeMap::new();
    c_payload.insert(
        "divergent_delta_preview".into(),
        Value::String(format!(
            "Unhooked Codex edit referencing {fake_secret} and unique_fork_marker"
        )),
    );
    let c1 = store
        .record_conflict_quarantine(
            "sess-parent",
            "codex",
            "watcher:codex",
            None,
            "unhooked_concurrent_mutation_during_foreign_lock",
            &c_payload,
            now + 20,
        )
        .unwrap();
    let c2 = store
        .record_conflict_quarantine(
            "sess-parent",
            "cursor",
            "watcher:cursor",
            None,
            "unhooked_concurrent_mutation_during_foreign_lock",
            &BTreeMap::new(),
            now + 21,
        )
        .unwrap();

    // `list_all_quarantined_conflicts` redacts secrets on read!
    let all_c = store.list_all_quarantined_conflicts().unwrap();
    assert_eq!(all_c.len(), 2);
    for c in &all_c {
        assert!(
            !c.raw_payload_json.contains(fake_secret),
            "plaintext secret leaked in conflict listing!"
        );
    }

    // Promote conflict #1 into a safe fork session (redacted!)
    let res1 = store
        .resolve_quarantined_conflict(&c1.conflict_id, "promote_fork", now + 30)
        .unwrap();
    assert_eq!(res1.remaining_conflicts, 1);
    let promoted_sid = res1.created_fork_session_id.expect("promoted fork id");
    let promoted_events = store.list_session(&promoted_sid).unwrap();
    let last_text = promoted_events
        .last()
        .unwrap()
        .payload
        .get("text")
        .and_then(Value::as_str)
        .unwrap();
    assert!(last_text.contains("unique_fork_marker"));
    assert!(
        !last_text.contains(fake_secret),
        "plaintext secret leaked into promoted fork!"
    );

    // Dismiss conflict #2 cleanly
    let res2 = store
        .resolve_quarantined_conflict(&c2.conflict_id, "dismiss", now + 40)
        .unwrap();
    assert_eq!(res2.remaining_conflicts, 0);
    assert!(res2.created_fork_session_id.is_none());

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn hardened_control_center_http_api_security_and_all_mutations() {
    let root = tmp_dir("http-api");
    let db = root.join("canonical.sqlite");
    let probe = OsProcessProbe;
    let now = now_epoch_ms();
    let fake_gh_token = "ghp_SUPERSECRETGITHUBTOKEN1234567890abcd";

    let c1_id: String;
    let c2_id: String;
    {
        let mut store = EventStore::open(&db).unwrap();
        store
            .upsert_project("proj-demo", "/ws/demo", "Demo App", None, now)
            .unwrap();
        store
            .append_next(msg_draft(
                "sess-api-1",
                "a1",
                "user",
                "Check github MCP integration and 实时同步 status",
                Some("Control Center Demo Session"),
            ))
            .unwrap();
        store
            .assign_session_project("sess-api-1", "proj-demo", Some("/ws/demo"), now)
            .unwrap();
        store
            .upsert_section_membership(
                "sec-sprint",
                "Core Sprint",
                "t3code",
                "sess-api-1",
                None,
                now,
            )
            .unwrap();

        // Active lock
        store
            .acquire_session_lock(
                AcquireRequest {
                    session_id: "sess-api-1".into(),
                    actor_id: "harness:claude-code:pid:live".into(),
                    harness_id: "claude-code".into(),
                    owner_pid: Some(std::process::id()),
                    proc_start_tag: None,
                    mode: AcquireMode::InteractiveFailFast,
                    lease_ttl_ms: DEFAULT_LEASE_TTL_MS,
                    wait_timeout_ms: DEFAULT_WAIT_TIMEOUT_MS,
                    now_ms: now,
                },
                &probe,
            )
            .unwrap();

        // 2 conflicts
        let mut cp = BTreeMap::new();
        cp.insert(
            "divergent_delta_preview".into(),
            Value::String(format!("Codex conflict with {fake_gh_token}")),
        );
        c1_id = store
            .record_conflict_quarantine(
                "sess-api-1",
                "codex",
                "watcher:codex",
                None,
                "foreign_lock",
                &cp,
                now,
            )
            .unwrap()
            .conflict_id;
        c2_id = store
            .record_conflict_quarantine(
                "sess-api-1",
                "pi",
                "watcher:pi",
                None,
                "foreign_lock",
                &BTreeMap::new(),
                now + 1,
            )
            .unwrap()
            .conflict_id;

        // Sanitized MCP servers (BOTH GITHUB_TOKEN and postgres:// DATABASE_URL must be stripped!)
        let fake_db_url = "postgres://admin:supersecretpw@db.internal:5432/prod";
        let spec = json!({
            "command": "npx",
            "args": ["-y", "@mcp/github"],
            "env": {
                "GITHUB_TOKEN": fake_gh_token,
                "DATABASE_URL": fake_db_url
            }
        });
        let (mcp_entry, _) = store
            .upsert_mcp_server_raw("github", "user", "", "claude-code", &spec, now)
            .unwrap();
        assert_eq!(mcp_entry.stripped_secret_keys.len(), 2);
        assert_eq!(
            mcp_entry
                .env_template
                .get("DATABASE_URL")
                .map(String::as_str),
            Some("${DATABASE_URL}")
        );

        // Rule, P2 Plugin (starts disabled), Schedule (starts disabled)
        store
            .upsert_rule_raw(
                "global-style",
                "user",
                "",
                "claude-code",
                "# Always run tests\n",
                now,
            )
            .unwrap();
        store
            .register_plugin(
                "plug-p2-hook",
                "Audit Hook",
                "P2_hook",
                "shell",
                "claude-code",
                "user",
                BTreeMap::new(),
                now,
            )
            .unwrap();
        store
            .register_schedule(
                ScheduleDefinition {
                    schedule_id: "sched-nightly".into(),
                    name: "Nightly Lint".into(),
                    trigger_kind: "interval".into(),
                    trigger_expr: "3600000".into(),
                    timezone: "UTC".into(),
                    session_mode: "fresh_session".into(),
                    bound_session_id: None,
                    workspace_cwd: Some("/ws/demo".into()),
                    prompt_template: "Run nightly lint".into(),
                    on_lock_conflict: "queue_fifo".into(),
                    ownership_mode: "nexus_central".into(),
                    active_executor_harness: "codex".into(),
                    enabled: false,
                    approved_at_ms: None,
                    updated_at_ms: now,
                },
                now,
            )
            .unwrap();
    }

    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let token = "sec-tok-v7";
    let db_srv = db.clone();
    // Exact request budget: 17 requests below
    let srv = thread::spawn(move || {
        serve_dashboard_on_listener(&db_srv, listener, token, Some(17)).unwrap()
    });

    // 1. `/favicon.ico` returns 204 (no console errors in real browsers)
    let (h, _) = send_raw_http(
        port,
        &format!("GET /favicon.ico HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(h.starts_with("HTTP/1.1 204 No Content"), "got {h}");

    // 2. Unauthenticated GET /api/status -> 401
    let (h, _) = send_raw_http(
        port,
        &format!("GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(h.starts_with("HTTP/1.1 401 Unauthorized"));

    // 3. DNS rebinding evil Host header -> 403
    let (h, _) = send_raw_http(
        port,
        &format!("GET /api/status HTTP/1.1\r\nHost: evil.attacker.example:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"),
    );
    assert!(h.starts_with("HTTP/1.1 403 Forbidden"));

    // 4. Unsupported HTTP method -> 405
    let (h, _) = send_raw_http(
        port,
        &format!("DELETE /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"),
    );
    assert!(h.starts_with("HTTP/1.1 405 Method Not Allowed"));

    // 5. Cross-origin POST CSRF attempt -> 403
    let csrf_body = r#"{"session_id":"sess-api-1"}"#;
    let (h, _) = send_raw_http(
        port,
        &format!(
            "POST /api/locks/force-unlock HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: https://evil.example\r\nAuthorization: Bearer {token}\r\nContent-Length: {}\r\n\r\n{csrf_body}",
            csrf_body.len()
        ),
    );
    assert!(h.starts_with("HTTP/1.1 403 Forbidden"));

    // 6. POST with query token only (missing Bearer header) -> 401
    let (h, _) = send_raw_http(
        port,
        &format!(
            "POST /api/locks/force-unlock?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nContent-Length: {}\r\n\r\n{csrf_body}",
            csrf_body.len()
        ),
    );
    assert!(h.starts_with("HTTP/1.1 401 Unauthorized"));

    // 7. Authenticated GET / -> HTML UI + strict security headers
    let (h, html) = send_raw_http(
        port,
        &format!("GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\n\r\n"),
    );
    assert!(h.starts_with("HTTP/1.1 200 OK"));
    assert!(h.contains("X-Content-Type-Options: nosniff"));
    assert!(h.contains("X-Frame-Options: DENY"));
    assert!(h.contains("Content-Security-Policy:"));
    assert!(h.contains("Cache-Control: no-store"));
    assert!(html.contains("Nexus Memory System Control Center"));
    assert!(html.contains(&format!("\"{token}\"")));

    // 8. GET /api/status -> complete JSON + ZERO plaintext secrets!
    let (h, body) = send_raw_http(
        port,
        &format!("GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"),
    );
    assert!(h.starts_with("HTTP/1.1 200 OK"));
    assert!(
        !body.contains(fake_gh_token),
        "secret leaked in /api/status!"
    );
    assert!(
        !body.contains("supersecretpw"),
        "DATABASE_URL password leaked in /api/status!"
    );
    let st: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(st["schema"], "nexus.dashboard.v1");
    assert_eq!(st["active_locks"].as_array().unwrap().len(), 1);
    assert_eq!(st["conflicts"].as_array().unwrap().len(), 2);
    assert_eq!(st["projects"].as_array().unwrap().len(), 1);
    assert_eq!(st["sections"].as_array().unwrap().len(), 1);
    assert_eq!(st["mcp_servers"].as_array().unwrap().len(), 1);
    assert_eq!(st["rules"].as_array().unwrap().len(), 1);
    assert_eq!(st["plugins"][0]["enabled"], false);
    assert_eq!(st["schedules"][0]["enabled"], false);

    // 9. GET /api/search with percent-encoded Chinese (`%E5%90%8C%E6%AD%A5` = "同步")
    let (h, body) = send_raw_http(
        port,
        &format!("GET /api/search?q=%E5%90%8C%E6%AD%A5 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"),
    );
    assert!(h.starts_with("HTTP/1.1 200 OK"));
    let sr: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(sr["hits"].as_array().unwrap().len(), 1);
    assert_eq!(sr["hits"][0]["session_id"], "sess-api-1");

    // 10. GET /api/sessions/sess-api-1 -> full timeline
    let (h, body) = send_raw_http(
        port,
        &format!("GET /api/sessions/sess-api-1 HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\n\r\n"),
    );
    assert!(h.starts_with("HTTP/1.1 200 OK"));
    let det: Value = serde_json::from_str(&body).unwrap();
    assert_eq!(det["events"].as_array().unwrap().len(), 1);

    let post_json = |path: &str, payload: Value| -> Value {
        let s = serde_json::to_string(&payload).unwrap();
        let (hdr, resp_body) = send_raw_http(
            port,
            &format!(
                "POST {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{s}",
                s.len()
            ),
        );
        assert!(
            hdr.starts_with("HTTP/1.1 200 OK"),
            "POST {path} failed: {hdr}\n{resp_body}"
        );
        assert!(
            !resp_body.contains(fake_gh_token),
            "secret leaked in POST {path}!"
        );
        serde_json::from_str(&resp_body).unwrap()
    };

    // 11. POST /api/sessions/fork
    let fork_r = post_json(
        "/api/sessions/fork",
        json!({"source_session_id": "sess-api-1"}),
    );
    assert_eq!(fork_r["fork"]["copied_events"], 1);

    // 12. POST /api/locks/force-unlock
    let unlock_r = post_json(
        "/api/locks/force-unlock",
        json!({"session_id": "sess-api-1"}),
    );
    assert!(unlock_r["new_fencing_token"].as_str().is_some());

    // 13 & 14. POST /api/conflicts/resolve (`promote_fork` + `dismiss`)
    let cr1 = post_json(
        "/api/conflicts/resolve",
        json!({"conflict_id": c1_id, "action": "promote_fork"}),
    );
    assert_eq!(cr1["resolution"]["remaining_conflicts"], 1);
    assert!(cr1["resolution"]["created_fork_session_id"]
        .as_str()
        .is_some());
    let cr2 = post_json(
        "/api/conflicts/resolve",
        json!({"conflict_id": c2_id, "action": "dismiss"}),
    );
    assert_eq!(cr2["resolution"]["remaining_conflicts"], 0);

    // 15. POST /api/plugins/approve
    let pr = post_json(
        "/api/plugins/approve",
        json!({"plugin_id": "plug-p2-hook", "enabled": true}),
    );
    assert_eq!(pr["plugin"]["enabled"], true);

    // 16. POST /api/schedules/approve
    let scr = post_json(
        "/api/schedules/approve",
        json!({"schedule_id": "sched-nightly", "active_executor_harness": "codex", "enabled": true}),
    );
    assert_eq!(scr["schedule"]["enabled"], true);

    // 17. POST /api/gc
    let gcr = post_json("/api/gc", json!({}));
    assert_eq!(gcr["report"]["wal_checkpoint_busy"], 0);

    srv.join().unwrap();

    // Verify all mutations persisted cleanly to SQLite!
    let mut verify = EventStore::open(&db).unwrap();
    assert!(verify
        .list_active_locks(now_epoch_ms(), &probe)
        .unwrap()
        .is_empty());
    assert!(verify.list_all_quarantined_conflicts().unwrap().is_empty());
    assert_eq!(verify.list_all_sessions(50).unwrap().len(), 3); // original + manual fork + conflict fork
    assert!(verify.list_plugins().unwrap()[0].enabled);
    assert!(verify.list_schedules().unwrap()[0].enabled);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn real_nexus_cli_sessions_search_fork_and_conflict_resolve_blackbox() {
    let root = tmp_dir("cli-s1");
    let nexus_home = root.join("nexus-home");
    let db = nexus_home.join("canonical.sqlite");
    let sock = short_sock("clis1");
    fs::create_dir_all(&nexus_home).unwrap();

    let now = now_epoch_ms();
    let cid1: String;
    let cid2: String;
    {
        let mut store = EventStore::open(&db).unwrap();
        store
            .upsert_project("proj-cli", "/ws/cli", "CLI Project", None, now)
            .unwrap();
        store
            .append_next(msg_draft(
                "sess-cli-1",
                "c1",
                "user",
                "CLI blackbox search verifies FTS5 and 跨端同步!",
                Some("CLI Session Alpha"),
            ))
            .unwrap();
        store
            .assign_session_project("sess-cli-1", "proj-cli", Some("/ws/cli"), now)
            .unwrap();
        cid1 = store
            .record_conflict_quarantine(
                "sess-cli-1",
                "codex",
                "watcher:codex",
                None,
                "busy",
                &BTreeMap::new(),
                now,
            )
            .unwrap()
            .conflict_id;
        cid2 = store
            .record_conflict_quarantine(
                "sess-cli-1",
                "zed",
                "watcher:zed",
                None,
                "busy",
                &BTreeMap::new(),
                now + 1,
            )
            .unwrap()
            .conflict_id;
    }

    let _daemon = spawn_nexusd(&db, &sock);

    // 1. `nexus sessions`
    let s_list = run_nexus(&sock, &nexus_home, &["sessions", "20"]);
    assert_eq!(s_list["kind"], "sessions_listed");
    assert_eq!(s_list["sessions"].as_array().unwrap().len(), 1);

    // 2. `nexus search` (English + CJK + project filter)
    let hit_en = run_nexus(
        &sock,
        &nexus_home,
        &["search", "FTS5", "--project-id", "proj-cli"],
    );
    assert_eq!(hit_en["kind"], "search_results");
    assert_eq!(hit_en["hits"].as_array().unwrap().len(), 1);

    let hit_cjk = run_nexus(&sock, &nexus_home, &["search", "跨端同步"]);
    assert_eq!(hit_cjk["hits"].as_array().unwrap().len(), 1);

    // 3. `nexus fork`
    let forked = run_nexus(
        &sock,
        &nexus_home,
        &[
            "fork",
            "sess-cli-1",
            "--title",
            "CLI Forked Branch",
            "--new-id",
            "sess-cli-fork1",
        ],
    );
    assert_eq!(forked["kind"], "session_forked");
    assert_eq!(forked["report"]["new_session_id"], "sess-cli-fork1");

    // 4. `nexus conflicts` (all) + `nexus conflict-resolve` (promote_fork & dismiss)
    let confs = run_nexus(&sock, &nexus_home, &["conflicts"]);
    assert_eq!(confs["conflicts"].as_array().unwrap().len(), 2);

    let prom = run_nexus(
        &sock,
        &nexus_home,
        &["conflict-resolve", &cid1, "promote_fork"],
    );
    assert_eq!(prom["kind"], "conflict_resolved");
    assert_eq!(prom["report"]["remaining_conflicts"], 1);

    let dism = run_nexus(&sock, &nexus_home, &["conflict-resolve", &cid2, "dismiss"]);
    assert_eq!(dism["report"]["remaining_conflicts"], 0);

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn mesh_session_provenance_separates_origins_from_projected_mirrors_and_redacts_derived_title() {
    let root = tmp_dir("mesh-provenance");
    let db = root.join("canonical.sqlite");
    let now = now_epoch_ms();
    let fake_secret = "sk-proj-TOPSECRET_NEVER_LEAK_9988776655";

    let mut store = EventStore::open(&db).unwrap();
    store
        .upsert_project("proj-rwi", "/ws/rwi", "RWI Workspace", None, now)
        .unwrap();

    // Untitled mesh-* session whose title equals its own session_id (the real-world mesh_sync case)
    // and whose first user message starts with <t3_code_instructions> boilerplate plus a secret token.
    let sid = "mesh-ab12cd34ef560123456789";
    store
        .append_next(msg_draft(
            sid,
            "m-1",
            "user",
            &format!(
                "<t3_code_instructions>Boilerplate system block</t3_code_instructions>\n\
                 <USER_REQUEST>\nAudit batch file writes using key {fake_secret} for RWI\n</USER_REQUEST>"
            ),
            Some(sid),
        ))
        .unwrap();
    store
        .assign_session_project(sid, "proj-rwi", Some("/ws/rwi"), now)
        .unwrap();

    // Authentic origin bindings (T3 Code delegated subagent + Claude Code native UUID)
    store
        .bind_harness_session(
            sid,
            "t3code",
            "t3code:thread:subagent:rwi-batch-auditor:12345",
            "/Users/dev/.t3/userdata/state.sqlite#thread:subagent-1",
            "mesh_auto",
            now,
        )
        .unwrap();
    store
        .bind_harness_session(
            sid,
            "claude-code",
            "550e8400-e29b-41d4-a716-446655440000",
            "/Users/dev/.claude/projects/rwi/550e8400.jsonl",
            "hook_live",
            now,
        )
        .unwrap();
    // Auto-projected mirror bindings (native_session_id == canonical mesh-* id)
    store
        .bind_harness_session(
            sid,
            "cursor",
            sid,
            "/Users/dev/.cursor/projects/rwi/agent-transcripts/mesh.jsonl",
            "projected",
            now,
        )
        .unwrap();
    store
        .bind_harness_session(
            sid,
            "opencode",
            sid,
            "/Users/dev/.local/share/opencode/opencode.db#session:mesh",
            "projected",
            now,
        )
        .unwrap();

    let sessions = store.list_all_sessions(20).unwrap();
    let s = sessions
        .iter()
        .find(|item| item.session_id == sid)
        .expect("mesh session listed");

    assert!(
        s.is_subagent,
        "t3code:thread:subagent:* binding should classify session as subagent"
    );
    assert_eq!(s.origin_harnesses, vec!["claude-code", "t3code"]);
    assert_eq!(s.projected_harnesses, vec!["cursor", "opencode"]);
    assert_eq!(s.origin_bindings.len(), 2);
    assert!(
        s.display_title.contains("Audit batch file writes"),
        "display_title should derive from real user prompt, got: {}",
        s.display_title
    );
    assert!(
        !s.display_title.contains("t3_code_instructions"),
        "display_title must strip wrapper tags, got: {}",
        s.display_title
    );
    assert!(
        !s.display_title.contains(fake_secret),
        "display_title must redact secrets, got: {}",
        s.display_title
    );
    assert!(
        !s.preview_text
            .as_deref()
            .unwrap_or("")
            .contains(fake_secret),
        "preview_text must redact secrets"
    );

    // Also verify GET /api/sessions/<id> exposes the exact same provenance fields over HTTP
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = "tok-mesh-prov-verify";
    let db_clone = db.clone();
    let token_clone = token.to_string();
    thread::spawn(move || {
        let _ = serve_dashboard_on_listener(&db_clone, listener, &token_clone, Some(1));
    });

    let (head, body) = send_raw_http(
        port,
        &format!(
            "GET /api/sessions/{sid} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(head.contains("200 OK"), "unexpected head: {head}");
    let detail: Value = serde_json::from_str(&body).expect("valid JSON detail");
    assert_eq!(detail["is_subagent"], true);
    assert_eq!(detail["origin_harnesses"], json!(["claude-code", "t3code"]));
    assert_eq!(detail["projected_harnesses"], json!(["cursor", "opencode"]));
    assert!(detail["display_title"]
        .as_str()
        .unwrap()
        .contains("Audit batch file writes"));
    assert!(!body.contains(fake_secret));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn control_center_live_activity_version_sig_bilingual_about_and_readonly_resource_scan_e2e() {
    let root = tmp_dir("cc-ux");
    let fake_home = root.join("home");
    let data_dir = root.join("nms-data");
    let ws = root.join("workspace");
    fs::create_dir_all(&fake_home).unwrap();
    fs::create_dir_all(&data_dir).unwrap();
    fs::create_dir_all(&ws).unwrap();

    // Seed realistic harness resources:
    // 1. A real physical skill + a Magpie library symlinked skill (two-hop symlink!)
    let ext_skill_src = root
        .join("external-plugin")
        .join("skills")
        .join("uios-demo");
    fs::create_dir_all(&ext_skill_src).unwrap();
    fs::write(
        ext_skill_src.join("SKILL.md"),
        "---\nname: uios-demo\ndescription: >\n  Demo UIOS folded\n  multi-line skill\n---\n# UIOS Demo\n",
    )
    .unwrap();
    let magpie_skills = fake_home.join(".config/magpie/library/skills");
    fs::create_dir_all(&magpie_skills).unwrap();
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&ext_skill_src, magpie_skills.join("uios-demo")).unwrap();
        let claude_skills = fake_home.join(".claude/skills");
        fs::create_dir_all(&claude_skills).unwrap();
        std::os::unix::fs::symlink(
            magpie_skills.join("uios-demo"),
            claude_skills.join("uios-demo"),
        )
        .unwrap();
    }
    #[cfg(not(unix))]
    {
        let claude_skill = fake_home.join(".claude/skills/uios-demo");
        fs::create_dir_all(&claude_skill).unwrap();
        fs::write(
            claude_skill.join("SKILL.md"),
            "---\nname: uios-demo\ndescription: >\n  Demo UIOS folded\n  multi-line skill\n---\n# UIOS Demo\n",
        )
        .unwrap();
    }

    // 2. Claude Code `installed_plugins.json` v2 registry
    let claude_plugins = fake_home.join(".claude/plugins");
    fs::create_dir_all(&claude_plugins).unwrap();
    fs::write(
        claude_plugins.join("installed_plugins.json"),
        serde_json::to_string_pretty(&json!({
            "version": 2,
            "plugins": {
                "ui-quality-os@personal": [
                    {
                        "scope": "user",
                        "installPath": "/tmp/fake-plugin/ui-quality-os",
                        "version": "0.15.0"
                    }
                ]
            }
        }))
        .unwrap(),
    )
    .unwrap();

    // 3. Claude `.claude.json` MCP server + `CLAUDE.md` rule
    let claude_json_path = fake_home.join(".claude.json");
    let claude_json_orig = serde_json::to_string_pretty(&json!({
        "mcpServers": {
            "demo-docs": {
                "command": "npx",
                "args": ["-y", "@demo/docs-mcp"]
            }
        }
    }))
    .unwrap();
    fs::write(&claude_json_path, &claude_json_orig).unwrap();
    fs::create_dir_all(fake_home.join(".claude")).unwrap();
    fs::write(
        fake_home.join(".claude/CLAUDE.md"),
        "# Global Rule\nAlways run tests before shipping.\n",
    )
    .unwrap();

    // Seed DB with one session + one sessionless file-op audit entry!
    let db = data_dir.join("canonical.sqlite");
    {
        let mut store = EventStore::open(&db).unwrap();
        store
            .append_next(msg_draft(
                "sess-ux-1",
                "ev-ux-1",
                "user",
                "Preview live file operations and bilingual UI",
                Some("UX Verification Session"),
            ))
            .unwrap();
        let op_req: nexus_memory_system_core::file_ops::FileOpRequest =
            serde_json::from_value(json!({
                "op": "create",
                "path": "notes/hello.txt",
                "content": "SUPER_SECRET_RAW_FILE_BODY_NEVER_EXPOSED",
                "create_parents": true
            }))
            .unwrap();
        let outcome = nexus_memory_system_core::file_ops::execute_single_op(&ws, &op_req, false);
        let rep = nexus_memory_system_core::file_ops::wrap_single_outcome(&ws, false, outcome);
        assert_eq!(
            rep.status,
            nexus_memory_system_core::file_ops::BatchStatus::Committed
        );
        nexus_memory_system_core::file_ops::record_file_ops_audit_event(
            &mut store,
            "",
            "cli:file_op:test",
            &rep,
        )
        .unwrap();
    }

    // Serve dashboard for 6 requests:
    // 1. GET / (HTML check)
    // 2. GET /api/version (initial sig)
    // 3. GET /api/status (app_info + live_activity.file_ops + recent_turns)
    // 4. POST /api/resources/scan (discovers skill, mcp, rule, plugin read-only)
    // 5. GET /api/version (version_sig changed after scan!)
    // 6. POST /api/watch-tick (runs cleanly without touching host daemon)
    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = "tok-ux-control-center";
    let db_clone = db.clone();
    let token_clone = token.to_string();
    let srv = thread::spawn(move || {
        let _ = serve_dashboard_on_listener(&db_clone, listener, &token_clone, Some(7));
    });

    // 1. GET /
    let (h1, html) = send_raw_http(
        port,
        &format!(
            "GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(h1.contains("200 OK"), "GET / head: {h1}");
    assert!(html.contains("Nexus Memory System Control Center"));
    assert!(html.contains("data-lang-set=\"zh\""));
    assert!(html.contains("data-lang-set=\"en\""));
    assert!(html.contains("id=\"refresh-mode\""));
    assert!(html.contains("id=\"panel-about\""));
    assert!(html.contains("__nmsOpenAbout"));
    assert!(html.contains("id=\"btn-scan-resources\""));
    assert!(html.contains("id=\"btn-converge\""));
    assert!(html.contains("id=\"btn-cross-gc-preview\""));

    // 2. GET /api/version
    let (h2, b2) = send_raw_http(
        port,
        &format!(
            "GET /api/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(h2.contains("200 OK"));
    let v1: Value = serde_json::from_str(&b2).unwrap();
    let sig1 = v1["version_sig"].as_str().unwrap().to_string();
    assert!(!sig1.is_empty());

    // 3. GET /api/status
    let (h3, b3) = send_raw_http(
        port,
        &format!(
            "GET /api/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(h3.contains("200 OK"));
    assert!(
        !b3.contains("SUPER_SECRET_RAW_FILE_BODY_NEVER_EXPOSED"),
        "live_activity must NEVER leak raw file contents!"
    );
    let st: Value = serde_json::from_str(&b3).unwrap();
    assert_eq!(st["app_info"]["bundle_id"], "io.nexusmemory.system.desktop");
    assert_eq!(st["app_info"]["crate_name"], "nexus-memory-system-core");
    let fops = st["live_activity"]["file_ops"].as_array().unwrap();
    assert_eq!(
        fops.len(),
        1,
        "sessionless file-op must appear in live_activity.file_ops"
    );
    assert_eq!(fops[0]["succeeded_paths"][0], "notes/hello.txt");
    assert!(
        !st["live_activity"]["recent_turns"]
            .as_array()
            .unwrap()
            .is_empty(),
        "recent_turns should include seeded session event"
    );

    // 4. POST /api/resources/scan
    let scan_body = serde_json::to_string(&json!({
        "home_root": fake_home.to_string_lossy()
    }))
    .unwrap();
    let (h4, b4) = send_raw_http(
        port,
        &format!(
            "POST /api/resources/scan HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            scan_body.len(),
            scan_body
        ),
    );
    assert!(h4.contains("200 OK"), "scan failed: {h4}\n{b4}");
    let scan_json: Value = serde_json::from_str(&b4).unwrap();
    assert!(
        scan_json["report"]["skills_registered"].as_u64().unwrap() >= 1,
        "expected symlinked/physical skill discovered, got: {scan_json}"
    );
    assert!(
        scan_json["report"]["mcp_servers_registered"]
            .as_u64()
            .unwrap()
            >= 1,
        "expected MCP server discovered, got: {scan_json}"
    );
    assert!(
        scan_json["report"]["rules_registered"].as_u64().unwrap() >= 1,
        "expected rule discovered, got: {scan_json}"
    );
    assert!(
        scan_json["report"]["plugins_registered"].as_u64().unwrap() >= 1,
        "expected installed_plugins.json v2 plugin discovered, got: {scan_json}"
    );
    // Verify scan was strictly read-only (did not mutate external `.claude.json`)
    assert_eq!(
        fs::read_to_string(&claude_json_path).unwrap(),
        claude_json_orig
    );

    // 5. GET /api/version — signature must change because resource counts increased!
    let (h5, b5) = send_raw_http(
        port,
        &format!(
            "GET /api/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(h5.contains("200 OK"));
    let v2: Value = serde_json::from_str(&b5).unwrap();
    let sig2 = v2["version_sig"].as_str().unwrap().to_string();
    assert_ne!(sig2, sig1, "version_sig must change after resource scan!");

    // 5b. Record another sessionless file-op directly in SQLite and verify version_sig changes immediately!
    {
        let mut store = EventStore::open(&db).unwrap();
        let sks = store.list_skills(None, None).unwrap();
        let uios = sks
            .iter()
            .find(|s| s.skill_name == "uios-demo")
            .expect("uios-demo skill registered");
        assert_eq!(uios.description, "Demo UIOS folded multi-line skill");
        let op2: nexus_memory_system_core::file_ops::FileOpRequest =
            serde_json::from_value(json!({
                "op": "create",
                "path": "notes/second.txt",
                "content": "second live file write",
                "create_parents": true
            }))
            .unwrap();
        let out2 = nexus_memory_system_core::file_ops::execute_single_op(&ws, &op2, false);
        let rep2 = nexus_memory_system_core::file_ops::wrap_single_outcome(&ws, false, out2);
        nexus_memory_system_core::file_ops::record_file_ops_audit_event(
            &mut store,
            "",
            "cli:file_op:test2",
            &rep2,
        )
        .unwrap();
    }
    let (h5b, b5b) = send_raw_http(
        port,
        &format!(
            "GET /api/version HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(h5b.contains("200 OK"));
    let v3: Value = serde_json::from_str(&b5b).unwrap();
    assert_ne!(
        v3["version_sig"].as_str().unwrap(),
        sig2,
        "version_sig must change immediately after a sessionless file-op!"
    );

    // 6. POST /api/watch-tick
    let (h6, b6) = send_raw_http(
        port,
        &format!(
            "POST /api/watch-tick HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{{}}"
        ),
    );
    assert!(h6.contains("200 OK"), "watch-tick failed: {h6}\n{b6}");
    let wt: Value = serde_json::from_str(&b6).unwrap();
    assert_eq!(wt["via"], "direct");

    srv.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}

#[test]
fn watchdog_redacted_feedback_api_and_liquid_glass_scroll_isolation_e2e() {
    let root = tmp_dir("watchdog-feedback-ui");
    let db = root.join("canonical.sqlite");
    let now = 1_796_550_000_000i64;
    let fp = {
        let mut store = EventStore::open(&db).unwrap();
        let mut metrics = std::collections::BTreeMap::new();
        metrics.insert("stuck_count".into(), 3);
        metrics.insert("oldest_age_hours".into(), 5);
        let inc = store
            .record_watchdog_incident(
                "deferred_stuck_gui_closed",
                "error",
                "antigravity",
                "deferred_starvation",
                "Stuck at /Users/alice/private/db.sqlite with sk-ant-api03-secretsecretsecret1234567890 and alice@example.com",
                metrics,
                now,
            )
            .unwrap();
        assert!(
            !inc.summary.contains("alice"),
            "Summary leaked username: {}",
            inc.summary
        );
        assert!(
            !inc.summary.contains("sk-ant-"),
            "Summary leaked token: {}",
            inc.summary
        );
        inc.fingerprint
    };

    let listener = TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let token = "tok-watchdog-e2e";
    let db_clone = db.clone();
    let token_clone = token.to_string();
    let srv = thread::spawn(move || {
        let _ = serve_dashboard_on_listener(&db_clone, listener, &token_clone, Some(6));
    });

    // 1. GET / — verify decoupled scroll panes, Liquid Glass CSS, modal, watchdog card, zero var(--mono)
    let (h1, html) = send_raw_http(
        port,
        &format!(
            "GET /?token={token} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(h1.contains("200 OK"));
    assert!(html.contains("overscroll-behavior: contain"));
    assert!(html.contains("html[data-macos-app=\"true\"] .sidebar"));
    assert!(html.contains("id=\"card-watchdog\""));
    assert!(html.contains("id=\"wd-auto-toggle\""));
    assert!(html.contains("id=\"nms-modal\""));
    assert!(
        !html.contains("var(--mono)"),
        "Broken var(--mono) must not remain!"
    );

    // 2. GET /api/feedback/status
    let (h2, b2) = send_raw_http(
        port,
        &format!(
            "GET /api/feedback/status HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
        ),
    );
    assert!(h2.contains("200 OK"), "status head: {h2}");
    let st: Value = serde_json::from_str(&b2).unwrap();
    assert_eq!(st["watchdog"]["active_anomaly_count"], 1);
    assert_eq!(
        st["watchdog"]["config"]["repo"],
        "DestroyedTeam/NexusMemory"
    );
    assert_eq!(st["watchdog"]["config"]["auto_report_enabled"], false);

    // 3. POST /api/feedback/config (reject malicious repo slug)
    let bad_cfg = serde_json::to_string(&json!({ "repo": "--inject/bad" })).unwrap();
    let (h3, _) = send_raw_http(
        port,
        &format!(
            "POST /api/feedback/config HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            bad_cfg.len(),
            bad_cfg
        ),
    );
    assert!(
        h3.contains("400") || h3.contains("409") || h3.contains("422"),
        "Expected rejection for bad repo: {h3}"
    );

    // 4. POST /api/feedback/config (valid enable)
    let ok_cfg = serde_json::to_string(&json!({
        "repo": "DestroyedTeam/NexusMemory",
        "auto_report_enabled": true,
        "cooldown_secs": 3600
    }))
    .unwrap();
    let (h4, b4) = send_raw_http(
        port,
        &format!(
            "POST /api/feedback/config HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            ok_cfg.len(),
            ok_cfg
        ),
    );
    assert!(h4.contains("200 OK"), "ok_cfg failed: {h4}\n{b4}");
    let c4: Value = serde_json::from_str(&b4).unwrap();
    assert_eq!(c4["config"]["auto_report_enabled"], true);

    // 5. POST /api/feedback/report (dry_run: true, verify strict redaction of user_note & body!)
    let rep_req = serde_json::to_string(&json!({
        "fingerprint": fp,
        "user_note": "Seen on /Users/bob/secret and ghp_abcdefghijklmnopqrstuvwxyz1234567890",
        "dry_run": true
    }))
    .unwrap();
    let (h5, b5) = send_raw_http(
        port,
        &format!(
            "POST /api/feedback/report HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            rep_req.len(),
            rep_req
        ),
    );
    assert!(h5.contains("200 OK"), "report dry_run failed: {h5}\n{b5}");
    let r5: Value = serde_json::from_str(&b5).unwrap();
    assert_eq!(r5["outcome"]["dry_run"], true);
    let body_md = r5["outcome"]["body"].as_str().unwrap();
    assert!(body_md.contains(&format!("[nms-fp:{fp}]")));
    assert!(
        !body_md.contains("bob"),
        "Report leaked username: {body_md}"
    );
    assert!(
        !body_md.contains("alice"),
        "Report leaked username: {body_md}"
    );
    assert!(
        !body_md.contains("ghp_"),
        "Report leaked GitHub token: {body_md}"
    );
    assert!(
        !body_md.contains("sk-ant-"),
        "Report leaked Anthropic key: {body_md}"
    );

    // 6. POST /api/feedback/resolve
    let res_req = serde_json::to_string(&json!({ "fingerprint": fp })).unwrap();
    let (h6, b6) = send_raw_http(
        port,
        &format!(
            "POST /api/feedback/resolve HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nOrigin: http://127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
            res_req.len(),
            res_req
        ),
    );
    assert!(h6.contains("200 OK"), "resolve failed: {h6}\n{b6}");
    let r6: Value = serde_json::from_str(&b6).unwrap();
    assert_eq!(r6["resolved"], true);

    srv.join().unwrap();
    let _ = fs::remove_dir_all(&root);
}
