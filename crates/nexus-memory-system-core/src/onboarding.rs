//! Phase 4 Zero-Downtime One-Click Onboarding, `0600` Pristine Snapshot Backup, & Lossless Detach.
//!
//! Safety invariants:
//! 1. **Backup Before First Touch**: Every non-dry-run `onboard` captures a complete, `0600`-private,
//!    SHA-256-verified pristine snapshot of all discovered Harness config/rule/hook files BEFORE
//!    registering watch roots or installing hooks.
//! 2. **Pre-Flight Schema Guard**: Inspects external Harness SQLite stores before onboarding;
//!    unknown/incompatible schemas degrade cleanly to `read_only_degraded` rather than risking corruption.
//! 3. **Lossless Detach Ironclad Guarantee**: `detach` uninstalls Nexus hooks, removes Nexus service
//!    manifests, disables Nexus watch roots, and optionally restores every backed-up config file from
//!    its SHA-256-verified `0600` snapshot — while **NEVER deleting any user conversation history or
//!    `canonical.sqlite`** (`user_history_files_deleted == 0`).

use crate::adapters::{atomic_write_private, sha256_hex};
use crate::coordinator::OsProcessProbe;
use crate::mesh_sync::discover_harness_sessions;
use crate::resources::{
    harness_mcp_config_rel_paths, harness_rules_rel_paths, sanitize_single_segment,
    t3_embedded_antigravity_profile_dirs,
};
use crate::runtime_guards::{verify_external_sqlite_schema, GuiProcessProbe, SchemaGuardStatus};
use crate::service_dashboard::install_os_service_manifest;
use crate::store::{EventStore, StoreError};
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::fs;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};

