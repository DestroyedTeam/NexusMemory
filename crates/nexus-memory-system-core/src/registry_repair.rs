//! Controlled, idempotent, dry-run-by-default repair tool for host Codex & Antigravity registries.
//!
//! Specifically targets every dual-layer drift class verified against real macOS desktop stores:
//! 1. **Codex (`state_5.sqlite` + `.codex-global-state.sqlite`)**:
//!    - Prunes empty-root orphan projects (`roots = []` with 0 threads).
//!    - Deduplicates alias/duplicate projects pointing to the same canonical workspace root,
//!      preferring `project_idempotency_keys`-registered projects, migrating loser-exclusive
//!      secondary `project_roots`, and reassigning `threads.project_id`.
//!    - Backfills missing `project_idempotency_keys` and `.codex-global-state.sqlite` entries
//!      using a single unified `legacy_id` (`codex_legacy_project_id`, `P0-2`) across
//!      `local-projects`, `app-server-project-id-by-legacy-project-id-by-host`, `project-order`,
//!      and `unified-sidebar-project-order-v1`.
//!    - Backfills missing `thread-project-assignments` for all live threads with `project_id`
//!      (`P1-2`), removes them from `projectless-thread-ids`, sets
//!      `thread-project-membership-host-ids[tid] = "local"`, and prunes dead thread assignments.
//!    - Prunes dead `codex:thread:local:<missing>` links and dead `threadHostIds` in
//!      `sidebar-custom-sections-v3` (`P1-3`), ensures live section threads have
//!      `threadHostIds[tid] = "local"`, and repairs bare UUID `sectionOrder` entries to
//!      `"custom:<ui_id>"` (`P0-1`).
//! 2. **Antigravity (`~/.gemini/antigravity/annotations/*.pbtxt` + `~/.gemini/config/projects/*.json` + `~/.gemini/config/config.json` + platform `app_storage.json`)**:
//!    - Strips polluted `tags:"section:<uuid>"` tokens (`ER-009`) from single- and multi-line `.pbtxt`.
//!    - Deduplicates same-URI `~/.gemini/config/projects/*.json` files using the authentic object-array
//!      `[{"conversationId": "<uuid>", ...}]` schema (`P0-4`), writing `winner_path`, updating real
//!      platform `app_storage.json::projectsOrder`, and updating `conversation_summaries.db` in an
//!      `IMMEDIATE` transaction BEFORE deleting `loser_path` (`P1-4`).
//!    - Backfills missing `~/.gemini/config/config.json::conversationGroups.groups` from BOTH
//!      `conversation_summaries.db::group_id` AND canonical `section_memberships` (`P1-1`).

use crate::adapters::{
    atomic_write_private, codex_legacy_project_id, is_valid_uuid, normalize_workspace_alias_path,
    sync_codex_global_state_project_and_section,
};
use crate::antigravity_native::{
    antigravity_app_storage_candidates, decode_antigravity_file_uri,
    parse_antigravity_annotation_pbtxt, read_antigravity_conversation_groups,
    upsert_antigravity_conversation_group_member, write_antigravity_annotation_with_meta,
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
    pub secondary_roots_migrated: usize,
    pub threads_reassigned: usize,
    pub idempotency_keys_backfilled: usize,
    pub global_state_projects_synced: usize,
    pub stale_global_projects_pruned: usize,
    pub thread_assignments_backfilled: usize,
    pub dead_section_links_pruned: usize,
    pub dead_thread_assignments_pruned: usize,
    pub section_host_ids_repaired: usize,
    pub backups_created: usize,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct AntigravityRepairSummary {
    pub annotations_scanned: usize,
    pub polluted_uuid_tags_stripped: usize,
    pub duplicate_project_files_merged: usize,
    pub conversation_groups_backfilled: usize,
    pub skipped_gui_running: bool,
    pub backups_created: usize,
    pub actions: Vec<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegistryRepairReport {
    pub dry_run: bool,
    pub home_root: String,
    pub codex: CodexRepairSummary,
    pub antigravity: AntigravityRepairSummary,
}

fn map_sqlite_busy(err: rusqlite::Error, path: &Path) -> StoreError {
    match err {
        rusqlite::Error::SqliteFailure(ref code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            StoreError::Conflict(format!(
                "sqlite database busy/locked during registry repair: {}",
                path.display()
            ))
        }
        other => StoreError::Sql(other),
    }
}

fn begin_immediate_tx<'a>(
    conn: &'a mut Connection,
    path: &Path,
) -> Result<rusqlite::Transaction<'a>, StoreError> {
    conn.transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|e| map_sqlite_busy(e, path))
}

/// Build a SQLite `file:` URI with `?mode=ro&immutable=1` so opening a clean WAL database
/// (one without an existing `-wal` sidecar) NEVER creates residual `-wal`/`-shm` files on disk (`P1-2`).
fn sqlite_immutable_ro_uri(path: &Path) -> String {
    let raw = path.to_string_lossy().replace('\\', "/");
    let mut encoded = String::with_capacity(raw.len() + 32);
    encoded.push_str("file:");
    if !raw.starts_with('/') {
        encoded.push('/');
    }
    for ch in raw.chars() {
        match ch {
            '%' => encoded.push_str("%25"),
            '?' => encoded.push_str("%3F"),
            '#' => encoded.push_str("%23"),
            ' ' => encoded.push_str("%20"),
            _ => encoded.push(ch),
        }
    }
    encoded.push_str("?mode=ro&immutable=1");
    encoded
}

/// Open a SQLite database strictly read-only without spawning `-wal`/`-shm` sidecars on clean DBs (`P1-2`).
/// When a live `-wal` file already exists, opens with normal `SQLITE_OPEN_READ_ONLY` so uncheckpointed
/// WAL frames remain visible.
fn open_sqlite_readonly_no_wal_sidecar(path: &Path) -> Result<Connection, StoreError> {
    let wal_sidecar = PathBuf::from(format!("{}-wal", path.display()));
    if !wal_sidecar.exists() {
        let uri = sqlite_immutable_ro_uri(path);
        return Connection::open_with_flags(
            &uri,
            OpenFlags::SQLITE_OPEN_READ_ONLY
                | OpenFlags::SQLITE_OPEN_NO_MUTEX
                | OpenFlags::SQLITE_OPEN_URI,
        )
        .map_err(|e| map_sqlite_busy(e, path));
    }
    Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| map_sqlite_busy(e, path))
}

