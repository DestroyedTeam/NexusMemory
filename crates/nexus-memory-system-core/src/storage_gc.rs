//! Storage Hygiene, Deduplicated Rolling Backup Retention, Content-Addressed Blob Store (CAS),
//! Orphan Temp-File Sweep, and SQLite WAL / Memory Reclamation (`nexus gc` & `nexus doctor`).
//!
//! Directly eliminates unbounded backup growth, WAL bloat, stale temp files, and memory creep:
//! 1. **Content-Addressed Deduplicated Backups**: Identical file bytes are stored ONCE under
//!    `<backups_root>/<sha256[..2]>/<sha256>.bak` (`0600`) and strictly capped by
//!    `max_backups_per_target`, `max_total_backup_bytes`, and `max_backup_age_ms`.
//! 2. **Content-Addressed Blob Store (CAS)**: Payloads > 64 KiB externalize to `<blobs_root>/<sha256[..2]>/<sha256>`
//!    with reference counting and automatic GC sweep.
//! 3. **Orphan Temp Cleanup**: Reaps crash-interrupted `.nexus-tmp-*` and `.cow-tmp-*` files.
//! 4. **SQLite WAL & Memory Reclamation**: Runs `PRAGMA wal_checkpoint(TRUNCATE)`, `PRAGMA optimize`,
//!    and `PRAGMA shrink_memory` so SQLite WAL never grows unboundedly and unused page cache returns to OS.

use crate::adapters::{atomic_write_private, sha256_hex};
use crate::store::{EventStore, StoreError};
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub const CAS_INLINE_THRESHOLD_BYTES: usize = 65_536;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcPolicy {
    pub max_backups_per_target: usize,
    pub max_total_backup_bytes: u64,
    pub max_backup_age_ms: i64,
    pub max_echo_guard_age_ms: i64,
    pub max_conflict_age_ms: i64,
    pub max_schedule_runs_per_schedule: usize,
    pub orphan_tmp_age_ms: i64,
}

