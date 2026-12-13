//! Cross-Harness Garbage Collection Engine (`nexus gc --cross-harness`).
//!
//! Manages lifecycle hygiene across ALL supported AI Harnesses (not only Nexus-synced sessions):
//! 1. **Generous Cold-Session Retention & Project Overflow Caps**:
//!    - Protects normal active, recent, locked, and active T3 Code sessions unconditionally.
//!    - Only archives/purges truly ancient cold sessions (default `> 120 days` untouched) or
//!      runaway per-project overflow (default `> 100` sessions under one project).
//! 2. **Bounded Archive Caps (Prevents Archive RAM/SQLite Bloat)**:
//!    - Caps archived sessions per harness (default `50` archived max & `90 days` archive TTL).
//!    - Hard-purges excess archived entries (DB rows + rollouts + Antigravity `brain/` + `agyhub`
//!      entries) and runs SQLite `VACUUM` + `wal_checkpoint(TRUNCATE)` to reclaim memory & disk.
//! 3. **Orphan Disk Artifact Sweep**:
//!    - Reaps orphaned Codex rollouts, Antigravity `conversations/*.db` / `brain/*` / `annotations/*`
//!      absent from `conversation_summaries.db`, and Claude Desktop `local_*.json` missing transcripts.
//! 4. **Cross-Harness Resource GC with Automatic External Manager (Magpie) Protection**:
//!    - Standalone environments: cleans dangling skill symlinks, dead/broken MCP servers, unused
//!      stale plugins, and orphaned projects/sections across harnesses.
//!    - Magpie-managed environments (`respect_external_resource_manager = true`): ONLY cleans
//!      dangling/broken symlinks and Nexus-owned stale blocks (`# BEGIN NEXUS_MEMORY_MCP`), NEVER
//!      mutating Magpie-managed skills/MCPs/plugins, and emits an advisory report for Magpie.

use crate::adapters::atomic_write_private;
use crate::convergence::{
    apply_native_session_lifecycle, find_excluded_t3_reason_for_canonical,
    has_preexisting_native_history, path_disk_bytes, NativeLifecycleAction,
};
use crate::mesh_sync::load_t3_session_lineage;
use crate::resources::harness_skill_rel_paths;
use crate::runtime_guards::{GuiProcessProbe, OsGuiProcessProbe};
use crate::storage_gc::{GcPolicy, MaintenanceGcReport};
use crate::store::{EventStore, StoreError};
use rusqlite::{Connection, OpenFlags};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

