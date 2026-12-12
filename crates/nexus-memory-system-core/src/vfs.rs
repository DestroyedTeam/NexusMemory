//! Mode A On-Demand Virtual Filesystem Projection Backend (`NexusVfsBackend`).
//!
//! Enforces three hard engineering guarantees from the Nexus Memory v2 Architecture:
//! 1. **SQLite WAL Exemption Rule**: Unconditionally rejects mounting or serving live SQLite files
//!    (`.sqlite`, `.db`, `.vscdb`, `-wal`, `-shm`) over VFS (`VfsError::SqliteExempt`).
//! 2. **Hard-Capped LRU Memory Cache**: On-demand renders Class I single-file sessions (Claude Code,
//!    Codex, Pi, Gemini CLI, OpenCode, Antigravity, etc.) into an in-memory LRU byte cache strictly
//!    bounded by `max_cache_bytes` (default `16 MiB`) and `max_entries` (default `256`) so memory
//!    NEVER leaks or grows unboundedly regardless of session count!
//! 3. **Kernel-Style `-EBUSY` Write Gate**: Verifies `(caller_harness, caller_pid)` against active
//!    `session_locks` before allowing `open(O_WRONLY|O_RDWR)` / `write()`.

use crate::adapters::{coalesce_turns_from_events, parse_claude_code_lines, parse_codex_lines};
use crate::adapters_tier1::parse_pi_lines;
use crate::coordinator::{
    reap_and_promote_in_tx, select_unfenced_write_token, ProcessLivenessProbe, SessionLease,
};
use crate::resources::verify_safe_relative_subpath;
use crate::store::{EventDraft, EventStore, StoreError};
use rusqlite::TransactionBehavior;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::fmt;
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_VFS_MAX_CACHE_BYTES: usize = 16 * 1024 * 1024; // 16 MiB strict RAM ceiling
pub const DEFAULT_VFS_MAX_ENTRIES: usize = 256;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VfsError {
    SqliteExempt(String),
    Busy { holder: Box<SessionLease> },
    NotFound(String),
    Store(String),
}

impl fmt::Display for VfsError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SqliteExempt(p) => {
                write!(
                    f,
                    "VFS SQLite WAL exemption: refusing virtual mount for {p}"
                )
            }
            Self::Busy { holder } => write!(
                f,
                "EBUSY: session '{}' write-locked by '{}' (actor={}, pid={:?})",
                holder.session_id, holder.harness_id, holder.actor_id, holder.owner_pid
            ),
            Self::NotFound(m) => write!(f, "ENOENT: {m}"),
            Self::Store(m) => write!(f, "EIO: {m}"),
        }
    }
}
impl std::error::Error for VfsError {}

impl From<StoreError> for VfsError {
    fn from(value: StoreError) -> Self {
        match value {
            StoreError::NotFound(m) => Self::NotFound(m),
            other => Self::Store(other.to_string()),
        }
    }
}

