//! Controlled, idempotent, dry-run-by-default repair tool for host Codex & Antigravity registries.
//!
//! Specifically targets the dual-layer drift classes identified in the cross-harness audit:
//! 1. **Codex (`state_5.sqlite` + `.codex-global-state.sqlite`)**:
//!    - Prunes empty-root orphan projects (`roots = []` with 0 threads).
//!    - Deduplicates alias/duplicate projects pointing to the same canonical workspace root,
//!      preferring `project_idempotency_keys`-registered projects and reassigning `threads.project_id`.
//!    - Backfills missing `project_idempotency_keys` and `.codex-global-state.sqlite` entries
//!      (`local-projects`, `app-server-project-id-by-legacy-project-id-by-host`, `project-order`,
//!      `unified-sidebar-project-order-v1`).
//!    - Prunes dead `codex:thread:local:<missing>` links in `sidebar-custom-sections-v3` and
//!      dead thread IDs in `thread-project-assignments`.
//! 2. **Antigravity (`~/.gemini/antigravity/annotations/*.pbtxt` + `~/.gemini/config/projects/*.json` + `~/.gemini/config/config.json`)**:
//!    - Strips polluted `tags: "section:<uuid>"` lines (`ER-009`) while preserving all real tags/flags.
//!    - Deduplicates same-URI `~/.gemini/config/projects/*.json` files, merging conversation lists
//!      into the winner and updating `app_storage.json` + `conversation_summaries.db`.
//!    - Backfills missing `~/.gemini/config/config.json::conversationGroups.groups` entries from
//!      canonical `section_groups` / `section_memberships` when a canonical store is provided.