const DAY_MS: i64 = 24 * 60 * 60 * 1_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColdSessionAction {
    Archive,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossHarnessGcPolicy {
    /// Sessions untouched longer than this are eligible for cold archive/delete (default: 120 days).
    #[serde(default = "default_cold_days")]
    pub session_cold_max_age_days: u64,
    /// Max active sessions kept per project per harness before oldest excess are archived/purged (default: 100).
    #[serde(default = "default_max_per_project")]
    pub max_sessions_per_project: usize,
    /// Hard cap on archived sessions per harness so archives never bloat RAM/SQLite (default: 50).
    #[serde(default = "default_max_archived")]
    pub max_archived_sessions_per_harness: usize,
    /// Archived sessions older than this are hard-purged (default: 90 days).
    #[serde(default = "default_archived_days")]
    pub archived_max_age_days: u64,
    /// Whether cold/overflow active sessions transition to Archive first or Delete directly.
    #[serde(default = "default_cold_action")]
    pub cold_session_action: ColdSessionAction,
    /// Clean leaked T3 settled/archived/deleted/delegated/scheduled-ephemeral bindings & mirror copies.
    #[serde(default = "default_true")]
    pub clean_t3_ephemeral_leaks: bool,
    /// Scan and clean stale cross-harness resources (Skills, MCPs, Plugins, orphaned projects).
    #[serde(default = "default_true")]
    pub gc_resources: bool,
    /// Automatically detect Magpie and protect Magpie-managed Skills/MCPs/Plugins (advisory-only).
    #[serde(default = "default_true")]
    pub respect_external_resource_manager: bool,
    /// Run SQLite `VACUUM` + `wal_checkpoint(TRUNCATE)` after purges to reclaim disk & memory.
    #[serde(default = "default_true")]
    pub vacuum_sqlite_stores: bool,
    /// Preview only — performs zero mutations on disk or databases.
    #[serde(default)]
    pub dry_run: bool,
}

fn default_cold_days() -> u64 {
    120
}
fn default_max_per_project() -> usize {
    100
}
fn default_max_archived() -> usize {
    50
}
fn default_archived_days() -> u64 {
    90
}
fn default_cold_action() -> ColdSessionAction {
    ColdSessionAction::Archive
}
fn default_true() -> bool {
    true
}

impl Default for CrossHarnessGcPolicy {
    fn default() -> Self {
        Self {
            session_cold_max_age_days: default_cold_days(),
            max_sessions_per_project: default_max_per_project(),
            max_archived_sessions_per_harness: default_max_archived(),
            archived_max_age_days: default_archived_days(),
            cold_session_action: default_cold_action(),
            clean_t3_ephemeral_leaks: true,
            gc_resources: true,
            respect_external_resource_manager: true,
            vacuum_sqlite_stores: true,
            dry_run: false,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcItemRecord {
    pub harness_id: String,
    pub session_id: String,
    pub project_key: String,
    pub title: String,
    pub action: String,
    pub reason: String,
    pub age_days: u64,
    pub bytes: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessGcSummary {
    pub harness_id: String,
    pub total_scanned: usize,
    pub active_kept: usize,
    pub archived_kept: usize,
    pub protected_active_t3_or_recent: usize,
    pub sessions_archived: usize,
    pub sessions_deleted: usize,
    pub orphans_deleted: usize,
    pub bytes_reclaimed: u64,
    pub vacuumed: bool,
    pub skipped_reason: Option<String>,
    pub sample_items: Vec<GcItemRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceAdvisory {
    pub kind: String,
    pub harness_id: String,
    pub name: String,
    pub path: String,
    pub reason: String,
    pub managed_by: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResourceGcSummary {
    pub external_manager_detected: Option<String>,
    pub external_manager_protected: bool,
    pub dangling_symlinks_removed: usize,
    pub stale_skills_removed: usize,
    pub stale_mcps_removed: usize,
    pub stale_plugins_removed: usize,
    pub orphan_projects_removed: usize,
    pub orphan_sections_removed: usize,
    pub bytes_reclaimed: u64,
    pub removed_items: Vec<String>,
    pub externally_managed_advisory: Vec<ResourceAdvisory>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CrossHarnessGcReport {
    pub dry_run: bool,
    pub policy: CrossHarnessGcPolicy,
    pub external_resource_manager: Option<String>,
    pub t3_ephemeral_leaks_cleaned: Vec<GcItemRecord>,
    pub harnesses: Vec<HarnessGcSummary>,
    pub resources: ResourceGcSummary,
    pub maintenance: MaintenanceGcReport,
    pub total_sessions_scanned: usize,
    pub total_sessions_archived: usize,
    pub total_sessions_deleted: usize,
    pub total_orphans_deleted: usize,
    pub total_bytes_reclaimed: u64,
}

/// Detect whether an external hub (currently Magpie) manages Skills, MCPs, and Plugins on this host.
pub fn detect_external_resource_manager(home_root: &Path) -> Option<String> {
    if home_root.join(".config/magpie/library.json").is_file()
        || home_root.join(".magpie").is_dir()
        || home_root.join(".local/bin/magpie-sync-agents").is_file()
    {
        return Some("magpie".to_string());
    }
    let config_probes = [
        home_root.join(".claude.json"),
        home_root.join(".gemini/settings.json"),
        home_root.join(".codex/config.toml"),
        home_root.join(".gemini/antigravity/mcp_config.json"),
    ];
    for p in config_probes {
        if let Ok(raw) = fs::read_to_string(&p) {
            if raw.contains("/mcp/magpie/hub/") || raw.contains("magpie-memory__") {
                return Some("magpie".to_string());
            }
        }
    }
    None
}

#[derive(Debug, Clone)]
struct NativeSessionEntry {
    session_id: String,
    project_key: String,
    title: String,
    updated_at_ms: i64,
    is_archived: bool,
    bytes: u64,
    locator: String,
}

fn file_mtime_ms(path: &Path) -> i64 {
    fs::metadata(path)
        .ok()
        .and_then(|m| m.modified().ok())
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

fn parse_flexible_timestamp_ms(raw: &str) -> i64 {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return 0;
    }
    if let Ok(n) = trimmed.parse::<i64>() {
        return if n > 1_000_000_000_000 { n } else { n * 1_000 };
    }
    if let Ok(dt) = OffsetDateTime::parse(trimmed, &Rfc3339) {
        return (dt.unix_timestamp_nanos() / 1_000_000) as i64;
    }
    // Antigravity SQLite timestamps often look like "2026-03-27 07:49:47+00:00" or "2026-03-27 07:49:47.123000+00:00"
    let normalized = trimmed.replace(' ', "T");
    if let Ok(dt) = OffsetDateTime::parse(&normalized, &Rfc3339) {
        return (dt.unix_timestamp_nanos() / 1_000_000) as i64;
    }
    // Fallback without timezone
    if normalized.len() >= 19 {
        let with_z = format!("{}Z", &normalized[..19]);
        if let Ok(dt) = OffsetDateTime::parse(&with_z, &Rfc3339) {
            return (dt.unix_timestamp_nanos() / 1_000_000) as i64;
        }
    }
    0
}

fn inventory_codex_sessions(
    home_root: &Path,
) -> (Vec<NativeSessionEntry>, Vec<(String, PathBuf, u64)>) {
    let mut entries = Vec::new();
    let mut orphans = Vec::new();
    let codex_home = home_root.join(".codex");
    let state5 = codex_home.join("state_5.sqlite");
    let mut known_ids: HashSet<String> = HashSet::new();

    if state5.is_file() {
        if let Ok(ro) = Connection::open_with_flags(
            &state5,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
            if let Ok(mut stmt) = ro.prepare(
                "SELECT id, COALESCE(cwd, ''), COALESCE(title, ''),
                        COALESCE(updated_at, 0), COALESCE(archived, 0), COALESCE(rollout_path, '')
                 FROM threads",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, i64>(3)?,
                        r.get::<_, i64>(4)?,
                        r.get::<_, String>(5)?,
                    ))
                }) {
                    for (id, cwd, title, upd_raw, arch, rpath) in rows.flatten() {
                        known_ids.insert(id.clone());
                        let upd_ms = if upd_raw > 1_000_000_000_000 {
                            upd_raw
                        } else {
                            upd_raw.saturating_mul(1_000)
                        };
                        let bytes = if !rpath.is_empty() {
                            path_disk_bytes(Path::new(&rpath))
                        } else {
                            0
                        };
                        entries.push(NativeSessionEntry {
                            session_id: id,
                            project_key: if cwd.is_empty() {
                                "(no-cwd)".into()
                            } else {
                                cwd
                            },
                            title,
                            updated_at_ms: upd_ms,
                            is_archived: arch != 0,
                            bytes,
                            locator: rpath,
                        });
                    }
                }
            }
        }
    }

    // Detect orphan rollout `.jsonl` files not registered in `state_5.sqlite`
    if state5.is_file() {
        for sub in ["sessions", "archived_sessions"] {
            collect_codex_orphan_rollouts(&codex_home.join(sub), &known_ids, &mut orphans);
        }
    }

    (entries, orphans)
}

fn collect_codex_orphan_rollouts(
    dir: &Path,
    known_ids: &HashSet<String>,
    out: &mut Vec<(String, PathBuf, u64)>,
) {
    let Ok(rd) = fs::read_dir(dir) else {
        return;
    };
    for ent in rd.flatten() {
        let p = ent.path();
        if p.is_dir() {
            collect_codex_orphan_rollouts(&p, known_ids, out);
            continue;
        }
        let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !fname.starts_with("rollout-") || !fname.ends_with(".jsonl") {
            continue;
        }
        let stem = fname.trim_end_matches(".jsonl");
        let candidate_id = if stem.len() >= 73 && stem.as_bytes()[stem.len() - 37] == b'_' {
            let left = &stem[stem.len() - 73..stem.len() - 37];
            let right = &stem[stem.len() - 36..];
            if crate::adapters::is_valid_uuid(left) && crate::adapters::is_valid_uuid(right) {
                // Segmented Codex rollout `<thread_id>_<segment_id>.jsonl` -> thread owner is `left`!
                Some(left)
            } else if crate::adapters::is_valid_uuid(right) {
                Some(right)
            } else {
                None
            }
        } else if stem.len() >= 36 {
            let tail = &stem[stem.len() - 36..];
            if crate::adapters::is_valid_uuid(tail) {
                Some(tail)
            } else {
                None
            }
        } else {
            None
        };
        if let Some(cid) = candidate_id {
            if !known_ids.contains(cid) {
                let sz = path_disk_bytes(&p);
                out.push((cid.to_string(), p, sz));
            }
        }
    }
}

fn inventory_antigravity_sessions(
    home_root: &Path,
) -> (Vec<NativeSessionEntry>, Vec<(String, PathBuf, u64)>) {
    let mut entries = Vec::new();
    let mut orphans = Vec::new();
    let ag_root = home_root.join(".gemini").join("antigravity");
    let sum_db = ag_root.join("conversation_summaries.db");
    let mut known_ids: HashSet<String> = HashSet::new();

    if sum_db.is_file() {
        if let Ok(ro) = Connection::open_with_flags(
            &sum_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
            let sql_full = "SELECT conversation_id, COALESCE(workspace_uris, ''), COALESCE(project_id, ''),
                                   COALESCE(title, ''), COALESCE(CAST(last_modified_time AS TEXT), ''),
                                   COALESCE(killed, 0)
                            FROM conversation_summaries";
            let sql_fb = "SELECT conversation_id, '', '', COALESCE(title, ''),
                                 COALESCE(CAST(last_modified_time AS TEXT), ''), COALESCE(killed, 0)
                          FROM conversation_summaries";
            let stmt_res = ro.prepare(sql_full).or_else(|_| ro.prepare(sql_fb));
            if let Ok(mut stmt) = stmt_res {
                if let Ok(rows) = stmt.query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                        r.get::<_, String>(4)?,
                        r.get::<_, i64>(5)?,
                    ))
                }) {
                    for (cid, ws, pid, title, lmt, killed) in rows.flatten() {
                        known_ids.insert(cid.clone());
                        let conv_db = ag_root.join("conversations").join(format!("{cid}.db"));
                        let ann = ag_root.join("annotations").join(format!("{cid}.pbtxt"));
                        let brain = ag_root.join("brain").join(&cid);
                        let bytes = path_disk_bytes(&conv_db)
                            .saturating_add(path_disk_bytes(&ann))
                            .saturating_add(path_disk_bytes(&brain));
                        let mut upd_ms = parse_flexible_timestamp_ms(&lmt);
                        if upd_ms == 0 && conv_db.is_file() {
                            upd_ms = file_mtime_ms(&conv_db);
                        }
                        let proj = if !ws.trim().is_empty() {
                            ws
                        } else if !pid.trim().is_empty() {
                            pid
                        } else {
                            "(global)".into()
                        };
                        entries.push(NativeSessionEntry {
                            session_id: cid,
                            project_key: proj,
                            title,
                            updated_at_ms: upd_ms,
                            is_archived: killed != 0,
                            bytes,
                            locator: conv_db.to_string_lossy().into_owned(),
                        });
                    }
                }
            }
        }
    }

    // Detect orphan `conversations/*.db`, `brain/*`, and `annotations/*.pbtxt` missing from summaries DB
    if sum_db.is_file() {
        let conv_dir = ag_root.join("conversations");
        if let Ok(rd) = fs::read_dir(&conv_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) == Some("db") {
                    if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                        if !known_ids.contains(stem) {
                            orphans.push((stem.to_string(), p.clone(), path_disk_bytes(&p)));
                        }
                    }
                }
            }
        }
        let brain_dir = ag_root.join("brain");
        if let Ok(rd) = fs::read_dir(&brain_dir) {
            for ent in rd.flatten() {
                let p = ent.path();
                if p.is_dir() {
                    if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                        if !known_ids.contains(name) {
                            orphans.push((name.to_string(), p.clone(), path_disk_bytes(&p)));
                        }
                    }
                }
            }
        }
    }

    (entries, orphans)
}

