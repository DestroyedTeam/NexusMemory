//! Cross-Platform OS Service / Scheduler Manifest Generators (`launchd`, `systemd --user`, Windows Task Scheduler)
//! and Lightweight Hardened `127.0.0.1` Local Control Center Dashboard Renderer.

use crate::coordinator::{OsProcessProbe, SessionLease};
use crate::resources::redact_text;
use crate::storage_gc::GcPolicy;
use crate::store::{EventStore, StoreError};
use crate::time_util::now_epoch_ms;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::Path;

fn redact_json_value(v: &mut Value) {
    match v {
        Value::String(s) => {
            let (safe, counts) = redact_text(s);
            if !counts.is_empty() {
                *s = safe;
            }
        }
        Value::Array(items) => {
            for item in items {
                redact_json_value(item);
            }
        }
        Value::Object(map) => {
            for val in map.values_mut() {
                redact_json_value(val);
            }
        }
        _ => {}
    }
}

const DASHBOARD_UI_HTML: &str = include_str!("dashboard_ui.html");
const MAX_DASHBOARD_POST_BYTES: usize = 256 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OsServiceManifest {
    pub platform: String,
    pub install_path_hint: String,
    pub content: String,
}

/// Generate a native background daemon manifest for macOS (`launchd`), Linux (`systemd --user`),
/// or Windows (`Task Scheduler` XML) with automatic watch & GC flags enabled.
pub fn generate_os_service_manifest(
    platform: &str,
    nexusd_bin: &Path,
    db_path: &Path,
    socket_path: &Path,
    watch_interval_ms: u64,
) -> Result<OsServiceManifest, StoreError> {
    let bin = nexusd_bin.to_string_lossy();
    let db = db_path.to_string_lossy();
    let sock = socket_path.to_string_lossy();

    match platform {
        "macos" | "darwin" => Ok(OsServiceManifest {
            platform: "macos".into(),
            install_path_hint: "~/Library/LaunchAgents/io.nexusmemory.system.daemon.plist".into(),
            content: format!(
                r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>io.nexusmemory.system.daemon</string>
  <key>ProgramArguments</key>
  <array>
    <string>{bin}</string>
    <string>--db</string>
    <string>{db}</string>
    <string>--socket</string>
    <string>{sock}</string>
    <string>--watch-interval-ms</string>
    <string>{watch_interval_ms}</string>
    <string>--eager-sync</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
  <key>KeepAlive</key>
  <true/>
  <key>ProcessType</key>
  <string>Background</string>
</dict>
</plist>
"#
            ),
        }),
        "linux" => Ok(OsServiceManifest {
            platform: "linux".into(),
            install_path_hint: "~/.config/systemd/user/nexus-memory-systemd.service".into(),
            content: format!(
                "[Unit]\nDescription=Nexus Memory System Local Live Memory Daemon\nAfter=default.target\n\n[Service]\nType=simple\nExecStart=\"{bin}\" --db \"{db}\" --socket \"{sock}\" --watch-interval-ms {watch_interval_ms} --eager-sync\nRestart=on-failure\nRestartSec=2\nUMask=0077\n\n[Install]\nWantedBy=default.target\n"
            ),
        }),
        "windows" | "win32" => Ok(OsServiceManifest {
            platform: "windows".into(),
            install_path_hint: "Task Scheduler (NexusMemorySystemDaemon, LeastPrivilege)".into(),
            content: format!(
                r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.4" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <Triggers>
    <LogonTrigger><Enabled>true</Enabled></LogonTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author"><LogonType>InteractiveToken</LogonType><RunLevel>LeastPrivilege</RunLevel></Principal>
  </Principals>
  <Actions Context="Author">
    <Exec>
      <Command>{bin}</Command>
      <Arguments>--db "{db}" --socket "{sock}" --watch-interval-ms {watch_interval_ms} --eager-sync</Arguments>
    </Exec>
  </Actions>
</Task>
"#
            ),
        }),
        other => Err(StoreError::State(format!(
            "unsupported service manifest platform: {other}"
        ))),
    }
}

/// Write the OS background service manifest atomically (`0600`) to `target_dir` (or OS default user dir).
pub fn install_os_service_manifest(
    platform: &str,
    nexusd_bin: &Path,
    db_path: &Path,
    socket_path: &Path,
    watch_interval_ms: u64,
    target_dir_override: Option<&Path>,
) -> Result<serde_json::Value, StoreError> {
    let manifest = generate_os_service_manifest(
        platform,
        nexusd_bin,
        db_path,
        socket_path,
        watch_interval_ms,
    )?;
    let filename = match manifest.platform.as_str() {
        "macos" => "io.nexusmemory.system.daemon.plist",
        "linux" => "nexus-memory-systemd.service",
        _ => "NexusMemorySystemDaemon.xml",
    };
    let dir = match target_dir_override {
        Some(d) => d.to_path_buf(),
        None => {
            let home = std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_else(|_| ".".into());
            let hb = std::path::PathBuf::from(home);
            match manifest.platform.as_str() {
                "macos" => hb.join("Library").join("LaunchAgents"),
                "linux" => hb.join(".config").join("systemd").join("user"),
                _ => hb.join(".nexus-memory-system").join("service"),
            }
        }
    };
    let out_path = dir.join(filename);
    crate::adapters::atomic_write_private(&out_path, manifest.content.as_bytes())?;
    Ok(json!({
        "installed": true,
        "platform": manifest.platform,
        "installed_path": out_path.to_string_lossy(),
        "bytes_written": manifest.content.len()
    }))
}

