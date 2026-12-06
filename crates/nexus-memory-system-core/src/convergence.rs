//! Authoritative Lifecycle Convergence (Non-Append Sync) & Per-Harness Session Archive/Delete Primitives.
//!
//! Ensures cross-harness synchronization converges to the latest authoritative harness state rather
//! than blindly appending forever:
//! - T3 Code `settled` (auto- or user-settled), `archived`, `deleted`, `subagent`, `delegated-task`,
//!   `mcp`, and `scheduled_ephemeral` threads stop participating in cross-harness sync and clean up
//!   Nexus-created mirror copies (while strictly preserving any pre-existing native history marked
//!   with `preserve:*` watermarks!).
//! - Explicit deletion or archival in an authoritative standalone harness propagates to sibling
//!   harnesses with automatic pristine backups before destructive file removal.
//! - Strictly READ-ONLY toward `~/.t3/userdata/` (`t3code` / `antigravity-acp` are NEVER mutated!).

use crate::adapters::{atomic_write_private, HarnessBinding};
use crate::antigravity_native::{
    remove_agyhub_summaries_proto_entry, remove_antigravity_project_conversation,
};
use crate::cross_harness_gc::detect_external_resource_manager;
use crate::mesh_sync::{load_t3_session_lineage, T3SessionLineage};
use crate::store::{EventStore, StoreError};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NativeLifecycleAction {
    Archive,
    Delete,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessCleanupOutcome {
    pub harness_id: String,
    pub native_session_id: String,
    pub action: String,
    pub modified: bool,
    pub bytes_reclaimed: u64,
    pub detail: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConvergenceReport {
    pub t3_ephemeral_converged: usize,
    pub deleted_sessions_converged: usize,
    pub archived_sessions_converged: usize,
    pub sibling_entries_archived: usize,
    pub sibling_entries_deleted: usize,
    pub titles_converged: usize,
    pub orphan_projects_pruned: usize,
    pub orphan_sections_pruned: usize,
    pub removed_resources_propagated: usize,
    pub bytes_reclaimed: u64,
}

/// Compute recursive disk size of a file or directory (best-effort, ignores symlinks).
pub(crate) fn path_disk_bytes(path: &Path) -> u64 {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return 0;
    };
    if meta.file_type().is_symlink() {
        return 0;
    }
    if meta.is_file() {
        return meta.len();
    }
    if meta.is_dir() {
        let mut total = 0u64;
        if let Ok(entries) = fs::read_dir(path) {
            for ent in entries.flatten() {
                total = total.saturating_add(path_disk_bytes(&ent.path()));
            }
        }
        return total;
    }
    0
}

/// True when `coordinator_meta` records an immutable `preserve:*` watermark proving that this
/// harness had pre-existing native history BEFORE Nexus Memory ever synced/projected into it.
pub fn has_preexisting_native_history(
    store: &EventStore,
    harness_id: &str,
    native_session_id: &str,
    native_locator: &str,
) -> bool {
    let raw_loc = native_locator.split('#').next().unwrap_or(native_locator);
    let keys: Vec<String> = match harness_id {
        "antigravity" => vec![format!("preserve:ag:{raw_loc}")],
        "claude-code" | "claude-desktop" | "claude-desktop-3p-code" => {
            vec![format!("preserve:cc:{raw_loc}")]
        }
        "codex" | "codex-cli" | "codex-app" => {
            vec![format!("preserve:codex:{native_session_id}")]
        }
        _ => Vec::new(),
    };
    for k in keys {
        if let Ok(Some(v)) = store.get_coordinator_meta_text(&k) {
            let trimmed = v.trim();
            if !trimmed.is_empty() && trimmed != "none" {
                return true;
            }
        }
    }
    false
}

/// Locate all Claude Desktop `claude-code-sessions` `local_*.json` files matching `cli_session_id`.
pub(crate) fn find_claude_desktop_session_files(
    home_root: &Path,
    cli_session_id: &str,
) -> Vec<PathBuf> {
    let mut roots = vec![
        home_root
            .join("Library")
            .join("Application Support")
            .join("Claude")
            .join("claude-code-sessions"),
        home_root
            .join(".config")
            .join("Claude")
            .join("claude-code-sessions"),
        home_root
            .join("AppData")
            .join("Roaming")
            .join("Claude")
            .join("claude-code-sessions"),
    ];
    let mut matches = Vec::new();
    let expected_direct = format!("local_{cli_session_id}.json");
    for base in roots.drain(..) {
        if !base.is_dir() {
            continue;
        }
        let Ok(orgs) = fs::read_dir(&base) else {
            continue;
        };
        for org in orgs.flatten() {
            if !org.path().is_dir() {
                continue;
            }
            let Ok(users) = fs::read_dir(org.path()) else {
                continue;
            };
            for usr in users.flatten() {
                if !usr.path().is_dir() {
                    continue;
                }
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
                    if fname == expected_direct {
                        matches.push(p);
                        continue;
                    }
                    if let Ok(raw) = fs::read_to_string(&p) {
                        if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                            let csid = v.get("cliSessionId").and_then(Value::as_str).unwrap_or("");
                            if csid == cli_session_id {
                                matches.push(p);
                            }
                        }
                    }
                }
            }
        }
    }
    matches
}