fn inventory_claude_code_sessions(home_root: &Path) -> Vec<NativeSessionEntry> {
    let mut entries = Vec::new();
    let proj_root = home_root.join(".claude").join("projects");
    let Ok(projects) = fs::read_dir(&proj_root) else {
        return entries;
    };
    for proj in projects.flatten() {
        let pdir = proj.path();
        if !pdir.is_dir() {
            continue;
        }
        let pkey = pdir
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or("(unknown)")
            .to_string();
        let Ok(files) = fs::read_dir(&pdir) else {
            continue;
        };
        for f in files.flatten() {
            let p = f.path();
            if p.extension().and_then(|e| e.to_str()) != Some("jsonl") || !p.is_file() {
                continue;
            }
            let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
                continue;
            };
            let sub = p.with_extension("");
            let bytes = path_disk_bytes(&p).saturating_add(if sub.is_dir() {
                path_disk_bytes(&sub)
            } else {
                0
            });
            entries.push(NativeSessionEntry {
                session_id: stem.to_string(),
                project_key: pkey.clone(),
                title: stem.to_string(),
                updated_at_ms: file_mtime_ms(&p),
                is_archived: false,
                bytes,
                locator: p.to_string_lossy().into_owned(),
            });
        }
    }
    entries
}

fn inventory_claude_desktop_sessions(
    home_root: &Path,
    known_claude_code_ids: &HashSet<String>,
    canonical_bound_claude_ids: &HashSet<String>,
) -> (Vec<NativeSessionEntry>, Vec<(String, PathBuf, u64)>) {
    let mut entries = Vec::new();
    let mut orphans = Vec::new();
    // Also collect any extra Claude Code session IDs under `CLAUDE_CONFIG_DIR/projects` when set
    let mut all_known_cc_ids: HashSet<String> = known_claude_code_ids.clone();
    if let Ok(cfg_dir) = std::env::var("CLAUDE_CONFIG_DIR") {
        let proj_dir = PathBuf::from(cfg_dir).join("projects");
        if let Ok(projects) = fs::read_dir(&proj_dir) {
            for proj in projects.flatten() {
                if let Ok(files) = fs::read_dir(proj.path()) {
                    for f in files.flatten() {
                        let p = f.path();
                        if p.extension().and_then(|e| e.to_str()) == Some("jsonl") && p.is_file() {
                            if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
                                all_known_cc_ids.insert(stem.to_string());
                            }
                        }
                    }
                }
            }
        }
    }
    let roots = [
        home_root
            .join("Library")
            .join("Application Support")
            .join("Claude")
            .join("claude-code-sessions"),
        home_root
            .join("Library")
            .join("Application Support")
            .join("Claude-3p")
            .join("claude-code-sessions"),
        home_root
            .join(".config")
            .join("Claude")
            .join("claude-code-sessions"),
        home_root
            .join(".config")
            .join("Claude-3p")
            .join("claude-code-sessions"),
        home_root
            .join("AppData")
            .join("Roaming")
            .join("Claude")
            .join("claude-code-sessions"),
        home_root
            .join("AppData")
            .join("Roaming")
            .join("Claude-3p")
            .join("claude-code-sessions"),
    ];
    for base in roots {
        if !base.is_dir() {
            continue;
        }
        let Ok(orgs) = fs::read_dir(&base) else {
            continue;
        };
        for org in orgs.flatten() {
            let Ok(users) = fs::read_dir(org.path()) else {
                continue;
            };
            for usr in users.flatten() {
                let Ok(files) = fs::read_dir(usr.path()) else {
                    continue;
                };
                for ent in files.flatten() {
                    let p = ent.path();
                    let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if !fname.starts_with("local_") || !fname.ends_with(".json") {
                        continue;
                    }
                    let bytes = path_disk_bytes(&p);
                    let Ok(raw) = fs::read_to_string(&p) else {
                        continue;
                    };
                    let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
                        continue;
                    };
                    let cli_sid = doc
                        .get("cliSessionId")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    let sid = if !cli_sid.is_empty() {
                        cli_sid.clone()
                    } else {
                        fname
                            .trim_start_matches("local_")
                            .trim_end_matches(".json")
                            .to_string()
                    };
                    let title = doc
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or(&sid)
                        .to_string();
                    let cwd = doc
                        .get("cwd")
                        .and_then(Value::as_str)
                        .unwrap_or("(default)")
                        .to_string();
                    let is_archived = doc
                        .get("isArchived")
                        .and_then(Value::as_bool)
                        .unwrap_or(false);
                    let upd_ms = doc
                        .get("lastActivityAt")
                        .and_then(Value::as_i64)
                        .filter(|&v| v > 0)
                        .unwrap_or_else(|| file_mtime_ms(&p));
                    // P0-5: NEVER default a missing `sessionMode` to `"code"` (761/919 real host
                    // Claude-3p sidecars omit `sessionMode`!). Only classify as an orphan when:
                    // 1) `sessionMode`/`mode` is EXPLICITLY `"code"`,
                    // 2) no local `<dir>/audit.jsonl` exists,
                    // 3) `completedTurns == 0` (never delete high-turn/valuable sidecars whose
                    //    transcript may reside in another `CLAUDE_CONFIG_DIR` or external archive),
                    // 4) `cliSessionId` is absent from ALL discovered Claude projects AND canonical bindings.
                    let explicit_session_mode = doc
                        .get("sessionMode")
                        .or_else(|| doc.get("mode"))
                        .and_then(Value::as_str);
                    let has_local_audit = p.with_extension("").join("audit.jsonl").is_file();
                    // P2-1: require `completedTurns` to be EXPLICITLY `0` (not missing!) before flagging orphan
                    let completed_turns = doc.get("completedTurns").and_then(Value::as_i64);
                    let is_explicit_empty_code = explicit_session_mode
                        .map(|m| m.eq_ignore_ascii_case("code"))
                        .unwrap_or(false)
                        && !has_local_audit
                        && completed_turns == Some(0);
                    if is_explicit_empty_code
                        && !cli_sid.is_empty()
                        && !all_known_cc_ids.is_empty()
                        && !all_known_cc_ids.contains(&cli_sid)
                        && !canonical_bound_claude_ids.contains(&cli_sid)
                    {
                        orphans.push((sid, p, bytes));
                    } else {
                        entries.push(NativeSessionEntry {
                            session_id: sid,
                            project_key: cwd,
                            title,
                            updated_at_ms: upd_ms,
                            is_archived,
                            bytes,
                            locator: p.to_string_lossy().into_owned(),
                        });
                    }
                }
            }
        }
    }
    (entries, orphans)
}