/// Snapshot a target file before `--apply` mutates it (`P1-2`, `P1-4`).
fn backup_before_repair_write(
    home_root: &Path,
    target_path: &Path,
    now_ms: i64,
    backed_up: &mut HashSet<PathBuf>,
) -> Result<bool, StoreError> {
    if !target_path.is_file() || !backed_up.insert(target_path.to_path_buf()) {
        return Ok(false);
    }
    let backups_root = home_root
        .join(".nexus-memory-system")
        .join("repair-backups");
    let backup_dir = backups_root.join(now_ms.to_string());
    fs::create_dir_all(&backup_dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&backups_root, fs::Permissions::from_mode(0o700))?;
        fs::set_permissions(&backup_dir, fs::Permissions::from_mode(0o700))?;
    }
    let safe_name = target_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("backup.dat");
    let tag = format!(
        "{}_{}",
        &crate::adapters::sha256_hex(target_path.to_string_lossy().as_bytes())[..8],
        safe_name
    );
    let dst = backup_dir.join(tag);
    fs::copy(target_path, &dst)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        fs::set_permissions(&dst, fs::Permissions::from_mode(0o600))?;
    }
    // Also snapshot SQLite -wal/-shm sidecars when present; NEVER swallow I/O failures (`P1-2`)!
    for ext in ["-wal", "-shm"] {
        let side = PathBuf::from(format!("{}{ext}", target_path.display()));
        if side.is_file() {
            let side_dst = PathBuf::from(format!("{}{ext}", dst.display()));
            match fs::copy(&side, &side_dst) {
                Ok(_) => {
                    #[cfg(unix)]
                    {
                        use std::os::unix::fs::PermissionsExt;
                        fs::set_permissions(&side_dst, fs::Permissions::from_mode(0o600))?;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
                Err(err) => return Err(StoreError::Io(err)),
            }
        }
    }
    Ok(true)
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

/// Strictly read-only canonical DB entry point for CLI (`P1-4`): NEVER opens `canonical.sqlite`
/// in read-write mode during `--dry-run` or `--apply`!
pub fn repair_registries_from_db_path(
    home_root: &Path,
    canonical_db_path: Option<&Path>,
    options: &RegistryRepairOptions,
    now_ms: i64,
) -> Result<RegistryRepairReport, StoreError> {
    let ro_conn = canonical_db_path.filter(|p| p.is_file()).and_then(|p| {
        let c = open_sqlite_readonly_no_wal_sidecar(p).ok()?;
        let _ = c.busy_timeout(std::time::Duration::from_millis(500));
        Some(c)
    });
    repair_registries_with_conn_and_probe(
        home_root,
        ro_conn.as_ref(),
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
    repair_registries_with_conn_and_probe(
        home_root,
        canonical_store.map(|s| &s.conn),
        options,
        now_ms,
        gui_probe,
    )
}

fn repair_registries_with_conn_and_probe(
    home_root: &Path,
    canonical_conn: Option<&Connection>,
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
        canonical_conn,
        options,
        now_ms,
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

    let mut backed_up: HashSet<PathBuf> = HashSet::new();
    let mut conn = if options.apply {
        Connection::open_with_flags(
            &state5,
            OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )
        .map_err(|e| map_sqlite_busy(e, &state5))?
    } else {
        open_sqlite_readonly_no_wal_sidecar(&state5)?
    };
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

    // Collect live thread IDs, per-thread project_id, and thread counts per project_id
    let mut live_thread_ids: HashSet<String> = HashSet::new();
    let mut live_thread_project: Vec<(String, String)> = Vec::new();
    let mut thread_counts: HashMap<String, usize> = HashMap::new();
    if has_threads {
        let mut stmt = conn.prepare("SELECT id, COALESCE(project_id, '') FROM threads")?;
        let rows = stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?;
        for row in rows {
            let (tid, pid) = row?;
            live_thread_ids.insert(tid.clone());
            if !pid.is_empty() {
                *thread_counts.entry(pid.clone()).or_insert(0) += 1;
                live_thread_project.push((tid, pid));
            }
        }
    }

    // Collect existing projects, roots, and idempotency keys (exact real Codex state_5 DDL)
    let mut projects: Vec<(String, String, i64)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT id, COALESCE(name, ''), COALESCE(created_at_ms, 0)
             FROM projects ORDER BY position ASC, created_at_ms ASC, id ASC",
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
    let mut loser_to_winner: HashMap<String, String> = HashMap::new();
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
            loser_to_winner.insert(loser.clone(), winner.clone());
            merges.push((loser, winner.clone(), norm_root.clone()));
        }
    }

    // Precompute loser-exclusive secondary roots to migrate onto winner (`P2-3`)
    let mut roots_to_migrate: Vec<(String, String)> = Vec::new(); // (winner_pid, root_path)
    for (loser, winner, _) in &merges {
        let winner_norms: HashSet<String> = roots_by_proj
            .get(winner)
            .into_iter()
            .flatten()
            .map(|r| normalize_workspace_alias_path(r))
            .collect();
        let mut seen_extra: HashSet<String> = winner_norms;
        for lr in roots_by_proj.get(loser).into_iter().flatten() {
            let ln = normalize_workspace_alias_path(lr);
            if !ln.is_empty() && seen_extra.insert(ln) {
                roots_to_migrate.push((winner.clone(), lr.clone()));
            }
        }
    }

    // Determine unified `legacy_id` for every winner (`P0-2`: 1:1 parity across both DBs!)
    let mut unified_legacy_by_proj: HashMap<String, String> = HashMap::new();
    let mut missing_idem_winners: Vec<(String, String, String)> = Vec::new(); // (winner, norm_root, legacy_id)
    for (winner, norm_root, _) in &winners {
        if let Some(existing) = idem_by_proj.get(winner) {
            unified_legacy_by_proj.insert(winner.clone(), existing.clone());
        } else {
            let leg = codex_legacy_project_id(norm_root);
            unified_legacy_by_proj.insert(winner.clone(), leg.clone());
            if has_idem {
                missing_idem_winners.push((winner.clone(), norm_root.clone(), leg));
            }
        }
    }

    let state5_needs_write = !empty_proj_ids.is_empty()
        || !merges.is_empty()
        || !missing_idem_winners.is_empty()
        || !roots_to_migrate.is_empty();

    // Apply or report state_5.sqlite changes inside one IMMEDIATE transaction
    if options.apply {
        if state5_needs_write {
            if backup_before_repair_write(home_root, &state5, now_ms, &mut backed_up)? {
                out.backups_created += 1;
            }
            let tx = begin_immediate_tx(&mut conn, &state5)?;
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
            for (winner, extra_root) in &roots_to_migrate {
                let next_pos: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(position), -1) + 1 FROM project_roots WHERE project_id = ?1",
                    [winner],
                    |r| r.get(0),
                )?;
                tx.execute(
                    "INSERT OR IGNORE INTO project_roots(project_id, position, path) VALUES (?1, ?2, ?3)",
                    params![winner, next_pos, extra_root],
                )?;
                out.secondary_roots_migrated += 1;
                out.actions.push(format!(
                    "codex:migrate_secondary_root:{winner}<-{extra_root}"
                ));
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
                for (winner, norm_root, leg_key) in &missing_idem_winners {
                    let inserted = tx.execute(
                        "INSERT OR IGNORE INTO project_idempotency_keys(key, project_id, created_at_ms)
                         VALUES (?1, ?2, ?3)",
                        params![leg_key, winner, now_ms],
                    )?;
                    if inserted > 0 {
                        out.idempotency_keys_backfilled += 1;
                        out.actions.push(format!(
                            "codex:backfill_idempotency_key:{winner}={leg_key}({norm_root})"
                        ));
                    }
                }
            }
            tx.commit().map_err(|e| map_sqlite_busy(e, &state5))?;
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }
    } else {
        for pid in &empty_proj_ids {
            out.empty_root_projects_pruned += 1;
            out.actions
                .push(format!("[dry-run] codex:prune_empty_project:{pid}"));
        }
        for (winner, extra_root) in &roots_to_migrate {
            out.secondary_roots_migrated += 1;
            out.actions.push(format!(
                "[dry-run] codex:migrate_secondary_root:{winner}<-{extra_root}"
            ));
        }
        for (loser, winner, norm_root) in &merges {
            out.duplicate_projects_merged += 1;
            out.threads_reassigned += *thread_counts.get(loser).unwrap_or(&0);
            out.actions.push(format!(
                "[dry-run] codex:merge_duplicate_project:{loser}->{winner}({norm_root})"
            ));
        }
        for (winner, norm_root, leg_key) in &missing_idem_winners {
            out.idempotency_keys_backfilled += 1;
            out.actions.push(format!(
                "[dry-run] codex:backfill_idempotency_key:{winner}={leg_key}({norm_root})"
            ));
        }
    }

    // 3. Inspect / repair `.codex-global-state.sqlite` dual-layer consistency (`P0-1`, `P0-2`, `P1-2`, `P1-3`, `P1-4`)
    if global_state.is_file() {
        let mut gconn = if options.apply {
            Connection::open_with_flags(
                &global_state,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| map_sqlite_busy(e, &global_state))?
        } else {
            open_sqlite_readonly_no_wal_sidecar(&global_state)?
        };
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
            let empty_proj_set: HashSet<&str> = empty_proj_ids.iter().map(String::as_str).collect();
            let surviving_app_ids: HashSet<String> = projects
                .iter()
                .map(|(id, _, _)| id.clone())
                .filter(|id| {
                    !empty_proj_set.contains(id.as_str()) && !loser_to_winner.contains_key(id)
                })
                .collect();

            // (a) `app-server-project-id-by-legacy-project-id-by-host`:
            //     Collect live `app_id -> legacy_id` mappings AND prune stale/loser/empty-root mappings (`P1-4`).
            let mut gs_legacy_by_app_id: HashMap<String, String> = HashMap::new();
            let mut pruned_stale_legacy_ids: HashSet<String> = HashSet::new();
            let mut updated_host_map: Option<String> = None;
            if let Some(raw) = gconn
                .query_row(
                    "SELECT value FROM settings WHERE scope='global' AND key='app-server-project-id-by-legacy-project-id-by-host'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    let mut host_map_changed = false;
                    if let Some(hosts) = v.as_object_mut() {
                        for host_map in hosts.values_mut() {
                            if let Some(m) = host_map.as_object_mut() {
                                let mut stale_keys: Vec<String> = Vec::new();
                                for (leg_id, app_id) in m.iter() {
                                    match app_id.as_str() {
                                        Some(aid) if surviving_app_ids.contains(aid) => {
                                            gs_legacy_by_app_id
                                                .entry(aid.to_string())
                                                .or_insert_with(|| leg_id.clone());
                                        }
                                        _ => {
                                            stale_keys.push(leg_id.clone());
                                        }
                                    }
                                }
                                for sk in stale_keys {
                                    m.remove(&sk);
                                    pruned_stale_legacy_ids.insert(sk);
                                    host_map_changed = true;
                                }
                            }
                        }
                    }
                    if host_map_changed {
                        updated_host_map = Some(serde_json::to_string(&v).unwrap());
                    }
                }
            }

            // Effective legacy_id per post-merge app project_id (preferring surviving global-state
            // legacy_id if present, else unified state_5 idempotency key — 100% consistent!)
            let effective_legacy_for_app = |app_pid: &str| -> Option<String> {
                let eff_app = loser_to_winner
                    .get(app_pid)
                    .map(String::as_str)
                    .unwrap_or(app_pid);
                gs_legacy_by_app_id
                    .get(eff_app)
                    .cloned()
                    .or_else(|| unified_legacy_by_proj.get(eff_app).cloned())
            };

            let mut valid_legacy_ids: HashSet<String> = HashSet::new();
            for aid in &surviving_app_ids {
                if let Some(leg) = effective_legacy_for_app(aid) {
                    valid_legacy_ids.insert(leg);
                }
            }

            // (b) `local-projects`: prune stale/loser/empty-root entries & track present valid entries (`P1-4`)
            let mut present_local_projects: HashSet<String> = HashSet::new();
            let mut updated_local_projects: Option<String> = None;
            if let Some(raw) = gconn
                .query_row(
                    "SELECT value FROM settings WHERE scope='global' AND key='local-projects'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    let mut lp_changed = false;
                    if let Some(obj) = v.as_object_mut() {
                        let stale_keys: Vec<String> = obj
                            .keys()
                            .filter(|k| !valid_legacy_ids.contains(k.as_str()))
                            .cloned()
                            .collect();
                        if !stale_keys.is_empty() {
                            for sk in stale_keys {
                                obj.remove(&sk);
                                pruned_stale_legacy_ids.insert(sk);
                            }
                            lp_changed = true;
                        }
                        for (leg_id, proj_val) in obj.iter() {
                            let has_roots = proj_val
                                .get("rootPaths")
                                .and_then(Value::as_array)
                                .map(|a| !a.is_empty())
                                .unwrap_or(false);
                            if has_roots {
                                present_local_projects.insert(leg_id.clone());
                            }
                        }
                    }
                    if lp_changed {
                        updated_local_projects = Some(serde_json::to_string(&v).unwrap());
                    }
                }
            }

            // (c) `project-order`: prune stale/loser/empty-root legacy IDs & deduplicate (`P1-4`)
            let mut present_project_order: HashSet<String> = HashSet::new();
            let mut updated_project_order: Option<String> = None;
            if let Some(raw) = gconn
                .query_row(
                    "SELECT value FROM settings WHERE scope='global' AND key='project-order'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
            {
                if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                    if let Some(arr) = v.as_array_mut() {
                        let mut changed = false;
                        let mut seen_ord: HashSet<String> = HashSet::new();
                        let mut next_arr: Vec<Value> = Vec::with_capacity(arr.len());
                        for item in arr.drain(..) {
                            if let Some(leg_id) = item.as_str() {
                                if !valid_legacy_ids.contains(leg_id) {
                                    pruned_stale_legacy_ids.insert(leg_id.to_string());
                                    changed = true;
                                    continue;
                                }
                                if seen_ord.insert(leg_id.to_string()) {
                                    present_project_order.insert(leg_id.to_string());
                                    next_arr.push(Value::String(leg_id.to_string()));
                                } else {
                                    changed = true;
                                }
                            } else {
                                next_arr.push(item);
                            }
                        }
                        *arr = next_arr;
                        if changed {
                            updated_project_order = Some(serde_json::to_string(&v).unwrap());
                        }
                    }
                }
            }

            // (d) `unified-sidebar-project-order-v1` across all `electron-owner-atoms:*` scopes (`P1-4`)
            let sidebar_order_scopes: Vec<(String, String)> = {
                let mut stmt = gconn.prepare(
                    "SELECT scope, value FROM settings
                     WHERE scope LIKE 'electron-owner-atoms:%'
                       AND key = 'unified-sidebar-project-order-v1'",
                )?;
                let collected: Vec<(String, String)> = stmt
                    .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))?
                    .filter_map(Result::ok)
                    .collect();
                collected
            };
            let mut updated_sidebar_order_scopes: Vec<(String, String)> = Vec::new();
            let mut sidebar_order_present_per_scope: Vec<HashSet<String>> = Vec::new();
            for (sc, raw) in &sidebar_order_scopes {
                let Ok(mut v) = serde_json::from_str::<Value>(raw) else {
                    continue;
                };
                if let Some(arr) = v.as_array_mut() {
                    let mut changed = false;
                    let mut seen_keys: HashSet<String> = HashSet::new();
                    let mut scope_present: HashSet<String> = HashSet::new();
                    let mut next_arr: Vec<Value> = Vec::with_capacity(arr.len());
                    for item in arr.drain(..) {
                        if let Some(s) = item.as_str() {
                            if let Some(leg_id) = s.strip_prefix("codex:project:") {
                                if !valid_legacy_ids.contains(leg_id) {
                                    pruned_stale_legacy_ids.insert(leg_id.to_string());
                                    changed = true;
                                    continue;
                                }
                                if seen_keys.insert(s.to_string()) {
                                    scope_present.insert(leg_id.to_string());
                                    next_arr.push(Value::String(s.to_string()));
                                } else {
                                    changed = true;
                                }
                            } else if seen_keys.insert(s.to_string()) {
                                next_arr.push(Value::String(s.to_string()));
                            } else {
                                changed = true;
                            }
                        } else {
                            next_arr.push(item);
                        }
                    }
                    *arr = next_arr;
                    sidebar_order_present_per_scope.push(scope_present);
                    if changed {
                        updated_sidebar_order_scopes
                            .push((sc.clone(), serde_json::to_string(&v).unwrap()));
                    }
                }
            }

            if !pruned_stale_legacy_ids.is_empty() {
                out.stale_global_projects_pruned += pruned_stale_legacy_ids.len();
                out.actions.push(format!(
                    "{}codex:prune_stale_global_projects:{}",
                    if options.apply { "" } else { "[dry-run] " },
                    pruned_stale_legacy_ids.len()
                ));
            }

            // Detect ANY winner missing from ANY of the 4 global-state project keys (`P1-4`)
            let missing_global_projects: Vec<(String, String, String, String)> = winners
                .iter()
                .filter_map(|(pid, norm_root, wname)| {
                    let leg = effective_legacy_for_app(pid)
                        .unwrap_or_else(|| codex_legacy_project_id(norm_root));
                    let in_host_map = gs_legacy_by_app_id.contains_key(pid);
                    let in_local_projects = present_local_projects.contains(&leg);
                    let in_project_order = present_project_order.contains(&leg);
                    let in_all_sidebar_scopes = sidebar_order_present_per_scope
                        .iter()
                        .all(|s| s.contains(&leg));
                    if !in_host_map
                        || !in_local_projects
                        || !in_project_order
                        || !in_all_sidebar_scopes
                    {
                        Some((pid.clone(), leg, norm_root.clone(), wname.clone()))
                    } else {
                        None
                    }
                })
                .collect();

            // Inspect `sidebar-custom-sections-v3` (`P1-3` dead links + `threadHostIds` + `P0-1` `custom:` order)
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
            let mut updated_sec_scopes: Vec<(String, String)> = Vec::new();
            for (sc, raw) in &sec_scopes {
                let Ok(mut root) = serde_json::from_str::<Value>(raw) else {
                    continue;
                };
                let mut scope_changed = false;
                if let Some(accounts) = root.as_object_mut() {
                    for acct_val in accounts.values_mut() {
                        let Some(acct_obj) = acct_val.as_object_mut() else {
                            continue;
                        };
                        let mut live_sec_tids: HashSet<String> = HashSet::new();
                        let mut ui_ids: Vec<String> = Vec::new();
                        if let Some(secs) =
                            acct_obj.get_mut("sections").and_then(Value::as_array_mut)
                        {
                            for sec in secs.iter_mut() {
                                if let Some(uid) = sec.get("id").and_then(Value::as_str) {
                                    ui_ids.push(uid.to_string());
                                }
                                if let Some(keys) =
                                    sec.get_mut("itemKeys").and_then(Value::as_array_mut)
                                {
                                    let before = keys.len();
                                    keys.retain(|k| {
                                        let Some(ks) = k.as_str() else {
                                            return true;
                                        };
                                        if let Some(tid) = ks.strip_prefix("codex:thread:local:") {
                                            if live_thread_ids.contains(tid) {
                                                live_sec_tids.insert(tid.to_string());
                                                true
                                            } else {
                                                false
                                            }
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
                        // Repair `sectionOrder` bare UUIDs -> `"custom:<ui_id>"` (`P0-1`)
                        if let Some(ord) = acct_obj
                            .get_mut("sectionOrder")
                            .and_then(Value::as_array_mut)
                        {
                            for uid in &ui_ids {
                                let custom_key = format!("custom:{uid}");
                                if ord.iter().any(|x| x.as_str() == Some(uid.as_str())) {
                                    ord.retain(|x| x.as_str() != Some(uid.as_str()));
                                    if !ord.iter().any(|x| x.as_str() == Some(custom_key.as_str()))
                                    {
                                        ord.push(Value::String(custom_key));
                                    }
                                    out.section_host_ids_repaired += 1;
                                    scope_changed = true;
                                }
                            }
                        }
                        // Prune dead `threadHostIds` & backfill live `codex:thread:local:<tid>` (`P1-3`)
                        if !live_sec_tids.is_empty() || acct_obj.contains_key("threadHostIds") {
                            let thids =
                                acct_obj.entry("threadHostIds").or_insert_with(|| json!({}));
                            if let Some(th_obj) = thids.as_object_mut() {
                                let before = th_obj.len();
                                th_obj.retain(|tid, _| live_thread_ids.contains(tid));
                                let dead_removed = before.saturating_sub(th_obj.len());
                                if dead_removed > 0 {
                                    out.section_host_ids_repaired += dead_removed;
                                    scope_changed = true;
                                }
                                for tid in &live_sec_tids {
                                    if th_obj.get(tid).and_then(Value::as_str) != Some("local") {
                                        th_obj.insert(tid.clone(), Value::String("local".into()));
                                        out.section_host_ids_repaired += 1;
                                        scope_changed = true;
                                    }
                                }
                            }
                        }
                    }
                }
                if scope_changed {
                    out.actions.push(format!(
                        "{}codex:repair_sidebar_custom_sections:{sc}",
                        if options.apply { "" } else { "[dry-run] " }
                    ));
                    updated_sec_scopes.push((sc.clone(), serde_json::to_string(&root).unwrap()));
                }
            }

            // Inspect `thread-project-assignments`, `projectless-thread-ids`, and
            // `thread-project-membership-host-ids` (`P1-2`!)
            let tpa_raw: Option<String> = gconn
                .query_row(
                    "SELECT value FROM settings WHERE scope='global' AND key='thread-project-assignments'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            let plist_raw: Option<String> = gconn
                .query_row(
                    "SELECT value FROM settings WHERE scope='global' AND key='projectless-thread-ids'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;
            let tmh_raw: Option<String> = gconn
                .query_row(
                    "SELECT value FROM settings WHERE scope='global' AND key='thread-project-membership-host-ids'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?;

            let mut tpa_val: Value = tpa_raw
                .as_deref()
                .and_then(|r| serde_json::from_str::<Value>(r).ok())
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({}));
            let mut tpa_changed = false;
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
                    tpa_changed = true;
                }
                // Backfill / align every live thread with `project_id` in `state_5.sqlite` (`P1-2`)
                for (tid, app_pid) in &live_thread_project {
                    let Some(leg_id) = effective_legacy_for_app(app_pid) else {
                        continue;
                    };
                    let cur_leg = obj
                        .get(tid)
                        .and_then(|v| v.get("projectId"))
                        .and_then(Value::as_str);
                    if cur_leg != Some(leg_id.as_str()) {
                        obj.insert(
                            tid.clone(),
                            json!({
                                "projectKind": "local",
                                "projectId": leg_id
                            }),
                        );
                        out.thread_assignments_backfilled += 1;
                        tpa_changed = true;
                    }
                }
            }
            if out.thread_assignments_backfilled > 0 {
                out.actions.push(format!(
                    "{}codex:backfill_thread_project_assignments:{}",
                    if options.apply { "" } else { "[dry-run] " },
                    out.thread_assignments_backfilled
                ));
            }

            let mut updated_plist: Option<String> = None;
            if let Some(raw) = &plist_raw {
                if let Ok(mut pv) = serde_json::from_str::<Value>(raw) {
                    if let Some(arr) = pv.as_array_mut() {
                        let assigned_tids: HashSet<&str> = live_thread_project
                            .iter()
                            .map(|(t, _)| t.as_str())
                            .collect();
                        let before = arr.len();
                        arr.retain(|v| {
                            v.as_str()
                                .map(|t| !assigned_tids.contains(t))
                                .unwrap_or(true)
                        });
                        if arr.len() != before {
                            updated_plist = Some(serde_json::to_string(&pv).unwrap());
                        }
                    }
                }
            }

            let mut updated_tmh: Option<String> = None;
            if !live_thread_project.is_empty() || tmh_raw.is_some() {
                let mut tmh_val: Value = tmh_raw
                    .as_deref()
                    .and_then(|r| serde_json::from_str::<Value>(r).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}));
                let mut tmh_changed = false;
                if let Some(obj) = tmh_val.as_object_mut() {
                    let before = obj.len();
                    obj.retain(|tid, _| live_thread_ids.contains(tid));
                    if obj.len() != before {
                        tmh_changed = true;
                    }
                    for (tid, _) in &live_thread_project {
                        if obj.get(tid).and_then(Value::as_str) != Some("local") {
                            obj.insert(tid.clone(), Value::String("local".into()));
                            tmh_changed = true;
                        }
                    }
                }
                if tmh_changed {
                    updated_tmh = Some(serde_json::to_string(&tmh_val).unwrap());
                }
            }

            let gs_direct_updates = updated_host_map.is_some()
                || updated_local_projects.is_some()
                || updated_project_order.is_some()
                || !updated_sidebar_order_scopes.is_empty()
                || !updated_sec_scopes.is_empty()
                || tpa_changed
                || updated_plist.is_some()
                || updated_tmh.is_some();

            let gs_needs_write = gs_direct_updates || !missing_global_projects.is_empty();

            if options.apply {
                if gs_needs_write
                    && backup_before_repair_write(home_root, &global_state, now_ms, &mut backed_up)?
                {
                    out.backups_created += 1;
                }
                if gs_direct_updates {
                    let tx = begin_immediate_tx(&mut gconn, &global_state)?;
                    if let Some(val) = updated_host_map {
                        tx.execute(
                            "INSERT INTO settings(scope, key, value) VALUES ('global', 'app-server-project-id-by-legacy-project-id-by-host', ?1)
                             ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                            params![val],
                        )?;
                    }
                    if let Some(val) = updated_local_projects {
                        tx.execute(
                            "INSERT INTO settings(scope, key, value) VALUES ('global', 'local-projects', ?1)
                             ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                            params![val],
                        )?;
                    }
                    if let Some(val) = updated_project_order {
                        tx.execute(
                            "INSERT INTO settings(scope, key, value) VALUES ('global', 'project-order', ?1)
                             ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                            params![val],
                        )?;
                    }
                    for (sc, val) in updated_sidebar_order_scopes {
                        tx.execute(
                            "UPDATE settings SET value = ?1 WHERE scope = ?2 AND key = 'unified-sidebar-project-order-v1'",
                            params![val, sc],
                        )?;
                    }
                    for (sc, val) in updated_sec_scopes {
                        tx.execute(
                            "UPDATE settings SET value = ?1 WHERE scope = ?2 AND key = 'sidebar-custom-sections-v3'",
                            params![val, sc],
                        )?;
                    }
                    if tpa_changed {
                        let tpa_str = serde_json::to_string(&tpa_val).unwrap();
                        tx.execute(
                            "INSERT INTO settings(scope, key, value) VALUES ('global', 'thread-project-assignments', ?1)
                             ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                            params![tpa_str],
                        )?;
                    }
                    if let Some(val) = updated_plist {
                        tx.execute(
                            "INSERT INTO settings(scope, key, value) VALUES ('global', 'projectless-thread-ids', ?1)
                             ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                            params![val],
                        )?;
                    }
                    if let Some(val) = updated_tmh {
                        tx.execute(
                            "INSERT INTO settings(scope, key, value) VALUES ('global', 'thread-project-membership-host-ids', ?1)
                             ON CONFLICT(scope, key) DO UPDATE SET value = excluded.value",
                            params![val],
                        )?;
                    }
                    tx.commit().map_err(|e| map_sqlite_busy(e, &global_state))?;
                }
                drop(gconn);
                for (winner, leg_id, norm_root, wname) in &missing_global_projects {
                    sync_codex_global_state_project_and_section(
                        &codex_home,
                        "",
                        Some((winner, leg_id, wname, norm_root, now_ms, now_ms)),
                        None,
                    )?;
                    out.global_state_projects_synced += 1;
                    out.actions.push(format!(
                        "codex:backfill_global_state_project:{winner}={leg_id}({norm_root})"
                    ));
                }
            } else {
                for (winner, leg_id, norm_root, _) in &missing_global_projects {
                    out.global_state_projects_synced += 1;
                    out.actions.push(format!(
                        "[dry-run] codex:backfill_global_state_project:{winner}={leg_id}({norm_root})"
                    ));
                }
            }
        }
    }

    Ok(())
}

/// Extract authentic Antigravity project conversation entries (`[{"conversationId": "<uuid>", ...}]`)
/// while preserving any extra fields on each object AND accepting legacy string entries gracefully (`P0-4`).
fn extract_antigravity_project_conversations(doc: &Value) -> Vec<(String, Value)> {
    let mut out = Vec::new();
    let Some(arr) = doc
        .get("projectConversations")
        .and_then(|v| v.get("conversations"))
        .and_then(Value::as_array)
    else {
        return out;
    };
    for item in arr {
        if let Some(cid) = item
            .get("conversationId")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            out.push((cid.to_string(), item.clone()));
        } else if let Some(cid) = item.as_str().map(str::trim).filter(|s| !s.is_empty()) {
            out.push((cid.to_string(), json!({ "conversationId": cid })));
        }
    }
    out
}