impl Default for GcPolicy {
    fn default() -> Self {
        Self {
            max_backups_per_target: 5,
            max_total_backup_bytes: 64 * 1024 * 1024, // 64 MiB hard ceiling
            max_backup_age_ms: 14 * 24 * 60 * 60 * 1_000,
            max_echo_guard_age_ms: 7 * 24 * 60 * 60 * 1_000,
            max_conflict_age_ms: 30 * 24 * 60 * 60 * 1_000,
            max_schedule_runs_per_schedule: 200,
            orphan_tmp_age_ms: 10 * 60 * 1_000,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BackupSnapshotRecord {
    pub snapshot_id: String,
    pub target_path: String,
    pub content_sha256: String,
    pub size_bytes: u64,
    pub backup_path: String,
    pub created_at_ms: i64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CasBlobRecord {
    pub sha256: String,
    pub size_bytes: u64,
    pub ref_count: i64,
    pub stored_path: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MaintenanceGcReport {
    pub backups_pruned: usize,
    pub backup_files_deleted: usize,
    pub backup_bytes_reclaimed: u64,
    pub remaining_backup_bytes: u64,
    pub cas_blobs_pruned: usize,
    pub cas_bytes_reclaimed: u64,
    pub echo_guards_pruned: usize,
    pub watcher_cursors_pruned: usize,
    pub conflicts_pruned: usize,
    pub schedule_runs_pruned: usize,
    pub orphan_tmps_deleted: usize,
    pub wal_checkpoint_busy: i64,
    pub wal_checkpoint_log_frames: i64,
    pub wal_checkpoint_checkpointed_frames: i64,
    pub process_max_rss_kib: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DoctorReport {
    pub schema_version: i64,
    pub session_count: usize,
    pub event_count: usize,
    pub binding_count: usize,
    pub active_lock_count: usize,
    pub quarantined_conflict_count: usize,
    pub skill_count: usize,
    pub mcp_server_count: usize,
    pub plugin_count: usize,
    pub schedule_count: usize,
    pub backup_snapshot_count: usize,
    pub total_backup_bytes: u64,
    pub cas_blob_count: usize,
    pub total_cas_bytes: u64,
    pub resource_watch_root_count: usize,
    pub process_max_rss_kib: u64,
}

/// Read current process peak RSS in KiB (Unix `getrusage`; 0 fallback elsewhere).
pub fn current_process_max_rss_kib() -> u64 {
    #[cfg(unix)]
    {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a valid zero-initialized `libc::rusage`.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage as *mut libc::rusage) } == 0 {
            let raw = usage.ru_maxrss.max(0) as u64;
            // macOS reports `ru_maxrss` in bytes; Linux reports KiB!
            #[cfg(target_os = "macos")]
            {
                return raw / 1024;
            }
            #[cfg(not(target_os = "macos"))]
            {
                return raw;
            }
        }
        0
    }
    #[cfg(not(unix))]
    {
        0
    }
}

/// Read current process live RSS in KiB (exact resident set size on macOS/Linux;
/// falls back to `current_process_max_rss_kib()` if unavailable).
pub fn current_process_rss_kib() -> u64 {
    #[cfg(target_os = "linux")]
    {
        if let Ok(statm) = fs::read_to_string("/proc/self/statm") {
            if let Some(pages) = statm
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse::<u64>().ok())
            {
                let page_sz = unsafe { libc::sysconf(libc::_SC_PAGESIZE) }.max(4096) as u64;
                return pages.saturating_mul(page_sz) / 1024;
            }
        }
        current_process_max_rss_kib()
    }
    #[cfg(target_os = "macos")]
    {
        let pid = std::process::id().to_string();
        if let Ok(out) = std::process::Command::new("/bin/ps")
            .args(["-o", "rss=", "-p", &pid])
            .stdin(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .output()
        {
            if out.status.success() {
                if let Ok(kib) = String::from_utf8_lossy(&out.stdout).trim().parse::<u64>() {
                    return kib;
                }
            }
        }
        current_process_max_rss_kib()
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos")))]
    {
        current_process_max_rss_kib()
    }
}

/// Read cumulative user + system CPU time of the current process in milliseconds.
pub fn current_process_cpu_time_ms() -> u64 {
    #[cfg(unix)]
    {
        let mut usage: libc::rusage = unsafe { std::mem::zeroed() };
        // SAFETY: `usage` is a valid zero-initialized `libc::rusage`.
        if unsafe { libc::getrusage(libc::RUSAGE_SELF, &mut usage as *mut libc::rusage) } == 0 {
            let u_ms = (usage.ru_utime.tv_sec.max(0) as u64)
                .saturating_mul(1000)
                .saturating_add((usage.ru_utime.tv_usec.max(0) as u64) / 1000);
            let s_ms = (usage.ru_stime.tv_sec.max(0) as u64)
                .saturating_mul(1000)
                .saturating_add((usage.ru_stime.tv_usec.max(0) as u64) / 1000);
            return u_ms.saturating_add(s_ms);
        }
        0
    }
    #[cfg(not(unix))]
    {
        0
    }
}

impl EventStore {
    /// Store bytes into content-addressed blob storage (`<blobs_root>/<aa>/<sha256>`) with SHA-256 dedup!
    pub fn put_cas_blob(
        &mut self,
        blobs_root: &Path,
        data: &[u8],
        now_ms: i64,
    ) -> Result<CasBlobRecord, StoreError> {
        let sha = sha256_hex(data);
        let shard = &sha[..2];
        let blob_path = blobs_root.join(shard).join(&sha);
        if !blob_path.is_file() {
            atomic_write_private(&blob_path, data)?;
        }
        let path_str = blob_path.to_string_lossy().into_owned();
        self.conn.execute(
            "INSERT INTO cas_blobs(sha256, size_bytes, ref_count, stored_path, created_at_ms, last_accessed_ms)
             VALUES (?1, ?2, 1, ?3, ?4, ?4)
             ON CONFLICT(sha256) DO UPDATE SET
                ref_count = cas_blobs.ref_count + 1,
                last_accessed_ms = excluded.last_accessed_ms",
            params![sha, data.len() as i64, path_str, now_ms],
        )?;
        let ref_count: i64 = self.conn.query_row(
            "SELECT ref_count FROM cas_blobs WHERE sha256 = ?1",
            [&sha],
            |r| r.get(0),
        )?;
        Ok(CasBlobRecord {
            sha256: sha,
            size_bytes: data.len() as u64,
            ref_count,
            stored_path: path_str,
        })
    }

    /// Decrement a CAS blob's reference count (eligible for disk deletion on next GC tick when <= 0).
    pub fn release_cas_blob(&mut self, sha256: &str) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE cas_blobs SET ref_count = MAX(0, ref_count - 1) WHERE sha256 = ?1",
            [sha256],
        )?;
        Ok(())
    }

    pub fn get_cas_blob(&self, sha256: &str) -> Result<Option<Vec<u8>>, StoreError> {
        let path_opt: Option<String> = self
            .conn
            .query_row(
                "SELECT stored_path FROM cas_blobs WHERE sha256 = ?1",
                [sha256],
                |r| r.get(0),
            )
            .optional()?;
        let Some(p) = path_opt else {
            return Ok(None);
        };
        let pb = PathBuf::from(p);
        if !pb.is_file() {
            return Ok(None);
        }
        Ok(Some(fs::read(pb)?))
    }

    /// Snapshot an existing file into deduplicated rolling backups before mutation, then enforce retention immediately!
    pub fn record_pristine_backup(
        &mut self,
        target_path: &Path,
        backups_root: &Path,
        policy: &GcPolicy,
        now_ms: i64,
    ) -> Result<Option<BackupSnapshotRecord>, StoreError> {
        if !target_path.is_file() {
            return Ok(None);
        }
        let target_str = target_path.to_string_lossy().into_owned();
        let bytes = fs::read(target_path)?;
        let sha = sha256_hex(&bytes);

        // If latest snapshot for `target_path` already has the exact same SHA-256, reuse it (0 growth!)
        let latest: Option<(String, String, i64, String, i64)> = self
            .conn
            .query_row(
                "SELECT snapshot_id, content_sha256, size_bytes, backup_path, created_at_ms
                 FROM backup_snapshots WHERE target_path = ?1
                 ORDER BY created_at_ms DESC LIMIT 1",
                [&target_str],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?;
        if let Some((sid, prev_sha, sz, bpath, cts)) = latest {
            if prev_sha == sha && Path::new(&bpath).is_file() {
                return Ok(Some(BackupSnapshotRecord {
                    snapshot_id: sid,
                    target_path: target_str,
                    content_sha256: prev_sha,
                    size_bytes: sz.max(0) as u64,
                    backup_path: bpath,
                    created_at_ms: cts,
                }));
            }
        }

        let shard = &sha[..2];
        let bak_path = backups_root.join(shard).join(format!("{sha}.bak"));
        if !bak_path.is_file() {
            atomic_write_private(&bak_path, &bytes)?;
        }
        let bak_str = bak_path.to_string_lossy().into_owned();
        let snap_seed = format!("{target_str}:{sha}:{now_ms}");
        let snap_id = format!("bak_{}", &sha256_hex(snap_seed.as_bytes())[..20]);

        self.conn.execute(
            "INSERT OR REPLACE INTO backup_snapshots(
                snapshot_id, target_path, content_sha256, size_bytes, backup_path, created_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            params![
                snap_id,
                target_str,
                sha,
                bytes.len() as i64,
                bak_str,
                now_ms
            ],
        )?;

        // Immediately enforce per-target & global byte ceilings so backups NEVER grow unboundedly!
        let _ = self.prune_backups(policy, now_ms)?;

        Ok(Some(BackupSnapshotRecord {
            snapshot_id: snap_id,
            target_path: target_str,
            content_sha256: sha,
            size_bytes: bytes.len() as u64,
            backup_path: bak_str,
            created_at_ms: now_ms,
        }))
    }

    /// Restore the latest pristine backup snapshot for `target_path` atomically.
    pub fn restore_latest_backup(&self, target_path: &Path) -> Result<bool, StoreError> {
        let target_str = target_path.to_string_lossy().into_owned();
        let bak_opt: Option<String> = self
            .conn
            .query_row(
                "SELECT backup_path FROM backup_snapshots WHERE target_path = ?1
                 ORDER BY created_at_ms DESC LIMIT 1",
                [&target_str],
                |r| r.get(0),
            )
            .optional()?;
        let Some(bak_path) = bak_opt else {
            return Ok(false);
        };
        let pb = PathBuf::from(bak_path);
        if !pb.is_file() {
            return Ok(false);
        }
        let bytes = fs::read(&pb)?;
        let digest = sha256_hex(&bytes);
        let now_ms = crate::time_util::now_epoch_ms();
        let _ = self.conn.execute(
            "INSERT INTO sync_echo_guards(native_locator, content_sha256, projected_sequence, recorded_at_ms, content_byte_len)
             VALUES (?1, ?2, 0, ?3, ?4)
             ON CONFLICT(native_locator) DO UPDATE SET
                content_sha256 = excluded.content_sha256,
                recorded_at_ms = excluded.recorded_at_ms,
                content_byte_len = excluded.content_byte_len",
            params![target_str, digest, now_ms, bytes.len() as i64],
        );
        atomic_write_private(target_path, &bytes)?;
        Ok(true)
    }

    fn prune_backups(
        &mut self,
        policy: &GcPolicy,
        now_ms: i64,
    ) -> Result<(usize, usize, u64, u64), StoreError> {
        let mut to_delete_ids: HashSet<String> = HashSet::new();

        // 1. Prune backups older than `max_backup_age_ms`
        if policy.max_backup_age_ms > 0 {
            let cutoff = now_ms.saturating_sub(policy.max_backup_age_ms);
            let mut stmt = self
                .conn
                .prepare("SELECT snapshot_id FROM backup_snapshots WHERE created_at_ms < ?1")?;
            for row in stmt.query_map([cutoff], |r| r.get::<_, String>(0))? {
                to_delete_ids.insert(row?);
            }
        }

        // 2. Enforce `max_backups_per_target` (keep newest N per target_path)
        let targets: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT DISTINCT target_path FROM backup_snapshots")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(0))?;
            rows.filter_map(Result::ok).collect()
        };
        for target in targets {
            let mut stmt = self.conn.prepare(
                "SELECT snapshot_id FROM backup_snapshots WHERE target_path = ?1
                 ORDER BY created_at_ms DESC, snapshot_id DESC",
            )?;
            let ids: Vec<String> = stmt
                .query_map([&target], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            for excess in ids.into_iter().skip(policy.max_backups_per_target) {
                to_delete_ids.insert(excess);
            }
        }

        for sid in &to_delete_ids {
            self.conn
                .execute("DELETE FROM backup_snapshots WHERE snapshot_id = ?1", [sid])?;
        }
        let mut pruned_rows = to_delete_ids.len();

        // 3. Enforce global `max_total_backup_bytes` ceiling by evicting oldest snapshots first!
        loop {
            let distinct_bytes: i64 = self.conn.query_row(
                "SELECT COALESCE(SUM(sz), 0) FROM (
                    SELECT DISTINCT content_sha256, size_bytes AS sz FROM backup_snapshots
                 )",
                [],
                |r| r.get(0),
            )?;
            if (distinct_bytes.max(0) as u64) <= policy.max_total_backup_bytes {
                break;
            }
            let oldest: Option<String> = self
                .conn
                .query_row(
                    "SELECT snapshot_id FROM backup_snapshots ORDER BY created_at_ms ASC, snapshot_id ASC LIMIT 1",
                    [],
                    |r| r.get(0),
                )
                .optional()?;
            let Some(old_id) = oldest else { break };
            self.conn.execute(
                "DELETE FROM backup_snapshots WHERE snapshot_id = ?1",
                [&old_id],
            )?;
            pruned_rows += 1;
        }

        // 4. Delete unreferenced `.bak` files on disk (check remaining live hashes!)
        let mut live_paths: HashSet<String> = HashSet::new();
        let mut backup_roots: HashSet<PathBuf> = HashSet::new();
        {
            let mut stmt = self
                .conn
                .prepare("SELECT DISTINCT backup_path FROM backup_snapshots")?;
            for row in stmt.query_map([], |r| r.get::<_, String>(0))? {
                let bp = row?;
                if let Some(root) = Path::new(&bp).parent().and_then(Path::parent) {
                    backup_roots.insert(root.to_path_buf());
                }
                live_paths.insert(bp);
            }
        }

        let mut files_deleted = 0usize;
        let mut bytes_reclaimed = 0u64;
        for broot in backup_roots {
            if let Ok(shards) = fs::read_dir(&broot) {
                for shard_ent in shards.flatten() {
                    if shard_ent.path().is_dir() {
                        if let Ok(files) = fs::read_dir(shard_ent.path()) {
                            for f_ent in files.flatten() {
                                let fp = f_ent.path();
                                if fp.extension().and_then(|e| e.to_str()) == Some("bak") {
                                    let fp_str = fp.to_string_lossy().into_owned();
                                    if !live_paths.contains(&fp_str) {
                                        let sz = fs::metadata(&fp).map(|m| m.len()).unwrap_or(0);
                                        if fs::remove_file(&fp).is_ok() {
                                            files_deleted += 1;
                                            bytes_reclaimed += sz;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }

        let remaining_bytes: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(sz), 0) FROM (
                SELECT DISTINCT content_sha256, size_bytes AS sz FROM backup_snapshots
             )",
            [],
            |r| r.get(0),
        )?;

        Ok((
            pruned_rows,
            files_deleted,
            bytes_reclaimed,
            remaining_bytes.max(0) as u64,
        ))
    }

    /// Execute full bounded storage hygiene, orphan temp cleanup, CAS sweep, and SQLite WAL/RAM reclamation!
    pub fn run_maintenance_gc(
        &mut self,
        policy: &GcPolicy,
        scan_tmp_dirs: &[&Path],
        now_ms: i64,
    ) -> Result<MaintenanceGcReport, StoreError> {
        let (backups_pruned, backup_files_deleted, backup_bytes_reclaimed, remaining_backup_bytes) =
            self.prune_backups(policy, now_ms)?;

        // Also sweep any `.bak` files directly in `scan_tmp_dirs` if unreferenced
        let mut extra_bak_deleted = 0usize;
        let mut extra_bak_bytes = 0u64;
        let live_bak_paths: HashSet<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT DISTINCT backup_path FROM backup_snapshots")?;
            let out: HashSet<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            out
        };

        // 2. Sweep zero-refcount CAS blobs
        let mut cas_pruned = 0usize;
        let mut cas_bytes = 0u64;
        let dead_blobs: Vec<(String, String, i64)> = {
            let mut stmt = self.conn.prepare(
                "SELECT sha256, stored_path, size_bytes FROM cas_blobs WHERE ref_count <= 0",
            )?;
            let out: Vec<(String, String, i64)> = stmt
                .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .filter_map(Result::ok)
                .collect();
            out
        };
        for (sha, spath, sz) in dead_blobs {
            let pb = PathBuf::from(&spath);
            if pb.is_file() {
                let _ = fs::remove_file(&pb);
            }
            self.conn
                .execute("DELETE FROM cas_blobs WHERE sha256 = ?1", [&sha])?;
            cas_pruned += 1;
            cas_bytes += sz.max(0) as u64;
        }

        // 3. Prune stale echo guards, missing watcher cursors, old conflicts & excess schedule runs
        let echo_cutoff = now_ms.saturating_sub(policy.max_echo_guard_age_ms);
        let echo_guards_pruned = self.conn.execute(
            "DELETE FROM sync_echo_guards WHERE recorded_at_ms < ?1",
            [echo_cutoff],
        )?;

        let conflict_cutoff = now_ms.saturating_sub(policy.max_conflict_age_ms);
        let conflicts_pruned = self.conn.execute(
            "DELETE FROM quarantined_conflicts WHERE recorded_at_ms < ?1",
            [conflict_cutoff],
        )?;

        let mut watcher_cursors_pruned = 0usize;
        let all_cursors: Vec<String> = {
            let mut stmt = self.conn.prepare("SELECT locator FROM watcher_cursors")?;
            let out: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            out
        };
        for ckey in all_cursors {
            // Preserve virtual resource-watch cursors (`reswatch::<watch_id>`).
            if ckey.starts_with("reswatch::") {
                continue;
            }
            let raw_loc = ckey.split_once("::").map(|(_, r)| r).unwrap_or(&ckey);
            let file_part = raw_loc.split('#').next().unwrap_or(raw_loc);
            if !Path::new(file_part).exists() {
                self.conn
                    .execute("DELETE FROM watcher_cursors WHERE locator = ?1", [&ckey])?;
                watcher_cursors_pruned += 1;
            }
        }

        // Prune stale deferred projections older than `max_echo_guard_age_ms`
        let _ = self.conn.execute(
            "DELETE FROM deferred_projections WHERE updated_at_ms < ?1",
            [echo_cutoff],
        );

        let mut schedule_runs_pruned = 0usize;
        let sched_ids: Vec<String> = {
            let mut stmt = self
                .conn
                .prepare("SELECT DISTINCT schedule_id FROM schedule_runs")?;
            let out: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            out
        };
        for sid in sched_ids {
            let mut stmt = self.conn.prepare(
                "SELECT run_id FROM schedule_runs WHERE schedule_id = ?1
                 ORDER BY claimed_at_ms DESC",
            )?;
            let run_ids: Vec<String> = stmt
                .query_map([&sid], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            for old_rid in run_ids
                .into_iter()
                .skip(policy.max_schedule_runs_per_schedule)
            {
                self.conn
                    .execute("DELETE FROM schedule_runs WHERE run_id = ?1", [&old_rid])?;
                schedule_runs_pruned += 1;
            }
        }

        // 4. Clean orphaned `.nexus-tmp-*` / `.cow-tmp-*` files & unreferenced `.bak` files
        let mut orphan_tmps_deleted = 0usize;
        for dir in scan_tmp_dirs {
            if !dir.is_dir() {
                continue;
            }
            sweep_dir_orphans(
                dir,
                policy.orphan_tmp_age_ms,
                now_ms,
                &live_bak_paths,
                &mut orphan_tmps_deleted,
                &mut extra_bak_deleted,
                &mut extra_bak_bytes,
            );
        }

        // 5. Reclaim SQLite WAL space & page-cache RAM!
        // Run `PRAGMA optimize` BEFORE `wal_checkpoint(TRUNCATE)` so any `sqlite_stat1` writes
        // are checkpointed cleanly and `-wal` shrinks to 0 bytes!
        let _ = self.conn.execute_batch("PRAGMA optimize;");
        let (busy, log_frames, checkpointed): (i64, i64, i64) = self
            .conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .unwrap_or((0, 0, 0));
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");

        Ok(MaintenanceGcReport {
            backups_pruned,
            backup_files_deleted: backup_files_deleted + extra_bak_deleted,
            backup_bytes_reclaimed: backup_bytes_reclaimed + extra_bak_bytes,
            remaining_backup_bytes,
            cas_blobs_pruned: cas_pruned,
            cas_bytes_reclaimed: cas_bytes,
            echo_guards_pruned,
            watcher_cursors_pruned,
            conflicts_pruned,
            schedule_runs_pruned,
            orphan_tmps_deleted,
            wal_checkpoint_busy: busy,
            wal_checkpoint_log_frames: log_frames,
            wal_checkpoint_checkpointed_frames: checkpointed,
            process_max_rss_kib: current_process_max_rss_kib(),
        })
    }

    /// Generate a comprehensive health, storage, and memory diagnostic snapshot (`nexus doctor`).
    pub fn doctor_report(&self) -> Result<DoctorReport, StoreError> {
        let count_tbl = |sql: &str| -> Result<usize, StoreError> {
            let n: i64 = self.conn.query_row(sql, [], |r| r.get(0))?;
            Ok(n.max(0) as usize)
        };
        let schema_version: i64 = self
            .conn
            .pragma_query_value(None, "user_version", |r| r.get(0))?;
        let total_backup_bytes: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(sz), 0) FROM (SELECT DISTINCT content_sha256, size_bytes AS sz FROM backup_snapshots)",
            [],
            |r| r.get(0),
        )?;
        let total_cas_bytes: i64 = self.conn.query_row(
            "SELECT COALESCE(SUM(size_bytes), 0) FROM cas_blobs",
            [],
            |r| r.get(0),
        )?;

        Ok(DoctorReport {
            schema_version,
            session_count: count_tbl("SELECT COUNT(*) FROM sessions")?,
            event_count: count_tbl("SELECT COUNT(*) FROM session_events")?,
            binding_count: count_tbl("SELECT COUNT(*) FROM harness_session_bindings")?,
            active_lock_count: count_tbl("SELECT COUNT(*) FROM session_locks")?,
            quarantined_conflict_count: count_tbl("SELECT COUNT(*) FROM quarantined_conflicts")?,
            skill_count: count_tbl("SELECT COUNT(*) FROM skills_registry")?,
            mcp_server_count: count_tbl("SELECT COUNT(*) FROM mcp_registry")?,
            plugin_count: count_tbl("SELECT COUNT(*) FROM plugins_registry")?,
            schedule_count: count_tbl("SELECT COUNT(*) FROM schedules")?,
            backup_snapshot_count: count_tbl("SELECT COUNT(*) FROM backup_snapshots")?,
            total_backup_bytes: total_backup_bytes.max(0) as u64,
            cas_blob_count: count_tbl("SELECT COUNT(*) FROM cas_blobs")?,
            total_cas_bytes: total_cas_bytes.max(0) as u64,
            resource_watch_root_count: count_tbl("SELECT COUNT(*) FROM resource_watch_roots")?,
            process_max_rss_kib: current_process_max_rss_kib(),
        })
    }
}

fn sweep_dir_orphans(
    dir: &Path,
    orphan_age_ms: i64,
    now_ms: i64,
    live_bak_paths: &HashSet<String>,
    orphan_tmps_deleted: &mut usize,
    extra_bak_deleted: &mut usize,
    extra_bak_bytes: &mut u64,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for ent in entries.flatten() {
        let path = ent.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            sweep_dir_orphans(
                &path,
                orphan_age_ms,
                now_ms,
                live_bak_paths,
                orphan_tmps_deleted,
                extra_bak_deleted,
                extra_bak_bytes,
            );
            continue;
        }
        let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
        if name.contains(".nms-tmp-") || name.contains(".nexus-tmp-") || name.contains(".cow-tmp-")
        {
            let mtime_ms = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
            if now_ms.saturating_sub(mtime_ms) >= orphan_age_ms && fs::remove_file(&path).is_ok() {
                *orphan_tmps_deleted += 1;
            }
        } else if name.ends_with(".bak") {
            let pstr = path.to_string_lossy().into_owned();
            if !live_bak_paths.contains(&pstr) {
                let sz = meta.len();
                if fs::remove_file(&path).is_ok() {
                    *extra_bak_deleted += 1;
                    *extra_bak_bytes += sz;
                }
            }
        }
    }
    let _ = SystemTime::now();
}