fn inventory_gemini_cli_sessions(home_root: &Path) -> Vec<NativeSessionEntry> {
    let mut entries = Vec::new();
    let tmp_root = home_root.join(".gemini").join("tmp");
    let Ok(projects) = fs::read_dir(&tmp_root) else {
        return entries;
    };
    for proj in projects.flatten() {
        let pkey = proj.file_name().to_str().unwrap_or("(default)").to_string();
        let chats = proj.path().join("chats");
        if !chats.is_dir() {
            continue;
        }
        let Ok(files) = fs::read_dir(&chats) else {
            continue;
        };
        for ent in files.flatten() {
            let p = ent.path();
            let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            if !fname.starts_with("session-")
                || (!fname.ends_with(".json") && !fname.ends_with(".jsonl"))
            {
                continue;
            }
            let bytes = path_disk_bytes(&p);
            let upd_ms = file_mtime_ms(&p);
            let mut sid = p
                .file_stem()
                .and_then(|s| s.to_str())
                .unwrap_or(fname)
                .to_string();
            if let Ok(raw) = fs::read_to_string(&p) {
                let parsed_opt = if fname.ends_with(".jsonl") {
                    raw.lines()
                        .map(str::trim)
                        .find(|l| !l.is_empty())
                        .and_then(|first| serde_json::from_str::<Value>(first).ok())
                } else {
                    serde_json::from_str::<Value>(&raw).ok()
                };
                if let Some(v) = parsed_opt {
                    if let Some(s) = v.get("sessionId").and_then(Value::as_str) {
                        if !s.trim().is_empty() {
                            sid = s.to_string();
                        }
                    }
                }
            }
            entries.push(NativeSessionEntry {
                session_id: sid.clone(),
                project_key: pkey.clone(),
                title: sid,
                updated_at_ms: upd_ms,
                is_archived: false,
                bytes,
                locator: p.to_string_lossy().into_owned(),
            });
        }
    }
    entries
}

fn vacuum_sqlite_file(db_path: &Path) -> bool {
    if !db_path.is_file() {
        return false;
    }
    let Ok(conn) = Connection::open(db_path) else {
        return false;
    };
    let _ = conn.busy_timeout(std::time::Duration::from_millis(2_000));
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    let ok = conn.execute_batch("VACUUM;").is_ok();
    let _ = conn.execute_batch("PRAGMA shrink_memory;");
    ok
}