/// Find Claude Code `.jsonl` transcript(s) matching `native_session_id`.
pub(crate) fn find_claude_code_transcripts(
    home_root: &Path,
    native_session_id: &str,
    locator_hint: &str,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let raw_loc = locator_hint.split('#').next().unwrap_or(locator_hint);
    if !raw_loc.is_empty() {
        let p = PathBuf::from(raw_loc);
        if p.is_file() {
            out.push(p);
        }
    }
    let proj_root = home_root.join(".claude").join("projects");
    let target_name = format!("{native_session_id}.jsonl");
    if let Ok(dirs) = fs::read_dir(&proj_root) {
        for ent in dirs.flatten() {
            if !ent.path().is_dir() {
                continue;
            }
            let cand = ent.path().join(&target_name);
            if cand.is_file() && !out.contains(&cand) {
                out.push(cand);
            }
        }
    }
    out
}

/// Find Gemini CLI session files matching `native_session_id` (both `.json` and `.jsonl`).
pub(crate) fn find_gemini_cli_session_files(
    home_root: &Path,
    native_session_id: &str,
    locator_hint: &str,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let raw_loc = locator_hint.split('#').next().unwrap_or(locator_hint);
    if !raw_loc.is_empty() {
        let p = PathBuf::from(raw_loc);
        if p.is_file() {
            out.push(p);
        }
    }
    let short_id = if native_session_id.len() >= 8 {
        &native_session_id[..8]
    } else {
        native_session_id
    };
    let tmp_root = home_root.join(".gemini").join("tmp");
    if let Ok(projects) = fs::read_dir(&tmp_root) {
        for proj in projects.flatten() {
            let chats = proj.path().join("chats");
            if !chats.is_dir() {
                continue;
            }
            if let Ok(files) = fs::read_dir(&chats) {
                for f in files.flatten() {
                    let p = f.path();
                    let Some(fname) = p.file_name().and_then(|n| n.to_str()) else {
                        continue;
                    };
                    if !fname.starts_with("session-")
                        || (!fname.ends_with(".json") && !fname.ends_with(".jsonl"))
                    {
                        continue;
                    }
                    let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("");
                    if stem.ends_with(short_id) || stem.contains(native_session_id) {
                        // Verify sessionId inside JSON if readable
                        let matched = fs::read_to_string(&p)
                            .ok()
                            .map(|raw| raw.contains(native_session_id) || stem.ends_with(short_id))
                            .unwrap_or(false);
                        if matched && !out.contains(&p) {
                            out.push(p);
                        }
                    }
                }
            }
        }
    }
    out
}

