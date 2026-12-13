//! Background Auto-Tail, Resource-Plane Live Sync, & Unhooked Conflict-Quarantine Loop (`nexusd`).
//!
//! Guarantees:
//! 1. **`O(1)` Idle Overhead**: Uses `(mtime_ms, size_bytes)` cursors in `watcher_cursors` so
//!    unchanged bound transcripts, SQLite stores, Skills directories, and MCP configs require zero file reads.
//! 2. **Echo-Loop Immunity**: Checks `sync_echo_guards` before ingesting or quarantining so
//!    Nexus's own projections to sibling Harnesses never trigger false reloads or conflicts.
//! 3. **Foreign-Lock Conflict Quarantine**: If an unhooked GUI/CLI mutates a bound session file
//!    while a DIFFERENT Harness holds an active exclusive `SessionLease` on that `session_id`,
//!    the watcher refuses to merge onto the canonical event chain and isolates the redacted
//!    divergent delta into `quarantined_conflicts`!
//! 4. **Automatic Skill & MCP Live Propagation**: Watches registered `resource_watch_roots`
//!    (user & project scopes); when a Skill or MCP is added/edited in Harness A (e.g. Claude Code),
//!    automatically redacts credentials to `${ENV_VAR}`, updates canonical registries, and projects
//!    to sibling Harnesses (e.g. Codex `.codex/skills` & `.codex/config.toml`) in real time!

use crate::adapters::{sha256_hex, streaming_file_sha256, HarnessBinding};
use crate::adapters_tier1::{resolve_3p_local_agent_paths, resolve_antigravity_paths};
use crate::coordinator::{reap_and_promote_in_tx, ProcessLivenessProbe};
use crate::mesh_sync::infer_extra_home_from_locator;
use crate::resources::{
    harness_mcp_config_rel_paths, harness_rules_rel_paths, harness_skill_rel_paths, redact_text,
    t3_embedded_antigravity_profile_dirs,
};
use crate::store::{EventStore, StoreError};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WatchTickReport {
    pub checked_bindings: usize,
    pub unchanged_skipped: usize,
    pub echo_skipped: usize,
    pub sessions_ingested: usize,
    pub events_appended: usize,
    pub siblings_projected: usize,
    pub conflicts_quarantined: usize,
    pub resource_roots_checked: usize,
    pub resource_skills_synced: usize,
    pub resource_mcp_synced: usize,
    #[serde(default)]
    pub resource_rules_synced: usize,
    #[serde(default)]
    pub mesh_sessions_discovered: usize,
    #[serde(default)]
    pub mesh_siblings_projected: usize,
    #[serde(default)]
    pub siblings_deferred: usize,
    #[serde(default)]
    pub deferred_flushed: usize,
    #[serde(default)]
    pub sessions_converged: usize,
    #[serde(default)]
    pub binding_errors: usize,
    #[serde(default)]
    pub projection_errors: usize,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub binding_error_samples: Vec<(String, String)>,
}

pub(crate) fn prime_binding_cursor_pub(
    store: &mut EventStore,
    binding: &HarnessBinding,
    now_ms: i64,
) {
    if let Some((_, m, s)) = stat_binding_locator(binding) {
        let key = format!("{}::{}", binding.harness_id, binding.native_locator);
        let _ = store.save_watcher_cursor(&key, "session", m, s, now_ms);
    }
}

fn file_mtime_and_size(path: &Path) -> Option<(i64, i64)> {
    let meta = fs::metadata(path).ok()?;
    let mtime_ms = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
        .unwrap_or(0);
    let size = meta.len().min(i64::MAX as u64) as i64;
    Some((mtime_ms, size))
}

fn dir_stat_signature(dir: &Path) -> (i64, i64) {
    if !dir.is_dir() {
        return (0, 0);
    }
    let mut max_mtime = 0i64;
    let mut total_size = 0i64;
    let mut stack = vec![dir.to_path_buf()];
    while let Some(cur) = stack.pop() {
        let Ok(rd) = fs::read_dir(&cur) else {
            continue;
        };
        for ent in rd.flatten() {
            let p = ent.path();
            let Ok(meta) = fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.file_type().is_symlink() {
                continue;
            }
            if meta.is_dir() {
                stack.push(p);
            } else if meta.is_file() {
                let m = meta
                    .modified()
                    .ok()
                    .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                    .map(|d| d.as_millis().min(i64::MAX as u128) as i64)
                    .unwrap_or(0);
                max_mtime = max_mtime.max(m);
                total_size = total_size
                    .saturating_add(meta.len().min(i64::MAX as u64) as i64)
                    .saturating_add(1);
            }
        }
    }
    (max_mtime, total_size)
}

/// Resolve sibling Antigravity 2.x `conversations/<uuid>.db` for a legacy `brain/<uuid>/.../transcript.jsonl`
/// binding when the `.db` exists on disk so Antigravity 2.x writes are tailed bidirectionally!
fn antigravity_upgrade_conv_db(binding: &HarnessBinding) -> Option<PathBuf> {
    if !matches!(
        binding.harness_id.as_str(),
        "antigravity" | "antigravity-acp"
    ) {
        return None;
    }
    let p = Path::new(&binding.native_locator);
    if p.extension().and_then(|e| e.to_str()) == Some("db") {
        return None;
    }
    let mut cur = p.parent();
    while let Some(d) = cur {
        if d.file_name().and_then(|n| n.to_str()) == Some("brain") {
            let ag_root = d.parent()?;
            let cdb = ag_root
                .join("conversations")
                .join(format!("{}.db", binding.native_session_id));
            if cdb.is_file() {
                return Some(cdb);
            }
            break;
        }
        cur = d.parent();
    }
    None
}

fn stat_sqlite_with_wal(db_path: &Path) -> Option<(i64, i64)> {
    let (mut max_mtime, mut total_size) = file_mtime_and_size(db_path)?;
    let wal_name = format!(
        "{}-wal",
        db_path
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default()
    );
    if let Some((wm, ws)) = file_mtime_and_size(&db_path.with_file_name(wal_name)) {
        max_mtime = max_mtime.max(wm);
        total_size = total_size.saturating_add(ws);
    }
    Some((max_mtime, total_size))
}

fn stat_binding_locator_antigravity(binding: &HarnessBinding) -> Option<(PathBuf, i64, i64)> {
    let p = PathBuf::from(&binding.native_locator);
    if p.extension().and_then(|e| e.to_str()) == Some("db") {
        let (m, s) = stat_sqlite_with_wal(&p)?;
        return Some((p, m, s));
    }
    if let Some(conv_db) = antigravity_upgrade_conv_db(binding) {
        if let Some((m, s)) = stat_sqlite_with_wal(&conv_db) {
            return Some((conv_db, m, s));
        }
    }
    let (_, tfile) = resolve_antigravity_paths(&p);
    let (m, s) = file_mtime_and_size(&tfile)?;
    Some((tfile, m, s))
}

fn resolve_projection_workspace_cwd(raw: Option<String>) -> String {
    let Some(s) = raw.filter(|v| !v.trim().is_empty() && v != ".") else {
        return String::new();
    };
    let resolved = crate::adapters::resolve_git_worktree_main_root(&s);
    if resolved.is_empty() {
        s
    } else {
        resolved
    }
}