#[allow(clippy::too_many_arguments)]
fn gc_one_harness(
    store: &mut EventStore,
    home_root: &Path,
    harness_id: &str,
    entries: Vec<NativeSessionEntry>,
    orphans: Vec<(String, PathBuf, u64)>,
    supports_native_archive: bool,
    protected_ids: &HashSet<String>,
    policy: &CrossHarnessGcPolicy,
    now_ms: i64,
    gui_probe: &dyn GuiProcessProbe,
) -> Result<HarnessGcSummary, StoreError> {
    let mut summary = HarnessGcSummary {
        harness_id: harness_id.to_string(),
        total_scanned: entries.len(),
        ..Default::default()
    };

    // Guard against mutating SQLite stores while their desktop GUI app is actively running!
    let gui_blocking = !policy.dry_run
        && matches!(harness_id, "codex" | "antigravity" | "claude-desktop")
        && gui_probe.is_gui_running(harness_id);

    let recent_grace_cutoff = now_ms.saturating_sub(DAY_MS);
    let cold_cutoff = now_ms.saturating_sub((policy.session_cold_max_age_days as i64) * DAY_MS);
    let arch_cutoff = now_ms.saturating_sub((policy.archived_max_age_days as i64) * DAY_MS);

    let mut active_by_proj: HashMap<String, Vec<NativeSessionEntry>> = HashMap::new();
    let mut archived_all: Vec<(NativeSessionEntry, &'static str)> = Vec::new();
    let mut to_archive: Vec<(NativeSessionEntry, &'static str)> = Vec::new();
    let mut to_delete: Vec<(NativeSessionEntry, &'static str)> = Vec::new();

    for e in entries {
        let is_protected =
            protected_ids.contains(&e.session_id) || e.updated_at_ms >= recent_grace_cutoff;
        if e.is_archived {
            if is_protected {
                summary.archived_kept += 1;
                summary.protected_active_t3_or_recent += 1;
            } else {
                archived_all.push((e, "already_archived"));
            }
        } else if is_protected {
            summary.active_kept += 1;
            summary.protected_active_t3_or_recent += 1;
        } else {
            active_by_proj
                .entry(e.project_key.clone())
                .or_default()
                .push(e);
        }
    }

    // 1. Evaluate active sessions per project (cold age > 120d OR per-project overflow > 100)
    for (_proj, mut list) in active_by_proj {
        list.sort_by_key(|b| std::cmp::Reverse(b.updated_at_ms));
        for (rank, e) in list.into_iter().enumerate() {
            let is_cold = e.updated_at_ms > 0 && e.updated_at_ms < cold_cutoff;
            let is_overflow =
                policy.max_sessions_per_project > 0 && rank >= policy.max_sessions_per_project;
            if !is_cold && !is_overflow {
                summary.active_kept += 1;
                continue;
            }
            let reason = if is_cold && is_overflow {
                "cold_and_project_overflow"
            } else if is_cold {
                "cold_session_age"
            } else {
                "project_session_overflow"
            };
            if policy.cold_session_action == ColdSessionAction::Archive && supports_native_archive {
                // Tentatively archive; will still obey `max_archived_sessions_per_harness` below!
                archived_all.push((e, reason));
            } else {
                to_delete.push((e, reason));
            }
        }
    }

    // 2. Enforce archive cap (`max_archived_sessions_per_harness`) & archive TTL (`archived_max_age_days`)
    archived_all.sort_by_key(|b| std::cmp::Reverse(b.0.updated_at_ms));
    let mut kept_arch_slots = summary.archived_kept;
    for (e, origin_reason) in archived_all {
        let too_old = e.updated_at_ms > 0 && e.updated_at_ms < arch_cutoff;
        let over_cap = kept_arch_slots >= policy.max_archived_sessions_per_harness;
        if too_old || over_cap {
            let del_reason = if origin_reason == "already_archived" {
                if too_old && over_cap {
                    "archived_age_and_cap"
                } else if too_old {
                    "archived_max_age"
                } else {
                    "archived_cap_exceeded"
                }
            } else {
                "cold_overflow_exceeds_archive_cap"
            };
            to_delete.push((e, del_reason));
        } else {
            kept_arch_slots += 1;
            if origin_reason != "already_archived" {
                to_archive.push((e, origin_reason));
            } else {
                summary.archived_kept += 1;
            }
        }
    }

    if gui_blocking && (!to_archive.is_empty() || !to_delete.is_empty() || !orphans.is_empty()) {
        summary.skipped_reason = Some(format!(
            "{harness_id} GUI is currently running; quit it before running live GC (or use --dry-run)"
        ));
        return Ok(summary);
    }

    // 3. Apply Archive actions
    for (e, reason) in to_archive {
        let age_days = if e.updated_at_ms > 0 && now_ms > e.updated_at_ms {
            ((now_ms - e.updated_at_ms) / DAY_MS) as u64
        } else {
            0
        };
        let out = apply_native_session_lifecycle(
            store,
            home_root,
            harness_id,
            &e.session_id,
            &e.locator,
            NativeLifecycleAction::Archive,
            policy.dry_run,
            now_ms,
        )?;
        if out.modified || policy.dry_run {
            summary.sessions_archived += 1;
            summary.archived_kept += 1;
            if summary.sample_items.len() < 15 {
                summary.sample_items.push(GcItemRecord {
                    harness_id: harness_id.to_string(),
                    session_id: e.session_id,
                    project_key: e.project_key,
                    title: e.title,
                    action: "archive".into(),
                    reason: reason.into(),
                    age_days,
                    bytes: 0,
                });
            }
        }
    }

    // 4. Apply Hard-Delete actions
    for (e, reason) in to_delete {
        let age_days = if e.updated_at_ms > 0 && now_ms > e.updated_at_ms {
            ((now_ms - e.updated_at_ms) / DAY_MS) as u64
        } else {
            0
        };
        let out = apply_native_session_lifecycle(
            store,
            home_root,
            harness_id,
            &e.session_id,
            &e.locator,
            NativeLifecycleAction::Delete,
            policy.dry_run,
            now_ms,
        )?;
        let reclaimed = if out.bytes_reclaimed > 0 {
            out.bytes_reclaimed
        } else {
            e.bytes
        };
        if out.modified || policy.dry_run {
            summary.sessions_deleted += 1;
            summary.bytes_reclaimed = summary.bytes_reclaimed.saturating_add(reclaimed);
            if summary.sample_items.len() < 20 {
                summary.sample_items.push(GcItemRecord {
                    harness_id: harness_id.to_string(),
                    session_id: e.session_id,
                    project_key: e.project_key,
                    title: e.title,
                    action: "delete".into(),
                    reason: reason.into(),
                    age_days,
                    bytes: reclaimed,
                });
            }
        }
    }

    // 5. Sweep orphan disk artifacts older than 24h
    for (oid, path, sz) in orphans {
        if protected_ids.contains(&oid) || file_mtime_ms(&path) >= recent_grace_cutoff {
            continue;
        }
        if !policy.dry_run {
            if path.is_dir() {
                let _ = fs::remove_dir_all(&path);
            } else if path.is_file() {
                store.maybe_record_auto_backup(&path, now_ms);
                let _ = fs::remove_file(&path);
            }
        }
        summary.orphans_deleted += 1;
        summary.bytes_reclaimed = summary.bytes_reclaimed.saturating_add(sz);
        if summary.sample_items.len() < 25 {
            summary.sample_items.push(GcItemRecord {
                harness_id: harness_id.to_string(),
                session_id: oid,
                project_key: "(orphan)".into(),
                title: path
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("")
                    .to_string(),
                action: "delete_orphan".into(),
                reason: "unreferenced_disk_artifact".into(),
                age_days: ((now_ms.saturating_sub(file_mtime_ms(&path))) / DAY_MS).max(0) as u64,
                bytes: sz,
            });
        }
    }

    // 6. SQLite VACUUM to reclaim freed pages & memory
    if !policy.dry_run && policy.vacuum_sqlite_stores && summary.sessions_deleted > 0 {
        match harness_id {
            "codex" => {
                let v1 = vacuum_sqlite_file(&home_root.join(".codex/state_5.sqlite"));
                let v2 = vacuum_sqlite_file(&home_root.join(".codex/thread_history_1.sqlite"));
                summary.vacuumed = v1 || v2;
            }
            "antigravity" => {
                summary.vacuumed = vacuum_sqlite_file(
                    &home_root.join(".gemini/antigravity/conversation_summaries.db"),
                );
            }
            _ => {}
        }
    }

    Ok(summary)
}

/// Cross-Harness Resource GC (Skills, MCPs, Plugins, Orphan Projects/Sections) with Magpie Guard.
fn run_cross_harness_resource_gc(
    store: &mut EventStore,
    home_root: &Path,
    policy: &CrossHarnessGcPolicy,
    now_ms: i64,
) -> Result<ResourceGcSummary, StoreError> {
    let ext_mgr = detect_external_resource_manager(home_root);
    let magpie_protected = policy.respect_external_resource_manager && ext_mgr.is_some();
    let mut res = ResourceGcSummary {
        external_manager_detected: ext_mgr.clone(),
        external_manager_protected: magpie_protected,
        ..Default::default()
    };

    // 1. Scan ALL harness skill directories for dangling/broken symlinks (safe to clean even under Magpie!)
    let mut skill_dirs: Vec<(String, PathBuf)> = Vec::new();
    for h in [
        "claude-code",
        "codex",
        "gemini-cli",
        "antigravity",
        "opencode",
        "cursor",
        "zed",
        "kiro",
        "workbuddy",
    ] {
        if let Some((user_rel, _proj_rel)) = harness_skill_rel_paths(h) {
            let full = home_root.join(user_rel);
            if full.is_dir() && !skill_dirs.iter().any(|(_, p)| p == &full) {
                skill_dirs.push((h.to_string(), full));
            }
        }
    }
    let agents_skills = home_root.join(".agents").join("skills");
    if agents_skills.is_dir() && !skill_dirs.iter().any(|(_, p)| p == &agents_skills) {
        skill_dirs.push(("agents".to_string(), agents_skills));
    }

    for (hid, sdir) in &skill_dirs {
        let Ok(rd) = fs::read_dir(sdir) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() && !p.exists() {
                if !policy.dry_run {
                    let _ = fs::remove_file(&p);
                }
                res.dangling_symlinks_removed += 1;
                res.removed_items
                    .push(format!("dangling_skill_symlink:{hid}:{}", p.display()));
            }
        }
    }

    // 2. Clean stale Skills in Nexus `skills_registry` whose canonical dir vanished (standalone mode)
    if !magpie_protected {
        let dead_skills: Vec<(String, String, String)> = {
            let mut stmt = store.conn.prepare(
                "SELECT skill_name, scope, project_id, canonical_dir FROM skills_registry",
            )?;
            let out: Vec<(String, String, String)> = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                        r.get::<_, String>(3)?,
                    ))
                })?
                .filter_map(Result::ok)
                .filter(|(_, _, _, cdir)| !cdir.is_empty() && !Path::new(cdir).exists())
                .map(|(n, s, p, _)| (n, s, p))
                .collect();
            out
        };
        for (sname, scope, pid) in dead_skills {
            if !policy.dry_run {
                let _ = store.remove_skill_and_propagate(&sname, &scope, &pid);
            }
            res.stale_skills_removed += 1;
            res.removed_items
                .push(format!("stale_skill:{scope}:{sname}"));
        }
    }

    // 3. Audit & clean dead/broken MCP server configs across harnesses (with strict Magpie protection!)
    let json_mcp_configs = [
        ("claude-code", home_root.join(".claude.json")),
        ("gemini-cli", home_root.join(".gemini/settings.json")),
        (
            "antigravity",
            home_root.join(".gemini/antigravity/mcp_config.json"),
        ),
        (
            "claude-desktop",
            home_root.join("Library/Application Support/Claude/claude_desktop_config.json"),
        ),
    ];
    for (hid, cfg_path) in json_mcp_configs {
        if !cfg_path.is_file() {
            continue;
        }
        let Ok(raw) = fs::read_to_string(&cfg_path) else {
            continue;
        };
        let Ok(mut doc) = serde_json::from_str::<Value>(&raw) else {
            continue;
        };
        let Some(servers) = doc.get_mut("mcpServers").and_then(Value::as_object_mut) else {
            continue;
        };
        let mut dead_names: Vec<(String, String, bool)> = Vec::new();
        for (name, cfg) in servers.iter() {
            let url = cfg.get("url").and_then(Value::as_str).unwrap_or("");
            let is_magpie_hub = url.contains("/mcp/magpie/hub/") || name == "magpie";
            if let Some(cmd) = cfg.get("command").and_then(Value::as_str) {
                let cmd_trim = cmd.trim();
                // Absolute path to a local binary that no longer exists on disk -> dead MCP!
                if (Path::new(cmd_trim).is_absolute() || cmd_trim.starts_with('/'))
                    && !Path::new(cmd_trim).exists()
                {
                    dead_names.push((
                        name.clone(),
                        format!("missing_command_binary:{cmd_trim}"),
                        is_magpie_hub,
                    ));
                }
            }
        }
        let mut changed = false;
        for (name, reason, is_magpie) in dead_names {
            if magpie_protected || is_magpie {
                res.externally_managed_advisory.push(ResourceAdvisory {
                    kind: "mcp".into(),
                    harness_id: hid.into(),
                    name,
                    path: cfg_path.to_string_lossy().into_owned(),
                    reason,
                    managed_by: ext_mgr.clone().unwrap_or_else(|| "magpie".into()),
                });
            } else {
                servers.remove(&name);
                changed = true;
                res.stale_mcps_removed += 1;
                res.removed_items.push(format!("dead_mcp:{hid}:{name}"));
            }
        }
        if changed && !policy.dry_run {
            store.maybe_record_auto_backup(&cfg_path, now_ms);
            if let Ok(pretty) = serde_json::to_string_pretty(&doc) {
                let _ = atomic_write_private(&cfg_path, pretty.as_bytes());
            }
        }
    }

    // Check Codex `~/.codex/config.toml` Nexus-managed block (`# BEGIN NEXUS_MEMORY_MCP`)
    let codex_toml = home_root.join(".codex/config.toml");
    if codex_toml.is_file() {
        if let Ok(raw) = fs::read_to_string(&codex_toml) {
            if raw.contains("# BEGIN NEXUS_MEMORY_MCP") {
                let registered_mcps: i64 = store
                    .conn
                    .query_row("SELECT COUNT(*) FROM mcp_registry", [], |r| r.get(0))
                    .unwrap_or(0);
                // If Magpie owns MCPs (`mcp_registry` is empty) and an orphaned Nexus block remains, strip ONLY the Nexus block!
                if registered_mcps == 0 {
                    if let (Some(start), Some(end_idx)) = (
                        raw.find("# BEGIN NEXUS_MEMORY_MCP"),
                        raw.find("# END NEXUS_MEMORY_MCP"),
                    ) {
                        let end = raw[end_idx..]
                            .find('\n')
                            .map(|o| end_idx + o + 1)
                            .unwrap_or(raw.len());
                        if !policy.dry_run {
                            store.maybe_record_auto_backup(&codex_toml, now_ms);
                            let mut cleaned = String::with_capacity(raw.len());
                            cleaned.push_str(&raw[..start]);
                            cleaned.push_str(&raw[end..]);
                            let _ = atomic_write_private(&codex_toml, cleaned.as_bytes());
                        }
                        res.stale_mcps_removed += 1;
                        res.removed_items
                            .push("stale_nexus_mcp_block:codex:config.toml".into());
                    }
                }
            }
        }
    }

    // 4. Clean stale/missing Plugins from Nexus `plugins_registry` (disabled/unapproved + missing path in metadata_json)
    //    Strictly respects `magpie_protected` (advisory-only when external manager owns plugins).
    let dead_plugins: Vec<(String, String)> = {
        let mut stmt = store.conn.prepare(
            "SELECT plugin_id, COALESCE(metadata_json, '{}') FROM plugins_registry WHERE enabled = 0",
        )?;
        let out: Vec<(String, String)> = stmt
            .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
            .filter_map(Result::ok)
            .filter_map(|(pid, mjson)| {
                let v = serde_json::from_str::<Value>(&mjson).ok()?;
                let sp = v
                    .get("source_path")
                    .or_else(|| v.get("manifest_path"))
                    .or_else(|| v.get("install_path"))
                    .or_else(|| v.get("plugin_dir"))
                    .and_then(Value::as_str)?
                    .trim()
                    .to_string();
                if !sp.is_empty() && !Path::new(&sp).exists() {
                    Some((pid, sp))
                } else {
                    None
                }
            })
            .collect();
        out
    };
    for (pid, sp) in dead_plugins {
        if magpie_protected {
            res.externally_managed_advisory.push(ResourceAdvisory {
                kind: "plugin".into(),
                harness_id: "nexus-canonical".into(),
                name: pid,
                path: sp,
                reason: "missing_plugin_path".into(),
                managed_by: ext_mgr.clone().unwrap_or_else(|| "magpie".into()),
            });
            continue;
        }
        if !policy.dry_run {
            store
                .conn
                .execute("DELETE FROM plugins_registry WHERE plugin_id = ?1", [&pid])?;
        }
        res.stale_plugins_removed += 1;
        res.removed_items.push(format!("stale_plugin:{pid}:{sp}"));
    }

    // 5. Orphaned canonical projects & sections
    if policy.dry_run {
        let op: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM projects WHERE NOT EXISTS (SELECT 1 FROM sessions s WHERE s.project_id = projects.project_id)",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        let os: i64 = store
            .conn
            .query_row(
                "SELECT COUNT(*) FROM section_groups WHERE NOT EXISTS (SELECT 1 FROM section_memberships m INNER JOIN sessions s ON s.session_id = m.session_id WHERE m.section_id = section_groups.section_id)",
                [],
                |r| r.get(0),
            )
            .unwrap_or(0);
        res.orphan_projects_removed = op.max(0) as usize;
        res.orphan_sections_removed = os.max(0) as usize;
    } else if let Ok((op, os)) = store.prune_orphaned_projects_and_sections() {
        res.orphan_projects_removed = op;
        res.orphan_sections_removed = os;
    }

    Ok(res)
}