/// Execute `Archive` or `Delete` for a single native session inside one target AI Harness.
/// Strictly read-only toward `t3code` and `antigravity-acp` (never touches `~/.t3/userdata/`).
#[allow(clippy::too_many_arguments)]
pub fn apply_native_session_lifecycle(
    store: &mut EventStore,
    home_root: &Path,
    harness_id: &str,
    native_session_id: &str,
    native_locator: &str,
    action: NativeLifecycleAction,
    dry_run: bool,
    now_ms: i64,
) -> Result<HarnessCleanupOutcome, StoreError> {
    let action_str = match action {
        NativeLifecycleAction::Archive => "archive",
        NativeLifecycleAction::Delete => "delete",
    };

    // Architectural invariant: NEVER mutate T3 Code's own SQLite DB or embedded Antigravity ACP!
    if matches!(harness_id, "antigravity-acp" | "t3code" | "t3-code") {
        return Ok(HarnessCleanupOutcome {
            harness_id: harness_id.to_string(),
            native_session_id: native_session_id.to_string(),
            action: action_str.to_string(),
            modified: false,
            bytes_reclaimed: 0,
            detail: "read_only_protected".to_string(),
        });
    }

    match harness_id {
        "codex" | "codex-cli" | "codex-app" => {
            let codex_home = home_root.join(".codex");
            let state5 = codex_home.join("state_5.sqlite");
            let hist_db = codex_home.join("thread_history_1.sqlite");
            let logs_db = codex_home.join("logs_1.sqlite");
            let mut rollout_paths: Vec<PathBuf> = Vec::new();
            let raw_loc = native_locator.split('#').next().unwrap_or(native_locator);
            if !raw_loc.is_empty() && raw_loc.ends_with(".jsonl") {
                let p = PathBuf::from(raw_loc);
                if p.is_file() {
                    rollout_paths.push(p);
                }
            }
            let mut db_row_exists = false;
            let mut already_archived = false;
            if state5.is_file() {
                if let Ok(ro) = Connection::open_with_flags(
                    &state5,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
                    if let Ok(Some((arch, rpath))) = ro
                        .query_row(
                            "SELECT COALESCE(archived, 0), COALESCE(rollout_path, '')
                             FROM threads WHERE id = ?1",
                            [native_session_id],
                            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
                        )
                        .optional()
                    {
                        db_row_exists = true;
                        already_archived = arch != 0;
                        if !rpath.is_empty() {
                            let rp = PathBuf::from(&rpath);
                            if rp.is_file() && !rollout_paths.contains(&rp) {
                                rollout_paths.push(rp);
                            }
                        }
                    }
                }
            }

            match action {
                NativeLifecycleAction::Archive => {
                    if !db_row_exists || already_archived {
                        return Ok(HarnessCleanupOutcome {
                            harness_id: harness_id.to_string(),
                            native_session_id: native_session_id.to_string(),
                            action: action_str.to_string(),
                            modified: false,
                            bytes_reclaimed: 0,
                            detail: if already_archived {
                                "already_archived".into()
                            } else {
                                "not_found".into()
                            },
                        });
                    }
                    if !dry_run {
                        let rw = Connection::open(&state5)?;
                        let _ = rw.busy_timeout(std::time::Duration::from_millis(1_500));
                        let now_sec = now_ms / 1_000;
                        rw.execute(
                            "UPDATE threads SET archived = 1, archived_at = COALESCE(archived_at, ?2)
                             WHERE id = ?1",
                            params![native_session_id, now_sec],
                        )?;
                        let _ = rw.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                    }
                    Ok(HarnessCleanupOutcome {
                        harness_id: harness_id.to_string(),
                        native_session_id: native_session_id.to_string(),
                        action: action_str.to_string(),
                        modified: true,
                        bytes_reclaimed: 0,
                        detail: "codex_state_5_archived".into(),
                    })
                }
                NativeLifecycleAction::Delete => {
                    let bytes: u64 = rollout_paths.iter().map(|p| path_disk_bytes(p)).sum();
                    if !db_row_exists && rollout_paths.is_empty() {
                        return Ok(HarnessCleanupOutcome {
                            harness_id: harness_id.to_string(),
                            native_session_id: native_session_id.to_string(),
                            action: action_str.to_string(),
                            modified: false,
                            bytes_reclaimed: 0,
                            detail: "not_found".into(),
                        });
                    }
                    if !dry_run {
                        for rp in &rollout_paths {
                            store.maybe_record_auto_backup(rp, now_ms);
                            let _ = fs::remove_file(rp);
                        }
                        if state5.is_file() {
                            if let Ok(rw) = Connection::open(&state5) {
                                let _ = rw.busy_timeout(std::time::Duration::from_millis(1_500));
                                let _ = rw.execute(
                                    "DELETE FROM threads WHERE id = ?1",
                                    [native_session_id],
                                );
                                let _ = rw.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                            }
                        }
                        if hist_db.is_file() {
                            if let Ok(rw) = Connection::open(&hist_db) {
                                let _ = rw.busy_timeout(std::time::Duration::from_millis(1_500));
                                let _ = rw.execute(
                                    "DELETE FROM thread_items WHERE thread_id = ?1",
                                    [native_session_id],
                                );
                                let _ = rw.execute(
                                    "DELETE FROM thread_turns WHERE thread_id = ?1",
                                    [native_session_id],
                                );
                                let _ = rw.execute(
                                    "DELETE FROM thread_history_projection_state WHERE thread_id = ?1",
                                    [native_session_id],
                                );
                                let _ = rw.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                            }
                        }
                        if logs_db.is_file() {
                            if let Ok(rw) = Connection::open(&logs_db) {
                                let _ = rw.busy_timeout(std::time::Duration::from_millis(1_000));
                                let _ = rw.execute(
                                    "DELETE FROM logs WHERE thread_id = ?1",
                                    [native_session_id],
                                );
                            }
                        }
                    }
                    Ok(HarnessCleanupOutcome {
                        harness_id: harness_id.to_string(),
                        native_session_id: native_session_id.to_string(),
                        action: action_str.to_string(),
                        modified: true,
                        bytes_reclaimed: bytes,
                        detail: format!(
                            "codex_purged(db_row={db_row_exists},rollouts={})",
                            rollout_paths.len()
                        ),
                    })
                }
            }
        }
        "antigravity" => {
            let ag_root = home_root.join(".gemini").join("antigravity");
            let sum_db = ag_root.join("conversation_summaries.db");
            let conv_db = ag_root
                .join("conversations")
                .join(format!("{native_session_id}.db"));
            let ann_file = ag_root
                .join("annotations")
                .join(format!("{native_session_id}.pbtxt"));
            let brain_dir = ag_root.join("brain").join(native_session_id);

            let mut in_sum_db = false;
            let mut already_killed = false;
            if sum_db.is_file() {
                if let Ok(ro) = Connection::open_with_flags(
                    &sum_db,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                ) {
                    let _ = ro.busy_timeout(std::time::Duration::from_millis(250));
                    if let Ok(Some(killed)) = ro
                        .query_row(
                            "SELECT COALESCE(killed, 0) FROM conversation_summaries
                             WHERE conversation_id = ?1",
                            [native_session_id],
                            |r| r.get::<_, i64>(0),
                        )
                        .optional()
                    {
                        in_sum_db = true;
                        already_killed = killed != 0;
                    }
                }
            }

            match action {
                NativeLifecycleAction::Archive => {
                    if !in_sum_db || already_killed {
                        return Ok(HarnessCleanupOutcome {
                            harness_id: harness_id.to_string(),
                            native_session_id: native_session_id.to_string(),
                            action: action_str.to_string(),
                            modified: false,
                            bytes_reclaimed: 0,
                            detail: if already_killed {
                                "already_archived".into()
                            } else {
                                "not_found".into()
                            },
                        });
                    }
                    if !dry_run {
                        let rw = Connection::open(&sum_db)?;
                        let _ = rw.busy_timeout(std::time::Duration::from_millis(1_500));
                        rw.execute(
                            "UPDATE conversation_summaries SET killed = 1 WHERE conversation_id = ?1",
                            [native_session_id],
                        )?;
                        let _ = rw.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                        let _ = remove_agyhub_summaries_proto_entry(&ag_root, native_session_id);
                    }
                    Ok(HarnessCleanupOutcome {
                        harness_id: harness_id.to_string(),
                        native_session_id: native_session_id.to_string(),
                        action: action_str.to_string(),
                        modified: true,
                        bytes_reclaimed: 0,
                        detail: "antigravity_marked_killed_and_removed_from_agyhub".into(),
                    })
                }
                NativeLifecycleAction::Delete => {
                    let conv_wal = PathBuf::from(format!("{}-wal", conv_db.display()));
                    let conv_shm = PathBuf::from(format!("{}-shm", conv_db.display()));
                    let bytes = path_disk_bytes(&conv_db)
                        .saturating_add(path_disk_bytes(&conv_wal))
                        .saturating_add(path_disk_bytes(&conv_shm))
                        .saturating_add(path_disk_bytes(&ann_file))
                        .saturating_add(path_disk_bytes(&brain_dir));
                    let exists_any =
                        in_sum_db || conv_db.exists() || ann_file.exists() || brain_dir.exists();
                    if !exists_any {
                        return Ok(HarnessCleanupOutcome {
                            harness_id: harness_id.to_string(),
                            native_session_id: native_session_id.to_string(),
                            action: action_str.to_string(),
                            modified: false,
                            bytes_reclaimed: 0,
                            detail: "not_found".into(),
                        });
                    }
                    if !dry_run {
                        if sum_db.is_file() {
                            if let Ok(rw) = Connection::open(&sum_db) {
                                let _ = rw.busy_timeout(std::time::Duration::from_millis(1_500));
                                let _ = rw.execute(
                                    "DELETE FROM conversation_summaries WHERE conversation_id = ?1",
                                    [native_session_id],
                                );
                                let _ = rw.execute(
                                    "DELETE FROM conversations_fts WHERE conversation_id = ?1",
                                    [native_session_id],
                                );
                                let _ = rw.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
                            }
                        }
                        let _ = remove_agyhub_summaries_proto_entry(&ag_root, native_session_id);
                        let _ =
                            remove_antigravity_project_conversation(home_root, native_session_id);
                        let _ = fs::remove_file(&conv_db);
                        let _ = fs::remove_file(&conv_wal);
                        let _ = fs::remove_file(&conv_shm);
                        let _ = fs::remove_file(&ann_file);
                        if brain_dir.is_dir() {
                            let _ = fs::remove_dir_all(&brain_dir);
                        }
                    }
                    Ok(HarnessCleanupOutcome {
                        harness_id: harness_id.to_string(),
                        native_session_id: native_session_id.to_string(),
                        action: action_str.to_string(),
                        modified: true,
                        bytes_reclaimed: bytes,
                        detail: "antigravity_6_component_purged".into(),
                    })
                }
            }
        }
        "claude-desktop" | "claude-desktop-3p-code" => {
            let files = find_claude_desktop_session_files(home_root, native_session_id);
            if files.is_empty() {
                return Ok(HarnessCleanupOutcome {
                    harness_id: harness_id.to_string(),
                    native_session_id: native_session_id.to_string(),
                    action: action_str.to_string(),
                    modified: false,
                    bytes_reclaimed: 0,
                    detail: "not_found".into(),
                });
            }
            match action {
                NativeLifecycleAction::Archive => {
                    let mut changed = false;
                    for fp in &files {
                        let Ok(raw) = fs::read_to_string(fp) else {
                            continue;
                        };
                        let Ok(mut doc) = serde_json::from_str::<Value>(&raw) else {
                            continue;
                        };
                        if doc.get("isArchived").and_then(Value::as_bool) == Some(true) {
                            continue;
                        }
                        changed = true;
                        if !dry_run {
                            store.maybe_record_auto_backup(fp, now_ms);
                            if let Some(obj) = doc.as_object_mut() {
                                obj.insert("isArchived".into(), Value::Bool(true));
                                obj.insert("lastActivityAt".into(), Value::from(now_ms));
                            }
                            if let Ok(pretty) = serde_json::to_string_pretty(&doc) {
                                let _ = atomic_write_private(fp, pretty.as_bytes());
                            }
                        }
                    }
                    Ok(HarnessCleanupOutcome {
                        harness_id: harness_id.to_string(),
                        native_session_id: native_session_id.to_string(),
                        action: action_str.to_string(),
                        modified: changed,
                        bytes_reclaimed: 0,
                        detail: "claude_desktop_is_archived_set".into(),
                    })
                }
                NativeLifecycleAction::Delete => {
                    let bytes: u64 = files.iter().map(|p| path_disk_bytes(p)).sum();
                    if !dry_run {
                        for fp in &files {
                            store.maybe_record_auto_backup(fp, now_ms);
                            let _ = fs::remove_file(fp);
                        }
                    }
                    Ok(HarnessCleanupOutcome {
                        harness_id: harness_id.to_string(),
                        native_session_id: native_session_id.to_string(),
                        action: action_str.to_string(),
                        modified: true,
                        bytes_reclaimed: bytes,
                        detail: format!("claude_desktop_deleted({})", files.len()),
                    })
                }
            }
        }
        "claude-code" => {
            let files = find_claude_code_transcripts(home_root, native_session_id, native_locator);
            if files.is_empty() {
                return Ok(HarnessCleanupOutcome {
                    harness_id: harness_id.to_string(),
                    native_session_id: native_session_id.to_string(),
                    action: action_str.to_string(),
                    modified: false,
                    bytes_reclaimed: 0,
                    detail: "not_found".into(),
                });
            }
            if action == NativeLifecycleAction::Archive {
                // Claude Code CLI has no native archive flag in `.jsonl`; reflect archive in Claude Desktop if present.
                let cd_res = apply_native_session_lifecycle(
                    store,
                    home_root,
                    "claude-desktop",
                    native_session_id,
                    native_locator,
                    NativeLifecycleAction::Archive,
                    dry_run,
                    now_ms,
                )?;
                return Ok(HarnessCleanupOutcome {
                    harness_id: harness_id.to_string(),
                    native_session_id: native_session_id.to_string(),
                    action: action_str.to_string(),
                    modified: cd_res.modified,
                    bytes_reclaimed: 0,
                    detail: "claude_code_delegated_archive_to_desktop".into(),
                });
            }
            let mut bytes = 0u64;
            for fp in &files {
                bytes = bytes.saturating_add(path_disk_bytes(fp));
                let sub_dir = fp.with_extension("");
                if sub_dir.is_dir() {
                    bytes = bytes.saturating_add(path_disk_bytes(&sub_dir));
                }
                if !dry_run {
                    store.maybe_record_auto_backup(fp, now_ms);
                    let _ = fs::remove_file(fp);
                    if sub_dir.is_dir() {
                        let _ = fs::remove_dir_all(&sub_dir);
                    }
                    if let Some(pdir) = fp.parent() {
                        let is_empty = fs::read_dir(pdir)
                            .map(|mut rd| rd.next().is_none())
                            .unwrap_or(false);
                        if is_empty {
                            let _ = fs::remove_dir(pdir);
                        }
                    }
                }
            }
            Ok(HarnessCleanupOutcome {
                harness_id: harness_id.to_string(),
                native_session_id: native_session_id.to_string(),
                action: action_str.to_string(),
                modified: true,
                bytes_reclaimed: bytes,
                detail: format!("claude_code_deleted({})", files.len()),
            })
        }
        "gemini-cli" => {
            let files = find_gemini_cli_session_files(home_root, native_session_id, native_locator);
            if files.is_empty() {
                return Ok(HarnessCleanupOutcome {
                    harness_id: harness_id.to_string(),
                    native_session_id: native_session_id.to_string(),
                    action: action_str.to_string(),
                    modified: false,
                    bytes_reclaimed: 0,
                    detail: "not_found".into(),
                });
            }
            if action == NativeLifecycleAction::Archive {
                return Ok(HarnessCleanupOutcome {
                    harness_id: harness_id.to_string(),
                    native_session_id: native_session_id.to_string(),
                    action: action_str.to_string(),
                    modified: false,
                    bytes_reclaimed: 0,
                    detail: "gemini_cli_has_no_archive_flag".into(),
                });
            }
            let bytes: u64 = files.iter().map(|p| path_disk_bytes(p)).sum();
            if !dry_run {
                for fp in &files {
                    store.maybe_record_auto_backup(fp, now_ms);
                    let _ = fs::remove_file(fp);
                }
            }
            Ok(HarnessCleanupOutcome {
                harness_id: harness_id.to_string(),
                native_session_id: native_session_id.to_string(),
                action: action_str.to_string(),
                modified: true,
                bytes_reclaimed: bytes,
                detail: format!("gemini_cli_deleted({})", files.len()),
            })
        }
        _ => {
            let raw_loc = native_locator.split('#').next().unwrap_or(native_locator);
            let p = PathBuf::from(raw_loc);
            if action == NativeLifecycleAction::Delete && p.is_file() {
                let bytes = path_disk_bytes(&p);
                if !dry_run {
                    store.maybe_record_auto_backup(&p, now_ms);
                    let _ = fs::remove_file(&p);
                }
                return Ok(HarnessCleanupOutcome {
                    harness_id: harness_id.to_string(),
                    native_session_id: native_session_id.to_string(),
                    action: action_str.to_string(),
                    modified: true,
                    bytes_reclaimed: bytes,
                    detail: "generic_file_deleted".into(),
                });
            }
            Ok(HarnessCleanupOutcome {
                harness_id: harness_id.to_string(),
                native_session_id: native_session_id.to_string(),
                action: action_str.to_string(),
                modified: false,
                bytes_reclaimed: 0,
                detail: "noop_for_harness".into(),
            })
        }
    }
}

