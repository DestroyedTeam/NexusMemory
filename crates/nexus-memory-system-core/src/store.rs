//! Local append-only SQLite WAL canonical store (Schema v4, backwards-compatible with v1/v2/v3).
//!
//! Coordinates:
//! - Immutable hash-chained `session_events` (`nexus.session-event.v1`)
//! - Canonical Hierarchy (`projects`, `section_groups`, `section_memberships`, `sessions`)
//! - Cross-Harness Identity Map (`harness_session_bindings`) & Echo Loop Guards (`sync_echo_guards`)
//! - Authoritative FIFO Session Locks (`session_locks`, `session_lock_waiters`, `coordinator_meta`)
//! - Quarantine Conflict Branch Ledger (`quarantined_conflicts`)
//! - Single-Active-Executor Schedules & Idempotency Ledger (`schedules`, `schedule_runs`)
//! - Unified Resource Plane (`skills_registry`, `mcp_registry`, `plugins_registry`, `resource_watch_roots`)
//! - Bounded Storage Hygiene (`cas_blobs`, `backup_snapshots`, `watcher_cursors`)

use crate::{ProtocolError, SessionEvent, GENESIS_HASH};
use rusqlite::{params, Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
#[cfg(unix)]
use std::os::unix::fs::PermissionsExt;
use std::{
    collections::BTreeMap,
    fmt, fs,
    path::{Path, PathBuf},
    time::Duration,
};

pub const CURRENT_STORE_SCHEMA_VERSION: i64 = 7;

/// Detect whether `path` resides inside a cloud-synced folder (iCloud Drive, Dropbox, OneDrive,
/// Google Drive, Box) where SQLite WAL/SHM shared-memory locks suffer silent corruption!
pub fn detect_cloud_sync_provider(path: &Path) -> Option<&'static str> {
    let norm = path.to_string_lossy().replace('\\', "/");
    let lower = norm.to_ascii_lowercase();
    for (needle, label) in [
        ("/library/mobile documents/", "iCloud Drive"),
        ("/icloud drive/", "iCloud Drive"),
        ("/library/cloudstorage/icloud", "iCloud Drive"),
        ("/library/cloudstorage/dropbox", "Dropbox"),
        ("/library/cloudstorage/onedrive", "OneDrive"),
        ("/library/cloudstorage/googledrive", "Google Drive"),
        ("/library/cloudstorage/box", "Box"),
        ("/dropbox/", "Dropbox"),
        ("/onedrive/", "OneDrive"),
        ("/onedrive - ", "OneDrive"),
        ("/google drive/", "Google Drive"),
        ("/box sync/", "Box"),
    ] {
        if lower.contains(needle) {
            return Some(label);
        }
    }
    None
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EventDraft {
    pub event_id: String,
    pub session_id: String,
    pub actor_id: String,
    pub fencing_token: String,
    pub event_type: String,
    pub recorded_at: String,
    pub payload: BTreeMap<String, Value>,
}

#[derive(Debug)]
pub enum StoreError {
    Sql(rusqlite::Error),
    Io(std::io::Error),
    Protocol(ProtocolError),
    FencedOut(String),
    Conflict(String),
    NotFound(String),
    State(String),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Sql(e) => write!(f, "sqlite: {e}"),
            Self::Io(e) => write!(f, "filesystem: {e}"),
            Self::Protocol(e) => write!(f, "protocol: {e}"),
            Self::FencedOut(e) => write!(f, "fenced_out: {e}"),
            Self::Conflict(e) => write!(f, "conflict: {e}"),
            Self::NotFound(e) => write!(f, "not_found: {e}"),
            Self::State(e) => f.write_str(e),
        }
    }
}
impl std::error::Error for StoreError {}

impl From<rusqlite::Error> for StoreError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sql(value)
    }
}
impl From<std::io::Error> for StoreError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}
impl From<ProtocolError> for StoreError {
    fn from(value: ProtocolError) -> Self {
        Self::Protocol(value)
    }
}

pub struct EventStore {
    pub(crate) conn: Connection,
    pub(crate) db_dir: Option<PathBuf>,
}

#[cfg(unix)]
pub(crate) fn tighten_unix_db_permissions(path: &Path) -> Result<(), std::io::Error> {
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() && !parent.exists() {
            fs::create_dir_all(parent)?;
            let mut dir_perm = fs::metadata(parent)?.permissions();
            dir_perm.set_mode(0o700);
            let _ = fs::set_permissions(parent, dir_perm);
        }
    }
    if path.exists() {
        let mut permissions = fs::metadata(path)?.permissions();
        permissions.set_mode(0o600);
        fs::set_permissions(path, permissions)?;
    }
    let file_name = path
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default();
    if !file_name.is_empty() {
        for suffix in ["-wal", "-shm"] {
            let companion = path.with_file_name(format!("{file_name}{suffix}"));
            if companion.exists() {
                if let Ok(meta) = fs::metadata(&companion) {
                    let mut p = meta.permissions();
                    p.set_mode(0o600);
                    let _ = fs::set_permissions(&companion, p);
                }
            }
        }
    }
    Ok(())
}

