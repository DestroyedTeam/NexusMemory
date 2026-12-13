//! Phase 2/3 Runtime Safety Guards:
//! 1. **Pre-Flight Schema Version Guard (`verify_external_sqlite_schema`)**: Inspects external
//!    Harness SQLite databases (`Codex state_5.sqlite`, `OpenCode opencode.db`, `T3 Code statev2.sqlite`,
//!    `Cursor state.vscdb`, `WorkBuddy workbuddy.db`) via read-only `PRAGMA table_info(...)` before
//!    mutating them. If an unknown future Harness schema breaks required tables/columns, degrades
//!    cleanly to read-only instead of corrupting user data.
//! 2. **Running Desktop GUI Process Guard & Deferred Projection Queue (`deferred_projections`)**:
//!    Prevents clobbering closed-source desktop GUI in-memory caches while the GUI is actively running,
//!    queuing SQLite projections cleanly and flushing them once the GUI exits or becomes idle.

use crate::store::{EventStore, StoreError};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
#[cfg(unix)]
use std::process::Command;
use std::time::Duration;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SchemaGuardStatus {
    pub harness_id: String,
    pub db_path: String,
    pub compatible: bool,
    pub schema_fingerprint: String,
    pub missing_tables: Vec<String>,
    pub missing_columns: Vec<String>,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredProjectionRecord {
    pub defer_id: String,
    pub session_id: String,
    pub target_harness: String,
    pub native_session_id: String,
    pub target_path: String,
    pub extra_home: Option<String>,
    pub cwd: String,
    pub reason: String,
    pub queued_head_sequence: u64,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeferredFlushReport {
    pub inspected: usize,
    pub flushed: usize,
    pub still_deferred: usize,
    pub failed: usize,
    pub details: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum GuardedProjectOutcome {
    Projected {
        projected_sequence: u64,
        written_bytes: usize,
    },
    Deferred {
        defer_id: String,
        reason: String,
    },
}

/// Pluggable process-table probe for detecting active closed-source desktop GUI Harnesses.
pub trait GuiProcessProbe: Send + Sync {
    fn is_gui_running(&self, harness_id: &str) -> bool;

    /// Target-aware check: real OS process probes skip deferring isolated `/tmp` sandbox tests
    /// while ALWAYS protecting live databases under the user's real home directory!
    fn is_gui_running_for_target(&self, harness_id: &str, _target_path: &Path) -> bool {
        self.is_gui_running(harness_id)
    }
}

/// Default OS process probe inspecting running desktop GUI binaries (`ps -ax -o comm=` on Unix).
pub struct OsGuiProcessProbe;

/// No-op probe for isolated sandbox/unit tests where host desktop apps should not defer writes.
pub struct NoGuiRunningProbe;

impl GuiProcessProbe for NoGuiRunningProbe {
    fn is_gui_running(&self, _harness_id: &str) -> bool {
        false
    }
}

pub fn gui_process_tokens(harness_id: &str) -> &'static [&'static str] {
    match harness_id {
        "cursor" => &["Cursor"],
        "warp-oz" | "warp" => &["Warp", "stable"],
        "workbuddy" => &["WorkBuddy"],
        "trae" => &["Trae"],
        "codex" | "codex-cli" | "codex-app" => &["ChatGPT", "Codex"],
        "claude-desktop"
        | "claude-desktop-3p"
        | "claude-desktop-3p-chat"
        | "claude-desktop-3p-cowork"
        | "claude-desktop-3p-code" => &["Claude"],
        "t3code" | "t3-code" => &["T3 Code", "T3 Code (Beta)", "t3-code"],
        "antigravity" => &["Antigravity"],
        "windsurf" => &["Windsurf"],
        _ => &[],
    }
}

/// Resolve the host user's live home directory across Unix (`HOME`) and Windows (`USERPROFILE`).
fn resolve_live_user_home() -> Option<PathBuf> {
    std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
}

/// Strip Windows verbatim path prefixes (`\\?\C:\...` -> `C:\...`, `\\?\UNC\server\share` -> `\\server\share`)
/// so comparisons between `fs::canonicalize` output and non-verbatim paths are always symmetric (`P0-2`).
fn strip_windows_verbatim_prefix(path: &Path) -> PathBuf {
    let raw = path.to_string_lossy();
    if let Some(rest) = raw.strip_prefix(r"\\?\UNC\") {
        return PathBuf::from(format!(r"\\{rest}"));
    }
    if let Some(rest) = raw.strip_prefix(r"\\?\") {
        return PathBuf::from(rest);
    }
    path.to_path_buf()
}

/// Hardened POSIX left-to-right component-by-component path resolver for security fences (`V1` / `V7`, `P0-2`):
/// - Resolves relative paths via `std::env::current_dir()`.
/// - Walks components strictly left-to-right, probing every pushed component with `fs::symlink_metadata`
///   BEFORE processing any subsequent `..` (`Component::ParentDir`)!
///   - Defeats intermediate symlink + `..` traversal (`/tmp/esc/link/../../statev2.sqlite`).
///   - Defeats dangling symlinks (`/tmp/dangling -> $HOME/.t3/userdata/new.sqlite`) because
///     `symlink_metadata` succeeds even when the symlink target does not exist yet!
/// - Strips Windows `\\?\` verbatim prefixes symmetrically.
pub(crate) fn canonicalize_for_security_fence(path: &Path) -> PathBuf {
    use std::collections::VecDeque;
    use std::path::Component;

    let clean_in = strip_windows_verbatim_prefix(path);
    let abs = if clean_in.is_absolute() {
        clean_in
    } else if let Ok(cwd) = std::env::current_dir() {
        strip_windows_verbatim_prefix(&cwd).join(clean_in)
    } else {
        clean_in
    };

    let mut queue: VecDeque<std::ffi::OsString> = VecDeque::new();
    let mut resolved = PathBuf::new();
    for comp in abs.components() {
        match comp {
            Component::Prefix(p) => {
                resolved = PathBuf::from(p.as_os_str());
            }
            Component::RootDir => {
                resolved.push(comp.as_os_str());
            }
            Component::CurDir => {}
            Component::ParentDir => queue.push_back(std::ffi::OsString::from("..")),
            Component::Normal(s) => queue.push_back(s.to_os_string()),
        }
    }

    let mut symlink_hops = 0usize;
    const MAX_SYMLINK_HOPS: usize = 40;

    while let Some(seg) = queue.pop_front() {
        if seg == "." {
            continue;
        }
        if seg == ".." {
            // Only pop after all preceding symlinks have ALREADY been expanded!
            let _ = resolved.pop();
            continue;
        }
        let candidate = resolved.join(&seg);
        if symlink_hops < MAX_SYMLINK_HOPS {
            if let Ok(meta) = fs::symlink_metadata(&candidate) {
                if meta.file_type().is_symlink() {
                    if let Ok(raw_target) = fs::read_link(&candidate) {
                        symlink_hops += 1;
                        let link_target = strip_windows_verbatim_prefix(&raw_target);
                        let mut prepend: Vec<std::ffi::OsString> = Vec::new();
                        if link_target.is_absolute() {
                            resolved = PathBuf::new();
                            for c in link_target.components() {
                                match c {
                                    Component::Prefix(p) => {
                                        resolved = PathBuf::from(p.as_os_str());
                                    }
                                    Component::RootDir => {
                                        resolved.push(c.as_os_str());
                                    }
                                    Component::CurDir => {}
                                    Component::ParentDir => {
                                        prepend.push(std::ffi::OsString::from(".."))
                                    }
                                    Component::Normal(s) => prepend.push(s.to_os_string()),
                                }
                            }
                        } else {
                            for c in link_target.components() {
                                match c {
                                    Component::CurDir => {}
                                    Component::ParentDir => {
                                        prepend.push(std::ffi::OsString::from(".."))
                                    }
                                    Component::Normal(s) => prepend.push(s.to_os_string()),
                                    _ => {}
                                }
                            }
                        }
                        for item in prepend.into_iter().rev() {
                            queue.push_front(item);
                        }
                        continue;
                    }
                }
            }
        }
        resolved = candidate;
    }

    strip_windows_verbatim_prefix(&resolved)
}

/// Component-wise path prefix check that folds case on case-insensitive filesystems
/// (macOS APFS/HFS+ and Windows NTFS) and strips Windows verbatim prefixes so `/.T3/UserData/`
/// and `\\?\C:\...` can NEVER bypass security fences.
fn path_has_prefix_fence(target_norm: &Path, root_norm: &Path) -> bool {
    let t_clean = strip_windows_verbatim_prefix(target_norm);
    let r_clean = strip_windows_verbatim_prefix(root_norm);
    let norm_comps = |p: &Path| -> Vec<String> {
        p.components()
            .map(|c| {
                let s = c.as_os_str().to_string_lossy();
                #[cfg(any(target_os = "macos", windows))]
                {
                    s.to_lowercase()
                }
                #[cfg(not(any(target_os = "macos", windows)))]
                {
                    s.into_owned()
                }
            })
            .collect()
    };
    let t_comps = norm_comps(&t_clean);
    let r_comps = norm_comps(&r_clean);
    if r_comps.is_empty() || t_comps.len() < r_comps.len() {
        return false;
    }
    t_comps[..r_comps.len()] == r_comps[..]
}

/// Returns `true` ONLY when `norm_target` resides inside a genuine OS temp directory AND that
/// temp directory is strictly NOT `$HOME` itself, NOT an ancestor of `$HOME` (e.g. `TMPDIR=$HOME`
/// or `TMPDIR=/`), and NOT filesystem root (`P0-2`)!
fn is_resolved_safe_temp_sandbox(norm_target: &Path, norm_home: Option<&Path>) -> bool {
    #[cfg(unix)]
    let temp_roots = [
        canonicalize_for_security_fence(&std::env::temp_dir()),
        // On macOS `std::env::temp_dir()` is `/var/folders/.../T` while `/tmp` resolves to
        // `/private/tmp`; both are genuine OS temp roots (subject to the same `$HOME`/root guards).
        canonicalize_for_security_fence(Path::new("/tmp")),
    ];
    #[cfg(not(unix))]
    let temp_roots = [canonicalize_for_security_fence(&std::env::temp_dir())];
    for norm_temp in temp_roots {
        // Reject root `/` or bare drive root `C:\` as a temp whitelist
        if norm_temp.components().count() <= 1 {
            continue;
        }
        if let Some(nh) = norm_home {
            // Reject when temp_dir == $HOME OR temp_dir is an ancestor of $HOME (e.g. TMPDIR=$HOME or Windows GetTempPathW fallback)
            if path_has_prefix_fence(nh, &norm_temp) {
                continue;
            }
        }
        if path_has_prefix_fence(norm_target, &norm_temp) {
            return true;
        }
    }
    false
}

/// Hard red-line write fence (`V1`): unconditionally refuse ANY write targeting the host user's
/// live `~/.t3/userdata/` directory (especially `statev2.sqlite` and embedded `antigravity-acp`
/// conversation DBs). Isolated temporary test sandboxes (outside the real `$HOME/.t3/userdata`)
/// remain allowed for E2E regression tests.
/// Fail-closed when `HOME`/`USERPROFILE` is unset and target touches any `.t3/userdata` segment.
pub fn reject_live_t3_userdata_write(target: &Path) -> Result<(), StoreError> {
    let target_norm = canonicalize_for_security_fence(target);
    let Some(home) = resolve_live_user_home() else {
        // Fail-closed when HOME/USERPROFILE is unset: reject any `.t3/userdata` target outside genuine temp.
        let lowered = target_norm
            .to_string_lossy()
            .replace('\\', "/")
            .to_lowercase();
        if lowered.contains("/.t3/userdata/") || lowered.ends_with("/.t3/userdata") {
            return Err(StoreError::Conflict(format!(
                "V1 hard fence: HOME unset; refusing write to T3 Code userdata path '{}'",
                target.display()
            )));
        }
        return Ok(());
    };
    let live_t3_userdata = canonicalize_for_security_fence(&home.join(".t3").join("userdata"));
    if path_has_prefix_fence(&target_norm, &live_t3_userdata) {
        return Err(StoreError::Conflict(format!(
            "V1 hard fence: refusing write to live T3 Code userdata path '{}'",
            target.display()
        )));
    }
    Ok(())
}

/// Gate resource writes (skills/rules/MCP) into live `~/.t3/userdata/providers/antigravity/*/config`
/// behind explicit opt-in (`NMS_ALLOW_T3_AG_RESOURCE_SYNC=1`) so host `~/.t3/userdata/` stays
/// strictly read-only by default while isolated temp test sandboxes continue working.
/// Always resolves symlinks left-to-right FIRST and enforces bounded `temp_dir()` validation (`P0-2`).
pub fn is_live_t3_userdata_resource_write_allowed(home_root: &Path) -> bool {
    let opted_in = std::env::var("NMS_ALLOW_T3_AG_RESOURCE_SYNC")
        .map(|v| matches!(v.trim(), "1" | "true" | "TRUE" | "yes"))
        .unwrap_or(false);
    if opted_in {
        return true;
    }
    let root_norm = canonicalize_for_security_fence(home_root);
    let Some(live_home) = resolve_live_user_home() else {
        // When HOME is unset, allow only genuine OS temp sandboxes without `.t3/userdata` prefix
        let lowered = root_norm
            .to_string_lossy()
            .replace('\\', "/")
            .to_lowercase();
        if lowered.contains("/.t3/userdata") {
            return false;
        }
        return is_resolved_safe_temp_sandbox(&root_norm, None);
    };
    let live_home_norm = canonicalize_for_security_fence(&live_home);
    let live_t3_norm = canonicalize_for_security_fence(&live_home.join(".t3").join("userdata"));
    let root_t3_norm = canonicalize_for_security_fence(&home_root.join(".t3").join("userdata"));
    if path_has_prefix_fence(&root_norm, &live_t3_norm)
        || path_has_prefix_fence(&root_t3_norm, &live_t3_norm)
    {
        return false;
    }
    if is_resolved_safe_temp_sandbox(&root_norm, Some(&live_home_norm)) {
        return true;
    }
    !path_has_prefix_fence(&root_norm, &live_home_norm)
}

/// Whether experimental Tier-C synthetic JSON writes (`windsurf`, `trae`, `warp-oz`, `kiro`,
/// `amp`, `zed`, `goose`) are permitted for `target_or_home`.
/// On the live host `$HOME` / `%USERPROFILE%`, these degrade to read-only by default unless
/// `NMS_ALLOW_EXPERIMENTAL_TIER_C_WRITES=1` is explicitly set; bounded resolved OS temp sandboxes
/// remain testable while `TMPDIR=$HOME`, symlinks + `..`, and dangling symlinks are all blocked (`P0-2`).
pub fn is_experimental_tier_c_write_allowed(target_or_home: &Path) -> bool {
    if std::env::var("NMS_ALLOW_EXPERIMENTAL_TIER_C_WRITES")
        .ok()
        .as_deref()
        == Some("1")
    {
        return true;
    }
    let norm_target = canonicalize_for_security_fence(target_or_home);
    let Some(live_home) = resolve_live_user_home() else {
        return is_resolved_safe_temp_sandbox(&norm_target, None);
    };
    let norm_home = canonicalize_for_security_fence(&live_home);
    if is_resolved_safe_temp_sandbox(&norm_target, Some(&norm_home)) {
        return true;
    }
    !path_has_prefix_fence(&norm_target, &norm_home)
}

impl GuiProcessProbe for OsGuiProcessProbe {
    fn is_gui_running(&self, harness_id: &str) -> bool {
        let tokens = gui_process_tokens(harness_id);
        if tokens.is_empty() {
            return false;
        }
        #[cfg(unix)]
        {
            // Cache the OS process basename table for 2 seconds so checking 50+ deferred
            // bindings in one watch-tick forks `/bin/ps` AT MOST ONCE instead of 90+ times!
            use std::sync::{Mutex, OnceLock};
            use std::time::Instant;
            type PsSnapshotCache = Mutex<Option<(Instant, BTreeSet<String>)>>;
            static PS_CACHE: OnceLock<PsSnapshotCache> = OnceLock::new();
            let cache = PS_CACHE.get_or_init(|| Mutex::new(None));
            if let Ok(mut guard) = cache.lock() {
                let fresh = guard
                    .as_ref()
                    .map(|(ts, _)| ts.elapsed() < Duration::from_secs(2))
                    .unwrap_or(false);
                if !fresh {
                    let mut names = BTreeSet::new();
                    if let Ok(out) = Command::new("ps").args(["-ax", "-o", "comm="]).output() {
                        if out.status.success() {
                            let text = String::from_utf8_lossy(&out.stdout);
                            for line in text.lines() {
                                let trimmed = line.trim();
                                // Never misclassify embedded CLI/ACP helper binaries (e.g.
                                // `~/.t3/tools/antigravity-acp/.../antigravity` or `node_modules`)
                                // as a running desktop GUI app.
                                if trimmed.contains("/.t3/tools/")
                                    || trimmed.contains("antigravity-acp")
                                    || trimmed.contains("/node_modules/")
                                {
                                    continue;
                                }
                                #[cfg(target_os = "macos")]
                                if !trimmed.contains(".app/Contents/MacOS/") {
                                    continue;
                                }
                                let base = Path::new(trimmed)
                                    .file_name()
                                    .and_then(|n| n.to_str())
                                    .unwrap_or(trimmed);
                                if !base.is_empty() {
                                    names.insert(base.to_ascii_lowercase());
                                }
                            }
                        }
                    }
                    *guard = Some((Instant::now(), names));
                }
                if let Some((_, ref names)) = *guard {
                    return tokens
                        .iter()
                        .any(|t| names.contains(&t.to_ascii_lowercase()));
                }
            }
            false
        }
        #[cfg(not(unix))]
        {
            let _ = tokens;
            false
        }
    }
    fn is_gui_running_for_target(&self, harness_id: &str, target_path: &Path) -> bool {
        let norm_target = canonicalize_for_security_fence(target_path);
        let live_home_norm = resolve_live_user_home().map(|h| canonicalize_for_security_fence(&h));
        if is_resolved_safe_temp_sandbox(&norm_target, live_home_norm.as_deref()) {
            return false;
        }
        self.is_gui_running(harness_id)
    }
}
/// Inspect an external Harness SQLite database BEFORE writing to ensure an unknown future schema
/// never causes blind corruption!
pub fn verify_external_sqlite_schema(
    harness_id: &str,
    db_path: &Path,
) -> Result<SchemaGuardStatus, StoreError> {
    if !db_path.is_file() {
        return Ok(SchemaGuardStatus {
            harness_id: harness_id.into(),
            db_path: db_path.to_string_lossy().into_owned(),
            compatible: true,
            schema_fingerprint: "absent".into(),
            missing_tables: Vec::new(),
            missing_columns: Vec::new(),
            reason: None,
        });
    }

    let ro = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = ro.busy_timeout(Duration::from_millis(1000));

    let mut tables: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    {
        let mut stmt = ro.prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND name NOT LIKE 'sqlite_%' ORDER BY name ASC",
        )?;
        let names: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))?
            .filter_map(Result::ok)
            .collect();
        for tname in names {
            let mut cols = BTreeSet::new();
            let quoted = tname.replace('"', "\"\"");
            if let Ok(mut cstmt) = ro.prepare(&format!("PRAGMA table_info(\"{quoted}\")")) {
                if let Ok(rows) = cstmt.query_map([], |r| r.get::<_, String>(1)) {
                    for c in rows.flatten() {
                        cols.insert(c);
                    }
                }
            }
            tables.insert(tname, cols);
        }
    }

    let mut hasher = Sha256::new();
    for (t, cols) in &tables {
        hasher.update(t.as_bytes());
        hasher.update(b":");
        for c in cols {
            hasher.update(c.as_bytes());
            hasher.update(b",");
        }
        hasher.update(b";");
    }
    let fingerprint = format!("{:x}", hasher.finalize());

    let mut missing_tables = Vec::new();
    let mut missing_columns = Vec::new();

    let check_req =
        |tbl: &str, req_cols: &[&str], mt: &mut Vec<String>, mc: &mut Vec<String>| match tables
            .get(tbl)
        {
            None => mt.push(tbl.to_string()),
            Some(have) => {
                for &c in req_cols {
                    if !have.contains(c) {
                        mc.push(format!("{tbl}.{c}"));
                    }
                }
            }
        };

    match harness_id {
        "codex" | "codex-cli" | "codex-app" => {
            check_req(
                "threads",
                &["id", "rollout_path", "cwd"],
                &mut missing_tables,
                &mut missing_columns,
            );
        }
        "opencode" => {
            // Support BOTH OpenCode v2.4+ (`session_v2`/`session_message`/`session_part`) AND
            // real current OpenCode SQLite schema (`session`/`message`/`part`)!
            if tables.contains_key("session_v2") {
                check_req(
                    "session_v2",
                    &["id", "project_id", "directory", "title"],
                    &mut missing_tables,
                    &mut missing_columns,
                );
                check_req(
                    "session_message",
                    &["id", "session_id", "data"],
                    &mut missing_tables,
                    &mut missing_columns,
                );
                check_req(
                    "session_part",
                    &["message_id", "session_id", "ordinal", "data"],
                    &mut missing_tables,
                    &mut missing_columns,
                );
            } else {
                check_req(
                    "session",
                    &["id", "project_id", "directory", "title"],
                    &mut missing_tables,
                    &mut missing_columns,
                );
                check_req(
                    "message",
                    &["id", "session_id", "data"],
                    &mut missing_tables,
                    &mut missing_columns,
                );
                check_req(
                    "part",
                    &["id", "message_id", "session_id", "data"],
                    &mut missing_tables,
                    &mut missing_columns,
                );
            }
        }
        "t3code" | "t3-code" => {
            check_req(
                "orchestration_v2_projection_threads",
                &["thread_id", "project_id", "title", "payload_json"],
                &mut missing_tables,
                &mut missing_columns,
            );
            check_req(
                "orchestration_v2_projection_messages",
                &["message_id", "thread_id", "role", "payload_json"],
                &mut missing_tables,
                &mut missing_columns,
            );
            check_req(
                "orchestration_v2_projection_turn_items",
                &[
                    "turn_item_id",
                    "thread_id",
                    "ordinal",
                    "type",
                    "payload_json",
                ],
                &mut missing_tables,
                &mut missing_columns,
            );
            check_req(
                "orchestration_v2_turn_item_positions",
                &["thread_id", "turn_item_id", "ordinal"],
                &mut missing_tables,
                &mut missing_columns,
            );
            check_req(
                "orchestration_v2_projection_runs",
                &["run_id", "thread_id", "status"],
                &mut missing_tables,
                &mut missing_columns,
            );
            check_req(
                "projection_projects",
                &["project_id", "workspace_root", "title"],
                &mut missing_tables,
                &mut missing_columns,
            );
        }
        "antigravity" => {
            check_req(
                "conversation_summaries",
                &[
                    "conversation_id",
                    "title",
                    "workspace_uris",
                    "status",
                    "last_modified_time",
                    "last_user_input_time",
                ],
                &mut missing_tables,
                &mut missing_columns,
            );
        }
        "cursor" => {
            let has_kv = tables.contains_key("cursorDiskKV") || tables.contains_key("ItemTable");
            if !has_kv {
                missing_tables.push("cursorDiskKV|ItemTable".into());
            } else {
                let kv_tbl = if tables.contains_key("cursorDiskKV") {
                    "cursorDiskKV"
                } else {
                    "ItemTable"
                };
                check_req(
                    kv_tbl,
                    &["key", "value"],
                    &mut missing_tables,
                    &mut missing_columns,
                );
            }
        }
        "workbuddy" => {
            check_req(
                "sessions",
                &["id", "title"],
                &mut missing_tables,
                &mut missing_columns,
            );
        }
        "warp-oz" | "warp" => {
            check_req(
                "agent_conversations",
                &["conversation_id"],
                &mut missing_tables,
                &mut missing_columns,
            );
            check_req(
                "ai_queries",
                &["conversation_id", "input"],
                &mut missing_tables,
                &mut missing_columns,
            );
        }
        _ => {}
    }

    let compatible = missing_tables.is_empty() && missing_columns.is_empty();
    let reason = if compatible {
        None
    } else {
        Some(format!(
            "Pre-flight schema guard degraded '{harness_id}' ({}) to read-only: missing tables={missing_tables:?}, missing columns={missing_columns:?}",
            db_path.display()
        ))
    };

    Ok(SchemaGuardStatus {
        harness_id: harness_id.into(),
        db_path: db_path.to_string_lossy().into_owned(),
        compatible,
        schema_fingerprint: fingerprint,
        missing_tables,
        missing_columns,
        reason,
    })
}