/// Hard rule: NEVER serve live SQLite WAL files over FUSE/FSKit/WinFsp!
pub fn is_vfs_exempt_path(path: &Path) -> bool {
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    name.ends_with(".sqlite")
        || name.ends_with(".sqlite3")
        || name.ends_with(".sqlite-wal")
        || name.ends_with(".sqlite-shm")
        || name.ends_with(".db")
        || name.ends_with(".db-wal")
        || name.ends_with(".db-shm")
        || name.ends_with(".vscdb")
        || name.ends_with(".vscdb-wal")
        || name.ends_with(".vscdb-shm")
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct CacheKey {
    session_id: String,
    target_harness: String,
    head_sequence: u64,
}

struct CacheEntry {
    bytes: Vec<u8>,
    last_touch: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsCacheStats {
    pub entry_count: usize,
    pub total_bytes: usize,
    pub max_cache_bytes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsDirEntry {
    pub name: String,
    pub is_dir: bool,
    pub size_bytes: usize,
    pub etag: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VfsWriteReport {
    pub session_id: String,
    pub target_harness: String,
    pub events_appended: usize,
    pub head_sequence: u64,
}

pub const VFS_CLASS_I_HARNESSES: &[&str] =
    &["claude-code", "codex", "pi", "gemini-cli", "continue"];

/// Bounded-memory on-demand VFS projection cache + write-lock arbiter.
pub struct NexusVfsBackend {
    max_cache_bytes: usize,
    max_entries: usize,
    total_bytes: usize,
    touch_clock: u64,
    hits: u64,
    misses: u64,
    evictions: u64,
    cache: HashMap<CacheKey, CacheEntry>,
}

impl Default for NexusVfsBackend {
    fn default() -> Self {
        Self::new(DEFAULT_VFS_MAX_CACHE_BYTES, DEFAULT_VFS_MAX_ENTRIES)
    }
}

impl NexusVfsBackend {
    pub fn new(max_cache_bytes: usize, max_entries: usize) -> Self {
        Self {
            max_cache_bytes: max_cache_bytes.max(1024),
            max_entries: max_entries.max(1),
            total_bytes: 0,
            touch_clock: 0,
            hits: 0,
            misses: 0,
            evictions: 0,
            cache: HashMap::new(),
        }
    }

    pub fn stats(&self) -> VfsCacheStats {
        VfsCacheStats {
            entry_count: self.cache.len(),
            total_bytes: self.total_bytes,
            max_cache_bytes: self.max_cache_bytes,
            hits: self.hits,
            misses: self.misses,
            evictions: self.evictions,
        }
    }

    /// Enforce SQLite WAL exemption + FIFO write-lock gate before a VFS `open(O_WRONLY)` or `write()`.
    #[allow(clippy::too_many_arguments)]
    pub fn check_write_access(
        &self,
        store: &mut EventStore,
        virtual_path: &Path,
        session_id: &str,
        caller_harness: &str,
        caller_pid: Option<u32>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<(), VfsError> {
        if is_vfs_exempt_path(virtual_path) {
            return Err(VfsError::SqliteExempt(
                virtual_path.to_string_lossy().into_owned(),
            ));
        }
        let tx = store
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(StoreError::from)?;
        let holder_opt = reap_and_promote_in_tx(&tx, session_id, now_ms, probe)?;
        tx.commit().map_err(StoreError::from)?;
        if let Some(holder) = holder_opt {
            let same_holder = holder.harness_id == caller_harness && holder.owner_pid == caller_pid;
            if !same_holder {
                return Err(VfsError::Busy {
                    holder: Box::new(holder),
                });
            }
        }
        Ok(())
    }

    /// Render a Class I single-file session view on demand, cached inside the hard-capped LRU byte budget!
    pub fn read_virtual_session(
        &mut self,
        store: &EventStore,
        virtual_path: &Path,
        session_id: &str,
        target_harness: &str,
        cwd: &str,
    ) -> Result<Vec<u8>, VfsError> {
        if is_vfs_exempt_path(virtual_path) {
            return Err(VfsError::SqliteExempt(
                virtual_path.to_string_lossy().into_owned(),
            ));
        }
        let head_seq = store.session_head_sequence(session_id)?;
        if head_seq == 0 {
            return Err(VfsError::NotFound(format!(
                "session '{session_id}' has no canonical events"
            )));
        }

        let key = CacheKey {
            session_id: session_id.into(),
            target_harness: target_harness.into(),
            head_sequence: head_seq,
        };
        self.touch_clock = self.touch_clock.wrapping_add(1);
        if let Some(ent) = self.cache.get_mut(&key) {
            ent.last_touch = self.touch_clock;
            self.hits += 1;
            return Ok(ent.bytes.clone());
        }

        self.misses += 1;
        let rendered = render_session_in_memory(store, session_id, target_harness, cwd)?;
        self.insert_bounded(key, rendered.clone());
        Ok(rendered)
    }

    /// Read a contained Skill asset directly from the canonical skill store (zero extra copies!).
    pub fn read_virtual_skill_file(
        &self,
        store: &EventStore,
        skill_name: &str,
        scope: &str,
        project_id: &str,
        rel_path: &Path,
    ) -> Result<Vec<u8>, VfsError> {
        let skills = store.list_skills(Some(scope), Some(project_id))?;
        let Some(sk) = skills.into_iter().find(|s| s.skill_name == skill_name) else {
            return Err(VfsError::NotFound(format!(
                "skill '{skill_name}' not found"
            )));
        };
        let canon_dir = PathBuf::from(&sk.canonical_dir);
        let safe_target = verify_safe_relative_subpath(&canon_dir, rel_path)?;
        fs::read(safe_target).map_err(|e| VfsError::Store(e.to_string()))
    }

    /// Synthesize virtual directory entries (`readdir`) for Mode A VFS without creating files on disk!
    pub fn list_virtual_entries(
        &mut self,
        store: &EventStore,
        virtual_dir: &str,
    ) -> Result<Vec<VfsDirEntry>, VfsError> {
        let trimmed = virtual_dir.trim().trim_matches('/');
        if trimmed.contains("..") || trimmed.contains('\0') {
            return Err(VfsError::Store("path traversal rejected".into()));
        }
        let segs: Vec<&str> = if trimmed.is_empty() {
            Vec::new()
        } else {
            trimmed.split('/').collect()
        };
        match segs.as_slice() {
            [] => Ok(vec![
                VfsDirEntry {
                    name: "sessions".into(),
                    is_dir: true,
                    size_bytes: 0,
                    etag: "dir-sessions".into(),
                },
                VfsDirEntry {
                    name: "skills".into(),
                    is_dir: true,
                    size_bytes: 0,
                    etag: "dir-skills".into(),
                },
            ]),
            ["sessions"] => Ok(VFS_CLASS_I_HARNESSES
                .iter()
                .map(|h| VfsDirEntry {
                    name: (*h).to_string(),
                    is_dir: true,
                    size_bytes: 0,
                    etag: format!("dir-sess-{h}"),
                })
                .collect()),
            ["sessions", harness] => {
                if !VFS_CLASS_I_HARNESSES.contains(harness) {
                    return Err(VfsError::NotFound(format!(
                        "unknown VFS harness: {harness}"
                    )));
                }
                let ext = if matches!(*harness, "gemini-cli" | "continue") {
                    "json"
                } else {
                    "jsonl"
                };
                let sessions = store.list_all_sessions(500)?;
                let mut entries = Vec::with_capacity(sessions.len());
                for s in sessions {
                    let fname = format!("{}.{ext}", s.session_id);
                    let vpath = PathBuf::from(format!("/sessions/{harness}/{fname}"));
                    let cwd = s.workspace_cwd.as_deref().unwrap_or(".");
                    let bytes = self
                        .read_virtual_session(store, &vpath, &s.session_id, harness, cwd)
                        .unwrap_or_default();
                    entries.push(VfsDirEntry {
                        name: fname,
                        is_dir: false,
                        size_bytes: bytes.len(),
                        etag: format!("{}-{}", s.session_id, s.head_sequence),
                    });
                }
                Ok(entries)
            }
            ["skills"] => Ok(vec![
                VfsDirEntry {
                    name: "user".into(),
                    is_dir: true,
                    size_bytes: 0,
                    etag: "dir-skills-user".into(),
                },
                VfsDirEntry {
                    name: "project".into(),
                    is_dir: true,
                    size_bytes: 0,
                    etag: "dir-skills-project".into(),
                },
            ]),
            ["skills", scope] => {
                let skills = store.list_skills(Some(scope), None)?;
                Ok(skills
                    .into_iter()
                    .map(|sk| VfsDirEntry {
                        name: sk.skill_name,
                        is_dir: true,
                        size_bytes: 0,
                        etag: sk.manifest_sha256,
                    })
                    .collect())
            }
            ["skills", scope, skill_name] => {
                let skills = store.list_skills(Some(scope), None)?;
                let Some(sk) = skills.into_iter().find(|s| s.skill_name == *skill_name) else {
                    return Err(VfsError::NotFound(format!(
                        "skill '{skill_name}' not found in scope '{scope}'"
                    )));
                };
                let canon_dir = PathBuf::from(&sk.canonical_dir);
                let mut out = Vec::new();
                if let Ok(rd) = fs::read_dir(&canon_dir) {
                    for ent in rd.flatten() {
                        let p = ent.path();
                        let Ok(meta) = fs::symlink_metadata(&p) else {
                            continue;
                        };
                        if meta.file_type().is_symlink() {
                            continue;
                        }
                        if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                            out.push(VfsDirEntry {
                                name: name.to_string(),
                                is_dir: meta.is_dir(),
                                size_bytes: if meta.is_file() {
                                    meta.len() as usize
                                } else {
                                    0
                                },
                                etag: format!("{}-{}", sk.manifest_sha256, meta.len()),
                            });
                        }
                    }
                }
                out.sort_by(|a, b| a.name.cmp(&b.name));
                Ok(out)
            }
            _ => Err(VfsError::NotFound(format!(
                "virtual directory not found: /{trimmed}"
            ))),
        }
    }

    /// Invalidate all cached harness projections for `session_id` (called immediately after a VFS write-back!).
    pub fn invalidate_session(&mut self, session_id: &str) {
        let stale: Vec<CacheKey> = self
            .cache
            .keys()
            .filter(|k| k.session_id == session_id)
            .cloned()
            .collect();
        for k in stale {
            if let Some(old) = self.cache.remove(&k) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
                self.evictions += 1;
            }
        }
    }

    /// Mode A write-back: enforces SQLite WAL exemption + FIFO write-lock `-EBUSY`, parses Class I
    /// bytes, appends only new delta turns into `canonical.sqlite`, and invalidates all sibling VFS caches!
    #[allow(clippy::too_many_arguments)]
    pub fn write_virtual_session(
        &mut self,
        store: &mut EventStore,
        virtual_path: &Path,
        session_id: &str,
        target_harness: &str,
        caller_harness: &str,
        caller_pid: Option<u32>,
        payload: &[u8],
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<VfsWriteReport, VfsError> {
        self.check_write_access(
            store,
            virtual_path,
            session_id,
            caller_harness,
            caller_pid,
            now_ms,
            probe,
        )?;

        let parsed: Vec<EventDraft> = match target_harness {
            "claude-code" => parse_claude_code_lines(session_id, payload, 0, now_ms)?,
            "codex" | "codex-cli" => parse_codex_lines(session_id, payload, 0, now_ms)?,
            "pi" => parse_pi_lines(session_id, payload, 0, now_ms)?,
            _ => {
                // Portable JSON (`nexus.vfs.portable.v1`) or Gemini CLI JSON
                let val: Value = serde_json::from_slice(payload)
                    .map_err(|e| VfsError::Store(format!("invalid JSON write payload: {e}")))?;
                let msgs = val
                    .get("messages")
                    .and_then(Value::as_array)
                    .cloned()
                    .unwrap_or_default();
                let mut drafts = Vec::new();
                for (i, m) in msgs.iter().enumerate() {
                    let role = m
                        .get("role")
                        .or_else(|| m.get("type"))
                        .and_then(Value::as_str)
                        .map(|r| if r == "gemini" { "assistant" } else { r })
                        .unwrap_or("user");
                    let text = m
                        .get("text")
                        .or_else(|| m.get("content"))
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if text.is_empty() {
                        continue;
                    }
                    let mut p = std::collections::BTreeMap::new();
                    p.insert("role".into(), Value::String(role.to_string()));
                    p.insert("text".into(), Value::String(text.to_string()));
                    p.insert(
                        "source_harness".into(),
                        Value::String(target_harness.into()),
                    );
                    drafts.push(EventDraft {
                        event_id: format!("vfs-{target_harness}-{session_id}-{i}"),
                        session_id: session_id.into(),
                        actor_id: format!("vfs:{caller_harness}"),
                        fencing_token: "1".into(),
                        event_type: "message.appended".into(),
                        recorded_at: crate::time_util::epoch_ms_to_rfc3339(now_ms)
                            .unwrap_or_else(|_| "1970-01-01T00:00:00Z".into()),
                        payload: p,
                    });
                }
                drafts
            }
        };

        // Compute delta against already-committed `(role, text)` message turns so full-file PUTs are idempotent!
        let existing_events = store.list_session(session_id)?;
        let existing_pairs: Vec<(String, String)> = existing_events
            .iter()
            .filter(|e| e.event_type == "message.appended")
            .filter_map(|e| {
                let r = e.payload.get("role")?.as_str()?.to_string();
                let t = e.payload.get("text")?.as_str()?.trim().to_string();
                Some((r, t))
            })
            .collect();

        let incoming_msg_drafts: Vec<EventDraft> = parsed
            .into_iter()
            .filter(|d| d.event_type == "message.appended")
            .collect();

        let mut matched_prefix = 0usize;
        while matched_prefix < existing_pairs.len() && matched_prefix < incoming_msg_drafts.len() {
            let d = &incoming_msg_drafts[matched_prefix];
            let r = d.payload.get("role").and_then(Value::as_str).unwrap_or("");
            let t = d
                .payload
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim();
            if existing_pairs[matched_prefix].0 == r && existing_pairs[matched_prefix].1 == t {
                matched_prefix += 1;
            } else {
                break;
            }
        }

        let delta: Vec<EventDraft> = incoming_msg_drafts
            .into_iter()
            .skip(matched_prefix)
            .collect();
        let mut appended = 0usize;
        if !delta.is_empty() {
            let tx = store
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)
                .map_err(StoreError::from)?;
            let tok = select_unfenced_write_token(&tx, session_id, now_ms, probe)?;
            let actor = format!("vfs:{caller_harness}");
            for (idx, mut d) in delta.into_iter().enumerate() {
                d.event_id = format!(
                    "vfs-{target_harness}-{session_id}-{now_ms}-{}",
                    existing_events.len() + idx + 1
                );
                d.actor_id = actor.clone();
                d.fencing_token = tok.clone();
                EventStore::append_in_tx(&tx, d)?;
                appended += 1;
            }
            tx.commit().map_err(StoreError::from)?;
            self.invalidate_session(session_id);
        }

        let head_seq = store.session_head_sequence(session_id)?;
        Ok(VfsWriteReport {
            session_id: session_id.into(),
            target_harness: target_harness.into(),
            events_appended: appended,
            head_sequence: head_seq,
        })
    }

    fn insert_bounded(&mut self, key: CacheKey, bytes: Vec<u8>) {
        // Evict stale revisions of the same (session_id, target_harness) first
        let stale_keys: Vec<CacheKey> = self
            .cache
            .keys()
            .filter(|k| {
                k.session_id == key.session_id
                    && k.target_harness == key.target_harness
                    && k.head_sequence != key.head_sequence
            })
            .cloned()
            .collect();
        for sk in stale_keys {
            if let Some(old) = self.cache.remove(&sk) {
                self.total_bytes = self.total_bytes.saturating_sub(old.bytes.len());
                self.evictions += 1;
            }
        }

        let new_len = bytes.len();
        if new_len > self.max_cache_bytes {
            // Single entry exceeds entire cache budget: return without retaining in cache
            return;
        }
        while self.total_bytes + new_len > self.max_cache_bytes
            || self.cache.len() >= self.max_entries
        {
            let Some(lru_key) = self
                .cache
                .iter()
                .min_by_key(|(_, v)| v.last_touch)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(evicted) = self.cache.remove(&lru_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
                self.evictions += 1;
            }
        }
        self.total_bytes += new_len;
        self.cache.insert(
            key,
            CacheEntry {
                bytes,
                last_touch: self.touch_clock,
            },
        );
    }
}

fn render_session_in_memory(
    store: &EventStore,
    session_id: &str,
    target_harness: &str,
    cwd: &str,
) -> Result<Vec<u8>, StoreError> {
    let events = store.list_session(session_id)?;
    let title = store
        .session_title(session_id)?
        .unwrap_or_else(|| session_id.into());
    let (turns, _) = coalesce_turns_from_events(&events);

    match target_harness {
        "claude-code" => {
            let mut lines = Vec::with_capacity(turns.len() + 1);
            let mut prev_uuid: Option<String> = None;
            for (idx, t) in turns.into_iter().enumerate() {
                let uid = format!("{session_id}-v-{}", idx + 1);
                let content = if t.role == "user" {
                    Value::String(t.text)
                } else {
                    json!([{"type": "text", "text": t.text}])
                };
                lines.push(
                    serde_json::to_string(&json!({
                        "parentUuid": prev_uuid,
                        "cwd": cwd,
                        "sessionId": session_id,
                        "uuid": uid,
                        "timestamp": t.timestamp,
                        "type": t.role,
                        "message": {"role": t.role, "content": content}
                    }))
                    .unwrap(),
                );
                prev_uuid = Some(uid);
            }
            lines.push(
                serde_json::to_string(&json!({
                    "type": "custom-title",
                    "customTitle": title,
                    "sessionId": session_id
                }))
                .unwrap(),
            );
            let mut out = lines.join("\n").into_bytes();
            out.push(b'\n');
            Ok(out)
        }
        "codex" | "codex-cli" => {
            let mut lines = vec![serde_json::to_string(&json!({
                "type": "session_meta",
                "payload": {"id": session_id, "title": title, "cwd": cwd, "source": "cli"}
            }))
            .unwrap()];
            for t in turns {
                let ctype = if t.role == "user" {
                    "input_text"
                } else {
                    "output_text"
                };
                lines.push(
                    serde_json::to_string(&json!({
                        "timestamp": t.timestamp,
                        "type": "response_item",
                        "payload": {"type": "message", "role": t.role, "content": [{"type": ctype, "text": t.text}]}
                    }))
                    .unwrap(),
                );
            }
            let mut out = lines.join("\n").into_bytes();
            out.push(b'\n');
            Ok(out)
        }
        "pi" => {
            let mut lines = vec![serde_json::to_string(&json!({
                "type": "session", "version": 3, "id": session_id, "cwd": cwd, "name": title
            }))
            .unwrap()];
            let mut prev: Option<String> = None;
            for (idx, t) in turns.into_iter().enumerate() {
                let nid = format!("{session_id}-n-{}", idx + 1);
                let msg_obj = if t.role == "assistant" {
                    json!({
                        "role": "assistant",
                        "content": [{"type": "text", "text": t.text}],
                        "api": "openai-completions",
                        "provider": "nexus",
                        "model": "synced",
                        "usage": {
                            "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
                        },
                        "stopReason": "stop",
                        "timestamp": 0
                    })
                } else {
                    json!({"role": t.role, "content": [{"type": "text", "text": t.text}], "timestamp": 0})
                };
                lines.push(
                    serde_json::to_string(&json!({
                        "type": "message", "id": nid, "parentId": prev, "timestamp": t.timestamp,
                        "message": msg_obj
                    }))
                    .unwrap(),
                );
                prev = Some(nid);
            }
            let mut out = lines.join("\n").into_bytes();
            out.push(b'\n');
            Ok(out)
        }
        _ => {
            let msgs: Vec<Value> = turns
                .into_iter()
                .map(|t| json!({"role": t.role, "text": t.text, "timestamp": t.timestamp}))
                .collect();
            let mut out = serde_json::to_vec_pretty(&json!({
                "schema": "nexus.vfs.portable.v1",
                "session_id": session_id,
                "target_harness": target_harness,
                "title": title,
                "cwd": cwd,
                "messages": msgs
            }))
            .unwrap();
            out.push(b'\n');
            Ok(out)
        }
    }
}