use crate::adapters::{
    atomic_write_private, is_valid_uuid, normalize_workspace_alias_path,
    sync_codex_global_state_project_and_section,
};
use crate::antigravity_native::{
    decode_antigravity_file_uri, upsert_antigravity_conversation_group_member,
};
use crate::runtime_guards::{GuiProcessProbe, OsGuiProcessProbe};
use crate::store::{EventStore, StoreError};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegistryRepairOptions {
    /// When `false` (default), strictly read-only dry-run reporting planned actions.
    pub apply: bool,
    /// When `true`, allow `--apply` even if a target desktop GUI process is currently running.
    pub force: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CodexRepairSummary {
    pub state_5_present: bool,
    pub global_state_present: bool,
    pub skipped_gui_running: bool,
    pub empty_root_projects_pruned: usize,
    pub duplicate_projects_merged: usize,
    pub threads_reassigned: usize,
    pub idempotency_keys_backfilled: usize,
    pub global_state_projects_synced: usize,
    pub dead_section_links_pruned: usize,
    pub dead_thread_assignments_pruned: usize,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AntigravityRepairSummary {
    pub annotations_scanned: usize,
    pub polluted_uuid_tags_stripped: usize,
    pub duplicate_project_files_merged: usize,
    pub conversation_groups_backfilled: usize,
    pub skipped_gui_running: bool,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegistryRepairReport {
    pub dry_run: bool,
    pub home_root: String,
    pub codex: CodexRepairSummary,
    pub antigravity: AntigravityRepairSummary,
}

pub fn repair_registries(
    home_root: &Path,
    canonical_store: Option<&EventStore>,
    options: &RegistryRepairOptions,
    now_ms: i64,
) -> Result<RegistryRepairReport, StoreError> {
    repair_registries_with_probe(
        home_root,
        canonical_store,
        options,
        now_ms,
        &OsGuiProcessProbe,
    )
}

pub fn repair_registries_with_probe(
    home_root: &Path,
    canonical_store: Option<&EventStore>,
    options: &RegistryRepairOptions,
    now_ms: i64,
    gui_probe: &dyn GuiProcessProbe,
) -> Result<RegistryRepairReport, StoreError> {
    let mut report = RegistryRepairReport {
        dry_run: !options.apply,
        home_root: home_root.to_string_lossy().into_owned(),
        ..Default::default()
    };

    repair_codex_registries(home_root, options, now_ms, gui_probe, &mut report.codex)?;
    repair_antigravity_registries(
        home_root,
        canonical_store,
        options,
        gui_probe,
        &mut report.antigravity,
    )?;

    Ok(report)
}

fn repair_codex_registries(
    home_root: &Path,
    options: &RegistryRepairOptions,
    now_ms: i64,
    gui_probe: &dyn GuiProcessProbe,
    out: &mut CodexRepairSummary,
) -> Result<(), StoreError> {
    let codex_home = home_root.join(".codex");
    let state5 = codex_home.join("state_5.sqlite");
    let global_state = codex_home.join(".codex-global-state.sqlite");
    out.state_5_present = state5.is_file();
    out.global_state_present = global_state.is_file();

    if !out.state_5_present {
        return Ok(());
    }

    if options.apply && !options.force && gui_probe.is_gui_running("codex") {
        out.skipped_gui_running = true;
        out.actions
            .push("skipped_codex_apply:gui_running(use --force or close Codex/ChatGPT)".into());
        return Ok(());
    }

    let open_flags = if options.apply {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
    };
    let mut conn = Connection::open_with_flags(&state5, open_flags)?;
    conn.busy_timeout(std::time::Duration::from_millis(1_500))?;

    let has_projects: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='projects'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    let has_roots: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='project_roots'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    let has_idem: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='project_idempotency_keys'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    let has_threads: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='threads'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);

    if !has_projects || !has_roots {
        return Ok(());
    }

    // Collect live thread IDs and thread counts per project_id
    let mut live_thread_ids: HashSet<String> = HashSet::new();
    let mut thread_counts: HashMap<String, usize> = HashMap::new();
    if has_threads {
        let mut stmt = conn.prepare("SELECT id, COALESCE(project_id, '') FROM threads")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (tid, pid) = row?;
            live_thread_ids.insert(tid);
            if !pid.is_empty() {
                *thread_counts.entry(pid).or_insert(0) += 1;
            }
        }
    }

    // Collect existing projects, roots, and idempotency keys (exact real Codex state_5 DDL)
    let mut projects: Vec<(String, String, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, COALESCE(name, ''), COALESCE(created_at_ms, 0) FROM projects ORDER BY position ASC, created_at_ms ASC, id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)?,
            ))
        })?;
        for row in rows {
            projects.push(row?);
        }
    }

    let mut roots_by_proj: HashMap<String, Vec<String>> = HashMap::new();
    {
        let mut stmt =
            conn.prepare("SELECT project_id, path FROM project_roots ORDER BY position ASC")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (pid, rpath) = row?;
            roots_by_proj.entry(pid).or_default().push(rpath);
        }
    }

    let mut idem_by_proj: HashMap<String, String> = HashMap::new();
    if has_idem {
        let mut stmt = conn.prepare("SELECT project_id, key FROM project_idempotency_keys")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (pid, key) = row?;
            idem_by_proj.entry(pid).or_insert(key);
        }
    }

    // 1. Identify empty-root projects (0 roots & 0 threads)
    let mut empty_proj_ids: Vec<String> = Vec::new();
    // 2. Group projects with roots by normalized primary root path for deduplication
    let mut by_norm_root: BTreeMap<String, Vec<String>> = BTreeMap::new();
    for (pid, _name, _created) in &projects {
        let roots = roots_by_proj.get(pid).cloned().unwrap_or_default();
        if roots.is_empty() {
            if *thread_counts.get(pid).unwrap_or(&0) == 0 {
                empty_proj_ids.push(pid.clone());
            }
            continue;
        }
        let norm = normalize_workspace_alias_path(&roots[0]);
        if !norm.is_empty() {
            by_norm_root.entry(norm).or_default().push(pid.clone());
        }
    }

    let mut merges: Vec<(String, String, String)> = Vec::new(); // (loser_pid, winner_pid, norm_root)
    let mut winners: Vec<(String, String, String)> = Vec::new(); // (winner_pid, norm_root, name)
    let proj_names: HashMap<String, String> = projects
        .iter()
        .map(|(id, name, _)| (id.clone(), name.clone()))
        .collect();
    let proj_created: HashMap<String, i64> = projects
        .iter()
        .map(|(id, _, created)| (id.clone(), *created))
        .collect();

    for (norm_root, mut pids) in by_norm_root {
        pids.sort_by(|a, b| {
            let a_idem = idem_by_proj.contains_key(a);
            let b_idem = idem_by_proj.contains_key(b);
            let a_cnt = *thread_counts.get(a).unwrap_or(&0);
            let b_cnt = *thread_counts.get(b).unwrap_or(&0);
            let a_cr = *proj_created.get(a).unwrap_or(&i64::MAX);
            let b_cr = *proj_created.get(b).unwrap_or(&i64::MAX);
            b_idem
                .cmp(&a_idem)
                .then_with(|| b_cnt.cmp(&a_cnt))
                .then_with(|| a_cr.cmp(&b_cr))
                .then_with(|| a.cmp(b))
        });
        let winner = pids[0].clone();
        let wname = proj_names
            .get(&winner)
            .cloned()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| {
                Path::new(&norm_root)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .unwrap_or("workspace")
                    .to_string()
            });
        winners.push((winner.clone(), norm_root.clone(), wname));
        for loser in pids.into_iter().skip(1) {
            merges.push((loser, winner.clone(), norm_root.clone()));
        }
    }

    // Apply or report state_5.sqlite changes inside one IMMEDIATE transaction
    if options.apply {
        let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        for pid in &empty_proj_ids {
            if has_idem {
                tx.execute(
                    "DELETE FROM project_idempotency_keys WHERE project_id = ?1",
                    [pid],
                )?;
            }
            tx.execute("DELETE FROM project_roots WHERE project_id = ?1", [pid])?;
            tx.execute("DELETE FROM projects WHERE id = ?1", [pid])?;
            out.empty_root_projects_pruned += 1;
            out.actions.push(format!("codex:prune_empty_project:{pid}"));
        }
        for (loser, winner, norm_root) in &merges {
            if has_threads {
                let reassigned = tx.execute(
                    "UPDATE threads SET project_id = ?1 WHERE project_id = ?2",
                    params![winner, loser],
                )?;
                out.threads_reassigned += reassigned;
            }
            if has_idem {
                tx.execute(
                    "DELETE FROM project_idempotency_keys WHERE project_id = ?1",
                    [loser],
                )?;
            }
            tx.execute("DELETE FROM project_roots WHERE project_id = ?1", [loser])?;
            tx.execute("DELETE FROM projects WHERE id = ?1", [loser])?;
            out.duplicate_projects_merged += 1;
            out.actions.push(format!(
                "codex:merge_duplicate_project:{loser}->{winner}({norm_root})"
            ));
        }
        if has_idem {
            for (winner, norm_root, _) in &winners {
                if !idem_by_proj.contains_key(winner) {
                    let idem_key = format!("local-project:nexus:{winner}");
                    let inserted = tx.execute(
                        "INSERT OR IGNORE INTO project_idempotency_keys(key, project_id, created_at_ms)
                         VALUES (?1, ?2, ?3)",
                        params![&idem_key, winner, now_ms],
                    )?;
                    if inserted > 0 {
                        out.idempotency_keys_backfilled += 1;
                        out.actions.push(format!(
                            "codex:backfill_idempotency_key:{winner}({norm_root})"
                        ));
                    }
                }
            }
        }
        tx.commit()?;
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    } else {
        for pid in &empty_proj_ids {
            out.empty_root_projects_pruned += 1;
            out.actions
                .push(format!("[dry-run] codex:prune_empty_project:{pid}"));
        }
        for (loser, winner, norm_root) in &merges {
            out.duplicate_projects_merged += 1;
            out.threads_reassigned += *thread_counts.get(loser).unwrap_or(&0);
            out.actions.push(format!(
                "[dry-run] codex:merge_duplicate_project:{loser}->{winner}({norm_root})"
            ));
        }
        if has_idem {
            for (winner, norm_root, _) in &winners {
                if !idem_by_proj.contains_key(winner) {
                    out.idempotency_keys_backfilled += 1;
                    out.actions.push(format!(
                        "[dry-run] codex:backfill_idempotency_key:{winner}({norm_root})"
                    ));
                }
            }
        }
    }

    // 3. Inspect / repair `.codex-global-state.sqlite` dual-layer consistency
    if global_state.is_file() {
        let gflags = if options.apply {
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX
        } else {
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX
        };
        let mut gconn = Connection::open_with_flags(&global_state, gflags)?;
        gconn.busy_timeout(std::time::Duration::from_millis(1_500))?;

        let has_settings: bool = gconn
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='settings'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if has_settings {
            // Check which winners are missing from `app-server-project-id-by-legacy-project-id-by-host`
            let mapped_app_ids: HashSet<String> = gconn
                .query_row(
                    "SELECT value FROM settings WHERE scope='global' AND key='app-server-project-id-by-legacy-project-id-by-host'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .map(|v| {
                    let mut ids = HashSet::new();
                    if let Some(hosts) = v.as_object() {
                        for host_map in hosts.values() {
                            if let Some(m) = host_map.as_object() {
                                for app_id in m.values().filter_map(Value::as_str) {
                                    ids.insert(app_id.to_string());
                                }
                            }
                        }
                    }
                    ids
                })
                .unwrap_or_default();

            let missing_global_projects: Vec<(String, String, String)> = winners
                .iter()
                .filter(|(pid, _, _)| !mapped_app_ids.contains(pid))
                .cloned()
                .collect();

            // Inspect dead thread links in `sidebar-custom-sections-v3` and `thread-project-assignments`
            let sec_scopes: Vec<(String, String)> = {
                let mut stmt = gconn.prepare(
                    "SELECT scope, value FROM settings
                     WHERE scope LIKE 'electron-owner-atoms:%'
                       AND key = 'sidebar-custom-sections-v3'",
                )?;
                let collected: Vec<(String, String)> = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .filter_map(Result::ok)
                    .collect();
                collected
            };
            let tpa_raw: Option<String> = gconn
                .query_row(
                    "SELECT value FROM settings WHERE scope='global' AND key='thread-project-assignments'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;

            let mut updated_sec_scopes: Vec<(String, String)> = Vec::new();
            for (sc, raw) in &sec_scopes {
                let Ok(mut root) = serde_json::from_str::<Value>(raw) else {
                    continue;
                };
                let mut scope_changed = false;
                if let Some(accounts) = root.as_object_mut() {
                    for acct_val in accounts.values_mut() {
                        if let Some(secs) =
                            acct_val.get_mut("sections").and_then(Value::as_array_mut)
                        {
                            for sec in secs.iter_mut() {
                                if let Some(keys) =
                                    sec.get_mut("itemKeys").and_then(Value::as_array_mut)
                                {
                                    let before = keys.len();
                                    keys.retain(|k| {
                                        let Some(ks) = k.as_str() else {
                                            return true;
                                        };
                                        if let Some(tid) = ks.strip_prefix("codex:thread:local:") {
                                            live_thread_ids.contains(tid)
                                        } else {
                                            true
                                        }
                                    });
                                    let removed = before.saturating_sub(keys.len());
                                    if removed > 0 {
                                        out.dead_section_links_pruned += removed;
                                        scope_changed = true;
                                    }
                                }
                            }
                        }
                    }
                }
                if scope_changed {
                    out.actions.push(format!(
                        "{}codex:prune_dead_sidebar_section_links:{sc}",
                        if options.apply { "" } else { "[dry-run] " }
                    ));
                    updated_sec_scopes.push((sc.clone(), serde_json::to_string(&root).unwrap()));
                }
            }

            let mut updated_tpa: Option<String> = None;
            if let Some(raw) = &tpa_raw {
                if let Ok(mut tpa_val) = serde_json::from_str::<Value>(raw) {
                    if let Some(obj) = tpa_val.as_object_mut() {
                        let before = obj.len();
                        obj.retain(|tid, _| live_thread_ids.contains(tid));
                        let removed = before.saturating_sub(obj.len());
                        if removed > 0 {
                            out.dead_thread_assignments_pruned += removed;
                            out.actions.push(format!(
                                "{}codex:prune_dead_thread_project_assignments:{removed}",
                                if options.apply { "" } else { "[dry-run] " }
                            ));
                            updated_tpa = Some(serde_json::to_string(&tpa_val).unwrap());
                        }
                    }
                }
            }

            if options.apply {
                if !updated_sec_scopes.is_empty() || updated_tpa.is_some() {
                    let tx = gconn.transaction_with_behavior(TransactionBehavior::Immediate)?;
                    for (sc, val) in updated_sec_scopes {
                        tx.execute(
                            "UPDATE settings SET value = ?1 WHERE scope = ?2 AND key = 'sidebar-custom-sections-v3'",
                            params![val, sc],
                        )?;
                    }
                    if let Some(val) = updated_tpa {
                        tx.execute(
                            "UPDATE settings SET value = ?1 WHERE scope = 'global' AND key = 'thread-project-assignments'",
                            params![val],
                        )?;
                    }
                    tx.commit()?;
                }
                drop(gconn);
                for (winner, norm_root, wname) in &missing_global_projects {
                    let legacy_id = format!("nexus-{winner}");
                    sync_codex_global_state_project_and_section(
                        &codex_home,
                        "",
                        Some((winner, &legacy_id, wname, norm_root, now_ms, now_ms)),
                        None,
                    )?;
                    out.global_state_projects_synced += 1;
                    out.actions.push(format!(
                        "codex:backfill_global_state_project:{winner}({norm_root})"
                    ));
                }
            } else {
                for (winner, norm_root, _) in &missing_global_projects {
                    out.global_state_projects_synced += 1;
                    out.actions.push(format!(
                        "[dry-run] codex:backfill_global_state_project:{winner}({norm_root})"
                    ));
                }
            }
        }
    }

    Ok(())
}