fn stat_binding_locator(binding: &HarnessBinding) -> Option<(PathBuf, i64, i64)> {
    match binding.harness_id.as_str() {
        "t3code" | "t3-code" | "cursor" | "warp-oz" => {
            let db_str = binding
                .native_locator
                .split('#')
                .next()
                .unwrap_or(&binding.native_locator);
            let db_path = PathBuf::from(db_str);
            let (mut max_mtime, mut total_size) = file_mtime_and_size(&db_path)?;
            let wal_name = format!(
                "{}-wal",
                db_path
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_default()
            );
            let wal_path = db_path.with_file_name(wal_name);
            if let Some((wm, ws)) = file_mtime_and_size(&wal_path) {
                max_mtime = max_mtime.max(wm);
                total_size = total_size.saturating_add(ws);
            }
            Some((db_path, max_mtime, total_size))
        }
        "opencode" => {
            let p = PathBuf::from(&binding.native_locator);
            let (mut max_mtime, mut total_size) = file_mtime_and_size(&p)?;
            let storage_root = p
                .parent()
                .and_then(|x| x.parent())
                .filter(|x| x.file_name().and_then(|n| n.to_str()) == Some("session"))
                .and_then(|x| x.parent());
            if let Some(sroot) = storage_root {
                // Only track THIS session's own split message/part files — NEVER mix in the
                // shared `opencode.db` mtime, which mutates whenever ANY unrelated session updates!
                let mdir = sroot.join("message").join(&binding.native_session_id);
                if let Some((md_m, _)) = file_mtime_and_size(&mdir) {
                    max_mtime = max_mtime.max(md_m);
                }
                // Walk individual message/part files only for small split-file sessions (<= 16
                // files) so huge 200+ turn OpenCode sessions remain strictly O(1) per watch tick!
                if let Ok(rd) = fs::read_dir(&mdir) {
                    let mut entries: Vec<PathBuf> = Vec::with_capacity(17);
                    for ent in rd.flatten().take(17) {
                        entries.push(ent.path());
                    }
                    if entries.len() <= 16 {
                        for ep in entries {
                            if let Some((mm, ms)) = file_mtime_and_size(&ep) {
                                max_mtime = max_mtime.max(mm);
                                total_size = total_size.saturating_add(ms);
                            }
                            if let Some(msg_stem) = ep.file_stem().and_then(|s| s.to_str()) {
                                let pdir = sroot.join("part").join(msg_stem);
                                if pdir.is_dir() {
                                    let (pm, ps) = dir_stat_signature(&pdir);
                                    max_mtime = max_mtime.max(pm);
                                    total_size = total_size.saturating_add(ps);
                                }
                            }
                        }
                    } else {
                        total_size = total_size.saturating_add(entries.len() as i64);
                    }
                }
            }
            Some((p, max_mtime, total_size))
        }
        "antigravity" | "antigravity-acp" => stat_binding_locator_antigravity(binding),
        "claude-desktop-3p-chat" | "claude-desktop-3p-cowork" => {
            let (audit, _) = resolve_3p_local_agent_paths(Path::new(&binding.native_locator));
            let (m, s) = file_mtime_and_size(&audit)?;
            Some((audit, m, s))
        }
        _ => {
            let p = PathBuf::from(&binding.native_locator);
            let (m, s) = file_mtime_and_size(&p)?;
            Some((p, m, s))
        }
    }
}

