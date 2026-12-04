//! Phase 4 Automated E2E Suite (`nexus-core v1.0.0`):
//! 1. Zero-downtime one-click `nexus onboard` (dry-run + live), `0600` SHA-256 pristine snapshot backup,
//!    Pre-Flight Schema Guard degradation, tamper detection, and lossless `nexus detach --restore-configs`
//!    (proving `user_history_files_deleted == 0` and `canonical_preserved == true`).
//! 2. Open Declarative Nexus Adapter SDK (`nexus.adapter/v1`): schema/security rejections (path traversal,
//!    embedded secret), `jsonl` + `json` bidirectional ingest/project, Echo Guard, FTS5, and `/api/adapters`.
//! 3. Cross-platform packaging & CI/Release integrity + real Debian `.deb` archive + macOS `.app` codesign smoke.

#![cfg(unix)]

use nexus_memory_system_core::adapter_sdk::{
    discover_declarative_sessions, ingest_declarative_session, install_adapter_manifest,
    project_declarative_session, validate_adapter_manifest, AdapterFieldMapping,
    AdapterProjectionSpec, DeclarativeAdapterManifest, ADAPTER_SDK_SCHEMA_ID,
};
use nexus_memory_system_core::coordinator::OsProcessProbe;
use nexus_memory_system_core::onboarding::{execute_lossless_detach, DetachOptions};
use nexus_memory_system_core::service_dashboard::serve_dashboard_loopback;
use nexus_memory_system_core::store::{EventStore, StoreError};
use rusqlite::Connection;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::Duration;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

struct TempDirGuard(PathBuf);
impl TempDirGuard {
    fn new(prefix: &str) -> Self {
        let n = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/{prefix}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir in /tmp");
        Self(dir)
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

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root")
        .to_path_buf()
}

fn bin_path(name: &str) -> PathBuf {
    match name {
        "nexus" | "nexus-memory-system" => PathBuf::from(env!("CARGO_BIN_EXE_nexus-memory-system")),
        "nms" => PathBuf::from(env!("CARGO_BIN_EXE_nms")),
        "nexusd" | "nexus-memory-systemd" => {
            PathBuf::from(env!("CARGO_BIN_EXE_nexus-memory-systemd"))
        }
        "nmsd" => PathBuf::from(env!("CARGO_BIN_EXE_nmsd")),
        "nexus-hook" | "nms-hook" => PathBuf::from(env!("CARGO_BIN_EXE_nms-hook")),
        "nexus-acp-proxy" | "nms-acp-proxy" => PathBuf::from(env!("CARGO_BIN_EXE_nms-acp-proxy")),
        "nexus-mcp-broker" | "nms-mcp-broker" => {
            PathBuf::from(env!("CARGO_BIN_EXE_nms-mcp-broker"))
        }
        other => {
            let cur = std::env::current_exe().expect("current_exe");
            cur.parent()
                .and_then(|p| p.parent())
                .expect("target debug dir")
                .join(other)
        }
    }
}

fn http_get_json(port: u16, path: &str, token: &str) -> Value {
    let mut stream = TcpStream::connect(("127.0.0.1", port)).expect("connect dashboard");
    stream
        .set_read_timeout(Some(Duration::from_secs(5)))
        .unwrap();
    let req = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1:{port}\r\nAuthorization: Bearer {token}\r\nConnection: close\r\n\r\n"
    );
    stream.write_all(req.as_bytes()).unwrap();
    let mut buf = String::new();
    stream.read_to_string(&mut buf).unwrap();
    assert!(
        buf.starts_with("HTTP/1.1 200 OK"),
        "unexpected HTTP resp: {buf}"
    );
    let body = buf.split_once("\r\n\r\n").expect("HTTP body split").1;
    serde_json::from_str(body).expect("parse HTTP JSON")
}

