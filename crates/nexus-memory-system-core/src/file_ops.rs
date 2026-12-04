//! Concurrent, Optimistic-CAS Single & Transactional Batch File Operations (`nexus.file-ops.v1`).
//!
//! Design goals:
//! 1. **Zero global file lock**: separate sessions and concurrent OS writers operate freely in
//!    parallel across distinct paths without serializing file I/O through a global bottleneck.
//! 2. **Both Single/Sequential & Batch execution coexist cleanly**:
//!    - [`execute_single_op`] — lightweight single-file `create` / `update` / `upsert` / `delete` /
//!      `rename` / `mkdir` for small, occasional, or step-dependent mutations.
//!    - [`execute_batch`] — high-throughput multi-file mutations supporting mixed creates,
//!      updates, upserts, deletes, renames, and directory creation in one call, with explicit
//!      transaction semantics:
//!      - [`BatchMode::Atomic`] — Two-Phase Commit (2PC) with pre-flight CAS validation,
//!        same-directory atomic temp-file staging, commit-time CAS re-verification, and full
//!        reverse-order rollback on any mid-commit failure.
//!      - [`BatchMode::BestEffort`] — independent per-file optimistic CAS + atomic replacement
//!        returning exact `succeeded`, `skipped`, and `failed` lists (including `current_sha256`
//!        on concurrent modification so callers only re-read and retry the conflicted subset).
//! 3. **Workspace containment & symlink-escape defense**: rejects `..` traversal, out-of-workspace
//!    absolute paths, root-directory clobbering, and symlinks resolving outside `workspace_root`.
//! 4. **Cross-platform atomic replacement**: POSIX `rename(2)` on Unix and `MoveFileExW`
//!    (`MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH`) on Windows.

use crate::adapters::sha256_hex;
use crate::store::{EventDraft, EventStore, StoreError};
use crate::time_util::{now_epoch_ms, now_rfc3339_utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs::{self, File, OpenOptions};
use std::io::Write;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};

pub const FILE_OPS_SCHEMA_ID: &str = "nexus.file-ops.v1";

/// Compute lowercase hex SHA-256 of bytes for optimistic CAS `expected_sha256` preconditions.
pub fn sha256_bytes_hex(bytes: &[u8]) -> String {
    sha256_hex(bytes)
}

static TX_SEQ: AtomicU64 = AtomicU64::new(1);
static PATH_LOCK_TABLE: OnceLock<Mutex<HashMap<String, Arc<Mutex<()>>>>> = OnceLock::new();

struct PathLockGuard {
    _file_lock: Option<File>,
    _mem_guard: MutexGuard<'static, ()>,
}

struct SortedPathLocks {
    _guards: Vec<PathLockGuard>,
}

fn path_lock_key(path: &Path) -> String {
    let norm = path.to_string_lossy();
    #[cfg(windows)]
    let canonical = norm.to_ascii_lowercase();
    #[cfg(not(windows))]
    let canonical = norm.into_owned();
    sha256_hex(canonical.as_bytes())
}

/// Acquire deadlock-free, per-canonical-path advisory locks (both in-process and cross-process
/// via `File::lock()`) in strict lexicographical hash order.
///
/// Zero global file lock: operations touching distinct paths acquire distinct keys and execute
/// 100% concurrently in parallel across threads and OS processes.
fn acquire_sorted_path_locks(paths: &[&Path]) -> SortedPathLocks {
    let mut keys: Vec<String> = paths.iter().map(|p| path_lock_key(p)).collect();
    keys.sort();
    keys.dedup();

    let table = PATH_LOCK_TABLE.get_or_init(|| Mutex::new(HashMap::new()));
    let lock_dir = std::env::temp_dir().join("nms-file-cas-locks");
    let _ = fs::create_dir_all(&lock_dir);

    let mut guards = Vec::with_capacity(keys.len());
    for key in keys {
        let mutex_arc: Arc<Mutex<()>> = {
            let mut map = table.lock().unwrap_or_else(|e| e.into_inner());
            Arc::clone(
                map.entry(key.clone())
                    .or_insert_with(|| Arc::new(Mutex::new(()))),
            )
        };
        // Keep the Arc leaked-free via table lifetime; transmute guard lifetime to `'static`
        // safely because `PATH_LOCK_TABLE` never removes entries (`Arc` lives for process lifetime).
        let raw_ptr: *const Mutex<()> = Arc::as_ptr(&mutex_arc);
        // SAFETY: `mutex_arc` is stored permanently in the `'static` `PATH_LOCK_TABLE` map, so its
        // heap allocation outlives every `PathLockGuard` for the entire lifetime of the process.
        let static_ref: &'static Mutex<()> = unsafe { &*raw_ptr };
        let mem_guard = static_ref.lock().unwrap_or_else(|e| e.into_inner());

        let lock_file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(lock_dir.join(format!("{key}.lock")))
            .ok()
            .and_then(|f| f.lock().ok().map(|()| f));

        guards.push(PathLockGuard {
            _file_lock: lock_file,
            _mem_guard: mem_guard,
        });
    }
    SortedPathLocks { _guards: guards }
}

fn next_tx_id() -> String {
    let seq = TX_SEQ.fetch_add(1, Ordering::Relaxed);
    format!("tx-{}-{}-{}", std::process::id(), now_epoch_ms(), seq)
}

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOpKind {
    /// Create a brand-new file (fails with `already_exists` if present unless `overwrite = true`).
    Create,
    /// Modify an existing file (full replacement or unique `old_text` -> `new_text` patch).
    Update,
    /// Create or replace a file (supports optional `expected_sha256`, or `"absent"` to require new).
    Upsert,
    /// Remove an existing regular file or symlink (refuses directories; supports `ignore_missing`).
    Delete,
    /// Move / rename a file or directory inside the workspace (`path` -> `destination`).
    #[serde(alias = "move")]
    Rename,
    /// Create a directory (recursive when `create_parents = true`; idempotent if already a dir).
    Mkdir,
}

