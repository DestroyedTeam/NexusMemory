//! End-to-End Verification Suite for Nexus Memory v2 (`v0.4.0`):
//! 1. Real-world user scenario: Claude Code adds Skill + MCP (with secret) + runs Session with
//!    Skill & MCP tool calls -> `nexusd` auto-syncs Skill, secret-stripped MCP TOML, and Session
//!    with paired `function_call`/`function_call_output` to Codex in real time!
//! 2. Bounded Storage Hygiene: deduplicated rolling backups with strict count & byte ceilings,
//!    CAS blob dedup + refcount GC, orphan `.nexus-tmp-*` cleanup, SQLite WAL truncation, and
//!    10 MiB JSONL `O(delta)` incremental tail latency (< 100 ms)!
//! 3. OS Vault / `PrivateFileVault`, ACP JSON-RPC `-32001` lock proxy, Mode A bounded-LRU VFS
//!    (with strict SQLite WAL exemption & `-EBUSY`), OS service manifests, and `127.0.0.1` Dashboard!
//! 4. Full 12 Tier-2 Harnesses (`cursor`, `windsurf`, `cline-roo`, `dsh`, `goose`, `continue`,
//!    `zed`, `aider`, `kiro`, `amp`, `trae`, `warp-oz`) bidirectional incremental round-trip +
//!    Python `v0.0.1` differential parity!

use nexus_core::acp_proxy::{AcpClientAction, AcpProxyState, ACP_ERR_SESSION_LOCKED};
use nexus_core::coordinator::{AcquireMode, AcquireRequest, OsProcessProbe};
use nexus_core::ipc::{send_ipc_unix, IpcRequest, IpcResponse};
use nexus_core::service_dashboard::{generate_os_service_manifest, serve_dashboard_loopback};
use nexus_core::storage_gc::GcPolicy;
use nexus_core::store::{EventDraft, EventStore};
use nexus_core::time_util::now_epoch_ms;
use nexus_core::vault::{resolve_mcp_env_template, PrivateFileVault, SecretVault};
use nexus_core::vfs::{is_vfs_exempt_path, NexusVfsBackend, VfsError};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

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
    if cfg!(unix) {
        PathBuf::from(format!("/tmp/nxm-{tag}-{}.sock", std::process::id()))
    } else {
        std::env::temp_dir().join(format!("nxm-{tag}-{}.sock", std::process::id()))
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
    let bin = env!("CARGO_BIN_EXE_nexusd");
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
    panic!(
        "nexusd did not become ready within 15s at {}",
        sock.display()
    );
}

fn sample_draft(session_id: &str, event_id: &str, role: &str, text: &str) -> EventDraft {
    let mut p = BTreeMap::new();
    p.insert("role".into(), Value::String(role.into()));
    p.insert("text".into(), Value::String(text.into()));
    EventDraft {
        event_id: event_id.into(),
        session_id: session_id.into(),
        actor_id: "test:seed".into(),
        fencing_token: "1".into(),
        event_type: "message.appended".into(),
        recorded_at: "2026-11-28T01:10:00Z".into(),
        payload: p,
    }
}