fn repair_antigravity_registries(
    home_root: &Path,
    canonical_conn: Option<&Connection>,
    options: &RegistryRepairOptions,
    now_ms: i64,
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

    let mut backed_up: HashSet<PathBuf> = HashSet::new();

    // 1. Strip polluted `tags:"section:<uuid>"` tokens from `annotations/*.pbtxt` (`ER-009`)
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
                        if backup_before_repair_write(home_root, &p, now_ms, &mut backed_up)? {
                            out.backups_created += 1;
                        }
                        atomic_write_private(&p, cleaned.as_bytes())?;
                    }
                }
            }
        }
    }

    // 2. Deduplicate same-URI `~/.gemini/config/projects/*.json` (`P0-4` + `P1-4`)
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
                let conv_cnt = extract_antigravity_project_conversations(&doc).len();
                by_norm_uri
                    .entry(norm)
                    .or_default()
                    .push((stem.to_string(), p, doc, conv_cnt));
            }
        }

        let mut merged_losers: HashMap<String, String> = HashMap::new(); // loser_id -> winner_id
        let mut losers_to_delete: Vec<PathBuf> = Vec::new();
        for (norm_ws, mut candidates) in by_norm_uri {
            if candidates.len() <= 1 {
                continue;
            }
            candidates.sort_by(|a, b| b.3.cmp(&a.3).then_with(|| a.0.cmp(&b.0)));
            let (winner_id, winner_path, mut winner_doc, _) = candidates.remove(0);

            // Preserve authentic object array `[{"conversationId": "<uuid>", ...}]` (`P0-4`)
            let mut merged_items: Vec<Value> = Vec::new();
            let mut seen: HashSet<String> = HashSet::new();
            for (cid, item) in extract_antigravity_project_conversations(&winner_doc) {
                if seen.insert(cid) {
                    merged_items.push(item);
                }
            }

            for (loser_id, loser_path, loser_doc, _) in candidates {
                for (cid, item) in extract_antigravity_project_conversations(&loser_doc) {
                    if seen.insert(cid) {
                        merged_items.push(item);
                    }
                }
                out.duplicate_project_files_merged += 1;
                out.actions.push(format!(
                    "{}antigravity:merge_duplicate_project:{loser_id}->{winner_id}({norm_ws},convs={})",
                    if options.apply { "" } else { "[dry-run] " },
                    merged_items.len()
                ));
                merged_losers.insert(loser_id, winner_id.clone());
                losers_to_delete.push(loser_path);
            }
            if options.apply {
                if backup_before_repair_write(home_root, &winner_path, now_ms, &mut backed_up)? {
                    out.backups_created += 1;
                }
                if let Some(obj) = winner_doc.as_object_mut() {
                    obj.insert(
                        "projectConversations".into(),
                        json!({
                            "conversations": merged_items
                        }),
                    );
                }
                let mut bytes = serde_json::to_vec_pretty(&winner_doc).unwrap();
                bytes.push(b'\n');
                // P1-4: write winner FIRST before touching app_storage.json, SQLite, or deleting losers!
                atomic_write_private(&winner_path, &bytes)?;
            }
        }

        if options.apply && !merged_losers.is_empty() {
            // Update authentic platform `app_storage.json::projectsOrder` (`P0-4`)
            for app_storage in antigravity_app_storage_candidates(home_root) {
                if !app_storage.is_file() {
                    continue;
                }
                let raw = fs::read_to_string(&app_storage)?;
                let mut doc: Value = serde_json::from_str(&raw).map_err(|e| {
                    StoreError::State(format!(
                        "invalid Antigravity app_storage.json {}: {e}",
                        app_storage.display()
                    ))
                })?;
                if let Some(obj) = doc.as_object_mut() {
                    if let Some(order_str) = obj.get("projectsOrder").and_then(Value::as_str) {
                        if let Ok(mut order) = serde_json::from_str::<Vec<String>>(order_str) {
                            let mut changed = false;
                            let mut next_order: Vec<String> = Vec::with_capacity(order.len());
                            let mut seen_ids: HashSet<String> = HashSet::new();
                            for id in order.drain(..) {
                                let mapped = merged_losers
                                    .get(&id)
                                    .cloned()
                                    .unwrap_or_else(|| id.clone());
                                if mapped != id {
                                    changed = true;
                                }
                                if seen_ids.insert(mapped.clone()) {
                                    next_order.push(mapped);
                                } else {
                                    changed = true;
                                }
                            }
                            if changed {
                                if backup_before_repair_write(
                                    home_root,
                                    &app_storage,
                                    now_ms,
                                    &mut backed_up,
                                )? {
                                    out.backups_created += 1;
                                }
                                let encoded = serde_json::to_string(&next_order).unwrap();
                                obj.insert("projectsOrder".into(), Value::String(encoded));
                                let mut bytes = serde_json::to_vec_pretty(&doc).unwrap();
                                bytes.push(b'\n');
                                atomic_write_private(&app_storage, &bytes)?;
                            }
                        }
                    }
                }
            }

            // Update `conversation_summaries.db::project_id` in one IMMEDIATE transaction (`P1-4`)
            let sum_db = ag_root.join("conversation_summaries.db");
            if sum_db.is_file() {
                if backup_before_repair_write(home_root, &sum_db, now_ms, &mut backed_up)? {
                    out.backups_created += 1;
                }
                let mut conn = Connection::open_with_flags(
                    &sum_db,
                    OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .map_err(|e| map_sqlite_busy(e, &sum_db))?;
                conn.busy_timeout(std::time::Duration::from_millis(1_500))?;
                let tx = begin_immediate_tx(&mut conn, &sum_db)?;
                for (loser, winner) in &merged_losers {
                    tx.execute(
                        "UPDATE conversation_summaries SET project_id = ?1 WHERE project_id = ?2",
                        params![winner, loser],
                    )?;
                }
                tx.commit().map_err(|e| map_sqlite_busy(e, &sum_db))?;
                let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
            }

            // Delete losers LAST after every winner write, app_storage update, and SQLite commit succeeded!
            for loser_path in &losers_to_delete {
                if backup_before_repair_write(home_root, loser_path, now_ms, &mut backed_up)? {
                    out.backups_created += 1;
                }
                if loser_path.exists() {
                    fs::remove_file(loser_path)?;
                }
            }
        }
    }

    // 3. Backfill missing `~/.gemini/config/config.json::conversationGroups.groups` (`P1-1`)
    //    Harvests from BOTH:
    //    (a) `conversation_summaries.db::group_id` (resolving human name via config.json / canonical / Codex state_5), AND
    //    (b) canonical `section_memberships` (via `harness_session_bindings(antigravity)` OR directly existing native files).
    let existing_groups = read_antigravity_conversation_groups(&gemini_home);
    let mut name_by_group_id: HashMap<String, String> = HashMap::new();
    for (gid, (name, _)) in &existing_groups {
        name_by_group_id.insert(gid.clone(), name.clone());
    }
    if let Some(c_conn) = canonical_conn {
        if let Ok(mut stmt) = c_conn.prepare("SELECT section_id, name FROM section_groups") {
            if let Ok(rows) =
                stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
            {
                for (sid, sname) in rows.flatten() {
                    if !sname.trim().is_empty() && !is_valid_uuid(sname.trim()) {
                        name_by_group_id.entry(sid).or_insert(sname);
                    }
                }
            }
        }
    }
    let cx_state5 = home_root.join(".codex").join("state_5.sqlite");
    if cx_state5.is_file() {
        if let Ok(ro) = open_sqlite_readonly_no_wal_sidecar(&cx_state5) {
            let _ = ro.busy_timeout(std::time::Duration::from_millis(300));
            if let Ok(mut stmt) = ro.prepare("SELECT id, name FROM thread_sections") {
                if let Ok(rows) =
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                {
                    for (sid, sname) in rows.flatten() {
                        if !sname.trim().is_empty() && !is_valid_uuid(sname.trim()) {
                            name_by_group_id.entry(sid).or_insert(sname);
                        }
                    }
                }
            }
        }
    }

    let mut desired_memberships: Vec<(String, String, String)> = Vec::new(); // (sec_id, sec_name, conv_id)
    let mut queued_cids: HashSet<String> = HashSet::new();

    // (a) Direct `conversation_summaries.db::group_id` scan (recovers host conversations lacking bindings!)
    let sum_db = ag_root.join("conversation_summaries.db");
    if sum_db.is_file() {
        if let Ok(ro) = open_sqlite_readonly_no_wal_sidecar(&sum_db) {
            let _ = ro.busy_timeout(std::time::Duration::from_millis(400));
            if let Ok(mut stmt) = ro.prepare(
                "SELECT conversation_id, group_id FROM conversation_summaries WHERE COALESCE(group_id, '') != ''",
            ) {
                if let Ok(rows) =
                    stmt.query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                {
                    for (cid, gid) in rows.flatten() {
                        if let Some(gname) = name_by_group_id.get(&gid) {
                            if queued_cids.insert(cid.clone()) {
                                desired_memberships.push((gid, gname.clone(), cid));
                            }
                        }
                    }
                }
            }
        }
    }

    // (b) Canonical `section_memberships` (bound `antigravity` OR native file present on disk)
    if let Some(c_conn) = canonical_conn {
        if let Ok(mut stmt) = c_conn.prepare(
            "SELECT m.session_id, g.section_id, g.name, COALESCE(b.native_session_id, '')
             FROM section_memberships m
             JOIN section_groups g ON g.section_id = m.section_id
             LEFT JOIN harness_session_bindings b
               ON b.session_id = m.session_id AND b.harness_id = 'antigravity'",
        ) {
            if let Ok(rows) = stmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            }) {
                for (canon_sid, sec_id, sec_name, bound_cid) in rows.flatten() {
                    if sec_name.trim().is_empty() || is_valid_uuid(sec_name.trim()) {
                        continue;
                    }
                    let cid = if !bound_cid.is_empty() {
                        Some(bound_cid)
                    } else {
                        let conv_db = ag_root
                            .join("conversations")
                            .join(format!("{canon_sid}.db"));
                        let ann_f = ag_root
                            .join("annotations")
                            .join(format!("{canon_sid}.pbtxt"));
                        if conv_db.is_file() || ann_f.is_file() {
                            Some(canon_sid)
                        } else {
                            None
                        }
                    };
                    if let Some(cid) = cid {
                        if queued_cids.insert(cid.clone()) {
                            desired_memberships.push((sec_id, sec_name, cid));
                        }
                    }
                }
            }
        }
    }

    let cfg_path = gemini_home.join("config").join("config.json");
    let mut group_id_realignments: Vec<(String, String, String)> = Vec::new(); // (cid, resolved_gid, sec_name)
    for (sec_id, sec_name, cid) in desired_memberships {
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
                if backup_before_repair_write(home_root, &cfg_path, now_ms, &mut backed_up)? {
                    out.backups_created += 1;
                }
                if let Some(resolved_gid) = upsert_antigravity_conversation_group_member(
                    &gemini_home,
                    &sec_id,
                    &sec_name,
                    &cid,
                )? {
                    if resolved_gid != sec_id {
                        group_id_realignments.push((cid, resolved_gid, sec_name));
                    }
                }
            }
        }
    }

    // P2-2: keep `conversation_summaries.db::group_id` and `annotations/<cid>.pbtxt::conversation_group_id`
    // aligned with the resolved native group UUID in `config.json` when name-matched to an existing group!
    if options.apply && !group_id_realignments.is_empty() {
        let mut titles_by_cid: HashMap<String, String> = HashMap::new();
        if sum_db.is_file() {
            if backup_before_repair_write(home_root, &sum_db, now_ms, &mut backed_up)? {
                out.backups_created += 1;
            }
            let mut conn = Connection::open_with_flags(
                &sum_db,
                OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            )
            .map_err(|e| map_sqlite_busy(e, &sum_db))?;
            conn.busy_timeout(std::time::Duration::from_millis(1_500))?;
            let tx = begin_immediate_tx(&mut conn, &sum_db)?;
            for (cid, resolved_gid, _) in &group_id_realignments {
                tx.execute(
                    "UPDATE conversation_summaries SET group_id = ?1
                     WHERE conversation_id = ?2 AND COALESCE(group_id, '') != ?1",
                    params![resolved_gid, cid],
                )?;
                if let Ok(Some(title)) = tx
                    .query_row(
                        "SELECT title FROM conversation_summaries WHERE conversation_id = ?1",
                        [cid],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    titles_by_cid.insert(cid.clone(), title);
                }
            }
            tx.commit().map_err(|e| map_sqlite_busy(e, &sum_db))?;
            let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
        }
        for (cid, resolved_gid, sec_name) in &group_id_realignments {
            let ann_path = ag_root.join("annotations").join(format!("{cid}.pbtxt"));
            if !ann_path.is_file() {
                continue;
            }
            let parsed = parse_antigravity_annotation_pbtxt(&ann_path);
            let needs_update = parsed
                .as_ref()
                .map(|a| a.conversation_group_id.as_deref() != Some(resolved_gid.as_str()))
                .unwrap_or(true);
            if needs_update {
                if backup_before_repair_write(home_root, &ann_path, now_ms, &mut backed_up)? {
                    out.backups_created += 1;
                }
                let title = parsed
                    .as_ref()
                    .and_then(|a| a.title.clone())
                    .filter(|s| !s.trim().is_empty())
                    .or_else(|| titles_by_cid.get(cid).cloned())
                    .unwrap_or_else(|| cid.clone());
                write_antigravity_annotation_with_meta(
                    &ag_root,
                    cid,
                    &title,
                    None,
                    Some(resolved_gid),
                    Some(sec_name),
                    now_ms,
                )?;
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
