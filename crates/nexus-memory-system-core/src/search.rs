//! SQLite FTS5 Full-Text Search, Canonical Session Listing, One-Click Session Forking,
//! and Quarantined Conflict Resolution (`search.rs`).

use crate::adapters::sha256_hex;
use crate::coordinator::QuarantinedConflict;
use crate::resources::redact_text;
use crate::store::{EventDraft, EventStore, StoreError};
use crate::time_util::{epoch_ms_to_rfc3339, now_rfc3339_utc};
use crate::SessionEvent;
use rusqlite::{params, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{BTreeMap, HashSet};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionOriginBinding {
    pub harness_id: String,
    pub native_session_id: String,
    pub native_locator: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSummary {
    pub session_id: String,
    pub project_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub root_session_id: String,
    pub relation_kind: Option<String>,
    pub title: String,
    pub workspace_cwd: Option<String>,
    pub head_sequence: u64,
    pub status: String,
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
    pub harnesses: Vec<String>,
    pub sections: Vec<(String, String)>,
    pub is_locked: bool,
    #[serde(default)]
    pub display_title: String,
    #[serde(default)]
    pub origin_harnesses: Vec<String>,
    #[serde(default)]
    pub projected_harnesses: Vec<String>,
    #[serde(default)]
    pub origin_bindings: Vec<SessionOriginBinding>,
    #[serde(default)]
    pub is_subagent: bool,
    #[serde(default)]
    pub preview_text: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSearchHit {
    pub session_id: String,
    pub session_title: String,
    pub project_id: Option<String>,
    pub event_id: String,
    pub sequence: u64,
    pub role: String,
    pub snippet: String,
    pub recorded_at: String,
    pub match_mode: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ForkSessionReport {
    pub source_session_id: String,
    pub new_session_id: String,
    pub root_session_id: String,
    pub title: String,
    pub copied_events: usize,
    pub head_sequence: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConflictResolutionReport {
    pub conflict_id: String,
    pub session_id: String,
    pub action: String,
    pub created_fork_session_id: Option<String>,
    pub remaining_conflicts: usize,
}

fn build_safe_fts5_query(raw: &str) -> Option<String> {
    let tokens: Vec<String> = raw
        .split_whitespace()
        .map(|tok| tok.replace('"', "\"\"").trim().to_string())
        .filter(|t| !t.is_empty())
        .map(|t| format!("\"{t}\""))
        .collect();
    if tokens.is_empty() {
        None
    } else {
        Some(tokens.join(" AND "))
    }
}

fn build_substring_snippet(text: &str, needle: &str, max_chars: usize) -> String {
    let lower_text = text.to_lowercase();
    let lower_needle = needle.to_lowercase();
    if let Some(byte_pos) = lower_text.find(&lower_needle) {
        let all_chars: Vec<char> = text.chars().collect();
        let prefix_chars = lower_text[..byte_pos].chars().count().min(all_chars.len());
        let needle_chars = needle.chars().count();
        let start = prefix_chars.saturating_sub(max_chars / 3);
        let end = (prefix_chars + needle_chars + (max_chars * 2) / 3).min(all_chars.len());
        let before: String = all_chars[start..prefix_chars].iter().collect();
        let matched: String = all_chars
            [prefix_chars..(prefix_chars + needle_chars).min(all_chars.len())]
            .iter()
            .collect();
        let after: String = all_chars[(prefix_chars + needle_chars).min(all_chars.len())..end]
            .iter()
            .collect();
        let lead = if start > 0 { "…" } else { "" };
        let trail = if end < all_chars.len() { "…" } else { "" };
        return format!("{lead}{before}[{matched}]{after}{trail}");
    }
    let truncated: String = text.chars().take(max_chars).collect();
    if text.chars().count() > max_chars {
        format!("{truncated}…")
    } else {
        truncated
    }
}

fn escape_like_pattern(raw: &str) -> String {
    raw.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}

/// Returns `true` if a binding on an auto-discovered `mesh-*` session is a projected mirror
/// created by `mesh_sync` rather than an authentic origin harness session.
pub(crate) fn is_projected_mesh_binding(session_id: &str, native_session_id: &str) -> bool {
    session_id.starts_with("mesh-")
        && (native_session_id == session_id || native_session_id.starts_with("mesh-"))
}

fn strip_tag_block(input: &str, open_tag: &str, close_tag: &str) -> String {
    let mut current = input.to_string();
    while let Some(start) = current.find(open_tag) {
        if let Some(rel_end) = current[start..].find(close_tag) {
            let end = start + rel_end + close_tag.len();
            current.replace_range(start..end, " ");
        } else {
            current.truncate(start);
            break;
        }
    }
    current
}

fn clean_human_excerpt(raw: &str, max_chars: usize) -> String {
    let mut s = raw.to_string();
    for (open, close) in [
        ("<t3_code_instructions>", "</t3_code_instructions>"),
        ("<runtime_info>", "</runtime_info>"),
        ("<ADDITIONAL_METADATA>", "</ADDITIONAL_METADATA>"),
        ("<SYSTEM_MESSAGE>", "</SYSTEM_MESSAGE>"),
        ("<CONTEXT_SUMMARY>", "</CONTEXT_SUMMARY>"),
    ] {
        s = strip_tag_block(&s, open, close);
    }
    for tag in [
        "<USER_REQUEST>",
        "</USER_REQUEST>",
        "<user_request>",
        "</user_request>",
    ] {
        s = s.replace(tag, " ");
    }
    let (redacted, _) = redact_text(&s);
    let collapsed = redacted.split_whitespace().collect::<Vec<_>>().join(" ");
    let char_count = collapsed.chars().count();
    if char_count <= max_chars {
        collapsed
    } else {
        let truncated: String = collapsed
            .chars()
            .take(max_chars.saturating_sub(1))
            .collect();
        format!("{}…", truncated.trim_end())
    }
}

fn extract_delegated_slug(native_id: &str) -> Option<String> {
    if !(native_id.contains("subagent") || native_id.contains("delegated-task")) {
        return None;
    }
    let tail = native_id
        .rsplit([':', '/'])
        .next()
        .unwrap_or("")
        .replace("%3A", ":")
        .trim()
        .to_string();
    if tail.is_empty() || tail.len() < 3 {
        return None;
    }
    Some(tail)
}

pub(crate) struct SessionProvenance {
    pub(crate) display_title: String,
    pub(crate) harnesses: Vec<String>,
    pub(crate) origin_harnesses: Vec<String>,
    pub(crate) projected_harnesses: Vec<String>,
    pub(crate) origin_bindings: Vec<SessionOriginBinding>,
    pub(crate) is_subagent: bool,
    pub(crate) preview_text: Option<String>,
}

pub(crate) fn derive_session_provenance(
    conn: &rusqlite::Connection,
    session_id: &str,
    raw_title: &str,
    relation_kind: Option<&str>,
) -> SessionProvenance {
    let mut harnesses = Vec::new();
    let mut origin_harnesses = Vec::new();
    let mut projected_harnesses = Vec::new();
    let mut origin_bindings = Vec::new();
    let mut is_subagent = matches!(relation_kind, Some("subagent"));
    let mut delegated_slug: Option<String> = None;

    if let Ok(mut hstmt) = conn.prepare(
        "SELECT harness_id, native_session_id, native_locator
         FROM harness_session_bindings
         WHERE session_id = ?1
         ORDER BY harness_id ASC",
    ) {
        if let Ok(rows) = hstmt.query_map([session_id], |r| {
            Ok((
                r.get::<_, String>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, String>(2)?,
            ))
        }) {
            for (hid, nid, loc) in rows.filter_map(Result::ok) {
                harnesses.push(hid.clone());
                if nid.contains("subagent") || nid.contains("delegated-task") {
                    is_subagent = true;
                    if delegated_slug.is_none() {
                        delegated_slug = extract_delegated_slug(&nid);
                    }
                }
                if is_projected_mesh_binding(session_id, &nid) {
                    projected_harnesses.push(hid);
                } else {
                    origin_harnesses.push(hid.clone());
                    origin_bindings.push(SessionOriginBinding {
                        harness_id: hid,
                        native_session_id: nid,
                        native_locator: loc,
                    });
                }
            }
        }
    }

    // Extract a clean redacted first-turn user excerpt so untitled `mesh-*` sessions become readable.
    let mut preview_text: Option<String> = None;
    if let Ok(mut estmt) = conn.prepare(
        "SELECT event_json FROM session_events WHERE session_id = ?1 ORDER BY sequence ASC LIMIT 8",
    ) {
        if let Ok(rows) = estmt.query_map([session_id], |r| r.get::<_, String>(0)) {
            let mut fallback_excerpt: Option<String> = None;
            for ej in rows.filter_map(Result::ok) {
                if let Ok(ev) = serde_json::from_str::<SessionEvent>(&ej) {
                    let role = ev.payload.get("role").and_then(Value::as_str).unwrap_or("");
                    let text = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    let cleaned = clean_human_excerpt(text, 96);
                    if cleaned.is_empty() {
                        continue;
                    }
                    if role == "user" {
                        preview_text = Some(cleaned);
                        break;
                    }
                    if fallback_excerpt.is_none() {
                        fallback_excerpt = Some(cleaned);
                    }
                }
            }
            if preview_text.is_none() {
                preview_text = fallback_excerpt;
            }
        }
    }

    let trimmed_title = raw_title.trim();
    let title_is_opaque = trimmed_title.is_empty()
        || trimmed_title == session_id
        || trimmed_title.starts_with("mesh-");
    let display_title = if !title_is_opaque {
        clean_human_excerpt(trimmed_title, 88)
    } else if let Some(ref ex) = preview_text {
        clean_human_excerpt(ex, 72)
    } else if let Some(slug) = delegated_slug {
        format!("Subagent: {slug}")
    } else {
        session_id.to_string()
    };

    SessionProvenance {
        display_title,
        harnesses,
        origin_harnesses,
        projected_harnesses,
        origin_bindings,
        is_subagent,
        preview_text,
    }
}

impl EventStore {
    /// List canonical sessions newest-updated first, enriched with origin provenance,
    /// readable display titles, bindings, sections & lock state.
    pub fn list_all_sessions(&self, limit: usize) -> Result<Vec<SessionSummary>, StoreError> {
        let cap = limit.clamp(1, 500) as i64;
        let locked_ids: HashSet<String> = {
            let mut stmt = self.conn.prepare("SELECT session_id FROM session_locks")?;
            let out: HashSet<String> = stmt
                .query_map([], |r| r.get::<_, String>(0))?
                .filter_map(Result::ok)
                .collect();
            out
        };
        let mut stmt = self.conn.prepare(
            "SELECT session_id, project_id, parent_session_id, root_session_id, relation_kind,
                    title, workspace_cwd, head_sequence, status, created_at_ms, updated_at_ms
             FROM sessions
             ORDER BY updated_at_ms DESC, session_id ASC
             LIMIT ?1",
        )?;
        type SessRow = (
            String,
            Option<String>,
            Option<String>,
            String,
            Option<String>,
            String,
            Option<String>,
            i64,
            String,
            i64,
            i64,
        );
        let raw_rows: Vec<SessRow> = stmt
            .query_map([cap], |r| {
                Ok((
                    r.get(0)?,
                    r.get(1)?,
                    r.get(2)?,
                    r.get(3)?,
                    r.get(4)?,
                    r.get(5)?,
                    r.get(6)?,
                    r.get(7)?,
                    r.get(8)?,
                    r.get(9)?,
                    r.get(10)?,
                ))
            })?
            .filter_map(Result::ok)
            .collect();

        let mut out = Vec::with_capacity(raw_rows.len());
        for (sid, pid, parent, root, rel, title, cwd, head, status, created, updated) in raw_rows {
            let prov = derive_session_provenance(&self.conn, &sid, &title, rel.as_deref());
            let sections = self.list_session_sections(&sid)?;
            out.push(SessionSummary {
                is_locked: locked_ids.contains(&sid),
                session_id: sid,
                project_id: pid,
                parent_session_id: parent,
                root_session_id: root,
                relation_kind: rel,
                title,
                workspace_cwd: cwd,
                head_sequence: head.max(0) as u64,
                status,
                created_at_ms: created,
                updated_at_ms: updated,
                harnesses: prov.harnesses,
                sections,
                display_title: prov.display_title,
                origin_harnesses: prov.origin_harnesses,
                projected_harnesses: prov.projected_harnesses,
                origin_bindings: prov.origin_bindings,
                is_subagent: prov.is_subagent,
                preview_text: prov.preview_text,
            });
        }
        Ok(out)
    }

    /// List ALL quarantined concurrent conflicts across all sessions, newest first.
    pub fn list_all_quarantined_conflicts(&self) -> Result<Vec<QuarantinedConflict>, StoreError> {
        let mut stmt = self.conn.prepare(
            "SELECT conflict_id, session_id, source_harness, source_actor_id,
                    attempted_fencing_token, active_holder_actor, active_fencing_token,
                    reason, raw_payload_json, recorded_at_ms
             FROM quarantined_conflicts
             ORDER BY recorded_at_ms DESC, conflict_id ASC",
        )?;
        let rows = stmt.query_map([], |r| {
            let payload_str: String = r.get(8)?;
            let (safe_payload_json, _) = redact_text(&payload_str);
            Ok(QuarantinedConflict {
                conflict_id: r.get(0)?,
                session_id: r.get(1)?,
                source_harness: r.get(2)?,
                source_actor_id: r.get(3)?,
                attempted_fencing_token: r.get(4)?,
                active_holder_actor: r.get(5)?,
                active_fencing_token: r.get(6)?,
                reason: r.get(7)?,
                raw_payload_json: safe_payload_json,
                recorded_at_ms: r.get(9)?,
            })
        })?;
        let mut out = Vec::new();
        for row in rows {
            out.push(row?);
        }
        Ok(out)
    }

    /// Full-text search across canonical events via SQLite FTS5 (`bm25` ranked), with automatic
    /// CJK / punctuation substring fallback so queries like `"同步"` or `"PR #42"` always work!
    pub fn search_sessions_fts(
        &self,
        query: &str,
        project_id: Option<&str>,
        limit: usize,
    ) -> Result<Vec<SessionSearchHit>, StoreError> {
        let trimmed = query.trim();
        if trimmed.is_empty() {
            return Ok(Vec::new());
        }
        let cap = limit.clamp(1, 200) as i64;
        let proj_filter = project_id.map(str::trim).filter(|s| !s.is_empty());

        let mut hits = Vec::new();
        if let Some(fts_expr) = build_safe_fts5_query(trimmed) {
            let mut stmt = self.conn.prepare(
                "SELECT f.session_id,
                        COALESCE(s.title, f.session_id),
                        s.project_id,
                        f.event_id,
                        e.sequence,
                        f.role,
                        snippet(session_events_fts, 3, '[', ']', '…', 20),
                        e.event_json
                 FROM session_events_fts f
                 JOIN session_events e ON e.event_id = f.event_id
                 LEFT JOIN sessions s ON s.session_id = f.session_id
                 WHERE session_events_fts MATCH ?1
                   AND (?2 IS NULL OR s.project_id = ?2)
                 ORDER BY bm25(session_events_fts) ASC, e.sequence DESC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![fts_expr, proj_filter, cap], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })?;
            for row in rows.flatten() {
                let recorded_at = SessionEvent::parse(row.7.as_bytes(), None)
                    .map(|e| e.recorded_at)
                    .unwrap_or_default();
                hits.push(SessionSearchHit {
                    session_id: row.0,
                    session_title: row.1,
                    project_id: row.2,
                    event_id: row.3,
                    sequence: row.4.max(0) as u64,
                    role: row.5,
                    snippet: row.6,
                    recorded_at,
                    match_mode: "fts5".into(),
                });
            }
        }

        // Automatic CJK / punctuation substring fallback when FTS5 tokenization misses partial scripts
        if hits.is_empty() {
            let like_pat = format!("%{}%", escape_like_pattern(trimmed));
            let mut stmt = self.conn.prepare(
                "SELECT f.session_id,
                        COALESCE(s.title, f.session_id),
                        s.project_id,
                        f.event_id,
                        e.sequence,
                        f.role,
                        f.content_text,
                        e.event_json
                 FROM session_events_fts f
                 JOIN session_events e ON e.event_id = f.event_id
                 LEFT JOIN sessions s ON s.session_id = f.session_id
                 WHERE f.content_text LIKE ?1 ESCAPE '\\'
                   AND (?2 IS NULL OR s.project_id = ?2)
                 ORDER BY e.sequence DESC
                 LIMIT ?3",
            )?;
            let rows = stmt.query_map(params![like_pat, proj_filter, cap], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, i64>(4)?,
                    r.get::<_, String>(5)?,
                    r.get::<_, String>(6)?,
                    r.get::<_, String>(7)?,
                ))
            })?;
            for row in rows.flatten() {
                let recorded_at = SessionEvent::parse(row.7.as_bytes(), None)
                    .map(|e| e.recorded_at)
                    .unwrap_or_default();
                hits.push(SessionSearchHit {
                    session_id: row.0,
                    session_title: row.1,
                    project_id: row.2,
                    event_id: row.3,
                    sequence: row.4.max(0) as u64,
                    role: row.5,
                    snippet: build_substring_snippet(&row.6, trimmed, 140),
                    recorded_at,
                    match_mode: "substring".into(),
                });
            }
        }

        Ok(hits)
    }

    /// One-click safe Session Fork (`relation_kind = "fork"`): clones canonical history from
    /// `source_session_id` into a brand-new unlocked canonical session so users can continue
    /// immediately without waiting on a write lock or mutating the locked parent session!
    pub fn fork_session(
        &mut self,
        source_session_id: &str,
        requested_new_id: Option<&str>,
        new_title: Option<&str>,
        now_ms: i64,
    ) -> Result<ForkSessionReport, StoreError> {
        let source_events = self.list_session(source_session_id)?;
        if source_events.is_empty() {
            return Err(StoreError::NotFound(format!(
                "cannot fork unknown or empty session: {source_session_id}"
            )));
        }
        let source_meta = self.session_metadata(source_session_id)?;
        let root_sid = source_meta
            .as_ref()
            .map(|m| m.root_session_id.clone())
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| source_session_id.to_string());
        let project_id = source_meta.as_ref().and_then(|m| m.project_id.clone());
        let workspace_cwd = source_meta.as_ref().and_then(|m| m.workspace_cwd.clone());
        let base_title = source_meta
            .as_ref()
            .map(|m| m.title.clone())
            .unwrap_or_else(|| source_session_id.to_string());
        let fork_title = new_title
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("{base_title} (Fork)"));

        let new_sid = match requested_new_id.map(str::trim).filter(|s| !s.is_empty()) {
            Some(custom) => custom.to_string(),
            None => {
                let seed = format!("fork:{source_session_id}:{now_ms}:{}", source_events.len());
                format!("fork-{}", &sha256_hex(seed.as_bytes())[..14])
            }
        };
        if self.session_head_sequence(&new_sid)? > 0 {
            return Err(StoreError::Conflict(format!(
                "fork target session_id already exists: {new_sid}"
            )));
        }

        let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        let mut fork_meta_payload = BTreeMap::new();
        fork_meta_payload.insert("title".into(), Value::String(fork_title.clone()));
        fork_meta_payload.insert(
            "parent_session_id".into(),
            Value::String(source_session_id.to_string()),
        );
        fork_meta_payload.insert("root_session_id".into(), Value::String(root_sid.clone()));
        fork_meta_payload.insert("relation_kind".into(), Value::String("fork".into()));
        fork_meta_payload.insert(
            "forked_from_sequence".into(),
            Value::from(source_events.last().map(|e| e.sequence).unwrap_or(0)),
        );
        if let Some(ref pid) = project_id {
            fork_meta_payload.insert("project_id".into(), Value::String(pid.clone()));
        }
        if let Some(ref cwd) = workspace_cwd {
            fork_meta_payload.insert("cwd".into(), Value::String(cwd.clone()));
        }

        let mut head_seq = 0u64;
        let first = Self::append_in_tx(
            &tx,
            EventDraft {
                event_id: format!("fork-{new_sid}-init"),
                session_id: new_sid.clone(),
                actor_id: "nexus:fork".into(),
                fencing_token: "1".into(),
                event_type: "session.forked".into(),
                recorded_at: now_iso,
                payload: fork_meta_payload,
            },
        )?;
        head_seq = first.sequence.max(head_seq);

        let mut copied = 0usize;
        for (idx, ev) in source_events.into_iter().enumerate() {
            if ev.event_type != "message.appended" {
                continue;
            }
            let cloned = Self::append_in_tx(
                &tx,
                EventDraft {
                    event_id: format!("fork-{new_sid}-cp-{idx}"),
                    session_id: new_sid.clone(),
                    actor_id: ev.actor_id,
                    fencing_token: "1".into(),
                    event_type: ev.event_type,
                    recorded_at: ev.recorded_at,
                    payload: ev.payload,
                },
            )?;
            head_seq = cloned.sequence;
            copied += 1;
        }
        tx.commit()?;

        Ok(ForkSessionReport {
            source_session_id: source_session_id.into(),
            new_session_id: new_sid,
            root_session_id: root_sid,
            title: fork_title,
            copied_events: copied,
            head_sequence: head_seq,
        })
    }

    /// Resolve a quarantined concurrent write conflict cleanly (`dismiss` or `promote_fork`).
    pub fn resolve_quarantined_conflict(
        &mut self,
        conflict_id: &str,
        action: &str,
        now_ms: i64,
    ) -> Result<ConflictResolutionReport, StoreError> {
        if !matches!(action, "dismiss" | "promote_fork") {
            return Err(StoreError::State(format!(
                "unsupported conflict resolution action: {action} (expected dismiss|promote_fork)"
            )));
        }
        let conflict: Option<(String, String, String, String)> = self
            .conn
            .query_row(
                "SELECT session_id, source_harness, reason, raw_payload_json
                 FROM quarantined_conflicts WHERE conflict_id = ?1",
                [conflict_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
            )
            .optional()?;
        let Some((session_id, source_harness, reason, raw_payload_json)) = conflict else {
            return Err(StoreError::NotFound(format!(
                "unknown conflict_id: {conflict_id}"
            )));
        };

        let mut created_fork_session_id = None;
        if action == "promote_fork" {
            let fork_title = format!("Conflict Fork ({source_harness} / {conflict_id})");
            let new_sid = if self.session_head_sequence(&session_id)? > 0 {
                let rep = self.fork_session(&session_id, None, Some(&fork_title), now_ms)?;
                rep.new_session_id
            } else {
                let seed = format!("c-fork:{conflict_id}:{now_ms}");
                format!("cfork-{}", &sha256_hex(seed.as_bytes())[..14])
            };

            let payload_map: BTreeMap<String, Value> =
                serde_json::from_str(&raw_payload_json).unwrap_or_default();
            let preview_raw = payload_map
                .get("divergent_delta_preview")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| raw_payload_json.clone());
            let (safe_preview, _) = redact_text(&preview_raw);

            let mut msg_payload = BTreeMap::new();
            msg_payload.insert("role".into(), Value::String("user".into()));
            msg_payload.insert(
                "text".into(),
                Value::String(format!(
                    "[Promoted quarantined delta from {source_harness} ({reason})]\n{safe_preview}"
                )),
            );
            msg_payload.insert("source_harness".into(), Value::String(source_harness));
            msg_payload.insert(
                "promoted_from_conflict_id".into(),
                Value::String(conflict_id.to_string()),
            );

            self.append_next(EventDraft {
                event_id: format!("c-promote-{conflict_id}"),
                session_id: new_sid.clone(),
                actor_id: "nexus:conflict-promote".into(),
                fencing_token: "1".into(),
                event_type: "message.appended".into(),
                recorded_at: epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc()),
                payload: msg_payload,
            })?;
            created_fork_session_id = Some(new_sid);
        }

        self.conn.execute(
            "DELETE FROM quarantined_conflicts WHERE conflict_id = ?1",
            [conflict_id],
        )?;
        let remaining: i64 =
            self.conn
                .query_row("SELECT COUNT(*) FROM quarantined_conflicts", [], |r| {
                    r.get(0)
                })?;

        Ok(ConflictResolutionReport {
            conflict_id: conflict_id.into(),
            session_id,
            action: action.into(),
            created_fork_session_id,
            remaining_conflicts: remaining.max(0) as usize,
        })
    }
}