/// Execute full Cross-Harness GC across ALL supported AI Harnesses + Nexus Memory canonical store!
pub fn run_cross_harness_gc(
    store: &mut EventStore,
    home_root: &Path,
    policy: &CrossHarnessGcPolicy,
    now_ms: i64,
) -> Result<CrossHarnessGcReport, StoreError> {
    run_cross_harness_gc_with_probe(store, home_root, policy, now_ms, &OsGuiProcessProbe)
}

pub fn run_cross_harness_gc_with_probe(
    store: &mut EventStore,
    home_root: &Path,
    policy: &CrossHarnessGcPolicy,
    now_ms: i64,
    gui_probe: &dyn GuiProcessProbe,
) -> Result<CrossHarnessGcReport, StoreError> {
    let mut report = CrossHarnessGcReport {
        dry_run: policy.dry_run,
        policy: policy.clone(),
        external_resource_manager: detect_external_resource_manager(home_root),
        ..Default::default()
    };

    // 1. Inventory all native sessions across the 5 core harnesses first
    let (codex_entries, codex_orphans) = inventory_codex_sessions(home_root);
    let (ag_entries, ag_orphans) = inventory_antigravity_sessions(home_root);
    let cc_entries = inventory_claude_code_sessions(home_root);
    let cc_ids: HashSet<String> = cc_entries.iter().map(|e| e.session_id.clone()).collect();
    let mut canonical_bound_claude_ids: HashSet<String> = HashSet::new();
    if let Ok(mut stmt) = store.conn.prepare(
        "SELECT native_session_id FROM harness_session_bindings
         WHERE harness_id IN ('claude-code', 'claude-desktop', 'claude-desktop-3p-code')",
    ) {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for nid in rows.flatten() {
                canonical_bound_claude_ids.insert(nid);
            }
        }
    }
    let (cd_entries, cd_orphans) =
        inventory_claude_desktop_sessions(home_root, &cc_ids, &canonical_bound_claude_ids);
    let gemini_entries = inventory_gemini_cli_sessions(home_root);

    // 2. Build read-only T3 lineage + protected active session set (NEVER pruned!)
    let mut existing_standalone_ids: HashSet<String> = HashSet::new();
    for e in codex_entries
        .iter()
        .chain(ag_entries.iter())
        .chain(cc_entries.iter())
        .chain(cd_entries.iter())
        .chain(gemini_entries.iter())
    {
        existing_standalone_ids.insert(e.session_id.clone());
    }
    let lineage = load_t3_session_lineage(home_root, &existing_standalone_ids);

    let mut protected_ids: HashSet<String> = HashSet::new();
    for id in &existing_standalone_ids {
        if lineage.is_protected_active_session(id) {
            protected_ids.insert(id.clone());
        }
    }
    // Protect all active session_locks holders
    if let Ok(mut stmt) = store.conn.prepare("SELECT session_id FROM session_locks") {
        if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
            for sid in rows.flatten() {
                protected_ids.insert(sid);
            }
        }
    }
    // Protect ALL sessions explicitly placed in a canonical section (plus their native bindings)
    if let Ok(mut stmt) = store.conn.prepare(
        "SELECT m.session_id, COALESCE(b.native_session_id, '')
         FROM section_memberships m
         LEFT JOIN harness_session_bindings b ON b.session_id = m.session_id",
    ) {
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            for (sid, nid) in rows.flatten() {
                protected_ids.insert(sid);
                if !nid.is_empty() {
                    protected_ids.insert(nid);
                }
            }
        }
    }
    // Protect Codex pinned threads and threads in any section (`state_5.sqlite`)
    let cx_state5 = home_root.join(".codex").join("state_5.sqlite");
    if cx_state5.is_file() {
        if let Ok(ro) = Connection::open_with_flags(
            &cx_state5,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
            let sql_pinned_sec = "SELECT id FROM threads
                 WHERE COALESCE(is_pinned, 0) != 0 OR COALESCE(thread_section_id, '') != ''";
            let sql_sec_only = "SELECT id FROM threads WHERE COALESCE(thread_section_id, '') != ''";
            if let Ok(mut stmt) = ro
                .prepare(sql_pinned_sec)
                .or_else(|_| ro.prepare(sql_sec_only))
            {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for tid in rows.flatten() {
                        protected_ids.insert(tid);
                    }
                }
            }
        }
    }
    // P1-1: Protect real ChatGPT.app / Codex pinned threads & sidebar section members stored in
    // `.codex-global-state.sqlite` (`unified-sidebar-pinned-order-v1`, `app-server-pinned-thread-order-v1`,
    // `sidebar-custom-sections-v3`), where real host pinned threads live even when `state_5.is_pinned = 0`!
    let cx_global_state = home_root.join(".codex").join(".codex-global-state.sqlite");
    if cx_global_state.is_file() {
        if let Ok(ro) = Connection::open_with_flags(
            &cx_global_state,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
            let extract_codex_thread_key = |raw_key: &str, out: &mut HashSet<String>| {
                let trimmed = raw_key.trim();
                if let Some(tid) = trimmed.strip_prefix("codex:thread:local:") {
                    if !tid.is_empty() {
                        out.insert(tid.to_string());
                    }
                } else if crate::adapters::is_valid_uuid(trimmed) {
                    out.insert(trimmed.to_string());
                }
            };
            if let Ok(mut stmt) = ro.prepare(
                "SELECT key, value FROM settings
                 WHERE key IN ('unified-sidebar-pinned-order-v1', 'app-server-pinned-thread-order-v1', 'sidebar-custom-sections-v3')",
            ) {
                if let Ok(rows) =
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                {
                    for (k, raw_v) in rows.flatten() {
                        let Ok(val) = serde_json::from_str::<Value>(&raw_v) else {
                            continue;
                        };
                        if k == "sidebar-custom-sections-v3" {
                            if let Some(accts) = val.as_object() {
                                for acct_val in accts.values() {
                                    if let Some(secs) =
                                        acct_val.get("sections").and_then(Value::as_array)
                                    {
                                        for sec in secs {
                                            if let Some(keys) =
                                                sec.get("itemKeys").and_then(Value::as_array)
                                            {
                                                for item in keys.iter().filter_map(Value::as_str) {
                                                    extract_codex_thread_key(
                                                        item,
                                                        &mut protected_ids,
                                                    );
                                                }
                                            }
                                        }
                                    }
                                }
                            }
                        } else if let Some(arr) = val.as_array() {
                            for item in arr.iter().filter_map(Value::as_str) {
                                extract_codex_thread_key(item, &mut protected_ids);
                            }
                        } else if let Some(obj) = val.as_object() {
                            for v in obj.values() {
                                if let Some(arr) = v.as_array() {
                                    for item in arr.iter().filter_map(Value::as_str) {
                                        extract_codex_thread_key(item, &mut protected_ids);
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }
    // Protect Antigravity pinned / starred / grouped conversations (`annotations/*.pbtxt`,
    // `~/.gemini/config/config.json::conversationGroups.groups`, and `conversation_summaries.db::group_id`) (`P1-7`)
    let gemini_home = home_root.join(".gemini");
    for (_gid, (_gname, members)) in
        crate::antigravity_native::read_antigravity_conversation_groups(&gemini_home)
    {
        for cid in members {
            protected_ids.insert(cid);
        }
    }
    let ag_sum_db = gemini_home
        .join("antigravity")
        .join("conversation_summaries.db");
    if ag_sum_db.is_file() {
        if let Ok(ro) = Connection::open_with_flags(
            &ag_sum_db,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        ) {
            let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
            if let Ok(mut stmt) = ro.prepare(
                "SELECT conversation_id FROM conversation_summaries WHERE COALESCE(group_id, '') != ''",
            ) {
                if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(0)) {
                    for cid in rows.flatten() {
                        protected_ids.insert(cid);
                    }
                }
            }
        }
    }
    let ag_ann_dir = gemini_home.join("antigravity").join("annotations");
    if ag_ann_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&ag_ann_dir) {
            for ent in entries.flatten() {
                let p = ent.path();
                if p.extension().and_then(|e| e.to_str()) != Some("pbtxt") {
                    continue;
                }
                let Some(cid) = p.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                if let Some(ann) = crate::antigravity_native::parse_antigravity_annotation_pbtxt(&p)
                {
                    if ann.pinned
                        || ann.starred
                        || ann
                            .conversation_group_id
                            .as_deref()
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false)
                        || ann
                            .group_id
                            .as_deref()
                            .map(|s| !s.trim().is_empty())
                            .unwrap_or(false)
                    {
                        protected_ids.insert(cid.to_string());
                    }
                }
            }
        }
    }

    // P1-7: Map ALL protected native session IDs back to their canonical `session_id` so
    // `clean_t3_ephemeral_leaks` NEVER detaches or purges a canonical session whose native binding is protected!
    if let Ok(mut stmt) = store
        .conn
        .prepare("SELECT session_id, native_session_id FROM harness_session_bindings")
    {
        if let Ok(rows) =
            stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        {
            let mut extra_canon = Vec::new();
            for (csid, nid) in rows.flatten() {
                if protected_ids.contains(&nid) {
                    extra_canon.push(csid);
                }
            }
            for csid in extra_canon {
                protected_ids.insert(csid);
            }
        }
    }

    // 3. Step A — Clean leaked T3 settled / archived / deleted / subagent / scheduled-ephemeral sessions
    if policy.clean_t3_ephemeral_leaks {
        let all_bindings = store.list_bindings()?;
        let mut by_session: HashMap<String, Vec<crate::adapters::HarnessBinding>> = HashMap::new();
        for b in all_bindings {
            by_session.entry(b.session_id.clone()).or_default().push(b);
        }
        let mut sids: Vec<String> = by_session.keys().cloned().collect();
        sids.sort();
        for canon_sid in sids {
            if protected_ids.contains(&canon_sid) {
                continue;
            }
            let Some(bindings) = by_session.get(&canon_sid) else {
                continue;
            };
            // P1-7: skip entire session if ANY bound native session is pinned/sectioned/protected
            // OR if ANY target desktop GUI is currently running (never detach/mark `settled_excluded`
            // just because a GUI app is open!).
            if bindings
                .iter()
                .any(|b| protected_ids.contains(&b.native_session_id))
            {
                continue;
            }
            let any_gui_active = bindings.iter().any(|b| {
                if matches!(
                    b.harness_id.as_str(),
                    "antigravity-acp" | "t3code" | "t3-code"
                ) {
                    return false;
                }
                let raw_loc = b
                    .native_locator
                    .split('#')
                    .next()
                    .unwrap_or(&b.native_locator);
                gui_probe.is_gui_running_for_target(&b.harness_id, Path::new(raw_loc))
            });
            if any_gui_active {
                continue;
            }
            let Some(reason) =
                find_excluded_t3_reason_for_canonical(&canon_sid, bindings, &lineage)
            else {
                continue;
            };
            let title = store
                .session_title(&canon_sid)?
                .unwrap_or_else(|| canon_sid.clone());
            let mut any_preexisting = false;
            let mut reclaimed = 0u64;
            for b in bindings {
                if matches!(
                    b.harness_id.as_str(),
                    "antigravity-acp" | "t3code" | "t3-code"
                ) {
                    continue;
                }
                let is_nexus_projected_mirror =
                    b.projected_sequence > 0 && b.sync_mode != "read_only_source";
                let had_native = has_preexisting_native_history(
                    store,
                    &b.harness_id,
                    &b.native_session_id,
                    &b.native_locator,
                );
                if had_native || !is_nexus_projected_mirror {
                    any_preexisting = true;
                } else if let Ok(out) = apply_native_session_lifecycle(
                    store,
                    home_root,
                    &b.harness_id,
                    &b.native_session_id,
                    &b.native_locator,
                    NativeLifecycleAction::Delete,
                    policy.dry_run,
                    now_ms,
                ) {
                    reclaimed = reclaimed.saturating_add(out.bytes_reclaimed);
                }
            }
            if !policy.dry_run {
                if any_preexisting {
                    for b in bindings {
                        let ckey = format!("{}::{}", b.harness_id, b.native_locator);
                        let _ = store
                            .conn
                            .execute("DELETE FROM watcher_cursors WHERE locator = ?1", [&ckey]);
                    }
                    let _ = store.conn.execute(
                        "DELETE FROM harness_session_bindings WHERE session_id = ?1",
                        [&canon_sid],
                    );
                    let _ = store.set_session_status(&canon_sid, "settled_excluded", now_ms);
                } else {
                    let _ = store.purge_canonical_session(&canon_sid);
                }
            }
            report.t3_ephemeral_leaks_cleaned.push(GcItemRecord {
                harness_id: "nexus-canonical".into(),
                session_id: canon_sid,
                project_key: "t3code".into(),
                title,
                action: if any_preexisting {
                    "detach_preserve_native".into()
                } else {
                    "purge_ephemeral_mirror".into()
                },
                reason: format!("t3_{reason}"),
                age_days: 0,
                bytes: reclaimed,
            });
            report.total_bytes_reclaimed = report.total_bytes_reclaimed.saturating_add(reclaimed);
        }
    }

    // 4. Step B — Cross-Harness Session & Archive GC across all 5 native harnesses
    type HarnessInventory<'a> = (
        &'a str,
        Vec<NativeSessionEntry>,
        Vec<(String, PathBuf, u64)>,
        bool,
    );
    let harness_runs: Vec<HarnessInventory<'_>> = vec![
        ("codex", codex_entries, codex_orphans, true),
        ("antigravity", ag_entries, ag_orphans, true),
        ("claude-code", cc_entries, Vec::new(), false),
        ("claude-desktop", cd_entries, cd_orphans, true),
        ("gemini-cli", gemini_entries, Vec::new(), false),
    ];
    for (hid, ents, orphs, supports_arch) in harness_runs {
        let sum = gc_one_harness(
            store,
            home_root,
            hid,
            ents,
            orphs,
            supports_arch,
            &protected_ids,
            policy,
            now_ms,
            gui_probe,
        )?;
        report.total_sessions_scanned += sum.total_scanned;
        report.total_sessions_archived += sum.sessions_archived;
        report.total_sessions_deleted += sum.sessions_deleted;
        report.total_orphans_deleted += sum.orphans_deleted;
        report.total_bytes_reclaimed = report
            .total_bytes_reclaimed
            .saturating_add(sum.bytes_reclaimed);
        report.harnesses.push(sum);
    }

    // 5. Step C — Cross-Harness Resource GC (Skills / MCPs / Plugins / Orphan Projects)
    if policy.gc_resources {
        report.resources = run_cross_harness_resource_gc(store, home_root, policy, now_ms)?;
        report.total_bytes_reclaimed = report
            .total_bytes_reclaimed
            .saturating_add(report.resources.bytes_reclaimed);
    }

    // 6. Step D — Nexus Memory System Internal Maintenance GC & Canonical VACUUM
    if !policy.dry_run {
        let nms_dir = home_root.join(".nexus-memory-system");
        let legacy_dir = home_root.join(".nexus-memory");
        let mut tmp_refs: Vec<&Path> = Vec::new();
        if nms_dir.is_dir() {
            tmp_refs.push(nms_dir.as_path());
        }
        if legacy_dir.is_dir() {
            tmp_refs.push(legacy_dir.as_path());
        }
        report.maintenance = store.run_maintenance_gc(&GcPolicy::default(), &tmp_refs, now_ms)?;
        report.total_bytes_reclaimed = report
            .total_bytes_reclaimed
            .saturating_add(report.maintenance.backup_bytes_reclaimed)
            .saturating_add(report.maintenance.cas_bytes_reclaimed);
        if policy.vacuum_sqlite_stores && !report.t3_ephemeral_leaks_cleaned.is_empty() {
            let _ = store.conn.execute_batch("VACUUM; PRAGMA shrink_memory;");
        }
    }

    Ok(report)
}