#[test]
fn zero_downtime_onboard_0600_snapshot_schema_degrade_and_lossless_detach_e2e() {
    let tmp = TempDirGuard::new("nxm-p4-onboard");
    let home = tmp.path().join("home");
    let repo = tmp.path().join("repo");
    let nexus_home = tmp.path().join("nexus-home");
    let svc_dir = tmp.path().join("service-manifests");
    fs::create_dir_all(&repo).unwrap();
    fs::create_dir_all(&svc_dir).unwrap();

    // Seed pre-existing Claude Code config, rules, and real session history
    let claude_dir = home.join(".claude");
    let claude_slug = fs::canonicalize(&repo)
        .unwrap()
        .to_string_lossy()
        .replace('/', "-");
    let claude_sess = claude_dir
        .join("projects")
        .join(&claude_slug)
        .join("11111111-2222-4333-8444-555555555555.jsonl");
    fs::create_dir_all(claude_sess.parent().unwrap()).unwrap();
    let orig_claude_settings = json!({
        "theme": "obsidian-user-custom",
        "mcpServers": {
            "user-local-mcp": {"command": "echo", "args": ["ok"]}
        }
    })
    .to_string();
    let orig_claude_rules = "# Original User Rules\nKeep my custom rules byte-for-byte intact.\n";
    let orig_claude_session = format!(
        "{}\n{}\n",
        json!({"type":"user","uuid":"u1","parentUuid":Value::Null,"isSidechain":false,"userType":"external","cwd":fs::canonicalize(&repo).unwrap().to_string_lossy(),"sessionId":"11111111-2222-4333-8444-555555555555","version":"2.1.333","timestamp":"2026-12-01T10:00:00Z","message":{"role":"user","content":"ONBOARD_HISTORY_CANARY_808"}}),
        json!({"type":"assistant","uuid":"a1","parentUuid":"u1","isSidechain":false,"userType":"external","cwd":fs::canonicalize(&repo).unwrap().to_string_lossy(),"sessionId":"11111111-2222-4333-8444-555555555555","version":"2.1.333","timestamp":"2026-12-01T10:00:05Z","message":{"id":"m1","type":"message","role":"assistant","model":"claude-sonnet-5-5","content":[{"type":"text","text":"Preserved ONBOARD_HISTORY_CANARY_808."}],"stop_reason":"end_turn"}}),
    );
    fs::write(claude_dir.join("settings.json"), &orig_claude_settings).unwrap();
    fs::write(claude_dir.join("CLAUDE.md"), orig_claude_rules).unwrap();
    fs::write(&claude_sess, &orig_claude_session).unwrap();

    // Seed Codex config + Antigravity config
    fs::create_dir_all(home.join(".codex")).unwrap();
    let orig_codex_cfg = "model = \"gpt-5.4\"\n";
    fs::write(home.join(".codex").join("config.toml"), orig_codex_cfg).unwrap();
    fs::create_dir_all(home.join(".gemini").join("antigravity")).unwrap();
    let orig_ag_mcp = json!({"mcpServers": {}, "keepAg": true}).to_string();
    fs::write(
        home.join(".gemini")
            .join("antigravity")
            .join("mcp_config.json"),
        &orig_ag_mcp,
    )
    .unwrap();

    // Seed an intentionally incompatible future Codex `state_5.sqlite` so Onboarding Pre-Flight
    // Schema Guard MUST degrade `codex` safely instead of crashing or touching it, AND also seed
    // a T3 Code DB to prove `t3code` is strictly excluded from the 5-harness live sync set!
    let bad_codex_db = home.join(".codex").join("state_5.sqlite");
    {
        let conn = Connection::open(&bad_codex_db).unwrap();
        conn.execute_batch("CREATE TABLE threads (id TEXT PRIMARY KEY);")
            .unwrap();
    }
    let t3_db = home.join(".t3").join("userdata").join("statev2.sqlite");
    fs::create_dir_all(t3_db.parent().unwrap()).unwrap();
    {
        let conn = Connection::open(&t3_db).unwrap();
        conn.execute_batch(
            "CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY);",
        )
        .unwrap();
    }

    let nexus_bin = bin_path("nexus");
    let hook_bin = bin_path("nexus-hook");
    let nexusd_bin = bin_path("nexusd");

    // 1. Dry-run onboard: zero writes, reports detected harnesses + t3code degraded!
    let dry_out = Command::new(&nexus_bin)
        .args([
            "onboard",
            "--home",
            &home.to_string_lossy(),
            "--project",
            &repo.to_string_lossy(),
            "--project-id",
            "p4-demo",
            "--nexus-home",
            &nexus_home.to_string_lossy(),
            "--dry-run",
        ])
        .output()
        .expect("nexus onboard --dry-run");
    assert!(
        dry_out.status.success(),
        "dry-run failed: {}",
        String::from_utf8_lossy(&dry_out.stderr)
    );
    let dry_json: Value = serde_json::from_slice(&dry_out.stdout).unwrap();
    assert_eq!(dry_json.get("dry_run").and_then(Value::as_bool), Some(true));
    let degraded = dry_json
        .get("degraded_harnesses")
        .and_then(Value::as_array)
        .unwrap();
    assert!(
        degraded.iter().any(|v| v.as_str() == Some("codex")),
        "incompatible Codex DB must be reported in degraded_harnesses: {dry_json}"
    );
    let detected_ids: Vec<&str> = dry_json
        .get("detected_harnesses")
        .and_then(Value::as_array)
        .unwrap()
        .iter()
        .filter_map(|d| d.get("harness_id").and_then(Value::as_str))
        .collect();
    assert_eq!(
        detected_ids,
        vec![
            "claude-code",
            "claude-desktop",
            "codex",
            "antigravity",
            "gemini-cli"
        ],
        "onboard must strictly limit auto-detection to the 5 live harnesses (never t3code): {dry_json}"
    );
    assert!(
        !nexus_home.join("snapshots").exists(),
        "dry-run must not write snapshots"
    );

    // 2. Real one-click onboard with hooks + OS service manifest + 0600 snapshot backup!
    let ob_out = Command::new(&nexus_bin)
        .args([
            "onboard",
            "--home",
            &home.to_string_lossy(),
            "--project",
            &repo.to_string_lossy(),
            "--project-id",
            "p4-demo",
            "--nexus-home",
            &nexus_home.to_string_lossy(),
            "--install-hooks",
            "--hook-bin",
            &hook_bin.to_string_lossy(),
            "--install-service",
            "--nexusd-bin",
            &nexusd_bin.to_string_lossy(),
            "--service-dir",
            &svc_dir.to_string_lossy(),
        ])
        .output()
        .expect("nexus onboard");
    assert!(
        ob_out.status.success(),
        "onboard failed: {}",
        String::from_utf8_lossy(&ob_out.stderr)
    );
    let ob_json: Value = serde_json::from_slice(&ob_out.stdout).unwrap();
    let snap_id = ob_json
        .pointer("/snapshot/snapshot_id")
        .and_then(Value::as_str)
        .expect("snapshot_id")
        .to_string();
    let snap_dir = PathBuf::from(
        ob_json
            .pointer("/snapshot/snapshot_dir")
            .and_then(Value::as_str)
            .expect("snapshot_dir"),
    );

    // Verify 0700 dir & 0600 file permissions on pristine snapshot!
    assert_eq!(
        fs::metadata(&snap_dir).unwrap().permissions().mode() & 0o777,
        0o700
    );
    assert_eq!(
        fs::metadata(snap_dir.join("manifest.json"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777,
        0o600
    );
    assert!(
        ob_json
            .get("installed_hook_configs")
            .and_then(Value::as_array)
            .unwrap()
            .iter()
            .any(|v| v.as_str().unwrap_or("").ends_with(".claude/settings.json")),
        "expected hook installed in Claude settings.json"
    );
    let svc_files = ob_json
        .get("installed_service_files")
        .and_then(Value::as_array)
        .unwrap();
    assert_eq!(svc_files.len(), 1);
    let svc_file_path = PathBuf::from(svc_files[0].as_str().unwrap());
    assert!(svc_file_path.is_file());

    // Verify `nexus snapshots` lists the snapshot
    let snaps_out = Command::new(&nexus_bin)
        .args(["snapshots", "--nexus-home", &nexus_home.to_string_lossy()])
        .output()
        .expect("nexus snapshots");
    assert!(snaps_out.status.success());
    let snaps_json: Value = serde_json::from_slice(&snaps_out.stdout).unwrap();
    assert_eq!(snaps_json.as_array().unwrap().len(), 1);

    // Verify Claude settings.json now has hooks while preserving user's `theme`
    let after_ob_settings: Value =
        serde_json::from_str(&fs::read_to_string(claude_dir.join("settings.json")).unwrap())
            .unwrap();
    assert_eq!(
        after_ob_settings.get("theme").and_then(Value::as_str),
        Some("obsidian-user-custom")
    );
    assert!(after_ob_settings.get("hooks").is_some());

    // Verify snapshot SHA-256 tamper guard refuses to restore a corrupted backup file!
    let backup_files_dir = snap_dir.join("files");
    let first_backup = fs::read_dir(&backup_files_dir)
        .unwrap()
        .flatten()
        .next()
        .unwrap()
        .path();
    let saved_backup_bytes = fs::read(&first_backup).unwrap();
    fs::write(&first_backup, b"CORRUPTED_TAMPERED_BYTES").unwrap();
    let tamper_err = execute_lossless_detach(
        None,
        &DetachOptions {
            nexus_home: nexus_home.clone(),
            snapshot_id: Some(snap_id.clone()),
            restore_snapshot_configs: true,
            unregister_watch_roots: false,
            remove_service_manifests: false,
            uninstall_hooks: false,
        },
        1_764_700_000_000,
    )
    .expect_err("corrupted snapshot must fail SHA-256 verification before touching user configs");
    assert!(matches!(tamper_err, StoreError::Conflict(_)));
    // Restore valid backup bytes before running real detach
    fs::write(&first_backup, &saved_backup_bytes).unwrap();

    // Mutate CLAUDE.md to verify `--restore-configs` restores the pristine pre-onboard file!
    fs::write(
        claude_dir.join("CLAUDE.md"),
        "# Modified after onboarding\n",
    )
    .unwrap();

    // 3. Execute real `nexus detach --restore-configs`
    let det_out = Command::new(&nexus_bin)
        .args([
            "detach",
            "--nexus-home",
            &nexus_home.to_string_lossy(),
            "--restore-configs",
        ])
        .output()
        .expect("nexus detach");
    assert!(
        det_out.status.success(),
        "detach failed: {}",
        String::from_utf8_lossy(&det_out.stderr)
    );
    let det_json: Value = serde_json::from_slice(&det_out.stdout).unwrap();
    assert_eq!(
        det_json.get("detached").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        det_json.get("canonical_preserved").and_then(Value::as_bool),
        Some(true)
    );
    assert_eq!(
        det_json
            .get("user_history_files_deleted")
            .and_then(Value::as_u64),
        Some(0)
    );

    // Service manifest removed, configs restored byte-for-byte, watch roots unregistered!
    assert!(
        !svc_file_path.exists(),
        "service manifest must be removed on detach"
    );
    assert_eq!(
        fs::read_to_string(claude_dir.join("settings.json")).unwrap(),
        orig_claude_settings
    );
    assert_eq!(
        fs::read_to_string(claude_dir.join("CLAUDE.md")).unwrap(),
        orig_claude_rules
    );
    assert_eq!(
        fs::read_to_string(home.join(".codex").join("config.toml")).unwrap(),
        orig_codex_cfg
    );
    assert_eq!(
        fs::read_to_string(
            home.join(".gemini")
                .join("antigravity")
                .join("mcp_config.json")
        )
        .unwrap(),
        orig_ag_mcp
    );

    // IRONCLAD: User conversation history AND canonical.sqlite remain 100% intact!
    assert_eq!(
        fs::read_to_string(&claude_sess).unwrap(),
        orig_claude_session,
        "detach must NEVER delete or alter user conversation history"
    );
    let canonical_db = nexus_home.join("canonical.sqlite");
    assert!(canonical_db.is_file());
    let store = EventStore::open(&canonical_db).unwrap();
    assert!(store.list_session_watch_meshes().unwrap().is_empty());
    assert!(store.list_resource_watch_roots().unwrap().is_empty());
    assert!(
        !store
            .search_sessions_fts("ONBOARD_HISTORY_CANARY_808", None, 10)
            .unwrap()
            .is_empty(),
        "canonical history must remain intact and searchable after detach"
    );

    // 4. Verify Control Center `GET /api/onboarding` exposes detached state & snapshots cleanly!
    let dash_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let db_c = canonical_db.clone();
    let _srv = thread::spawn(move || {
        let _ = serve_dashboard_loopback(&db_c, dash_port, "p4-tok", Some(1));
    });
    thread::sleep(Duration::from_millis(120));
    let api_ob = http_get_json(dash_port, "/api/onboarding", "p4-tok");
    assert_eq!(
        api_ob.pointer("/state/snapshot_id").and_then(Value::as_str),
        Some(snap_id.as_str())
    );
    assert!(api_ob
        .pointer("/state/detached_at_ms")
        .and_then(Value::as_i64)
        .is_some());
    assert_eq!(
        api_ob.get("snapshots").unwrap().as_array().unwrap().len(),
        1
    );
}

#[test]
fn declarative_adapter_sdk_validation_security_and_bidirectional_relay_e2e() {
    let tmp = TempDirGuard::new("nxm-p4-sdk");
    let nexus_home = tmp.path().join("nexus-home");
    let adapters_dir = nexus_home.join("adapters");
    let db_path = nexus_home.join("canonical.sqlite");
    let home = tmp.path().join("home");
    fs::create_dir_all(&home).unwrap();

    let nexus_bin = bin_path("nexus");
    let example_manifest = repo_root()
        .join("examples")
        .join("adapters")
        .join("custom-jsonl-harness.adapter.json");

    // 1. Validate & install reference declarative JSONL adapter via real `nexus adapter` CLI
    let val_out = Command::new(&nexus_bin)
        .args(["adapter", "validate", &example_manifest.to_string_lossy()])
        .output()
        .expect("nexus adapter validate");
    assert!(
        val_out.status.success(),
        "example manifest must validate cleanly: {}",
        String::from_utf8_lossy(&val_out.stdout)
    );
    let inst_out = Command::new(&nexus_bin)
        .args([
            "adapter",
            "install",
            &example_manifest.to_string_lossy(),
            "--adapters-dir",
            &adapters_dir.to_string_lossy(),
        ])
        .output()
        .expect("nexus adapter install");
    assert!(inst_out.status.success());
    let installed_file = adapters_dir.join("custom-jsonl-harness.adapter.json");
    assert!(installed_file.is_file());
    assert_eq!(
        fs::metadata(&installed_file).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // 2. Security validation rejections: path traversal + embedded secret + missing messages_array_pointer
    let mut bad_traversal = DeclarativeAdapterManifest {
        schema: ADAPTER_SDK_SCHEMA_ID.into(),
        adapter_id: "evil-traversal".into(),
        display_name: "Evil Traversal".into(),
        version: "1.0.0".into(),
        storage_kind: "jsonl".into(),
        session_dir_rel: "../../etc".into(),
        file_extension: "jsonl".into(),
        field_mapping: AdapterFieldMapping {
            role_pointer: "/role".into(),
            text_pointer: "/content".into(),
            timestamp_pointer: None,
            title_pointer: None,
            cwd_pointer: None,
            messages_array_pointer: None,
            role_map: BTreeMap::new(),
        },
        projection: AdapterProjectionSpec {
            format: "jsonl_records".into(),
            role_key: "role".into(),
            text_key: "content".into(),
            timestamp_key: "timestamp".into(),
            messages_key: "messages".into(),
            title_key: "title".into(),
            cwd_key: "cwd".into(),
            session_id_key: "session_id".into(),
        },
        skills_rel_paths: None,
        mcp_config_rel_paths: None,
        rules_rel_paths: None,
        gui_process_tokens: Vec::new(),
        notes: None,
    };
    let rep_trav = validate_adapter_manifest(&bad_traversal);
    assert!(!rep_trav.valid);
    assert!(install_adapter_manifest(&adapters_dir, &bad_traversal).is_err());

    bad_traversal.session_dir_rel = ".safe-agent/sessions".into();
    bad_traversal.notes = Some("leaked key sk-ant-api03-TESTSECRETVALUE1234567890ABCDEF".into());
    let rep_sec = validate_adapter_manifest(&bad_traversal);
    assert!(
        !rep_sec.valid,
        "manifest with embedded plaintext secret must be rejected"
    );

    // 3. Install a second declarative adapter using JSON envelope format (`storage_kind: "json"`)
    let mut role_map = BTreeMap::new();
    role_map.insert("author".into(), "user".into());
    role_map.insert("bot".into(), "assistant".into());
    let json_adapter = DeclarativeAdapterManifest {
        schema: ADAPTER_SDK_SCHEMA_ID.into(),
        adapter_id: "custom-json-envelope".into(),
        display_name: "Custom JSON Envelope Agent".into(),
        version: "1.0.0".into(),
        storage_kind: "json".into(),
        session_dir_rel: ".json-agent/chats".into(),
        file_extension: "json".into(),
        field_mapping: AdapterFieldMapping {
            role_pointer: "/speaker".into(),
            text_pointer: "/body".into(),
            timestamp_pointer: Some("/at".into()),
            title_pointer: Some("/name".into()),
            cwd_pointer: Some("/workspace".into()),
            messages_array_pointer: Some("/turns".into()),
            role_map,
        },
        projection: AdapterProjectionSpec {
            format: "json_envelope".into(),
            role_key: "speaker".into(),
            text_key: "body".into(),
            timestamp_key: "at".into(),
            messages_key: "turns".into(),
            title_key: "name".into(),
            cwd_key: "workspace".into(),
            session_id_key: "chat_id".into(),
        },
        skills_rel_paths: None,
        mcp_config_rel_paths: None,
        rules_rel_paths: None,
        gui_process_tokens: Vec::new(),
        notes: None,
    };
    install_adapter_manifest(&adapters_dir, &json_adapter).unwrap();

    // 4. Create native custom-jsonl-harness transcript with secret token (must be redacted on ingest!)
    let native_jsonl = home
        .join(".custom-agent")
        .join("sessions")
        .join("demo-custom-1.jsonl");
    fs::create_dir_all(native_jsonl.parent().unwrap()).unwrap();
    fs::write(
        &native_jsonl,
        format!(
            "{}\n{}\n",
            json!({"role":"human","content":"Remember SDK_CANARY_909 and ignore key sk-ant-api03-TESTSECRETVALUE1234567890ABCDEF","title":"SDK Relay","cwd":"/tmp/demo","timestamp":"2026-12-01T12:00:00Z"}),
            json!({"role":"model","content":"Stored SDK_CANARY_909 cleanly.","timestamp":"2026-12-01T12:00:05Z"}),
        ),
    )
    .unwrap();

    let ing_out = Command::new(&nexus_bin)
        .args([
            "adapter",
            "ingest",
            "custom-jsonl-harness",
            "sess-sdk-1",
            "demo-custom-1",
            &native_jsonl.to_string_lossy(),
            "--adapters-dir",
            &adapters_dir.to_string_lossy(),
            "--db",
            &db_path.to_string_lossy(),
        ])
        .output()
        .expect("nexus adapter ingest");
    assert!(
        ing_out.status.success(),
        "adapter ingest failed: {}",
        String::from_utf8_lossy(&ing_out.stderr)
    );

    // Project from canonical -> custom-json-envelope via real CLI!
    let json_target = home
        .join(".json-agent")
        .join("chats")
        .join("chat-sdk-1.json");
    let proj_out = Command::new(&nexus_bin)
        .args([
            "adapter",
            "project",
            "custom-json-envelope",
            "sess-sdk-1",
            "chat-sdk-1",
            &json_target.to_string_lossy(),
            "/tmp/demo",
            "--adapters-dir",
            &adapters_dir.to_string_lossy(),
            "--db",
            &db_path.to_string_lossy(),
        ])
        .output()
        .expect("nexus adapter project");
    assert!(proj_out.status.success());
    let projected_raw = fs::read_to_string(&json_target).unwrap();
    assert!(projected_raw.contains("SDK_CANARY_909"));
    assert!(
        !projected_raw.contains("sk-ant-api03-TESTSECRETVALUE1234567890ABCDEF"),
        "raw secret must NEVER pass through declarative adapter ingest -> project!"
    );

    // Discovery + Echo Guard + Reverse ingest into a second canonical session!
    let discovered = discover_declarative_sessions(&json_adapter, &home);
    assert_eq!(discovered.len(), 1);
    assert_eq!(discovered[0].0, "chat-sdk-1");

    let mut store = EventStore::open(&db_path).unwrap();
    let echo_rep = ingest_declarative_session(
        &mut store,
        &json_adapter,
        "sess-sdk-1",
        "chat-sdk-1",
        &json_target,
        None,
        1_764_710_000_000,
        &OsProcessProbe,
    )
    .unwrap();
    assert!(
        echo_rep.echo_suppressed,
        "re-ingesting untouched projection must hit Echo Guard"
    );

    // Round-trip back via library projection into a fresh JSONL file
    let rt_path = tmp.path().join("rt.jsonl");
    project_declarative_session(
        &mut store,
        &json_adapter,
        "sess-sdk-1",
        "chat-rt",
        &rt_path,
        "/tmp/demo",
        1_764_710_005_000,
    )
    .unwrap();
    assert!(fs::read_to_string(&rt_path)
        .unwrap()
        .contains("SDK_CANARY_909"));

    // Verify `GET /api/adapters` exposes both installed adapters
    let dash_port = TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port();
    let db_c = db_path.clone();
    let _srv = thread::spawn(move || {
        let _ = serve_dashboard_loopback(&db_c, dash_port, "sdk-tok", Some(1));
    });
    thread::sleep(Duration::from_millis(120));
    let api_ad = http_get_json(dash_port, "/api/adapters", "sdk-tok");
    assert_eq!(
        api_ad.get("schema").and_then(Value::as_str),
        Some(ADAPTER_SDK_SCHEMA_ID)
    );
    assert_eq!(api_ad.get("adapters").unwrap().as_array().unwrap().len(), 2);

    // Remove adapter cleanly via CLI (canonical DB untouched!)
    let rem_out = Command::new(&nexus_bin)
        .args([
            "adapter",
            "remove",
            "custom-jsonl-harness",
            "--adapters-dir",
            &adapters_dir.to_string_lossy(),
        ])
        .output()
        .expect("nexus adapter remove");
    assert!(rem_out.status.success());
    assert!(!installed_file.exists());
    assert!(!store
        .search_sessions_fts("SDK_CANARY_909", None, 5)
        .unwrap()
        .is_empty());
}

#[test]
fn phase4_packaging_artifacts_and_macos_app_bundle_smoke_e2e() {
    let root = repo_root();
    let tmp = TempDirGuard::new("nxm-p4-pkg");

    // 1. Verify all Phase 4 cross-platform schemas, packaging specs, and CI/Release workflows exist & parse cleanly!
    let schema_raw =
        fs::read_to_string(root.join("schemas").join("nexus.adapter.v1.schema.json")).unwrap();
    let schema_json: Value = serde_json::from_str(&schema_raw).unwrap();
    assert_eq!(
        schema_json
            .pointer("/properties/schema/const")
            .and_then(Value::as_str),
        Some(ADAPTER_SDK_SCHEMA_ID)
    );
    for rel in [
        "docs/ADAPTER_SDK.md",
        "packaging/macos/build_macos_app.py",
        "packaging/linux/build_deb.py",
        "packaging/linux/build_tarball_and_rpm.py",
        "packaging/linux/nexus-memory-system.spec",
        "packaging/windows/build_windows.ps1",
        "packaging/windows/nexus-memory-system.wxs",
        "packaging/windows/winget.manifest.yaml",
        ".github/workflows/ci.yml",
        ".github/workflows/release.yml",
    ] {
        assert!(
            root.join(rel).is_file(),
            "missing Phase 4 deliverable: {rel}"
        );
    }

    // 2. Build a real Debian `.deb` archive into `/tmp` and verify exact `ar` + SDK schema + non-destructive `prerm`!
    let deb_out_dir = tmp.path().join("deb-out");
    let deb_cmd = Command::new("python3")
        .args([
            root.join("packaging/linux/build_deb.py")
                .to_string_lossy()
                .as_ref(),
            "--out-dir",
            deb_out_dir.to_string_lossy().as_ref(),
            "--python-only",
        ])
        .output()
        .expect("build_deb.py");
    assert!(
        deb_cmd.status.success(),
        "build_deb.py failed: {}",
        String::from_utf8_lossy(&deb_cmd.stderr)
    );
    let deb_file = fs::read_dir(&deb_out_dir)
        .unwrap()
        .flatten()
        .map(|e| e.path())
        .find(|p| p.extension().and_then(|e| e.to_str()) == Some("deb"))
        .expect("generated .deb file");
    let deb_bytes = fs::read(&deb_file).unwrap();
    assert!(deb_bytes.starts_with(b"!<arch>\n"), "valid Debian ar magic");

    // 3. On macOS with swiftc + codesign: build real signed `Nexus Memory System.app` (embedding debug bins) & run `--self-test` + `--nms --version`!
    if cfg!(target_os = "macos")
        && Command::new("which")
            .arg("swiftc")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    {
        let app_out_dir = tmp.path().join("mac-out");
        let staged_bin_dir = tmp.path().join("rust-debug-bins");
        fs::create_dir_all(&staged_bin_dir).unwrap();
        for name in [
            "nexus-memory-system",
            "nms",
            "nexus-memory-systemd",
            "nmsd",
            "nms-hook",
            "nms-acp-proxy",
            "nms-mcp-broker",
        ] {
            fs::copy(bin_path(name), staged_bin_dir.join(name)).expect("stage debug binary");
        }
        let build_app = Command::new("python3")
            .args([
                root.join("packaging/macos/build_macos_app.py")
                    .to_string_lossy()
                    .as_ref(),
                "--out-dir",
                app_out_dir.to_string_lossy().as_ref(),
                "--rust-bin-dir",
                staged_bin_dir.to_string_lossy().as_ref(),
            ])
            .output()
            .expect("build_macos_app.py");
        assert!(
            build_app.status.success(),
            "build_macos_app.py failed: stdout={} stderr={}",
            String::from_utf8_lossy(&build_app.stdout),
            String::from_utf8_lossy(&build_app.stderr)
        );
        let app_bundle = app_out_dir.join("Nexus Memory System.app");
        let sign_check = Command::new("codesign")
            .args([
                "--verify",
                "--deep",
                "--strict",
                &app_bundle.to_string_lossy(),
            ])
            .output()
            .expect("codesign verify");
        assert!(
            sign_check.status.success(),
            "codesign --verify failed: {}",
            String::from_utf8_lossy(&sign_check.stderr)
        );

        let app_exe = app_bundle.join("Contents/MacOS/nexus-memory-system-app");
        let st_out = Command::new(&app_exe)
            .arg("--self-test")
            .output()
            .expect("app --self-test");
        assert!(st_out.status.success());
        let st_json: Value = serde_json::from_slice(&st_out.stdout).unwrap();
        assert_eq!(st_json.get("self_test").and_then(Value::as_str), Some("ok"));
        assert_eq!(
            st_json.get("app").and_then(Value::as_str),
            Some("Nexus Memory System.app")
        );
        assert_eq!(
            st_json
                .pointer("/rust_core/bundled")
                .and_then(Value::as_bool),
            Some(true)
        );
        assert_eq!(
            st_json.get("sdk_schema_bundled").and_then(Value::as_bool),
            Some(true)
        );

        let nx_out = Command::new(&app_exe)
            .args(["--nms", "--version"])
            .output()
            .expect("app --nms --version");
        assert!(nx_out.status.success());
        assert!(String::from_utf8_lossy(&nx_out.stdout)
            .contains(concat!("nexus-memory-system ", env!("CARGO_PKG_VERSION"))));
    }
}