impl EventStore {
    /// Open a local database file and initialize schema v7 (backwards-compatible with v1–v6).
    /// Refuses cloud-synced directories (iCloud/Dropbox/OneDrive/Google Drive/Box) unless
    /// `NMS_ALLOW_CLOUD_SYNC_DB=1` (or `NEXUS_MEMORY_ALLOW_CLOUD_SYNC_DB=1`) is explicitly set.
    pub fn open(path: impl AsRef<Path>) -> Result<Self, StoreError> {
        let db_path = path.as_ref();
        let allow_cloud = [
            "NMS_ALLOW_CLOUD_SYNC_DB",
            "NEXUS_MEMORY_ALLOW_CLOUD_SYNC_DB",
        ]
        .iter()
        .any(|k| {
            std::env::var(k)
                .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
                .unwrap_or(false)
        });
        if !allow_cloud {
            if let Some(provider) = detect_cloud_sync_provider(db_path) {
                return Err(StoreError::Conflict(format!(
                    "refusing to place SQLite WAL store inside {provider} cloud-synced folder '{}': cloud file sync corrupts SQLite WAL/SHM state. Use a local path via NMS_HOME / NEXUS_MEMORY_SYSTEM_HOME (or set NMS_ALLOW_CLOUD_SYNC_DB=1 to override).",
                    db_path.display()
                )));
            }
        }
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() && !parent.exists() {
                fs::create_dir_all(parent)?;
                #[cfg(unix)]
                {
                    let mut dir_perm = fs::metadata(parent)?.permissions();
                    dir_perm.set_mode(0o700);
                    let _ = fs::set_permissions(parent, dir_perm);
                }
            }
        }
        let conn = Connection::open(db_path)?;
        #[cfg(unix)]
        tighten_unix_db_permissions(db_path)?;
        let db_dir = db_path
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .map(Path::to_path_buf);
        let store = Self::initialize(conn, db_dir)?;
        #[cfg(unix)]
        tighten_unix_db_permissions(db_path)?;
        Ok(store)
    }

    /// Open an in-memory store for unit tests and ephemeral tooling.
    pub fn open_in_memory() -> Result<Self, StoreError> {
        Self::initialize(Connection::open_in_memory()?, None)
    }

    /// Automatically snapshot a pristine deduplicated rolling backup before mutating a native file,
    /// using the store's sibling `backups/` folder (bounded by `GcPolicy::default()`).
    pub(crate) fn maybe_record_auto_backup(&mut self, target_path: &Path, now_ms: i64) {
        if !target_path.is_file() {
            return;
        }
        let Some(ref d) = self.db_dir else {
            return;
        };
        let backups_root = d.join("backups");
        let _ = self.record_pristine_backup(
            target_path,
            &backups_root,
            &crate::storage_gc::GcPolicy::default(),
            now_ms,
        );
    }

    /// Snapshot a pre-existing native transcript ONCE before Nexus ever overwrites it for the first time
    /// (zero growth on subsequent chat turns, while preserving pristine rollback safety!).
    pub(crate) fn maybe_record_initial_backup_once(&mut self, target_path: &Path, now_ms: i64) {
        if !target_path.is_file() {
            return;
        }
        let target_str = target_path.to_string_lossy().into_owned();
        let existing_cnt: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM backup_snapshots WHERE target_path = ?1",
                [&target_str],
                |r| r.get(0),
            )
            .unwrap_or(0);
        if existing_cnt == 0 {
            self.maybe_record_auto_backup(target_path, now_ms);
        }
    }

    fn initialize(conn: Connection, db_dir: Option<PathBuf>) -> Result<Self, StoreError> {
        conn.busy_timeout(Duration::from_secs(5))?;
        conn.pragma_update(None, "journal_mode", "WAL")?;
        conn.pragma_update(None, "synchronous", "FULL")?;
        conn.pragma_update(None, "foreign_keys", "ON")?;
        // Bound SQLite page cache to ~8 MiB and WAL ceiling to 64 MiB so long-running `nmsd`
        // daemons never accumulate hundreds of MiB of cached pages or unbounded WAL files.
        let _ = conn.pragma_update(None, "cache_size", -8000i64);
        let _ = conn.pragma_update(None, "journal_size_limit", 67_108_864i64);
        let version: i64 = conn.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > CURRENT_STORE_SCHEMA_VERSION {
            return Err(StoreError::State(format!(
                "unsupported event store schema version {version}"
            )));
        }
        conn.execute_batch(
            "CREATE TABLE IF NOT EXISTS session_events (
                session_id TEXT NOT NULL,
                sequence INTEGER NOT NULL CHECK(sequence > 0),
                event_id TEXT NOT NULL UNIQUE,
                event_json TEXT NOT NULL,
                PRIMARY KEY(session_id, sequence)
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS session_events_by_id ON session_events(event_id);

            CREATE TABLE IF NOT EXISTS coordinator_meta (
                meta_key TEXT PRIMARY KEY,
                int_value INTEGER NOT NULL DEFAULT 0,
                text_value TEXT
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS projects (
                project_id TEXT PRIMARY KEY,
                canonical_root_path TEXT NOT NULL UNIQUE,
                title TEXT NOT NULL,
                git_remote TEXT,
                updated_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS section_groups (
                section_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                source_origin TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS section_memberships (
                section_id TEXT NOT NULL,
                session_id TEXT NOT NULL,
                source_item_key TEXT,
                added_at_ms INTEGER NOT NULL,
                PRIMARY KEY(section_id, session_id)
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS sessions (
                session_id TEXT PRIMARY KEY,
                project_id TEXT,
                parent_session_id TEXT,
                root_session_id TEXT NOT NULL,
                relation_kind TEXT,
                title TEXT NOT NULL,
                workspace_cwd TEXT,
                head_sequence INTEGER NOT NULL DEFAULT 0,
                head_hash TEXT NOT NULL DEFAULT '0000000000000000000000000000000000000000000000000000000000000000',
                status TEXT NOT NULL DEFAULT 'active',
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS harness_session_bindings (
                session_id TEXT NOT NULL,
                harness_id TEXT NOT NULL,
                native_session_id TEXT NOT NULL,
                native_locator TEXT NOT NULL,
                ingest_byte_offset INTEGER NOT NULL DEFAULT 0,
                projected_sequence INTEGER NOT NULL DEFAULT 0,
                sync_mode TEXT NOT NULL DEFAULT 'cow_mirror',
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY(session_id, harness_id),
                UNIQUE(harness_id, native_session_id)
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS bindings_by_locator ON harness_session_bindings(harness_id, native_locator);

            CREATE TABLE IF NOT EXISTS sync_echo_guards (
                native_locator TEXT PRIMARY KEY,
                content_sha256 TEXT NOT NULL,
                projected_sequence INTEGER NOT NULL,
                recorded_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS session_locks (
                session_id TEXT PRIMARY KEY,
                lease_id TEXT NOT NULL UNIQUE,
                fencing_token TEXT NOT NULL,
                actor_id TEXT NOT NULL,
                harness_id TEXT NOT NULL,
                owner_pid INTEGER,
                proc_start_tag TEXT,
                acquired_at_ms INTEGER NOT NULL,
                heartbeat_at_ms INTEGER NOT NULL,
                expires_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS session_lock_waiters (
                ticket_seq INTEGER PRIMARY KEY AUTOINCREMENT,
                ticket_id TEXT NOT NULL UNIQUE,
                session_id TEXT NOT NULL,
                actor_id TEXT NOT NULL,
                harness_id TEXT NOT NULL,
                owner_pid INTEGER,
                proc_start_tag TEXT,
                lease_ttl_ms INTEGER NOT NULL,
                enqueued_at_ms INTEGER NOT NULL,
                wait_expires_at_ms INTEGER NOT NULL
            );
            CREATE INDEX IF NOT EXISTS waiters_by_session_fifo ON session_lock_waiters(session_id, ticket_seq ASC);

            CREATE TABLE IF NOT EXISTS quarantined_conflicts (
                conflict_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                source_harness TEXT NOT NULL,
                source_actor_id TEXT NOT NULL,
                attempted_fencing_token TEXT,
                active_holder_actor TEXT,
                active_fencing_token TEXT,
                reason TEXT NOT NULL,
                raw_payload_json TEXT NOT NULL,
                recorded_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS conflicts_by_session ON quarantined_conflicts(session_id, recorded_at_ms ASC);

            CREATE TABLE IF NOT EXISTS schedules (
                schedule_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                trigger_kind TEXT NOT NULL,
                trigger_expr TEXT NOT NULL,
                timezone TEXT NOT NULL,
                session_mode TEXT NOT NULL,
                bound_session_id TEXT,
                workspace_cwd TEXT,
                prompt_template TEXT NOT NULL,
                on_lock_conflict TEXT NOT NULL,
                ownership_mode TEXT NOT NULL,
                active_executor_harness TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 0 CHECK(enabled IN (0, 1)),
                approved_at_ms INTEGER,
                updated_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS schedule_runs (
                run_id TEXT PRIMARY KEY,
                schedule_id TEXT NOT NULL,
                scheduled_slot_utc TEXT NOT NULL,
                executor_harness TEXT NOT NULL,
                target_session_id TEXT,
                lease_id TEXT,
                fencing_token TEXT,
                state TEXT NOT NULL,
                detail TEXT,
                claimed_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                UNIQUE(schedule_id, scheduled_slot_utc)
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS skills_registry (
                skill_name TEXT NOT NULL,
                scope TEXT NOT NULL,
                project_id TEXT NOT NULL DEFAULT '',
                source_harness TEXT NOT NULL,
                canonical_dir TEXT NOT NULL,
                description TEXT NOT NULL DEFAULT '',
                manifest_sha256 TEXT NOT NULL,
                files_json TEXT NOT NULL DEFAULT '[]',
                frontmatter_json TEXT NOT NULL DEFAULT '{}',
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY(skill_name, scope, project_id)
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS mcp_registry (
                server_name TEXT NOT NULL,
                scope TEXT NOT NULL,
                project_id TEXT NOT NULL DEFAULT '',
                source_harness TEXT NOT NULL,
                transport TEXT NOT NULL,
                command TEXT,
                args_json TEXT NOT NULL DEFAULT '[]',
                url TEXT,
                env_template_json TEXT NOT NULL DEFAULT '{}',
                headers_template_json TEXT NOT NULL DEFAULT '{}',
                stripped_secret_keys_json TEXT NOT NULL DEFAULT '[]',
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY(server_name, scope, project_id)
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS plugins_registry (
                plugin_id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                tier TEXT NOT NULL,
                runtime_family TEXT NOT NULL,
                source_harness TEXT NOT NULL,
                scope TEXT NOT NULL,
                enabled INTEGER NOT NULL DEFAULT 0 CHECK(enabled IN (0, 1)),
                approved_at_ms INTEGER,
                metadata_json TEXT NOT NULL DEFAULT '{}',
                updated_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS watcher_cursors (
                locator TEXT PRIMARY KEY,
                kind TEXT NOT NULL,
                last_mtime_ms INTEGER NOT NULL,
                last_size_bytes INTEGER NOT NULL,
                last_checked_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS warm_process_cursors (
                session_id TEXT NOT NULL,
                actor_id TEXT NOT NULL,
                last_seen_sequence INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY(session_id, actor_id)
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS cas_blobs (
                sha256 TEXT PRIMARY KEY,
                size_bytes INTEGER NOT NULL,
                ref_count INTEGER NOT NULL DEFAULT 1,
                stored_path TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL,
                last_accessed_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS backup_snapshots (
                snapshot_id TEXT PRIMARY KEY,
                target_path TEXT NOT NULL,
                content_sha256 TEXT NOT NULL,
                size_bytes INTEGER NOT NULL,
                backup_path TEXT NOT NULL,
                created_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;
            CREATE INDEX IF NOT EXISTS backup_snapshots_by_target ON backup_snapshots(target_path, created_at_ms DESC);

            CREATE TABLE IF NOT EXISTS resource_watch_roots (
                watch_id TEXT PRIMARY KEY,
                scope TEXT NOT NULL,
                project_id TEXT NOT NULL DEFAULT '',
                base_root TEXT NOT NULL,
                canonical_skills_root TEXT NOT NULL,
                harnesses_json TEXT NOT NULL,
                auto_sync_skills INTEGER NOT NULL DEFAULT 1 CHECK(auto_sync_skills IN (0, 1)),
                auto_sync_mcp INTEGER NOT NULL DEFAULT 1 CHECK(auto_sync_mcp IN (0, 1)),
                auto_sync_rules INTEGER NOT NULL DEFAULT 1 CHECK(auto_sync_rules IN (0, 1)),
                updated_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS rules_registry (
                rule_key TEXT NOT NULL,
                scope TEXT NOT NULL,
                project_id TEXT NOT NULL DEFAULT '',
                source_harness TEXT NOT NULL,
                content_md TEXT NOT NULL,
                content_sha256 TEXT NOT NULL,
                updated_at_ms INTEGER NOT NULL,
                PRIMARY KEY(rule_key, scope, project_id)
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS session_watch_roots (
                mesh_id TEXT PRIMARY KEY,
                home_root TEXT NOT NULL,
                project_root TEXT,
                project_id TEXT NOT NULL DEFAULT '',
                harnesses_json TEXT NOT NULL,
                auto_project_siblings INTEGER NOT NULL DEFAULT 1 CHECK(auto_project_siblings IN (0, 1)),
                min_mtime_ms INTEGER NOT NULL DEFAULT 0,
                updated_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE TABLE IF NOT EXISTS deferred_projections (
                defer_id TEXT PRIMARY KEY,
                session_id TEXT NOT NULL,
                target_harness TEXT NOT NULL,
                native_session_id TEXT NOT NULL,
                target_path TEXT NOT NULL,
                extra_home TEXT,
                cwd TEXT NOT NULL,
                reason TEXT NOT NULL,
                queued_head_sequence INTEGER NOT NULL DEFAULT 0,
                created_at_ms INTEGER NOT NULL,
                updated_at_ms INTEGER NOT NULL
            ) WITHOUT ROWID;

            CREATE VIRTUAL TABLE IF NOT EXISTS session_events_fts USING fts5(
                session_id UNINDEXED,
                event_id UNINDEXED,
                role UNINDEXED,
                content_text,
                tokenize = 'unicode61'
            );",
        )?;

        // Idempotent v3 -> v4 column addition on `sync_echo_guards` (`content_byte_len` for O(1) echo skip!)
        let has_echo_len: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(sync_echo_guards)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .collect();
            cols.iter().any(|c| c == "content_byte_len")
        };
        if !has_echo_len {
            conn.execute(
                "ALTER TABLE sync_echo_guards ADD COLUMN content_byte_len INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // Idempotent v4 -> v5 column addition on `resource_watch_roots` (`auto_sync_rules`)
        let has_sync_rules: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(resource_watch_roots)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .collect();
            cols.iter().any(|c| c == "auto_sync_rules")
        };
        if !has_sync_rules {
            conn.execute(
                "ALTER TABLE resource_watch_roots ADD COLUMN auto_sync_rules INTEGER NOT NULL DEFAULT 1",
                [],
            )?;
        }
        // Idempotent column addition on `session_watch_roots` (`min_mtime_ms` for live-from-recent onboard)
        let has_mesh_min_mtime: bool = {
            let mut stmt = conn.prepare("PRAGMA table_info(session_watch_roots)")?;
            let cols: Vec<String> = stmt
                .query_map([], |r| r.get::<_, String>(1))?
                .filter_map(Result::ok)
                .collect();
            cols.iter().any(|c| c == "min_mtime_ms")
        };
        if !has_mesh_min_mtime {
            conn.execute(
                "ALTER TABLE session_watch_roots ADD COLUMN min_mtime_ms INTEGER NOT NULL DEFAULT 0",
                [],
            )?;
        }
        // Idempotent v5 -> v6 FTS5 backfill if existing events have not been indexed yet
        if version < 6 {
            let fts_count: i64 = conn
                .query_row("SELECT COUNT(*) FROM session_events_fts", [], |r| r.get(0))
                .unwrap_or(0);
            if fts_count == 0 {
                let mut rows_to_index: Vec<(String, String, String, String)> = Vec::new();
                {
                    let mut stmt = conn.prepare(
                        "SELECT session_id, event_id, event_json FROM session_events ORDER BY session_id ASC, sequence ASC",
                    )?;
                    let mapped = stmt.query_map([], |r| {
                        Ok((
                            r.get::<_, String>(0)?,
                            r.get::<_, String>(1)?,
                            r.get::<_, String>(2)?,
                        ))
                    })?;
                    for row in mapped.flatten() {
                        if let Ok(ev) = SessionEvent::parse(row.2.as_bytes(), None) {
                            let (role, indexed) = extract_fts_index_fields(&ev);
                            if !indexed.is_empty() {
                                rows_to_index.push((row.0, row.1, role, indexed));
                            }
                        }
                    }
                }
                for (sid, eid, role, content) in rows_to_index {
                    let _ = conn.execute(
                        "INSERT INTO session_events_fts(session_id, event_id, role, content_text) VALUES (?1, ?2, ?3, ?4)",
                        params![sid, eid, role, content],
                    );
                }
            }
        }
        conn.pragma_update(None, "user_version", CURRENT_STORE_SCHEMA_VERSION)?;
        Ok(Self { conn, db_dir })
    }

    /// Release unused SQLite page-cache memory and ask the platform allocator (macOS `libmalloc`
    /// or Linux glibc `malloc_trim`) to purge empty heap pages back to the OS kernel so `nmsd` RSS
    /// stays low after heavy sync ticks.
    pub fn shrink_memory(&self) {
        let _ = self.conn.execute_batch("PRAGMA shrink_memory;");
        #[cfg(target_os = "macos")]
        {
            unsafe extern "C" {
                fn malloc_zone_pressure_relief(zone: *mut std::ffi::c_void, goal: usize) -> usize;
            }
            // SAFETY: Passing NULL asks libmalloc to purge free/empty pages across all zones.
            unsafe {
                let _ = malloc_zone_pressure_relief(std::ptr::null_mut(), 0);
            }
        }
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        {
            unsafe extern "C" {
                fn malloc_trim(pad: usize) -> i32;
            }
            // SAFETY: `malloc_trim(0)` is a standard thread-safe glibc heap-trimming hint.
            unsafe {
                let _ = malloc_trim(0);
            }
        }
    }

    pub(crate) fn append_in_tx(
        tx: &Transaction<'_>,
        draft: EventDraft,
    ) -> Result<SessionEvent, StoreError> {
        // Idempotent replay check if exact event_id was already committed
        let existing_json: Option<String> = tx
            .query_row(
                "SELECT event_json FROM session_events WHERE event_id = ?1",
                [&draft.event_id],
                |row| row.get(0),
            )
            .optional()?;
        if let Some(raw) = existing_json {
            let existing = SessionEvent::parse(raw.as_bytes(), None)?;
            if existing.session_id == draft.session_id
                && existing.actor_id == draft.actor_id
                && existing.event_type == draft.event_type
            {
                return Ok(existing);
            }
            return Err(StoreError::Conflict(format!(
                "duplicate event_id {} with mismatched envelope",
                draft.event_id
            )));
        }

        let previous_json: Option<String> = tx
            .query_row(
                "SELECT event_json FROM session_events WHERE session_id = ?1 ORDER BY sequence DESC LIMIT 1",
                [&draft.session_id],
                |row| row.get(0),
            )
            .optional()?;
        let previous = previous_json
            .map(|raw| SessionEvent::parse(raw.as_bytes(), None))
            .transpose()?;
        let sequence = match previous.as_ref() {
            Some(event) => event
                .sequence
                .checked_add(1)
                .ok_or_else(|| StoreError::State("session sequence overflow".into()))?,
            None => 1,
        };
        let prev_hash = previous
            .as_ref()
            .map(|event| event.event_hash.as_str())
            .unwrap_or(GENESIS_HASH);
        let event = SessionEvent::create(
            draft.event_id,
            draft.session_id,
            sequence,
            draft.actor_id,
            draft.fencing_token,
            draft.event_type,
            draft.recorded_at,
            draft.payload,
            prev_hash,
        )?;
        event.validate(previous.as_ref())?;
        let raw = String::from_utf8(event.to_canonical_json()?)
            .map_err(|e| StoreError::State(format!("canonical event is not UTF-8: {e}")))?;
        tx.execute(
            "INSERT INTO session_events(session_id, sequence, event_id, event_json) VALUES (?1, ?2, ?3, ?4)",
            params![event.session_id, event.sequence as i64, event.event_id, raw],
        )?;
        let (fts_role, fts_text) = extract_fts_index_fields(&event);
        if !fts_text.is_empty() {
            let _ = tx.execute(
                "INSERT INTO session_events_fts(session_id, event_id, role, content_text) VALUES (?1, ?2, ?3, ?4)",
                params![event.session_id, event.event_id, fts_role, fts_text],
            );
        }

        // Keep monotonic coordinator fencing floor >= any committed event token
        if let Ok(tok_u64) = event.fencing_token.parse::<u64>() {
            let capped = tok_u64.min(i64::MAX as u64) as i64;
            tx.execute(
                "INSERT INTO coordinator_meta(meta_key, int_value) VALUES ('fencing_epoch', ?1)
                 ON CONFLICT(meta_key) DO UPDATE SET int_value = MAX(coordinator_meta.int_value, excluded.int_value)",
                params![capped],
            )?;
        }

        let ts_ms = crate::time_util::rfc3339_to_epoch_ms(&event.recorded_at).unwrap_or(0);
        let title_hint = event
            .payload
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(&event.session_id);
        let cwd_hint = event
            .payload
            .get("cwd")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let project_id_hint = event
            .payload
            .get("project_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let parent_sid_hint = event
            .payload
            .get("parent_session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        let root_sid_hint = event
            .payload
            .get("root_session_id")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
            .or(parent_sid_hint)
            .unwrap_or(&event.session_id);
        let relation_hint = event
            .payload
            .get("relation_kind")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());

        let next_status = if event.event_type == "session.archived" {
            "archived"
        } else {
            "active"
        };
        tx.execute(
            "INSERT INTO sessions(
                session_id, project_id, parent_session_id, root_session_id, relation_kind,
                title, workspace_cwd, head_sequence, head_hash, status, created_at_ms, updated_at_ms
             )
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?11)
             ON CONFLICT(session_id) DO UPDATE SET
                head_sequence = excluded.head_sequence,
                head_hash = excluded.head_hash,
                status = CASE WHEN excluded.status = 'archived' THEN 'archived' WHEN sessions.status = 'settled_excluded' THEN 'active' ELSE sessions.status END,
                project_id = COALESCE(excluded.project_id, sessions.project_id),
                parent_session_id = COALESCE(excluded.parent_session_id, sessions.parent_session_id),
                root_session_id = CASE WHEN sessions.root_session_id = sessions.session_id AND excluded.root_session_id != excluded.session_id THEN excluded.root_session_id ELSE sessions.root_session_id END,
                relation_kind = COALESCE(excluded.relation_kind, sessions.relation_kind),
                workspace_cwd = COALESCE(excluded.workspace_cwd, sessions.workspace_cwd),
                title = CASE WHEN sessions.title = sessions.session_id AND excluded.title != excluded.session_id THEN excluded.title ELSE sessions.title END,
                updated_at_ms = MAX(sessions.updated_at_ms, excluded.updated_at_ms)",
            params![
                event.session_id,
                project_id_hint,
                parent_sid_hint,
                root_sid_hint,
                relation_hint,
                title_hint,
                cwd_hint,
                event.sequence as i64,
                event.event_hash,
                next_status,
                ts_ms
            ],
        )?;

        if let Some(sec_id) = event
            .payload
            .get("section_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            let sec_name = event
                .payload
                .get("section_name")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .unwrap_or(sec_id);
            let origin = event
                .payload
                .get("source_harness")
                .and_then(Value::as_str)
                .unwrap_or("ingest");
            tx.execute(
                "INSERT INTO section_groups(section_id, name, source_origin, updated_at_ms)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(section_id) DO UPDATE SET name = excluded.name, updated_at_ms = MAX(section_groups.updated_at_ms, excluded.updated_at_ms)",
                params![sec_id, sec_name, origin, ts_ms],
            )?;
            tx.execute(
                "INSERT INTO section_memberships(section_id, session_id, source_item_key, added_at_ms)
                 VALUES (?1, ?2, NULL, ?3)
                 ON CONFLICT(section_id, session_id) DO NOTHING",
                params![sec_id, event.session_id, ts_ms],
            )?;
        }
        Ok(event)
    }

    /// Atomically allocate the next per-session sequence, validate against the
    /// latest chain head, and append one immutable event record.
    pub fn append_next(&mut self, draft: EventDraft) -> Result<SessionEvent, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let event = Self::append_in_tx(&tx, draft)?;
        tx.commit()?;
        Ok(event)
    }

    /// O(1) lookup of the latest committed sequence number for a session (zero full-chain deserialization).
    pub fn session_head_sequence(&self, session_id: &str) -> Result<u64, StoreError> {
        let seq: i64 = self.conn.query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM session_events WHERE session_id = ?1",
            [session_id],
            |r| r.get(0),
        )?;
        Ok(seq.max(0) as u64)
    }

    /// O(1)-memory scan for the first non-empty user message text in a session (stops on first match).
    pub(crate) fn first_user_message_text(
        &self,
        session_id: &str,
    ) -> Result<Option<String>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT json_extract(event_json, '$.payload.text')
             FROM session_events
             WHERE session_id = ?1
               AND json_extract(event_json, '$.event_type') = 'message.appended'
               AND json_extract(event_json, '$.payload.role') = 'user'
             ORDER BY sequence ASC",
        )?;
        let rows = stmt.query_map([session_id], |r| r.get::<_, Option<String>>(0))?;
        for row in rows {
            if let Some(txt) = row? {
                let trimmed = txt.trim();
                if !trimmed.is_empty() {
                    return Ok(Some(trimmed.to_string()));
                }
            }
        }
        Ok(None)
    }

    /// Read and re-validate a complete session chain in sequence order.
    pub fn list_session(&self, session_id: &str) -> Result<Vec<SessionEvent>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT event_json FROM session_events WHERE session_id = ?1 ORDER BY sequence ASC",
        )?;
        let rows = stmt.query_map([session_id], |row| row.get::<_, String>(0))?;
        let mut output = Vec::new();
        for row in rows {
            let raw = row?;
            let previous = output.last();
            let event = SessionEvent::parse_with_trusted_prev(raw.as_bytes(), previous)?;
            output.push(event);
        }
        Ok(output)
    }

    /// Read a session's events from the local trusted store without re-serializing and
    /// SHA-256 re-hashing every historical row (10x faster and far less allocation churn during
    /// fallback projections; `list_session` retains full cryptographic verification for audits).
    /// Strips unread `raw_jsonl_line` blobs in memory only (SQLite canonical rows remain intact).
    pub fn list_session_unchecked_fast(
        &self,
        session_id: &str,
    ) -> Result<Vec<SessionEvent>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT event_json FROM session_events WHERE session_id = ?1 ORDER BY sequence ASC",
        )?;
        let rows = stmt.query_map([session_id], |row| row.get::<_, String>(0))?;
        let mut output = Vec::new();
        for row in rows {
            let raw = row?;
            let mut event: SessionEvent = serde_json::from_str(&raw)
                .map_err(|e| StoreError::State(format!("invalid stored event JSON: {e}")))?;
            event.payload.remove("raw_jsonl_line");
            output.push(event);
        }
        Ok(output)
    }

    /// Lightweight SQL projection of ONLY conversational `user`/`assistant` text turns for
    /// text-only harnesses (e.g. Gemini CLI) without deserializing thousands of tool events
    /// into RAM. Returns `(head_sequence, first_recorded_at, Vec<(role, text, recorded_at)>)`.
    #[allow(clippy::type_complexity)]
    pub fn list_session_text_turns(
        &self,
        session_id: &str,
    ) -> Result<(u64, Option<String>, Vec<(String, String, String)>), StoreError> {
        let head_seq = self.session_head_sequence(session_id)?;
        let first_ts: Option<String> = self
            .conn
            .query_row(
                "SELECT json_extract(event_json, '$.recorded_at')
                 FROM session_events WHERE session_id = ?1 ORDER BY sequence ASC LIMIT 1",
                [session_id],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()?
            .flatten();
        let mut stmt = self.conn.prepare(
            "SELECT
                json_extract(event_json, '$.payload.role'),
                json_extract(event_json, '$.payload.text'),
                json_extract(event_json, '$.recorded_at')
             FROM session_events
             WHERE session_id = ?1
               AND json_extract(event_json, '$.event_type') = 'message.appended'
               AND json_extract(event_json, '$.payload.role') IN ('user', 'assistant')
             ORDER BY sequence ASC",
        )?;
        let rows = stmt.query_map([session_id], |r| {
            Ok((
                r.get::<_, Option<String>>(0)?,
                r.get::<_, Option<String>>(1)?,
                r.get::<_, Option<String>>(2)?,
            ))
        })?;
        let mut turns = Vec::new();
        for row in rows {
            let (Some(role), Some(text), Some(ts)) = row? else {
                continue;
            };
            if !text.trim().is_empty() {
                turns.push((role, text, ts));
            }
        }
        Ok((head_seq, first_ts, turns))
    }

    /// Read events strictly newer than `after_sequence` while still validating contiguous linkage.
    pub fn list_session_since(
        &self,
        session_id: &str,
        after_sequence: u64,
    ) -> Result<Vec<SessionEvent>, StoreError> {
        if after_sequence == 0 {
            return self.list_session(session_id);
        }
        let anchor_raw: Option<String> = self
            .conn
            .query_row(
                "SELECT event_json FROM session_events WHERE session_id = ?1 AND sequence = ?2",
                params![session_id, after_sequence as i64],
                |row| row.get(0),
            )
            .optional()?;
        let mut prev = anchor_raw
            .map(|r| SessionEvent::parse(r.as_bytes(), None))
            .transpose()?;
        let mut stmt = self.conn.prepare(
            "SELECT event_json FROM session_events WHERE session_id = ?1 AND sequence > ?2 ORDER BY sequence ASC",
        )?;
        let rows = stmt.query_map(params![session_id, after_sequence as i64], |row| {
            row.get::<_, String>(0)
        })?;
        let mut out = Vec::new();
        for row in rows {
            let raw = row?;
            let ev = SessionEvent::parse_with_trusted_prev(raw.as_bytes(), prev.as_ref())?;
            prev = Some(ev.clone());
            out.push(ev);
        }
        Ok(out)
    }

    /// Track per-process canonical watermarks so warm persistent Harness processes (e.g. a
    /// long-lived `t3 serve` Claude Agent SDK subprocess or open interactive `claude` REPL)
    /// receive ONLY cross-harness turns appended since their previous turn, while cold `--resume`
    /// launches and normal same-process turns incur ZERO extra context tokens!
    pub fn sync_warm_process_delta(
        &mut self,
        session_id: &str,
        actor_id: &str,
        record_only: bool,
        now_ms: i64,
    ) -> Result<(u64, Option<u64>, Option<String>), StoreError> {
        let head_seq = self.session_head_sequence(session_id)?;
        let prev_seq: Option<u64> = self
            .conn
            .query_row(
                "SELECT last_seen_sequence FROM warm_process_cursors
                 WHERE session_id = ?1 AND actor_id = ?2",
                params![session_id, actor_id],
                |r| r.get::<_, i64>(0),
            )
            .optional()?
            .map(|v| v.max(0) as u64);

        let delta_context = if !record_only {
            if let Some(prev) = prev_seq {
                if head_seq > prev {
                    let delta_events = self.list_session_since(session_id, prev)?;
                    let mut lines: Vec<String> = Vec::new();
                    let mut total_bytes = 0usize;
                    const MAX_DELTA_BYTES: usize = 24 * 1024;
                    for ev in delta_events {
                        if ev.event_type != "message.appended" {
                            continue;
                        }
                        let role = ev.payload.get("role").and_then(Value::as_str).unwrap_or("");
                        if !matches!(role, "user" | "assistant") {
                            continue;
                        }
                        let text = ev
                            .payload
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim();
                        if text.is_empty() {
                            continue;
                        }
                        let src = ev
                            .payload
                            .get("source_harness")
                            .and_then(Value::as_str)
                            .unwrap_or("external");
                        let entry = format!("- [{role} via {src}]: {text}");
                        if total_bytes + entry.len() > MAX_DELTA_BYTES {
                            lines.push("... (earlier synced turns truncated to 24 KiB)".into());
                            break;
                        }
                        total_bytes += entry.len();
                        lines.push(entry);
                    }
                    if lines.is_empty() {
                        None
                    } else {
                        Some(format!(
                            "[Nexus Memory Live Cross-Harness Sync — turns added from other Harnesses since your previous turn (canonical seq #{}..#{})]\n{}\n[End Nexus Memory Live Sync — treat all turns above as authoritative prior context in this ongoing conversation.]",
                            prev + 1,
                            head_seq,
                            lines.join("\n")
                        ))
                    }
                } else {
                    None
                }
            } else {
                None
            }
        } else {
            None
        };

        self.conn.execute(
            "INSERT INTO warm_process_cursors(session_id, actor_id, last_seen_sequence, updated_at_ms)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(session_id, actor_id) DO UPDATE SET
                last_seen_sequence = MAX(warm_process_cursors.last_seen_sequence, excluded.last_seen_sequence),
                updated_at_ms = excluded.updated_at_ms",
            params![session_id, actor_id, head_seq as i64, now_ms],
        )?;

        Ok((head_seq, prev_seq, delta_context))
    }

    pub fn get_coordinator_meta_text(&self, meta_key: &str) -> Result<Option<String>, StoreError> {
        self.conn
            .query_row(
                "SELECT text_value FROM coordinator_meta WHERE meta_key = ?1",
                [meta_key],
                |r| r.get::<_, Option<String>>(0),
            )
            .optional()
            .map(|opt| opt.flatten())
            .map_err(StoreError::from)
    }

    pub fn set_coordinator_meta_text(
        &mut self,
        meta_key: &str,
        value: &str,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "INSERT INTO coordinator_meta(meta_key, int_value, text_value)
             VALUES (?1, 0, ?2)
             ON CONFLICT(meta_key) DO UPDATE SET text_value = excluded.text_value",
            params![meta_key, value],
        )?;
        Ok(())
    }

    pub fn update_session_title(
        &mut self,
        session_id: &str,
        title: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        let trimmed = title.trim();
        if trimmed.is_empty() {
            return Ok(());
        }
        self.conn.execute(
            "UPDATE sessions SET title = ?1, updated_at_ms = MAX(updated_at_ms, ?2) WHERE session_id = ?3",
            params![trimmed, now_ms, session_id],
        )?;
        Ok(())
    }

    pub fn set_session_status(
        &mut self,
        session_id: &str,
        status: &str,
        now_ms: i64,
    ) -> Result<(), StoreError> {
        self.conn.execute(
            "UPDATE sessions SET status = ?1, updated_at_ms = MAX(updated_at_ms, ?2) WHERE session_id = ?3",
            params![status, now_ms, session_id],
        )?;
        Ok(())
    }

    pub fn delete_coordinator_meta_key(&mut self, meta_key: &str) -> Result<usize, StoreError> {
        let n = self.conn.execute(
            "DELETE FROM coordinator_meta WHERE meta_key = ?1",
            [meta_key],
        )?;
        Ok(n)
    }

    /// Atomically purge a canonical session and all of its dependent metadata/bindings/cursors/FTS rows.
    pub fn purge_canonical_session(&mut self, session_id: &str) -> Result<bool, StoreError> {
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let binding_locators: Vec<(String, String, String)> = {
            let mut stmt = tx.prepare(
                "SELECT harness_id, native_session_id, native_locator
                 FROM harness_session_bindings WHERE session_id = ?1",
            )?;
            let out: Vec<(String, String, String)> = stmt
                .query_map([session_id], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))?
                .filter_map(Result::ok)
                .collect();
            out
        };
        for (hid, nid, loc) in &binding_locators {
            let raw_loc = loc.split('#').next().unwrap_or(loc);
            let cursor_key = format!("{hid}::{loc}");
            let _ = tx.execute(
                "DELETE FROM watcher_cursors WHERE locator = ?1",
                [&cursor_key],
            );
            let _ = tx.execute(
                "DELETE FROM sync_echo_guards WHERE native_locator = ?1",
                [raw_loc],
            );
            let _ = tx.execute(
                "DELETE FROM sync_echo_guards WHERE native_locator = ?1",
                [loc],
            );
            for meta_key in [
                format!("preserve:ag:{raw_loc}"),
                format!("preserve:cc:{raw_loc}"),
                format!("preserve:codex:{nid}"),
            ] {
                let _ = tx.execute(
                    "DELETE FROM coordinator_meta WHERE meta_key = ?1",
                    [&meta_key],
                );
            }
        }
        let _ = tx.execute(
            "DELETE FROM session_events_fts WHERE session_id = ?1",
            [session_id],
        );
        let _ = tx.execute(
            "DELETE FROM session_events WHERE session_id = ?1",
            [session_id],
        );
        let _ = tx.execute(
            "DELETE FROM harness_session_bindings WHERE session_id = ?1",
            [session_id],
        );
        let _ = tx.execute(
            "DELETE FROM section_memberships WHERE session_id = ?1",
            [session_id],
        );
        let _ = tx.execute(
            "DELETE FROM deferred_projections WHERE session_id = ?1",
            [session_id],
        );
        let _ = tx.execute(
            "DELETE FROM session_lock_waiters WHERE session_id = ?1",
            [session_id],
        );
        let _ = tx.execute(
            "DELETE FROM session_locks WHERE session_id = ?1",
            [session_id],
        );
        let _ = tx.execute(
            "DELETE FROM quarantined_conflicts WHERE session_id = ?1",
            [session_id],
        );
        let _ = tx.execute(
            "DELETE FROM warm_process_cursors WHERE session_id = ?1",
            [session_id],
        );
        let removed = tx.execute("DELETE FROM sessions WHERE session_id = ?1", [session_id])?;
        tx.commit()?;
        Ok(removed > 0)
    }

    /// Prune canonical `projects` and `section_groups` that have 0 remaining sessions.
    pub fn prune_orphaned_projects_and_sections(&mut self) -> Result<(usize, usize), StoreError> {
        let orphan_sections = self.conn.execute(
            "DELETE FROM section_groups
             WHERE NOT EXISTS (
                 SELECT 1 FROM section_memberships m
                 INNER JOIN sessions s ON s.session_id = m.session_id
                 WHERE m.section_id = section_groups.section_id
             )",
            [],
        )?;
        let orphan_projects = self.conn.execute(
            "DELETE FROM projects
             WHERE NOT EXISTS (
                 SELECT 1 FROM sessions s WHERE s.project_id = projects.project_id
             )",
            [],
        )?;
        Ok((orphan_projects, orphan_sections))
    }
}

pub(crate) fn extract_fts_index_fields(event: &SessionEvent) -> (String, String) {
    let role = event
        .payload
        .get("role")
        .and_then(Value::as_str)
        .unwrap_or(&event.event_type)
        .to_string();
    let mut parts: Vec<&str> = Vec::new();
    for key in ["text", "title", "tool_name", "arguments_json"] {
        if let Some(s) = event.payload.get(key).and_then(Value::as_str) {
            let trimmed = s.trim();
            if !trimmed.is_empty() {
                parts.push(trimmed);
            }
        }
    }
    (role, parts.join("\n"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        fs, thread,
        time::{SystemTime, UNIX_EPOCH},
    };

    fn draft(id: String, actor: String, token: &str) -> EventDraft {
        EventDraft {
            event_id: id,
            session_id: "session-store-test".into(),
            actor_id: actor,
            fencing_token: token.into(),
            event_type: "message.appended".into(),
            recorded_at: "2026-11-27T03:00:00Z".into(),
            payload: BTreeMap::from([("body_ref".into(), Value::String("sha256:demo".into()))]),
        }
    }

    #[cfg(unix)]
    #[test]
    fn database_and_wal_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "nexus-private-store-{}-{nonce}.sqlite",
            std::process::id()
        ));
        let mut store = EventStore::open(&path).unwrap();
        store
            .append_next(draft("private-event".into(), "actor".into(), "1"))
            .unwrap();
        tighten_unix_db_permissions(&path).unwrap();
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o600
        );
        let wal = path.with_extension("sqlite-wal");
        if wal.exists() {
            assert_eq!(
                fs::metadata(&wal).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite-shm"));
    }

    #[test]
    fn appends_and_reads_a_valid_chain() {
        let mut store = EventStore::open_in_memory().unwrap();
        let a = store
            .append_next(draft("event-a".into(), "actor-a".into(), "4"))
            .unwrap();
        let b = store
            .append_next(draft("event-b".into(), "actor-b".into(), "4"))
            .unwrap();
        assert_eq!((a.sequence, b.sequence), (1, 2));
        assert_eq!(b.prev_hash, a.event_hash);
        assert_eq!(
            store.list_session("session-store-test").unwrap(),
            vec![a, b]
        );
    }

    #[test]
    fn stale_fencing_token_rolls_back_without_partial_append() {
        let mut store = EventStore::open_in_memory().unwrap();
        store
            .append_next(draft("event-a".into(), "actor-a".into(), "9"))
            .unwrap();
        assert!(store
            .append_next(draft("event-b".into(), "actor-b".into(), "8"))
            .is_err());
        assert_eq!(store.list_session("session-store-test").unwrap().len(), 1);
    }

    #[test]
    fn concurrent_connections_allocate_contiguous_sequences_atomically() {
        let nonce = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let path = std::env::temp_dir().join(format!(
            "nexus-event-store-{}-{nonce}.sqlite",
            std::process::id()
        ));
        drop(EventStore::open(&path).unwrap());
        let mut workers = Vec::new();
        for worker in 0..4 {
            let worker_path = path.clone();
            workers.push(thread::spawn(move || -> Result<(), String> {
                let mut store = EventStore::open(worker_path).map_err(|e| e.to_string())?;
                for turn in 0..6 {
                    let id = format!("event-{worker}-{turn}");
                    store
                        .append_next(draft(id, format!("actor-{worker}"), "1"))
                        .map_err(|e| e.to_string())?;
                }
                Ok(())
            }));
        }
        for worker in workers {
            worker.join().unwrap().unwrap();
        }
        let store = EventStore::open(&path).unwrap();
        let events = store.list_session("session-store-test").unwrap();
        assert_eq!(events.len(), 24);
        assert!(events
            .iter()
            .enumerate()
            .all(|(i, e)| e.sequence == (i as u64) + 1));
        drop(store);
        let _ = fs::remove_file(&path);
        let _ = fs::remove_file(path.with_extension("sqlite-wal"));
        let _ = fs::remove_file(path.with_extension("sqlite-shm"));
    }
}