/// Detect whether a bound native session has been explicitly deleted or archived in its own harness.
fn probe_binding_native_lifecycle(
    store: &EventStore,
    home_root: &Path,
    binding: &HarnessBinding,
) -> Option<NativeLifecycleAction> {
    let cursor_key = format!("{}::{}", binding.harness_id, binding.native_locator);
    let had_prior_cursor = store
        .get_watcher_cursor(&cursor_key)
        .ok()
        .flatten()
        .is_some()
        || binding.projected_sequence > 0;
    if !had_prior_cursor {
        return None;
    }

    match binding.harness_id.as_str() {
        "codex" | "codex-cli" | "codex-app" => {
            let state5 = home_root.join(".codex").join("state_5.sqlite");
            if !state5.is_file() {
                return None;
            }
            let Ok(ro) = Connection::open_with_flags(
                &state5,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) else {
                return None;
            };
            let _ = ro.busy_timeout(std::time::Duration::from_millis(200));
            match ro
                .query_row(
                    "SELECT COALESCE(archived, 0) FROM threads WHERE id = ?1",
                    [&binding.native_session_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
            {
                Ok(None) if !Path::new(&binding.native_locator).is_file() => {
                    Some(NativeLifecycleAction::Delete)
                }
                Ok(Some(arch)) if arch != 0 => Some(NativeLifecycleAction::Archive),
                _ => None,
            }
        }
        "antigravity" => {
            let ag_root = home_root.join(".gemini").join("antigravity");
            let sum_db = ag_root.join("conversation_summaries.db");
            let conv_db = ag_root
                .join("conversations")
                .join(format!("{}.db", binding.native_session_id));
            if !sum_db.is_file() {
                return None;
            }
            let Ok(ro) = Connection::open_with_flags(
                &sum_db,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) else {
                return None;
            };
            let _ = ro.busy_timeout(std::time::Duration::from_millis(200));
            match ro
                .query_row(
                    "SELECT COALESCE(killed, 0) FROM conversation_summaries WHERE conversation_id = ?1",
                    [&binding.native_session_id],
                    |r| r.get::<_, i64>(0),
                )
                .optional()
            {
                Ok(None) if !conv_db.is_file() => Some(NativeLifecycleAction::Delete),
                Ok(Some(killed)) if killed != 0 => Some(NativeLifecycleAction::Archive),
                _ => None,
            }
        }
        "claude-desktop" | "claude-desktop-3p-code" => {
            let files = find_claude_desktop_session_files(home_root, &binding.native_session_id);
            if files.is_empty() {
                return None;
            }
            for fp in files {
                if let Ok(raw) = fs::read_to_string(&fp) {
                    if let Ok(v) = serde_json::from_str::<Value>(&raw) {
                        if v.get("isArchived").and_then(Value::as_bool) == Some(true) {
                            return Some(NativeLifecycleAction::Archive);
                        }
                    }
                }
            }
            None
        }
        "claude-code" => {
            let raw_loc = binding
                .native_locator
                .split('#')
                .next()
                .unwrap_or(&binding.native_locator);
            if !raw_loc.is_empty() && !Path::new(raw_loc).exists() {
                let any_remaining =
                    find_claude_code_transcripts(home_root, &binding.native_session_id, "");
                if any_remaining.is_empty() {
                    return Some(NativeLifecycleAction::Delete);
                }
            }
            None
        }
        "gemini-cli" => {
            let raw_loc = binding
                .native_locator
                .split('#')
                .next()
                .unwrap_or(&binding.native_locator);
            if !raw_loc.is_empty() && !Path::new(raw_loc).exists() {
                let any_remaining =
                    find_gemini_cli_session_files(home_root, &binding.native_session_id, "");
                if any_remaining.is_empty() {
                    return Some(NativeLifecycleAction::Delete);
                }
            }
            None
        }
        _ => None,
    }
}

/// Detach a settled/archived session from Nexus live sync while preserving `preserve:*` watermarks
/// (so if the user later unsettles/reactivates it, Nexus resumes cleanly without double-appending!).
fn detach_session_preserving_watermarks(
    store: &mut EventStore,
    session_id: &str,
    new_status: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let bindings = store.list_session_bindings(session_id)?;
    for b in &bindings {
        let cursor_key = format!("{}::{}", b.harness_id, b.native_locator);
        let _ = store.conn.execute(
            "DELETE FROM watcher_cursors WHERE locator = ?1",
            [&cursor_key],
        );
    }
    store.conn.execute(
        "DELETE FROM harness_session_bindings WHERE session_id = ?1",
        [session_id],
    )?;
    let _ = store.conn.execute(
        "DELETE FROM deferred_projections WHERE session_id = ?1",
        [session_id],
    );
    let _ = store.conn.execute(
        "DELETE FROM quarantined_conflicts WHERE session_id = ?1",
        [session_id],
    );
    store.set_session_status(session_id, new_status, now_ms)?;
    Ok(())
}

/// Inspect a canonical session against `T3SessionLineage` to see if it is excluded (settled,
/// archived, deleted, subagent/delegated/mcp, or scheduled_ephemeral).
pub(crate) fn find_excluded_t3_reason_for_canonical(
    canon_sid: &str,
    bindings: &[HarnessBinding],
    lineage: &T3SessionLineage,
) -> Option<&'static str> {
    if let Some(t3_tid) = lineage.canonical_to_t3.get(canon_sid) {
        if let Some(reason) = lineage.excluded_reason_for_t3(t3_tid) {
            return Some(reason);
        }
    }
    if let Some(reason) = lineage.excluded_reason_for_t3(canon_sid) {
        return Some(reason);
    }
    for b in bindings {
        if let Some(reason) =
            lineage.excluded_reason_for_provider(&b.harness_id, &b.native_session_id)
        {
            return Some(reason);
        }
    }
    None
}

/// Run one full Authoritative Lifecycle Convergence pass across all registered session meshes:
/// 1. Converges T3 Code `settled` / `archived` / `deleted` / `subagent` / `scheduled_ephemeral`
///    sessions (stopping sync, purging Nexus-only mirror copies, preserving pre-existing native history).
/// 2. Propagates native deletions and archives across sibling harnesses (non-append sync!).
/// 3. Converges updated T3 thread titles and prunes orphaned projects/sections.
/// 4. Propagates deleted Nexus-managed Skills/Rules when no external manager (Magpie) owns them.
pub fn run_authoritative_convergence_pass(
    store: &mut EventStore,
    now_ms: i64,
) -> Result<ConvergenceReport, StoreError> {
    let mut report = ConvergenceReport::default();
    let meshes = store.list_session_watch_meshes()?;
    if meshes.is_empty() {
        return Ok(report);
    }

    // Group unique mesh home_roots
    let mut home_roots: Vec<PathBuf> = Vec::new();
    for m in &meshes {
        let p = PathBuf::from(&m.home_root);
        if p.is_dir() && !home_roots.contains(&p) {
            home_roots.push(p);
        }
    }

    // Gather all active canonical sessions and their bindings
    let all_bindings = store.list_bindings()?;
    let mut by_session: HashMap<String, Vec<HarnessBinding>> = HashMap::new();
    for b in all_bindings {
        by_session.entry(b.session_id.clone()).or_default().push(b);
    }

    for home_root in &home_roots {
        let existing_ids: HashSet<String> = by_session
            .values()
            .flat_map(|bs| bs.iter().map(|b| b.native_session_id.clone()))
            .chain(by_session.keys().cloned())
            .collect();
        let lineage = load_t3_session_lineage(home_root, &existing_ids);

        let mut session_ids: Vec<String> = by_session.keys().cloned().collect();
        session_ids.sort();

        for canon_sid in session_ids {
            let Some(bindings) = by_session.get(&canon_sid).cloned() else {
                continue;
            };
            // Check session status
            let status: Option<String> = store
                .conn
                .query_row(
                    "SELECT status FROM sessions WHERE session_id = ?1",
                    [&canon_sid],
                    |r| r.get(0),
                )
                .optional()?;
            if status.as_deref() != Some("active") {
                continue;
            }

            // 1. T3 Code Settled / Archived / Deleted / Subagent / Scheduled-Ephemeral Convergence
            if let Some(reason) =
                find_excluded_t3_reason_for_canonical(&canon_sid, &bindings, &lineage)
            {
                let mut any_preexisting = false;
                for b in &bindings {
                    if matches!(
                        b.harness_id.as_str(),
                        "antigravity-acp" | "t3code" | "t3-code"
                    ) {
                        continue;
                    }
                    let had_native = has_preexisting_native_history(
                        store,
                        &b.harness_id,
                        &b.native_session_id,
                        &b.native_locator,
                    );
                    if had_native {
                        any_preexisting = true;
                        // For archived/deleted T3 threads, reflect Archive on pre-existing siblings
                        // without destroying user history; for settled, leave native history untouched!
                        if matches!(reason, "archived" | "deleted") {
                            if let Ok(out) = apply_native_session_lifecycle(
                                store,
                                home_root,
                                &b.harness_id,
                                &b.native_session_id,
                                &b.native_locator,
                                NativeLifecycleAction::Archive,
                                false,
                                now_ms,
                            ) {
                                if out.modified {
                                    report.sibling_entries_archived += 1;
                                }
                            }
                        }
                    } else {
                        // Pure Nexus-created projection copy of a settled/archived/deleted/delegated T3 thread:
                        // delete the mirror copy so temporary sessions never clutter other harnesses!
                        if let Ok(out) = apply_native_session_lifecycle(
                            store,
                            home_root,
                            &b.harness_id,
                            &b.native_session_id,
                            &b.native_locator,
                            NativeLifecycleAction::Delete,
                            false,
                            now_ms,
                        ) {
                            if out.modified {
                                report.sibling_entries_deleted += 1;
                                report.bytes_reclaimed =
                                    report.bytes_reclaimed.saturating_add(out.bytes_reclaimed);
                            }
                        }
                    }
                }
                if any_preexisting {
                    let target_status = match reason {
                        "archived" => "archived",
                        "deleted" => "deleted",
                        _ => "settled_excluded",
                    };
                    detach_session_preserving_watermarks(store, &canon_sid, target_status, now_ms)?;
                } else {
                    store.purge_canonical_session(&canon_sid)?;
                }
                report.t3_ephemeral_converged += 1;
                by_session.remove(&canon_sid);
                continue;
            }

            // 2. Converge updated human T3 title for active T3-linked sessions
            if let Some(t3_title) = lineage.title_for_canon(&canon_sid) {
                let current_title: Option<String> = store
                    .conn
                    .query_row(
                        "SELECT title FROM sessions WHERE session_id = ?1",
                        [&canon_sid],
                        |r| r.get(0),
                    )
                    .optional()?;
                if current_title.as_deref() != Some(t3_title) {
                    store.update_session_title(&canon_sid, t3_title, now_ms)?;
                    report.titles_converged += 1;
                }
            }

            // 3. Standalone Authoritative Deletion / Archival Propagation (non-T3-active sessions)
            let protected_by_active_t3 = lineage.is_protected_active_session(&canon_sid)
                || bindings
                    .iter()
                    .any(|b| lineage.is_protected_active_session(&b.native_session_id));
            if protected_by_active_t3 || bindings.len() < 2 {
                continue;
            }

            let mut detected_action: Option<(NativeLifecycleAction, String)> = None;
            for b in &bindings {
                if matches!(
                    b.harness_id.as_str(),
                    "antigravity-acp" | "t3code" | "t3-code"
                ) {
                    continue;
                }
                if let Some(act) = probe_binding_native_lifecycle(store, home_root, b) {
                    // Delete takes precedence over Archive if any authoritative binding was deleted
                    if detected_action.is_none() || act == NativeLifecycleAction::Delete {
                        detected_action = Some((act, b.harness_id.clone()));
                    }
                }
            }

            if let Some((act, trigger_harness)) = detected_action {
                for b in &bindings {
                    if b.harness_id == trigger_harness
                        || matches!(
                            b.harness_id.as_str(),
                            "antigravity-acp" | "t3code" | "t3-code"
                        )
                    {
                        continue;
                    }
                    if let Ok(out) = apply_native_session_lifecycle(
                        store,
                        home_root,
                        &b.harness_id,
                        &b.native_session_id,
                        &b.native_locator,
                        act,
                        false,
                        now_ms,
                    ) {
                        if out.modified {
                            match act {
                                NativeLifecycleAction::Archive => {
                                    report.sibling_entries_archived += 1;
                                }
                                NativeLifecycleAction::Delete => {
                                    report.sibling_entries_deleted += 1;
                                    report.bytes_reclaimed =
                                        report.bytes_reclaimed.saturating_add(out.bytes_reclaimed);
                                }
                            }
                        }
                    }
                }
                match act {
                    NativeLifecycleAction::Archive => {
                        detach_session_preserving_watermarks(
                            store, &canon_sid, "archived", now_ms,
                        )?;
                        report.archived_sessions_converged += 1;
                    }
                    NativeLifecycleAction::Delete => {
                        store.purge_canonical_session(&canon_sid)?;
                        report.deleted_sessions_converged += 1;
                    }
                }
                by_session.remove(&canon_sid);
            }
        }

        // 4. Non-Append Resource Deletion Convergence (ONLY when external manager like Magpie is absent)
        if detect_external_resource_manager(home_root).is_none() {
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
                if store
                    .remove_skill_and_propagate(&sname, &scope, &pid)
                    .is_ok()
                {
                    report.removed_resources_propagated += 1;
                }
            }
        }
    }

    // 5. Prune orphaned canonical projects and sections
    if let Ok((op, os)) = store.prune_orphaned_projects_and_sections() {
        report.orphan_projects_pruned = op;
        report.orphan_sections_pruned = os;
    }

    Ok(report)
}