fn target_sqlite_path_for_guard(
    harness_id: &str,
    target_path: &Path,
    extra_home: Option<&Path>,
) -> Option<std::path::PathBuf> {
    match harness_id {
        "cursor" | "t3code" | "t3-code" | "warp-oz" | "warp" => Some(target_path.to_path_buf()),
        "codex" | "codex-cli" | "codex-app" => {
            let candidate = extra_home.map(|h| h.join("state_5.sqlite"));
            candidate.filter(|p| p.is_file())
        }
        "opencode" => {
            // Walk up to `.local/share/opencode/opencode.db` if present
            let mut cur = target_path.parent();
            while let Some(d) = cur {
                let db = d.join("opencode.db");
                if db.is_file() {
                    return Some(db);
                }
                cur = d.parent();
            }
            None
        }
        "workbuddy" => extra_home
            .map(|h| h.join("workbuddy.db"))
            .filter(|p| p.is_file()),
        "antigravity" => {
            let mut cur = target_path.parent();
            while let Some(d) = cur {
                if matches!(
                    d.file_name().and_then(|n| n.to_str()),
                    Some("brain" | "conversations")
                ) {
                    if let Some(ag_root) = d.parent() {
                        let db = ag_root.join("conversation_summaries.db");
                        if db.is_file() {
                            return Some(db);
                        }
                    }
                    break;
                }
                cur = d.parent();
            }
            None
        }
        _ => None,
    }
}