#[test]
fn user_scenario_claude_code_skill_mcp_and_session_auto_syncs_to_codex_live() {
    let root = tmp_dir("claude-codex-live");
    let db = root.join("canonical.sqlite");
    let sock = short_sock("cccdx");
    let proj = root.join("workspace-app");
    let canon_skills = root.join("canonical-skills");
    fs::create_dir_all(proj.join(".claude").join("skills")).unwrap();
    fs::create_dir_all(proj.join(".codex")).unwrap();

    // Existing Codex user preference in `.codex/config.toml` that MUST be preserved surgically!
    let codex_toml = proj.join(".codex").join("config.toml");
    fs::write(
        &codex_toml,
        "model = \"gpt-5-codex\"\napproval_policy = \"on-request\"\n",
    )
    .unwrap();

    // Session transcript paths for Claude Code and Codex
    let cc_jsonl = root.join("claude-proj-session.jsonl");
    let codex_jsonl = root.join("codex-rollout-proj.jsonl");
    fs::write(&cc_jsonl, "").unwrap();
    fs::write(&codex_jsonl, "").unwrap();

    // Start real `nexusd` with fast background watcher (35 ms) + eager sibling projection
    let _daemon = spawn_nexusd(&db, &sock, 35, true);

    // 1. Register project Resource Watch Root covering `claude-code` & `codex`
    let rw_resp = send_ipc_unix(
        &sock,
        &IpcRequest::RegisterResourceWatch {
            watch_id: "rw-proj-app".into(),
            scope: "project".into(),
            project_id: Some("workspace-app".into()),
            base_root: proj.to_string_lossy().into_owned(),
            canonical_skills_root: Some(canon_skills.to_string_lossy().into_owned()),
            harnesses: vec!["claude-code".into(), "codex".into()],
            auto_sync_skills: true,
            auto_sync_mcp: true,
            auto_sync_rules: true,
        },
    )
    .unwrap();
    assert!(matches!(rw_resp, IpcResponse::ResourceWatchSaved { .. }));

    // 2. Bind canonical project session across `claude-code` and `codex`
    send_ipc_unix(
        &sock,
        &IpcRequest::BindHarnessSession {
            session_id: "sess-proj-live".into(),
            harness_id: "claude-code".into(),
            native_session_id: "cc-native-01".into(),
            native_locator: cc_jsonl.to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    send_ipc_unix(
        &sock,
        &IpcRequest::BindHarnessSession {
            session_id: "sess-proj-live".into(),
            harness_id: "codex".into(),
            native_session_id: "codex-native-01".into(),
            native_locator: codex_jsonl.to_string_lossy().into_owned(),
        },
    )
    .unwrap();

    // 3. USER ACTION in Claude Code:
    //    (a) Add a brand-new Skill `.claude/skills/pr-reviewer/SKILL.md`
    let skill_dir = proj.join(".claude").join("skills").join("pr-reviewer");
    fs::create_dir_all(&skill_dir).unwrap();
    fs::write(
        skill_dir.join("SKILL.md"),
        "---\nname: pr-reviewer\ndescription: Deterministic PR checklist\n---\nAlways check tests & diff.\n",
    )
    .unwrap();

    //    (b) Add a brand-new MCP server `"github"` with a raw GitHub token in `.mcp.json`
    let raw_secret = "ghp_LiveTestSecretToken1234567890abcdef";
    let claude_mcp = proj.join(".mcp.json");
    fs::write(
        &claude_mcp,
        serde_json::to_string_pretty(&json!({
            "mcpServers": {
                "github": {
                    "command": "npx",
                    "args": ["-y", "@modelcontextprotocol/server-github"],
                    "env": {
                        "GITHUB_TOKEN": raw_secret,
                        "GITHUB_API_VERSION": "2022-11-28"
                    }
                }
            }
        }))
        .unwrap(),
    )
    .unwrap();

    //    (c) Run a Claude Code project session turn that invokes BOTH the new Skill AND the MCP tool!
    let cc_lines = [
        json!({
            "type": "user",
            "uuid": "u-1",
            "cwd": proj.to_string_lossy(),
            "timestamp": "2026-11-28T01:15:00Z",
            "message": {"role": "user", "content": "Use pr-reviewer skill and github MCP to review PR #42."}
        }),
        json!({
            "type": "assistant",
            "uuid": "a-1",
            "cwd": proj.to_string_lossy(),
            "timestamp": "2026-11-28T01:15:01Z",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "text", "text": "Invoking pr-reviewer skill and fetching PR #42 via GitHub MCP."},
                    {"type": "tool_use", "id": "call_skill_1", "name": "Skill", "input": {"skill": "pr-reviewer"}},
                    {"type": "tool_use", "id": "call_mcp_1", "name": "mcp__github__get_pull_request", "input": {"number": 42}}
                ]
            }
        }),
        json!({
            "type": "user",
            "uuid": "u-2-toolres",
            "cwd": proj.to_string_lossy(),
            "timestamp": "2026-11-28T01:15:02Z",
            "message": {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "call_skill_1", "content": "Loaded pr-reviewer checklist."},
                    {"type": "tool_result", "tool_use_id": "call_mcp_1", "content": "{\"pr\":42,\"state\":\"open\",\"checks\":\"green\"}"}
                ]
            }
        }),
        json!({
            "type": "assistant",
            "uuid": "a-2",
            "cwd": proj.to_string_lossy(),
            "timestamp": "2026-11-28T01:15:03Z",
            "message": {
                "role": "assistant",
                "content": [{"type": "text", "text": "PR #42 checks are green and matches pr-reviewer standards."}]
            }
        }),
    ];
    let mut cc_payload = cc_lines
        .iter()
        .map(|v| serde_json::to_string(v).unwrap())
        .collect::<Vec<_>>()
        .join("\n");
    cc_payload.push('\n');
    fs::write(&cc_jsonl, cc_payload).unwrap();

    // 4. WAIT for `nexusd` background watcher (ZERO manual sync calls!) to sync ALL THREE to Codex!
    let codex_skill_md = proj
        .join(".codex")
        .join("skills")
        .join("pr-reviewer")
        .join("SKILL.md");
    let deadline = Instant::now() + Duration::from_secs(if cfg!(windows) { 15 } else { 4 });
    let mut synced_all = false;
    while Instant::now() < deadline {
        let skill_ready = codex_skill_md.is_file();
        let toml_ready = fs::read_to_string(&codex_toml)
            .map(|s| s.contains("[mcp_servers.github]"))
            .unwrap_or(false);
        let sess_ready = fs::read_to_string(&codex_jsonl)
            .map(|s| {
                s.contains("mcp__github__get_pull_request") && s.contains("PR #42 checks are green")
            })
            .unwrap_or(false);
        if skill_ready && toml_ready && sess_ready {
            synced_all = true;
            break;
        }
        thread::sleep(Duration::from_millis(35));
    }
    assert!(
        synced_all,
        "nexusd failed to auto-sync Skill + MCP + Session to Codex within 4s"
    );

    // 5. Verify Skill deployed as independent regular file (NEVER symlink!)
    let sk_meta = fs::symlink_metadata(&codex_skill_md).unwrap();
    assert!(!sk_meta.file_type().is_symlink());
    assert!(fs::read_to_string(&codex_skill_md)
        .unwrap()
        .contains("Deterministic PR checklist"));

    // 6. Verify Codex MCP config preserved `model = "gpt-5-codex"` AND stripped raw secret to `${GITHUB_TOKEN}`!
    let codex_toml_txt = fs::read_to_string(&codex_toml).unwrap();
    assert!(codex_toml_txt.contains("model = \"gpt-5-codex\""));
    assert!(codex_toml_txt.contains("approval_policy = \"on-request\""));
    assert!(codex_toml_txt.contains("[mcp_servers.github]"));
    assert!(codex_toml_txt.contains("GITHUB_TOKEN = \"${GITHUB_TOKEN}\""));
    assert!(codex_toml_txt.contains("GITHUB_API_VERSION = \"2022-11-28\""));
    assert!(
        !codex_toml_txt.contains(raw_secret),
        "raw GitHub secret leaked into Codex config.toml!"
    );

    // Verify canonical SQLite contains ZERO plaintext secret!
    let raw_db_bytes = fs::read(&db).unwrap();
    assert!(
        !String::from_utf8_lossy(&raw_db_bytes).contains(raw_secret),
        "raw GitHub secret leaked into canonical.sqlite!"
    );

    // 7. Verify Codex rollout `.jsonl` has BOTH conversation AND paired `function_call`/`function_call_output`!
    let codex_txt = fs::read_to_string(&codex_jsonl).unwrap();
    assert!(codex_txt.contains("\"type\":\"function_call\""));
    assert!(codex_txt.contains("\"name\":\"Skill\""));
    assert!(codex_txt.contains("\"call_id\":\"call_skill_1\""));
    assert!(codex_txt.contains("\"name\":\"mcp__github__get_pull_request\""));
    assert!(codex_txt.contains("\"call_id\":\"call_mcp_1\""));
    assert!(codex_txt.contains("\"type\":\"function_call_output\""));
    assert!(codex_txt.contains("Loaded pr-reviewer checklist."));

    // 8. Verify ZERO echo loop on subsequent WatchTick!
    let tick = send_ipc_unix(&sock, &IpcRequest::WatchTick { eager_sync: true }).unwrap();
    match tick {
        IpcResponse::WatchTickCompleted { report } => {
            assert_eq!(report.events_appended, 0);
            assert_eq!(report.resource_skills_synced, 0);
            assert_eq!(report.resource_mcp_synced, 0);
        }
        other => panic!("unexpected watch tick response: {other:?}"),
    }

    // 9. Verify `Doctor` & `RunMaintenanceGc` IPC health checks
    let doc = send_ipc_unix(&sock, &IpcRequest::Doctor).unwrap();
    match doc {
        IpcResponse::DoctorSummary { report } => {
            assert_eq!(
                report.schema_version,
                nexus_core::store::CURRENT_STORE_SCHEMA_VERSION
            );
            assert_eq!(report.skill_count, 1);
            assert_eq!(report.mcp_server_count, 1);
            assert!(report.event_count >= 6);
        }
        other => panic!("unexpected doctor response: {other:?}"),
    }
    let gc = send_ipc_unix(
        &sock,
        &IpcRequest::RunMaintenanceGc {
            extra_tmp_dirs: vec![root.to_string_lossy().into_owned()],
        },
    )
    .unwrap();
    assert!(matches!(gc, IpcResponse::MaintenanceGcCompleted { .. }));

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn bounded_storage_gc_backup_ceiling_cas_dedup_and_10mb_delta_tail_perf() {
    let root = tmp_dir("storage-gc-perf");
    let db = root.join("canonical.sqlite");
    let backups_dir = root.join("backups");
    let blobs_dir = root.join("blobs");
    let mut store = EventStore::open(&db).unwrap();

    // 1. Bounded deduplicated rolling backups: 25 distinct 4 KiB mutations under 20 KiB ceiling
    let target = root.join("config.json");
    let policy = GcPolicy {
        max_backups_per_target: 5,
        max_total_backup_bytes: 20_480,
        max_backup_age_ms: 14 * 24 * 60 * 60 * 1_000,
        max_echo_guard_age_ms: 1_000,
        max_conflict_age_ms: 1_000,
        max_schedule_runs_per_schedule: 10,
        orphan_tmp_age_ms: 0,
    };
    let base_ts = now_epoch_ms();
    for i in 0..25u64 {
        let mut payload = format!("version-{i:04}-").into_bytes();
        payload.resize(4096, b'x');
        fs::write(&target, &payload).unwrap();
        store
            .record_pristine_backup(&target, &backups_dir, &policy, base_ts + (i as i64) * 100)
            .unwrap();
    }
    // Duplicate unchanged backup produces ZERO new files
    let dup = store
        .record_pristine_backup(&target, &backups_dir, &policy, base_ts + 50_000)
        .unwrap()
        .unwrap();
    let doc_mid = store.doctor_report().unwrap();
    assert!(
        doc_mid.backup_snapshot_count <= 5,
        "backup count exceeded cap: {}",
        doc_mid.backup_snapshot_count
    );
    assert!(
        doc_mid.total_backup_bytes <= 20_480,
        "backup bytes exceeded cap: {}",
        doc_mid.total_backup_bytes
    );

    // Mutate file and verify `restore_latest_backup` restores exact latest snapshot!
    fs::write(&target, b"corrupted").unwrap();
    assert!(store.restore_latest_backup(&target).unwrap());
    assert_eq!(fs::read(&target).unwrap().len(), 4096);
    assert!(String::from_utf8_lossy(&fs::read(&target).unwrap()).starts_with("version-0024-"));
    assert_eq!(dup.size_bytes, 4096);

    // 2. Content-Addressed Blob Store (CAS) deduplication + refcount reclamation
    let big_blob = vec![0x5Au8; 80_000];
    let mut last_sha = String::new();
    for _ in 0..10 {
        let rec = store.put_cas_blob(&blobs_dir, &big_blob, base_ts).unwrap();
        last_sha = rec.sha256;
    }
    let blob_path = blobs_dir.join(&last_sha[..2]).join(&last_sha);
    assert!(blob_path.is_file());
    assert_eq!(store.doctor_report().unwrap().cas_blob_count, 1);
    assert_eq!(
        store.get_cas_blob(&last_sha).unwrap().unwrap().len(),
        80_000
    );
    for _ in 0..10 {
        store.release_cas_blob(&last_sha).unwrap();
    }

    // Plant an orphan temp file to confirm sweep
    let orphan = root.join(".session.jsonl.nexus-tmp-99999");
    fs::write(&orphan, b"crash-leftover").unwrap();

    let gc_rep = store
        .run_maintenance_gc(&policy, &[root.as_path()], base_ts + 100_000)
        .unwrap();
    assert_eq!(gc_rep.cas_blobs_pruned, 1);
    assert_eq!(gc_rep.cas_bytes_reclaimed, 80_000);
    assert!(!blob_path.exists());
    assert!(gc_rep.orphan_tmps_deleted >= 1);
    assert!(!orphan.exists());
    assert_eq!(gc_rep.wal_checkpoint_busy, 0);

    // 3. 10 MiB JSONL Transcript `O(delta)` Incremental Tail Latency Verification!
    let big_jsonl = root.join("large-10mb-claude.jsonl");
    {
        let mut f = OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(true)
            .open(&big_jsonl)
            .unwrap();
        let pad = "a".repeat(2000);
        // ~5,000 lines * ~2,120 B ~= 10.6 MiB!
        for i in 0..5_000u64 {
            let line = format!(
                "{{\"type\":\"user\",\"uuid\":\"bulk-{i}\",\"timestamp\":\"2026-11-28T00:00:00Z\",\"message\":{{\"role\":\"user\",\"content\":\"{pad}\"}}}}\n"
            );
            f.write_all(line.as_bytes()).unwrap();
        }
        f.flush().unwrap();
    }
    let initial_len = fs::metadata(&big_jsonl).unwrap().len();
    assert!(initial_len > 10 * 1024 * 1024, "expected >10 MiB file");

    // Seed binding at `initial_len` (simulating an already-ingested 10 MiB active session)
    store
        .bind_harness_session(
            "sess-10mb",
            "claude-code",
            "cc-10mb",
            &big_jsonl.to_string_lossy(),
            "cow_mirror",
            base_ts,
        )
        .unwrap();
    // Advance offset to initial_len directly (simulating post-cold-import cursor at EOF of 10 MiB file)
    {
        let raw_conn = rusqlite::Connection::open(&db).unwrap();
        raw_conn
            .execute(
                "UPDATE harness_session_bindings SET ingest_byte_offset = ?1 WHERE session_id = 'sess-10mb'",
                [initial_len as i64],
            )
            .unwrap();
    }

    // Append ONE 200-byte incremental turn and time the `O(delta)` tail ingest!
    {
        let mut f = OpenOptions::new().append(true).open(&big_jsonl).unwrap();
        f.write_all(
            b"{\"type\":\"assistant\",\"uuid\":\"delta-5001\",\"timestamp\":\"2026-11-28T01:20:00Z\",\"message\":{\"role\":\"assistant\",\"content\":[{\"type\":\"text\",\"text\":\"Fast O(delta) tail verified!\"}]}}\n",
        )
        .unwrap();
    }

    let probe = OsProcessProbe;
    let t0 = Instant::now();
    let rep = store
        .ingest_jsonl_delta(
            "sess-10mb",
            "claude-code",
            "cc-10mb",
            &big_jsonl,
            None,
            base_ts + 200_000,
            &probe,
        )
        .unwrap();
    let elapsed_ms = t0.elapsed().as_millis();
    assert_eq!(rep.events_appended, 1);
    let delta_budget_ms = if cfg!(windows) { 500 } else { 100 };
    assert!(
        elapsed_ms < delta_budget_ms,
        "10 MiB O(delta) incremental ingest took {elapsed_ms} ms (expected < {delta_budget_ms} ms)!"
    );

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn vault_acp_proxy_vfs_lru_service_manifests_and_dashboard_e2e() {
    let root = tmp_dir("vault-acp-vfs-dash");
    let db = root.join("canonical.sqlite");
    let sock = short_sock("acpvfs");

    // 1. SecretVault (`PrivateFileVault`) + in-memory MCP env template resolution
    let vault = PrivateFileVault::new(root.join("vault.json"));
    vault
        .set_secret("GITHUB_TOKEN", "ghp_VaultOnly999")
        .unwrap();
    assert_eq!(
        vault.get_secret("GITHUB_TOKEN").unwrap().as_deref(),
        Some("ghp_VaultOnly999")
    );
    assert_eq!(vault.list_secret_keys().unwrap(), vec!["GITHUB_TOKEN"]);

    let mut tpl = BTreeMap::new();
    tpl.insert("GITHUB_TOKEN".into(), "${GITHUB_TOKEN}".into());
    tpl.insert("MISSING_KEY".into(), "${NO_SUCH_NEXUS_KEY_XYZ}".into());
    tpl.insert("STATIC_MODE".into(), "readonly".into());
    let resolved = resolve_mcp_env_template(&tpl, &vault).unwrap();
    assert_eq!(
        resolved.env.get("GITHUB_TOKEN").map(String::as_str),
        Some("ghp_VaultOnly999")
    );
    assert_eq!(
        resolved.env.get("STATIC_MODE").map(String::as_str),
        Some("readonly")
    );
    assert_eq!(resolved.resolved_from_vault, vec!["GITHUB_TOKEN"]);
    assert_eq!(resolved.missing_placeholders, vec!["NO_SUCH_NEXUS_KEY_XYZ"]);
    assert!(vault.delete_secret("GITHUB_TOKEN").unwrap());

    // 2. ACP JSON-RPC 2.0 Lock Proxy (`AcpProxyState`) against live `nexusd`
    let _daemon = spawn_nexusd(&db, &sock, 0, false);
    let my_pid = std::process::id();
    send_ipc_unix(
        &sock,
        &IpcRequest::BindHarnessSession {
            session_id: "canon-acp-1".into(),
            harness_id: "zed".into(),
            native_session_id: "zed-t1".into(),
            native_locator: root.join("zed-t1.json").to_string_lossy().into_owned(),
        },
    )
    .unwrap();
    // Claude Code acquires lock first
    send_ipc_unix(
        &sock,
        &IpcRequest::AcquireLock {
            session_id: "canon-acp-1".into(),
            actor_id: "harness:claude-code".into(),
            harness_id: "claude-code".into(),
            owner_pid: Some(my_pid),
            proc_start_tag: None,
            mode: AcquireMode::InteractiveFailFast,
            lease_ttl_ms: Some(30_000),
        },
    )
    .unwrap();

    let mut acp = AcpProxyState::default();
    let prompt_frame = json!({
        "jsonrpc": "2.0",
        "id": 7,
        "method": "session/prompt",
        "params": {"sessionId": "zed-t1", "prompt": [{"type": "text", "text": "Hello"}]}
    })
    .to_string();
    match acp.handle_client_frame(&prompt_frame, &sock, "zed", my_pid) {
        AcpClientAction::RejectToClient(resp) => {
            let v: Value = serde_json::from_str(&resp).unwrap();
            assert_eq!(v["error"]["code"].as_i64(), Some(ACP_ERR_SESSION_LOCKED));
            assert!(v["error"]["message"]
                .as_str()
                .unwrap()
                .contains("claude-code"));
        }
        other => panic!("expected ACP RejectToClient, got {other:?}"),
    }

    // Release Claude Code lock -> Zed ACP prompt now forwards & acquires lock, then releases on response!
    send_ipc_unix(
        &sock,
        &IpcRequest::ReleaseLock {
            session_id: "canon-acp-1".into(),
            lease_id: None,
            actor_id: Some("harness:claude-code".into()),
            owner_pid: None,
        },
    )
    .unwrap();
    assert!(matches!(
        acp.handle_client_frame(&prompt_frame, &sock, "zed", my_pid),
        AcpClientAction::Forward(_)
    ));
    assert_eq!(acp.inflight_count(), 1);
    let agent_done =
        json!({"jsonrpc": "2.0", "id": 7, "result": {"stopReason": "end_turn"}}).to_string();
    acp.handle_agent_frame(&agent_done, &sock);
    assert_eq!(acp.inflight_count(), 0);

    // 3. Mode A Bounded-LRU VFS (`NexusVfsBackend`): SQLite WAL exemption + `-EBUSY` + hard RAM cap
    let mut store = EventStore::open(&db).unwrap();
    let now = now_epoch_ms();
    assert!(is_vfs_exempt_path(Path::new("/tmp/state.vscdb")));
    assert!(is_vfs_exempt_path(Path::new("/tmp/state.sqlite-wal")));
    let mut vfs = NexusVfsBackend::new(4096, 64);
    assert!(matches!(
        vfs.read_virtual_session(&store, Path::new("state.vscdb"), "s1", "claude-code", "/ws"),
        Err(VfsError::SqliteExempt(_))
    ));

    // Seed 20 sessions (~500 bytes each -> ~10 KiB raw) and assert LRU cache NEVER exceeds 4096 bytes!
    let big_text = "R".repeat(300);
    for i in 0..20 {
        let sid = format!("vfs-sess-{i:02}");
        store
            .append_next(sample_draft(&sid, &format!("ev-{i}-1"), "user", &big_text))
            .unwrap();
        store
            .append_next(sample_draft(
                &sid,
                &format!("ev-{i}-2"),
                "assistant",
                &big_text,
            ))
            .unwrap();
        let bytes = vfs
            .read_virtual_session(
                &store,
                Path::new(&format!("{sid}.jsonl")),
                &sid,
                "claude-code",
                "/ws",
            )
            .unwrap();
        assert!(!bytes.is_empty());
        assert!(vfs.stats().total_bytes <= 4096);
    }
    assert!(
        vfs.stats().evictions > 0,
        "expected LRU evictions under 4 KiB cap"
    );

    // Verify `-EBUSY` write gate when locked by a different harness
    let probe = OsProcessProbe;
    store
        .acquire_session_lock(
            AcquireRequest {
                session_id: "vfs-sess-00".into(),
                actor_id: "harness:codex".into(),
                harness_id: "codex".into(),
                owner_pid: Some(my_pid),
                proc_start_tag: None,
                mode: AcquireMode::InteractiveFailFast,
                lease_ttl_ms: 30_000,
                wait_timeout_ms: 1_000,
                now_ms: now,
            },
            &probe,
        )
        .unwrap();
    assert!(matches!(
        vfs.check_write_access(
            &mut store,
            Path::new("vfs-sess-00.jsonl"),
            "vfs-sess-00",
            "claude-code",
            Some(my_pid),
            now,
            &probe
        ),
        Err(VfsError::Busy { .. })
    ));

    // 4. OS Service Manifests (`macos`, `linux`, `windows`)
    for plat in ["macos", "linux", "windows"] {
        let m =
            generate_os_service_manifest(plat, Path::new("/usr/local/bin/nexusd"), &db, &sock, 500)
                .unwrap();
        assert!(m.content.contains("--eager-sync"));
    }

    // 5. Hardened `127.0.0.1` Local Control Center HTTP server (401 without token, 200 HTML + JSON with token)
    let token = "test-dash-token-42";
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let free_port = listener.local_addr().unwrap().port();
    drop(listener);

    let db_for_srv = db.clone();
    let srv_handle = thread::spawn(move || {
        serve_dashboard_loopback(&db_for_srv, free_port, token, Some(3)).unwrap()
    });
    // Wait briefly for listener bind
    let mut connected = false;
    for _ in 0..40 {
        if TcpStream::connect(("127.0.0.1", free_port)).is_ok() {
            // Note: we don't want to burn a request slot, so send real request #1 directly below!
            connected = true;
            break;
        }
        thread::sleep(Duration::from_millis(15));
    }
    let _ = connected;
    let http_get = |req: &str| -> String {
        for _ in 0..30 {
            if let Ok(mut s) = TcpStream::connect(("127.0.0.1", free_port)) {
                s.write_all(req.as_bytes()).unwrap();
                let mut out = String::new();
                let _ = s.read_to_string(&mut out);
                return out;
            }
            thread::sleep(Duration::from_millis(15));
        }
        panic!("dashboard failed to respond on port {free_port}");
    };
    let unauth = http_get("GET / HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n");
    assert!(unauth.contains("401 Unauthorized"));
    let html_resp = http_get(&format!(
        "GET / HTTP/1.1\r\nHost: 127.0.0.1\r\nAuthorization: Bearer {token}\r\n\r\n"
    ));
    assert!(html_resp.contains("200 OK"));
    assert!(html_resp.contains("X-Content-Type-Options: nosniff"));
    assert!(html_resp.contains("Nexus Memory v2 Control Center"));
    let json_resp = http_get(&format!(
        "GET /api/status?token={token} HTTP/1.1\r\nHost: 127.0.0.1\r\n\r\n"
    ));
    assert!(json_resp.contains("200 OK"));
    assert!(json_resp.contains("nexus.dashboard.v1"));
    srv_handle.join().unwrap();

    let _ = fs::remove_dir_all(&root);
}

#[test]
fn tier2_all_12_harnesses_round_trip_and_python_v0_0_1_parity() {
    let root = tmp_dir("tier2-12-parity");
    let db = root.join("canonical.sqlite");
    let mut store = EventStore::open(&db).unwrap();
    let probe = OsProcessProbe;
    let now = now_epoch_ms();

    let sid = "canon-tier2-all12";
    store
        .append_next(sample_draft(
            sid,
            "t2-ev-1",
            "user",
            "Implement deterministic memory sync across all Tier-2 harnesses.",
        ))
        .unwrap();
    store
        .append_next(sample_draft(
            sid,
            "t2-ev-2",
            "assistant",
            "Implemented and verified across all 12 Tier-2 adapters.",
        ))
        .unwrap();

    // Project canonical session to ALL 12 Tier-2 harnesses!
    let cursor_db = root.join("cursor").join("state.vscdb");
    let windsurf_f = root.join("windsurf").join("cascade").join("ws-1.json");
    let cline_f = root
        .join("cline-roo")
        .join("tasks")
        .join("task-1")
        .join("api_conversation_history.json");
    let dsh_f = root.join("dsh").join("dsh-1.jsonl");
    let goose_f = root.join("goose").join("sessions").join("g-1.jsonl");
    let continue_f = root.join("continue").join("sessions").join("c-1.json");
    let zed_f = root.join("zed").join("threads").join("z-1.json");
    let aider_f = root.join("aider").join(".aider.chat.history.md");
    let kiro_f = root
        .join("kiro")
        .join("sessions")
        .join("cli")
        .join("k-1.jsonl");
    let amp_f = root.join("amp").join("threads").join("T-amp1.json");
    let trae_f = root.join("trae").join("trajectories").join("tr-1.json");
    let warp_f = root.join("warp-oz").join("sessions").join("w-1.json");

    let cases: Vec<(&str, &str, &Path)> = vec![
        ("cursor", "comp-cur-1", &cursor_db),
        ("windsurf", "ws-1", &windsurf_f),
        ("cline-roo", "task-1", &cline_f),
        ("dsh", "dsh-1", &dsh_f),
        ("goose", "g-1", &goose_f),
        ("continue", "c-1", &continue_f),
        ("zed", "z-1", &zed_f),
        ("aider", "aider-1", &aider_f),
        ("kiro", "k-1", &kiro_f),
        ("amp", "T-amp1", &amp_f),
        ("trae", "tr-1", &trae_f),
        ("warp-oz", "w-1", &warp_f),
    ];

    for (harness, native_id, path) in &cases {
        let proj = store
            .project_harness_session(sid, harness, native_id, path, None, "/ws/app", now)
            .unwrap_or_else(|e| panic!("project {harness} failed: {e}"));
        assert_eq!(proj.projected_sequence, 2, "{harness} projected_sequence");
        assert!(path.is_file(), "{harness} output file missing");

        // Immediate re-ingest must be echo-suppressed / 0 events!
        let re = store
            .ingest_jsonl_delta(sid, harness, native_id, path, None, now + 10, &probe)
            .unwrap_or_else(|e| panic!("re-ingest {harness} failed: {e}"));
        assert_eq!(re.events_appended, 0, "{harness} must not echo-duplicate");
    }

    // Verify incremental ingest on a fresh canonical session for ALL 12 Tier-2 outputs!
    for (idx, (harness, native_id, path)) in cases.iter().enumerate() {
        let fresh_sid = format!("reingest-{harness}-{idx}");
        let fresh_native = format!("{native_id}-r");
        // For cursor, reuse the exact composer id `comp-cur-1`
        let nid = if *harness == "cursor" {
            *native_id
        } else {
            &fresh_native
        };
        let mut s2 = EventStore::open(root.join(format!("fresh-{idx}.sqlite"))).unwrap();
        let rep = s2
            .ingest_jsonl_delta(&fresh_sid, harness, nid, path, None, now + 20, &probe)
            .unwrap_or_else(|e| panic!("fresh ingest {harness} failed: {e}"));
        assert!(
            rep.events_appended >= 2,
            "{harness} fresh ingest expected >=2 events, got {}",
            rep.events_appended
        );
        let msg_roles: Vec<String> = s2
            .list_session(&fresh_sid)
            .unwrap()
            .into_iter()
            .filter(|e| e.event_type == "message.appended")
            .filter_map(|e| {
                e.payload
                    .get("role")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
            })
            .collect();
        assert_eq!(
            msg_roles,
            vec!["user".to_string(), "assistant".to_string()],
            "{harness} message roles mismatch"
        );
    }

    // Verify Python `v0.0.1` differential oracle reads ALL 12 Rust-projected Tier-2 files cleanly!
    let repo_root = Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap()
        .parent()
        .unwrap();
    let py_script = r#"
import sys
from pathlib import Path
from nexus_memory.ecosystem import (
    parse_cursor_vscdb,
    parse_windsurf_session,
    parse_cline_roo_task,
    parse_dsh_directory,
    parse_goose_session,
    parse_continue_session,
    parse_zed_thread,
    parse_aider_history,
    parse_kiro_session,
    parse_amp_thread,
    parse_trae_trajectory,
    parse_warp_oz_session,
)

root = Path(sys.argv[1])
checks = {
    "cursor": parse_cursor_vscdb(root / "cursor" / "state.vscdb")[0],
    "windsurf": parse_windsurf_session(root / "windsurf" / "cascade" / "ws-1.json"),
    "cline-roo": parse_cline_roo_task(root / "cline-roo" / "tasks" / "task-1"),
    "dsh": parse_dsh_directory(root / "dsh")[0],
    "goose": parse_goose_session(root / "goose" / "sessions" / "g-1.jsonl"),
    "continue": parse_continue_session(root / "continue" / "sessions" / "c-1.json"),
    "zed": parse_zed_thread(root / "zed" / "threads" / "z-1.json"),
    "aider": parse_aider_history(root / "aider" / ".aider.chat.history.md"),
    "kiro": parse_kiro_session(root / "kiro" / "sessions" / "cli" / "k-1.jsonl"),
    "amp": parse_amp_thread(root / "amp" / "threads" / "T-amp1.json"),
    "trae": parse_trae_trajectory(root / "trae" / "trajectories" / "tr-1.json"),
    "warp-oz": parse_warp_oz_session(root / "warp-oz" / "sessions" / "w-1.json"),
}
for name, graph in checks.items():
    roles = [n.role for n in graph.nodes if n.role in ("user", "assistant")]
    assert len(roles) >= 2, f"{name}: expected >=2 user/assistant nodes, got {roles}"
print(f"OK_ALL_12_TIER2:{len(checks)}")
"#;
    let out = Command::new(if cfg!(windows) { "python" } else { "python3" })
        .arg("-c")
        .arg(py_script)
        .arg(&root)
        .env("PYTHONPATH", repo_root.join("src"))
        .output()
        .expect("run python3 Tier-2 differential check");
    assert!(
        out.status.success(),
        "Python Tier-2 parity failed:\nSTDOUT:\n{}\nSTDERR:\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(String::from_utf8_lossy(&out.stdout).contains("OK_ALL_12_TIER2:12"));

    let _ = fs::remove_dir_all(&root);
}