impl FileOpKind {
    pub fn as_str(self) -> &'static str {
        match self {
            FileOpKind::Create => "create",
            FileOpKind::Update => "update",
            FileOpKind::Upsert => "upsert",
            FileOpKind::Delete => "delete",
            FileOpKind::Rename => "rename",
            FileOpKind::Mkdir => "mkdir",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum BatchMode {
    /// Two-Phase Commit: all operations succeed or zero targets are mutated (auto-rollback).
    #[default]
    Atomic,
    /// Each operation runs independently with its own CAS check; partial failures keep succeeded files.
    BestEffort,
}

impl BatchMode {
    pub fn as_str(self) -> &'static str {
        match self {
            BatchMode::Atomic => "atomic",
            BatchMode::BestEffort => "best_effort",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOpRequest {
    pub op: FileOpKind,
    /// Target path (relative to `workspace_root` or absolute inside `workspace_root`).
    pub path: String,
    /// Destination path for `rename` / `move`.
    #[serde(default)]
    pub destination: Option<String>,
    /// UTF-8 file contents for `create`, `update`, or `upsert`.
    #[serde(default)]
    pub content: Option<String>,
    /// Base64-encoded binary contents (alternative to `content`).
    #[serde(default)]
    pub content_base64: Option<String>,
    /// Targeted substring replacement for `update` (mutually exclusive with `content`/`content_base64`).
    #[serde(default)]
    pub old_text: Option<String>,
    /// Replacement text when `old_text` is specified.
    #[serde(default)]
    pub new_text: Option<String>,
    /// When `true` with `old_text`, replaces all occurrences; when `false`, requires a single unique match.
    #[serde(default)]
    pub replace_all: bool,
    /// Optimistic CAS precondition: expected lowercase hex SHA-256 of the file prior to mutation
    /// (or `"absent"` for `upsert` to assert non-existence).
    #[serde(default)]
    pub expected_sha256: Option<String>,
    /// Optional optimistic CAS precondition for `rename` destination when `overwrite = true`.
    #[serde(default)]
    pub expected_dest_sha256: Option<String>,
    /// Allow overwriting an existing file on `create` or `rename`.
    #[serde(default)]
    pub overwrite: bool,
    /// Automatically create missing parent directories (default: `true`).
    #[serde(default = "default_true")]
    pub create_parents: bool,
    /// Make `delete` idempotent when target is already absent (returns `status: "skipped"`).
    #[serde(default)]
    pub ignore_missing: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchFileRequest {
    #[serde(default)]
    pub mode: BatchMode,
    #[serde(default)]
    pub dry_run: bool,
    pub ops: Vec<FileOpRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FileOpStatus {
    Applied,
    Skipped,
    Validated,
    Aborted,
    RolledBack,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FileOpOutcome {
    pub index: usize,
    pub op: FileOpKind,
    pub path: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub destination: Option<String>,
    pub status: FileOpStatus,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error_code: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub before_sha256: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub after_sha256: Option<String>,
    /// Populated on `concurrent_modification` / `already_exists` so callers know the live hash on disk.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub current_sha256: Option<String>,
    pub bytes_written: usize,
    pub created_parents: usize,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BatchStatus {
    Committed,
    DryRun,
    Aborted,
    RolledBack,
    PartialFailure,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BatchFileReport {
    pub schema: String,
    pub tx_id: String,
    pub workspace_root: String,
    pub mode: BatchMode,
    pub dry_run: bool,
    pub status: BatchStatus,
    pub rolled_back: bool,
    pub total_ops: usize,
    pub succeeded_count: usize,
    pub skipped_count: usize,
    pub failed_count: usize,
    pub succeeded_paths: Vec<String>,
    pub skipped_paths: Vec<String>,
    pub failed_paths: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub rollback_errors: Vec<String>,
    pub results: Vec<FileOpOutcome>,
}

#[derive(Debug, Clone)]
struct OpFailure {
    code: &'static str,
    message: String,
    current_sha256: Option<String>,
}

impl OpFailure {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            current_sha256: None,
        }
    }

    fn with_current(
        code: &'static str,
        message: impl Into<String>,
        current_sha256: Option<String>,
    ) -> Self {
        Self {
            code,
            message: message.into(),
            current_sha256,
        }
    }
}

fn outcome_failed(index: usize, req: &FileOpRequest, err: OpFailure) -> FileOpOutcome {
    FileOpOutcome {
        index,
        op: req.op,
        path: req.path.clone(),
        destination: req.destination.clone(),
        status: FileOpStatus::Failed,
        error_code: Some(err.code.into()),
        error: Some(err.message),
        before_sha256: None,
        after_sha256: None,
        current_sha256: err.current_sha256,
        bytes_written: 0,
        created_parents: 0,
    }
}

/// Self-contained RFC 4648 Base64 decoder (zero external crate dependency).
fn decode_base64(input: &str) -> Result<Vec<u8>, OpFailure> {
    let cleaned: Vec<u8> = input
        .bytes()
        .filter(|b| !matches!(b, b' ' | b'\t' | b'\r' | b'\n'))
        .collect();
    if !cleaned.len().is_multiple_of(4) {
        return Err(OpFailure::new(
            "invalid_base64",
            "content_base64 length must be a multiple of 4",
        ));
    }
    fn val(b: u8) -> Option<u8> {
        match b {
            b'A'..=b'Z' => Some(b - b'A'),
            b'a'..=b'z' => Some(b - b'a' + 26),
            b'0'..=b'9' => Some(b - b'0' + 52),
            b'+' => Some(62),
            b'/' => Some(63),
            _ => None,
        }
    }
    let mut out = Vec::with_capacity((cleaned.len() / 4) * 3);
    for (ci, chunk) in cleaned.as_chunks::<4>().0.iter().enumerate() {
        let is_last = (ci + 1) * 4 == cleaned.len();
        let a = val(chunk[0])
            .ok_or_else(|| OpFailure::new("invalid_base64", "invalid base64 character"))?;
        let b = val(chunk[1])
            .ok_or_else(|| OpFailure::new("invalid_base64", "invalid base64 character"))?;
        out.push((a << 2) | (b >> 4));
        if chunk[2] == b'=' {
            if !is_last || chunk[3] != b'=' {
                return Err(OpFailure::new("invalid_base64", "invalid base64 padding"));
            }
            break;
        }
        let c = val(chunk[2])
            .ok_or_else(|| OpFailure::new("invalid_base64", "invalid base64 character"))?;
        out.push((b << 4) | (c >> 2));
        if chunk[3] == b'=' {
            if !is_last {
                return Err(OpFailure::new("invalid_base64", "invalid base64 padding"));
            }
            break;
        }
        let d = val(chunk[3])
            .ok_or_else(|| OpFailure::new("invalid_base64", "invalid base64 character"))?;
        out.push((c << 6) | d);
    }
    Ok(out)
}

fn canonicalize_workspace_root(workspace_root: &Path) -> Result<PathBuf, OpFailure> {
    if !workspace_root.exists() {
        return Err(OpFailure::new(
            "invalid_workspace",
            format!(
                "workspace root does not exist: {}",
                workspace_root.display()
            ),
        ));
    }
    if !workspace_root.is_dir() {
        return Err(OpFailure::new(
            "invalid_workspace",
            format!(
                "workspace root is not a directory: {}",
                workspace_root.display()
            ),
        ));
    }
    fs::canonicalize(workspace_root).map_err(|e| {
        OpFailure::new(
            "invalid_workspace",
            format!(
                "failed to canonicalize workspace root {}: {e}",
                workspace_root.display()
            ),
        )
    })
}

/// Normalize a path lexically while refusing `..` escapes above `canon_root`.
fn resolve_contained_path(
    canon_root: &Path,
    raw: &str,
    allow_symlink_leaf: bool,
) -> Result<PathBuf, OpFailure> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed.contains('\0') {
        return Err(OpFailure::new(
            "invalid_path",
            "path must be non-empty and contain no NUL bytes",
        ));
    }
    let candidate = Path::new(trimmed);
    let combined = if candidate.is_absolute() {
        candidate.to_path_buf()
    } else {
        canon_root.join(candidate)
    };

    // Lexical normalization: track components cleanly without touching disk yet.
    let mut normalized = PathBuf::new();
    for comp in combined.components() {
        match comp {
            Component::Prefix(p) => normalized.push(p.as_os_str()),
            Component::RootDir => normalized.push(comp.as_os_str()),
            Component::CurDir => {}
            Component::Normal(seg) => normalized.push(seg),
            Component::ParentDir => {
                if !normalized.pop() {
                    return Err(OpFailure::new(
                        "path_escape",
                        format!("path escapes workspace root: {raw}"),
                    ));
                }
            }
        }
    }

    // Handle symlinks in `workspace_root` ancestors (e.g., macOS `/var` -> `/private/var`)
    // when caller passed an absolute path using the non-canonical alias.
    if !normalized.starts_with(canon_root) {
        if candidate.is_absolute() {
            // Find deepest existing ancestor and canonicalize it to compare against `canon_root`.
            let mut probe = normalized.as_path();
            let mut suffix_parts = Vec::new();
            while !probe.exists() {
                let Some(name) = probe.file_name() else {
                    break;
                };
                suffix_parts.push(name.to_os_string());
                let Some(parent) = probe.parent() else {
                    break;
                };
                probe = parent;
            }
            if probe.exists() {
                if let Ok(mut canon_probe) = fs::canonicalize(probe) {
                    for seg in suffix_parts.into_iter().rev() {
                        canon_probe.push(seg);
                    }
                    normalized = canon_probe;
                }
            }
        }
        if !normalized.starts_with(canon_root) {
            return Err(OpFailure::new(
                "path_escape",
                format!("path escapes workspace root: {raw}"),
            ));
        }
    }

    if normalized == canon_root {
        return Err(OpFailure::new(
            "invalid_path",
            "refusing to operate directly on workspace root directory",
        ));
    }

    // Walk ancestors up to `canon_root` to verify no existing ancestor is a symlink escaping root.
    let mut anc = normalized.parent();
    while let Some(dir) = anc {
        if dir.exists() {
            let canon_dir = fs::canonicalize(dir).map_err(|e| {
                OpFailure::new(
                    "io_error",
                    format!("failed to resolve ancestor {}: {e}", dir.display()),
                )
            })?;
            if !canon_dir.starts_with(canon_root) {
                return Err(OpFailure::new(
                    "path_escape",
                    format!("ancestor symlink escapes workspace root: {raw}"),
                ));
            }
            break;
        }
        if dir == canon_root {
            break;
        }
        anc = dir.parent();
    }

    // If the leaf itself exists and is a symlink, verify its target stays inside `canon_root`
    // unless `allow_symlink_leaf` (used strictly for unlinking a symlink itself).
    if let Ok(meta) = fs::symlink_metadata(&normalized) {
        if meta.file_type().is_symlink() && !allow_symlink_leaf {
            let resolved_target = fs::canonicalize(&normalized).map_err(|_| {
                OpFailure::new(
                    "path_escape",
                    format!("refusing to follow dangling or external symlink: {raw}"),
                )
            })?;
            if !resolved_target.starts_with(canon_root) {
                return Err(OpFailure::new(
                    "path_escape",
                    format!("symlink target escapes workspace root: {raw}"),
                ));
            }
        }
    }

    Ok(normalized)
}

fn read_file_sha256(path: &Path) -> Result<(Vec<u8>, String), OpFailure> {
    let bytes = fs::read(path).map_err(|e| {
        OpFailure::new(
            "io_error",
            format!("failed reading {}: {e}", path.display()),
        )
    })?;
    let hash = sha256_hex(&bytes);
    Ok((bytes, hash))
}

fn extract_explicit_bytes(req: &FileOpRequest) -> Result<Option<Vec<u8>>, OpFailure> {
    match (&req.content, &req.content_base64) {
        (Some(_), Some(_)) => Err(OpFailure::new(
            "invalid_request",
            "specify either content or content_base64, not both",
        )),
        (Some(text), None) => Ok(Some(text.as_bytes().to_vec())),
        (None, Some(b64)) => Ok(Some(decode_base64(b64)?)),
        (None, None) => Ok(None),
    }
}

fn check_expected_sha(
    expected: Option<&str>,
    current: Option<&str>,
    path_label: &str,
) -> Result<(), OpFailure> {
    let Some(exp_raw) = expected else {
        return Ok(());
    };
    let exp = exp_raw.trim().to_ascii_lowercase();
    if exp.is_empty() || exp == "absent" {
        if let Some(cur) = current {
            return Err(OpFailure::with_current(
                "concurrent_modification",
                format!("expected {path_label} to be absent, but it already exists"),
                Some(cur.to_string()),
            ));
        }
        return Ok(());
    }
    match current {
        Some(cur) if cur.eq_ignore_ascii_case(&exp) => Ok(()),
        Some(cur) => Err(OpFailure::with_current(
            "concurrent_modification",
            format!(
                "CAS mismatch on {path_label}: expected sha256 {exp}, found {cur} (concurrently modified)"
            ),
            Some(cur.to_string()),
        )),
        None => Err(OpFailure::with_current(
            "concurrent_modification",
            format!("CAS mismatch on {path_label}: expected sha256 {exp}, but file does not exist"),
            None,
        )),
    }
}

fn collect_missing_parents(target: &Path, canon_root: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut cur = target.parent();
    while let Some(p) = cur {
        if p == canon_root || p.exists() {
            break;
        }
        missing.push(p.to_path_buf());
        cur = p.parent();
    }
    missing.reverse();
    missing
}

fn collect_missing_dirs_for_mkdir(target: &Path, canon_root: &Path) -> Vec<PathBuf> {
    let mut missing = Vec::new();
    let mut cur = Some(target);
    while let Some(p) = cur {
        if p == canon_root || p.exists() {
            break;
        }
        missing.push(p.to_path_buf());
        cur = p.parent();
    }
    missing.reverse();
    missing
}

#[cfg(unix)]
fn file_mode(path: &Path) -> Option<u32> {
    use std::os::unix::fs::PermissionsExt;
    fs::metadata(path).ok().map(|m| m.permissions().mode())
}

#[cfg(not(unix))]
fn file_mode(_path: &Path) -> Option<u32> {
    None
}

#[cfg(unix)]
fn set_file_mode(path: &Path, mode: u32) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
}

#[cfg(not(unix))]
fn set_file_mode(_path: &Path, _mode: u32) {}

#[cfg(unix)]
fn set_private_dir_perms(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o700));
}

#[cfg(not(unix))]
fn set_private_dir_perms(_path: &Path) {}

/// Write staged bytes atomically into a unique hidden temp file in `dst.parent()` and `sync_all`.
fn write_temp_staged_file(
    dst: &Path,
    tx_id: &str,
    index: usize,
    bytes: &[u8],
    preserve_mode: Option<u32>,
) -> Result<PathBuf, OpFailure> {
    let parent = dst.parent().ok_or_else(|| {
        OpFailure::new(
            "invalid_path",
            format!("path has no parent directory: {}", dst.display()),
        )
    })?;
    let tmp_name = format!(".nms-tx-{tx_id}-{index}.tmp");
    let tmp_path = parent.join(tmp_name);
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&tmp_path)
        .map_err(|e| {
            OpFailure::new(
                "io_error",
                format!("failed creating staged file {}: {e}", tmp_path.display()),
            )
        })?;
    if let Err(e) = file.write_all(bytes).and_then(|_| file.sync_all()) {
        let _ = fs::remove_file(&tmp_path);
        return Err(OpFailure::new(
            "io_error",
            format!("failed writing staged file {}: {e}", tmp_path.display()),
        ));
    }
    drop(file);
    if let Some(mode) = preserve_mode {
        set_file_mode(&tmp_path, mode);
    }
    Ok(tmp_path)
}

/// Cross-platform atomic replace (`src` -> `dst`, replacing `dst` if it exists).
pub(crate) fn atomic_replace_file(src: &Path, dst: &Path) -> Result<(), std::io::Error> {
    #[cfg(unix)]
    {
        fs::rename(src, dst)
    }
    #[cfg(windows)]
    {
        use std::os::windows::ffi::OsStrExt;
        const MOVEFILE_REPLACE_EXISTING: u32 = 0x0000_0001;
        const MOVEFILE_WRITE_THROUGH: u32 = 0x0000_0008;

        #[link(name = "kernel32")]
        extern "system" {
            fn MoveFileExW(
                lp_existing_file_name: *const u16,
                lp_new_file_name: *const u16,
                dw_flags: u32,
            ) -> i32;
        }

        let src_w: Vec<u16> = src.as_os_str().encode_wide().chain(Some(0)).collect();
        let dst_w: Vec<u16> = dst.as_os_str().encode_wide().chain(Some(0)).collect();
        let ok = unsafe {
            MoveFileExW(
                src_w.as_ptr(),
                dst_w.as_ptr(),
                MOVEFILE_REPLACE_EXISTING | MOVEFILE_WRITE_THROUGH,
            )
        };
        if ok != 0 {
            Ok(())
        } else {
            Err(std::io::Error::last_os_error())
        }
    }
}

#[derive(Debug)]
enum PlannedAction {
    WriteFile {
        target: PathBuf,
        existed: bool,
        before_sha256: Option<String>,
        after_sha256: String,
        new_bytes: Vec<u8>,
        preserve_mode: Option<u32>,
        missing_parents: Vec<PathBuf>,
        staged_tmp: Option<PathBuf>,
    },
    DeleteFile {
        target: PathBuf,
        before_sha256: Option<String>,
        is_symlink: bool,
    },
    Skip {
        before_sha256: Option<String>,
    },
    RenamePath {
        src: PathBuf,
        dst: PathBuf,
        src_is_dir: bool,
        src_sha256: Option<String>,
        dst_existed: bool,
        dst_sha256: Option<String>,
        missing_dest_parents: Vec<PathBuf>,
    },
    MakeDir {
        missing_dirs: Vec<PathBuf>,
    },
}

fn plan_operation(
    canon_root: &Path,
    req: &FileOpRequest,
    virtual_dirs: &HashSet<PathBuf>,
) -> Result<PlannedAction, OpFailure> {
    let allow_symlink_leaf = matches!(req.op, FileOpKind::Delete);
    let target = resolve_contained_path(canon_root, &req.path, allow_symlink_leaf)?;

    match req.op {
        FileOpKind::Create => {
            if req.old_text.is_some() || req.new_text.is_some() {
                return Err(OpFailure::new(
                    "invalid_request",
                    "old_text/new_text are only valid for update",
                ));
            }
            let bytes = extract_explicit_bytes(req)?.unwrap_or_default();
            let meta = fs::symlink_metadata(&target).ok();
            if let Some(m) = &meta {
                if m.is_dir() {
                    return Err(OpFailure::new(
                        "is_directory",
                        format!("target is an existing directory: {}", req.path),
                    ));
                }
                let (_, cur_sha) = read_file_sha256(&target)?;
                if !req.overwrite {
                    return Err(OpFailure::with_current(
                        "already_exists",
                        format!("file already exists: {}", req.path),
                        Some(cur_sha),
                    ));
                }
                check_expected_sha(req.expected_sha256.as_deref(), Some(&cur_sha), &req.path)?;
                let after_sha256 = sha256_hex(&bytes);
                let preserve_mode = file_mode(&target);
                return Ok(PlannedAction::WriteFile {
                    target,
                    existed: true,
                    before_sha256: Some(cur_sha),
                    after_sha256,
                    new_bytes: bytes,
                    preserve_mode,
                    missing_parents: Vec::new(),
                    staged_tmp: None,
                });
            }
            check_expected_sha(req.expected_sha256.as_deref(), None, &req.path)?;
            let missing_parents: Vec<PathBuf> = collect_missing_parents(&target, canon_root)
                .into_iter()
                .filter(|d| !virtual_dirs.contains(d))
                .collect();
            if !missing_parents.is_empty() && !req.create_parents {
                return Err(OpFailure::new(
                    "parent_not_found",
                    format!(
                        "parent directory does not exist for {} (set create_parents=true)",
                        req.path
                    ),
                ));
            }
            let after_sha256 = sha256_hex(&bytes);
            Ok(PlannedAction::WriteFile {
                target,
                existed: false,
                before_sha256: None,
                after_sha256,
                new_bytes: bytes,
                preserve_mode: None,
                missing_parents,
                staged_tmp: None,
            })
        }

        FileOpKind::Update => {
            let meta = fs::symlink_metadata(&target).map_err(|_| {
                OpFailure::new(
                    "not_found",
                    format!("cannot update missing file: {}", req.path),
                )
            })?;
            if meta.is_dir() {
                return Err(OpFailure::new(
                    "is_directory",
                    format!("cannot update directory as file: {}", req.path),
                ));
            }
            let (orig_bytes, cur_sha) = read_file_sha256(&target)?;
            check_expected_sha(req.expected_sha256.as_deref(), Some(&cur_sha), &req.path)?;

            let explicit = extract_explicit_bytes(req)?;
            let new_bytes = match (explicit, &req.old_text) {
                (Some(_), Some(_)) => {
                    return Err(OpFailure::new(
                        "invalid_request",
                        "specify either content/content_base64 or old_text/new_text, not both",
                    ));
                }
                (Some(b), None) => b,
                (None, Some(old)) => {
                    if old.is_empty() {
                        return Err(OpFailure::new(
                            "invalid_request",
                            "old_text must not be empty",
                        ));
                    }
                    let replacement = req.new_text.as_deref().unwrap_or("");
                    let text = String::from_utf8(orig_bytes).map_err(|_| {
                        OpFailure::new(
                            "invalid_utf8",
                            format!("file {} is not valid UTF-8 for text patch", req.path),
                        )
                    })?;
                    let match_count = text.matches(old.as_str()).count();
                    if match_count == 0 {
                        return Err(OpFailure::with_current(
                            "target_not_found",
                            format!("old_text not found in {}", req.path),
                            Some(cur_sha),
                        ));
                    }
                    if match_count > 1 && !req.replace_all {
                        return Err(OpFailure::with_current(
                            "ambiguous_match",
                            format!(
                                "old_text matched {match_count} locations in {} (set replace_all=true or provide more context)",
                                req.path
                            ),
                            Some(cur_sha),
                        ));
                    }
                    let patched = if req.replace_all {
                        text.replace(old.as_str(), replacement)
                    } else {
                        text.replacen(old.as_str(), replacement, 1)
                    };
                    patched.into_bytes()
                }
                (None, None) => {
                    return Err(OpFailure::new(
                        "invalid_request",
                        "update requires content, content_base64, or old_text",
                    ));
                }
            };

            let after_sha256 = sha256_hex(&new_bytes);
            let preserve_mode = file_mode(&target);
            Ok(PlannedAction::WriteFile {
                target,
                existed: true,
                before_sha256: Some(cur_sha),
                after_sha256,
                new_bytes,
                preserve_mode,
                missing_parents: Vec::new(),
                staged_tmp: None,
            })
        }

        FileOpKind::Upsert => {
            if req.old_text.is_some() || req.new_text.is_some() {
                return Err(OpFailure::new(
                    "invalid_request",
                    "old_text/new_text are only valid for update",
                ));
            }
            let bytes = extract_explicit_bytes(req)?.ok_or_else(|| {
                OpFailure::new(
                    "invalid_request",
                    "upsert requires content or content_base64",
                )
            })?;
            let meta = fs::symlink_metadata(&target).ok();
            if let Some(m) = &meta {
                if m.is_dir() {
                    return Err(OpFailure::new(
                        "is_directory",
                        format!("cannot upsert over existing directory: {}", req.path),
                    ));
                }
                let (_, cur_sha) = read_file_sha256(&target)?;
                check_expected_sha(req.expected_sha256.as_deref(), Some(&cur_sha), &req.path)?;
                let after_sha256 = sha256_hex(&bytes);
                let preserve_mode = file_mode(&target);
                Ok(PlannedAction::WriteFile {
                    target,
                    existed: true,
                    before_sha256: Some(cur_sha),
                    after_sha256,
                    new_bytes: bytes,
                    preserve_mode,
                    missing_parents: Vec::new(),
                    staged_tmp: None,
                })
            } else {
                check_expected_sha(req.expected_sha256.as_deref(), None, &req.path)?;
                let missing_parents: Vec<PathBuf> = collect_missing_parents(&target, canon_root)
                    .into_iter()
                    .filter(|d| !virtual_dirs.contains(d))
                    .collect();
                if !missing_parents.is_empty() && !req.create_parents {
                    return Err(OpFailure::new(
                        "parent_not_found",
                        format!(
                            "parent directory does not exist for {} (set create_parents=true)",
                            req.path
                        ),
                    ));
                }
                let after_sha256 = sha256_hex(&bytes);
                Ok(PlannedAction::WriteFile {
                    target,
                    existed: false,
                    before_sha256: None,
                    after_sha256,
                    new_bytes: bytes,
                    preserve_mode: None,
                    missing_parents,
                    staged_tmp: None,
                })
            }
        }

        FileOpKind::Delete => {
            let meta = match fs::symlink_metadata(&target) {
                Ok(m) => m,
                Err(_) => {
                    if req.expected_sha256.is_some() {
                        check_expected_sha(req.expected_sha256.as_deref(), None, &req.path)?;
                    }
                    if req.ignore_missing {
                        return Ok(PlannedAction::Skip {
                            before_sha256: None,
                        });
                    }
                    return Err(OpFailure::new(
                        "not_found",
                        format!("cannot delete missing file: {}", req.path),
                    ));
                }
            };
            if meta.is_dir() {
                return Err(OpFailure::new(
                    "is_directory",
                    format!(
                        "refusing to delete directory with file delete: {}",
                        req.path
                    ),
                ));
            }
            let is_symlink = meta.file_type().is_symlink();
            let before_sha256 = if is_symlink {
                if req.expected_sha256.is_some() {
                    return Err(OpFailure::new(
                        "invalid_request",
                        "expected_sha256 is not supported on symlinks",
                    ));
                }
                None
            } else {
                let (_, cur_sha) = read_file_sha256(&target)?;
                check_expected_sha(req.expected_sha256.as_deref(), Some(&cur_sha), &req.path)?;
                Some(cur_sha)
            };
            Ok(PlannedAction::DeleteFile {
                target,
                before_sha256,
                is_symlink,
            })
        }

        FileOpKind::Rename => {
            let dest_raw = req
                .destination
                .as_deref()
                .ok_or_else(|| OpFailure::new("invalid_request", "rename requires destination"))?;
            let dst = resolve_contained_path(canon_root, dest_raw, false)?;
            if dst == target {
                return Err(OpFailure::new(
                    "invalid_request",
                    "rename source and destination resolve to the same path",
                ));
            }
            let src_meta = fs::symlink_metadata(&target).map_err(|_| {
                OpFailure::new(
                    "not_found",
                    format!("rename source does not exist: {}", req.path),
                )
            })?;
            let src_is_dir = src_meta.is_dir();
            let src_sha256 = if src_is_dir {
                if req.expected_sha256.is_some() {
                    return Err(OpFailure::new(
                        "invalid_request",
                        "expected_sha256 is not supported when renaming a directory",
                    ));
                }
                None
            } else {
                let (_, cur_sha) = read_file_sha256(&target)?;
                check_expected_sha(req.expected_sha256.as_deref(), Some(&cur_sha), &req.path)?;
                Some(cur_sha)
            };

            let (dst_existed, dst_sha256) = match fs::symlink_metadata(&dst) {
                Ok(dm) => {
                    if dm.is_dir() {
                        return Err(OpFailure::new(
                            "is_directory",
                            format!("rename destination is an existing directory: {dest_raw}"),
                        ));
                    }
                    let (_, d_sha) = read_file_sha256(&dst)?;
                    if !req.overwrite {
                        return Err(OpFailure::with_current(
                            "already_exists",
                            format!("rename destination already exists: {dest_raw}"),
                            Some(d_sha),
                        ));
                    }
                    if src_is_dir {
                        return Err(OpFailure::new(
                            "invalid_request",
                            "cannot overwrite an existing file when renaming a directory",
                        ));
                    }
                    check_expected_sha(
                        req.expected_dest_sha256.as_deref(),
                        Some(&d_sha),
                        dest_raw,
                    )?;
                    (true, Some(d_sha))
                }
                Err(_) => {
                    check_expected_sha(req.expected_dest_sha256.as_deref(), None, dest_raw)?;
                    (false, None)
                }
            };

            let missing_dest_parents: Vec<PathBuf> = collect_missing_parents(&dst, canon_root)
                .into_iter()
                .filter(|d| !virtual_dirs.contains(d))
                .collect();
            if !missing_dest_parents.is_empty() && !req.create_parents {
                return Err(OpFailure::new(
                    "parent_not_found",
                    format!("destination parent directory does not exist for {dest_raw}"),
                ));
            }
            Ok(PlannedAction::RenamePath {
                src: target,
                dst,
                src_is_dir,
                src_sha256,
                dst_existed,
                dst_sha256,
                missing_dest_parents,
            })
        }

        FileOpKind::Mkdir => {
            if let Ok(m) = fs::symlink_metadata(&target) {
                if m.is_dir() {
                    return Ok(PlannedAction::Skip {
                        before_sha256: None,
                    });
                }
                let (_, cur_sha) = read_file_sha256(&target).unwrap_or((Vec::new(), String::new()));
                return Err(OpFailure::with_current(
                    "already_exists",
                    format!("cannot mkdir over existing file: {}", req.path),
                    if cur_sha.is_empty() {
                        None
                    } else {
                        Some(cur_sha)
                    },
                ));
            }
            let missing_dirs: Vec<PathBuf> = collect_missing_dirs_for_mkdir(&target, canon_root)
                .into_iter()
                .filter(|d| !virtual_dirs.contains(d))
                .collect();
            if missing_dirs.len() > 1 && !req.create_parents {
                return Err(OpFailure::new(
                    "parent_not_found",
                    format!(
                        "parent directory does not exist for {} (set create_parents=true)",
                        req.path
                    ),
                ));
            }
            Ok(PlannedAction::MakeDir { missing_dirs })
        }
    }
}

/// Execute a single, independent file operation (`create`, `update`, `upsert`, `delete`, `rename`,
/// or `mkdir`) with workspace containment, optimistic CAS, and atomic temp-file replacement.
///
/// Designed for occasional or step-dependent single-file mutations with zero batch staging overhead.
pub fn execute_single_op(
    workspace_root: &Path,
    req: &FileOpRequest,
    dry_run: bool,
) -> FileOpOutcome {
    let canon_root = match canonicalize_workspace_root(workspace_root) {
        Ok(r) => r,
        Err(e) => return outcome_failed(0, req, e),
    };
    let empty_dirs = HashSet::new();
    let plan = match plan_operation(&canon_root, req, &empty_dirs) {
        Ok(p) => p,
        Err(e) => return outcome_failed(0, req, e),
    };
    if dry_run {
        return dry_run_outcome(0, req, &plan);
    }

    let tx_id = next_tx_id();
    match plan {
        PlannedAction::Skip { before_sha256 } => FileOpOutcome {
            index: 0,
            op: req.op,
            path: req.path.clone(),
            destination: req.destination.clone(),
            status: FileOpStatus::Skipped,
            error_code: None,
            error: None,
            before_sha256: before_sha256.clone(),
            after_sha256: before_sha256,
            current_sha256: None,
            bytes_written: 0,
            created_parents: 0,
        },
        PlannedAction::WriteFile {
            target,
            existed,
            before_sha256,
            after_sha256,
            new_bytes,
            preserve_mode,
            missing_parents,
            ..
        } => {
            let mut created_dirs = Vec::new();
            for dir in &missing_parents {
                if !dir.exists() {
                    if let Err(e) = fs::create_dir(dir) {
                        for d in created_dirs.iter().rev() {
                            let _ = fs::remove_dir(d);
                        }
                        return outcome_failed(
                            0,
                            req,
                            OpFailure::new(
                                "io_error",
                                format!("failed creating parent {}: {e}", dir.display()),
                            ),
                        );
                    }
                    created_dirs.push(dir.clone());
                }
            }
            let tmp = match write_temp_staged_file(&target, &tx_id, 0, &new_bytes, preserve_mode) {
                Ok(p) => p,
                Err(e) => {
                    for d in created_dirs.iter().rev() {
                        let _ = fs::remove_dir(d);
                    }
                    return outcome_failed(0, req, e);
                }
            };
            // Linearize CAS verification + atomic swap strictly for THIS canonical path only
            // (zero global lock; distinct files stay 100% parallel across threads & processes).
            let _path_lock = acquire_sorted_path_locks(&[target.as_path()]);
            if let Err(e) =
                reverify_write_cas(&target, existed, before_sha256.as_deref(), &req.path)
            {
                let _ = fs::remove_file(&tmp);
                for d in created_dirs.iter().rev() {
                    let _ = fs::remove_dir(d);
                }
                return outcome_failed(0, req, e);
            }
            if let Err(e) = atomic_replace_file(&tmp, &target) {
                let _ = fs::remove_file(&tmp);
                for d in created_dirs.iter().rev() {
                    let _ = fs::remove_dir(d);
                }
                return outcome_failed(
                    0,
                    req,
                    OpFailure::new(
                        "io_error",
                        format!("atomic replace failed on {}: {e}", target.display()),
                    ),
                );
            }
            FileOpOutcome {
                index: 0,
                op: req.op,
                path: req.path.clone(),
                destination: None,
                status: FileOpStatus::Applied,
                error_code: None,
                error: None,
                before_sha256,
                after_sha256: Some(after_sha256),
                current_sha256: None,
                bytes_written: new_bytes.len(),
                created_parents: created_dirs.len(),
            }
        }
        PlannedAction::DeleteFile {
            target,
            before_sha256,
            is_symlink,
        } => {
            let _path_lock = acquire_sorted_path_locks(&[target.as_path()]);
            if !is_symlink {
                if let Err(e) =
                    reverify_write_cas(&target, true, before_sha256.as_deref(), &req.path)
                {
                    return outcome_failed(0, req, e);
                }
            }
            if let Err(e) = fs::remove_file(&target) {
                return outcome_failed(
                    0,
                    req,
                    OpFailure::new(
                        "io_error",
                        format!("failed deleting {}: {e}", target.display()),
                    ),
                );
            }
            FileOpOutcome {
                index: 0,
                op: req.op,
                path: req.path.clone(),
                destination: None,
                status: FileOpStatus::Applied,
                error_code: None,
                error: None,
                before_sha256,
                after_sha256: None,
                current_sha256: None,
                bytes_written: 0,
                created_parents: 0,
            }
        }
        PlannedAction::RenamePath {
            src,
            dst,
            src_is_dir,
            src_sha256,
            dst_existed,
            dst_sha256,
            missing_dest_parents,
        } => {
            let _path_lock = acquire_sorted_path_locks(&[src.as_path(), dst.as_path()]);
            if !src_is_dir {
                if let Err(e) = reverify_write_cas(&src, true, src_sha256.as_deref(), &req.path) {
                    return outcome_failed(0, req, e);
                }
            }
            let dest_label = req.destination.as_deref().unwrap_or("");
            if let Err(e) = reverify_write_cas(&dst, dst_existed, dst_sha256.as_deref(), dest_label)
            {
                return outcome_failed(0, req, e);
            }
            let mut created_dirs = Vec::new();
            for dir in &missing_dest_parents {
                if !dir.exists() {
                    if let Err(e) = fs::create_dir(dir) {
                        for d in created_dirs.iter().rev() {
                            let _ = fs::remove_dir(d);
                        }
                        return outcome_failed(
                            0,
                            req,
                            OpFailure::new(
                                "io_error",
                                format!(
                                    "failed creating destination parent {}: {e}",
                                    dir.display()
                                ),
                            ),
                        );
                    }
                    created_dirs.push(dir.clone());
                }
            }
            let mv_res = if src_is_dir {
                fs::rename(&src, &dst)
            } else {
                atomic_replace_file(&src, &dst)
            };
            if let Err(e) = mv_res {
                for d in created_dirs.iter().rev() {
                    let _ = fs::remove_dir(d);
                }
                return outcome_failed(
                    0,
                    req,
                    OpFailure::new(
                        "io_error",
                        format!(
                            "failed renaming {} -> {}: {e}",
                            src.display(),
                            dst.display()
                        ),
                    ),
                );
            }
            FileOpOutcome {
                index: 0,
                op: req.op,
                path: req.path.clone(),
                destination: req.destination.clone(),
                status: FileOpStatus::Applied,
                error_code: None,
                error: None,
                before_sha256: src_sha256.clone(),
                after_sha256: src_sha256,
                current_sha256: None,
                bytes_written: 0,
                created_parents: created_dirs.len(),
            }
        }
        PlannedAction::MakeDir { missing_dirs } => {
            let mut created = Vec::new();
            for dir in &missing_dirs {
                if !dir.exists() {
                    if let Err(e) = fs::create_dir(dir) {
                        for d in created.iter().rev() {
                            let _ = fs::remove_dir(d);
                        }
                        return outcome_failed(
                            0,
                            req,
                            OpFailure::new(
                                "io_error",
                                format!("failed creating directory {}: {e}", dir.display()),
                            ),
                        );
                    }
                    created.push(dir.clone());
                }
            }
            FileOpOutcome {
                index: 0,
                op: req.op,
                path: req.path.clone(),
                destination: None,
                status: FileOpStatus::Applied,
                error_code: None,
                error: None,
                before_sha256: None,
                after_sha256: None,
                current_sha256: None,
                bytes_written: 0,
                created_parents: created.len(),
            }
        }
    }
}

fn reverify_write_cas(
    path: &Path,
    expected_existed: bool,
    expected_sha: Option<&str>,
    label: &str,
) -> Result<(), OpFailure> {
    match fs::symlink_metadata(path) {
        Ok(m) => {
            if !expected_existed {
                let cur_sha = if m.is_file() {
                    read_file_sha256(path).ok().map(|(_, h)| h)
                } else {
                    None
                };
                return Err(OpFailure::with_current(
                    "concurrent_modification",
                    format!("{label} was created concurrently before commit"),
                    cur_sha,
                ));
            }
            if let Some(exp) = expected_sha {
                let (_, cur_sha) = read_file_sha256(path)?;
                if !cur_sha.eq_ignore_ascii_case(exp) {
                    return Err(OpFailure::with_current(
                        "concurrent_modification",
                        format!(
                            "{label} changed concurrently before commit: expected {exp}, found {cur_sha}"
                        ),
                        Some(cur_sha),
                    ));
                }
            }
            Ok(())
        }
        Err(_) => {
            if expected_existed {
                Err(OpFailure::with_current(
                    "concurrent_modification",
                    format!("{label} was removed concurrently before commit"),
                    None,
                ))
            } else {
                Ok(())
            }
        }
    }
}

fn dry_run_outcome(index: usize, req: &FileOpRequest, plan: &PlannedAction) -> FileOpOutcome {
    match plan {
        PlannedAction::Skip { before_sha256 } => FileOpOutcome {
            index,
            op: req.op,
            path: req.path.clone(),
            destination: req.destination.clone(),
            status: FileOpStatus::Skipped,
            error_code: None,
            error: None,
            before_sha256: before_sha256.clone(),
            after_sha256: before_sha256.clone(),
            current_sha256: None,
            bytes_written: 0,
            created_parents: 0,
        },
        PlannedAction::WriteFile {
            before_sha256,
            after_sha256,
            new_bytes,
            missing_parents,
            ..
        } => FileOpOutcome {
            index,
            op: req.op,
            path: req.path.clone(),
            destination: None,
            status: FileOpStatus::Validated,
            error_code: None,
            error: None,
            before_sha256: before_sha256.clone(),
            after_sha256: Some(after_sha256.clone()),
            current_sha256: None,
            bytes_written: new_bytes.len(),
            created_parents: missing_parents.len(),
        },
        PlannedAction::DeleteFile { before_sha256, .. } => FileOpOutcome {
            index,
            op: req.op,
            path: req.path.clone(),
            destination: None,
            status: FileOpStatus::Validated,
            error_code: None,
            error: None,
            before_sha256: before_sha256.clone(),
            after_sha256: None,
            current_sha256: None,
            bytes_written: 0,
            created_parents: 0,
        },
        PlannedAction::RenamePath {
            src_sha256,
            missing_dest_parents,
            ..
        } => FileOpOutcome {
            index,
            op: req.op,
            path: req.path.clone(),
            destination: req.destination.clone(),
            status: FileOpStatus::Validated,
            error_code: None,
            error: None,
            before_sha256: src_sha256.clone(),
            after_sha256: src_sha256.clone(),
            current_sha256: None,
            bytes_written: 0,
            created_parents: missing_dest_parents.len(),
        },
        PlannedAction::MakeDir { missing_dirs } => FileOpOutcome {
            index,
            op: req.op,
            path: req.path.clone(),
            destination: None,
            status: FileOpStatus::Validated,
            error_code: None,
            error: None,
            before_sha256: None,
            after_sha256: None,
            current_sha256: None,
            bytes_written: 0,
            created_parents: missing_dirs.len(),
        },
    }
}

enum RollbackAction {
    RemoveCreatedFile {
        path: PathBuf,
    },
    RestoreFile {
        path: PathBuf,
        backup_path: PathBuf,
        mode: Option<u32>,
    },
    #[cfg(unix)]
    RestoreSymlink {
        path: PathBuf,
        target: PathBuf,
    },
    ReverseRename {
        src: PathBuf,
        dst: PathBuf,
        is_dir: bool,
    },
    RemoveCreatedDir {
        path: PathBuf,
    },
}

fn unwind_rollback(stack: &mut Vec<RollbackAction>) -> Vec<String> {
    let mut errors = Vec::new();
    while let Some(action) = stack.pop() {
        match action {
            RollbackAction::RemoveCreatedFile { path } => {
                if path.exists() {
                    if let Err(e) = fs::remove_file(&path) {
                        errors.push(format!("remove created {}: {e}", path.display()));
                    }
                }
            }
            RollbackAction::RestoreFile {
                path,
                backup_path,
                mode,
            } => {
                let bytes = match fs::read(&backup_path) {
                    Ok(b) => b,
                    Err(e) => {
                        errors.push(format!(
                            "read rollback backup {}: {e}",
                            backup_path.display()
                        ));
                        continue;
                    }
                };
                let restore_tmp = path.parent().map(|p| {
                    p.join(format!(
                        ".nms-tx-rb-{}-{}.tmp",
                        std::process::id(),
                        TX_SEQ.fetch_add(1, Ordering::Relaxed)
                    ))
                });
                let write_res = if let Some(ref tmp) = restore_tmp {
                    fs::write(tmp, &bytes).and_then(|_| {
                        if let Some(m) = mode {
                            set_file_mode(tmp, m);
                        }
                        atomic_replace_file(tmp, &path)
                    })
                } else {
                    fs::write(&path, &bytes)
                };
                if let Err(e) = write_res {
                    if let Some(ref tmp) = restore_tmp {
                        let _ = fs::remove_file(tmp);
                    }
                    errors.push(format!("restore {}: {e}", path.display()));
                }
            }
            #[cfg(unix)]
            RollbackAction::RestoreSymlink { path, target } => {
                if let Err(e) = std::os::unix::fs::symlink(&target, &path) {
                    errors.push(format!("restore symlink {}: {e}", path.display()));
                }
            }
            RollbackAction::ReverseRename { src, dst, is_dir } => {
                let res = if is_dir {
                    fs::rename(&dst, &src)
                } else {
                    atomic_replace_file(&dst, &src)
                };
                if let Err(e) = res {
                    errors.push(format!(
                        "reverse rename {} -> {}: {e}",
                        dst.display(),
                        src.display()
                    ));
                }
            }
            RollbackAction::RemoveCreatedDir { path } => {
                if path.exists() {
                    let _ = fs::remove_dir(&path);
                }
            }
        }
    }
    errors
}

fn finalize_batch_report(
    tx_id: String,
    workspace_root: &Path,
    mode: BatchMode,
    dry_run: bool,
    status: BatchStatus,
    rollback_errors: Vec<String>,
    results: Vec<FileOpOutcome>,
) -> BatchFileReport {
    let rolled_back = status == BatchStatus::RolledBack;
    let mut succeeded_paths = Vec::new();
    let mut skipped_paths = Vec::new();
    let mut failed_paths = Vec::new();
    for r in &results {
        match r.status {
            FileOpStatus::Applied | FileOpStatus::Validated => {
                succeeded_paths.push(r.path.clone());
            }
            FileOpStatus::Skipped => {
                skipped_paths.push(r.path.clone());
            }
            FileOpStatus::Failed => {
                failed_paths.push(r.path.clone());
            }
            FileOpStatus::Aborted | FileOpStatus::RolledBack => {}
        }
    }
    BatchFileReport {
        schema: FILE_OPS_SCHEMA_ID.into(),
        tx_id,
        workspace_root: workspace_root.to_string_lossy().to_string(),
        mode,
        dry_run,
        status,
        rolled_back,
        total_ops: results.len(),
        succeeded_count: succeeded_paths.len(),
        skipped_count: skipped_paths.len(),
        failed_count: failed_paths.len(),
        succeeded_paths,
        skipped_paths,
        failed_paths,
        rollback_errors,
        results,
    }
}

/// Execute a batch of file operations (`create`, `update`, `upsert`, `delete`, `rename`, `mkdir`)
/// using either [`BatchMode::Atomic`] (2PC + auto-rollback) or [`BatchMode::BestEffort`]
/// (per-file independent CAS with structured partial-failure output).
pub fn execute_batch(workspace_root: &Path, req: &BatchFileRequest) -> BatchFileReport {
    execute_batch_with_commit_hook(workspace_root, req, |_idx, _op| Ok(()))
}

/// Same as [`execute_batch`], with a Phase-2 per-op pre-commit hook used by chaos/rollback tests
/// to inject deterministic mid-commit faults right after earlier operations have committed.
#[doc(hidden)]
pub fn execute_batch_with_commit_hook<F>(
    workspace_root: &Path,
    req: &BatchFileRequest,
    mut before_commit: F,
) -> BatchFileReport
where
    F: FnMut(usize, &FileOpRequest) -> Result<(), String>,
{
    let tx_id = next_tx_id();
    let canon_root = match canonicalize_workspace_root(workspace_root) {
        Ok(r) => r,
        Err(e) => {
            let results: Vec<FileOpOutcome> = req
                .ops
                .iter()
                .enumerate()
                .map(|(i, op)| outcome_failed(i, op, e.clone()))
                .collect();
            return finalize_batch_report(
                tx_id,
                workspace_root,
                req.mode,
                req.dry_run,
                BatchStatus::Failed,
                Vec::new(),
                results,
            );
        }
    };

    if req.ops.is_empty() {
        return finalize_batch_report(
            tx_id,
            &canon_root,
            req.mode,
            req.dry_run,
            if req.dry_run {
                BatchStatus::DryRun
            } else {
                BatchStatus::Committed
            },
            Vec::new(),
            Vec::new(),
        );
    }

    match req.mode {
        BatchMode::BestEffort => {
            let mut results = Vec::with_capacity(req.ops.len());
            for (idx, op) in req.ops.iter().enumerate() {
                let mut res = execute_single_op(&canon_root, op, req.dry_run);
                res.index = idx;
                results.push(res);
            }
            let any_failed = results.iter().any(|r| r.status == FileOpStatus::Failed);
            let any_ok = results
                .iter()
                .any(|r| matches!(r.status, FileOpStatus::Applied | FileOpStatus::Validated));
            let status = if req.dry_run {
                if any_failed {
                    BatchStatus::PartialFailure
                } else {
                    BatchStatus::DryRun
                }
            } else if !any_failed {
                BatchStatus::Committed
            } else if any_ok {
                BatchStatus::PartialFailure
            } else {
                BatchStatus::Failed
            };
            finalize_batch_report(
                tx_id,
                &canon_root,
                req.mode,
                req.dry_run,
                status,
                Vec::new(),
                results,
            )
        }

        BatchMode::Atomic => execute_atomic_batch(
            &tx_id,
            &canon_root,
            &req.ops,
            req.dry_run,
            &mut before_commit,
        ),
    }
}

fn execute_atomic_batch<F>(
    tx_id: &str,
    canon_root: &Path,
    ops: &[FileOpRequest],
    dry_run: bool,
    before_commit: &mut F,
) -> BatchFileReport
where
    F: FnMut(usize, &FileOpRequest) -> Result<(), String>,
{
    // Phase 0: detect duplicate/conflicting paths within one atomic batch up front.
    let mut seen_targets: HashSet<PathBuf> = HashSet::new();
    let mut preflight_errors: BTreeMap<usize, OpFailure> = BTreeMap::new();
    let mut virtual_dirs: HashSet<PathBuf> = HashSet::new();

    for (idx, op) in ops.iter().enumerate() {
        let allow_sym = matches!(op.op, FileOpKind::Delete);
        match resolve_contained_path(canon_root, &op.path, allow_sym) {
            Ok(p) => {
                if !seen_targets.insert(p.clone()) {
                    preflight_errors.insert(
                        idx,
                        OpFailure::new(
                            "duplicate_target_path",
                            format!(
                                "atomic batch contains duplicate operations targeting {}",
                                op.path
                            ),
                        ),
                    );
                }
                if op.op == FileOpKind::Rename {
                    if let Some(dest) = op.destination.as_deref() {
                        match resolve_contained_path(canon_root, dest, false) {
                            Ok(dp) => {
                                if !seen_targets.insert(dp) {
                                    preflight_errors.insert(
                                        idx,
                                        OpFailure::new(
                                            "duplicate_target_path",
                                            format!(
                                                "atomic batch contains duplicate destination path {dest}"
                                            ),
                                        ),
                                    );
                                }
                            }
                            Err(e) => {
                                preflight_errors.entry(idx).or_insert(e);
                            }
                        }
                    }
                }
            }
            Err(e) => {
                preflight_errors.insert(idx, e);
            }
        }
    }

    // Phase 1: plan & validate every op against current disk state before mutating any target.
    let mut planned: Vec<Option<PlannedAction>> = Vec::with_capacity(ops.len());
    for (idx, op) in ops.iter().enumerate() {
        if preflight_errors.contains_key(&idx) {
            planned.push(None);
            continue;
        }
        match plan_operation(canon_root, op, &virtual_dirs) {
            Ok(action) => {
                // Record planned directories so subsequent files inside them pass Phase 1 cleanly.
                match &action {
                    PlannedAction::MakeDir { missing_dirs } => {
                        for d in missing_dirs {
                            virtual_dirs.insert(d.clone());
                        }
                    }
                    PlannedAction::WriteFile {
                        missing_parents, ..
                    } => {
                        for d in missing_parents {
                            virtual_dirs.insert(d.clone());
                        }
                    }
                    PlannedAction::RenamePath {
                        missing_dest_parents,
                        ..
                    } => {
                        for d in missing_dest_parents {
                            virtual_dirs.insert(d.clone());
                        }
                    }
                    _ => {}
                }
                planned.push(Some(action));
            }
            Err(e) => {
                preflight_errors.insert(idx, e);
                planned.push(None);
            }
        }
    }

    // If any Phase-1 error occurred -> abort with ZERO disk mutations!
    if !preflight_errors.is_empty() {
        let mut results = Vec::with_capacity(ops.len());
        for (idx, op) in ops.iter().enumerate() {
            if let Some(err) = preflight_errors.remove(&idx) {
                results.push(outcome_failed(idx, op, err));
            } else {
                let mut o = planned[idx]
                    .as_ref()
                    .map(|p| dry_run_outcome(idx, op, p))
                    .unwrap_or_else(|| {
                        outcome_failed(idx, op, OpFailure::new("aborted", "aborted"))
                    });
                o.status = FileOpStatus::Aborted;
                results.push(o);
            }
        }
        return finalize_batch_report(
            tx_id.to_string(),
            canon_root,
            BatchMode::Atomic,
            dry_run,
            BatchStatus::Aborted,
            Vec::new(),
            results,
        );
    }

    if dry_run {
        let results: Vec<FileOpOutcome> = ops
            .iter()
            .enumerate()
            .map(|(idx, op)| dry_run_outcome(idx, op, planned[idx].as_ref().unwrap()))
            .collect();
        return finalize_batch_report(
            tx_id.to_string(),
            canon_root,
            BatchMode::Atomic,
            true,
            BatchStatus::DryRun,
            Vec::new(),
            results,
        );
    }

    // Phase 1b: Stage all temp files (creating any required parent directories cleanly, tracked for rollback).
    let mut staging_dirs: Vec<PathBuf> = Vec::new();
    let mut staged_tmps: Vec<PathBuf> = Vec::new();
    let mut stage_err: Option<(usize, OpFailure)> = None;

    for (idx, slot) in planned.iter_mut().enumerate() {
        let Some(PlannedAction::WriteFile {
            target,
            new_bytes,
            preserve_mode,
            staged_tmp,
            ..
        }) = slot.as_mut()
        else {
            continue;
        };
        let dirs_to_create = collect_missing_parents(target, canon_root);
        for dir in dirs_to_create {
            if !dir.exists() {
                if let Err(e) = fs::create_dir(&dir) {
                    stage_err = Some((
                        idx,
                        OpFailure::new(
                            "io_error",
                            format!("failed creating parent {}: {e}", dir.display()),
                        ),
                    ));
                    break;
                }
                staging_dirs.push(dir);
            }
        }
        if stage_err.is_some() {
            break;
        }
        match write_temp_staged_file(target, tx_id, idx, new_bytes, *preserve_mode) {
            Ok(tmp) => {
                staged_tmps.push(tmp.clone());
                *staged_tmp = Some(tmp);
            }
            Err(e) => {
                stage_err = Some((idx, e));
                break;
            }
        }
    }

    if let Some((fail_idx, fail_err)) = stage_err {
        for tmp in staged_tmps {
            let _ = fs::remove_file(tmp);
        }
        for dir in staging_dirs.into_iter().rev() {
            let _ = fs::remove_dir(dir);
        }
        let mut results = Vec::with_capacity(ops.len());
        for (idx, op) in ops.iter().enumerate() {
            if idx == fail_idx {
                results.push(outcome_failed(idx, op, fail_err.clone()));
            } else {
                let mut o = dry_run_outcome(idx, op, planned[idx].as_ref().unwrap());
                o.status = FileOpStatus::Aborted;
                results.push(o);
            }
        }
        return finalize_batch_report(
            tx_id.to_string(),
            canon_root,
            BatchMode::Atomic,
            false,
            BatchStatus::Aborted,
            Vec::new(),
            results,
        );
    }

    // Phase 2: Commit with private backup stash, deadlock-free sorted per-path locks,
    // and strict reverse rollback on any failure.
    let lock_paths: Vec<PathBuf> = planned
        .iter()
        .flatten()
        .flat_map(|a| match a {
            PlannedAction::WriteFile { target, .. } => vec![target.clone()],
            PlannedAction::DeleteFile { target, .. } => vec![target.clone()],
            PlannedAction::RenamePath { src, dst, .. } => vec![src.clone(), dst.clone()],
            PlannedAction::MakeDir { missing_dirs } => missing_dirs.clone(),
            PlannedAction::Skip { .. } => Vec::new(),
        })
        .collect();
    let lock_refs: Vec<&Path> = lock_paths.iter().map(PathBuf::as_path).collect();
    let _batch_path_locks = acquire_sorted_path_locks(&lock_refs);

    let backup_dir = std::env::temp_dir().join(format!("nms-tx-bak-{tx_id}"));
    if let Err(e) = fs::create_dir_all(&backup_dir) {
        for tmp in staged_tmps {
            let _ = fs::remove_file(tmp);
        }
        for dir in staging_dirs.into_iter().rev() {
            let _ = fs::remove_dir(dir);
        }
        let err = OpFailure::new(
            "io_error",
            format!("failed creating rollback backup dir: {e}"),
        );
        let results = ops
            .iter()
            .enumerate()
            .map(|(i, op)| outcome_failed(i, op, err.clone()))
            .collect();
        return finalize_batch_report(
            tx_id.to_string(),
            canon_root,
            BatchMode::Atomic,
            false,
            BatchStatus::Aborted,
            Vec::new(),
            results,
        );
    }
    set_private_dir_perms(&backup_dir);

    let mut rollback_stack: Vec<RollbackAction> = staging_dirs
        .into_iter()
        .map(|path| RollbackAction::RemoveCreatedDir { path })
        .collect();
    let mut results: Vec<FileOpOutcome> = Vec::with_capacity(ops.len());
    let mut commit_failure: Option<(usize, OpFailure)> = None;

    for (idx, op) in ops.iter().enumerate() {
        let Some(action) = planned[idx].take() else {
            continue;
        };

        if let Err(msg) = before_commit(idx, op) {
            if let PlannedAction::WriteFile {
                staged_tmp: Some(tmp),
                ..
            } = &action
            {
                let _ = fs::remove_file(tmp);
            }
            commit_failure = Some((idx, OpFailure::new("injected_commit_error", msg)));
            break;
        }

        match action {
            PlannedAction::Skip { before_sha256 } => {
                results.push(FileOpOutcome {
                    index: idx,
                    op: op.op,
                    path: op.path.clone(),
                    destination: op.destination.clone(),
                    status: FileOpStatus::Skipped,
                    error_code: None,
                    error: None,
                    before_sha256: before_sha256.clone(),
                    after_sha256: before_sha256,
                    current_sha256: None,
                    bytes_written: 0,
                    created_parents: 0,
                });
            }
            PlannedAction::WriteFile {
                target,
                existed,
                before_sha256,
                after_sha256,
                new_bytes,
                preserve_mode,
                missing_parents,
                staged_tmp,
            } => {
                let tmp = staged_tmp.expect("staged tmp present in phase 2");
                if let Err(e) =
                    reverify_write_cas(&target, existed, before_sha256.as_deref(), &op.path)
                {
                    let _ = fs::remove_file(&tmp);
                    commit_failure = Some((idx, e));
                    break;
                }
                if existed {
                    let bak_path = backup_dir.join(format!("bak-{idx}.bin"));
                    if let Err(e) = fs::copy(&target, &bak_path) {
                        let _ = fs::remove_file(&tmp);
                        commit_failure = Some((
                            idx,
                            OpFailure::new(
                                "io_error",
                                format!(
                                    "failed backing up {} before commit: {e}",
                                    target.display()
                                ),
                            ),
                        ));
                        break;
                    }
                    if let Err(e) = atomic_replace_file(&tmp, &target) {
                        let _ = fs::remove_file(&tmp);
                        commit_failure = Some((
                            idx,
                            OpFailure::new(
                                "io_error",
                                format!("atomic replace failed on {}: {e}", target.display()),
                            ),
                        ));
                        break;
                    }
                    rollback_stack.push(RollbackAction::RestoreFile {
                        path: target,
                        backup_path: bak_path,
                        mode: preserve_mode,
                    });
                } else {
                    if let Err(e) = atomic_replace_file(&tmp, &target) {
                        let _ = fs::remove_file(&tmp);
                        commit_failure = Some((
                            idx,
                            OpFailure::new(
                                "io_error",
                                format!("atomic create failed on {}: {e}", target.display()),
                            ),
                        ));
                        break;
                    }
                    rollback_stack.push(RollbackAction::RemoveCreatedFile { path: target });
                }
                results.push(FileOpOutcome {
                    index: idx,
                    op: op.op,
                    path: op.path.clone(),
                    destination: None,
                    status: FileOpStatus::Applied,
                    error_code: None,
                    error: None,
                    before_sha256,
                    after_sha256: Some(after_sha256),
                    current_sha256: None,
                    bytes_written: new_bytes.len(),
                    created_parents: missing_parents.len(),
                });
            }
            PlannedAction::DeleteFile {
                target,
                before_sha256,
                is_symlink,
            } => {
                if !is_symlink {
                    if let Err(e) =
                        reverify_write_cas(&target, true, before_sha256.as_deref(), &op.path)
                    {
                        commit_failure = Some((idx, e));
                        break;
                    }
                    let mode = file_mode(&target);
                    let bak_path = backup_dir.join(format!("bak-{idx}.bin"));
                    if let Err(e) = fs::copy(&target, &bak_path) {
                        commit_failure = Some((
                            idx,
                            OpFailure::new(
                                "io_error",
                                format!(
                                    "failed backing up {} before delete: {e}",
                                    target.display()
                                ),
                            ),
                        ));
                        break;
                    }
                    if let Err(e) = fs::remove_file(&target) {
                        commit_failure = Some((
                            idx,
                            OpFailure::new(
                                "io_error",
                                format!("failed deleting {}: {e}", target.display()),
                            ),
                        ));
                        break;
                    }
                    rollback_stack.push(RollbackAction::RestoreFile {
                        path: target,
                        backup_path: bak_path,
                        mode,
                    });
                } else {
                    #[cfg(unix)]
                    let link_target = fs::read_link(&target).ok();
                    if let Err(e) = fs::remove_file(&target) {
                        commit_failure = Some((
                            idx,
                            OpFailure::new(
                                "io_error",
                                format!("failed removing symlink {}: {e}", target.display()),
                            ),
                        ));
                        break;
                    }
                    #[cfg(unix)]
                    if let Some(lt) = link_target {
                        rollback_stack.push(RollbackAction::RestoreSymlink {
                            path: target,
                            target: lt,
                        });
                    }
                }
                results.push(FileOpOutcome {
                    index: idx,
                    op: op.op,
                    path: op.path.clone(),
                    destination: None,
                    status: FileOpStatus::Applied,
                    error_code: None,
                    error: None,
                    before_sha256,
                    after_sha256: None,
                    current_sha256: None,
                    bytes_written: 0,
                    created_parents: 0,
                });
            }
            PlannedAction::RenamePath {
                src,
                dst,
                src_is_dir,
                src_sha256,
                dst_existed,
                dst_sha256,
                missing_dest_parents,
            } => {
                if !src_is_dir {
                    if let Err(e) = reverify_write_cas(&src, true, src_sha256.as_deref(), &op.path)
                    {
                        commit_failure = Some((idx, e));
                        break;
                    }
                }
                let dest_label = op.destination.as_deref().unwrap_or("");
                if let Err(e) =
                    reverify_write_cas(&dst, dst_existed, dst_sha256.as_deref(), dest_label)
                {
                    commit_failure = Some((idx, e));
                    break;
                }
                let mut created_here = 0usize;
                let mut dir_err = None;
                for dir in &missing_dest_parents {
                    if !dir.exists() {
                        if let Err(e) = fs::create_dir(dir) {
                            dir_err = Some(OpFailure::new(
                                "io_error",
                                format!(
                                    "failed creating destination parent {}: {e}",
                                    dir.display()
                                ),
                            ));
                            break;
                        }
                        rollback_stack.push(RollbackAction::RemoveCreatedDir { path: dir.clone() });
                        created_here += 1;
                    }
                }
                if let Some(e) = dir_err {
                    commit_failure = Some((idx, e));
                    break;
                }

                let overwritten_dst_bak = if dst_existed {
                    let mode = file_mode(&dst);
                    let bak_path = backup_dir.join(format!("bak-dst-{idx}.bin"));
                    if let Err(e) = fs::copy(&dst, &bak_path) {
                        commit_failure = Some((
                            idx,
                            OpFailure::new(
                                "io_error",
                                format!(
                                    "failed backing up rename destination {}: {e}",
                                    dst.display()
                                ),
                            ),
                        ));
                        break;
                    }
                    Some((bak_path, mode))
                } else {
                    None
                };

                let mv_res = if src_is_dir {
                    fs::rename(&src, &dst)
                } else {
                    atomic_replace_file(&src, &dst)
                };
                if let Err(e) = mv_res {
                    commit_failure = Some((
                        idx,
                        OpFailure::new(
                            "io_error",
                            format!(
                                "failed renaming {} -> {}: {e}",
                                src.display(),
                                dst.display()
                            ),
                        ),
                    ));
                    break;
                }
                // Rollback order is LIFO: first reverse rename (`dst` -> `src`), THEN restore overwritten `dst` if any.
                if let Some((bak_path, mode)) = overwritten_dst_bak {
                    rollback_stack.push(RollbackAction::RestoreFile {
                        path: dst.clone(),
                        backup_path: bak_path,
                        mode,
                    });
                }
                rollback_stack.push(RollbackAction::ReverseRename {
                    src,
                    dst,
                    is_dir: src_is_dir,
                });
                results.push(FileOpOutcome {
                    index: idx,
                    op: op.op,
                    path: op.path.clone(),
                    destination: op.destination.clone(),
                    status: FileOpStatus::Applied,
                    error_code: None,
                    error: None,
                    before_sha256: src_sha256.clone(),
                    after_sha256: src_sha256,
                    current_sha256: None,
                    bytes_written: 0,
                    created_parents: created_here,
                });
            }
            PlannedAction::MakeDir { missing_dirs } => {
                let mut created_here = 0usize;
                let mut dir_err = None;
                for dir in &missing_dirs {
                    if !dir.exists() {
                        if let Err(e) = fs::create_dir(dir) {
                            dir_err = Some(OpFailure::new(
                                "io_error",
                                format!("failed creating directory {}: {e}", dir.display()),
                            ));
                            break;
                        }
                        rollback_stack.push(RollbackAction::RemoveCreatedDir { path: dir.clone() });
                        created_here += 1;
                    }
                }
                if let Some(e) = dir_err {
                    commit_failure = Some((idx, e));
                    break;
                }
                results.push(FileOpOutcome {
                    index: idx,
                    op: op.op,
                    path: op.path.clone(),
                    destination: None,
                    status: FileOpStatus::Applied,
                    error_code: None,
                    error: None,
                    before_sha256: None,
                    after_sha256: None,
                    current_sha256: None,
                    bytes_written: 0,
                    created_parents: created_here,
                });
            }
        }
    }

    if let Some((fail_idx, fail_err)) = commit_failure {
        // Clean up any remaining unused temp files from ops after `fail_idx`.
        for rem in planned.into_iter().flatten() {
            if let PlannedAction::WriteFile {
                staged_tmp: Some(tmp),
                ..
            } = rem
            {
                let _ = fs::remove_file(tmp);
            }
        }
        let rollback_errors = unwind_rollback(&mut rollback_stack);
        let _ = fs::remove_dir_all(&backup_dir);

        for r in &mut results {
            if r.status == FileOpStatus::Applied {
                r.status = FileOpStatus::RolledBack;
            }
        }
        results.push(outcome_failed(fail_idx, &ops[fail_idx], fail_err));
        for (idx, op) in ops.iter().enumerate().skip(fail_idx + 1) {
            results.push(FileOpOutcome {
                index: idx,
                op: op.op,
                path: op.path.clone(),
                destination: op.destination.clone(),
                status: FileOpStatus::Aborted,
                error_code: None,
                error: None,
                before_sha256: None,
                after_sha256: None,
                current_sha256: None,
                bytes_written: 0,
                created_parents: 0,
            });
        }
        return finalize_batch_report(
            tx_id.to_string(),
            canon_root,
            BatchMode::Atomic,
            false,
            BatchStatus::RolledBack,
            rollback_errors,
            results,
        );
    }

    let _ = fs::remove_dir_all(&backup_dir);
    finalize_batch_report(
        tx_id.to_string(),
        canon_root,
        BatchMode::Atomic,
        false,
        BatchStatus::Committed,
        Vec::new(),
        results,
    )
}

pub const RECENT_FILE_OPS_META_KEY: &str = "recent_file_ops_log";
const MAX_RECENT_FILE_OPS_ENTRIES: usize = 50;

/// Append a compact, zero-secret file-operation summary to the global `coordinator_meta`
/// ring buffer (`recent_file_ops_log`) so live Control Center Overview always previews file writes.
pub fn record_global_file_ops_ring(
    store: &mut EventStore,
    session_id: Option<&str>,
    actor_id: &str,
    report: &BatchFileReport,
) -> Result<(), StoreError> {
    let mut entries: Vec<Value> = store
        .get_coordinator_meta_text(RECENT_FILE_OPS_META_KEY)?
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(&raw).ok())
        .unwrap_or_default();
    let ops_summary: Vec<Value> = report
        .results
        .iter()
        .take(32)
        .map(|r| {
            json!({
                "index": r.index,
                "op": r.op,
                "path": r.path,
                "destination": r.destination,
                "status": r.status,
                "error_code": r.error_code,
                "before_sha256": r.before_sha256,
                "after_sha256": r.after_sha256,
                "bytes_written": r.bytes_written,
            })
        })
        .collect();
    let entry = json!({
        "tx_id": report.tx_id,
        "session_id": session_id.filter(|s| !s.trim().is_empty()),
        "actor_id": actor_id,
        "workspace_root": report.workspace_root,
        "mode": report.mode.as_str(),
        "status": report.status,
        "dry_run": report.dry_run,
        "rolled_back": report.rolled_back,
        "total_ops": report.total_ops,
        "succeeded_count": report.succeeded_count,
        "skipped_count": report.skipped_count,
        "failed_count": report.failed_count,
        "succeeded_paths": report.succeeded_paths,
        "failed_paths": report.failed_paths,
        "ops": ops_summary,
        "recorded_at_ms": now_epoch_ms(),
        "recorded_at": now_rfc3339_utc(),
    });
    entries.insert(0, entry);
    if entries.len() > MAX_RECENT_FILE_OPS_ENTRIES {
        entries.truncate(MAX_RECENT_FILE_OPS_ENTRIES);
    }
    let encoded = serde_json::to_string(&entries)
        .map_err(|e| StoreError::State(format!("serialize recent_file_ops_log: {e}")))?;
    store.set_coordinator_meta_text(RECENT_FILE_OPS_META_KEY, &encoded)?;
    Ok(())
}

/// Read the latest `limit` compact file-operation audit entries from `coordinator_meta`.
pub fn list_recent_file_ops(store: &EventStore, limit: usize) -> Vec<Value> {
    let mut entries: Vec<Value> = store
        .get_coordinator_meta_text(RECENT_FILE_OPS_META_KEY)
        .ok()
        .flatten()
        .and_then(|raw| serde_json::from_str::<Vec<Value>>(&raw).ok())
        .unwrap_or_default();
    if entries.len() > limit {
        entries.truncate(limit);
    }
    entries
}

/// Record a compact, zero-secret audit event in canonical `EventStore` for a completed single or
/// batch file operation (stores metadata, paths, hashes, and status — NEVER raw file contents).
pub fn record_file_ops_audit_event(
    store: &mut EventStore,
    session_id: &str,
    actor_id: &str,
    report: &BatchFileReport,
) -> Result<(), StoreError> {
    let _ = record_global_file_ops_ring(
        store,
        (!session_id.trim().is_empty()).then_some(session_id),
        actor_id,
        report,
    );
    if session_id.trim().is_empty() {
        return Ok(());
    }
    let mut payload = BTreeMap::new();
    payload.insert("role".into(), Value::String("tool".into()));
    payload.insert("kind".into(), Value::String("file_ops.executed".into()));
    payload.insert("tx_id".into(), Value::String(report.tx_id.clone()));
    payload.insert(
        "mode".into(),
        Value::String(report.mode.as_str().to_string()),
    );
    payload.insert(
        "status".into(),
        serde_json::to_value(report.status).unwrap_or(Value::String("unknown".into())),
    );
    payload.insert("dry_run".into(), Value::Bool(report.dry_run));
    payload.insert("rolled_back".into(), Value::Bool(report.rolled_back));
    payload.insert(
        "workspace_root".into(),
        Value::String(report.workspace_root.clone()),
    );
    payload.insert("total_ops".into(), json!(report.total_ops));
    payload.insert("succeeded_count".into(), json!(report.succeeded_count));
    payload.insert("skipped_count".into(), json!(report.skipped_count));
    payload.insert("failed_count".into(), json!(report.failed_count));
    payload.insert(
        "text".into(),
        Value::String(format!(
            "file_ops [{} {:?}] {} ops: {} succeeded, {} skipped, {} failed",
            report.mode.as_str(),
            report.status,
            report.total_ops,
            report.succeeded_count,
            report.skipped_count,
            report.failed_count
        )),
    );
    let compact_items: Vec<Value> = report
        .results
        .iter()
        .map(|r| {
            json!({
                "index": r.index,
                "op": r.op,
                "path": r.path,
                "destination": r.destination,
                "status": r.status,
                "error_code": r.error_code,
                "before_sha256": r.before_sha256,
                "after_sha256": r.after_sha256,
                "bytes_written": r.bytes_written,
            })
        })
        .collect();
    payload.insert("ops".into(), Value::Array(compact_items));

    let fencing_token = store
        .list_active_locks(now_epoch_ms(), &crate::coordinator::OsProcessProbe)?
        .into_iter()
        .find(|l| l.session_id == session_id)
        .map(|l| l.fencing_token)
        .unwrap_or_else(|| "1".into());
    store.append_next(EventDraft {
        event_id: format!("file-ops-{}", report.tx_id),
        session_id: session_id.to_string(),
        actor_id: actor_id.to_string(),
        fencing_token,
        event_type: "message.appended".into(),
        recorded_at: now_rfc3339_utc(),
        payload,
    })?;
    Ok(())
}

/// Wrap a single [`FileOpOutcome`] into a [`BatchFileReport`] (for uniform JSON & audit logging).
pub fn wrap_single_outcome(
    workspace_root: &Path,
    dry_run: bool,
    outcome: FileOpOutcome,
) -> BatchFileReport {
    let status = match outcome.status {
        FileOpStatus::Applied | FileOpStatus::Skipped => BatchStatus::Committed,
        FileOpStatus::Validated => BatchStatus::DryRun,
        FileOpStatus::Failed => BatchStatus::Failed,
        FileOpStatus::Aborted => BatchStatus::Aborted,
        FileOpStatus::RolledBack => BatchStatus::RolledBack,
    };
    let canon = fs::canonicalize(workspace_root).unwrap_or_else(|_| workspace_root.to_path_buf());
    finalize_batch_report(
        next_tx_id(),
        &canon,
        BatchMode::Atomic,
        dry_run,
        status,
        Vec::new(),
        vec![outcome],
    )
}