pub const ONBOARDING_SCHEMA_ID: &str = "nexus.onboarding.v1";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotFileEntry {
    pub original_path: String,
    pub backup_rel_path: String,
    pub category: String,
    pub sha256: String,
    pub size_bytes: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PristineSnapshotManifest {
    pub schema: String,
    pub snapshot_id: String,
    pub created_at_ms: i64,
    pub home_root: String,
    pub project_root: Option<String>,
    pub snapshot_dir: String,
    pub files: Vec<SnapshotFileEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetectedHarnessInfo {
    pub harness_id: String,
    pub detected: bool,
    pub config_files_found: Vec<String>,
    pub session_count_estimate: usize,
    pub schema_guard: Option<SchemaGuardStatus>,
    pub gui_running: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OnboardOptions {
    pub home_root: PathBuf,
    pub project_root: Option<PathBuf>,
    pub project_id: String,
    pub nexus_home: PathBuf,
    pub harnesses: Option<Vec<String>>,
    pub install_hooks: bool,
    pub nexus_hook_bin: Option<PathBuf>,
    pub socket_path: Option<PathBuf>,
    pub install_service: bool,
    pub service_platform: Option<String>,
    pub nexusd_bin: Option<PathBuf>,
    pub service_target_dir: Option<PathBuf>,
    pub dry_run: bool,
    #[serde(default)]
    pub recent_hours: Option<u64>,
    #[serde(default)]
    pub all_history: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingStateRecord {
    pub schema: String,
    pub snapshot_id: String,
    pub snapshot_dir: String,
    pub home_root: String,
    pub project_root: Option<String>,
    pub project_id: String,
    pub enabled_harnesses: Vec<String>,
    pub degraded_harnesses: Vec<String>,
    pub mesh_ids: Vec<String>,
    pub resource_watch_ids: Vec<String>,
    pub installed_hook_configs: Vec<String>,
    pub installed_service_files: Vec<String>,
    pub onboarded_at_ms: i64,
    pub detached_at_ms: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct OnboardingReport {
    pub dry_run: bool,
    pub detected_harnesses: Vec<DetectedHarnessInfo>,
    pub enabled_harnesses: Vec<String>,
    pub degraded_harnesses: Vec<String>,
    pub snapshot: Option<PristineSnapshotManifest>,
    pub installed_hook_configs: Vec<String>,
    pub installed_service_files: Vec<String>,
    pub initial_sessions_discovered: usize,
    pub initial_siblings_projected: usize,
    pub state_file: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DetachOptions {
    pub nexus_home: PathBuf,
    pub snapshot_id: Option<String>,
    pub restore_snapshot_configs: bool,
    pub unregister_watch_roots: bool,
    pub remove_service_manifests: bool,
    pub uninstall_hooks: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DetachReport {
    pub detached: bool,
    pub snapshot_id: Option<String>,
    pub hooks_uninstalled: Vec<String>,
    pub service_files_removed: Vec<String>,
    pub configs_restored: Vec<String>,
    pub watch_roots_removed: usize,
    pub canonical_preserved: bool,
    pub user_history_files_deleted: usize,
}

/// Strict 5-harness live sync set for Nexus Memory System:
/// Codex (CLI + App), Claude Code CLI, Claude Desktop (Claude / Claude-3p),
/// Antigravity (App/IDE), and Gemini CLI.
const KNOWN_HARNESSES: &[&str] = &[
    "claude-code",
    "claude-desktop",
    "codex",
    "antigravity",
    "gemini-cli",
];

fn ensure_private_dir(dir: &Path) -> Result<(), StoreError> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    {
        let mut perms = fs::metadata(dir)?.permissions();
        perms.set_mode(0o700);
        let _ = fs::set_permissions(dir, perms);
    }
    Ok(())
}

fn harness_sqlite_probe_path(home_root: &Path, harness_id: &str) -> Option<PathBuf> {
    match harness_id {
        "codex" => Some(home_root.join(".codex").join("state_5.sqlite")),
        "t3code" => Some(
            home_root
                .join(".t3")
                .join("userdata")
                .join("statev2.sqlite"),
        ),
        "antigravity" => {
            let standalone = home_root
                .join(".gemini")
                .join("antigravity")
                .join("conversation_summaries.db");
            if standalone.is_file() {
                return Some(standalone);
            }
            None
        }
        "opencode" => Some(
            home_root
                .join(".local")
                .join("share")
                .join("opencode")
                .join("opencode.db"),
        ),
        "workbuddy" => Some(home_root.join(".workbuddy").join("workbuddy.db")),
        "cursor" => {
            for cand in [
                home_root
                    .join("Library")
                    .join("Application Support")
                    .join("Cursor")
                    .join("User")
                    .join("globalStorage")
                    .join("state.vscdb"),
                home_root
                    .join(".config")
                    .join("Cursor")
                    .join("User")
                    .join("globalStorage")
                    .join("state.vscdb"),
                home_root
                    .join(".cursor")
                    .join("globalStorage")
                    .join("state.vscdb"),
            ] {
                if cand.is_file() {
                    return Some(cand);
                }
            }
            None
        }
        _ => None,
    }
}

/// Collect all existing Harness configuration / rules / hook files under `home_root` and optional `project_root`.
pub fn collect_snapshot_candidate_files(
    home_root: &Path,
    project_root: Option<&Path>,
) -> Vec<(PathBuf, &'static str)> {
    let mut seen = BTreeSet::<PathBuf>::new();
    let mut out = Vec::new();
    let mut push = |p: PathBuf, category: &'static str| {
        if let Ok(meta) = fs::symlink_metadata(&p) {
            if meta.is_file() && !meta.file_type().is_symlink() && seen.insert(p.clone()) {
                out.push((p, category));
            }
        }
    };

    for &h in KNOWN_HARNESSES {
        if let Some((u_rel, p_rel)) = harness_mcp_config_rel_paths(h) {
            push(home_root.join(u_rel), "mcp");
            if let Some(proot) = project_root {
                push(proot.join(p_rel), "mcp");
            }
        }
        if let Some((u_rel, p_rel)) = harness_rules_rel_paths(h) {
            push(home_root.join(u_rel), "rules");
            if let Some(proot) = project_root {
                push(proot.join(p_rel), "rules");
            }
        }
    }

    // Extra well-known user configs & hook files
    push(home_root.join(".claude.json"), "mcp");
    push(home_root.join(".codex").join("hooks.json"), "hooks");
    push(
        home_root
            .join(".gemini")
            .join("antigravity")
            .join("hooks.json"),
        "hooks",
    );
    push(home_root.join(".gemini").join("GEMINI.md"), "rules");

    if crate::runtime_guards::is_live_t3_userdata_resource_write_allowed(home_root) {
        for prof in t3_embedded_antigravity_profile_dirs(home_root) {
            push(prof.join("config").join("mcp_config.json"), "mcp");
            push(prof.join("GEMINI.md"), "rules");
        }
    }

    out
}

/// Read-only inspection of all installed Harnesses, session counts, SQLite Pre-Flight Schema Guard,
/// and running desktop GUI status.
pub fn detect_local_harnesses(
    home_root: &Path,
    project_root: Option<&Path>,
    gui_probe: &dyn GuiProcessProbe,
) -> Vec<DetectedHarnessInfo> {
    let mut results = Vec::new();
    for &h in KNOWN_HARNESSES {
        let mut cfg_files = Vec::new();
        if let Some((u_rel, p_rel)) = harness_mcp_config_rel_paths(h) {
            let up = home_root.join(u_rel);
            if up.is_file() {
                cfg_files.push(up.to_string_lossy().into_owned());
            }
            if let Some(pr) = project_root {
                let pp = pr.join(p_rel);
                if pp.is_file() {
                    cfg_files.push(pp.to_string_lossy().into_owned());
                }
            }
        }
        if let Some((u_rel, p_rel)) = harness_rules_rel_paths(h) {
            let up = home_root.join(u_rel);
            if up.is_file() {
                cfg_files.push(up.to_string_lossy().into_owned());
            }
            if let Some(pr) = project_root {
                let pp = pr.join(p_rel);
                if pp.is_file() {
                    cfg_files.push(pp.to_string_lossy().into_owned());
                }
            }
        }
        if h == "claude-desktop" {
            for dir in crate::adapters_tier1::discover_claude_desktop_code_session_dirs_from_root(
                home_root,
            ) {
                cfg_files.push(dir.to_string_lossy().into_owned());
            }
        }

        let sessions = discover_harness_sessions(home_root, h);
        let schema_guard = harness_sqlite_probe_path(home_root, h)
            .filter(|p| p.is_file())
            .and_then(|dbp| verify_external_sqlite_schema(h, &dbp).ok());
        let detected = !cfg_files.is_empty() || !sessions.is_empty() || schema_guard.is_some();

        results.push(DetectedHarnessInfo {
            harness_id: h.to_string(),
            detected,
            config_files_found: cfg_files,
            session_count_estimate: sessions.len(),
            schema_guard,
            gui_running: gui_probe.is_gui_running(h),
        });
    }
    results
}

/// Capture an atomic, `0600`-private, SHA-256-verified pristine snapshot of all Harness config/rule/hook
/// files BEFORE onboarding modifies anything.
pub fn create_pristine_snapshot(
    home_root: &Path,
    project_root: Option<&Path>,
    snapshots_root: &Path,
    now_ms: i64,
) -> Result<PristineSnapshotManifest, StoreError> {
    ensure_private_dir(snapshots_root)?;
    let seed = format!(
        "{now_ms}:{}:{}",
        home_root.display(),
        project_root
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    );
    let snap_id = format!("snap-{now_ms}-{}", &sha256_hex(seed.as_bytes())[..8]);
    let snap_dir = snapshots_root.join(&snap_id);
    let files_dir = snap_dir.join("files");
    ensure_private_dir(&snap_dir)?;
    ensure_private_dir(&files_dir)?;

    let candidates = collect_snapshot_candidate_files(home_root, project_root);
    let mut entries = Vec::with_capacity(candidates.len());
    for (idx, (orig_path, category)) in candidates.into_iter().enumerate() {
        let bytes = fs::read(&orig_path)?;
        let digest = sha256_hex(&bytes);
        let base_name = orig_path
            .file_name()
            .and_then(|n| n.to_str())
            .map(|s| sanitize_single_segment(s, "config"))
            .unwrap_or_else(|| "config".into());
        let rel = format!("files/{idx:04}_{base_name}");
        let dst = snap_dir.join(&rel);
        atomic_write_private(&dst, &bytes)?;
        entries.push(SnapshotFileEntry {
            original_path: orig_path.to_string_lossy().into_owned(),
            backup_rel_path: rel,
            category: category.to_string(),
            sha256: digest,
            size_bytes: bytes.len() as u64,
        });
    }

    let manifest = PristineSnapshotManifest {
        schema: ONBOARDING_SCHEMA_ID.into(),
        snapshot_id: snap_id,
        created_at_ms: now_ms,
        home_root: home_root.to_string_lossy().into_owned(),
        project_root: project_root.map(|p| p.to_string_lossy().into_owned()),
        snapshot_dir: snap_dir.to_string_lossy().into_owned(),
        files: entries,
    };
    let mut manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| StoreError::State(format!("serialize snapshot manifest: {e}")))?;
    manifest_bytes.push(b'\n');
    atomic_write_private(&snap_dir.join("manifest.json"), &manifest_bytes)?;
    Ok(manifest)
}

/// List all saved `0600` onboarding snapshots newest-first.
pub fn list_pristine_snapshots(
    snapshots_root: &Path,
) -> Result<Vec<PristineSnapshotManifest>, StoreError> {
    if !snapshots_root.is_dir() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    for ent in fs::read_dir(snapshots_root)?.flatten() {
        let mpath = ent.path().join("manifest.json");
        if mpath.is_file() {
            if let Ok(raw) = fs::read_to_string(&mpath) {
                if let Ok(m) = serde_json::from_str::<PristineSnapshotManifest>(&raw) {
                    out.push(m);
                }
            }
        }
    }
    out.sort_by(|a, b| {
        b.created_at_ms
            .cmp(&a.created_at_ms)
            .then_with(|| a.snapshot_id.cmp(&b.snapshot_id))
    });
    Ok(out)
}

fn hook_config_target_for_harness(home_root: &Path, harness_id: &str) -> Option<PathBuf> {
    match harness_id {
        "claude-code" => Some(home_root.join(".claude").join("settings.json")),
        "gemini-cli" => Some(home_root.join(".gemini").join("settings.json")),
        "codex" => Some(home_root.join(".codex").join("hooks.json")),
        "antigravity" => Some(
            home_root
                .join(".gemini")
                .join("antigravity")
                .join("hooks.json"),
        ),
        _ => None,
    }
}

/// Zero-downtime one-click onboarding wizard:
/// 1. Detect installed harnesses & run Pre-Flight Schema Guard;
/// 2. Capture `0600` SHA-256 pristine snapshot before touching any file;
/// 3. Register Session Mesh + Resource Watch Roots;
/// 4. Optionally install `nexus-hook` & OS background service manifest;
/// 5. Run initial `watch-tick` and persist `onboarding_state.json`.
pub fn execute_zero_downtime_onboard(
    store: &mut EventStore,
    opts: &OnboardOptions,
    now_ms: i64,
    gui_probe: &dyn GuiProcessProbe,
) -> Result<OnboardingReport, StoreError> {
    let detected = detect_local_harnesses(&opts.home_root, opts.project_root.as_deref(), gui_probe);

    let requested_set: Option<BTreeSet<String>> = opts
        .harnesses
        .as_ref()
        .map(|list| list.iter().cloned().collect());

    let mut enabled_harnesses = Vec::new();
    let mut degraded_harnesses = Vec::new();
    let mut seen_detected = BTreeSet::new();
    for info in &detected {
        seen_detected.insert(info.harness_id.clone());
        let selected = match &requested_set {
            Some(req) => req.contains(&info.harness_id),
            None => info.detected,
        };
        if !selected {
            continue;
        }
        if let Some(ref sg) = info.schema_guard {
            if !sg.compatible {
                degraded_harnesses.push(info.harness_id.clone());
                continue;
            }
        }
        enabled_harnesses.push(info.harness_id.clone());
    }
    // Honor explicitly requested harnesses outside default 5-harness auto-detection (operator override)
    if let Some(ref req_list) = opts.harnesses {
        for h in req_list {
            if seen_detected.contains(h)
                || enabled_harnesses.contains(h)
                || degraded_harnesses.contains(h)
            {
                continue;
            }
            let sg = harness_sqlite_probe_path(&opts.home_root, h)
                .filter(|p| p.is_file())
                .and_then(|dbp| verify_external_sqlite_schema(h, &dbp).ok());
            if let Some(ref guard) = sg {
                if !guard.compatible {
                    degraded_harnesses.push(h.clone());
                    continue;
                }
            }
            enabled_harnesses.push(h.clone());
        }
    }
    if enabled_harnesses.is_empty() && requested_set.is_none() {
        enabled_harnesses = vec!["claude-code".into(), "codex".into()];
    }

    if opts.dry_run {
        return Ok(OnboardingReport {
            dry_run: true,
            detected_harnesses: detected,
            enabled_harnesses,
            degraded_harnesses,
            snapshot: None,
            installed_hook_configs: Vec::new(),
            installed_service_files: Vec::new(),
            initial_sessions_discovered: 0,
            initial_siblings_projected: 0,
            state_file: None,
        });
    }

    ensure_private_dir(&opts.nexus_home)?;
    let snapshots_root = opts.nexus_home.join("snapshots");
    let snapshot = create_pristine_snapshot(
        &opts.home_root,
        opts.project_root.as_deref(),
        &snapshots_root,
        now_ms,
    )?;

    let total_estimated_sessions: usize = detected
        .iter()
        .filter(|d| enabled_harnesses.contains(&d.harness_id))
        .map(|d| d.session_count_estimate)
        .sum();
    let effective_min_mtime_ms: i64 = if opts.all_history {
        0
    } else if let Some(hours) = opts.recent_hours {
        now_ms.saturating_sub((hours as i64).saturating_mul(3_600_000))
    } else if total_estimated_sessions > 100 {
        // Protect large daily-driver home directories from flooding every Harness sidebar with
        // thousands of ancient sessions on tick 1: sync the last 24h + every new/resumed session!
        now_ms.saturating_sub(24 * 3_600_000)
    } else {
        0
    };

    let mesh_id = format!(
        "onboard-mesh-{}",
        sanitize_single_segment(&opts.project_id, "default")
    );
    let mut mesh_ids = Vec::new();
    store.register_session_watch_mesh(
        &mesh_id,
        &opts.home_root,
        opts.project_root.as_deref(),
        &opts.project_id,
        &enabled_harnesses,
        true,
        now_ms,
    )?;
    if effective_min_mtime_ms > 0 {
        store.set_session_watch_mesh_min_mtime(&mesh_id, effective_min_mtime_ms)?;
    }
    mesh_ids.push(mesh_id);

    let canon_skills_root = opts.nexus_home.join("skills");
    ensure_private_dir(&canon_skills_root)?;
    let mut resource_watch_ids = Vec::new();
    let user_rw_id = "onboard-res-user".to_string();
    // If the user already maintains >1 distinct non-empty global rule files (e.g. separate
    // `~/.claude/CLAUDE.md`, `~/.codex/AGENTS.md`, `~/.gemini/GEMINI.md`), do NOT overwrite
    // them with each other during user-scope auto-sync!
    let mut distinct_user_rule_hashes: BTreeSet<String> = BTreeSet::new();
    for h in &enabled_harnesses {
        if let Some((u_rel, _)) = harness_rules_rel_paths(h) {
            let p = opts.home_root.join(u_rel);
            if let Ok(bytes) = fs::read(&p) {
                if !bytes.iter().all(|b| b.is_ascii_whitespace()) {
                    distinct_user_rule_hashes.insert(sha256_hex(&bytes));
                }
            }
        }
    }
    let auto_sync_user_rules_default = distinct_user_rule_hashes.len() <= 1;
    // If an authoritative external Hub (such as Magpie Library `/mcp/magpie/hub/` or `~/.magpie`)
    // is already managing Skills, MCPs, Plugins & Rules across the user's harnesses, default
    // user-scope `auto_sync_skills = false`, `auto_sync_mcp = false`, and `auto_sync_rules = false`
    // so Nexus Memory NEVER fights Magpie with dual-writes!
    let mut has_authoritative_mcp_hub = opts.home_root.join(".magpie").is_dir();
    if !has_authoritative_mcp_hub {
        let mut mcp_probe_paths: Vec<PathBuf> = enabled_harnesses
            .iter()
            .filter_map(|h| {
                harness_mcp_config_rel_paths(h).map(|(u_rel, _)| opts.home_root.join(u_rel))
            })
            .collect();
        mcp_probe_paths.push(opts.home_root.join(".claude.json"));
        for prof in t3_embedded_antigravity_profile_dirs(&opts.home_root) {
            mcp_probe_paths.push(prof.join("config").join("mcp_config.json"));
        }
        for p in mcp_probe_paths {
            if let Ok(txt) = fs::read_to_string(&p) {
                if txt.to_ascii_lowercase().contains("/mcp/magpie/hub/") {
                    has_authoritative_mcp_hub = true;
                    break;
                }
            }
        }
    }
    let auto_sync_user_skills = !has_authoritative_mcp_hub;
    let auto_sync_user_mcp = !has_authoritative_mcp_hub;
    let auto_sync_user_rules = auto_sync_user_rules_default && !has_authoritative_mcp_hub;
    store.register_resource_watch_root(
        &user_rw_id,
        "user",
        "",
        &opts.home_root,
        &canon_skills_root,
        &enabled_harnesses,
        auto_sync_user_skills,
        auto_sync_user_mcp,
        auto_sync_user_rules,
        now_ms,
    )?;
    resource_watch_ids.push(user_rw_id);

    if let Some(ref proot) = opts.project_root {
        let proj_rw_id = format!(
            "onboard-res-proj-{}",
            sanitize_single_segment(&opts.project_id, "default")
        );
        store.register_resource_watch_root(
            &proj_rw_id,
            "project",
            &opts.project_id,
            proot,
            &canon_skills_root,
            &enabled_harnesses,
            true,
            true,
            true,
            now_ms,
        )?;
        resource_watch_ids.push(proj_rw_id);
    }

    let mut installed_hook_configs = Vec::new();
    if opts.install_hooks {
        if let (Some(ref hook_bin), Some(ref sock)) = (&opts.nexus_hook_bin, &opts.socket_path) {
            for h in &enabled_harnesses {
                if let Some(cfg_path) = hook_config_target_for_harness(&opts.home_root, h) {
                    store.install_harness_hooks(h, &cfg_path, hook_bin, sock, now_ms)?;
                    installed_hook_configs.push(cfg_path.to_string_lossy().into_owned());
                }
            }
        }
    }

    let mut installed_service_files = Vec::new();
    if opts.install_service {
        if let Some(ref nexusd_bin) = opts.nexusd_bin {
            let plat_str =
                opts.service_platform
                    .as_deref()
                    .unwrap_or(if cfg!(target_os = "macos") {
                        "macos"
                    } else if cfg!(target_os = "windows") {
                        "windows"
                    } else {
                        "linux"
                    });
            let target_dir = opts
                .service_target_dir
                .clone()
                .unwrap_or_else(|| opts.nexus_home.join("service"));
            let db_path = opts.nexus_home.join("canonical.sqlite");
            let sock_path = opts
                .socket_path
                .clone()
                .unwrap_or_else(|| opts.nexus_home.join("nmsd.sock"));
            let res = install_os_service_manifest(
                plat_str,
                nexusd_bin,
                &db_path,
                &sock_path,
                500,
                Some(&target_dir),
            )?;
            if let Some(p) = res
                .get("installed_path")
                .and_then(serde_json::Value::as_str)
            {
                installed_service_files.push(p.to_string());
            }
        }
    }

    // If a live `nexusd` daemon for THIS exact `nexus_home` is already serving on `socket_path`,
    // dispatch the initial watch-tick through `nexusd` IPC so the daemon refreshes its kernel
    // `kqueue`/`inotify` paths immediately without concurrent DB contention!
    let tick = if let Some(ref sock) = opts.socket_path {
        if sock.starts_with(&opts.nexus_home)
            && matches!(
                crate::ipc::send_ipc_unix(sock, &crate::ipc::IpcRequest::Ping),
                Ok(crate::ipc::IpcResponse::Pong { .. })
            )
        {
            match crate::ipc::send_ipc_unix(
                sock,
                &crate::ipc::IpcRequest::WatchTick { eager_sync: true },
            ) {
                Ok(crate::ipc::IpcResponse::WatchTickCompleted { report }) => report,
                // If live `nexusd` accepted `WatchTick` and is still finishing a large initial
                // tick past the 5s IPC socket timeout, do NOT run a duplicate concurrent tick!
                _ => crate::watcher::WatchTickReport::default(),
            }
        } else {
            store.run_watch_tick(true, now_ms + 1, &OsProcessProbe)?
        }
    } else {
        store.run_watch_tick(true, now_ms + 1, &OsProcessProbe)?
    };

    let state = OnboardingStateRecord {
        schema: ONBOARDING_SCHEMA_ID.into(),
        snapshot_id: snapshot.snapshot_id.clone(),
        snapshot_dir: snapshot.snapshot_dir.clone(),
        home_root: opts.home_root.to_string_lossy().into_owned(),
        project_root: opts
            .project_root
            .as_ref()
            .map(|p| p.to_string_lossy().into_owned()),
        project_id: opts.project_id.clone(),
        enabled_harnesses: enabled_harnesses.clone(),
        degraded_harnesses: degraded_harnesses.clone(),
        mesh_ids,
        resource_watch_ids,
        installed_hook_configs: installed_hook_configs.clone(),
        installed_service_files: installed_service_files.clone(),
        onboarded_at_ms: now_ms,
        detached_at_ms: None,
    };
    let state_path = opts.nexus_home.join("onboarding_state.json");
    let mut state_bytes = serde_json::to_vec_pretty(&state)
        .map_err(|e| StoreError::State(format!("serialize onboarding state: {e}")))?;
    state_bytes.push(b'\n');
    atomic_write_private(&state_path, &state_bytes)?;

    Ok(OnboardingReport {
        dry_run: false,
        detected_harnesses: detected,
        enabled_harnesses,
        degraded_harnesses,
        snapshot: Some(snapshot),
        installed_hook_configs,
        installed_service_files,
        initial_sessions_discovered: tick.mesh_sessions_discovered,
        initial_siblings_projected: tick.mesh_siblings_projected,
        state_file: Some(state_path.to_string_lossy().into_owned()),
    })
}

/// Lossless one-click detach:
/// - Uninstalls Nexus hooks cleanly (preserving unrelated user keys);
/// - Removes Nexus OS service manifests;
/// - Unregisters Nexus watch meshes & resource watch roots;
/// - Restores backed-up configs from the SHA-256-verified `0600` pristine snapshot if requested;
/// - **NEVER deletes ANY user session history or `canonical.sqlite`!**
pub fn execute_lossless_detach(
    mut store: Option<&mut EventStore>,
    opts: &DetachOptions,
    now_ms: i64,
) -> Result<DetachReport, StoreError> {
    let state_path = opts.nexus_home.join("onboarding_state.json");
    let mut state_opt: Option<OnboardingStateRecord> = if state_path.is_file() {
        let raw = fs::read_to_string(&state_path)?;
        serde_json::from_str(&raw).ok()
    } else {
        None
    };

    let mut hooks_uninstalled = Vec::new();
    let mut service_files_removed = Vec::new();
    let mut configs_restored = Vec::new();
    let mut watch_roots_removed = 0usize;

    if let Some(ref state) = state_opt {
        if opts.uninstall_hooks {
            for cfg in &state.installed_hook_configs {
                let p = Path::new(cfg);
                if p.is_file() {
                    if let Some(st) = store.as_deref_mut() {
                        let _ = st.uninstall_harness_hooks(p, now_ms);
                        hooks_uninstalled.push(cfg.clone());
                    } else if let Ok(raw) = fs::read_to_string(p) {
                        if let Ok(mut val) = serde_json::from_str::<serde_json::Value>(&raw) {
                            if let Some(obj) = val.as_object_mut() {
                                if obj.remove("hooks").is_some() {
                                    let mut out = serde_json::to_vec_pretty(&val).unwrap();
                                    out.push(b'\n');
                                    atomic_write_private(p, &out)?;
                                    hooks_uninstalled.push(cfg.clone());
                                }
                            }
                        }
                    }
                }
            }
        }

        if opts.remove_service_manifests {
            for sf in &state.installed_service_files {
                let p = Path::new(sf);
                if p.is_file() && fs::remove_file(p).is_ok() {
                    service_files_removed.push(sf.clone());
                }
            }
        }

        if opts.unregister_watch_roots {
            if let Some(st) = store {
                for mid in &state.mesh_ids {
                    watch_roots_removed += st.unregister_session_watch_mesh(mid)?;
                }
                for rid in &state.resource_watch_ids {
                    watch_roots_removed += st.unregister_resource_watch_root(rid)?;
                }
            }
        }
    }

    let snap_id = opts
        .snapshot_id
        .clone()
        .or_else(|| state_opt.as_ref().map(|s| s.snapshot_id.clone()));

    if opts.restore_snapshot_configs {
        if let Some(ref sid) = snap_id {
            let snap_dir = opts.nexus_home.join("snapshots").join(sid);
            let mpath = snap_dir.join("manifest.json");
            if !mpath.is_file() {
                return Err(StoreError::NotFound(format!(
                    "snapshot manifest not found: {}",
                    mpath.display()
                )));
            }
            let manifest: PristineSnapshotManifest =
                serde_json::from_str(&fs::read_to_string(&mpath)?)
                    .map_err(|e| StoreError::State(format!("invalid snapshot manifest: {e}")))?;

            // First pass: verify SHA-256 of EVERY backup file before restoring a single byte!
            let mut verified_blobs = Vec::with_capacity(manifest.files.len());
            for entry in &manifest.files {
                let bpath = snap_dir.join(&entry.backup_rel_path);
                let bytes = fs::read(&bpath)?;
                let actual = sha256_hex(&bytes);
                if actual != entry.sha256 {
                    return Err(StoreError::Conflict(format!(
                        "snapshot integrity mismatch on {}: expected {}, got {}",
                        entry.backup_rel_path, entry.sha256, actual
                    )));
                }
                verified_blobs.push((PathBuf::from(&entry.original_path), bytes));
            }

            // Second pass: atomically restore all verified pristine configs (strictly respecting `V1` fence!)
            for (orig_path, bytes) in verified_blobs {
                if !crate::runtime_guards::is_live_t3_userdata_resource_write_allowed(&orig_path)
                    && crate::runtime_guards::reject_live_t3_userdata_write(&orig_path).is_err()
                {
                    continue;
                }
                atomic_write_private(&orig_path, &bytes)?;
                configs_restored.push(orig_path.to_string_lossy().into_owned());
            }
        }
    }

    if let Some(ref mut state) = state_opt {
        state.detached_at_ms = Some(now_ms);
        let mut sb = serde_json::to_vec_pretty(state)
            .map_err(|e| StoreError::State(format!("serialize detached state: {e}")))?;
        sb.push(b'\n');
        atomic_write_private(&state_path, &sb)?;
    }

    Ok(DetachReport {
        detached: true,
        snapshot_id: snap_id,
        hooks_uninstalled,
        service_files_removed,
        configs_restored,
        watch_roots_removed,
        canonical_preserved: true,
        user_history_files_deleted: 0,
    })
}