fn repair_antigravity_registries(
    home_root: &Path,
    canonical_store: Option<&EventStore>,
    options: &RegistryRepairOptions,
    gui_probe: &dyn GuiProcessProbe,
    out: &mut AntigravityRepairSummary,
) -> Result<(), StoreError> {
    let gemini_home = home_root.join(".gemini");
    let ag_root = gemini_home.join("antigravity");
    if !gemini_home.is_dir() && !ag_root.is_dir() {
        return Ok(());
    }

    if options.apply && !options.force && gui_probe.is_gui_running("antigravity") {
        out.skipped_gui_running = true;
        out.actions
            .push("skipped_antigravity_apply:gui_running(use --force or close Antigravity)".into());
        return Ok(());
    }

    // 1. Strip polluted `tags: "section:<uuid>"` lines from `annotations/*.pbtxt` (`ER-009`)
    let ann_dir = ag_root.join("annotations");
    if ann_dir.is_dir() {
        if let Ok(entries) = fs::read_dir(&ann_dir) {
            let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            paths.sort();
            for p in paths {
                if p.extension().and_then(|e| e.to_str()) != Some("pbtxt") {
                    continue;
                }
                out.annotations_scanned += 1;
                let Ok(raw) = fs::read_to_string(&p) else {
                    continue;
                };
                let (cleaned, removed_here) = strip_uuid_section_tags_from_pbtxt(&raw);
                if removed_here > 0 {
                    out.polluted_uuid_tags_stripped += removed_here;
                    let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                    out.actions.push(format!(
                        "{}antigravity:strip_uuid_section_tags:{fname}(count={removed_here})",
                        if options.apply { "" } else { "[dry-run] " }
                    ));
                    if options.apply {
                        atomic_write_private(&p, cleaned.as_bytes())?;
                    }
                }
            }
        }
    }

    // 2. Deduplicate same-URI `~/.gemini/config/projects/*.json`
    let proj_dir = gemini_home.join("config").join("projects");
    if proj_dir.is_dir() {
        let mut by_norm_uri: BTreeMap<String, Vec<(String, PathBuf, Value, usize)>> =
            BTreeMap::new();
        if let Ok(entries) = fs::read_dir(&proj_dir) {
            let mut paths: Vec<PathBuf> = entries.flatten().map(|e| e.path()).collect();
            paths.sort();
            for p in paths {
                if p.extension().and_then(|e| e.to_str()) != Some("json") {
                    continue;
                }
                let Some(stem) = p.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Ok(raw) = fs::read_to_string(&p) else {
                    continue;
                };
                let Ok(doc) = serde_json::from_str::<Value>(&raw) else {
                    continue;
                };
                let primary_uri = doc
                    .get("projectResources")
                    .and_then(|v| v.get("resources"))
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|r| r.get("folderUri"))
                    .and_then(Value::as_str)
                    .unwrap_or("");
                if primary_uri.is_empty() {
                    continue;
                }
                let decoded = decode_antigravity_file_uri(primary_uri).unwrap_or_default();
                let norm = normalize_workspace_alias_path(&decoded);
                if norm.is_empty() {
                    continue;
                }
                let conv_cnt = doc
                    .get("projectConversations")
                    .and_then(|v| v.get("conversations"))
                    .and_then(Value::as_array)
                    .map(Vec::len)
                    .unwrap_or(0);
                by_norm_uri
                    .entry(norm)
                    .or_default()
                    .push((stem.to_string(), p, doc, conv_cnt));
            }
        }

        let mut merged_losers: HashMap<String, String> = HashMap::new(); // loser_id -> winner_id
        for (norm_ws, mut candidates) in by_norm_uri {
            if candidates.len() <= 1 {
                continue;
            }
            candidates.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
            let (winner_id, winner_path, mut winner_doc, _) = candidates.remove(0);
            let mut merged_conv_ids: Vec<String> = winner_doc
                .get("projectConversations")
                .and_then(|v| v.get("conversations"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter()
                        .filter_map(Value::as_str)
                        .map(ToString::to_string)
                        .collect()
                })
                .unwrap_or_default();
            let mut seen: HashSet<String> = merged_conv_ids.iter().cloned().collect();

            for (loser_id, loser_path, loser_doc, _) in candidates {
                if let Some(arr) = loser_doc
                    .get("projectConversations")
                    .and_then(|v| v.get("conversations"))
                    .and_then(Value::as_array)
                {
                    for cid in arr.iter().filter_map(Value::as_str) {
                        if seen.insert(cid.to_string()) {
                            merged_conv_ids.push(cid.to_string());
                        }
                    }
                }
                out.duplicate_project_files_merged += 1;
                out.actions.push(format!(
                    "{}antigravity:merge_duplicate_project:{loser_id}->{winner_id}({norm_ws})",
                    if options.apply { "" } else { "[dry-run] " }
                ));
                merged_losers.insert(loser_id, winner_id.clone());
                if options.apply {
                    let _ = fs::remove_file(&loser_path);
                }
            }
            if options.apply {
                if let Some(obj) = winner_doc.as_object_mut() {
                    obj.insert(
                        "projectConversations".into(),
                        json!({
                            "conversations": merged_conv_ids
                        }),
                    );
                }
                let mut bytes = serde_json::to_vec_pretty(&winner_doc).unwrap();
                bytes.push(b'\n');
                atomic_write_private(&winner_path, &bytes)?;
            }
        }

        if options.apply && !merged_losers.is_empty() {
            // Update `app_storage.json::projects.projectIds`
            let app_storage = gemini_home.join("config").join("app_storage.json");
            if app_storage.is_file() {
                if let Ok(raw) = fs::read_to_string(&app_storage) {
                    if let Ok(mut doc) = serde_json::from_str::<Value>(&raw) {
                        if let Some(arr) = doc
                            .get_mut("projects")
                            .and_then(|v| v.get_mut("projectIds"))
                            .and_then(Value::as_array_mut)
                        {
                            arr.retain(|v| {
                                v.as_str()
                                    .map(|s| !merged_losers.contains_key(s))
                                    .unwrap_or(true)
                            });
                            let mut bytes = serde_json::to_vec_pretty(&doc).unwrap();
                            bytes.push(b'\n');
                            atomic_write_private(&app_storage, &bytes)?;
                        }
                    }
                }
            }
            // Update `conversation_summaries.db::project_id` references from loser -> winner
            let sum_db = ag_root.join("conversation_summaries.db");
            if sum_db.is_file() {
                let conn = Connection::open_with_flags(
                    &sum_db,
                    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )?;
                conn.busy_timeout(std::time::Duration::from_millis(1_000))?;
                for (loser, winner) in &merged_losers {
                    conn.execute(
                        "UPDATE conversation_summaries SET project_id = ?1 WHERE project_id = ?2",
                        params![winner, loser],
                    )?;
                }
            }
        }
    }

    // 3. Backfill missing `~/.gemini/config/config.json::conversationGroups.groups` from canonical store
    if let Some(store) = canonical_store {
        let existing_groups =
            crate::antigravity_native::read_antigravity_conversation_groups(&gemini_home);
        let links: Vec<(String, String, String)> = {
            let mut stmt = store.conn.prepare(
                "SELECT m.session_id, g.section_id, g.name
                 FROM section_memberships m
                 JOIN section_groups g ON g.section_id = m.section_id",
            )?;
            let collected: Vec<(String, String, String)> = stmt
                .query_map([], |r| {
                    Ok((
                        r.get::<_, String>(0)?,
                        r.get::<_, String>(1)?,
                        r.get::<_, String>(2)?,
                    ))
                })?
                .filter_map(Result::ok)
                .collect();
            collected
        };
        for (canon_sid, sec_id, sec_name) in links {
            if sec_name.trim().is_empty() || is_valid_uuid(sec_name.trim()) {
                continue;
            }
            let Some(ag_binding) = store.get_binding(&canon_sid, "antigravity")? else {
                continue;
            };
            let cid = ag_binding.native_session_id;
            let already_member = existing_groups.values().any(|(name, members)| {
                name.eq_ignore_ascii_case(&sec_name) && members.iter().any(|m| m == &cid)
            });
            if !already_member {
                out.conversation_groups_backfilled += 1;
                out.actions.push(format!(
                    "{}antigravity:backfill_conversation_group:{sec_name}<-{cid}",
                    if options.apply { "" } else { "[dry-run] " }
                ));
                if options.apply {
                    upsert_antigravity_conversation_group_member(
                        &gemini_home,
                        &sec_id,
                        &sec_name,
                        &cid,
                    )?;
                }
            }
        }
    }

    Ok(())
}