/// Remove an installed OS background service manifest cleanly.
pub fn uninstall_os_service_manifest(
    platform: &str,
    target_dir_override: Option<&Path>,
) -> Result<serde_json::Value, StoreError> {
    let (norm, filename, legacy_filename) = match platform {
        "macos" | "darwin" => (
            "macos",
            "io.nexusmemory.system.daemon.plist",
            "io.nexusmemory.daemon.plist",
        ),
        "linux" => ("linux", "nexus-memory-systemd.service", "nexusd.service"),
        "windows" | "win32" => (
            "windows",
            "NexusMemorySystemDaemon.xml",
            "NexusMemoryDaemon.xml",
        ),
        other => {
            return Err(StoreError::State(format!(
                "unsupported service manifest platform: {other}"
            )));
        }
    };
    let dir = match target_dir_override {
        Some(d) => d.to_path_buf(),
        None => {
            let home = std::env::var("HOME")
                .or_else(|_| std::env::var("USERPROFILE"))
                .unwrap_or_else(|_| ".".into());
            let hb = std::path::PathBuf::from(home);
            match norm {
                "macos" => hb.join("Library").join("LaunchAgents"),
                "linux" => hb.join(".config").join("systemd").join("user"),
                _ => hb.join(".nexus-memory-system").join("service"),
            }
        }
    };
    let out_path = dir.join(filename);
    let legacy_path = dir.join(legacy_filename);
    let mut removed = false;
    if out_path.is_file() {
        std::fs::remove_file(&out_path)?;
        removed = true;
    }
    if legacy_path.is_file() {
        let _ = std::fs::remove_file(&legacy_path);
        removed = true;
    }
    Ok(json!({
        "uninstalled": removed,
        "platform": norm,
        "path": out_path.to_string_lossy()
    }))
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0usize;
    while i < bytes.len() {
        match bytes[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < bytes.len() => {
                if let (Some(hi), Some(lo)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                    out.push((hi << 4) | lo);
                    i += 3;
                } else {
                    out.push(bytes[i]);
                    i += 1;
                }
            }
            b => {
                out.push(b);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn parse_query_params(query: &str) -> BTreeMap<String, String> {
    let mut map = BTreeMap::new();
    for pair in query.split('&') {
        if pair.is_empty() {
            continue;
        }
        let (k, v) = pair.split_once('=').unwrap_or((pair, ""));
        map.insert(percent_decode(k), percent_decode(v));
    }
    map
}

fn is_valid_port_suffix(port: &str) -> bool {
    !port.is_empty()
        && port.len() <= 5
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().map(|p| p > 0).unwrap_or(false)
}

fn is_safe_localhost_host(host: &str) -> bool {
    let h = host.trim().to_ascii_lowercase();
    if h.is_empty() {
        return true;
    }
    if matches!(h.as_str(), "127.0.0.1" | "localhost" | "[::1]") {
        return true;
    }
    for prefix in ["127.0.0.1:", "localhost:", "[::1]:"] {
        if let Some(port) = h.strip_prefix(prefix) {
            return is_valid_port_suffix(port);
        }
    }
    false
}

fn ct_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in ab.iter().zip(bb.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn is_safe_localhost_origin(origin: &str) -> bool {
    let o = origin.trim().to_ascii_lowercase();
    let Some(rest) = o.strip_prefix("http://") else {
        return false;
    };
    let host_part = rest.split('/').next().unwrap_or("");
    !host_part.is_empty() && is_safe_localhost_host(host_part)
}

fn render_dashboard_html(auth_token: &str) -> String {
    let token_json = serde_json::to_string(auth_token)
        .unwrap_or_else(|_| "\"\"".into())
        .replace("</", "<\\/");
    DASHBOARD_UI_HTML.replace("__NEXUS_TOKEN_JSON__", &token_json)
}

fn json_response(status: &'static str, payload: &Value) -> (&'static str, &'static str, Vec<u8>) {
    (
        status,
        "application/json; charset=utf-8",
        serde_json::to_vec_pretty(payload).unwrap_or_else(|_| b"{}".to_vec()),
    )
}

fn error_json_response(err: StoreError) -> (&'static str, &'static str, Vec<u8>) {
    let status = match &err {
        StoreError::NotFound(_) => "404 Not Found",
        StoreError::Conflict(_) => "409 Conflict",
        StoreError::State(_) => "400 Bad Request",
        _ => "500 Internal Server Error",
    };
    json_response(status, &json!({ "error": err.to_string() }))
}

/// Render a hardened, zero-external-dependency local Control Center snapshot (`nexus.dashboard.v1`).
pub fn render_dashboard_snapshot(
    store: &mut EventStore,
) -> Result<(String, serde_json::Value), StoreError> {
    render_dashboard_snapshot_with_token(store, "")
}

fn infer_harness_hint(path_str: &str) -> &'static str {
    let p = path_str.replace('\\', "/");
    if p.contains("/.codex/") {
        "codex"
    } else if p.contains("/Claude/claude-code-sessions/")
        || p.contains("/Claude/local-agent-mode-sessions/")
        || p.contains("/Claude/sessions/")
    {
        "claude-desktop"
    } else if p.contains("/.claude/") || p.ends_with("/.claude.json") {
        "claude-code"
    } else if p.contains("/antigravity/") || p.contains("/.agents/") {
        "antigravity"
    } else if p.contains("/.gemini/") {
        "gemini-cli"
    } else if p.contains("/.t3/") {
        "t3code"
    } else if p.contains("/.cursor/") {
        "cursor"
    } else if p.contains("/opencode/") {
        "opencode"
    } else if p.contains("/.pi/") {
        "pi"
    } else if p.contains("/.workbuddy/") {
        "workbuddy"
    } else {
        "workspace"
    }
}

fn collect_live_activity(store: &EventStore, sessions: &[crate::search::SessionSummary]) -> Value {
    let title_map: BTreeMap<&str, &str> = sessions
        .iter()
        .map(|s| {
            let t = if !s.display_title.is_empty() {
                s.display_title.as_str()
            } else if !s.title.is_empty() {
                s.title.as_str()
            } else {
                s.session_id.as_str()
            };
            (s.session_id.as_str(), t)
        })
        .collect();

    let file_ops = crate::file_ops::list_recent_file_ops(store, 30);

    let mut projected_writes: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = store.conn.prepare(
        "SELECT native_locator, content_sha256, projected_sequence, recorded_at_ms, content_byte_len
         FROM sync_echo_guards
         ORDER BY recorded_at_ms DESC
         LIMIT 25",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            let loc: String = row.get(0)?;
            let sha: String = row.get(1)?;
            let seq: i64 = row.get(2)?;
            let ts: i64 = row.get(3)?;
            let len: i64 = row.get(4)?;
            Ok((loc, sha, seq, ts, len))
        }) {
            for (loc, sha, seq, ts, len) in rows.flatten() {
                projected_writes.push(json!({
                    "native_locator": loc,
                    "harness_hint": infer_harness_hint(&loc),
                    "content_sha256": sha,
                    "projected_sequence": seq,
                    "recorded_at_ms": ts,
                    "content_byte_len": len
                }));
            }
        }
    }

    let mut recent_backups: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = store.conn.prepare(
        "SELECT snapshot_id, target_path, content_sha256, size_bytes, created_at_ms
         FROM backup_snapshots
         ORDER BY created_at_ms DESC
         LIMIT 20",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            let id: String = row.get(0)?;
            let target: String = row.get(1)?;
            let sha: String = row.get(2)?;
            let size: i64 = row.get(3)?;
            let ts: i64 = row.get(4)?;
            Ok((id, target, sha, size, ts))
        }) {
            for (id, target, sha, size, ts) in rows.flatten() {
                recent_backups.push(json!({
                    "snapshot_id": id,
                    "target_path": target,
                    "harness_hint": infer_harness_hint(&target),
                    "content_sha256": sha,
                    "size_bytes": size,
                    "created_at_ms": ts
                }));
            }
        }
    }

    let mut recent_turns: Vec<Value> = Vec::new();
    if let Ok(mut stmt) = store.conn.prepare(
        "SELECT e.session_id, e.sequence, e.event_json, s.updated_at_ms
         FROM session_events e
         LEFT JOIN sessions s ON s.session_id = e.session_id
         ORDER BY s.updated_at_ms DESC, e.sequence DESC
         LIMIT 20",
    ) {
        if let Ok(rows) = stmt.query_map([], |row| {
            let sid: String = row.get(0)?;
            let seq: i64 = row.get(1)?;
            let ej: String = row.get(2)?;
            let upd: Option<i64> = row.get(3)?;
            Ok((sid, seq, ej, upd.unwrap_or(0)))
        }) {
            for (sid, seq, ej, upd_ms) in rows.flatten() {
                if let Ok(ev) = serde_json::from_str::<Value>(&ej) {
                    let event_type = ev
                        .get("event_type")
                        .and_then(Value::as_str)
                        .unwrap_or("event")
                        .to_string();
                    let role = ev
                        .pointer("/payload/role")
                        .and_then(Value::as_str)
                        .unwrap_or(&event_type)
                        .to_string();
                    let actor_id = ev
                        .get("actor_id")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let recorded_at = ev
                        .get("recorded_at")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let raw_text = ev
                        .pointer("/payload/text")
                        .or_else(|| ev.pointer("/payload/title"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let (safe_text, _) = redact_text(raw_text);
                    let preview: String = safe_text.chars().take(180).collect();
                    let title = title_map.get(sid.as_str()).copied().unwrap_or(sid.as_str());
                    recent_turns.push(json!({
                        "session_id": sid,
                        "session_title": title,
                        "sequence": seq,
                        "event_type": event_type,
                        "role": role,
                        "actor_id": actor_id,
                        "preview": preview,
                        "recorded_at": recorded_at,
                        "updated_at_ms": upd_ms
                    }));
                }
            }
        }
    }

    json!({
        "file_ops": file_ops,
        "projected_writes": projected_writes,
        "recent_backups": recent_backups,
        "recent_turns": recent_turns
    })
}

fn compute_dashboard_version_sig(store: &EventStore) -> Value {
    let query_i64 = |sql: &str| -> i64 {
        store
            .conn
            .query_row(sql, [], |r| r.get::<_, Option<i64>>(0))
            .ok()
            .flatten()
            .unwrap_or(0)
    };
    let data_ver = query_i64("PRAGMA data_version");
    let sessions_cnt = query_i64("SELECT COUNT(*) FROM sessions");
    let sessions_max = query_i64("SELECT MAX(updated_at_ms) FROM sessions");
    let events_cnt = query_i64("SELECT COUNT(*) FROM session_events");
    let locks_cnt = query_i64("SELECT COUNT(*) FROM session_locks");
    let backups_cnt = query_i64("SELECT COUNT(*) FROM backup_snapshots");
    let backups_max = query_i64("SELECT MAX(created_at_ms) FROM backup_snapshots");
    let echo_cnt = query_i64("SELECT COUNT(*) FROM sync_echo_guards");
    let echo_max = query_i64("SELECT MAX(recorded_at_ms) FROM sync_echo_guards");
    let res_cnt = query_i64("SELECT COUNT(*) FROM skills_registry")
        + query_i64("SELECT COUNT(*) FROM mcp_registry")
        + query_i64("SELECT COUNT(*) FROM rules_registry")
        + query_i64("SELECT COUNT(*) FROM plugins_registry");
    let conflicts_cnt = query_i64("SELECT COUNT(*) FROM quarantined_conflicts");
    let runs_cnt = query_i64("SELECT COUNT(*) FROM schedule_runs");
    let def_cnt = query_i64("SELECT COUNT(*) FROM deferred_projections");
    let fops_sig: String = store
        .conn
        .query_row(
            "SELECT length(COALESCE(text_value, '')) || ':' || COALESCE(substr(text_value, 1, 96), '')
             FROM coordinator_meta
             WHERE meta_key = ?1",
            [crate::file_ops::RECENT_FILE_OPS_META_KEY],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "0".to_string());
    let wd_sig: String = store
        .conn
        .query_row(
            "SELECT COALESCE(SUM(length(COALESCE(text_value, ''))), 0) || ':' || COALESCE(GROUP_CONCAT(substr(COALESCE(text_value, ''), 1, 32)), '')
             FROM coordinator_meta
             WHERE meta_key IN (?1, ?2)",
            [
                crate::watchdog::WATCHDOG_CONFIG_META_KEY,
                crate::watchdog::WATCHDOG_INCIDENTS_META_KEY,
            ],
            |r| r.get(0),
        )
        .unwrap_or_else(|_| "0".to_string());

    let sig = format!(
        "{data_ver}:{sessions_cnt}:{sessions_max}:{events_cnt}:{locks_cnt}:{backups_cnt}:{backups_max}:{echo_cnt}:{echo_max}:{res_cnt}:{conflicts_cnt}:{runs_cnt}:{def_cnt}:{fops_sig}:{wd_sig}"
    );
    json!({
        "version_sig": sig,
        "server_time_ms": now_epoch_ms(),
        "app_version": env!("CARGO_PKG_VERSION")
    })
}

fn resolve_dashboard_socket_path(db_dir: Option<&Path>) -> std::path::PathBuf {
    let default_home = crate::ipc::default_nms_home();
    match db_dir {
        Some(dir) if dir != default_home => dir.join("run").join("nmsd.sock"),
        _ => crate::ipc::default_socket_path(),
    }
}

fn build_app_info(db_dir: Option<&Path>) -> Value {
    let data_dir = db_dir
        .map(Path::to_path_buf)
        .unwrap_or_else(crate::ipc::default_nms_home);
    let sock_path = resolve_dashboard_socket_path(db_dir);
    let daemon_running = sock_path.exists()
        && matches!(
            crate::ipc::send_ipc_unix(&sock_path, &crate::ipc::IpcRequest::Ping),
            Ok(crate::ipc::IpcResponse::Pong { .. })
        );
    json!({
        "name": "Nexus Memory System",
        "version": env!("CARGO_PKG_VERSION"),
        "crate_name": env!("CARGO_PKG_NAME"),
        "bundle_id": "io.nexusmemory.system.desktop",
        "launchagent_label": "io.nexusmemory.system.daemon",
        "keychain_service": crate::vault::VAULT_SERVICE_NAME,
        "data_dir": data_dir.to_string_lossy(),
        "socket_path": sock_path.to_string_lossy(),
        "daemon_running": daemon_running,
        "cli_commands": ["nexus-memory-system", "nms"],
        "daemon_commands": ["nexus-memory-systemd", "nmsd"],
        "helper_commands": ["nms-hook", "nms-acp-proxy", "nms-mcp-broker"],
        "license": "MIT",
        "repo_url": "https://github.com/DestroyedTeam/NexusMemory"
    })
}

/// Render both the interactive Control Center HTML (with escaped per-session bearer token embedded)
/// and the complete structured `nexus.dashboard.v1` JSON state payload.
pub fn render_dashboard_snapshot_with_token(
    store: &mut EventStore,
    auth_token: &str,
) -> Result<(String, serde_json::Value), StoreError> {
    render_dashboard_snapshot_with_context(store, None, auth_token)
}

fn render_dashboard_snapshot_with_context(
    store: &mut EventStore,
    db_dir: Option<&Path>,
    auth_token: &str,
) -> Result<(String, serde_json::Value), StoreError> {
    let probe = OsProcessProbe;
    let now_ms = now_epoch_ms();
    let doctor = store.doctor_report()?;
    let locks: Vec<SessionLease> = store.list_active_locks(now_ms, &probe)?;
    let sessions = store.list_all_sessions(200)?;
    let projects = store.list_projects()?;
    let sections = store.list_section_groups()?;
    let conflicts = store.list_all_quarantined_conflicts()?;
    let skills = store.list_skills(None, None)?;
    let mcps = store.list_mcp_servers(None, None)?;
    let rules = store.list_rules(None, None)?;
    let plugins = store.list_plugins()?;
    let schedules = store.list_schedules()?;
    let schedule_runs = store.list_schedule_runs(None)?;
    let watch_roots = store.list_resource_watch_roots()?;
    let session_meshes = store.list_session_watch_meshes()?;
    let deferred_projections = store.list_deferred_projections()?;
    let live_activity = collect_live_activity(store, &sessions);
    let watchdog = store.watchdog_status();
    let version_info = compute_dashboard_version_sig(store);
    let app_info = build_app_info(db_dir);

    let api_json = json!({
        "schema": "nexus.dashboard.v1",
        "version_sig": version_info.get("version_sig").cloned().unwrap_or(Value::Null),
        "server_time_ms": now_ms,
        "app_info": app_info,
        "doctor": doctor,
        "active_locks": locks,
        "sessions": sessions,
        "projects": projects,
        "sections": sections,
        "conflicts": conflicts,
        "skills": skills,
        "mcp_servers": mcps,
        "rules": rules,
        "plugins": plugins,
        "schedules": schedules,
        "schedule_runs": schedule_runs,
        "resource_watch_roots": watch_roots,
        "session_meshes": session_meshes,
        "deferred_projections": deferred_projections,
        "live_activity": live_activity,
        "watchdog": watchdog
    });

    Ok((render_dashboard_html(auth_token), api_json))
}

fn handle_dashboard_route(
    store: &mut EventStore,
    db_dir: Option<&Path>,
    method: &str,
    path_only: &str,
    query_params: &BTreeMap<String, String>,
    req_body: &[u8],
    auth_token: &str,
) -> (&'static str, &'static str, Vec<u8>) {
    match (method, path_only) {
        ("GET", "/") | ("GET", "/index.html") => (
            "200 OK",
            "text/html; charset=utf-8",
            render_dashboard_html(auth_token).into_bytes(),
        ),
        ("GET", "/api/version") => json_response("200 OK", &compute_dashboard_version_sig(store)),
        ("GET", "/api/status") => {
            match render_dashboard_snapshot_with_context(store, db_dir, auth_token) {
                Ok((_, api_json)) => json_response("200 OK", &api_json),
                Err(e) => error_json_response(e),
            }
        }
        ("GET", "/api/search") => {
            let q = query_params.get("q").map(String::as_str).unwrap_or("");
            let project_id = query_params
                .get("project_id")
                .map(String::as_str)
                .filter(|s| !s.trim().is_empty());
            let limit = query_params
                .get("limit")
                .and_then(|s| s.parse::<usize>().ok())
                .unwrap_or(50);
            match store.search_sessions_fts(q, project_id, limit) {
                Ok(hits) => json_response("200 OK", &json!({ "query": q, "hits": hits })),
                Err(e) => error_json_response(e),
            }
        }
        ("GET", p) if p.starts_with("/api/sessions/") => {
            let raw_id = &p["/api/sessions/".len()..];
            let sid = percent_decode(raw_id);
            if sid.trim().is_empty() {
                return json_response("400 Bad Request", &json!({ "error": "missing session_id" }));
            }
            let metadata = match store.session_metadata(&sid) {
                Ok(m) => m,
                Err(e) => return error_json_response(e),
            };
            let mut events = match store.list_session(&sid) {
                Ok(ev) => ev,
                Err(e) => return error_json_response(e),
            };
            if metadata.is_none() && events.is_empty() {
                return json_response(
                    "404 Not Found",
                    &json!({ "error": format!("session not found: {sid}") }),
                );
            }
            for ev in &mut events {
                for val in ev.payload.values_mut() {
                    redact_json_value(val);
                }
            }
            let bindings = match store.list_session_bindings(&sid) {
                Ok(b) => b,
                Err(e) => return error_json_response(e),
            };
            let sections = match store.list_session_sections(&sid) {
                Ok(s) => s,
                Err(e) => return error_json_response(e),
            };
            let raw_title = metadata.as_ref().map(|m| m.title.as_str()).unwrap_or(&sid);
            let rel_kind = metadata.as_ref().and_then(|m| m.relation_kind.as_deref());
            let prov =
                crate::search::derive_session_provenance(&store.conn, &sid, raw_title, rel_kind);
            let mut safe_metadata = metadata;
            if let Some(ref mut meta) = safe_metadata {
                let (safe_t, _) = redact_text(&meta.title);
                meta.title = safe_t;
            }
            json_response(
                "200 OK",
                &json!({
                    "session_id": sid,
                    "display_title": prov.display_title,
                    "is_subagent": prov.is_subagent,
                    "preview_text": prov.preview_text,
                    "origin_harnesses": prov.origin_harnesses,
                    "projected_harnesses": prov.projected_harnesses,
                    "origin_bindings": prov.origin_bindings,
                    "metadata": safe_metadata,
                    "bindings": bindings,
                    "sections": sections,
                    "events": events
                }),
            )
        }
        ("POST", "/api/locks/force-unlock") => {
            let body: Value = match serde_json::from_slice(req_body) {
                Ok(v) => v,
                Err(e) => {
                    return json_response(
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    );
                }
            };
            let Some(sid) = body
                .get("session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_response("400 Bad Request", &json!({ "error": "missing session_id" }));
            };
            let probe = OsProcessProbe;
            match store.force_unlock_session(sid, now_epoch_ms(), &probe) {
                Ok((new_fencing_token, promoted)) => json_response(
                    "200 OK",
                    &json!({
                        "session_id": sid,
                        "new_fencing_token": new_fencing_token,
                        "promoted": promoted
                    }),
                ),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/sessions/fork") => {
            let body: Value = match serde_json::from_slice(req_body) {
                Ok(v) => v,
                Err(e) => {
                    return json_response(
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    );
                }
            };
            let Some(src) = body
                .get("source_session_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_response(
                    "400 Bad Request",
                    &json!({ "error": "missing source_session_id" }),
                );
            };
            let new_id = body.get("new_session_id").and_then(Value::as_str);
            let title = body.get("title").and_then(Value::as_str);
            match store.fork_session(src, new_id, title, now_epoch_ms()) {
                Ok(report) => json_response("200 OK", &json!({ "fork": report })),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/conflicts/resolve") => {
            let body: Value = match serde_json::from_slice(req_body) {
                Ok(v) => v,
                Err(e) => {
                    return json_response(
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    );
                }
            };
            let Some(cid) = body
                .get("conflict_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_response(
                    "400 Bad Request",
                    &json!({ "error": "missing conflict_id" }),
                );
            };
            let Some(action) = body
                .get("action")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_response("400 Bad Request", &json!({ "error": "missing action" }));
            };
            match store.resolve_quarantined_conflict(cid, action, now_epoch_ms()) {
                Ok(report) => json_response("200 OK", &json!({ "resolution": report })),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/plugins/approve") => {
            let body: Value = match serde_json::from_slice(req_body) {
                Ok(v) => v,
                Err(e) => {
                    return json_response(
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    );
                }
            };
            let Some(pid) = body
                .get("plugin_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_response("400 Bad Request", &json!({ "error": "missing plugin_id" }));
            };
            let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
                return json_response(
                    "400 Bad Request",
                    &json!({ "error": "missing boolean enabled" }),
                );
            };
            match store.approve_plugin(pid, enabled, now_epoch_ms()) {
                Ok(plugin) => json_response("200 OK", &json!({ "plugin": plugin })),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/schedules/approve") => {
            let body: Value = match serde_json::from_slice(req_body) {
                Ok(v) => v,
                Err(e) => {
                    return json_response(
                        "400 Bad Request",
                        &json!({ "error": format!("invalid JSON: {e}") }),
                    );
                }
            };
            let Some(scid) = body
                .get("schedule_id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_response(
                    "400 Bad Request",
                    &json!({ "error": "missing schedule_id" }),
                );
            };
            let Some(exec) = body
                .get("active_executor_harness")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_response(
                    "400 Bad Request",
                    &json!({ "error": "missing active_executor_harness" }),
                );
            };
            let Some(enabled) = body.get("enabled").and_then(Value::as_bool) else {
                return json_response(
                    "400 Bad Request",
                    &json!({ "error": "missing boolean enabled" }),
                );
            };
            match store.approve_schedule(scid, exec, enabled, now_epoch_ms()) {
                Ok(schedule) => json_response("200 OK", &json!({ "schedule": schedule })),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/schedules/dispatch") => {
            let probe = OsProcessProbe;
            let now = now_epoch_ms();
            let claimed = match store.tick_due_schedules(now, &probe) {
                Ok(n) => n,
                Err(e) => return error_json_response(e),
            };
            match store.dispatch_claimed_schedules(None, 30_000, now, &probe) {
                Ok(dispatch) => json_response(
                    "200 OK",
                    &json!({ "claimed": claimed, "dispatch": dispatch }),
                ),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/deferred/flush") => {
            let gui_probe = crate::runtime_guards::OsGuiProcessProbe;
            match store.flush_deferred_projections(now_epoch_ms(), &gui_probe) {
                Ok(report) => json_response("200 OK", &json!({ "report": report })),
                Err(e) => error_json_response(e),
            }
        }
        ("GET", "/api/onboarding") => {
            let base_dir = db_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(crate::ipc::default_nexus_home);
            let state_path = base_dir.join("onboarding_state.json");
            let state: Option<crate::onboarding::OnboardingStateRecord> = state_path
                .is_file()
                .then(|| std::fs::read_to_string(&state_path).ok())
                .flatten()
                .and_then(|s| serde_json::from_str(&s).ok());
            let snapshots = crate::onboarding::list_pristine_snapshots(&base_dir.join("snapshots"))
                .unwrap_or_default();
            json_response("200 OK", &json!({ "state": state, "snapshots": snapshots }))
        }
        ("GET", "/api/adapters") => {
            let base_dir = db_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(crate::ipc::default_nexus_home);
            let adapters = crate::adapter_sdk::list_installed_adapters(&base_dir.join("adapters"))
                .unwrap_or_default();
            json_response(
                "200 OK",
                &json!({
                    "schema": crate::adapter_sdk::ADAPTER_SDK_SCHEMA_ID,
                    "adapters": adapters
                }),
            )
        }
        ("POST", "/api/gc") => {
            let mut tmp_dirs: Vec<&Path> = Vec::new();
            if let Some(d) = db_dir {
                tmp_dirs.push(d);
            }
            match store.run_maintenance_gc(&GcPolicy::default(), &tmp_dirs, now_epoch_ms()) {
                Ok(report) => json_response("200 OK", &json!({ "report": report })),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/gc/cross-harness") => {
            let parsed: Value = serde_json::from_slice(req_body).unwrap_or_else(|_| json!({}));
            let mut policy = if let Some(p_val) = parsed.get("policy") {
                serde_json::from_value::<crate::cross_harness_gc::CrossHarnessGcPolicy>(
                    p_val.clone(),
                )
                .unwrap_or_default()
            } else {
                serde_json::from_value::<crate::cross_harness_gc::CrossHarnessGcPolicy>(
                    parsed.clone(),
                )
                .unwrap_or_default()
            };
            // Default to safe preview (`dry_run = true`) unless explicitly set to `false` in POST body
            if parsed.get("dry_run").is_none()
                && parsed
                    .get("policy")
                    .and_then(|p| p.get("dry_run"))
                    .is_none()
            {
                policy.dry_run = true;
            }
            let home_root = parsed
                .get("home_root")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    store
                        .list_session_watch_meshes()
                        .ok()
                        .and_then(|ms| ms.into_iter().next())
                        .map(|m| std::path::PathBuf::from(m.home_root))
                })
                .unwrap_or_else(|| {
                    std::env::var_os("HOME")
                        .or_else(|| std::env::var_os("USERPROFILE"))
                        .map(std::path::PathBuf::from)
                        .unwrap_or_else(|| std::path::PathBuf::from("."))
                });
            match crate::cross_harness_gc::run_cross_harness_gc(
                store,
                &home_root,
                &policy,
                now_epoch_ms(),
            ) {
                Ok(report) => json_response("200 OK", &json!({ "report": report })),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/converge") => {
            match crate::convergence::run_authoritative_convergence_pass(store, now_epoch_ms()) {
                Ok(report) => json_response("200 OK", &json!({ "report": report })),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/resources/scan") => {
            let parsed: Value = serde_json::from_slice(req_body).unwrap_or_else(|_| json!({}));
            let base_dir = db_dir
                .map(Path::to_path_buf)
                .unwrap_or_else(crate::ipc::default_nms_home);
            let canon_skills = base_dir.join("skills");
            let home_root = parsed
                .get("home_root")
                .and_then(Value::as_str)
                .map(std::path::PathBuf::from)
                .or_else(|| {
                    store
                        .list_resource_watch_roots()
                        .ok()
                        .and_then(|rs| rs.into_iter().find(|r| r.scope == "user"))
                        .map(|r| std::path::PathBuf::from(r.base_root))
                })
                .or_else(|| {
                    store
                        .list_session_watch_meshes()
                        .ok()
                        .and_then(|ms| ms.into_iter().next())
                        .map(|m| std::path::PathBuf::from(m.home_root))
                })
                .unwrap_or_else(|| {
                    std::env::var_os("HOME")
                        .or_else(|| std::env::var_os("USERPROFILE"))
                        .map(std::path::PathBuf::from)
                        .unwrap_or_else(|| std::path::PathBuf::from("."))
                });
            let now = now_epoch_ms();
            match store.scan_and_register_resources(Some(&home_root), None, &canon_skills, "", now)
            {
                Ok(mut report) => {
                    if let Ok(projs) = store.list_projects() {
                        for p in projs {
                            let proot = std::path::Path::new(&p.canonical_root_path);
                            if proot.is_dir() {
                                if let Ok(prep) = store.scan_and_register_resources(
                                    None,
                                    Some(proot),
                                    &canon_skills,
                                    &p.project_id,
                                    now,
                                ) {
                                    report.skills_registered += prep.skills_registered;
                                    report.mcp_servers_registered += prep.mcp_servers_registered;
                                    report.plugins_registered += prep.plugins_registered;
                                    report.rules_registered += prep.rules_registered;
                                }
                            }
                        }
                    }
                    json_response("200 OK", &json!({ "report": report }))
                }
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/watch-tick") => {
            let sock_path = resolve_dashboard_socket_path(db_dir);
            if sock_path.exists() {
                if let Ok(crate::ipc::IpcResponse::WatchTickCompleted { report }) =
                    crate::ipc::send_ipc_unix(
                        &sock_path,
                        &crate::ipc::IpcRequest::WatchTick { eager_sync: true },
                    )
                {
                    return json_response("200 OK", &json!({ "via": "ipc", "report": report }));
                }
            }
            let probe = OsProcessProbe;
            match store.run_watch_tick(true, now_epoch_ms(), &probe) {
                Ok(report) => {
                    json_response("200 OK", &json!({ "via": "direct", "report": report }))
                }
                Err(e) => error_json_response(e),
            }
        }
        ("GET", "/api/feedback/status") => {
            let status = store.watchdog_status();
            json_response("200 OK", &json!({ "watchdog": status }))
        }
        ("POST", "/api/feedback/config") => {
            let body: Value = match serde_json::from_slice(req_body) {
                Ok(v) => v,
                Err(_) => {
                    return json_response(
                        "400 Bad Request",
                        &json!({ "error": "invalid JSON body" }),
                    );
                }
            };
            let mut cfg = store.load_watchdog_config();
            if let Some(repo) = body.get("repo").and_then(Value::as_str) {
                cfg.repo = repo.trim().to_string();
            }
            if let Some(en) = body.get("auto_report_enabled").and_then(Value::as_bool) {
                cfg.auto_report_enabled = en;
            }
            if let Some(cd) = body.get("cooldown_secs").and_then(Value::as_u64) {
                cfg.cooldown_secs = cd;
            }
            if let Some(dh) = body.get("deferred_stuck_hours").and_then(Value::as_u64) {
                cfg.deferred_stuck_hours = dh;
            }
            if let Some(rss) = body.get("high_rss_mib").and_then(Value::as_u64) {
                cfg.high_rss_mib = rss;
            }
            if let Some(cpu) = body.get("high_cpu_pct").and_then(Value::as_u64) {
                cfg.high_cpu_pct = cpu;
            }
            if let Some(ms) = body.get("high_tick_ms").and_then(Value::as_u64) {
                cfg.high_tick_ms = ms;
            }
            match store.save_watchdog_config(&cfg) {
                Ok(saved) => json_response("200 OK", &json!({ "config": saved })),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/feedback/report") => {
            let body: Value = serde_json::from_slice(req_body).unwrap_or_else(|_| json!({}));
            let fp = body.get("fingerprint").and_then(Value::as_str);
            let note = body.get("user_note").and_then(Value::as_str);
            let dry_run = body.get("dry_run").and_then(Value::as_bool).unwrap_or(true);
            match store.render_or_submit_feedback_report(fp, note, dry_run, now_epoch_ms()) {
                Ok(outcome) => json_response("200 OK", &json!({ "outcome": outcome })),
                Err(e) => error_json_response(e),
            }
        }
        ("POST", "/api/feedback/resolve") => {
            let body: Value = match serde_json::from_slice(req_body) {
                Ok(v) => v,
                Err(_) => {
                    return json_response(
                        "400 Bad Request",
                        &json!({ "error": "invalid JSON body" }),
                    );
                }
            };
            let Some(fp) = body
                .get("fingerprint")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            else {
                return json_response(
                    "400 Bad Request",
                    &json!({ "error": "missing fingerprint" }),
                );
            };
            match store.resolve_watchdog_incident(fp, now_epoch_ms()) {
                Ok(resolved) => json_response(
                    "200 OK",
                    &json!({ "fingerprint": fp, "resolved": resolved }),
                ),
                Err(e) => error_json_response(e),
            }
        }
        _ => json_response("404 Not Found", &json!({ "error": "Not Found" })),
    }
}

/// Serve the hardened interactive local Control Center over `127.0.0.1:<port>` (NEVER `0.0.0.0`),
/// gated by a per-session Bearer token, strict localhost `Host`/`Origin` CSRF/DNS-rebinding guards,
/// 256 KiB body cap, and strict security headers (`nosniff`, `X-Frame-Options: DENY`, CSP, `no-store`).
/// Returns the bound `SocketAddr` when `max_requests` finishes (pass `Some(N)` for deterministic tests).
pub fn serve_dashboard_loopback(
    db_path: &Path,
    bind_port: u16,
    auth_token: &str,
    max_requests: Option<usize>,
) -> Result<std::net::SocketAddr, StoreError> {
    let listener = std::net::TcpListener::bind(("127.0.0.1", bind_port))?;
    serve_dashboard_on_listener(db_path, listener, auth_token, max_requests)
}

/// Same as [`serve_dashboard_loopback`], but accepts a pre-bound `TcpListener` (eliminating
/// ephemeral port TOCTOU races in parallel tests and embedded callers).
pub fn serve_dashboard_on_listener(
    db_path: &Path,
    listener: std::net::TcpListener,
    auth_token: &str,
    max_requests: Option<usize>,
) -> Result<std::net::SocketAddr, StoreError> {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::time::Duration;

    let addr = listener.local_addr()?;
    let mut store = EventStore::open(db_path)?;
    let db_dir = db_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .map(Path::to_path_buf);
    let mut handled = 0usize;
    let expected_bearer = format!("Bearer {auth_token}");

    for incoming in listener.incoming() {
        let mut stream = match incoming {
            Ok(s) => s,
            Err(_) => continue,
        };
        let _ = stream.set_read_timeout(Some(Duration::from_secs(3)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(3)));

        let mut reader = BufReader::new(&stream);
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).unwrap_or(0) == 0 {
            continue;
        }
        let mut bearer_ok = false;
        let mut content_length: usize = 0;
        let mut origin_header: Option<String> = None;
        let mut host_header: Option<String> = None;
        let mut headers_too_large = request_line.len() > 8192;
        let mut header_count = 0usize;

        loop {
            let mut hdr = String::new();
            if reader.read_line(&mut hdr).unwrap_or(0) == 0 {
                break;
            }
            if hdr.len() > 8192 {
                headers_too_large = true;
                break;
            }
            let t = hdr.trim();
            if t.is_empty() {
                break;
            }
            header_count += 1;
            if header_count > 64 {
                headers_too_large = true;
                break;
            }
            if let Some((k, v)) = t.split_once(':') {
                let val = v.trim();
                if k.eq_ignore_ascii_case("authorization") && ct_eq(val, &expected_bearer) {
                    bearer_ok = true;
                } else if k.eq_ignore_ascii_case("content-length") {
                    content_length = val.parse::<usize>().unwrap_or(usize::MAX);
                } else if k.eq_ignore_ascii_case("origin") {
                    origin_header = Some(val.to_string());
                } else if k.eq_ignore_ascii_case("host") {
                    host_header = Some(val.to_string());
                }
            }
        }

        let parts: Vec<&str> = request_line.split_whitespace().collect();
        let method = parts.first().copied().unwrap_or("");
        let target = parts.get(1).copied().unwrap_or("/");
        let (path_only, query) = target.split_once('?').unwrap_or((target, ""));
        let query_params = parse_query_params(query);
        let query_ok = method == "GET"
            && query_params
                .get("token")
                .map(|t| ct_eq(t, auth_token))
                .unwrap_or(false);

        let bad_host = host_header
            .as_deref()
            .map(|h| !is_safe_localhost_host(h))
            .unwrap_or(false);
        let bad_origin = method == "POST"
            && origin_header
                .as_deref()
                .map(|o| !is_safe_localhost_origin(o))
                .unwrap_or(false);

        let (status, content_type, body) = if headers_too_large {
            json_response(
                "431 Request Header Fields Too Large",
                &json!({ "error": "Request Header Fields Too Large" }),
            )
        } else if method == "GET" && path_only == "/favicon.ico" {
            ("204 No Content", "image/x-icon", Vec::new())
        } else if bad_host {
            json_response(
                "403 Forbidden",
                &json!({ "error": "Forbidden: invalid Host header" }),
            )
        } else if !matches!(method, "GET" | "POST") {
            (
                "405 Method Not Allowed",
                "text/plain; charset=utf-8",
                b"Method Not Allowed\n".to_vec(),
            )
        } else if bad_origin {
            json_response(
                "403 Forbidden",
                &json!({ "error": "Forbidden: cross-origin POST rejected" }),
            )
        } else if !auth_token.is_empty() && !bearer_ok && !query_ok {
            (
                "401 Unauthorized",
                "text/plain; charset=utf-8",
                b"Unauthorized: provide Authorization: Bearer <token>\n".to_vec(),
            )
        } else if content_length > MAX_DASHBOARD_POST_BYTES {
            json_response(
                "413 Payload Too Large",
                &json!({ "error": "Payload Too Large" }),
            )
        } else {
            let mut req_body = vec![0u8; content_length];
            let read_ok = if content_length > 0 {
                reader.read_exact(&mut req_body).is_ok()
            } else {
                true
            };
            if !read_ok {
                json_response(
                    "400 Bad Request",
                    &json!({ "error": "incomplete request body" }),
                )
            } else {
                handle_dashboard_route(
                    &mut store,
                    db_dir.as_deref(),
                    method,
                    path_only,
                    &query_params,
                    &req_body,
                    auth_token,
                )
            }
        };

        let header = format!(
            "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nX-Content-Type-Options: nosniff\r\nX-Frame-Options: DENY\r\nReferrer-Policy: no-referrer\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'; script-src 'unsafe-inline'; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'self'\r\nCache-Control: no-store\r\nConnection: close\r\n\r\n",
            body.len()
        );
        let _ = stream.write_all(header.as_bytes());
        let _ = stream.write_all(&body);
        let _ = stream.flush();

        handled += 1;
        if max_requests.map(|m| handled >= m).unwrap_or(false) {
            break;
        }
    }
    Ok(addr)
}