impl EventStore {
    /// Record or update a deferred projection entry in `deferred_projections` (coalesced per `(session_id, target_harness)`).
    #[allow(clippy::too_many_arguments)]
    pub fn enqueue_deferred_projection(
        &mut self,
        session_id: &str,
        target_harness: &str,
        native_session_id: &str,
        target_path: &Path,
        extra_home: Option<&Path>,
        cwd: &str,
        reason: &str,
        now_ms: i64,
    ) -> Result<DeferredProjectionRecord, StoreError> {
        let defer_id = format!("{session_id}::{target_harness}");
        let head_seq = self.session_head_sequence(session_id)?;
        let target_str = target_path.to_string_lossy().into_owned();
        let extra_str = extra_home.map(|p| p.to_string_lossy().into_owned());
        self.conn.execute(
            "INSERT INTO deferred_projections(
                defer_id, session_id, target_harness, native_session_id,
                target_path, extra_home, cwd, reason, queued_head_sequence,
                created_at_ms, updated_at_ms
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?10)
             ON CONFLICT(defer_id) DO UPDATE SET
                native_session_id = excluded.native_session_id,
                target_path = excluded.target_path,
                extra_home = excluded.extra_home,
                cwd = excluded.cwd,
                reason = excluded.reason,
                queued_head_sequence = excluded.queued_head_sequence,
                updated_at_ms = excluded.updated_at_ms",
            params![
                defer_id,
                session_id,
                target_harness,
                native_session_id,
                target_str,
                extra_str,
                cwd,
                reason,
                head_seq as i64,
                now_ms
            ],
        )?;
        Ok(DeferredProjectionRecord {
            defer_id,
            session_id: session_id.into(),
            target_harness: target_harness.into(),
            native_session_id: native_session_id.into(),
            target_path: target_str,
            extra_home: extra_str,
            cwd: cwd.into(),
            reason: reason.into(),
            queued_head_sequence: head_seq,
            created_at_ms: now_ms,
            updated_at_ms: now_ms,
        })
    }

    /// List all pending deferred projections (newest updated first).
    pub fn list_deferred_projections(&self) -> Result<Vec<DeferredProjectionRecord>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT defer_id, session_id, target_harness, native_session_id,
                    target_path, extra_home, cwd, reason, queued_head_sequence,
                    created_at_ms, updated_at_ms
             FROM deferred_projections
             ORDER BY updated_at_ms DESC, defer_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let seq: i64 = r.get(8)?;
            Ok(DeferredProjectionRecord {
                defer_id: r.get(0)?,
                session_id: r.get(1)?,
                target_harness: r.get(2)?,
                native_session_id: r.get(3)?,
                target_path: r.get(4)?,
                extra_home: r.get(5)?,
                cwd: r.get(6)?,
                reason: r.get(7)?,
                queued_head_sequence: seq.max(0) as u64,
                created_at_ms: r.get(9)?,
                updated_at_ms: r.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Project a canonical session through BOTH the Pre-Flight Schema Guard and the Running Desktop
    /// GUI Process Guard. When blocked by a running GUI or incompatible future schema, safely queues
    /// into `deferred_projections` instead of risking corruption!
    #[allow(clippy::too_many_arguments)]
    pub fn project_harness_session_guarded(
        &mut self,
        session_id: &str,
        target_harness: &str,
        native_session_id: &str,
        target_path: &Path,
        extra_home: Option<&Path>,
        cwd: &str,
        now_ms: i64,
        gui_probe: &dyn GuiProcessProbe,
    ) -> Result<GuardedProjectOutcome, StoreError> {
        if let Some(sqlite_target) =
            target_sqlite_path_for_guard(target_harness, target_path, extra_home)
        {
            if gui_probe.is_gui_running_for_target(target_harness, &sqlite_target) {
                let rec = self.enqueue_deferred_projection(
                    session_id,
                    target_harness,
                    native_session_id,
                    target_path,
                    extra_home,
                    cwd,
                    "gui_running",
                    now_ms,
                )?;
                return Ok(GuardedProjectOutcome::Deferred {
                    defer_id: rec.defer_id,
                    reason: rec.reason,
                });
            }
            let guard = verify_external_sqlite_schema(target_harness, &sqlite_target)?;
            if !guard.compatible {
                let reason = guard
                    .reason
                    .unwrap_or_else(|| "schema_guard_degraded".into());
                let rec = self.enqueue_deferred_projection(
                    session_id,
                    target_harness,
                    native_session_id,
                    target_path,
                    extra_home,
                    cwd,
                    &reason,
                    now_ms,
                )?;
                return Ok(GuardedProjectOutcome::Deferred {
                    defer_id: rec.defer_id,
                    reason: rec.reason,
                });
            }
        }

        match self.project_harness_session(
            session_id,
            target_harness,
            native_session_id,
            target_path,
            extra_home,
            cwd,
            now_ms,
        ) {
            Ok(rep) => {
                let defer_id = format!("{session_id}::{target_harness}");
                let _ = self.conn.execute(
                    "DELETE FROM deferred_projections WHERE defer_id = ?1",
                    [defer_id],
                );
                Ok(GuardedProjectOutcome::Projected {
                    projected_sequence: rep.projected_sequence,
                    written_bytes: rep.written_bytes,
                })
            }
            Err(StoreError::Conflict(msg)) => {
                let rec = self.enqueue_deferred_projection(
                    session_id,
                    target_harness,
                    native_session_id,
                    target_path,
                    extra_home,
                    cwd,
                    &format!("wal_busy: {msg}"),
                    now_ms,
                )?;
                Ok(GuardedProjectOutcome::Deferred {
                    defer_id: rec.defer_id,
                    reason: rec.reason,
                })
            }
            Err(e) => Err(e),
        }
    }

    /// Check whether `(session_id, target_harness)` was already deferred for at least `head_seq`
    /// within the last `cooldown_ms` milliseconds so background watch loops do not spin on unchanged
    /// deferrals (e.g., while a desktop GUI or active T3 run is in flight).
    pub fn is_deferred_recently(
        &self,
        session_id: &str,
        target_harness: &str,
        head_seq: u64,
        now_ms: i64,
        cooldown_ms: i64,
    ) -> Result<bool, StoreError> {
        let defer_id = format!("{session_id}::{target_harness}");
        let row: Option<(i64, i64)> = self
            .conn
            .query_row(
                "SELECT queued_head_sequence, updated_at_ms
                 FROM deferred_projections
                 WHERE defer_id = ?1",
                [&defer_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        Ok(matches!(
            row,
            Some((qseq, upd))
                if qseq >= head_seq as i64 && now_ms.saturating_sub(upd) < cooldown_ms
        ))
    }

    /// Attempt to flush all queued `deferred_projections` whose target GUI has exited and whose
    /// external SQLite schema passes the Pre-Flight Schema Guard!
    pub fn flush_deferred_projections(
        &mut self,
        now_ms: i64,
        gui_probe: &dyn GuiProcessProbe,
    ) -> Result<DeferredFlushReport, StoreError> {
        self.flush_deferred_projections_with_min_age(now_ms, 0, gui_probe)
    }

    /// Flush queued `deferred_projections` that are at least `min_age_ms` old so background watch
    /// loops respect a backoff window without retrying entries that just deferred milliseconds ago.
    pub fn flush_deferred_projections_with_min_age(
        &mut self,
        now_ms: i64,
        min_age_ms: i64,
        gui_probe: &dyn GuiProcessProbe,
    ) -> Result<DeferredFlushReport, StoreError> {
        let pending = self.list_deferred_projections()?;
        let mut report = DeferredFlushReport {
            inspected: pending.len(),
            ..Default::default()
        };
        for item in pending {
            if min_age_ms > 0 && now_ms.saturating_sub(item.updated_at_ms) < min_age_ms {
                report.still_deferred += 1;
                continue;
            }
            let target_path = Path::new(&item.target_path);
            let extra_home = item.extra_home.as_deref().map(Path::new);
            // Fast O(1) zero-SQLite-write skip when the target desktop GUI is STILL running!
            if item.reason == "gui_running" {
                if let Some(sqlite_target) =
                    target_sqlite_path_for_guard(&item.target_harness, target_path, extra_home)
                {
                    if gui_probe.is_gui_running_for_target(&item.target_harness, &sqlite_target) {
                        report.still_deferred += 1;
                        continue;
                    }
                }
            }
            match self.project_harness_session_guarded(
                &item.session_id,
                &item.target_harness,
                &item.native_session_id,
                target_path,
                extra_home,
                &item.cwd,
                now_ms,
                gui_probe,
            ) {
                Ok(GuardedProjectOutcome::Projected {
                    projected_sequence, ..
                }) => {
                    report.flushed += 1;
                    if let Ok(Some(fresh_b)) =
                        self.get_binding(&item.session_id, &item.target_harness)
                    {
                        crate::watcher::prime_binding_cursor_pub(self, &fresh_b, now_ms);
                    }
                    report.details.push(format!(
                        "flushed {} -> seq #{}",
                        item.defer_id, projected_sequence
                    ));
                }
                Ok(GuardedProjectOutcome::Deferred { reason, .. }) => {
                    report.still_deferred += 1;
                    report
                        .details
                        .push(format!("deferred {} ({reason})", item.defer_id));
                }
                Err(err) => {
                    report.failed += 1;
                    report
                        .details
                        .push(format!("failed {} ({err})", item.defer_id));
                }
            }
        }
        Ok(report)
    }
}