/// Strip polluted `tags:"section:<uuid>"` (and `tags: "section:<uuid>"`) tokens from both
/// single-line space-separated and multi-line Antigravity `.pbtxt` annotation files (`ER-009`).
fn strip_uuid_section_tags_from_pbtxt(raw: &str) -> (String, usize) {
    let bytes = raw.as_bytes();
    let len = bytes.len();
    let mut out = String::with_capacity(len);
    let mut i = 0usize;
    let mut removed = 0usize;

    while i < len {
        // Check if `tags:` starts at token boundary
        let at_boundary = i == 0 || matches!(bytes[i - 1], b' ' | b'\t' | b'\n' | b'\r');
        if at_boundary && raw[i..].starts_with("tags:") {
            let mut j = i + 5;
            while j < len && matches!(bytes[j], b' ' | b'\t') {
                j += 1;
            }
            if j < len && bytes[j] == b'"' {
                let start_str = j + 1;
                let mut k = start_str;
                while k < len {
                    if bytes[k] == b'\\' && k + 1 < len {
                        k += 2;
                        continue;
                    }
                    if bytes[k] == b'"' {
                        break;
                    }
                    k += 1;
                }
                if k < len && bytes[k] == b'"' {
                    let val = &raw[start_str..k];
                    let is_polluted = val
                        .strip_prefix("section:")
                        .map(|s| is_valid_uuid(s.trim()))
                        .unwrap_or(false);
                    if is_polluted {
                        removed += 1;
                        // Consume trailing spaces or single newline cleanly so we don't leave double gaps
                        let mut next = k + 1;
                        while next < len && matches!(bytes[next], b' ' | b'\t') {
                            next += 1;
                        }
                        if next < len
                            && bytes[next] == b'\n'
                            && (out.is_empty() || out.ends_with('\n'))
                        {
                            next += 1;
                        }
                        i = next;
                        continue;
                    }
                }
            }
        }
        let ch = raw[i..].chars().next().unwrap();
        out.push(ch);
        i += ch.len_utf8();
    }

    // Clean any trailing spaces before newlines introduced by inline token removal
    let cleaned = out
        .lines()
        .map(str::trim_end)
        .collect::<Vec<_>>()
        .join("\n");
    let mut final_out = cleaned;
    if raw.ends_with('\n') && !final_out.ends_with('\n') {
        final_out.push('\n');
    }
    (final_out, removed)
}