impl EventStore {
    /// Collect existing watched files and parent directories for kernel `kqueue`/`inotify` instant wakeup!
    pub fn collect_kernel_watch_paths(&self) -> Vec<PathBuf> {
        let mut paths: Vec<PathBuf> = Vec::new();
        if let Ok(bindings) = self.list_bindings() {
            for b in bindings {
                let raw = b
                    .native_locator
                    .split('#')
                    .next()
                    .unwrap_or(&b.native_locator);
                let p = PathBuf::from(raw);
                if p.exists() {
                    paths.push(p.clone());
                }
                if let Some(parent) = p.parent() {
                    if parent.is_dir() {
                        paths.push(parent.to_path_buf());
                    }
                }
                if matches!(b.harness_id.as_str(), "t3code" | "t3-code") {
                    let wal_name = format!(
                        "{}-wal",
                        p.file_name()
                            .map(|s| s.to_string_lossy().into_owned())
                            .unwrap_or_default()
                    );
                    let wal = p.with_file_name(wal_name);
                    if wal.exists() {
                        paths.push(wal);
                    }
                }
                if matches!(b.harness_id.as_str(), "antigravity" | "antigravity-acp") {
                    let db_target = if p.extension().and_then(|e| e.to_str()) == Some("db") {
                        Some(p.clone())
                    } else {
                        antigravity_upgrade_conv_db(&b)
                    };
                    if let Some(dbp) = db_target {
                        if dbp.exists() {
                            paths.push(dbp.clone());
                        }
                        let wal_name = format!(
                            "{}-wal",
                            dbp.file_name()
                                .map(|s| s.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        );
                        let wal = dbp.with_file_name(wal_name);
                        if wal.exists() {
                            paths.push(wal);
                        }
                    } else {
                        let (_, tfile) = resolve_antigravity_paths(&p);
                        if tfile.exists() {
                            paths.push(tfile.clone());
                        }
                        if let Some(tp) = tfile.parent() {
                            if tp.is_dir() {
                                paths.push(tp.to_path_buf());
                            }
                        }
                    }
                }
            }
        }
        if let Ok(roots) = self.list_resource_watch_roots() {
            for rw in roots {
                let base = PathBuf::from(&rw.base_root);
                let is_proj = rw.scope == "project";
                if base.is_dir() {
                    paths.push(base.clone());
                }
                for h in &rw.harnesses {
                    if let Some((u, p)) = harness_skill_rel_paths(h) {
                        let sd = base.join(if is_proj { p } else { u });
                        if sd.is_dir() {
                            paths.push(sd.clone());
                            if let Ok(rd) = fs::read_dir(&sd) {
                                for ent in rd.flatten() {
                                    let ep = ent.path();
                                    if ep.is_dir() {
                                        paths.push(ep.clone());
                                        let smd = ep.join("SKILL.md");
                                        if smd.is_file() {
                                            paths.push(smd);
                                        }
                                    }
                                }
                            }
                        }
                    }
                    if let Some((u, p)) = harness_mcp_config_rel_paths(h) {
                        let mp = base.join(if is_proj { p } else { u });
                        if mp.is_file() {
                            paths.push(mp.clone());
                        }
                        if let Some(parent) = mp.parent() {
                            if parent.is_dir() {
                                paths.push(parent.to_path_buf());
                            }
                        }
                    }
                    if let Some((u, p)) = harness_rules_rel_paths(h) {
                        let rp = base.join(if is_proj { p } else { u });
                        if rp.is_file() {
                            paths.push(rp.clone());
                        }
                    }
                    if !is_proj && h == "antigravity" {
                        for prof in t3_embedded_antigravity_profile_dirs(&base) {
                            let ps = prof.join("config").join("skills");
                            if ps.is_dir() {
                                paths.push(ps);
                            }
                            let pm = prof.join("config").join("mcp_config.json");
                            if pm.is_file() {
                                paths.push(pm);
                            }
                            let pr = prof.join("GEMINI.md");
                            if pr.is_file() {
                                paths.push(pr);
                            }
                        }
                    }
                }
            }
        }
        if let Ok(meshes) = self.list_session_watch_meshes() {
            for m in meshes {
                let hroot = PathBuf::from(&m.home_root);
                for h in &m.harnesses {
                    let subdirs: &[&str] = match h.as_str() {
                        "claude-code" => &[".claude/projects"],
                        "claude-desktop" | "claude-desktop-3p-code" => &[".claude/projects"],
                        "codex" | "codex-cli" | "codex-app" => &[".codex/sessions"],
                        "antigravity" => &[
                            ".gemini/antigravity/conversations",
                            ".gemini/antigravity/brain",
                        ],
                        "gemini-cli" | "gemini" => &[".gemini/tmp"],
                        "opencode" => &[".local/share/opencode/storage/session"],
                        "pi" => &[".pi/agent/sessions"],
                        "workbuddy" => &[".workbuddy/projects"],
                        "t3code" | "t3-code" => &[".t3/userdata"],
                        _ => &[],
                    };
                    for sub in subdirs {
                        let d = hroot.join(sub);
                        if d.is_dir() {
                            paths.push(d.clone());
                            if let Ok(rd) = fs::read_dir(&d) {
                                for ent in rd.flatten().take(64) {
                                    if ent.path().is_dir() {
                                        paths.push(ent.path());
                                    }
                                }
                            }
                        }
                    }
                    if matches!(h.as_str(), "claude-desktop" | "claude-desktop-3p-code") {
                        for d in
                            crate::adapters_tier1::discover_claude_desktop_code_session_dirs_from_root(
                                &hroot,
                            )
                        {
                            paths.push(d);
                        }
                    }
                    if h == "antigravity" {
                        let sdb = hroot
                            .join(".gemini")
                            .join("antigravity")
                            .join("conversation_summaries.db");
                        if sdb.is_file() {
                            paths.push(sdb);
                        }
                    }
                }
            }
        }
        crate::fs_notify::dedup_existing_watch_paths(paths)
    }

    pub(crate) fn get_watcher_cursor(
        &self,
        cursor_key: &str,
    ) -> Result<Option<(i64, i64)>, StoreError> {
        self.conn
            .query_row(
                "SELECT last_mtime_ms, last_size_bytes FROM watcher_cursors WHERE locator = ?1",
                [cursor_key],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(StoreError::from)
    }

    fn save_watcher_cursor(
        &mut self,
        cursor_key: &str,
        kind: &str,
        mtime_ms: i64,
        size_bytes: i64,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO watcher_cursors(locator, kind, last_mtime_ms, last_size_bytes, last_checked_at_ms)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(locator) DO UPDATE SET
                last_mtime_ms = excluded.last_mtime_ms,
                last_size_bytes = excluded.last_size_bytes,
                last_checked_at_ms = excluded.last_checked_at_ms",
            params![cursor_key, kind, mtime_ms, size_bytes, now_ms],
        )?;
        Ok(())
    }

    fn run_resource_watch_pass(
        &mut self,
        now_ms: i64,
        report: &mut WatchTickReport,
    ) -> Result<(), StoreError> {
        let roots = self.list_resource_watch_roots()?;
        for rw in roots {
            report.resource_roots_checked += 1;
            let base = PathBuf::from(&rw.base_root);
            let canon_skills = PathBuf::from(&rw.canonical_skills_root);
            let is_project = rw.scope == "project";

            let mut aggregate_mtime = 0i64;
            let mut aggregate_size = 0i64;
            // Always inspect resource paths for read-only inventory discovery so the Control Center
            // Resources plane stays populated even when write propagation (`auto_sync_*`) is disabled
            // (e.g. Magpie-managed environments). Write propagation remains strictly gated below.
            for harness in &rw.harnesses {
                if let Some((u_rel, p_rel)) = harness_skill_rel_paths(harness) {
                    let sdir = base.join(if is_project { p_rel } else { u_rel });
                    let (dm, ds) = dir_stat_signature(&sdir);
                    aggregate_mtime = aggregate_mtime.max(dm);
                    aggregate_size = aggregate_size.saturating_add(ds);
                }
                if let Some((u_rel, p_rel)) = harness_mcp_config_rel_paths(harness) {
                    let mpath = base.join(if is_project { p_rel } else { u_rel });
                    if let Some((fm, fs)) = file_mtime_and_size(&mpath) {
                        aggregate_mtime = aggregate_mtime.max(fm);
                        aggregate_size = aggregate_size.saturating_add(fs);
                    }
                }
                if let Some((u_rel, p_rel)) = harness_rules_rel_paths(harness) {
                    let rpath = base.join(if is_project { p_rel } else { u_rel });
                    if let Some((rm, rs)) = file_mtime_and_size(&rpath) {
                        aggregate_mtime = aggregate_mtime.max(rm);
                        aggregate_size = aggregate_size.saturating_add(rs);
                    }
                }
                if !is_project && harness == "antigravity" {
                    for prof in t3_embedded_antigravity_profile_dirs(&base) {
                        let (dm, ds) = dir_stat_signature(&prof.join("config").join("skills"));
                        aggregate_mtime = aggregate_mtime.max(dm);
                        aggregate_size = aggregate_size.saturating_add(ds);
                        if let Some((fm, fs)) =
                            file_mtime_and_size(&prof.join("config").join("mcp_config.json"))
                        {
                            aggregate_mtime = aggregate_mtime.max(fm);
                            aggregate_size = aggregate_size.saturating_add(fs);
                        }
                        if let Some((rm, rs)) = file_mtime_and_size(&prof.join("GEMINI.md")) {
                            aggregate_mtime = aggregate_mtime.max(rm);
                            aggregate_size = aggregate_size.saturating_add(rs);
                        }
                    }
                }
            }
            if !is_project {
                // Stat only `installed_plugins.json` (not `.claude/plugins/store/*`, which Claude
                // Code rewrites frequently and would cause spurious full resource rescans).
                if let Some((pm, ps)) = file_mtime_and_size(
                    &base
                        .join(".claude")
                        .join("plugins")
                        .join("installed_plugins.json"),
                ) {
                    aggregate_mtime = aggregate_mtime.max(pm);
                    aggregate_size = aggregate_size.saturating_add(ps);
                }
                for extra_dir in [
                    base.join(".gemini").join("config").join("skills"),
                    base.join(".config")
                        .join("magpie")
                        .join("library")
                        .join("skills"),
                ] {
                    if extra_dir.is_dir() {
                        let (dm, ds) = dir_stat_signature(&extra_dir);
                        aggregate_mtime = aggregate_mtime.max(dm);
                        aggregate_size = aggregate_size.saturating_add(ds);
                    }
                }
            }

            let cursor_key = format!("reswatch::{}", rw.watch_id);
            if let Some((prev_m, prev_s)) = self.get_watcher_cursor(&cursor_key)? {
                if prev_m == aggregate_mtime && prev_s == aggregate_size {
                    continue;
                }
            }
            if aggregate_mtime == 0 && aggregate_size == 0 {
                self.save_watcher_cursor(&cursor_key, "resource", 0, 0, now_ms)?;
                continue;
            }

            // Scan & absorb any new/modified Skills, secret-stripped MCPs & Rules under `base` (LWW by mtime!)
            let (home_opt, proj_opt) = if is_project {
                (None, Some(base.as_path()))
            } else {
                (Some(base.as_path()), None)
            };
            let scan = self.scan_and_register_resources(
                home_opt,
                proj_opt,
                &canon_skills,
                &rw.project_id,
                now_ms,
            )?;

            // Propagate updated Skills, MCPs & Rules to all target Harnesses in the watch group
            for harness in &rw.harnesses {
                if rw.auto_sync_skills && scan.skills_registered > 0 {
                    if let Ok(sk_rep) = self.sync_skills_to_harness(
                        harness,
                        &rw.scope,
                        &rw.project_id,
                        &base,
                        now_ms,
                    ) {
                        if sk_rep.copied_files > 0 {
                            report.resource_skills_synced += 1;
                        }
                    }
                }
                if rw.auto_sync_mcp && scan.mcp_servers_registered > 0 {
                    if let Some((u_rel, p_rel)) = harness_mcp_config_rel_paths(harness) {
                        let cfg_path = base.join(if is_project { p_rel } else { u_rel });
                        // Never overwrite the authoring harness's own config if all servers in
                        // this scope originated from that harness and the file already exists.
                        let has_foreign_server = self
                            .list_mcp_servers(Some(&rw.scope), Some(&rw.project_id))
                            .map(|srvs| srvs.iter().any(|s| s.source_harness != *harness))
                            .unwrap_or(true);
                        if !has_foreign_server && cfg_path.is_file() {
                            // still continue to rules below
                        } else if let Ok(mcp_rep) = self.sync_mcp_to_harness_config(
                            harness,
                            &rw.scope,
                            &rw.project_id,
                            &cfg_path,
                            now_ms,
                        ) {
                            if mcp_rep.servers_written > 0 {
                                report.resource_mcp_synced += 1;
                            }
                        }
                        if !is_project
                            && harness == "antigravity"
                            && crate::runtime_guards::is_live_t3_userdata_resource_write_allowed(
                                &base,
                            )
                        {
                            for prof in t3_embedded_antigravity_profile_dirs(&base) {
                                let cfg_dir = prof.join("config");
                                if cfg_dir.is_dir() {
                                    let p_cfg = cfg_dir.join("mcp_config.json");
                                    if let Ok(mcp_rep) = self.sync_mcp_to_harness_config(
                                        harness,
                                        &rw.scope,
                                        &rw.project_id,
                                        &p_cfg,
                                        now_ms,
                                    ) {
                                        if mcp_rep.servers_written > 0 {
                                            report.resource_mcp_synced += 1;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                if rw.auto_sync_rules && scan.rules_registered > 0 {
                    if let Ok(Some(r_rep)) = self.sync_rules_to_harness(
                        harness,
                        &rw.scope,
                        &rw.project_id,
                        &base,
                        now_ms,
                    ) {
                        if r_rep.changed {
                            report.resource_rules_synced += 1;
                        }
                    }
                }
            }

            // Re-stat post-sync so the next tick hits O(1) unchanged skip (ZERO echo loop!)
            let mut post_mtime = 0i64;
            let mut post_size = 0i64;
            for harness in &rw.harnesses {
                if rw.auto_sync_skills {
                    if let Some((u_rel, p_rel)) = harness_skill_rel_paths(harness) {
                        let sdir = base.join(if is_project { p_rel } else { u_rel });
                        let (dm, ds) = dir_stat_signature(&sdir);
                        post_mtime = post_mtime.max(dm);
                        post_size = post_size.saturating_add(ds);
                    }
                }
                if rw.auto_sync_mcp {
                    if let Some((u_rel, p_rel)) = harness_mcp_config_rel_paths(harness) {
                        let mpath = base.join(if is_project { p_rel } else { u_rel });
                        if let Some((fm, fs)) = file_mtime_and_size(&mpath) {
                            post_mtime = post_mtime.max(fm);
                            post_size = post_size.saturating_add(fs);
                        }
                    }
                }
                if rw.auto_sync_rules {
                    if let Some((u_rel, p_rel)) = harness_rules_rel_paths(harness) {
                        let rpath = base.join(if is_project { p_rel } else { u_rel });
                        if let Some((rm, rs)) = file_mtime_and_size(&rpath) {
                            post_mtime = post_mtime.max(rm);
                            post_size = post_size.saturating_add(rs);
                        }
                    }
                }
                if !is_project && harness == "antigravity" {
                    for prof in t3_embedded_antigravity_profile_dirs(&base) {
                        if rw.auto_sync_skills {
                            let (dm, ds) = dir_stat_signature(&prof.join("config").join("skills"));
                            post_mtime = post_mtime.max(dm);
                            post_size = post_size.saturating_add(ds);
                        }
                        if rw.auto_sync_mcp {
                            if let Some((fm, fs)) =
                                file_mtime_and_size(&prof.join("config").join("mcp_config.json"))
                            {
                                post_mtime = post_mtime.max(fm);
                                post_size = post_size.saturating_add(fs);
                            }
                        }
                        if rw.auto_sync_rules {
                            if let Some((rm, rs)) = file_mtime_and_size(&prof.join("GEMINI.md")) {
                                post_mtime = post_mtime.max(rm);
                                post_size = post_size.saturating_add(rs);
                            }
                        }
                    }
                }
            }
            self.save_watcher_cursor(&cursor_key, "resource", post_mtime, post_size, now_ms)?;
        }
        Ok(())
    }

    /// Execute one non-blocking incremental auto-tail, resource-plane live sync, zero-bind mesh
    /// auto-discovery, and conflict-quarantine pass!
    pub fn run_watch_tick(
        &mut self,
        eager_sync_siblings: bool,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<WatchTickReport, StoreError> {
        self.run_watch_tick_with_discovery(eager_sync_siblings, true, now_ms, probe)
    }

    /// Two-tier watch tick used by background `nexusd`:
    /// - Fast path (`run_full_discovery = false`): O(1) bound-session delta tail & schedule tick
    ///   (`< 5 ms`, `< 1%` CPU even with 600+ bindings and 3,000+ historical files on disk!).
    /// - Full discovery path (`run_full_discovery = true`, run every ~15s or on explicit IPC):
    ///   also scans resource watch roots & discovers brand-new sessions across all Harnesses.
    pub fn run_watch_tick_with_discovery(
        &mut self,
        eager_sync_siblings: bool,
        run_full_discovery: bool,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<WatchTickReport, StoreError> {
        let mut report = WatchTickReport::default();

        if run_full_discovery {
            // 1. Live Resource Plane (Skills + MCP + Rules) watch & cross-harness propagation
            self.run_resource_watch_pass(now_ms, &mut report)?;

            // 1b. Non-append Authoritative Lifecycle Convergence (T3 settled/archived/deleted/delegated
            //     exclusion + standalone deletion/archive propagation + title & orphan project hygiene)
            if let Ok(conv_rep) =
                crate::convergence::run_authoritative_convergence_pass(self, now_ms)
            {
                report.sessions_converged = conv_rep.t3_ephemeral_converged
                    + conv_rep.deleted_sessions_converged
                    + conv_rep.archived_sessions_converged;
            }

            // 2. Zero-bind Session & Project Mesh Auto-Discovery across all registered clients
            let mesh_rep = self.run_session_mesh_discovery_pass(now_ms, probe)?;
            report.mesh_sessions_discovered = mesh_rep.new_sessions_discovered;
            report.mesh_siblings_projected = mesh_rep.sibling_projections_created;
        }

        // 2b. Drive any approved due `nexus_central` schedules (claim + FIFO promotion + optional runner dispatch)
        let _ = self.tick_due_schedules(now_ms, probe);
        let _ = self.promote_queued_schedule_runs(now_ms, probe);
        let dispatch_configured = std::env::var("NMS_SCHEDULE_RUNNER_BIN")
            .map(|v| !v.trim().is_empty())
            .unwrap_or(false)
            || std::env::var("NMS_SCHEDULE_ALLOW_LIVE_CLI")
                .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
                .unwrap_or(false);
        if dispatch_configured {
            let timeout_ms = std::env::var("NMS_SCHEDULE_TIMEOUT_MS")
                .ok()
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(30_000);
            let _ = self.dispatch_claimed_schedules(None, timeout_ms, now_ms, probe);
        }

        // 2. Live Session incremental tailing & foreign-lock conflict quarantine
        let bindings = self.list_bindings()?;
        for binding in bindings {
            report.checked_bindings += 1;
            let Some((stat_path, mtime_ms, size_bytes)) = stat_binding_locator(&binding) else {
                report.unchanged_skipped += 1;
                continue;
            };
            let cursor_key = format!("{}::{}", binding.harness_id, binding.native_locator);
            if let Some((prev_mtime, prev_size)) = self.get_watcher_cursor(&cursor_key)? {
                if prev_mtime == mtime_ms && prev_size == size_bytes {
                    report.unchanged_skipped += 1;
                    continue;
                }
            }

            // Streaming O(1)-RAM echo-guard check on single-file bindings BEFORE checking foreign locks
            // (Skip SQLite `.db` files because WAL/checkpoints alter file bytes independently of turns.)
            if !matches!(
                binding.harness_id.as_str(),
                "t3code" | "t3-code" | "opencode" | "cursor" | "warp-oz"
            ) && stat_path.extension().and_then(|e| e.to_str()) != Some("db")
                && stat_path.is_file()
            {
                let locator_str = stat_path.to_string_lossy().into_owned();
                let echo_hit: Option<(String, i64)> = self
                    .conn
                    .query_row(
                        "SELECT content_sha256, content_byte_len FROM sync_echo_guards WHERE native_locator = ?1",
                        [&locator_str],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()?;
                if let Some((guarded_sha, guarded_len)) = echo_hit {
                    if guarded_len == 0 || guarded_len == size_bytes {
                        if let Ok((stream_sha, _)) = streaming_file_sha256(&stat_path) {
                            if stream_sha == guarded_sha {
                                self.save_watcher_cursor(
                                    &cursor_key,
                                    "session",
                                    mtime_ms,
                                    size_bytes,
                                    now_ms,
                                )?;
                                report.echo_skipped += 1;
                                continue;
                            }
                        }
                    }
                }
            }

            // Inspect live lock state (reaping expired or dead-PID holders first!)
            let active_lease = {
                let tx = self
                    .conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)?;
                let holder = reap_and_promote_in_tx(&tx, &binding.session_id, now_ms, probe)?;
                tx.commit()?;
                holder
            };

            if let Some(ref holder) = active_lease {
                if holder.harness_id != binding.harness_id {
                    // Paired orchestrators / shared-file twins must NEVER falsely quarantine each other:
                    // - `t3code` <-> (`claude-code`, `codex`, `antigravity`, `antigravity-acp`)
                    // - `claude-code` <-> (`claude-desktop`, `claude-desktop-3p-code`) sharing one `.jsonl`
                    let is_paired_co_writer =
                        (matches!(binding.harness_id.as_str(), "t3code" | "t3-code")
                            && matches!(
                                holder.harness_id.as_str(),
                                "claude-code"
                                    | "codex"
                                    | "codex-cli"
                                    | "codex-app"
                                    | "antigravity"
                                    | "antigravity-acp"
                            ))
                            || (matches!(holder.harness_id.as_str(), "t3code" | "t3-code")
                                && matches!(
                                    binding.harness_id.as_str(),
                                    "claude-code"
                                        | "codex"
                                        | "codex-cli"
                                        | "codex-app"
                                        | "antigravity"
                                        | "antigravity-acp"
                                ))
                            || (binding.harness_id == "claude-code"
                                && matches!(
                                    holder.harness_id.as_str(),
                                    "claude-desktop" | "claude-desktop-3p-code"
                                ))
                            || (matches!(
                                binding.harness_id.as_str(),
                                "claude-desktop" | "claude-desktop-3p-code"
                            ) && holder.harness_id == "claude-code");
                    if is_paired_co_writer {
                        continue;
                    }
                    // Verify that THIS SPECIFIC session actually has an unseen non-echo mutation
                    // before quarantining! Shared multi-session stores (`cursor/state.vscdb`,
                    // `opencode`, `t3code/statev2.sqlite`, `warp.sqlite`) change file mtime/size
                    // whenever ANY unrelated session updates — never falsely quarantine unchanged
                    // or echo-guarded sibling sessions!
                    if !self
                        .binding_has_real_unseen_mutation(&binding, &stat_path)
                        .unwrap_or(false)
                    {
                        self.save_watcher_cursor(
                            &cursor_key,
                            "session",
                            mtime_ms,
                            size_bytes,
                            now_ms,
                        )?;
                        report.echo_skipped += 1;
                        continue;
                    }
                    // Unhooked concurrent mutation while locked by a DIFFERENT Harness -> Quarantine!
                    let mut conflict_payload = BTreeMap::new();
                    conflict_payload.insert(
                        "native_locator".into(),
                        Value::String(binding.native_locator.clone()),
                    );
                    conflict_payload.insert(
                        "native_session_id".into(),
                        Value::String(binding.native_session_id.clone()),
                    );
                    if stat_path.is_file()
                        && matches!(
                            binding.harness_id.as_str(),
                            "claude-code"
                                | "codex"
                                | "codex-cli"
                                | "codex-app"
                                | "pi"
                                | "workbuddy"
                                | "antigravity"
                                | "claude-desktop-3p-chat"
                                | "claude-desktop-3p-cowork"
                                | "claude-desktop-3p-code"
                                | "dsh"
                                | "kiro"
                                | "goose"
                        )
                    {
                        if let Ok((_, tail, _)) = crate::adapters::read_tail_chunk_from_offset(
                            &stat_path,
                            binding.ingest_byte_offset,
                            16 * 1024,
                        ) {
                            let delta_txt = String::from_utf8_lossy(&tail);
                            let preview: String = delta_txt.chars().take(4096).collect();
                            let (redacted_preview, _) = redact_text(&preview);
                            conflict_payload.insert(
                                "divergent_delta_preview".into(),
                                Value::String(redacted_preview),
                            );
                        }
                    }
                    self.record_conflict_quarantine(
                        &binding.session_id,
                        &binding.harness_id,
                        &format!("watcher:{}", binding.harness_id),
                        None,
                        "unhooked_concurrent_mutation_during_foreign_lock",
                        &conflict_payload,
                        now_ms,
                    )?;
                    self.save_watcher_cursor(&cursor_key, "session", mtime_ms, size_bytes, now_ms)?;
                    report.conflicts_quarantined += 1;
                    continue;
                }
            }

            let matching_lease_id = active_lease
                .as_ref()
                .filter(|l| l.harness_id == binding.harness_id)
                .map(|l| l.lease_id.as_str());

            let ingest_target_path = if matches!(
                binding.harness_id.as_str(),
                "t3code" | "t3-code" | "cursor" | "warp-oz"
            ) || (matches!(
                binding.harness_id.as_str(),
                "antigravity" | "antigravity-acp"
            ) && stat_path.extension().and_then(|e| e.to_str())
                == Some("db"))
            {
                stat_path.clone()
            } else {
                PathBuf::from(&binding.native_locator)
            };

            // Strictly isolate per-binding ingest errors so ONE malformed/missing/locked binding
            // can NEVER abort the watch tick and starve all remaining sessions & deferred flushes!
            let rep = match self.ingest_jsonl_delta(
                &binding.session_id,
                &binding.harness_id,
                &binding.native_session_id,
                &ingest_target_path,
                matching_lease_id,
                now_ms,
                probe,
            ) {
                Ok(r) => r,
                Err(err) => {
                    report.binding_errors += 1;
                    if report.binding_error_samples.len() < 16 {
                        report.binding_error_samples.push((
                            crate::watchdog::allowlisted_harness_slug(&binding.harness_id),
                            crate::watchdog::classify_store_error(&err).to_string(),
                        ));
                    }
                    eprintln!(
                        "[nmsd] watcher skipped binding {} ({}): {err}",
                        binding.session_id, binding.harness_id
                    );
                    continue;
                }
            };

            // For byte-offset JSONL files, only mark `watcher_cursors` caught up when we actually
            // reached `size_bytes` (or suppressed an echo) so 16 MiB chunked streaming and
            // half-written trailing lines continue draining cleanly on subsequent ticks!
            let is_byte_offset_jsonl =
                matches!(
                    binding.harness_id.as_str(),
                    "claude-code"
                        | "codex"
                        | "codex-cli"
                        | "codex-app"
                        | "pi"
                        | "workbuddy"
                        | "claude-desktop-3p-chat"
                        | "claude-desktop-3p-cowork"
                ) || (matches!(
                    binding.harness_id.as_str(),
                    "antigravity" | "antigravity-acp"
                ) && ingest_target_path.extension().and_then(|e| e.to_str()) != Some("db"));
            let cursor_key_to_save = if rep.native_locator != binding.native_locator {
                format!("{}::{}", binding.harness_id, rep.native_locator)
            } else {
                cursor_key.clone()
            };
            if !is_byte_offset_jsonl
                || rep.echo_suppressed
                || rep.new_byte_offset >= (size_bytes.max(0) as u64)
            {
                self.save_watcher_cursor(
                    &cursor_key_to_save,
                    "session",
                    mtime_ms,
                    size_bytes,
                    now_ms,
                )?;
            }

            if rep.echo_suppressed {
                report.echo_skipped += 1;
                continue;
            }
            if rep.events_appended > 0 {
                report.sessions_ingested += 1;
                report.events_appended += rep.events_appended;

                // Never project to sibling Harnesses mid-turn while ANY active write lock is held
                // on this session (prevents clobbering paired orchestrators like T3 Code mid-run
                // and eliminates redundant per-chunk writes — siblings project cleanly on release).
                // Also NEVER write to `read_only_source` bindings (e.g. T3 embedded `antigravity-acp`).
                if eager_sync_siblings && active_lease.is_none() {
                    let ws = resolve_projection_workspace_cwd(
                        self.session_metadata(&binding.session_id)?
                            .and_then(|m| m.workspace_cwd),
                    );
                    let siblings = self.list_session_bindings(&binding.session_id)?;
                    for sib in siblings {
                        if sib.harness_id == binding.harness_id
                            || sib.sync_mode == "read_only_source"
                            || sib.harness_id == "antigravity-acp"
                            || sib.projected_sequence >= rep.head_sequence
                        {
                            continue;
                        }
                        if self.is_deferred_recently(
                            &binding.session_id,
                            &sib.harness_id,
                            rep.head_sequence,
                            now_ms,
                            10_000,
                        )? {
                            continue;
                        }
                        let raw_loc = sib
                            .native_locator
                            .split('#')
                            .next()
                            .unwrap_or(&sib.native_locator);
                        let extra_home = infer_extra_home_from_locator(&sib.harness_id, raw_loc);
                        match self.project_harness_session_guarded(
                            &binding.session_id,
                            &sib.harness_id,
                            &sib.native_session_id,
                            Path::new(raw_loc),
                            extra_home.as_deref(),
                            &ws,
                            now_ms,
                            &crate::runtime_guards::OsGuiProcessProbe,
                        ) {
                            Ok(crate::runtime_guards::GuardedProjectOutcome::Projected {
                                ..
                            }) => {
                                report.siblings_projected += 1;
                                if let Some(fresh_sib) =
                                    self.get_binding(&binding.session_id, &sib.harness_id)?
                                {
                                    if let Some((_, sm, ss)) = stat_binding_locator(&fresh_sib) {
                                        let sib_key = format!(
                                            "{}::{}",
                                            fresh_sib.harness_id, fresh_sib.native_locator
                                        );
                                        let _ = self.save_watcher_cursor(
                                            &sib_key, "session", sm, ss, now_ms,
                                        );
                                    }
                                }
                            }
                            Ok(crate::runtime_guards::GuardedProjectOutcome::Deferred {
                                ..
                            }) => {
                                report.siblings_deferred += 1;
                            }
                            Err(_) => {
                                report.projection_errors += 1;
                            }
                        }
                    }
                }
            }
        }

        // Catch up ONLY lagging bound siblings whose `projected_sequence < head_sequence`
        // using a single indexed SQL JOIN (O(lagging) instead of O(all_bindings) N+1 queries!).
        if eager_sync_siblings {
            let lagging: Vec<(HarnessBinding, u64)> = {
                let mut stmt = self.conn.prepare(
                    "SELECT b.session_id, b.harness_id, b.native_session_id, b.native_locator,
                            b.ingest_byte_offset, b.projected_sequence, b.sync_mode, b.updated_at_ms,
                            h.head_seq
                     FROM harness_session_bindings b
                     JOIN (
                         SELECT session_id, MAX(sequence) AS head_seq
                         FROM session_events
                         GROUP BY session_id
                     ) h ON h.session_id = b.session_id
                     WHERE h.head_seq > 0
                       AND b.projected_sequence < h.head_seq
                       AND b.sync_mode != 'read_only_source'
                       AND b.harness_id != 'antigravity-acp'
                     ORDER BY b.updated_at_ms DESC",
                )?;
                let rows = stmt.query_map([], |r| {
                    let ing: i64 = r.get(4)?;
                    let proj: i64 = r.get(5)?;
                    let head: i64 = r.get(8)?;
                    Ok((
                        HarnessBinding {
                            session_id: r.get(0)?,
                            harness_id: r.get(1)?,
                            native_session_id: r.get(2)?,
                            native_locator: r.get(3)?,
                            ingest_byte_offset: ing.max(0) as u64,
                            projected_sequence: proj.max(0) as u64,
                            sync_mode: r.get(6)?,
                            updated_at_ms: r.get(7)?,
                        },
                        head.max(0) as u64,
                    ))
                })?;
                let mut out = Vec::new();
                for row in rows {
                    out.push(row?);
                }
                out
            };
            for (sib, head_seq) in lagging {
                if sib.sync_mode == "read_only_source" || sib.harness_id == "antigravity-acp" {
                    continue;
                }
                // Wait until ANY active write lock on this session releases before projecting
                // to siblings so in-flight turns & paired orchestrators are never disrupted mid-run!
                let active_lease = {
                    let tx = self
                        .conn
                        .transaction_with_behavior(TransactionBehavior::Immediate)?;
                    let holder = reap_and_promote_in_tx(&tx, &sib.session_id, now_ms, probe)?;
                    tx.commit()?;
                    holder
                };
                if active_lease.is_some() {
                    continue;
                }
                if self.is_deferred_recently(
                    &sib.session_id,
                    &sib.harness_id,
                    head_seq,
                    now_ms,
                    10_000,
                )? {
                    continue;
                }
                let raw_loc = sib
                    .native_locator
                    .split('#')
                    .next()
                    .unwrap_or(&sib.native_locator);
                // Zero-SQLite-write fast skip while target desktop GUI is STILL running AND this
                // `(session_id, harness_id)` is already queued in `deferred_projections`!
                if crate::runtime_guards::GuiProcessProbe::is_gui_running_for_target(
                    &crate::runtime_guards::OsGuiProcessProbe,
                    &sib.harness_id,
                    Path::new(raw_loc),
                ) && self.is_deferred_recently(
                    &sib.session_id,
                    &sib.harness_id,
                    head_seq,
                    now_ms,
                    i64::MAX / 2,
                )? {
                    continue;
                }
                let ws = resolve_projection_workspace_cwd(
                    self.session_metadata(&sib.session_id)?
                        .and_then(|m| m.workspace_cwd),
                );
                let extra_home = infer_extra_home_from_locator(&sib.harness_id, raw_loc);
                match self.project_harness_session_guarded(
                    &sib.session_id,
                    &sib.harness_id,
                    &sib.native_session_id,
                    Path::new(raw_loc),
                    extra_home.as_deref(),
                    &ws,
                    now_ms,
                    &crate::runtime_guards::OsGuiProcessProbe,
                ) {
                    Ok(crate::runtime_guards::GuardedProjectOutcome::Projected { .. }) => {
                        report.siblings_projected += 1;
                        if let Some(fresh_sib) =
                            self.get_binding(&sib.session_id, &sib.harness_id)?
                        {
                            if let Some((_, sm, ss)) = stat_binding_locator(&fresh_sib) {
                                let sib_key = format!(
                                    "{}::{}",
                                    fresh_sib.harness_id, fresh_sib.native_locator
                                );
                                let _ =
                                    self.save_watcher_cursor(&sib_key, "session", sm, ss, now_ms);
                            }
                        }
                    }
                    Ok(crate::runtime_guards::GuardedProjectOutcome::Deferred { .. }) => {
                        report.siblings_deferred += 1;
                    }
                    Err(err) => {
                        report.projection_errors += 1;
                        eprintln!(
                            "[nmsd] lagging sibling projection error {} ({}): {err}",
                            sib.session_id, sib.harness_id
                        );
                        let _ = self.enqueue_deferred_projection(
                            &sib.session_id,
                            &sib.harness_id,
                            &sib.native_session_id,
                            Path::new(raw_loc),
                            extra_home.as_deref(),
                            &ws,
                            &format!("projection_error_backoff: {err}"),
                            now_ms,
                        );
                    }
                }
            }
        }

        // Automatically flush eligible deferred desktop-GUI/WAL-busy projections after a 1.5s
        // cooldown (never retrying an entry that literally just deferred in the same tick!).
        if !self.list_deferred_projections()?.is_empty() {
            if let Ok(frep) = self.flush_deferred_projections_with_min_age(
                now_ms,
                10_000,
                &crate::runtime_guards::OsGuiProcessProbe,
            ) {
                report.deferred_flushed = frep.flushed;
                report.siblings_projected += frep.flushed;
                report.projection_errors += frep.failed;
            }
        }

        if report.siblings_projected > 0 || report.events_appended > 0 {
            self.shrink_memory();
        }

        Ok(report)
    }

    /// Per-session mutation verifier invoked before quarantining a foreign-lock conflict.
    /// Shared multi-session stores (`cursor/state.vscdb`, `opencode`, `t3code/statev2.sqlite`,
    /// `warp.sqlite`) change file mtime/size whenever ANY unrelated session writes; this helper
    /// inspects THIS SPECIFIC session's exact per-session digest & turn cursor so unchanged or
    /// Nexus-projected echo siblings NEVER generate false conflicts.
    fn binding_has_real_unseen_mutation(
        &self,
        binding: &HarnessBinding,
        stat_path: &Path,
    ) -> Result<bool, StoreError> {
        match binding.harness_id.as_str() {
            "cursor" => {
                if !stat_path.is_file() {
                    return Ok(false);
                }
                let Ok(ro) = Connection::open_with_flags(
                    stat_path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) else {
                    return Ok(false);
                };
                let _ = ro.busy_timeout(std::time::Duration::from_millis(200));
                let has_disk: i64 = ro
                    .query_row(
                        "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='cursorDiskKV'",
                        [],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                let kv_table = if has_disk > 0 {
                    "cursorDiskKV"
                } else {
                    "ItemTable"
                };
                let comp_key = format!("composerData:{}", binding.native_session_id);
                let Ok(Some(raw_comp)) = ro
                    .query_row(
                        &format!("SELECT CAST(value AS TEXT) FROM {kv_table} WHERE key = ?1"),
                        [&comp_key],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                else {
                    return Ok(false);
                };
                let Ok(comp) = serde_json::from_str::<Value>(&raw_comp) else {
                    return Ok(false);
                };
                let entries = comp
                    .get("conversation")
                    .or_else(|| comp.get("fullConversationHeadersOnly"))
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut digest_buf = raw_comp.as_bytes().to_vec();
                let mut non_empty_turns: u64 = 0;
                for ent in &entries {
                    let bubble_val = if let Some(bid) = ent.get("bubbleId").and_then(Value::as_str)
                    {
                        let bkey = format!("bubbleId:{}:{bid}", binding.native_session_id);
                        if let Ok(Some(braw)) = ro
                            .query_row(
                                &format!(
                                    "SELECT CAST(value AS TEXT) FROM {kv_table} WHERE key = ?1"
                                ),
                                [&bkey],
                                |r| r.get::<_, String>(0),
                            )
                            .optional()
                        {
                            digest_buf.extend_from_slice(braw.as_bytes());
                            serde_json::from_str::<Value>(&braw).unwrap_or_else(|_| ent.clone())
                        } else {
                            ent.clone()
                        }
                    } else {
                        ent.clone()
                    };
                    let txt = bubble_val
                        .get("text")
                        .or_else(|| bubble_val.get("content"))
                        .or_else(|| bubble_val.get("rawText"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !txt.trim().is_empty() {
                        non_empty_turns += 1;
                    }
                }
                let digest = sha256_hex(&digest_buf);
                if self
                    .check_echo_guard(
                        &binding.session_id,
                        "cursor",
                        &binding.native_locator,
                        &digest,
                        non_empty_turns,
                    )?
                    .is_some()
                {
                    return Ok(false);
                }
                Ok(non_empty_turns > binding.ingest_byte_offset)
            }
            "opencode" => {
                if !stat_path.is_file() {
                    return Ok(false);
                }
                let Ok(sess_bytes) = fs::read(stat_path) else {
                    return Ok(false);
                };
                let Ok(data) = serde_json::from_slice::<Value>(&sess_bytes) else {
                    return Ok(false);
                };
                let info = data.get("info").unwrap_or(&data);
                let sid = info
                    .get("id")
                    .or_else(|| info.get("sessionID"))
                    .and_then(Value::as_str)
                    .unwrap_or(&binding.native_session_id);
                let mut composite_bytes = sess_bytes.clone();
                let mut total_msgs: u64 = 0;
                if let Some(Value::Array(msgs)) = data.get("messages") {
                    total_msgs = msgs.len() as u64;
                } else {
                    let storage_root = stat_path
                        .parent()
                        .and_then(|p| p.parent())
                        .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("session"))
                        .and_then(|p| p.parent());
                    if let Some(sroot) = storage_root {
                        let msg_dir = sroot.join("message").join(sid);
                        if msg_dir.is_dir() {
                            let mut mfiles: Vec<PathBuf> = fs::read_dir(&msg_dir)
                                .ok()
                                .into_iter()
                                .flatten()
                                .filter_map(|e| e.ok().map(|x| x.path()))
                                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
                                .collect();
                            mfiles.sort();
                            for mf in mfiles {
                                let Ok(mb) = fs::read(&mf) else {
                                    continue;
                                };
                                composite_bytes.extend_from_slice(&mb);
                                let Ok(m_info) = serde_json::from_slice::<Value>(&mb) else {
                                    continue;
                                };
                                let mid = m_info.get("id").and_then(Value::as_str).unwrap_or("");
                                let pdir = sroot.join("part").join(mid);
                                let mut has_text = false;
                                if pdir.is_dir() {
                                    let mut pfiles: Vec<PathBuf> = fs::read_dir(&pdir)
                                        .ok()
                                        .into_iter()
                                        .flatten()
                                        .filter_map(|e| e.ok().map(|x| x.path()))
                                        .filter(|p| {
                                            p.extension().and_then(|e| e.to_str()) == Some("json")
                                        })
                                        .collect();
                                    pfiles.sort();
                                    for pf in pfiles {
                                        if let Ok(pb) = fs::read(&pf) {
                                            composite_bytes.extend_from_slice(&pb);
                                            if let Ok(pv) = serde_json::from_slice::<Value>(&pb) {
                                                let ptype = pv
                                                    .get("type")
                                                    .and_then(Value::as_str)
                                                    .unwrap_or("");
                                                if (ptype == "text" || ptype == "reasoning")
                                                    && pv
                                                        .get("text")
                                                        .and_then(Value::as_str)
                                                        .map(|t| !t.trim().is_empty())
                                                        .unwrap_or(false)
                                                {
                                                    has_text = true;
                                                }
                                            }
                                        }
                                    }
                                }
                                if has_text {
                                    total_msgs += 1;
                                }
                            }
                        }
                    }
                }
                let digest = sha256_hex(&composite_bytes);
                if self
                    .check_echo_guard(
                        &binding.session_id,
                        "opencode",
                        &binding.native_locator,
                        &digest,
                        composite_bytes.len() as u64,
                    )?
                    .is_some()
                {
                    return Ok(false);
                }
                Ok(total_msgs > binding.ingest_byte_offset)
            }
            "t3code" | "t3-code" => {
                if !stat_path.is_file() {
                    return Ok(false);
                }
                let Ok(ro) = Connection::open_with_flags(
                    stat_path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) else {
                    return Ok(false);
                };
                let _ = ro.busy_timeout(std::time::Duration::from_millis(200));
                let title: String = match ro
                    .query_row(
                        "SELECT title FROM orchestration_v2_projection_threads WHERE thread_id = ?1 AND deleted_at IS NULL",
                        [&binding.native_session_id],
                        |r| r.get(0),
                    )
                    .optional()
                {
                    Ok(Some(t)) => t,
                    _ => return Ok(false),
                };
                let Ok(mut stmt) = ro.prepare(
                    "SELECT message_id, payload_json FROM orchestration_v2_projection_messages
                     WHERE thread_id = ?1 AND streaming = 0
                     ORDER BY created_at ASC, rowid ASC",
                ) else {
                    return Ok(false);
                };
                let mut digest_buf = Vec::new();
                digest_buf.extend_from_slice(title.as_bytes());
                digest_buf.push(b'\n');
                let mut msg_count: u64 = 0;
                if let Ok(rows) = stmt.query_map([&binding.native_session_id], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }) {
                    for row in rows.flatten() {
                        digest_buf.extend_from_slice(row.0.as_bytes());
                        digest_buf.extend_from_slice(row.1.as_bytes());
                        digest_buf.push(b'\n');
                        msg_count += 1;
                    }
                }
                let digest = sha256_hex(&digest_buf);
                if self
                    .check_echo_guard(
                        &binding.session_id,
                        &binding.harness_id,
                        &binding.native_locator,
                        &digest,
                        msg_count,
                    )?
                    .is_some()
                {
                    return Ok(false);
                }
                Ok(msg_count > binding.ingest_byte_offset)
            }
            "warp-oz" => {
                if !stat_path.is_file() {
                    return Ok(false);
                }
                let Ok(ro) = Connection::open_with_flags(
                    stat_path,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) else {
                    return Ok(false);
                };
                let _ = ro.busy_timeout(std::time::Duration::from_millis(200));
                let cnt: i64 = ro
                    .query_row(
                        "SELECT COUNT(*) FROM ai_queries WHERE conversation_id = ?1",
                        [&binding.native_session_id],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                Ok(cnt.max(0) as u64 > binding.ingest_byte_offset)
            }
            "claude-code"
            | "codex"
            | "codex-cli"
            | "codex-app"
            | "pi"
            | "workbuddy"
            | "antigravity"
            | "claude-desktop-3p-chat"
            | "claude-desktop-3p-cowork"
            | "claude-desktop-3p-code"
            | "dsh"
            | "kiro"
            | "goose" => {
                let sz = fs::metadata(stat_path).map(|m| m.len()).unwrap_or(0);
                Ok(sz > binding.ingest_byte_offset)
            }
            _ => Ok(true),
        }
    }
}
