//! Extended Tier-1 Live Session Adapters (Bidirectional Incremental Ingest + Echo-Guarded Projection):
//! - `antigravity`: `brain/<conv-id>/.system_generated/logs/transcript.jsonl` + `metadata.json` + RO `conversation_summaries.db`
//! - `pi`: Native v3 tree-DAG JSONL (`type: "session"` header + branch-preserving `id`/`parentId` nodes!)
//! - `gemini-cli`: `tmp/<slug>/chats/session-*.json` + `.project_root` + lossless `projects.json` merge
//! - `opencode`: Both combined `{info, messages}` JSON AND real split `storage/{session,message,part}` layout
//! - `workbuddy`: `projects/<encoded-cwd>/<id>.jsonl` (`<user_query>` unwrapping) + `workbuddy.db` WAL upsert
//! - `t3code`: `statev2.sqlite` (`orchestration_v2_projection_*`, `projection_projects`, `tags`, `lineage`, active-run safety check)
//! - `claude-desktop-3p-{chat,cowork,code}`: Strictly separated 3 lanes (PII-sanitized sidecars + dual-key Code join verification)

use crate::adapters::{
    atomic_write_private, canonicalize_workspace_cwd, coalesce_turns_from_events,
    extract_content_text, normalize_rfc3339_or_now, parse_claude_code_lines,
    read_tail_chunk_from_offset, sha256_hex, streaming_file_sha256, IngestReport, ProjectionReport,
    MAX_INGEST_DELTA_BYTES,
};
use crate::coordinator::ProcessLivenessProbe;
use crate::store::{EventDraft, EventStore, StoreError};
use crate::time_util::{epoch_ms_to_rfc3339, now_rfc3339_utc, rfc3339_to_epoch_ms};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::{json, Map, Value};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

pub const DEFAULT_3P_DEVICE_ID: &str = "ant-did-nexus-staged";
pub const DEFAULT_3P_ORG_ID: &str = "org-nexus-staged";
const SIDECAR_PII_KEYS: &[&str] = &[
    "accountName",
    "emailAddress",
    "userEmail",
    "authToken",
    "sessionKey",
    "cookie",
];

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionMetaRow {
    pub session_id: String,
    pub project_id: Option<String>,
    pub parent_session_id: Option<String>,
    pub root_session_id: String,
    pub relation_kind: Option<String>,
    pub title: String,
    pub workspace_cwd: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Desktop3pCodeJoinStatus {
    pub ok: bool,
    pub reason: Option<String>,
    pub cli_session_id: String,
    pub expected_project_key: String,
    pub transcript_path: String,
}

/// Encode a workspace path using Claude Code's `projects/<encoded-cwd>` rule (`re.sub(r"[^A-Za-z0-9]", "-", cwd)`).
pub fn claude_project_directory_name(cwd: &str) -> String {
    let trimmed = cwd.trim();
    if trimmed.is_empty() {
        return "-".into();
    }
    let mapped: String = trimmed
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    if mapped.is_empty() {
        "-".into()
    } else {
        mapped
    }
}

/// Encode a workspace path using WorkBuddy's `projects/<encoded-cwd>` rule (`re.sub(r"[^A-Za-z0-9._-]", "-", cwd).strip("-")`).
pub fn workbuddy_project_directory_name(cwd: &str) -> String {
    let mapped: String = cwd
        .trim()
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '_' | '-') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let stripped = mapped.trim_matches('-');
    if stripped.is_empty() {
        "workspace".into()
    } else {
        stripped.to_string()
    }
}

fn sanitize_path_segment(raw: &str, fallback: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if matches!(
                c,
                '/' | '\\' | '\0' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\r' | '\n' | '\t'
            ) {
                '_'
            } else {
                c
            }
        })
        .collect();
    let trimmed = cleaned.trim_matches(|c| c == '.' || c == ' ');
    if trimmed.is_empty() || trimmed == "." || trimmed == ".." || trimmed.contains("..") {
        fallback.to_string()
    } else {
        trimmed.chars().take(128).collect()
    }
}

fn decode_percent_uri_path(raw: &str) -> String {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            let h1 = (bytes[i + 1] as char).to_digit(16);
            let h2 = (bytes[i + 2] as char).to_digit(16);
            if let (Some(a), Some(b)) = (h1, h2) {
                out.push(((a << 4) | b) as u8);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn decode_antigravity_workspace_uri(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return None;
    }
    let candidates: Vec<String> = if trimmed.starts_with('[') {
        serde_json::from_str::<Vec<Value>>(trimmed)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|v| v.as_str().map(ToString::to_string))
            .collect()
    } else {
        vec![trimmed.to_string()]
    };
    for cand in candidates {
        if let Some(rest) = cand.strip_prefix("file://") {
            let mut decoded = decode_percent_uri_path(rest);
            let b = decoded.as_bytes();
            if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
                decoded.remove(0);
            }
            if !decoded.is_empty() && decoded != "/" && decoded != "\\" {
                return Some(decoded);
            }
        } else if cand.starts_with('/') && cand != "/" {
            return Some(cand);
        }
    }
    None
}

fn unwrap_tag_block<'a>(text: &'a str, open_tag: &str, close_tag: &str) -> Option<&'a str> {
    let start = text.find(open_tag)?;
    let body_start = start + open_tag.len();
    let end = text[body_start..].find(close_tag)?;
    Some(text[body_start..body_start + end].trim())
}

fn strip_system_reminder_blocks(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut rest = input;
    while let Some(start) = rest.find("<system-reminder") {
        out.push_str(&rest[..start]);
        if let Some(end_rel) = rest[start..].find("</system-reminder>") {
            let after = start + end_rel + "</system-reminder>".len();
            rest = rest[after..].trim_start();
        } else {
            rest = "";
            break;
        }
    }
    out.push_str(rest);
    out.trim().to_string()
}

fn clean_workbuddy_user_text(text: &str) -> (String, bool) {
    if text.contains("<cb_summary>") && !text.contains("<user_query>") {
        return (text.trim().to_string(), true);
    }
    if let Some(inner) = unwrap_tag_block(text, "<user_query>", "</user_query>") {
        return (inner.to_string(), false);
    }
    (strip_system_reminder_blocks(text), false)
}

fn sanitize_sidecar_map(obj: &Map<String, Value>) -> Map<String, Value> {
    let mut clean = Map::new();
    for (k, v) in obj {
        if !SIDECAR_PII_KEYS.contains(&k.as_str()) {
            clean.insert(k.clone(), v.clone());
        }
    }
    clean
}

fn epoch_or_iso_to_rfc3339(val: Option<&Value>, fallback_ms: i64) -> String {
    match val {
        Some(Value::String(s)) => normalize_rfc3339_or_now(Some(s), fallback_ms),
        Some(Value::Number(n)) => {
            if let Some(raw) = n.as_i64() {
                // Distinguish seconds vs milliseconds
                let ms = if raw > 0 && raw < 10_000_000_000 {
                    raw * 1_000
                } else {
                    raw
                };
                epoch_ms_to_rfc3339(ms).unwrap_or_else(|_| now_rfc3339_utc())
            } else {
                epoch_ms_to_rfc3339(fallback_ms).unwrap_or_else(|_| now_rfc3339_utc())
            }
        }
        _ => epoch_ms_to_rfc3339(fallback_ms).unwrap_or_else(|_| now_rfc3339_utc()),
    }
}

// ── Antigravity JSONL + Sidecar + Read-Only `conversation_summaries.db` ──────

pub(crate) fn resolve_antigravity_paths(path: &Path) -> (PathBuf, PathBuf) {
    if path.is_dir() {
        let sys_log = path
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        if sys_log.is_file() || !path.join("transcript.jsonl").is_file() {
            return (path.to_path_buf(), sys_log);
        }
        return (path.to_path_buf(), path.join("transcript.jsonl"));
    }
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    if file_name == "transcript.jsonl" || file_name == "transcript_full.jsonl" {
        if let Some(logs_dir) = path.parent() {
            if logs_dir.file_name().and_then(|n| n.to_str()) == Some("logs") {
                if let Some(sys_dir) = logs_dir.parent() {
                    if let Some(conv_dir) = sys_dir.parent() {
                        return (conv_dir.to_path_buf(), path.to_path_buf());
                    }
                }
            }
            return (logs_dir.to_path_buf(), path.to_path_buf());
        }
    }
    // Treated as target conv_dir when extension is not `.jsonl`
    if path.extension().and_then(|e| e.to_str()) != Some("jsonl") {
        let sys_log = path
            .join(".system_generated")
            .join("logs")
            .join("transcript.jsonl");
        return (path.to_path_buf(), sys_log);
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    (parent.to_path_buf(), path.to_path_buf())
}

fn enrich_antigravity_meta_payload(
    conv_dir: &Path,
    conv_id: &str,
    p: &mut BTreeMap<String, Value>,
) {
    // 1. Read-only `conversation_summaries.db` if `conv_dir` sits under `brain/`
    if let Some(brain_dir) = conv_dir.parent() {
        if brain_dir.file_name().and_then(|n| n.to_str()) == Some("brain") {
            if let Some(ag_root) = brain_dir.parent() {
                let db_path = ag_root.join("conversation_summaries.db");
                if db_path.is_file() {
                    if let Ok(ro) = Connection::open_with_flags(
                        &db_path,
                        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                    ) {
                        type AgRow = (
                            Option<String>,
                            Option<String>,
                            Option<String>,
                            Option<String>,
                            Option<String>,
                        );
                        if let Ok(Some((title, ws_uris, proj_id, parent_id, group_id))) = ro
                            .query_row::<AgRow, _, _>(
                                "SELECT title, workspace_uris, project_id, parent_conversation_id, group_id
                                 FROM conversation_summaries WHERE conversation_id = ?1",
                                [conv_id],
                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                            )
                            .optional()
                        {
                            if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
                                p.insert("title".into(), Value::String(t));
                            }
                            if let Some(uris) = ws_uris {
                                if let Some(ws) = decode_antigravity_workspace_uri(&uris) {
                                    let resolved_ws =
                                        crate::adapters::resolve_git_worktree_main_root(&ws);
                                    p.insert(
                                        "cwd".into(),
                                        Value::String(if resolved_ws.is_empty() {
                                            ws
                                        } else {
                                            resolved_ws
                                        }),
                                    );
                                }
                            }
                            if let Some(pid) = proj_id
                                .filter(|s| !s.trim().is_empty() && s != "outside-of-project")
                            {
                                p.insert("project_id".into(), Value::String(pid));
                            }
                            if let Some(psid) = parent_id.filter(|s| !s.trim().is_empty()) {
                                p.insert("parent_session_id".into(), Value::String(psid));
                                p.insert("relation_kind".into(), Value::String("subagent".into()));
                            }
                            if let Some(gid) = group_id.filter(|s| !s.trim().is_empty()) {
                                p.insert("section_id".into(), Value::String(gid));
                            }
                        }
                    }
                }
            }
        }
    }

    // 2. Sidecar `metadata.json` / `conversation_meta.json` overrides
    for meta_name in ["metadata.json", "conversation_meta.json"] {
        let mp = conv_dir.join(meta_name);
        if mp.is_file() {
            if let Ok(raw) = fs::read_to_string(&mp) {
                if let Ok(Value::Object(sidecar)) = serde_json::from_str::<Value>(&raw) {
                    if let Some(t) = sidecar
                        .get("title")
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        p.insert("title".into(), Value::String(t.to_string()));
                    }
                    if let Some(ws) = sidecar
                        .get("workspace")
                        .or_else(|| sidecar.get("cwd"))
                        .and_then(Value::as_str)
                        .filter(|s| !s.trim().is_empty())
                    {
                        p.insert("cwd".into(), Value::String(ws.to_string()));
                    }
                    for key in [
                        "project_id",
                        "section_id",
                        "section_name",
                        "parent_session_id",
                    ] {
                        if let Some(val) = sidecar
                            .get(key)
                            .and_then(Value::as_str)
                            .filter(|s| !s.trim().is_empty())
                        {
                            p.insert(key.into(), Value::String(val.to_string()));
                        }
                    }
                    break;
                }
            }
        }
    }
}

pub(crate) fn parse_antigravity_lines(
    session_id: &str,
    conv_dir: &Path,
    conv_id: &str,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
) -> Result<Vec<EventDraft>, StoreError> {
    let text = String::from_utf8_lossy(bytes);
    let mut drafts = Vec::new();
    if base_offset == 0 {
        let mut meta_p = BTreeMap::new();
        meta_p.insert("source_harness".into(), Value::String("antigravity".into()));
        enrich_antigravity_meta_payload(conv_dir, conv_id, &mut meta_p);
        if meta_p.len() > 1 {
            drafts.push(EventDraft {
                event_id: format!("ag-{session_id}-meta"),
                session_id: session_id.into(),
                actor_id: "ingest:antigravity".into(),
                fencing_token: "1".into(),
                event_type: "session.created".into(),
                recorded_at: epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc()),
                payload: meta_p,
            });
        }
    }

    let mut cursor = base_offset;
    for raw_line in text.split_inclusive('\n') {
        let line_offset = cursor;
        cursor += raw_line.len();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: Value = serde_json::from_str(trimmed).map_err(|e| {
            StoreError::State(format!(
                "invalid Antigravity JSONL at byte {line_offset}: {e}"
            ))
        })?;
        let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = normalize_rfc3339_or_now(rec.get("created_at").and_then(Value::as_str), now_ms);
        let step_tag = rec
            .get("step_index")
            .and_then(Value::as_i64)
            .map(|n| n.to_string())
            .unwrap_or_else(|| format!("off-{line_offset}"));

        match rtype {
            "USER_INPUT" => {
                let raw_content = rec.get("content").and_then(Value::as_str).unwrap_or("");
                let outer = unwrap_tag_block(raw_content, "<USER_REQUEST>", "</USER_REQUEST>")
                    .unwrap_or_else(|| raw_content.trim());
                // T3-embedded Antigravity wraps `<t3_code_instructions>...</t3_code_instructions>`
                // alongside `<user_request>...</user_request>` inside `<USER_REQUEST>`.
                let clean = unwrap_tag_block(outer, "<user_request>", "</user_request>")
                    .unwrap_or(outer)
                    .trim();
                if clean.is_empty() {
                    continue;
                }
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String("user".into()));
                p.insert("text".into(), Value::String(clean.to_string()));
                p.insert("source_harness".into(), Value::String("antigravity".into()));
                p.insert("raw_jsonl_line".into(), Value::String(trimmed.to_string()));
                drafts.push(EventDraft {
                    event_id: format!("ag-{session_id}-u-{step_tag}-{line_offset}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:antigravity".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: ts,
                    payload: p,
                });
            }
            "PLANNER_RESPONSE" => {
                let body = rec
                    .get("content")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .trim();
                if !body.is_empty() {
                    let mut p = BTreeMap::new();
                    p.insert("role".into(), Value::String("assistant".into()));
                    p.insert("text".into(), Value::String(body.to_string()));
                    p.insert("source_harness".into(), Value::String("antigravity".into()));
                    p.insert("raw_jsonl_line".into(), Value::String(trimmed.to_string()));
                    drafts.push(EventDraft {
                        event_id: format!("ag-{session_id}-a-{step_tag}-{line_offset}"),
                        session_id: session_id.into(),
                        actor_id: "ingest:antigravity".into(),
                        fencing_token: "1".into(),
                        event_type: "message.appended".into(),
                        recorded_at: ts.clone(),
                        payload: p,
                    });
                }
                if let Some(Value::Array(tcs)) = rec.get("tool_calls") {
                    for (t_i, tc) in tcs.iter().enumerate() {
                        let tname = tc.get("name").and_then(Value::as_str).unwrap_or("tool");
                        let cid = tc
                            .get("id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("ag-tc-{step_tag}-{t_i}"));
                        let args_str = tc
                            .get("args")
                            .or_else(|| tc.get("arguments"))
                            .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".into()))
                            .unwrap_or_else(|| "{}".into());
                        let mut p = BTreeMap::new();
                        p.insert("role".into(), Value::String("tool_call".into()));
                        p.insert("call_id".into(), Value::String(cid.clone()));
                        p.insert("tool_name".into(), Value::String(tname.to_string()));
                        p.insert("arguments_json".into(), Value::String(args_str));
                        p.insert("text".into(), Value::String(format!("tool:{tname}")));
                        p.insert("source_harness".into(), Value::String("antigravity".into()));
                        drafts.push(EventDraft {
                            event_id: format!("ag-{session_id}-tc-{step_tag}-{t_i}-{line_offset}"),
                            session_id: session_id.into(),
                            actor_id: "ingest:antigravity".into(),
                            fencing_token: "1".into(),
                            event_type: "message.appended".into(),
                            recorded_at: ts.clone(),
                            payload: p,
                        });
                    }
                }
            }
            "GENERIC" => {
                if let Some(tool_name) = rec.get("tool").and_then(Value::as_str) {
                    let out_str = rec.get("content").and_then(Value::as_str).unwrap_or("");
                    let cid = rec
                        .get("call_id")
                        .or_else(|| rec.get("tool_call_id"))
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    let mut p = BTreeMap::new();
                    p.insert("role".into(), Value::String("tool_result".into()));
                    p.insert("call_id".into(), Value::String(cid.to_string()));
                    p.insert("tool_name".into(), Value::String(tool_name.to_string()));
                    p.insert("text".into(), Value::String(out_str.to_string()));
                    p.insert("source_harness".into(), Value::String("antigravity".into()));
                    drafts.push(EventDraft {
                        event_id: format!("ag-{session_id}-tr-{step_tag}-{line_offset}"),
                        session_id: session_id.into(),
                        actor_id: "ingest:antigravity".into(),
                        fencing_token: "1".into(),
                        event_type: "message.appended".into(),
                        recorded_at: ts,
                        payload: p,
                    });
                }
            }
            _ => {}
        }
    }
    Ok(drafts)
}

// ── Pi Native v3 Tree-DAG JSONL ──────────────────────────────────────────────

pub(crate) fn parse_pi_lines(
    session_id: &str,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
) -> Result<Vec<EventDraft>, StoreError> {
    let text = String::from_utf8_lossy(bytes);
    let mut drafts = Vec::new();
    let mut cursor = base_offset;
    for raw_line in text.split_inclusive('\n') {
        let line_offset = cursor;
        cursor += raw_line.len();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: Value = serde_json::from_str(trimmed).map_err(|e| {
            StoreError::State(format!("invalid Pi JSONL at byte {line_offset}: {e}"))
        })?;
        let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = normalize_rfc3339_or_now(rec.get("timestamp").and_then(Value::as_str), now_ms);

        if rtype == "session" {
            let mut p = BTreeMap::new();
            p.insert("source_harness".into(), Value::String("pi".into()));
            if let Some(cwd) = rec.get("cwd").and_then(Value::as_str) {
                p.insert("cwd".into(), Value::String(cwd.to_string()));
            }
            if let Some(title) = rec
                .get("name")
                .or_else(|| rec.get("title"))
                .and_then(Value::as_str)
            {
                p.insert("title".into(), Value::String(title.to_string()));
            }
            if let Some(ps) = rec.get("parentSession").and_then(Value::as_str) {
                if !ps.trim().is_empty() {
                    p.insert("parent_session_id".into(), Value::String(ps.to_string()));
                }
            }
            p.insert("raw_jsonl_line".into(), Value::String(trimmed.to_string()));
            drafts.push(EventDraft {
                event_id: format!("pi-{session_id}-hdr-{line_offset}"),
                session_id: session_id.into(),
                actor_id: "ingest:pi".into(),
                fencing_token: "1".into(),
                event_type: "session.created".into(),
                recorded_at: ts,
                payload: p,
            });
            continue;
        }

        if !matches!(rtype, "message" | "compaction" | "branch_summary") {
            continue;
        }
        let nid = rec
            .get("id")
            .and_then(Value::as_str)
            .map(ToString::to_string)
            .unwrap_or_else(|| format!("pi-{line_offset}"));
        let parent_nid = rec
            .get("parentId")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let (role, extracted, pi_entry_kind) = if rtype == "message" {
            let msg = rec.get("message").unwrap_or(&Value::Null);
            let r = msg.get("role").and_then(Value::as_str).unwrap_or("user");
            let t = extract_content_text(msg.get("content").unwrap_or(&Value::Null));
            (r.to_string(), t, "message")
        } else {
            let summary = rec
                .get("summary")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string();
            ("system".into(), summary, rtype)
        };
        if extracted.trim().is_empty() {
            continue;
        }

        let mut p = BTreeMap::new();
        p.insert("role".into(), Value::String(role));
        p.insert("text".into(), Value::String(extracted));
        p.insert("node_id".into(), Value::String(nid.clone()));
        if let Some(pid) = parent_nid {
            p.insert("parent_node_id".into(), Value::String(pid));
        }
        p.insert(
            "pi_entry_type".into(),
            Value::String(pi_entry_kind.to_string()),
        );
        p.insert("source_harness".into(), Value::String("pi".into()));
        p.insert("raw_jsonl_line".into(), Value::String(trimmed.to_string()));
        drafts.push(EventDraft {
            event_id: format!("pi-{session_id}-{nid}"),
            session_id: session_id.into(),
            actor_id: "ingest:pi".into(),
            fencing_token: "1".into(),
            event_type: "message.appended".into(),
            recorded_at: ts,
            payload: p,
        });
    }
    Ok(drafts)
}

// ── WorkBuddy JSONL + Read-Only / Batch `workbuddy.db` ───────────────────────

fn enrich_from_workbuddy_db(
    transcript_path: &Path,
    native_sid: &str,
    p: &mut BTreeMap<String, Value>,
) {
    let mut cur = transcript_path.parent();
    for _ in 0..4 {
        let Some(dir) = cur else { break };
        let candidate = dir.join("workbuddy.db");
        if candidate.is_file() {
            if let Ok(ro) = Connection::open_with_flags(
                &candidate,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                type WbRow = (
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                    Option<String>,
                );
                if let Ok(Some((title, cwd, proj_id, group_id, group_title))) = ro
                    .query_row::<WbRow, _, _>(
                        "SELECT COALESCE(custom_title, title), cwd, COALESCE(project_id, space_id), group_id, group_title
                         FROM sessions WHERE id = ?1 AND deleted_at IS NULL",
                        [native_sid],
                        |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
                    )
                    .optional()
                {
                    if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
                        p.entry("title".into()).or_insert_with(|| Value::String(t));
                    }
                    if let Some(c) = cwd.filter(|s| !s.trim().is_empty()) {
                        p.entry("cwd".into()).or_insert_with(|| Value::String(c));
                    }
                    if let Some(pid) = proj_id.filter(|s| !s.trim().is_empty()) {
                        p.entry("project_id".into())
                            .or_insert_with(|| Value::String(pid));
                    }
                    if let Some(gid) = group_id.filter(|s| !s.trim().is_empty()) {
                        p.entry("section_id".into())
                            .or_insert_with(|| Value::String(gid));
                    }
                    if let Some(gt) = group_title.filter(|s| !s.trim().is_empty()) {
                        p.entry("section_name".into())
                            .or_insert_with(|| Value::String(gt));
                    }
                }
            }
            break;
        }
        cur = dir.parent();
    }
}

pub(crate) fn parse_workbuddy_lines(
    session_id: &str,
    transcript_path: &Path,
    native_sid: &str,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
) -> Result<Vec<EventDraft>, StoreError> {
    let text = String::from_utf8_lossy(bytes);
    let mut drafts = Vec::new();
    let mut cursor = base_offset;

    if base_offset == 0 {
        let mut db_p = BTreeMap::new();
        db_p.insert("source_harness".into(), Value::String("workbuddy".into()));
        enrich_from_workbuddy_db(transcript_path, native_sid, &mut db_p);
        if db_p.len() > 1 {
            drafts.push(EventDraft {
                event_id: format!("wb-{session_id}-dbmeta"),
                session_id: session_id.into(),
                actor_id: "ingest:workbuddy".into(),
                fencing_token: "1".into(),
                event_type: "session.created".into(),
                recorded_at: epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc()),
                payload: db_p,
            });
        }
    }

    for raw_line in text.split_inclusive('\n') {
        let line_offset = cursor;
        cursor += raw_line.len();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let rec: Value = serde_json::from_str(trimmed).map_err(|e| {
            StoreError::State(format!(
                "invalid WorkBuddy JSONL at byte {line_offset}: {e}"
            ))
        })?;
        let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = epoch_or_iso_to_rfc3339(
            rec.get("timestamp").or_else(|| rec.get("created_at")),
            now_ms,
        );

        match rtype {
            "workbuddy_session_meta" | "session-meta" | "ai-title" => {
                let mut p = BTreeMap::new();
                p.insert("source_harness".into(), Value::String("workbuddy".into()));
                if let Some(t) = rec
                    .get("custom_title")
                    .or_else(|| rec.get("title"))
                    .or_else(|| rec.get("aiTitle"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    p.insert("title".into(), Value::String(t.to_string()));
                }
                if let Some(cwd) = rec
                    .get("cwd")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    p.insert("cwd".into(), Value::String(cwd.to_string()));
                }
                if let Some(pid) = rec
                    .get("project_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    p.insert("project_id".into(), Value::String(pid.to_string()));
                }
                if let Some(gid) = rec
                    .get("group_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    p.insert("section_id".into(), Value::String(gid.to_string()));
                }
                if let Some(gt) = rec
                    .get("group_title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    p.insert("section_name".into(), Value::String(gt.to_string()));
                }
                if let Some(ps) = rec
                    .get("parent_session_id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    p.insert("parent_session_id".into(), Value::String(ps.to_string()));
                }
                if p.len() > 1 {
                    let ev_type = if rtype == "ai-title" {
                        "turn.completed"
                    } else {
                        "session.created"
                    };
                    drafts.push(EventDraft {
                        event_id: format!("wb-{session_id}-meta-{line_offset}"),
                        session_id: session_id.into(),
                        actor_id: "ingest:workbuddy".into(),
                        fencing_token: "1".into(),
                        event_type: ev_type.into(),
                        recorded_at: ts,
                        payload: p,
                    });
                }
            }
            "function_call" => {
                let cname = rec.get("name").and_then(Value::as_str).unwrap_or("tool");
                let cid = rec
                    .get("callId")
                    .or_else(|| rec.get("id"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("wb-tc-{line_offset}"));
                let args = rec
                    .get("arguments")
                    .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".into()))
                    .unwrap_or_else(|| "{}".into());
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String("tool_call".into()));
                p.insert("call_id".into(), Value::String(cid.clone()));
                p.insert("tool_name".into(), Value::String(cname.to_string()));
                p.insert("arguments_json".into(), Value::String(args));
                p.insert("text".into(), Value::String(format!("tool:{cname}")));
                p.insert("source_harness".into(), Value::String("workbuddy".into()));
                drafts.push(EventDraft {
                    event_id: format!("wb-{session_id}-tc-{cid}-{line_offset}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:workbuddy".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: ts,
                    payload: p,
                });
            }
            "function_call_output" => {
                let cid = rec
                    .get("callId")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_string();
                let out_str = extract_content_text(
                    rec.get("output")
                        .or_else(|| rec.get("content"))
                        .unwrap_or(&Value::Null),
                );
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String("tool_result".into()));
                p.insert("call_id".into(), Value::String(cid.clone()));
                p.insert("text".into(), Value::String(out_str));
                p.insert("source_harness".into(), Value::String("workbuddy".into()));
                drafts.push(EventDraft {
                    event_id: format!("wb-{session_id}-tr-{line_offset}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:workbuddy".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: ts,
                    payload: p,
                });
            }
            _ => {
                let raw_role = rec.get("role").and_then(Value::as_str).unwrap_or(rtype);
                if !matches!(
                    raw_role,
                    "user" | "assistant" | "system" | "tool_call" | "tool_result"
                ) {
                    continue;
                }
                let raw_txt = extract_content_text(
                    rec.get("content")
                        .or_else(|| rec.get("text"))
                        .unwrap_or(&Value::Null),
                );
                let (mut role, cleaned) = if raw_role == "user" {
                    let (c, is_compaction) = clean_workbuddy_user_text(&raw_txt);
                    if is_compaction {
                        ("system".to_string(), c)
                    } else {
                        ("user".to_string(), c)
                    }
                } else {
                    (raw_role.to_string(), raw_txt.trim().to_string())
                };
                if cleaned.is_empty() {
                    continue;
                }
                if role != "user"
                    && role != "assistant"
                    && role != "system"
                    && role != "tool_call"
                    && role != "tool_result"
                {
                    role = "user".into();
                }
                let mid = rec
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("off-{line_offset}"));
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String(role));
                p.insert("text".into(), Value::String(cleaned));
                p.insert("source_harness".into(), Value::String("workbuddy".into()));
                if let Some(cwd) = rec.get("cwd").and_then(Value::as_str) {
                    p.insert("cwd".into(), Value::String(cwd.to_string()));
                }
                p.insert("raw_jsonl_line".into(), Value::String(trimmed.to_string()));
                drafts.push(EventDraft {
                    event_id: format!("wb-{session_id}-m-{mid}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:workbuddy".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: ts,
                    payload: p,
                });
            }
        }
    }
    Ok(drafts)
}

#[allow(clippy::too_many_arguments)]
fn upsert_workbuddy_sqlite_row(
    db_path: &Path,
    native_sid: &str,
    cwd: &str,
    title: &str,
    project_id: Option<&str>,
    group_id: Option<&str>,
    group_title: Option<&str>,
    now_ms: i64,
) -> Result<(), StoreError> {
    // NEVER fabricate a guessed 21-column `workbuddy.db` when WorkBuddy hasn't initialized its
    // authentic 42-column Electron SQLite database yet; JSONL projection remains valid on its own.
    if !db_path.is_file() {
        return Ok(());
    }
    let conn = Connection::open_with_flags(
        db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(1_000))?;

    let mut cols = std::collections::HashSet::new();
    {
        let mut stmt = conn.prepare("PRAGMA table_info(sessions)")?;
        let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
        for col in rows {
            cols.insert(col?);
        }
    }
    for req in ["id", "cwd", "title", "created_at", "updated_at"] {
        if !cols.contains(req) {
            return Err(StoreError::State(format!(
                "workbuddy.db sessions table missing required column `{req}`: {}",
                db_path.display()
            )));
        }
    }

    // Preserve the authentic logged-in WorkBuddy user_id when inserting new rows into an existing DB.
    let existing_user_id: String = if cols.contains("user_id") {
        conn.query_row(
            "SELECT user_id FROM sessions WHERE COALESCE(user_id, '') != '' LIMIT 1",
            [],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .unwrap_or_else(|| "local-user".to_string())
    } else {
        "local-user".to_string()
    };

    // Respect soft-deleted rows: never resurrect a row the user explicitly soft-deleted!
    if cols.contains("deleted_at") {
        let is_deleted: bool = conn
            .query_row(
                "SELECT 1 FROM sessions WHERE id = ?1 AND deleted_at IS NOT NULL",
                [native_sid],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if is_deleted {
            return Ok(());
        }
    }

    conn.execute(
        "INSERT INTO sessions (
            id, cwd, user_id, title, custom_title, status, created_at, updated_at, last_activity_at,
            deleted_at, is_playground, source_mode, mode, model, permission_mode, project_id,
            transport, group_id, group_title, unread
         ) VALUES (?1, ?2, ?8, ?3, ?3, 'completed', ?4, ?4, ?4, NULL, 0, 'craft', 'craft', 'auto', 'fullAccess', ?5, 'local', ?6, ?7, 0)
         ON CONFLICT(id) DO UPDATE SET
            cwd = excluded.cwd,
            title = excluded.title,
            custom_title = COALESCE(NULLIF(sessions.custom_title, ''), excluded.custom_title),
            updated_at = MAX(sessions.updated_at, excluded.updated_at),
            last_activity_at = MAX(COALESCE(sessions.last_activity_at, 0), excluded.last_activity_at),
            project_id = COALESCE(excluded.project_id, sessions.project_id),
            group_id = COALESCE(excluded.group_id, sessions.group_id),
            group_title = COALESCE(excluded.group_title, sessions.group_title)",
        params![
            native_sid,
            cwd,
            title,
            now_ms,
            project_id,
            group_id,
            group_title,
            existing_user_id
        ],
    )?;
    let has_workspaces: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='workspaces'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if has_workspaces && !cwd.trim().is_empty() {
        conn.execute(
            "INSERT OR REPLACE INTO workspaces (path, last_opened_at) VALUES (?1, ?2)",
            params![cwd, now_ms],
        )?;
    }
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    Ok(())
}

// ── Claude Desktop 3P (`chat` / `cowork` / `code` — strictly separated!) ─────

pub(crate) fn resolve_3p_local_agent_paths(path: &Path) -> (PathBuf, PathBuf) {
    if path.extension().and_then(|e| e.to_str()) == Some("json") {
        let sidecar = path.to_path_buf();
        let sdir = path.with_extension("");
        return (sdir.join("audit.jsonl"), sidecar);
    }
    if path.file_name().and_then(|n| n.to_str()) == Some("audit.jsonl") {
        let sdir = path
            .parent()
            .unwrap_or_else(|| Path::new("."))
            .to_path_buf();
        let sidecar = sdir.with_extension("json");
        return (path.to_path_buf(), sidecar);
    }
    // `local_<uuid>` directory
    (path.join("audit.jsonl"), path.with_extension("json"))
}

fn detect_3p_local_agent_lane(sidecar: &Map<String, Value>, session_dir: &Path) -> &'static str {
    let explicit = sidecar
        .get("sessionMode")
        .or_else(|| sidecar.get("mode"))
        .or_else(|| sidecar.get("surface"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if explicit == "chat" {
        return "claude-desktop-3p-chat";
    }
    if explicit == "cowork" {
        return "claude-desktop-3p-cowork";
    }
    let has_folders = sidecar
        .get("userSelectedFolders")
        .and_then(Value::as_array)
        .map(|a| !a.is_empty())
        .unwrap_or(false);
    if sidecar.contains_key("processName")
        || sidecar.contains_key("vmProcessName")
        || has_folders
        || session_dir.join(".claude").join("todos").is_dir()
    {
        return "claude-desktop-3p-cowork";
    }
    "claude-desktop-3p-chat"
}

pub(crate) fn parse_3p_local_agent_lines(
    session_id: &str,
    expected_lane: &str,
    audit_path: &Path,
    sidecar_path: &Path,
    bytes: &[u8],
    base_offset: usize,
    now_ms: i64,
) -> Result<Vec<EventDraft>, StoreError> {
    let session_dir = audit_path.parent().unwrap_or_else(|| Path::new("."));
    let mut sidecar_clean = Map::new();
    if sidecar_path.is_file() {
        if let Ok(raw) = fs::read_to_string(sidecar_path) {
            if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&raw) {
                sidecar_clean = sanitize_sidecar_map(&map);
                let detected_lane = detect_3p_local_agent_lane(&sidecar_clean, session_dir);
                if detected_lane != expected_lane {
                    return Err(StoreError::Conflict(format!(
                        "Claude Desktop 3P lane separation violation: sidecar has lane '{detected_lane}', refusing to ingest as '{expected_lane}'"
                    )));
                }
            }
        }
    }

    let mut drafts = Vec::new();
    if base_offset == 0 && !sidecar_clean.is_empty() {
        let mut mp = BTreeMap::new();
        mp.insert("source_harness".into(), Value::String(expected_lane.into()));
        mp.insert("desktop_lane".into(), Value::String(expected_lane.into()));
        if let Some(t) = sidecar_clean
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            mp.insert("title".into(), Value::String(t.to_string()));
        }
        let ws = sidecar_clean
            .get("userSelectedFolders")
            .and_then(Value::as_array)
            .and_then(|arr| arr.first())
            .and_then(Value::as_str)
            .or_else(|| sidecar_clean.get("cwd").and_then(Value::as_str));
        if let Some(c) = ws.filter(|s| !s.trim().is_empty()) {
            mp.insert("cwd".into(), Value::String(c.to_string()));
        }
        drafts.push(EventDraft {
            event_id: format!("c3p-{expected_lane}-{session_id}-sidecar"),
            session_id: session_id.into(),
            actor_id: format!("ingest:{expected_lane}"),
            fencing_token: "1".into(),
            event_type: "session.created".into(),
            recorded_at: epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc()),
            payload: mp,
        });
    }

    let text = String::from_utf8_lossy(bytes);
    let mut cursor = base_offset;
    for raw_line in text.split_inclusive('\n') {
        let line_offset = cursor;
        cursor += raw_line.len();
        let trimmed = raw_line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let entry: Value = serde_json::from_str(trimmed).map_err(|e| {
            StoreError::State(format!(
                "invalid Claude 3P audit.jsonl at byte {line_offset}: {e}"
            ))
        })?;
        let etype = entry.get("type").and_then(Value::as_str).unwrap_or("");
        let ts = normalize_rfc3339_or_now(
            entry
                .get("_audit_timestamp")
                .or_else(|| entry.get("timestamp"))
                .and_then(Value::as_str),
            now_ms,
        );
        if matches!(etype, "user" | "assistant" | "system") {
            let msg = entry.get("message").unwrap_or(&Value::Null);
            let role = msg.get("role").and_then(Value::as_str).unwrap_or(etype);
            let extracted = extract_content_text(msg.get("content").unwrap_or(&Value::Null));
            if extracted.trim().is_empty() {
                continue;
            }
            let uid = entry
                .get("uuid")
                .and_then(Value::as_str)
                .map(ToString::to_string)
                .unwrap_or_else(|| format!("audit-{line_offset}"));
            let mut p = BTreeMap::new();
            p.insert("role".into(), Value::String(role.to_string()));
            p.insert("text".into(), Value::String(extracted));
            p.insert("source_harness".into(), Value::String(expected_lane.into()));
            p.insert("desktop_lane".into(), Value::String(expected_lane.into()));
            p.insert("raw_jsonl_line".into(), Value::String(trimmed.to_string()));
            drafts.push(EventDraft {
                event_id: format!("c3p-{expected_lane}-{session_id}-{uid}"),
                session_id: session_id.into(),
                actor_id: format!("ingest:{expected_lane}"),
                fencing_token: "1".into(),
                event_type: "message.appended".into(),
                recorded_at: ts,
                payload: p,
            });
        }
    }
    Ok(drafts)
}

pub fn verify_desktop_3p_code_join_rs(
    index_json_path: &Path,
    claude_projects_dir: &Path,
) -> Result<Desktop3pCodeJoinStatus, StoreError> {
    let raw = fs::read_to_string(index_json_path)?;
    let meta: Value = serde_json::from_str(&raw)
        .map_err(|e| StoreError::State(format!("invalid 3P code index JSON: {e}")))?;
    let raw_sid = meta
        .get("cliSessionId")
        .or_else(|| meta.get("sessionId"))
        .and_then(Value::as_str)
        .unwrap_or("");
    let cli_sid = raw_sid.strip_prefix("local_").unwrap_or(raw_sid);
    let cwd = meta
        .get("cwd")
        .or_else(|| meta.get("originCwd"))
        .or_else(|| meta.get("projectPath"))
        .and_then(Value::as_str)
        .unwrap_or("");
    if cli_sid.is_empty() || cwd.is_empty() {
        return Ok(Desktop3pCodeJoinStatus {
            ok: false,
            reason: Some("missing_cliSessionId_or_cwd".into()),
            cli_session_id: cli_sid.into(),
            expected_project_key: String::new(),
            transcript_path: String::new(),
        });
    }
    let expected_key = claude_project_directory_name(cwd);
    let expected_path = claude_projects_dir
        .join(&expected_key)
        .join(format!("{cli_sid}.jsonl"));
    if expected_path.is_file() {
        return Ok(Desktop3pCodeJoinStatus {
            ok: true,
            reason: None,
            cli_session_id: cli_sid.into(),
            expected_project_key: expected_key,
            transcript_path: expected_path.to_string_lossy().into_owned(),
        });
    }
    Ok(Desktop3pCodeJoinStatus {
        ok: false,
        reason: Some("transcript_missing_or_wrong_project_directory".into()),
        cli_session_id: cli_sid.into(),
        expected_project_key: expected_key,
        transcript_path: expected_path.to_string_lossy().into_owned(),
    })
}

fn infer_claude_projects_dir_from_3p_index(index_path: &Path) -> Option<PathBuf> {
    // Walk up looking for `Claude-3p` root, then check `_claude_projects_mirror/projects` or sibling `~/.claude/projects`
    let mut cur = index_path.parent();
    for _ in 0..6 {
        let dir = cur?;
        if dir
            .join("_claude_projects_mirror")
            .join("projects")
            .is_dir()
        {
            return Some(dir.join("_claude_projects_mirror").join("projects"));
        }
        if dir.join("projects").is_dir()
            && dir.file_name().and_then(|n| n.to_str()) == Some(".claude")
        {
            return Some(dir.join("projects"));
        }
        if matches!(
            dir.file_name().and_then(|n| n.to_str()),
            Some("Claude-3p") | Some("Claude")
        ) {
            let parent_name = dir
                .parent()
                .and_then(|p| p.file_name())
                .and_then(|n| n.to_str());
            // macOS `~/Library/Application Support/Claude(-3p)` or Windows `%USERPROFILE%/AppData/Roaming/Claude(-3p)` -> 3 levels up
            if matches!(parent_name, Some("Application Support") | Some("Roaming")) {
                if let Some(home) = dir
                    .parent()
                    .and_then(|p| p.parent())
                    .and_then(|p| p.parent())
                {
                    return Some(home.join(".claude").join("projects"));
                }
            }
            // Linux `~/.config/Claude(-3p)` -> 2 levels up
            if parent_name == Some(".config") {
                if let Some(home2) = dir.parent().and_then(|p| p.parent()) {
                    return Some(home2.join(".claude").join("projects"));
                }
            }
            // Fallback: return first existing `.claude/projects`, or derive from 3 levels up
            if let Some(home) = dir
                .parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.parent())
            {
                let cand = home.join(".claude").join("projects");
                if cand.is_dir() {
                    return Some(cand);
                }
            }
            if let Some(home2) = dir.parent().and_then(|p| p.parent()) {
                return Some(home2.join(".claude").join("projects"));
            }
        }
        cur = dir.parent();
    }
    None
}

// ── T3 Code Schema Helpers (`statev2.sqlite`) ────────────────────────────────

fn ensure_t3code_statev2_schema(conn: &Connection) -> Result<(), StoreError> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS projection_projects (
            project_id TEXT PRIMARY KEY,
            title TEXT NOT NULL,
            workspace_root TEXT NOT NULL,
            scripts_json TEXT NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            deleted_at TEXT,
            default_model_selection_json TEXT,
            default_thread_env_mode TEXT,
            favicon_path TEXT,
            auto_pull INTEGER NOT NULL DEFAULT 0,
            project_icon_json TEXT,
            pinned_at TEXT,
            archived_at TEXT,
            has_custom_title INTEGER NOT NULL DEFAULT 0,
            tracked_folders_json TEXT NOT NULL DEFAULT '[]'
        );
        CREATE TABLE IF NOT EXISTS orchestration_events (
            sequence INTEGER PRIMARY KEY AUTOINCREMENT,
            event_id TEXT NOT NULL UNIQUE,
            aggregate_kind TEXT NOT NULL,
            stream_id TEXT NOT NULL,
            stream_version INTEGER NOT NULL,
            event_type TEXT NOT NULL,
            occurred_at TEXT NOT NULL,
            command_id TEXT,
            causation_event_id TEXT,
            correlation_id TEXT,
            actor_kind TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            metadata_json TEXT NOT NULL,
            application_event_version INTEGER NOT NULL DEFAULT 2
        );
        CREATE TABLE IF NOT EXISTS orchestration_v2_projection_metadata (
            projection_name TEXT PRIMARY KEY,
            schema_version INTEGER NOT NULL,
            last_sequence INTEGER NOT NULL,
            updated_at TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT NOT NULL,
            title TEXT NOT NULL,
            default_provider TEXT NOT NULL,
            runtime_mode TEXT NOT NULL,
            interaction_mode TEXT NOT NULL,
            active_provider_thread_id TEXT,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            archived_at TEXT,
            deleted_at TEXT,
            payload_json TEXT NOT NULL,
            provider_instance_id TEXT,
            fork_run_ids_json TEXT
        );
        CREATE TABLE IF NOT EXISTS orchestration_v2_projection_runs (
            run_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            provider TEXT NOT NULL,
            provider_thread_id TEXT,
            status TEXT NOT NULL,
            requested_at TEXT NOT NULL,
            completed_at TEXT,
            payload_json TEXT NOT NULL,
            provider_instance_id TEXT
        );
        CREATE TABLE IF NOT EXISTS orchestration_v2_projection_nodes (
            node_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            parent_node_id TEXT,
            root_node_id TEXT NOT NULL,
            kind TEXT NOT NULL,
            status TEXT NOT NULL,
            provider_thread_id TEXT,
            provider_turn_id TEXT,
            runtime_request_id TEXT,
            checkpoint_scope_id TEXT,
            started_at TEXT,
            completed_at TEXT,
            payload_json TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS orchestration_v2_projection_messages (
            message_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            node_id TEXT,
            role TEXT NOT NULL,
            streaming INTEGER NOT NULL,
            created_at TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            search_text TEXT
        );
        CREATE TABLE IF NOT EXISTS orchestration_v2_projection_turn_items (
            turn_item_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            run_id TEXT,
            node_id TEXT,
            provider_thread_id TEXT,
            provider_turn_id TEXT,
            parent_item_id TEXT,
            ordinal INTEGER NOT NULL,
            type TEXT NOT NULL,
            status TEXT NOT NULL,
            updated_at TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            inline_work_output INTEGER NOT NULL DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS orchestration_v2_turn_item_positions (
            thread_id TEXT NOT NULL,
            turn_item_id TEXT NOT NULL,
            ordinal INTEGER NOT NULL,
            PRIMARY KEY (thread_id, turn_item_id),
            UNIQUE (thread_id, ordinal)
        );
        CREATE TABLE IF NOT EXISTS orchestration_v2_projection_thread_item_counts (
            thread_id TEXT PRIMARY KEY,
            item_count INTEGER NOT NULL
        );
        CREATE TABLE IF NOT EXISTS orchestration_v2_projection_provider_threads (
            provider_thread_id TEXT PRIMARY KEY,
            thread_id TEXT NOT NULL,
            owner_node_id TEXT,
            provider TEXT NOT NULL,
            provider_session_id TEXT NOT NULL,
            status TEXT NOT NULL,
            first_run_ordinal INTEGER NOT NULL,
            last_run_ordinal INTEGER NOT NULL,
            updated_at TEXT NOT NULL,
            payload_json TEXT NOT NULL,
            driver TEXT,
            provider_instance_id TEXT
        );",
    )?;
    Ok(())
}

// ── EventStore Tier-1 Methods ────────────────────────────────────────────────

/// Build canonical `EventDraft`s from decoded Antigravity 2.x conversation DB steps.
/// Shared by both `ingest_antigravity_conv_db` and atomic single-tx `backfill_rich_fidelity_epoch_v2` (`P1-3`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn build_antigravity_conv_db_drafts(
    session_id: &str,
    harness_id: &str,
    native_conv_id: &str,
    conv_db_path: &Path,
    steps: Vec<crate::antigravity_native::AntigravityDecodedStep>,
    include_meta: bool,
    fencing_token: &str,
    now_ms: i64,
) -> Vec<EventDraft> {
    let mut drafts = Vec::new();
    if steps.is_empty() {
        return drafts;
    }
    // Keep `"agdb"` prefix for standalone `antigravity` (backwards-compatible idempotency) and
    // namespace sibling harnesses (e.g. `antigravity-acp`) so independent conversation DBs
    // unified onto the same `session_id` never collide on `event_id` with mismatched `actor_id`.
    let id_prefix = if harness_id == "antigravity" {
        "agdb".to_string()
    } else {
        format!("agdb-{harness_id}")
    };
    if include_meta {
        let mut meta_p = BTreeMap::new();
        meta_p.insert("source_harness".into(), Value::String(harness_id.into()));
        if let Some(ag_root) = conv_db_path.parent().and_then(|p| p.parent()) {
            let fake_brain_dir = ag_root.join("brain").join(native_conv_id);
            enrich_antigravity_meta_payload(&fake_brain_dir, native_conv_id, &mut meta_p);
        }
        if meta_p.len() > 1 {
            drafts.push(EventDraft {
                event_id: format!("{id_prefix}-{session_id}-meta"),
                session_id: session_id.into(),
                actor_id: format!("ingest:{harness_id}"),
                fencing_token: fencing_token.into(),
                event_type: "session.created".into(),
                recorded_at: epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc()),
                payload: meta_p,
            });
        }
    }
    for s in steps {
        use crate::antigravity_native::AntigravityDecodedStepKind as K;
        let mut p = BTreeMap::new();
        p.insert("source_harness".into(), Value::String(harness_id.into()));
        let (role_str, eid) = match s.kind {
            K::UserInput => ("user", format!("{id_prefix}-{session_id}-u-{}", s.step_idx)),
            K::Thinking => (
                "thinking",
                format!("{id_prefix}-{session_id}-th-{}-{}", s.step_idx, s.sub_idx),
            ),
            K::Assistant => (
                "assistant",
                format!("{id_prefix}-{session_id}-a-{}", s.step_idx),
            ),
            K::ToolCall => (
                "tool_call",
                format!("{id_prefix}-{session_id}-tc-{}-{}", s.step_idx, s.sub_idx),
            ),
            K::ToolResult => (
                "tool_result",
                format!("{id_prefix}-{session_id}-tr-{}-{}", s.step_idx, s.sub_idx),
            ),
        };
        p.insert("role".into(), Value::String(role_str.into()));
        p.insert("text".into(), Value::String(s.text));
        if let Some(ph) = s.phase {
            p.insert("phase".into(), Value::String(ph));
        }
        if let Some(cid) = s.call_id {
            p.insert("call_id".into(), Value::String(cid));
        }
        if let Some(tn) = s.tool_name {
            p.insert("tool_name".into(), Value::String(tn));
        }
        if let Some(args) = s.arguments_json {
            p.insert("arguments_json".into(), Value::String(args));
        }
        if let Some(cmd) = s.command {
            p.insert("command".into(), Value::String(cmd));
        }
        if let Some(cw) = s.cwd {
            p.insert("cwd".into(), Value::String(cw));
        }
        if let Some(ec) = s.exit_code {
            p.insert("exit_code".into(), Value::Number(ec.into()));
        }
        if s.is_error {
            p.insert("is_error".into(), Value::Bool(true));
        }
        if let Some(sm) = s.summary {
            p.insert("summary".into(), Value::String(sm));
        }
        if let Some(vb) = s.verb {
            p.insert("verb".into(), Value::String(vb));
        }
        if let Some(ic) = s.icon {
            p.insert("icon".into(), Value::String(ic));
        }
        if let Some(ct) = s.category {
            p.insert("category".into(), Value::String(ct));
        }
        drafts.push(EventDraft {
            event_id: eid,
            session_id: session_id.into(),
            actor_id: format!("ingest:{harness_id}"),
            fencing_token: fencing_token.into(),
            event_type: "message.appended".into(),
            recorded_at: epoch_ms_to_rfc3339(s.timestamp_ms).unwrap_or_else(|_| now_rfc3339_utc()),
            payload: p,
        });
    }
    drafts
}

impl EventStore {
    pub fn session_metadata(&self, session_id: &str) -> Result<Option<SessionMetaRow>, StoreError> {
        self.conn
            .query_row(
                "SELECT session_id, project_id, parent_session_id, root_session_id, relation_kind, title, workspace_cwd
                 FROM sessions WHERE session_id = ?1",
                [session_id],
                |r| {
                    Ok(SessionMetaRow {
                        session_id: r.get(0)?,
                        project_id: r.get(1)?,
                        parent_session_id: r.get(2)?,
                        root_session_id: r.get(3)?,
                        relation_kind: r.get(4)?,
                        title: r.get(5)?,
                        workspace_cwd: r.get(6)?,
                    })
                },
            )
            .optional()
            .map_err(StoreError::from)
    }

    #[allow(clippy::too_many_arguments)]
    pub(crate) fn commit_ingested_drafts(
        &mut self,
        session_id: &str,
        harness_id: &str,
        native_session_id: &str,
        locator: &str,
        new_offset: u64,
        drafts: Vec<EventDraft>,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        if self.get_binding(session_id, harness_id)?.is_none() {
            self.bind_harness_session(
                session_id,
                harness_id,
                native_session_id,
                locator,
                "cow_mirror",
                now_ms,
            )?;
        }

        // Track `prev_head_seq` & existing `projected_sequence` BEFORE appending so we only mark
        // this binding caught up when it was not already lagging behind earlier sibling events.
        let prev_head_seq = self.session_head_sequence(session_id)?;
        let existing_proj_seq = self
            .get_binding(session_id, harness_id)?
            .map(|b| b.projected_sequence)
            .unwrap_or(0);

        // Enforce strict canonical 1:1 `(tool_call, call_id)` / `(tool_result, call_id)` identity
        // invariant across incremental tick boundaries and multi-harness ingests:
        // - Never emit a duplicate `tool_call` or `tool_result` for an already-committed `call_id`
        // - Never commit an orphan `tool_result` without a preceding `tool_call` for its `call_id`
        let has_tool_drafts = drafts.iter().any(|d| {
            d.event_type == "message.appended"
                && matches!(
                    d.payload.get("role").and_then(Value::as_str),
                    Some("tool_call" | "tool_result")
                )
        });
        let drafts = if has_tool_drafts {
            let mut existing_tc_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            let mut existing_tr_ids: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            if prev_head_seq > 0 {
                if let Ok(mut stmt) = self.conn.prepare(
                    "SELECT
                        json_extract(event_json, '$.payload.role'),
                        json_extract(event_json, '$.payload.call_id')
                     FROM session_events
                     WHERE session_id = ?1
                       AND json_extract(event_json, '$.event_type') = 'message.appended'
                       AND json_extract(event_json, '$.payload.role') IN ('tool_call', 'tool_result')
                       AND COALESCE(json_extract(event_json, '$.payload.call_id'), '') != ''",
                ) {
                    if let Ok(rows) = stmt.query_map([session_id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    }) {
                        for (role, cid) in rows.flatten() {
                            if role == "tool_call" {
                                existing_tc_ids.insert(cid);
                            } else if role == "tool_result" {
                                existing_tr_ids.insert(cid);
                            }
                        }
                    }
                }
            }
            let mut filtered = Vec::with_capacity(drafts.len());
            for d in drafts {
                if d.event_type == "message.appended" {
                    let role = d.payload.get("role").and_then(Value::as_str).unwrap_or("");
                    let cid = d
                        .payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .unwrap_or("");
                    if !cid.is_empty() && role == "tool_call" {
                        if !existing_tc_ids.insert(cid.to_string()) {
                            continue;
                        }
                    } else if !cid.is_empty() && role == "tool_result" {
                        if !existing_tr_ids.insert(cid.to_string()) {
                            continue;
                        }
                        if existing_tc_ids.insert(cid.to_string()) {
                            let mut cp = BTreeMap::new();
                            cp.insert("role".into(), Value::String("tool_call".into()));
                            cp.insert("call_id".into(), Value::String(cid.to_string()));
                            let tname = d
                                .payload
                                .get("tool_name")
                                .and_then(Value::as_str)
                                .unwrap_or("tool");
                            cp.insert("tool_name".into(), Value::String(tname.to_string()));
                            cp.insert("arguments_json".into(), Value::String("{}".into()));
                            cp.insert("text".into(), Value::String(format!("tool:{tname}")));
                            if let Some(sh) = d.payload.get("source_harness") {
                                cp.insert("source_harness".into(), sh.clone());
                            }
                            filtered.push(EventDraft {
                                event_id: format!("pair-tc-{session_id}-{cid}"),
                                session_id: d.session_id.clone(),
                                actor_id: d.actor_id.clone(),
                                fencing_token: d.fencing_token.clone(),
                                event_type: "message.appended".into(),
                                recorded_at: d.recorded_at.clone(),
                                payload: cp,
                            });
                        }
                    }
                }
                filtered.push(d);
            }
            filtered
        } else {
            drafts
        };

        let mut appended = 0usize;
        if let Some(lid) = lease_id {
            let (actor_id, fencing_token): (String, String) = self
                .conn
                .query_row(
                    "SELECT actor_id, fencing_token FROM session_locks WHERE session_id = ?1 AND lease_id = ?2",
                    params![session_id, lid],
                    |r| Ok((r.get(0)?, r.get(1)?)),
                )
                .optional()?
                .ok_or_else(|| {
                    StoreError::FencedOut(format!("lease {lid} not active on session {session_id}"))
                })?;

            for mut d in drafts {
                d.actor_id = actor_id.clone();
                d.fencing_token = fencing_token.clone();
                let before_seq = self.session_head_sequence(session_id)?;
                let ev = self.append_fenced(lid, d, now_ms, probe)?;
                if ev.sequence > before_seq {
                    appended += 1;
                }
            }
        } else if !drafts.is_empty() {
            let tx = self
                .conn
                .transaction_with_behavior(TransactionBehavior::Immediate)?;
            let tok =
                crate::coordinator::select_unfenced_write_token(&tx, session_id, now_ms, probe)?;
            let actor_id = format!("ingest:{harness_id}");
            for mut d in drafts {
                d.actor_id = actor_id.clone();
                d.fencing_token = tok.clone();
                // Cross-harness ingest idempotency: if a sibling `ingest:*` actor already
                // committed this exact `event_id` in the same session with the same `event_type`,
                // skip cleanly instead of aborting the entire tick with `StoreError::Conflict`.
                let existing_raw: Option<String> = tx
                    .query_row(
                        "SELECT event_json FROM session_events WHERE event_id = ?1",
                        [&d.event_id],
                        |r| r.get(0),
                    )
                    .optional()?;
                if let Some(raw) = existing_raw {
                    if let Ok(existing) = crate::SessionEvent::parse(raw.as_bytes(), None) {
                        if existing.session_id == d.session_id
                            && existing.event_type == d.event_type
                            && existing.actor_id.starts_with("ingest:")
                        {
                            continue;
                        }
                    }
                }
                let prev_seq: i64 = tx.query_row(
                    "SELECT COALESCE(MAX(sequence), 0) FROM session_events WHERE session_id = ?1",
                    [session_id],
                    |r| r.get(0),
                )?;
                let ev = Self::append_in_tx(&tx, d)?;
                if (ev.sequence as i64) > prev_seq {
                    appended += 1;
                }
            }
            tx.commit()?;
        }

        let head_seq = self.session_head_sequence(session_id)?;

        // Only advance `projected_sequence` to `head_seq` when this harness actually authored
        // new canonical events (`appended > 0`) AND was not lagging behind earlier sibling turns.
        // If a lagging sibling file was merely touched or authored a turn while missing earlier
        // events, leave `projected_sequence` untouched so eager sibling catch-up projects them!
        if appended > 0 && (existing_proj_seq == 0 || existing_proj_seq >= prev_head_seq) {
            self.conn.execute(
                "UPDATE harness_session_bindings
                 SET native_locator = ?1,
                     ingest_byte_offset = ?2,
                     projected_sequence = MAX(projected_sequence, ?3),
                     updated_at_ms = ?4
                 WHERE session_id = ?5 AND harness_id = ?6",
                params![
                    locator,
                    new_offset as i64,
                    head_seq as i64,
                    now_ms,
                    session_id,
                    harness_id
                ],
            )?;
        } else {
            self.conn.execute(
                "UPDATE harness_session_bindings
                 SET native_locator = ?1,
                     ingest_byte_offset = ?2,
                     updated_at_ms = ?3
                 WHERE session_id = ?4 AND harness_id = ?5",
                params![locator, new_offset as i64, now_ms, session_id, harness_id],
            )?;
        }

        // Advance any existing `preserve:*` baseline for THIS harness when the user directly
        // authored new native turns in it (`appended > 0`) so a future projection from a sibling
        // harness appends AFTER these native turns instead of truncating back to the old watermark!
        if appended > 0 {
            self.advance_preserve_watermark_after_native_ingest(
                harness_id,
                native_session_id,
                locator,
                new_offset,
                head_seq,
            );
        }

        Ok(IngestReport {
            session_id: session_id.into(),
            harness_id: harness_id.into(),
            native_locator: locator.into(),
            events_appended: appended,
            new_byte_offset: new_offset,
            head_sequence: head_seq,
            echo_suppressed: false,
        })
    }

    fn advance_preserve_watermark_after_native_ingest(
        &mut self,
        harness_id: &str,
        native_session_id: &str,
        locator: &str,
        new_offset: u64,
        head_seq: u64,
    ) {
        match harness_id {
            "claude-code" => {
                let key = format!("preserve:cc:{locator}");
                if let Ok(Some(raw)) = self.get_coordinator_meta_text(&key) {
                    if raw != "none" {
                        if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                            let prev_len =
                                v.get("base_byte_len").and_then(Value::as_u64).unwrap_or(0);
                            if new_offset > prev_len {
                                v["base_byte_len"] = Value::from(new_offset);
                                v["base_canonical_seq"] = Value::from(head_seq);
                                // Scan only the newly appended bytes for the latest `uuid`.
                                if let Ok((_, tail, _)) =
                                    crate::adapters::read_tail_chunk_from_offset(
                                        Path::new(locator),
                                        prev_len,
                                        crate::adapters::MAX_INGEST_DELTA_BYTES,
                                    )
                                {
                                    let txt = String::from_utf8_lossy(&tail);
                                    for ln in txt.lines().rev() {
                                        if let Ok(rec) = serde_json::from_str::<Value>(ln.trim()) {
                                            if let Some(u) = rec
                                                .get("uuid")
                                                .and_then(Value::as_str)
                                                .filter(|s| !s.trim().is_empty())
                                            {
                                                v["last_uuid"] = Value::String(u.to_string());
                                                break;
                                            }
                                        }
                                    }
                                }
                                if let Ok(enc) = serde_json::to_string(&v) {
                                    let _ = self.set_coordinator_meta_text(&key, &enc);
                                }
                            }
                        }
                    }
                }
            }
            "codex" | "codex-cli" | "codex-app" => {
                let key = format!("preserve:codex:{native_session_id}");
                if let Ok(Some(raw)) = self.get_coordinator_meta_text(&key) {
                    if raw != "none" {
                        if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                            let prev_len =
                                v.get("base_file_len").and_then(Value::as_u64).unwrap_or(0);
                            if new_offset > prev_len {
                                v["base_file_len"] = Value::from(new_offset);
                                let prev_nb = v
                                    .get("base_next_byte_offset")
                                    .and_then(Value::as_i64)
                                    .unwrap_or(0);
                                v["base_next_byte_offset"] =
                                    Value::from(prev_nb.max(new_offset as i64));
                                v["base_canonical_seq"] = Value::from(head_seq);
                                // Also pick up any higher ordinal from `thread_history_1.sqlite` if present.
                                if let Some(chome) = crate::mesh_sync::infer_extra_home_from_locator(
                                    harness_id, locator,
                                ) {
                                    let hist_db = chome.join("thread_history_1.sqlite");
                                    if hist_db.is_file() {
                                        if let Ok(ro) = Connection::open_with_flags(
                                            &hist_db,
                                            OpenFlags::SQLITE_OPEN_READ_ONLY
                                                | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                                        ) {
                                            let _ = ro.busy_timeout(
                                                std::time::Duration::from_millis(200),
                                            );
                                            let t_max: i64 = ro
                                                .query_row(
                                                    "SELECT COALESCE(MAX(rollout_end_ordinal), -1) FROM thread_turns WHERE thread_id = ?1",
                                                    [native_session_id],
                                                    |r| r.get(0),
                                                )
                                                .unwrap_or(-1);
                                            let i_max: i64 = ro
                                                .query_row(
                                                    "SELECT COALESCE(MAX(rollout_ordinal), -1) FROM thread_items WHERE thread_id = ?1",
                                                    [native_session_id],
                                                    |r| r.get(0),
                                                )
                                                .unwrap_or(-1);
                                            let max_o = t_max.max(i_max);
                                            if max_o >= 0 {
                                                let prev_o = v
                                                    .get("base_max_ordinal")
                                                    .and_then(Value::as_i64)
                                                    .unwrap_or(-1);
                                                if max_o > prev_o {
                                                    v["base_max_ordinal"] = Value::from(max_o);
                                                    v["base_next_ordinal"] = Value::from(max_o + 1);
                                                }
                                            }
                                        }
                                    }
                                }
                                if let Ok(enc) = serde_json::to_string(&v) {
                                    let _ = self.set_coordinator_meta_text(&key, &enc);
                                }
                            }
                        }
                    }
                }
            }
            "antigravity"
                if Path::new(locator).extension().and_then(|e| e.to_str()) == Some("db")
                    && new_offset > 0 =>
            {
                let key = format!("preserve:ag:{locator}");
                if let Ok(Some(raw)) = self.get_coordinator_meta_text(&key) {
                    if raw != "none" {
                        if let Ok(mut v) = serde_json::from_str::<Value>(&raw) {
                            let new_max_idx = (new_offset as i64) - 1;
                            let prev_idx =
                                v.get("base_max_idx").and_then(Value::as_i64).unwrap_or(-1);
                            if new_max_idx > prev_idx {
                                v["base_max_idx"] = Value::from(new_max_idx);
                                v["base_canonical_seq"] = Value::from(head_seq);
                                if let Ok(enc) = serde_json::to_string(&v) {
                                    let _ = self.set_coordinator_meta_text(&key, &enc);
                                }
                            }
                        }
                    }
                }
            }
            _ => {}
        }
    }

    pub(crate) fn check_echo_guard(
        &self,
        session_id: &str,
        harness_id: &str,
        locator: &str,
        digest: &str,
        byte_len: u64,
    ) -> Result<Option<IngestReport>, StoreError> {
        let hit: Option<(String, i64)> = self
            .conn
            .query_row(
                "SELECT content_sha256, projected_sequence FROM sync_echo_guards WHERE native_locator = ?1",
                [locator],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()?;
        if let Some((guarded_sha, proj_seq)) = hit {
            if guarded_sha == digest {
                return Ok(Some(IngestReport {
                    session_id: session_id.into(),
                    harness_id: harness_id.into(),
                    native_locator: locator.into(),
                    events_appended: 0,
                    new_byte_offset: byte_len,
                    head_sequence: proj_seq.max(0) as u64,
                    echo_suppressed: true,
                }));
            }
        }
        Ok(None)
    }

    /// Incremental / idempotent ingest for Gemini CLI (`tmp/<slug>/chats/session-*.json`).
    pub fn ingest_gemini_cli_session(
        &mut self,
        session_id: &str,
        native_session_id: &str,
        path: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        if !path.is_file() {
            return Err(StoreError::NotFound(format!(
                "Gemini CLI session file missing: {}",
                path.display()
            )));
        }
        let locator = path.to_string_lossy().into_owned();
        let bytes = fs::read(path)?;
        let digest = sha256_hex(&bytes);
        if let Some(suppressed) = self.check_echo_guard(
            session_id,
            "gemini-cli",
            &locator,
            &digest,
            bytes.len() as u64,
        )? {
            return Ok(suppressed);
        }

        let data: Value = if path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("jsonl"))
            .unwrap_or(false)
        {
            // Gemini CLI 0.71+ may write newline-delimited `.jsonl` session transcripts!
            let raw_str = String::from_utf8_lossy(&bytes);
            let mut msgs: Vec<Value> = Vec::new();
            let mut meta_title: Option<String> = None;
            let mut meta_cwd: Option<String> = None;
            let mut meta_hash: Option<String> = None;
            for line in raw_str.lines() {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                let Ok(obj) = serde_json::from_str::<Value>(t) else {
                    continue;
                };
                if meta_title.is_none() {
                    meta_title = obj
                        .get("title")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                }
                if meta_cwd.is_none() {
                    meta_cwd = obj
                        .get("projectPath")
                        .or_else(|| obj.get("cwd"))
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                }
                if meta_hash.is_none() {
                    meta_hash = obj
                        .get("projectHash")
                        .and_then(Value::as_str)
                        .map(ToString::to_string);
                }
                if obj.get("messages").and_then(Value::as_array).is_some() {
                    if let Some(arr) = obj.get("messages").and_then(Value::as_array) {
                        msgs.extend(arr.iter().cloned());
                    }
                } else if obj.get("content").is_some() || obj.get("parts").is_some() {
                    msgs.push(obj);
                }
            }
            json!({
                "title": meta_title,
                "projectPath": meta_cwd,
                "projectHash": meta_hash,
                "messages": msgs
            })
        } else {
            serde_json::from_slice(&bytes)
                .map_err(|e| StoreError::State(format!("invalid Gemini CLI JSON: {e}")))?
        };

        let mut inferred_cwd: Option<String> = data
            .get("projectPath")
            .or_else(|| data.get("cwd"))
            .and_then(Value::as_str)
            .map(ToString::to_string);
        if inferred_cwd.is_none() {
            if let Some(slug_dir) = path.parent().and_then(|p| p.parent()) {
                let pr = slug_dir.join(".project_root");
                if pr.is_file() {
                    if let Ok(root_txt) = fs::read_to_string(&pr) {
                        let t = root_txt.trim();
                        if !t.is_empty() {
                            inferred_cwd = Some(t.to_string());
                        }
                    }
                }
            }
        }

        let existing_cursor = self
            .get_binding(session_id, "gemini-cli")?
            .map(|b| b.ingest_byte_offset as usize)
            .unwrap_or(0);
        let existing_events = self.list_session(session_id)?;
        let session_is_empty = existing_events.is_empty();
        let existing_raw_pairs: Vec<(String, String)> = existing_events
            .iter()
            .filter(|e| e.event_type == "message.appended")
            .filter_map(|e| {
                let r = e.payload.get("role")?.as_str()?.to_string();
                let t = e.payload.get("text")?.as_str()?.trim().to_string();
                Some((r, t))
            })
            .collect();
        let existing_coalesced_pairs: Vec<(String, String)> =
            coalesce_turns_from_events(&existing_events)
                .0
                .into_iter()
                .map(|t| (t.role, t.text.trim().to_string()))
                .collect();

        let mut drafts = Vec::new();
        let mut meta_p = BTreeMap::new();
        meta_p.insert("source_harness".into(), Value::String("gemini-cli".into()));
        if let Some(t) = data
            .get("title")
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            meta_p.insert("title".into(), Value::String(t.to_string()));
        }
        if let Some(ref c) = inferred_cwd {
            meta_p.insert("cwd".into(), Value::String(c.clone()));
        }
        if let Some(ph) = data.get("projectHash").and_then(Value::as_str) {
            meta_p.insert("project_hash".into(), Value::String(ph.to_string()));
        }
        if existing_cursor == 0 && session_is_empty && meta_p.len() > 1 {
            drafts.push(EventDraft {
                event_id: format!("gem-{session_id}-meta"),
                session_id: session_id.into(),
                actor_id: "ingest:gemini-cli".into(),
                fencing_token: "1".into(),
                event_type: "session.created".into(),
                recorded_at: normalize_rfc3339_or_now(
                    data.get("startTime").and_then(Value::as_str),
                    now_ms,
                ),
                payload: meta_p,
            });
        }

        let mut total_msgs = 0usize;
        if let Some(Value::Array(msgs)) = data.get("messages") {
            let mut filtered: Vec<(usize, &Value, String, String)> = Vec::new();
            for (idx, m) in msgs.iter().enumerate() {
                let mtype = m
                    .get("type")
                    .or_else(|| m.get("role"))
                    .and_then(Value::as_str)
                    .unwrap_or("user")
                    .to_ascii_lowercase();
                let role = if matches!(mtype.as_str(), "gemini" | "model" | "assistant") {
                    "assistant"
                } else {
                    "user"
                };
                let text = extract_content_text(
                    m.get("content")
                        .or_else(|| m.get("parts"))
                        .unwrap_or(&Value::Null),
                );
                let trimmed = text.trim();
                if trimmed.is_empty()
                    || (trimmed.starts_with("<session_context>")
                        && trimmed.ends_with("</session_context>"))
                {
                    continue;
                }
                filtered.push((idx, m, role.to_string(), trimmed.to_string()));
            }
            total_msgs = filtered.len();
            let match_prefix = |pairs: &[(String, String)]| -> usize {
                let mut k = 0usize;
                while k < pairs.len() && k < filtered.len() {
                    if pairs[k].0 == filtered[k].2 && pairs[k].1 == filtered[k].3 {
                        k += 1;
                    } else {
                        break;
                    }
                }
                k
            };
            let matched_prefix =
                match_prefix(&existing_coalesced_pairs).max(match_prefix(&existing_raw_pairs));
            for (idx, m, role, text) in filtered.into_iter().skip(matched_prefix) {
                let mid = m
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("idx-{idx}"));
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String(role));
                p.insert("text".into(), Value::String(text));
                p.insert("source_harness".into(), Value::String("gemini-cli".into()));
                if let Some(ref c) = inferred_cwd {
                    p.insert("cwd".into(), Value::String(c.clone()));
                }
                drafts.push(EventDraft {
                    event_id: format!("gem-{session_id}-{mid}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:gemini-cli".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: normalize_rfc3339_or_now(
                        m.get("timestamp").and_then(Value::as_str),
                        now_ms,
                    ),
                    payload: p,
                });
            }
        }

        self.commit_ingested_drafts(
            session_id,
            "gemini-cli",
            native_session_id,
            &locator,
            total_msgs as u64,
            drafts,
            lease_id,
            now_ms,
            probe,
        )
    }

    /// Incremental / idempotent ingest for OpenCode (both combined JSON & split `storage/{session,message,part}`).
    pub fn ingest_opencode_session(
        &mut self,
        session_id: &str,
        native_session_id: &str,
        path: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        if !path.is_file() {
            return Err(StoreError::NotFound(format!(
                "OpenCode session file missing: {}",
                path.display()
            )));
        }
        let locator = path.to_string_lossy().into_owned();
        let sess_bytes = fs::read(path)?;
        let data: Value = serde_json::from_slice(&sess_bytes)
            .map_err(|e| StoreError::State(format!("invalid OpenCode JSON: {e}")))?;
        let info = data.get("info").unwrap_or(&data);
        let sid = info
            .get("id")
            .or_else(|| info.get("sessionID"))
            .and_then(Value::as_str)
            .unwrap_or(native_session_id);

        // Compute composite digest across split message/part files when present
        let mut composite_bytes = sess_bytes.clone();
        let storage_root = path
            .parent()
            .and_then(|p| p.parent())
            .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("session"))
            .and_then(|p| p.parent());

        let mut split_msgs: Vec<(i64, String, Value, Vec<Value>)> = Vec::new();
        if data.get("messages").is_none() {
            if let Some(sroot) = storage_root {
                let msg_dir = sroot.join("message").join(sid);
                if msg_dir.is_dir() {
                    let mut mfiles: Vec<PathBuf> = fs::read_dir(&msg_dir)?
                        .filter_map(|e| e.ok().map(|x| x.path()))
                        .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
                        .collect();
                    mfiles.sort();
                    for mf in mfiles {
                        let mb = fs::read(&mf)?;
                        composite_bytes.extend_from_slice(&mb);
                        let Ok(m_info) = serde_json::from_slice::<Value>(&mb) else {
                            continue;
                        };
                        let mid = m_info
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let created = m_info
                            .get("time")
                            .and_then(|t| t.get("created"))
                            .and_then(Value::as_i64)
                            .unwrap_or(0);
                        let mut parts = Vec::new();
                        let pdir = sroot.join("part").join(&mid);
                        if pdir.is_dir() {
                            let mut pfiles: Vec<PathBuf> = fs::read_dir(&pdir)?
                                .filter_map(|e| e.ok().map(|x| x.path()))
                                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
                                .collect();
                            pfiles.sort();
                            for pf in pfiles {
                                let pb = fs::read(&pf)?;
                                composite_bytes.extend_from_slice(&pb);
                                if let Ok(pv) = serde_json::from_slice::<Value>(&pb) {
                                    parts.push(pv);
                                }
                            }
                        }
                        split_msgs.push((created, mid, m_info, parts));
                    }
                    split_msgs.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
                }
            }
        }

        let digest = sha256_hex(&composite_bytes);
        if let Some(suppressed) = self.check_echo_guard(
            session_id,
            "opencode",
            &locator,
            &digest,
            composite_bytes.len() as u64,
        )? {
            return Ok(suppressed);
        }

        let existing_cursor = self
            .get_binding(session_id, "opencode")?
            .map(|b| b.ingest_byte_offset as usize)
            .unwrap_or(0);
        let session_is_empty = self.list_session(session_id)?.is_empty();

        let mut drafts = Vec::new();
        let mut meta_p = BTreeMap::new();
        meta_p.insert("source_harness".into(), Value::String("opencode".into()));
        if let Some(t) = info
            .get("title")
            .or_else(|| info.get("slug"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            meta_p.insert("title".into(), Value::String(t.to_string()));
        }
        let ws = info
            .get("directory")
            .or_else(|| info.get("cwd"))
            .or_else(|| info.get("projectPath"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty());
        if let Some(c) = ws {
            meta_p.insert("cwd".into(), Value::String(c.to_string()));
        }
        if let Some(pid) = info
            .get("parentID")
            .or_else(|| info.get("parentId"))
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            meta_p.insert("parent_session_id".into(), Value::String(pid.to_string()));
        }
        if existing_cursor == 0 && session_is_empty && meta_p.len() > 1 {
            drafts.push(EventDraft {
                event_id: format!("oc-{session_id}-meta"),
                session_id: session_id.into(),
                actor_id: "ingest:opencode".into(),
                fencing_token: "1".into(),
                event_type: "session.created".into(),
                recorded_at: epoch_or_iso_to_rfc3339(
                    info.get("time").and_then(|t| t.get("created")),
                    now_ms,
                ),
                payload: meta_p,
            });
        }

        let total_msgs: usize;
        if let Some(Value::Array(msgs)) = data.get("messages") {
            total_msgs = msgs.len();
            let skip_n = if existing_cursor <= total_msgs {
                existing_cursor
            } else {
                0
            };
            for (idx, msg) in msgs.iter().enumerate().skip(skip_n) {
                let m_info = msg.get("info").unwrap_or(msg);
                let role = m_info.get("role").and_then(Value::as_str).unwrap_or("user");
                let text = if let Some(Value::Array(parts)) = msg.get("parts") {
                    parts
                        .iter()
                        .filter_map(|pt| {
                            let ptype = pt.get("type").and_then(Value::as_str).unwrap_or("");
                            if ptype == "text" || ptype == "reasoning" {
                                pt.get("text").and_then(Value::as_str)
                            } else {
                                None
                            }
                        })
                        .collect::<Vec<_>>()
                        .join("\n")
                } else {
                    extract_content_text(m_info.get("content").unwrap_or(&Value::Null))
                };
                if text.trim().is_empty() {
                    continue;
                }
                let mid = m_info
                    .get("id")
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("oc-{idx}"));
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String(role.to_string()));
                p.insert("text".into(), Value::String(text));
                p.insert("source_harness".into(), Value::String("opencode".into()));
                drafts.push(EventDraft {
                    event_id: format!("oc-{session_id}-{mid}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:opencode".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: epoch_or_iso_to_rfc3339(
                        m_info
                            .get("time")
                            .and_then(|t| t.get("created"))
                            .or_else(|| m_info.get("timestamp")),
                        now_ms,
                    ),
                    payload: p,
                });
            }
        } else {
            let mut materialized: Vec<(i64, String, String, String)> = Vec::new();
            for (created_ms, mid, m_info, parts) in split_msgs {
                let role = m_info
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("user")
                    .to_string();
                let text = parts
                    .iter()
                    .filter_map(|pt| {
                        let ptype = pt.get("type").and_then(Value::as_str).unwrap_or("");
                        if ptype == "text" || ptype == "reasoning" {
                            pt.get("text").and_then(Value::as_str)
                        } else {
                            None
                        }
                    })
                    .collect::<Vec<_>>()
                    .join("\n");
                if !text.trim().is_empty() {
                    materialized.push((created_ms, mid, role, text));
                }
            }
            total_msgs = materialized.len();
            let skip_n = if existing_cursor <= total_msgs {
                existing_cursor
            } else {
                0
            };
            for (created_ms, mid, role, text) in materialized.into_iter().skip(skip_n) {
                let mut p = BTreeMap::new();
                p.insert("role".into(), Value::String(role));
                p.insert("text".into(), Value::String(text));
                p.insert("source_harness".into(), Value::String("opencode".into()));
                let rec_ts = if created_ms > 0 {
                    epoch_ms_to_rfc3339(created_ms).unwrap_or_else(|_| now_rfc3339_utc())
                } else {
                    epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc())
                };
                drafts.push(EventDraft {
                    event_id: format!("oc-{session_id}-{mid}"),
                    session_id: session_id.into(),
                    actor_id: "ingest:opencode".into(),
                    fencing_token: "1".into(),
                    event_type: "message.appended".into(),
                    recorded_at: rec_ts,
                    payload: p,
                });
            }
        }

        self.commit_ingested_drafts(
            session_id,
            "opencode",
            sid,
            &locator,
            total_msgs as u64,
            drafts,
            lease_id,
            now_ms,
            probe,
        )
    }

    /// Read-only WAL incremental ingest from T3 Code `statev2.sqlite` (`orchestration_v2_projection_*`).
    pub fn ingest_t3code_thread(
        &mut self,
        session_id: &str,
        native_thread_id: &str,
        db_or_dir: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        let db_path = if db_or_dir.is_dir() {
            db_or_dir.join("userdata").join("statev2.sqlite")
        } else {
            db_or_dir.to_path_buf()
        };
        if !db_path.is_file() {
            return Err(StoreError::NotFound(format!(
                "T3 Code statev2.sqlite missing: {}",
                db_path.display()
            )));
        }

        let ro = Connection::open_with_flags(
            &db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        type T3ThreadRow = (String, String, String, String, String);
        let thread_row: T3ThreadRow = ro
            .query_row(
                "SELECT thread_id, project_id, title, created_at, payload_json
                 FROM orchestration_v2_projection_threads
                 WHERE thread_id = ?1 AND deleted_at IS NULL",
                [native_thread_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?, r.get(4)?)),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "T3 Code thread '{native_thread_id}' not found in {}",
                    db_path.display()
                ))
            })?;

        let (tid, proj_id, title, created_at, thread_payload_raw) = thread_row;
        let ws_root: Option<String> = ro
            .query_row(
                "SELECT workspace_root FROM projection_projects WHERE project_id = ?1",
                [&proj_id],
                |r| r.get(0),
            )
            .optional()?;

        let has_turn_items: bool = ro
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='orchestration_v2_projection_turn_items'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);

        #[derive(Clone)]
        struct T3ParsedItem {
            item_id: String,
            role: String,
            ts: String,
            text: String,
            tool_name: Option<String>,
            call_id: Option<String>,
            arguments_json: Option<String>,
            command: Option<String>,
            exit_code: Option<i64>,
            is_error: bool,
            summary: Option<String>,
        }

        let mut parsed_items: Vec<T3ParsedItem> = Vec::new();
        let mut digest_buf = Vec::new();
        digest_buf.extend_from_slice(title.as_bytes());
        digest_buf.push(b'\n');

        let mut seen_t3_msg_ids: HashSet<String> = HashSet::new();
        let mut used_turn_items = false;
        if has_turn_items {
            let mut ti_stmt = ro.prepare(
                "SELECT turn_item_id, \"type\", status, updated_at, payload_json
                 FROM orchestration_v2_projection_turn_items
                 WHERE thread_id = ?1
                 ORDER BY ordinal ASC, rowid ASC",
            )?;
            let ti_rows = ti_stmt.query_map([&tid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                    r.get::<_, String>(4)?,
                ))
            })?;
            for tr in ti_rows {
                let (item_id, itype, status, uts, pjson) = tr?;
                let pj: Value = serde_json::from_str(&pjson).unwrap_or(Value::Null);
                if pj.get("streaming").and_then(Value::as_bool) == Some(true) {
                    continue;
                }
                if let Some(mid) = pj.get("messageId").and_then(Value::as_str) {
                    seen_t3_msg_ids.insert(mid.to_string());
                }
                digest_buf.extend_from_slice(item_id.as_bytes());
                digest_buf.extend_from_slice(pjson.as_bytes());
                digest_buf.push(b'\n');
                used_turn_items = true;
                let ts_str = pj
                    .get("completedAt")
                    .or_else(|| pj.get("startedAt"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string)
                    .unwrap_or(uts);
                let is_err = status == "failed" || status == "error";
                match itype.as_str() {
                    "user_message" => {
                        let raw_text = pj.get("text").and_then(Value::as_str).unwrap_or("").trim();
                        let text = unwrap_tag_block(raw_text, "<user_request>", "</user_request>")
                            .unwrap_or(raw_text)
                            .trim()
                            .to_string();
                        if !text.is_empty() {
                            parsed_items.push(T3ParsedItem {
                                item_id,
                                role: "user".into(),
                                ts: ts_str,
                                text,
                                tool_name: None,
                                call_id: None,
                                arguments_json: None,
                                command: None,
                                exit_code: None,
                                is_error: false,
                                summary: None,
                            });
                        }
                    }
                    "assistant_message" => {
                        let text = pj
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if !text.is_empty() {
                            parsed_items.push(T3ParsedItem {
                                item_id,
                                role: "assistant".into(),
                                ts: ts_str,
                                text,
                                tool_name: None,
                                call_id: None,
                                arguments_json: None,
                                command: None,
                                exit_code: None,
                                is_error: false,
                                summary: None,
                            });
                        }
                    }
                    "reasoning" => {
                        let text = pj
                            .get("text")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .trim()
                            .to_string();
                        if !text.is_empty() {
                            parsed_items.push(T3ParsedItem {
                                item_id,
                                role: "thinking".into(),
                                ts: ts_str,
                                text,
                                tool_name: None,
                                call_id: None,
                                arguments_json: None,
                                command: None,
                                exit_code: None,
                                is_error: false,
                                summary: None,
                            });
                        }
                    }
                    "command_execution" => {
                        let cmd = pj
                            .get("input")
                            .or_else(|| pj.get("command"))
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let out = pj
                            .get("output")
                            .and_then(Value::as_str)
                            .unwrap_or("")
                            .to_string();
                        let exit_c = pj.get("exitCode").and_then(Value::as_i64);
                        let summ = pj
                            .get("title")
                            .and_then(Value::as_str)
                            .map(ToString::to_string);
                        let args = json!({ "CommandLine": cmd }).to_string();
                        let cid = format!("t3-cmd-{item_id}");
                        parsed_items.push(T3ParsedItem {
                            item_id: format!("{item_id}-tc"),
                            role: "tool_call".into(),
                            ts: ts_str.clone(),
                            text: "tool:run_command".into(),
                            tool_name: Some("run_command".into()),
                            call_id: Some(cid.clone()),
                            arguments_json: Some(args),
                            command: Some(cmd.clone()),
                            exit_code: None,
                            is_error: false,
                            summary: summ.clone(),
                        });
                        parsed_items.push(T3ParsedItem {
                            item_id: format!("{item_id}-tr"),
                            role: "tool_result".into(),
                            ts: ts_str,
                            text: out,
                            tool_name: Some("run_command".into()),
                            call_id: Some(cid),
                            arguments_json: None,
                            command: Some(cmd),
                            exit_code: exit_c,
                            is_error: is_err || exit_c.unwrap_or(0) != 0,
                            summary: summ,
                        });
                    }
                    "dynamic_tool" | "file_change" | "file_search" | "web_search" => {
                        let tname = pj
                            .get("toolName")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| itype.clone());
                        let args = pj
                            .get("input")
                            .map(|v| serde_json::to_string(v).unwrap_or_else(|_| "{}".into()))
                            .unwrap_or_else(|| {
                                if let Some(f) = pj.get("fileName").and_then(Value::as_str) {
                                    json!({ "path": f }).to_string()
                                } else if let Some(pat) = pj.get("pattern").and_then(Value::as_str)
                                {
                                    json!({ "pattern": pat }).to_string()
                                } else if let Some(pats) = pj.get("patterns") {
                                    json!({ "patterns": pats }).to_string()
                                } else {
                                    "{}".into()
                                }
                            });
                        let out = pj
                            .get("output")
                            .and_then(Value::as_str)
                            .or_else(|| pj.get("result").and_then(Value::as_str))
                            .or_else(|| pj.get("title").and_then(Value::as_str))
                            .unwrap_or("")
                            .to_string();
                        let summ = pj
                            .get("title")
                            .and_then(Value::as_str)
                            .or_else(|| pj.get("fileName").and_then(Value::as_str))
                            .map(ToString::to_string);
                        let cid = format!("t3-tool-{item_id}");
                        parsed_items.push(T3ParsedItem {
                            item_id: format!("{item_id}-tc"),
                            role: "tool_call".into(),
                            ts: ts_str.clone(),
                            text: format!("tool:{tname}"),
                            tool_name: Some(tname.clone()),
                            call_id: Some(cid.clone()),
                            arguments_json: Some(args),
                            command: None,
                            exit_code: None,
                            is_error: false,
                            summary: summ.clone(),
                        });
                        parsed_items.push(T3ParsedItem {
                            item_id: format!("{item_id}-tr"),
                            role: "tool_result".into(),
                            ts: ts_str,
                            text: out,
                            tool_name: Some(tname),
                            call_id: Some(cid),
                            arguments_json: None,
                            command: None,
                            exit_code: None,
                            is_error: is_err,
                            summary: summ,
                        });
                    }
                    _ => {}
                }
            }
        }

        {
            let mut msg_stmt = ro.prepare(
                "SELECT message_id, role, created_at, payload_json
                 FROM orchestration_v2_projection_messages
                 WHERE thread_id = ?1 AND streaming = 0
                 ORDER BY created_at ASC, rowid ASC",
            )?;
            let msg_rows = msg_stmt.query_map([&tid], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, String>(3)?,
                ))
            })?;
            for mr in msg_rows {
                let (mid, role, cts, pjson) = mr?;
                if used_turn_items && seen_t3_msg_ids.contains(&mid) {
                    continue;
                }
                digest_buf.extend_from_slice(mid.as_bytes());
                digest_buf.extend_from_slice(pjson.as_bytes());
                digest_buf.push(b'\n');
                let pj: Value = serde_json::from_str(&pjson).unwrap_or(Value::Null);
                let raw_text = pj.get("text").and_then(Value::as_str).unwrap_or("").trim();
                let text = unwrap_tag_block(raw_text, "<user_request>", "</user_request>")
                    .unwrap_or(raw_text)
                    .trim()
                    .to_string();
                if text.is_empty() {
                    continue;
                }
                let norm_role = if role == "assistant" {
                    "assistant".to_string()
                } else {
                    "user".to_string()
                };
                if used_turn_items
                    && parsed_items
                        .iter()
                        .any(|it| it.role == norm_role && it.text == text)
                {
                    continue;
                }
                parsed_items.push(T3ParsedItem {
                    item_id: mid,
                    role: norm_role,
                    ts: cts,
                    text,
                    tool_name: None,
                    call_id: None,
                    arguments_json: None,
                    command: None,
                    exit_code: None,
                    is_error: false,
                    summary: None,
                });
            }
        }

        let locator = format!("{}#thread={tid}", db_path.display());
        let digest = sha256_hex(&digest_buf);
        if let Some(suppressed) = self.check_echo_guard(
            session_id,
            "t3code",
            &locator,
            &digest,
            parsed_items.len() as u64,
        )? {
            return Ok(suppressed);
        }
        // Also check `orchestration_v2_projection_messages` echo digest when reading from
        // `turn_items`, so immediately re-ingesting a thread projected by `project_to_t3code`
        // preserves strict echo-loop immunity!
        if used_turn_items {
            if let Ok(mut mstmt) = ro.prepare(
                "SELECT message_id, payload_json
                 FROM orchestration_v2_projection_messages
                 WHERE thread_id = ?1 AND streaming = 0
                 ORDER BY created_at ASC, rowid ASC",
            ) {
                if let Ok(mrows) = mstmt.query_map([&tid], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                }) {
                    let mut mbuf = Vec::new();
                    mbuf.extend_from_slice(title.as_bytes());
                    mbuf.push(b'\n');
                    let mut mcnt = 0u64;
                    for (mid, pjson) in mrows.flatten() {
                        mbuf.extend_from_slice(mid.as_bytes());
                        mbuf.extend_from_slice(pjson.as_bytes());
                        mbuf.push(b'\n');
                        mcnt += 1;
                    }
                    let mdigest = sha256_hex(&mbuf);
                    if let Some(suppressed) =
                        self.check_echo_guard(session_id, "t3code", &locator, &mdigest, mcnt)?
                    {
                        return Ok(suppressed);
                    }
                }
            }
        }

        let tp_val: Value = serde_json::from_str(&thread_payload_raw).unwrap_or(Value::Null);
        let mut meta_p = BTreeMap::new();
        meta_p.insert("source_harness".into(), Value::String("t3code".into()));
        meta_p.insert("title".into(), Value::String(title));
        meta_p.insert("project_id".into(), Value::String(proj_id));
        if let Some(ws) = ws_root.filter(|s| !s.trim().is_empty()) {
            meta_p.insert("cwd".into(), Value::String(ws));
        }
        if let Some(lineage) = tp_val.get("lineage") {
            if let Some(ptid) = lineage
                .get("parentThreadId")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                meta_p.insert("parent_session_id".into(), Value::String(ptid.to_string()));
            }
            if let Some(rtid) = lineage
                .get("rootThreadId")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                meta_p.insert("root_session_id".into(), Value::String(rtid.to_string()));
            }
            if let Some(rel) = lineage
                .get("relationshipToParent")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
            {
                meta_p.insert("relation_kind".into(), Value::String(rel.to_string()));
            }
        }
        if let Some(first_tag) = tp_val
            .get("tags")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_str)
            .filter(|s| !s.trim().is_empty())
        {
            let sec_slug = format!("t3tag:{}", sanitize_path_segment(first_tag, "tag"));
            meta_p.insert("section_id".into(), Value::String(sec_slug));
            meta_p.insert("section_name".into(), Value::String(first_tag.to_string()));
        }

        let existing_cursor = self
            .get_binding(session_id, "t3code")?
            .map(|b| b.ingest_byte_offset as usize)
            .unwrap_or(0);
        let existing_events = self.list_session(session_id)?;
        let session_is_empty = existing_events.is_empty();
        let existing_raw_pairs: Vec<(String, String)> = existing_events
            .iter()
            .filter(|e| e.event_type == "message.appended")
            .filter_map(|e| {
                let r = e.payload.get("role")?.as_str()?.to_string();
                let t = e.payload.get("text")?.as_str()?.trim().to_string();
                Some((r, t))
            })
            .collect();
        let existing_coalesced_pairs: Vec<(String, String)> =
            coalesce_turns_from_events(&existing_events)
                .0
                .into_iter()
                .map(|t| (t.role, t.text.trim().to_string()))
                .collect();

        let total_msgs = parsed_items.len();
        let match_prefix = |pairs: &[(String, String)]| -> usize {
            let mut k = 0usize;
            while k < pairs.len() && k < parsed_items.len() {
                if pairs[k].0 == parsed_items[k].role && pairs[k].1 == parsed_items[k].text {
                    k += 1;
                } else {
                    break;
                }
            }
            k
        };
        let matched_prefix = match_prefix(&existing_coalesced_pairs)
            .max(match_prefix(&existing_raw_pairs))
            .max(if existing_cursor <= total_msgs {
                existing_cursor
            } else {
                0
            });

        let mut drafts = Vec::new();
        if existing_cursor == 0 && session_is_empty {
            drafts.push(EventDraft {
                event_id: format!("t3-{session_id}-meta"),
                session_id: session_id.into(),
                actor_id: "ingest:t3code".into(),
                fencing_token: "1".into(),
                event_type: "session.created".into(),
                recorded_at: normalize_rfc3339_or_now(Some(&created_at), now_ms),
                payload: meta_p,
            });
        }

        for item in parsed_items.into_iter().skip(matched_prefix) {
            let mut p = BTreeMap::new();
            p.insert("role".into(), Value::String(item.role));
            p.insert("text".into(), Value::String(item.text));
            p.insert("source_harness".into(), Value::String("t3code".into()));
            p.insert(
                "source_record_id".into(),
                Value::String(item.item_id.clone()),
            );
            if let Some(tn) = item.tool_name {
                p.insert("tool_name".into(), Value::String(tn));
            }
            if let Some(cid) = item.call_id {
                p.insert("call_id".into(), Value::String(cid));
            }
            if let Some(args) = item.arguments_json {
                p.insert("arguments_json".into(), Value::String(args));
            }
            if let Some(cmd) = item.command {
                p.insert("command".into(), Value::String(cmd));
            }
            if let Some(ec) = item.exit_code {
                p.insert("exit_code".into(), Value::Number(ec.into()));
            }
            if item.is_error {
                p.insert("is_error".into(), Value::Bool(true));
            }
            if let Some(s) = item.summary {
                p.insert("summary".into(), Value::String(s));
            }
            drafts.push(EventDraft {
                event_id: format!("t3-{session_id}-{}", item.item_id),
                session_id: session_id.into(),
                actor_id: "ingest:t3code".into(),
                fencing_token: "1".into(),
                event_type: "message.appended".into(),
                recorded_at: normalize_rfc3339_or_now(Some(&item.ts), now_ms),
                payload: p,
            });
        }

        self.commit_ingested_drafts(
            session_id,
            "t3code",
            &tid,
            &locator,
            total_msgs as u64,
            drafts,
            lease_id,
            now_ms,
            probe,
        )
    }

    /// Native incremental ingestion from an Antigravity `conversations/<uuid>.db` SQLite WAL store.
    /// Reads protobuf-encoded `steps` (`step_type = 14` UserInput, `step_type = 15` PlannerResponse),
    /// enriched with title/workspace/project metadata from `conversation_summaries.db`.
    /// When `harness_id == "antigravity-acp"`, binds strictly with `sync_mode = "read_only_source"`
    /// so Nexus Memory NEVER writes back into `~/.t3/userdata/providers/antigravity/`.
    #[allow(clippy::too_many_arguments)]
    pub fn ingest_antigravity_conv_db(
        &mut self,
        session_id: &str,
        harness_id: &str,
        native_conv_id: &str,
        conv_db_path: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        let locator = conv_db_path.to_string_lossy().into_owned();
        if !conv_db_path.is_file() {
            return Err(StoreError::NotFound(format!(
                "Antigravity conversation DB missing: {locator}"
            )));
        }
        let sync_mode = if harness_id == "antigravity-acp" {
            "read_only_source"
        } else {
            "cow_mirror"
        };
        let binding = match self.get_binding(session_id, harness_id)? {
            Some(b) => b,
            None => self.bind_harness_session(
                session_id,
                harness_id,
                native_conv_id,
                &locator,
                sync_mode,
                now_ms,
            )?,
        };
        // When upgrading an existing legacy `brain/.../transcript.jsonl` binding (whose
        // `ingest_byte_offset` was a byte count!) onto Antigravity 2.x `conversations/<uuid>.db`
        // (whose cursor is `last_ingested_step_idx + 1`), reset to full-prefix comparison so we
        // NEVER treat a multi-megabyte byte offset as a step index and NEVER duplicate existing turns!
        let upgrading_from_transcript = Path::new(&binding.native_locator)
            .extension()
            .and_then(|e| e.to_str())
            != Some("db");
        let after_idx = if upgrading_from_transcript || binding.ingest_byte_offset == 0 {
            -1i64
        } else {
            (binding.ingest_byte_offset as i64) - 1
        };
        let (raw_steps, max_idx) = crate::antigravity_native::read_antigravity_conv_db_steps(
            conv_db_path,
            after_idx,
            now_ms,
        )?;
        let new_cursor = if max_idx >= 0 {
            (max_idx + 1) as u64
        } else if upgrading_from_transcript {
            0
        } else {
            binding.ingest_byte_offset
        };

        let existing_head_seq = self.session_head_sequence(session_id)?;
        // Deduplicate already-synced prefix steps whenever upgrading from `transcript.jsonl` OR
        // performing an initial (`ingest_byte_offset == 0`) ingest on a session that already has
        // canonical events from a sibling harness (e.g. `antigravity` <-> `antigravity-acp`).
        let needs_prefix_dedup =
            upgrading_from_transcript || (binding.ingest_byte_offset == 0 && existing_head_seq > 0);
        let steps = if needs_prefix_dedup {
            let existing_events = self.list_session(session_id)?;
            let existing_turns: Vec<(String, String)> = existing_events
                .iter()
                .filter(|e| e.event_type == "message.appended")
                .filter_map(|e| {
                    let role = e.payload.get("role").and_then(Value::as_str)?;
                    if !matches!(role, "user" | "assistant") {
                        return None;
                    }
                    let txt = e
                        .payload
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim();
                    if txt.is_empty() {
                        return None;
                    }
                    Some((role.to_string(), txt.to_string()))
                })
                .collect();
            let existing_has_rich = existing_events.iter().any(|e| {
                e.event_type == "message.appended"
                    && matches!(
                        e.payload.get("role").and_then(Value::as_str),
                        Some("tool_call" | "tool_result" | "thinking")
                    )
            });
            if existing_turns.is_empty() {
                raw_steps
            } else if existing_has_rich {
                let mut ex_pos = 0usize;
                let mut cutoff_step_idx: Option<i64> = None;
                for s in &raw_steps {
                    let role_opt = match s.kind {
                        crate::antigravity_native::AntigravityDecodedStepKind::UserInput => {
                            Some("user")
                        }
                        crate::antigravity_native::AntigravityDecodedStepKind::Assistant => {
                            Some("assistant")
                        }
                        _ => None,
                    };
                    if let Some(r_str) = role_opt {
                        let nt = s.text.trim();
                        if let Some(rel) = existing_turns[ex_pos..]
                            .iter()
                            .position(|(r, et)| r == r_str && et == nt)
                        {
                            ex_pos += rel + 1;
                            cutoff_step_idx = Some(s.step_idx);
                        } else {
                            break;
                        }
                    }
                }
                if let Some(cut) = cutoff_step_idx {
                    raw_steps.into_iter().filter(|s| s.step_idx > cut).collect()
                } else {
                    raw_steps
                }
            } else {
                // Canonical session previously only had bare user/assistant turns: skip only the
                // already-present user/assistant prefix turns while retaining rich tool/thinking steps!
                let mut ex_pos = 0usize;
                let mut skip_indices: std::collections::HashSet<(i64, usize)> =
                    std::collections::HashSet::new();
                for s in &raw_steps {
                    let role_opt = match s.kind {
                        crate::antigravity_native::AntigravityDecodedStepKind::UserInput => {
                            Some("user")
                        }
                        crate::antigravity_native::AntigravityDecodedStepKind::Assistant => {
                            Some("assistant")
                        }
                        _ => None,
                    };
                    if let Some(r_str) = role_opt {
                        let nt = s.text.trim();
                        if let Some(rel) = existing_turns[ex_pos..]
                            .iter()
                            .position(|(r, et)| r == r_str && et == nt)
                        {
                            ex_pos += rel + 1;
                            skip_indices.insert((s.step_idx, s.sub_idx));
                        } else {
                            break;
                        }
                    }
                }
                raw_steps
                    .into_iter()
                    .filter(|s| !skip_indices.contains(&(s.step_idx, s.sub_idx)))
                    .collect()
            }
        } else {
            raw_steps
        };

        if steps.is_empty() {
            if (upgrading_from_transcript || new_cursor > binding.ingest_byte_offset)
                && new_cursor > 0
            {
                let _ = self.conn.execute(
                    "UPDATE harness_session_bindings
                     SET native_locator = ?1,
                         ingest_byte_offset = ?2,
                         updated_at_ms = ?3
                     WHERE session_id = ?4 AND harness_id = ?5",
                    params![&locator, new_cursor as i64, now_ms, session_id, harness_id],
                );
            }
            let head_seq = self.session_head_sequence(session_id)?;
            return Ok(IngestReport {
                session_id: session_id.into(),
                harness_id: harness_id.into(),
                native_locator: locator,
                events_appended: 0,
                new_byte_offset: new_cursor,
                head_sequence: head_seq,
                echo_suppressed: false,
            });
        }
        let drafts = build_antigravity_conv_db_drafts(
            session_id,
            harness_id,
            native_conv_id,
            conv_db_path,
            steps,
            after_idx < 0 && existing_head_seq == 0,
            "1",
            now_ms,
        );
        if drafts.is_empty() {
            let head_seq = self.session_head_sequence(session_id)?;
            return Ok(IngestReport {
                session_id: session_id.into(),
                harness_id: harness_id.into(),
                native_locator: locator,
                events_appended: 0,
                new_byte_offset: new_cursor,
                head_sequence: head_seq,
                echo_suppressed: false,
            });
        }
        self.commit_ingested_drafts(
            session_id,
            harness_id,
            native_conv_id,
            &locator,
            new_cursor,
            drafts,
            lease_id,
            now_ms,
            probe,
        )
    }

    /// Dual-key verified incremental ingest for Claude Desktop (`claude-desktop` / `claude-desktop-3p-code`)
    /// from `claude-code-sessions/<org>/<user>/local_<uuid>.json` or direct `.jsonl`.
    #[allow(clippy::too_many_arguments)]
    pub fn ingest_claude_desktop_3p_code(
        &mut self,
        session_id: &str,
        harness_id: &str,
        native_session_id: &str,
        path: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        if path.extension().and_then(|e| e.to_str()) == Some("json") {
            let raw = fs::read_to_string(path)?;
            let meta_val: Value = serde_json::from_str(&raw)
                .map_err(|e| StoreError::State(format!("invalid 3P code index JSON: {e}")))?;
            let Some(obj) = meta_val.as_object() else {
                return Err(StoreError::State("3P code index must be object".into()));
            };
            let clean = sanitize_sidecar_map(obj);
            if let Some(mode) = clean.get("sessionMode").and_then(Value::as_str) {
                if mode != "code" {
                    return Err(StoreError::Conflict(format!(
                        "Claude Desktop 3P lane violation: expected 'code', got '{mode}'"
                    )));
                }
            }
            let cc_projects = infer_claude_projects_dir_from_3p_index(path).ok_or_else(|| {
                StoreError::NotFound(format!(
                    "cannot locate companion .claude/projects directory for 3P code index {}",
                    path.display()
                ))
            })?;
            let join_check = verify_desktop_3p_code_join_rs(path, &cc_projects)?;
            if !join_check.ok {
                return Err(StoreError::Conflict(format!(
                    "Claude Desktop 3P Code dual-key join failed ({}): expected {}",
                    join_check.reason.unwrap_or_default(),
                    join_check.transcript_path
                )));
            }
            let tp = PathBuf::from(&join_check.transcript_path);
            let locator = tp.to_string_lossy().into_owned();
            let file_len = fs::metadata(&tp)?.len();
            let echo_row: Option<(String, i64, i64)> = self
                .conn
                .query_row(
                    "SELECT content_sha256, projected_sequence, content_byte_len
                     FROM sync_echo_guards WHERE native_locator = ?1",
                    [&locator],
                    |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                )
                .optional()?;
            if let Some((guarded_sha, proj_seq, guarded_len)) = echo_row {
                if guarded_len == 0 || (guarded_len as u64) == file_len {
                    let (stream_sha, _) = streaming_file_sha256(&tp)?;
                    if stream_sha == guarded_sha {
                        return Ok(IngestReport {
                            session_id: session_id.into(),
                            harness_id: harness_id.into(),
                            native_locator: locator,
                            events_appended: 0,
                            new_byte_offset: file_len,
                            head_sequence: proj_seq.max(0) as u64,
                            echo_suppressed: true,
                        });
                    }
                }
            }

            let binding = match self.get_binding(session_id, harness_id)? {
                Some(b) => b,
                None => self.bind_harness_session(
                    session_id,
                    harness_id,
                    &join_check.cli_session_id,
                    &locator,
                    "cow_mirror",
                    now_ms,
                )?,
            };
            let mut start_offset = binding.ingest_byte_offset;
            if start_offset > file_len {
                start_offset = 0;
            }
            let (effective_start, delta_bytes, new_offset) = if file_len > start_offset {
                read_tail_chunk_from_offset(&tp, start_offset, MAX_INGEST_DELTA_BYTES)?
            } else {
                (start_offset, Vec::new(), start_offset)
            };
            if delta_bytes.is_empty() {
                if new_offset > start_offset {
                    let _ = self.conn.execute(
                        "UPDATE harness_session_bindings
                         SET native_locator = ?1,
                             ingest_byte_offset = ?2,
                             updated_at_ms = ?3
                         WHERE session_id = ?4 AND harness_id = ?5",
                        params![&locator, new_offset as i64, now_ms, session_id, harness_id],
                    );
                }
                let head_seq = self.session_head_sequence(session_id)?;
                return Ok(IngestReport {
                    session_id: session_id.into(),
                    harness_id: harness_id.into(),
                    native_locator: locator,
                    events_appended: 0,
                    new_byte_offset: new_offset,
                    head_sequence: head_seq,
                    echo_suppressed: false,
                });
            }
            let mut drafts = Vec::new();
            if effective_start == 0 {
                let mut mp = BTreeMap::new();
                mp.insert(
                    "source_harness".into(),
                    Value::String(harness_id.to_string()),
                );
                mp.insert("desktop_lane".into(), Value::String(harness_id.to_string()));
                if let Some(t) = clean
                    .get("title")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    mp.insert("title".into(), Value::String(t.to_string()));
                }
                if let Some(c) = clean
                    .get("cwd")
                    .or_else(|| clean.get("originCwd"))
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                {
                    mp.insert("cwd".into(), Value::String(c.to_string()));
                }
                drafts.push(EventDraft {
                    event_id: format!("c3pcode-{harness_id}-{session_id}-idxmeta"),
                    session_id: session_id.into(),
                    actor_id: format!("ingest:{harness_id}"),
                    fencing_token: "1".into(),
                    event_type: "session.created".into(),
                    recorded_at: epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc()),
                    payload: mp,
                });
            }
            let mut cc_drafts = parse_claude_code_lines(
                session_id,
                &delta_bytes,
                effective_start as usize,
                now_ms,
            )?;
            for d in &mut cc_drafts {
                d.payload.insert(
                    "source_harness".into(),
                    Value::String(harness_id.to_string()),
                );
                d.payload
                    .insert("desktop_lane".into(), Value::String(harness_id.to_string()));
            }
            drafts.extend(cc_drafts);
            return self.commit_ingested_drafts(
                session_id,
                harness_id,
                &join_check.cli_session_id,
                &locator,
                new_offset,
                drafts,
                lease_id,
                now_ms,
                probe,
            );
        }

        // Direct `.jsonl` path fallback
        let locator = path.to_string_lossy().into_owned();
        if !path.is_file() {
            return Err(StoreError::NotFound(format!(
                "transcript file missing: {locator}"
            )));
        }
        let file_len = fs::metadata(path)?.len();
        let echo_row: Option<(String, i64, i64)> = self
            .conn
            .query_row(
                "SELECT content_sha256, projected_sequence, content_byte_len
                 FROM sync_echo_guards WHERE native_locator = ?1",
                [&locator],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        if let Some((guarded_sha, proj_seq, guarded_len)) = echo_row {
            if guarded_len == 0 || (guarded_len as u64) == file_len {
                let (stream_sha, _) = streaming_file_sha256(path)?;
                if stream_sha == guarded_sha {
                    return Ok(IngestReport {
                        session_id: session_id.into(),
                        harness_id: harness_id.into(),
                        native_locator: locator,
                        events_appended: 0,
                        new_byte_offset: file_len,
                        head_sequence: proj_seq.max(0) as u64,
                        echo_suppressed: true,
                    });
                }
            }
        }
        let binding = match self.get_binding(session_id, harness_id)? {
            Some(b) => b,
            None => self.bind_harness_session(
                session_id,
                harness_id,
                native_session_id,
                &locator,
                "cow_mirror",
                now_ms,
            )?,
        };
        let mut start_offset = binding.ingest_byte_offset;
        if start_offset > file_len {
            start_offset = 0;
        }
        let (effective_start, delta_bytes, new_offset) = if file_len > start_offset {
            read_tail_chunk_from_offset(path, start_offset, MAX_INGEST_DELTA_BYTES)?
        } else {
            (start_offset, Vec::new(), start_offset)
        };
        if delta_bytes.is_empty() {
            if new_offset > start_offset {
                let _ = self.conn.execute(
                    "UPDATE harness_session_bindings
                     SET native_locator = ?1,
                         ingest_byte_offset = ?2,
                         updated_at_ms = ?3
                     WHERE session_id = ?4 AND harness_id = ?5",
                    params![&locator, new_offset as i64, now_ms, session_id, harness_id],
                );
            }
            let head_seq = self.session_head_sequence(session_id)?;
            return Ok(IngestReport {
                session_id: session_id.into(),
                harness_id: harness_id.into(),
                native_locator: locator,
                events_appended: 0,
                new_byte_offset: new_offset,
                head_sequence: head_seq,
                echo_suppressed: false,
            });
        }
        let mut drafts =
            parse_claude_code_lines(session_id, &delta_bytes, effective_start as usize, now_ms)?;
        for d in &mut drafts {
            d.payload.insert(
                "source_harness".into(),
                Value::String(harness_id.to_string()),
            );
            d.payload
                .insert("desktop_lane".into(), Value::String(harness_id.to_string()));
        }
        self.commit_ingested_drafts(
            session_id,
            harness_id,
            native_session_id,
            &locator,
            new_offset,
            drafts,
            lease_id,
            now_ms,
            probe,
        )
    }

    // ── Projections ──────────────────────────────────────────────────────────

    /// Project canonical session to Antigravity native 5-component format:
    /// 1. `~/.gemini/config/projects/<project_uuid>.json` (matched or created by `folderUri`);
    /// 2. `~/.gemini/antigravity/conversations/<conv_uuid>.db` (SQLite WAL with protobuf steps);
    /// 3. `~/.gemini/antigravity/conversation_summaries.db` (non-NULL `raw_summary` BLOB + FTS5);
    /// 4. `~/.gemini/antigravity/annotations/<conv_uuid>.pbtxt`;
    /// 5. `~/.gemini/antigravity/brain/<conv_uuid>/.system_generated/logs/transcript.jsonl` + `metadata.json`.
    pub fn project_to_antigravity(
        &mut self,
        session_id: &str,
        native_conv_id: &str,
        target_path: &Path,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        let head_seq = self.session_head_sequence(session_id)?;
        let meta = self.session_metadata(session_id)?;
        let sections = self.list_session_sections(session_id)?;
        let title = self
            .session_title(session_id)?
            .filter(|t| !t.trim().is_empty() && !t.starts_with("mesh-"))
            .unwrap_or_else(|| session_id.into());
        let raw_ws = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .filter(|s| !s.trim().is_empty() && s != ".")
            .unwrap_or_else(|| cwd.to_string());
        let ws = {
            let main_root = crate::adapters::resolve_git_worktree_main_root(&raw_ws);
            if !main_root.is_empty() {
                main_root
            } else {
                let c = canonicalize_workspace_cwd(&raw_ws);
                if c.is_empty() {
                    raw_ws
                } else {
                    c
                }
            }
        };
        let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());

        // Determine Antigravity root whether `target_path` points to `brain/<id>` or `conversations/<id>.db`
        let (ag_root_opt, conv_dir, transcript_path) =
            if target_path.extension().and_then(|e| e.to_str()) == Some("db") {
                let ag_root = target_path
                    .parent()
                    .and_then(|p| p.parent())
                    .map(Path::to_path_buf);
                let bdir = ag_root
                    .as_ref()
                    .map(|r| r.join("brain").join(native_conv_id))
                    .unwrap_or_else(|| target_path.with_extension(""));
                let (cdir, tpath) = resolve_antigravity_paths(&bdir);
                (ag_root, cdir, tpath)
            } else {
                let (cdir, tpath) = resolve_antigravity_paths(target_path);
                let ag_root = cdir
                    .parent()
                    .filter(|b| b.file_name().and_then(|n| n.to_str()) == Some("brain"))
                    .and_then(|b| b.parent())
                    .map(Path::to_path_buf);
                (ag_root, cdir, tpath)
            };

        let ag_summaries_db = ag_root_opt
            .as_ref()
            .map(|r| r.join("conversation_summaries.db"))
            .filter(|p| p.is_file());

        // Pre-flight active-run guard if Antigravity's `conversation_summaries.db` already exists:
        // NEVER overwrite a conversation that Antigravity reports as RUNNING or non-idle!
        if let Some(ref db_path) = ag_summaries_db {
            if let Ok(ro) = Connection::open_with_flags(
                db_path,
                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
            ) {
                let _ = ro.busy_timeout(std::time::Duration::from_millis(1_000));
                if let Ok(Some((status, not_idle))) = ro
                    .query_row::<(String, i64), _, _>(
                        "SELECT COALESCE(status, ''), COALESCE(not_fully_idle, 0)
                         FROM conversation_summaries WHERE conversation_id = ?1",
                        [native_conv_id],
                        |r| Ok((r.get(0)?, r.get(1)?)),
                    )
                    .optional()
                {
                    if status == "CASCADE_RUN_STATUS_RUNNING" || not_idle != 0 {
                        return Err(StoreError::Conflict(format!(
                            "refusing live projection into Antigravity conversation '{native_conv_id}' while status='{status}' (not_fully_idle={not_idle})"
                        )));
                    }
                }
            }
        }

        // Fast O(delta) incremental append cursor for Antigravity `.db` + `transcript.jsonl`:
        // loads ONLY events after `inc.last_seq` (4 KB instead of 21 MB!) and appends only new
        // protobuf step rows instead of rewriting thousands of steps on every watch tick!
        #[derive(serde::Serialize, serde::Deserialize)]
        struct AntigravityIncCursor {
            last_seq: u64,
            last_step_idx: i64,
            last_user_idx: i64,
            last_user_ms: i64,
            transcript_len: u64,
            traj_id: String,
            title: String,
            folder_uri: String,
            project_id: String,
            created_ms: i64,
        }
        let inc_key_opt = ag_root_opt.as_ref().map(|r| {
            format!(
                "inc:ag:{}",
                r.join("conversations")
                    .join(format!("{native_conv_id}.db"))
                    .display()
            )
        });
        let inc_fast: Option<(AntigravityIncCursor, Vec<crate::SessionEvent>)> = inc_key_opt
            .as_deref()
            .and_then(|k| self.get_coordinator_meta_text(k).ok().flatten())
            .and_then(|raw| serde_json::from_str::<AntigravityIncCursor>(&raw).ok())
            .filter(|inc| {
                if inc.last_seq == 0 || inc.last_seq >= head_seq || inc.last_step_idx < 0 {
                    return false;
                }
                let Some(ref ag_root) = ag_root_opt else {
                    return false;
                };
                let cdb = ag_root
                    .join("conversations")
                    .join(format!("{native_conv_id}.db"));
                if !cdb.is_file() || !transcript_path.is_file() {
                    return false;
                }
                let tlen_ok = fs::metadata(&transcript_path)
                    .map(|m| m.len() == inc.transcript_len)
                    .unwrap_or(false);
                if !tlen_ok {
                    return false;
                }
                Connection::open_with_flags(
                    &cdb,
                    OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                )
                .ok()
                .and_then(|ro| {
                    let _ = ro.busy_timeout(std::time::Duration::from_millis(400));
                    ro.query_row("SELECT COALESCE(MAX(idx), -1) FROM steps", [], |r| {
                        r.get::<_, i64>(0)
                    })
                    .ok()
                })
                .map(|m| m == inc.last_step_idx)
                .unwrap_or(false)
            })
            .and_then(|inc| {
                let delta = self.list_session_since(session_id, inc.last_seq).ok()?;
                Some((inc, delta))
            });

        // Non-destructive in-place continuation watermark: if `conversations/<uuid>.db` ALREADY
        // existed with native steps before Nexus ever projected to it, record its immutable
        // `base_max_idx` once in `coordinator_meta` and ALWAYS preserve steps `0..=base_max_idx`
        // verbatim while appending only continuation turns at `base_max_idx + 1..`!
        #[derive(serde::Serialize, serde::Deserialize)]
        struct AntigravityPreserveBase {
            base_max_idx: i64,
            base_canonical_seq: u64,
            traj_id: String,
            title: String,
            folder_uri: String,
            project_id: String,
            created_ms: i64,
            transcript_base_len: u64,
        }
        let (preserve_base, render_events, created_ms, inc_cursor_opt): (
            Option<AntigravityPreserveBase>,
            Vec<crate::SessionEvent>,
            i64,
            Option<AntigravityIncCursor>,
        ) = if let Some((inc, delta)) = inc_fast {
            let cms = inc.created_ms;
            let pb = AntigravityPreserveBase {
                base_max_idx: inc.last_step_idx,
                base_canonical_seq: inc.last_seq,
                traj_id: inc.traj_id.clone(),
                title: inc.title.clone(),
                folder_uri: inc.folder_uri.clone(),
                project_id: inc.project_id.clone(),
                created_ms: inc.created_ms,
                transcript_base_len: inc.transcript_len,
            };
            (Some(pb), delta, cms, Some(inc))
        } else {
            let events = self.list_session_unchecked_fast(session_id)?;
            let cms = events
                .first()
                .and_then(|e| rfc3339_to_epoch_ms(&e.recorded_at).ok())
                .unwrap_or(now_ms);
            let pb: Option<AntigravityPreserveBase> = if let Some(ref ag_root) = ag_root_opt {
                let conv_db_path = ag_root
                    .join("conversations")
                    .join(format!("{native_conv_id}.db"));
                let preserve_key = format!("preserve:ag:{}", conv_db_path.display());
                match self.get_coordinator_meta_text(&preserve_key)? {
                    Some(raw) if raw == "none" => None,
                    Some(raw) => serde_json::from_str::<AntigravityPreserveBase>(&raw).ok(),
                    None => {
                        let mut detected: Option<AntigravityPreserveBase> = None;
                        if conv_db_path.is_file() {
                            if let Ok(ro) = Connection::open_with_flags(
                                &conv_db_path,
                                OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                            ) {
                                let _ = ro.busy_timeout(std::time::Duration::from_millis(500));
                                let max_idx: i64 = ro
                                    .query_row(
                                        "SELECT COALESCE(MAX(idx), -1) FROM steps",
                                        [],
                                        |r| r.get(0),
                                    )
                                    .unwrap_or(-1);
                                if max_idx >= 0 {
                                    let orig_traj_id: String = ro
                                        .query_row(
                                            "SELECT trajectory_id FROM trajectory_meta LIMIT 1",
                                            [],
                                            |r| r.get(0),
                                        )
                                        .optional()
                                        .ok()
                                        .flatten()
                                        .filter(|s: &String| !s.trim().is_empty())
                                        .unwrap_or_else(|| {
                                            crate::adapters::deterministic_uuid_v4(&format!(
                                                "ag-traj:{native_conv_id}"
                                            ))
                                        });
                                    let (orig_title, orig_uri, orig_pid) = ag_summaries_db
                                        .as_ref()
                                        .and_then(|sdb| {
                                            Connection::open_with_flags(
                                                sdb,
                                                OpenFlags::SQLITE_OPEN_READ_ONLY
                                                    | OpenFlags::SQLITE_OPEN_NO_MUTEX,
                                            )
                                            .ok()
                                        })
                                        .and_then(|sro| {
                                            let _ = sro
                                                .busy_timeout(std::time::Duration::from_millis(500));
                                            sro.query_row::<(String, String, String), _, _>(
                                                "SELECT COALESCE(title, ''), COALESCE(workspace_uris, ''), COALESCE(project_id, '')
                                                 FROM conversation_summaries WHERE conversation_id = ?1",
                                                [native_conv_id],
                                                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
                                            )
                                            .optional()
                                            .ok()
                                            .flatten()
                                        })
                                        .map(|(ot, ouris, opid)| {
                                            let first_uri =
                                                serde_json::from_str::<Vec<String>>(&ouris)
                                                    .ok()
                                                    .and_then(|v| v.into_iter().next())
                                                    .unwrap_or_default();
                                            (ot, first_uri, opid)
                                        })
                                        .unwrap_or_default();
                                    let t_base_len = fs::metadata(&transcript_path)
                                        .map(|m| m.len())
                                        .unwrap_or(0);
                                    let base_seq = self
                                        .get_binding(session_id, "antigravity")?
                                        .map(|b| b.projected_sequence)
                                        .unwrap_or(0);
                                    detected = Some(AntigravityPreserveBase {
                                        base_max_idx: max_idx,
                                        base_canonical_seq: base_seq,
                                        traj_id: orig_traj_id,
                                        title: orig_title,
                                        folder_uri: orig_uri,
                                        project_id: orig_pid,
                                        created_ms: cms,
                                        transcript_base_len: t_base_len,
                                    });
                                }
                            }
                        }
                        if let Some(ref b) = detected {
                            if let Ok(encoded) = serde_json::to_string(b) {
                                let _ = self.set_coordinator_meta_text(&preserve_key, &encoded);
                            }
                        } else {
                            let _ = self.set_coordinator_meta_text(&preserve_key, "none");
                        }
                        detected
                    }
                }
            } else {
                None
            };
            let re: Vec<crate::SessionEvent> = if let Some(ref base) = pb {
                events
                    .into_iter()
                    .filter(|e| e.sequence > base.base_canonical_seq)
                    .collect()
            } else {
                events
            };
            (pb, re, cms, None)
        };

        // Build full-fidelity chronological Antigravity 2.x steps (USER_INPUT 14,
        // PLANNER_RESPONSE 15 with thinking + commentary/final text + toolCalls, and
        // GENERIC_TOOL 132 with command execution / arguments / exit codes / outputs!).
        use crate::antigravity_native::{
            AntigravityToolCallSpec, AntigravityWriteGenericTool, AntigravityWriteStep,
        };
        let mut results_by_cid: HashMap<String, Vec<&crate::SessionEvent>> = HashMap::new();
        for ev in &render_events {
            if ev.event_type == "message.appended"
                && ev.payload.get("role").and_then(Value::as_str) == Some("tool_result")
            {
                if let Some(cid) = ev.payload.get("call_id").and_then(Value::as_str) {
                    if !cid.is_empty() {
                        results_by_cid.entry(cid.to_string()).or_default().push(ev);
                    }
                }
            }
        }
        let mut consumed_result_seqs: std::collections::HashSet<u64> =
            std::collections::HashSet::new();
        let mut write_steps: Vec<AntigravityWriteStep> = Vec::new();
        let mut pending_thinking: Vec<String> = Vec::new();
        let mut pending_text: Vec<String> = Vec::new();
        let mut pending_phase: u64 = 2;
        let mut pending_ts: Option<String> = None;
        let mut pending_tcs: Vec<AntigravityToolCallSpec> = Vec::new();
        let mut pending_tools: Vec<AntigravityWriteGenericTool> = Vec::new();

        let flush_planner =
            |write_steps: &mut Vec<AntigravityWriteStep>,
             pending_thinking: &mut Vec<String>,
             pending_text: &mut Vec<String>,
             pending_phase: &mut u64,
             pending_ts: &mut Option<String>,
             pending_tcs: &mut Vec<AntigravityToolCallSpec>,
             pending_tools: &mut Vec<AntigravityWriteGenericTool>| {
                if pending_thinking.is_empty() && pending_text.is_empty() && pending_tcs.is_empty()
                {
                    return;
                }
                let txt = pending_text.join("\n\n");
                let th = if pending_thinking.is_empty() {
                    None
                } else {
                    Some(pending_thinking.join("\n\n"))
                };
                let ts = pending_ts.take().unwrap_or_else(now_rfc3339_utc);
                let tcs = std::mem::take(pending_tcs);
                let tools = std::mem::take(pending_tools);
                let phase = if !tcs.is_empty() { 2 } else { *pending_phase };
                write_steps.push(AntigravityWriteStep::PlannerResponse {
                    text: txt,
                    thinking: th,
                    tool_calls: tcs,
                    phase_code: phase,
                    timestamp: ts,
                });
                for gtool in tools {
                    write_steps.push(AntigravityWriteStep::GenericTool(gtool));
                }
                pending_thinking.clear();
                pending_text.clear();
                *pending_phase = 2;
            };

        for ev in &render_events {
            if ev.event_type != "message.appended" {
                continue;
            }
            let role = ev.payload.get("role").and_then(Value::as_str).unwrap_or("");
            match role {
                "user" => {
                    let txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    if txt.trim().is_empty() {
                        continue;
                    }
                    flush_planner(
                        &mut write_steps,
                        &mut pending_thinking,
                        &mut pending_text,
                        &mut pending_phase,
                        &mut pending_ts,
                        &mut pending_tcs,
                        &mut pending_tools,
                    );
                    write_steps.push(AntigravityWriteStep::UserInput {
                        text: txt.to_string(),
                        timestamp: ev.recorded_at.clone(),
                    });
                }
                "thinking" => {
                    let txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    if txt.trim().is_empty() {
                        continue;
                    }
                    if !pending_tcs.is_empty() {
                        flush_planner(
                            &mut write_steps,
                            &mut pending_thinking,
                            &mut pending_text,
                            &mut pending_phase,
                            &mut pending_ts,
                            &mut pending_tcs,
                            &mut pending_tools,
                        );
                    }
                    if pending_ts.is_none() {
                        pending_ts = Some(ev.recorded_at.clone());
                    }
                    pending_thinking.push(txt.to_string());
                }
                "assistant" => {
                    let txt = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                    if txt.trim().is_empty() {
                        continue;
                    }
                    if !pending_tcs.is_empty() {
                        flush_planner(
                            &mut write_steps,
                            &mut pending_thinking,
                            &mut pending_text,
                            &mut pending_phase,
                            &mut pending_ts,
                            &mut pending_tcs,
                            &mut pending_tools,
                        );
                    }
                    let ph = match ev.payload.get("phase").and_then(Value::as_str) {
                        Some("commentary") => 1,
                        _ => 2,
                    };
                    if pending_ts.is_none() {
                        pending_ts = Some(ev.recorded_at.clone());
                    }
                    pending_phase = ph;
                    pending_text.push(txt.to_string());
                }
                "tool_call" => {
                    let cid = ev
                        .payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("ag-call-{}", ev.sequence));
                    let tname = ev
                        .payload
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let args_json = ev
                        .payload
                        .get("arguments_json")
                        .and_then(Value::as_str)
                        .unwrap_or("{}")
                        .to_string();
                    let matched_res = results_by_cid.get(&cid).and_then(|v| {
                        v.iter()
                            .copied()
                            .find(|r| !consumed_result_seqs.contains(&r.sequence))
                    });
                    let (
                        output,
                        exit_code,
                        is_error,
                        res_cmd,
                        res_cwd,
                        res_sum,
                        res_v,
                        res_i,
                        res_c,
                        res_ts,
                    ) = if let Some(res_ev) = matched_res {
                        consumed_result_seqs.insert(res_ev.sequence);
                        (
                            res_ev
                                .payload
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .to_string(),
                            res_ev.payload.get("exit_code").and_then(Value::as_i64),
                            res_ev
                                .payload
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            res_ev
                                .payload
                                .get("command")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            res_ev
                                .payload
                                .get("cwd")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            res_ev
                                .payload
                                .get("summary")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            res_ev
                                .payload
                                .get("verb")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            res_ev
                                .payload
                                .get("icon")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            res_ev
                                .payload
                                .get("category")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            res_ev.recorded_at.clone(),
                        )
                    } else {
                        (
                            String::new(),
                            None,
                            false,
                            None,
                            None,
                            None,
                            None,
                            None,
                            None,
                            ev.recorded_at.clone(),
                        )
                    };
                    let cmd = res_cmd.or_else(|| {
                        ev.payload
                            .get("command")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    });
                    let cw = res_cwd.or_else(|| {
                        ev.payload
                            .get("cwd")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    });
                    let summ = res_sum.or_else(|| {
                        ev.payload
                            .get("summary")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    });
                    let vb = res_v.or_else(|| {
                        ev.payload
                            .get("verb")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    });
                    let ic = res_i.or_else(|| {
                        ev.payload
                            .get("icon")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    });
                    let ct = res_c.or_else(|| {
                        ev.payload
                            .get("category")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                    });

                    if pending_ts.is_none() {
                        pending_ts = Some(ev.recorded_at.clone());
                    }
                    pending_tcs.push(AntigravityToolCallSpec {
                        call_id: cid.clone(),
                        tool_name: tname.clone(),
                        arguments_json: args_json.clone(),
                    });
                    pending_tools.push(AntigravityWriteGenericTool {
                        call_id: cid,
                        tool_name: tname,
                        arguments_json: args_json,
                        output,
                        command: cmd,
                        cwd: cw,
                        exit_code,
                        is_error,
                        summary: summ,
                        verb: vb,
                        icon: ic,
                        category: ct,
                        timestamp: res_ts,
                    });
                }
                "tool_result" => {
                    if consumed_result_seqs.contains(&ev.sequence) {
                        continue;
                    }
                    consumed_result_seqs.insert(ev.sequence);
                    flush_planner(
                        &mut write_steps,
                        &mut pending_thinking,
                        &mut pending_text,
                        &mut pending_phase,
                        &mut pending_ts,
                        &mut pending_tcs,
                        &mut pending_tools,
                    );
                    let cid = ev
                        .payload
                        .get("call_id")
                        .and_then(Value::as_str)
                        .filter(|s| !s.is_empty())
                        .map(ToString::to_string)
                        .unwrap_or_else(|| format!("ag-res-{}", ev.sequence));
                    let tname = ev
                        .payload
                        .get("tool_name")
                        .and_then(Value::as_str)
                        .unwrap_or("tool")
                        .to_string();
                    let out = ev
                        .payload
                        .get("text")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .to_string();
                    write_steps.push(AntigravityWriteStep::GenericTool(
                        AntigravityWriteGenericTool {
                            call_id: cid,
                            tool_name: tname,
                            arguments_json: "{}".into(),
                            output: out,
                            command: ev
                                .payload
                                .get("command")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            cwd: ev
                                .payload
                                .get("cwd")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            exit_code: ev.payload.get("exit_code").and_then(Value::as_i64),
                            is_error: ev
                                .payload
                                .get("is_error")
                                .and_then(Value::as_bool)
                                .unwrap_or(false),
                            summary: ev
                                .payload
                                .get("summary")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            verb: ev
                                .payload
                                .get("verb")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            icon: ev
                                .payload
                                .get("icon")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            category: ev
                                .payload
                                .get("category")
                                .and_then(Value::as_str)
                                .map(ToString::to_string),
                            timestamp: ev.recorded_at.clone(),
                        },
                    ));
                }
                _ => {}
            }
        }
        flush_planner(
            &mut write_steps,
            &mut pending_thinking,
            &mut pending_text,
            &mut pending_phase,
            &mut pending_ts,
            &mut pending_tcs,
            &mut pending_tools,
        );

        let (turns, merged_count) = coalesce_turns_from_events(&render_events);
        let turn_tuples: Vec<(String, String, String)> = turns
            .iter()
            .map(|t| (t.role.clone(), t.text.clone(), t.timestamp.clone()))
            .collect();
        let preview_text = turns
            .last()
            .map(|t| t.text.chars().take(160).collect::<String>())
            .unwrap_or_default();
        let rel_last_user_idx = write_steps
            .iter()
            .enumerate()
            .rev()
            .find(|(_, s)| matches!(s, AntigravityWriteStep::UserInput { .. }))
            .map(|(i, _)| i as i64)
            .unwrap_or(-1);
        let last_user_idx = if let Some(ref base) = preserve_base {
            if rel_last_user_idx >= 0 {
                base.base_max_idx + 1 + rel_last_user_idx
            } else {
                base.base_max_idx
            }
        } else {
            rel_last_user_idx
        };
        let last_user_ms = write_steps
            .iter()
            .rev()
            .find_map(|s| match s {
                AntigravityWriteStep::UserInput { timestamp, .. } => {
                    rfc3339_to_epoch_ms(timestamp).ok()
                }
                _ => None,
            })
            .unwrap_or(now_ms);
        let step_idx_offset = preserve_base
            .as_ref()
            .map(|b| (b.base_max_idx + 1).max(0) as usize)
            .unwrap_or(0);

        let mut lines = Vec::with_capacity(write_steps.len());
        for (idx, step) in write_steps.iter().enumerate() {
            let rec = match step {
                AntigravityWriteStep::UserInput { text, timestamp } => json!({
                    "step_index": step_idx_offset + idx,
                    "type": "USER_INPUT",
                    "created_at": timestamp,
                    "source": "user",
                    "status": "DONE",
                    "content": format!("<USER_REQUEST>\n{text}\n</USER_REQUEST>")
                }),
                AntigravityWriteStep::PlannerResponse {
                    text,
                    thinking,
                    tool_calls,
                    timestamp,
                    ..
                } => {
                    let tcs_json: Vec<Value> = tool_calls
                        .iter()
                        .map(|tc| {
                            json!({
                                "id": tc.call_id,
                                "name": tc.tool_name,
                                "arguments": tc.arguments_json
                            })
                        })
                        .collect();
                    json!({
                        "step_index": step_idx_offset + idx,
                        "type": "PLANNER_RESPONSE",
                        "created_at": timestamp,
                        "source": "planner",
                        "status": "DONE",
                        "content": text,
                        "thinking": thinking,
                        "tool_calls": tcs_json
                    })
                }
                AntigravityWriteStep::GenericTool(tool) => json!({
                    "step_index": step_idx_offset + idx,
                    "type": "TOOL_EXECUTION",
                    "created_at": tool.timestamp,
                    "source": "tool",
                    "status": if tool.is_error { "ERROR" } else { "DONE" },
                    "call_id": tool.call_id,
                    "tool_name": tool.tool_name,
                    "arguments": tool.arguments_json,
                    "command": tool.command,
                    "exit_code": tool.exit_code,
                    "output": tool.output
                }),
            };
            lines.push(serde_json::to_string(&rec).unwrap());
        }

        let mut delta_transcript_bytes = if lines.is_empty() {
            Vec::new()
        } else {
            let mut b = lines.join("\n").into_bytes();
            b.push(b'\n');
            b
        };
        let (transcript_written_len, digest) = if inc_cursor_opt.is_some() {
            if !delta_transcript_bytes.is_empty() {
                use std::io::Write;
                let mut f = fs::OpenOptions::new().append(true).open(&transcript_path)?;
                f.write_all(&delta_transcript_bytes)?;
                f.sync_all()?;
            }
            let (d, total_len) = crate::adapters::streaming_file_sha256(&transcript_path)?;
            (total_len, d)
        } else if let Some(ref base) = preserve_base {
            if base.transcript_base_len > 0 && transcript_path.is_file() {
                let (total_len, d) = crate::adapters::atomic_write_prefix_plus_delta(
                    &transcript_path,
                    base.transcript_base_len,
                    &delta_transcript_bytes,
                )?;
                (total_len, d)
            } else {
                if delta_transcript_bytes.is_empty() {
                    delta_transcript_bytes.push(b'\n');
                }
                atomic_write_private(&transcript_path, &delta_transcript_bytes)?;
                (
                    delta_transcript_bytes.len() as u64,
                    sha256_hex(&delta_transcript_bytes),
                )
            }
        } else {
            if delta_transcript_bytes.is_empty() {
                delta_transcript_bytes.push(b'\n');
            }
            atomic_write_private(&transcript_path, &delta_transcript_bytes)?;
            (
                delta_transcript_bytes.len() as u64,
                sha256_hex(&delta_transcript_bytes),
            )
        };

        // Resolve/register native Antigravity project under `<gemini_home>/config/projects/<uuid>.json`
        let folder_uri = preserve_base
            .as_ref()
            .filter(|b| !b.folder_uri.is_empty())
            .map(|b| b.folder_uri.clone())
            .unwrap_or_else(|| crate::antigravity_native::encode_antigravity_file_uri(&ws));
        let gemini_home_opt = ag_root_opt
            .as_ref()
            .and_then(|r| r.parent())
            .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some(".gemini"))
            .map(Path::to_path_buf);
        let (resolved_proj_id, ag_proj_name) = if let Some(ref gh) = gemini_home_opt {
            crate::antigravity_native::resolve_or_register_antigravity_project(
                gh,
                &ws,
                native_conv_id,
                now_ms,
            )?
        } else {
            (
                meta.as_ref()
                    .and_then(|m| m.project_id.clone())
                    .filter(|s| s != "default")
                    .unwrap_or_default(),
                String::new(),
            )
        };
        let ag_proj_id = preserve_base
            .as_ref()
            .filter(|b| !b.project_id.is_empty())
            .map(|b| b.project_id.clone())
            .unwrap_or(resolved_proj_id);
        let effective_title = preserve_base
            .as_ref()
            .filter(|b| !b.title.is_empty())
            .map(|b| b.title.clone())
            .unwrap_or_else(|| title.clone());

        let first_sec = sections.first();
        let meta_json = json!({
            "conversation_id": native_conv_id,
            "title": effective_title,
            "workspace": ws,
            "project_id": if ag_proj_id.is_empty() { Value::Null } else { Value::String(ag_proj_id.clone()) },
            "section_id": first_sec.map(|(id, _)| id),
            "section_name": first_sec.map(|(_, name)| name),
            "parent_session_id": meta.as_ref().and_then(|m| m.parent_session_id.clone()),
            "imported_from": format!("nexus-memory:v2:{session_id}"),
            "created_at": now_iso
        });
        let mut meta_bytes = serde_json::to_vec_pretty(&meta_json).unwrap();
        meta_bytes.push(b'\n');
        atomic_write_private(&conv_dir.join("metadata.json"), &meta_bytes)?;

        // Write native Antigravity `conversations/<uuid>.db`, `annotations/<uuid>.pbtxt`,
        // AND `conversation_summaries.db` (with authentic non-NULL `raw_summary` protobuf BLOB + FTS5)!
        let preserve_max_idx_opt = preserve_base.as_ref().map(|b| b.base_max_idx);
        let total_step_count = preserve_max_idx_opt
            .map(|m| (m + 1).max(0) as u64)
            .unwrap_or(0)
            + (write_steps.len() as u64);
        if let Some(ref ag_root) = ag_root_opt {
            let traj_id = preserve_base
                .as_ref()
                .filter(|b| !b.traj_id.is_empty())
                .map(|b| b.traj_id.clone())
                .unwrap_or_else(|| {
                    crate::adapters::deterministic_uuid_v4(&format!("ag-traj:{native_conv_id}"))
                });
            let eff_created_ms = preserve_base
                .as_ref()
                .map(|b| b.created_ms)
                .unwrap_or(created_ms);
            let conv_db_path = ag_root
                .join("conversations")
                .join(format!("{native_conv_id}.db"));
            let traj_meta_blob =
                crate::antigravity_native::write_antigravity_conv_db_steps_with_preserve(
                    &conv_db_path,
                    native_conv_id,
                    &traj_id,
                    &ag_proj_id,
                    &folder_uri,
                    &write_steps,
                    eff_created_ms,
                    now_ms,
                    preserve_max_idx_opt,
                )?;
            // P1-6: resolve & upsert `config.json::conversationGroups.groups` FIRST so the exact
            // matched/created native group UUID (`eff_group_id`) is written identically into
            // `config.json`, `annotations/<cid>.pbtxt`, AND `conversation_summaries.db::group_id`!
            let eff_group_id: Option<String> =
                if let (Some(ref gh), Some((sec_id, sec_name))) = (&gemini_home_opt, first_sec) {
                    if !sec_id.trim().is_empty()
                        && !sec_name.trim().is_empty()
                        && !crate::adapters::is_valid_uuid(sec_name.trim())
                    {
                        crate::antigravity_native::upsert_antigravity_conversation_group_member(
                            gh,
                            sec_id,
                            sec_name,
                            native_conv_id,
                        )?
                        .or_else(|| Some(sec_id.clone()))
                    } else {
                        None
                    }
                } else {
                    first_sec
                        .filter(|(_, name)| {
                            !name.trim().is_empty() && !crate::adapters::is_valid_uuid(name.trim())
                        })
                        .map(|(id, _)| id.clone())
                };
            crate::antigravity_native::write_antigravity_annotation_with_meta(
                ag_root,
                native_conv_id,
                &effective_title,
                (!ag_proj_id.is_empty()).then_some(ag_proj_id.as_str()),
                eff_group_id.as_deref(),
                first_sec.map(|(_, name)| name.as_str()),
                now_ms,
            )?;

            if let Some(ref db_path) = ag_summaries_db {
                let raw_summary = crate::antigravity_native::encode_raw_summary_blob(
                    &effective_title,
                    total_step_count,
                    eff_created_ms,
                    now_ms,
                    last_user_ms,
                    last_user_idx,
                    &traj_id,
                    &folder_uri,
                    &traj_meta_blob,
                );
                let parent_id_str = meta
                    .as_ref()
                    .and_then(|m| m.parent_session_id.as_deref())
                    .unwrap_or("");
                let group_id_str = eff_group_id.as_deref().unwrap_or("");
                crate::antigravity_native::upsert_antigravity_summary_and_fts_with_preserve(
                    db_path,
                    native_conv_id,
                    &effective_title,
                    &preview_text,
                    &folder_uri,
                    &ws,
                    &ag_proj_id,
                    &ag_proj_name,
                    parent_id_str,
                    group_id_str,
                    &turn_tuples,
                    last_user_idx,
                    last_user_ms,
                    now_ms,
                    &raw_summary,
                    preserve_max_idx_opt,
                )?;
                crate::antigravity_native::upsert_agyhub_summaries_proto(
                    ag_root,
                    native_conv_id,
                    &raw_summary,
                )?;
            }
            if let Some(ref ik) = inc_key_opt {
                if total_step_count > 0 {
                    let eff_last_user_idx = if rel_last_user_idx >= 0 {
                        last_user_idx
                    } else if let Some(ref prev_inc) = inc_cursor_opt {
                        prev_inc.last_user_idx
                    } else {
                        last_user_idx
                    };
                    let eff_last_user_ms = if rel_last_user_idx >= 0 {
                        last_user_ms
                    } else if let Some(ref prev_inc) = inc_cursor_opt {
                        prev_inc.last_user_ms
                    } else {
                        last_user_ms
                    };
                    let new_inc = AntigravityIncCursor {
                        last_seq: head_seq,
                        last_step_idx: (total_step_count as i64) - 1,
                        last_user_idx: eff_last_user_idx,
                        last_user_ms: eff_last_user_ms,
                        transcript_len: transcript_written_len,
                        traj_id: traj_id.clone(),
                        title: effective_title.clone(),
                        folder_uri: folder_uri.clone(),
                        project_id: ag_proj_id.clone(),
                        created_ms: eff_created_ms,
                    };
                    if let Ok(enc) = serde_json::to_string(&new_inc) {
                        let _ = self.set_coordinator_meta_text(ik, &enc);
                    }
                }
            }
        }

        let projected_conv_db = ag_root_opt
            .as_ref()
            .map(|r| r.join("conversations").join(format!("{native_conv_id}.db")))
            .filter(|p| p.is_file());
        let (locator, ingest_cursor) =
            if target_path.extension().and_then(|e| e.to_str()) == Some("db") {
                (target_path.to_string_lossy().into_owned(), total_step_count)
            } else if let Some(ref cdb) = projected_conv_db {
                // Antigravity 2.x writes all new user/assistant turns into `conversations/<uuid>.db`
                // (not `brain/.../transcript.jsonl`), so bind `.db` for true bidirectional tailing!
                (cdb.to_string_lossy().into_owned(), total_step_count)
            } else {
                (
                    transcript_path.to_string_lossy().into_owned(),
                    transcript_written_len,
                )
            };
        self.record_projection_state(
            session_id,
            "antigravity",
            native_conv_id,
            &locator,
            ingest_cursor,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: "antigravity".into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes: transcript_written_len as usize,
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }

    /// Project canonical session to Pi v3 `.jsonl` (preserving multi-branch tree-DAG `id`/`parentId` when present!).
    pub fn project_to_pi(
        &mut self,
        session_id: &str,
        native_session_id: &str,
        target_path: &Path,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        let events = self.list_session(session_id)?;
        let head_seq = events.last().map(|e| e.sequence).unwrap_or(0);
        let meta = self.session_metadata(session_id)?;
        let title = meta
            .as_ref()
            .map(|m| m.title.clone())
            .unwrap_or_else(|| session_id.into());
        let ws = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .unwrap_or_else(|| cwd.to_string());
        let parent_session = meta.as_ref().and_then(|m| m.parent_session_id.clone());
        let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());

        let mut lines = vec![serde_json::to_string(&json!({
            "type": "session",
            "version": 3,
            "id": native_session_id,
            "timestamp": now_iso,
            "cwd": ws,
            "name": title,
            "parentSession": parent_session
        }))
        .unwrap()];

        let msg_events: Vec<_> = events
            .iter()
            .filter(|e| e.event_type == "message.appended")
            .collect();
        let has_dag_nodes = !msg_events.is_empty()
            && msg_events
                .iter()
                .all(|e| e.payload.get("node_id").and_then(Value::as_str).is_some());

        let mut merged_count = 0usize;
        if has_dag_nodes {
            let valid_ids: HashSet<String> = msg_events
                .iter()
                .filter_map(|e| e.payload.get("node_id").and_then(Value::as_str))
                .map(ToString::to_string)
                .collect();
            for ev in msg_events {
                let nid = ev.payload.get("node_id").and_then(Value::as_str).unwrap();
                let pid = ev
                    .payload
                    .get("parent_node_id")
                    .and_then(Value::as_str)
                    .filter(|p| valid_ids.contains(*p));
                let entry_kind = ev
                    .payload
                    .get("pi_entry_type")
                    .and_then(Value::as_str)
                    .unwrap_or("message");
                let role = ev
                    .payload
                    .get("role")
                    .and_then(Value::as_str)
                    .unwrap_or("user");
                let text = ev.payload.get("text").and_then(Value::as_str).unwrap_or("");
                let msg_ts_ms = rfc3339_to_epoch_ms(&ev.recorded_at).unwrap_or(now_ms);
                let rec = if entry_kind == "compaction" || entry_kind == "branch_summary" {
                    json!({
                        "type": entry_kind,
                        "id": nid,
                        "parentId": pid,
                        "timestamp": ev.recorded_at,
                        "summary": text
                    })
                } else if role == "assistant" {
                    json!({
                        "type": "message",
                        "id": nid,
                        "parentId": pid,
                        "timestamp": ev.recorded_at,
                        "message": {
                            "role": "assistant",
                            "content": [{"type": "text", "text": text}],
                            "api": "openai-completions",
                            "provider": "nexus",
                            "model": "synced",
                            "usage": {
                                "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                                "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
                            },
                            "stopReason": "stop",
                            "timestamp": msg_ts_ms
                        }
                    })
                } else {
                    json!({
                        "type": "message",
                        "id": nid,
                        "parentId": pid,
                        "timestamp": ev.recorded_at,
                        "message": {
                            "role": role,
                            "content": [{"type": "text", "text": text}],
                            "timestamp": msg_ts_ms
                        }
                    })
                };
                lines.push(serde_json::to_string(&rec).unwrap());
            }
        } else {
            let (turns, merged) = coalesce_turns_from_events(&events);
            merged_count = merged;
            let mut prev_id: Option<String> = None;
            for (idx, turn) in turns.into_iter().enumerate() {
                let nid = format!("{native_session_id}-n-{}", idx + 1);
                let msg_ts_ms = rfc3339_to_epoch_ms(&turn.timestamp).unwrap_or(now_ms);
                let msg_obj = if turn.role == "assistant" {
                    json!({
                        "role": "assistant",
                        "content": [{"type": "text", "text": turn.text}],
                        "api": "openai-completions",
                        "provider": "nexus",
                        "model": "synced",
                        "usage": {
                            "input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "totalTokens": 0,
                            "cost": {"input": 0, "output": 0, "cacheRead": 0, "cacheWrite": 0, "total": 0}
                        },
                        "stopReason": "stop",
                        "timestamp": msg_ts_ms
                    })
                } else {
                    json!({
                        "role": turn.role,
                        "content": [{"type": "text", "text": turn.text}],
                        "timestamp": msg_ts_ms
                    })
                };
                let rec = json!({
                    "type": "message",
                    "id": nid,
                    "parentId": prev_id,
                    "timestamp": turn.timestamp,
                    "message": msg_obj
                });
                lines.push(serde_json::to_string(&rec).unwrap());
                prev_id = Some(nid);
            }
        }

        let mut payload_bytes = lines.join("\n").into_bytes();
        payload_bytes.push(b'\n');
        atomic_write_private(target_path, &payload_bytes)?;
        let digest = sha256_hex(&payload_bytes);
        let locator = target_path.to_string_lossy().into_owned();
        self.record_projection_state(
            session_id,
            "pi",
            native_session_id,
            &locator,
            payload_bytes.len() as u64,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: "pi".into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes: payload_bytes.len(),
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }

    /// Project canonical session to Gemini CLI `session-*.json` (+ `.project_root` & `projects.json` lossless merge).
    pub fn project_to_gemini_cli(
        &mut self,
        session_id: &str,
        native_session_id: &str,
        target_path: &Path,
        gemini_home: Option<&Path>,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        let (head_seq, first_ts_opt, raw_turns) = self.list_session_text_turns(session_id)?;
        let meta = self.session_metadata(session_id)?;
        let title = meta
            .as_ref()
            .map(|m| m.title.clone())
            .unwrap_or_else(|| session_id.into());
        let raw_ws = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .unwrap_or_else(|| cwd.to_string());
        let ws = {
            let main_root = crate::adapters::resolve_git_worktree_main_root(&raw_ws);
            if !main_root.is_empty() {
                main_root
            } else {
                let c = canonicalize_workspace_cwd(&raw_ws);
                if c.is_empty() {
                    raw_ws
                } else {
                    c
                }
            }
        };
        let project_hash = sha256_hex(ws.as_bytes());
        let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());
        let start_iso = first_ts_opt.unwrap_or_else(|| now_iso.clone());

        let mut turns: Vec<(String, String, String)> = Vec::new();
        let mut merged_count = 0usize;
        for (role, text, ts) in raw_turns {
            if let Some(last) = turns.last_mut() {
                if last.0 == role {
                    last.1.push_str("\n\n");
                    last.1.push_str(&text);
                    last.2 = ts;
                    merged_count += 1;
                    continue;
                }
            }
            turns.push((role, text, ts));
        }
        let msgs: Vec<Value> = turns
            .into_iter()
            .enumerate()
            .map(|(idx, (role, text, ts))| {
                json!({
                    "id": format!("{native_session_id}-m-{}", idx + 1),
                    "timestamp": ts,
                    "type": if role == "user" { "user" } else { "gemini" },
                    "content": text
                })
            })
            .collect();

        let msgs_count = msgs.len() as u64;
        let is_jsonl = target_path
            .extension()
            .and_then(|e| e.to_str())
            .map(|e| e.eq_ignore_ascii_case("jsonl"))
            .unwrap_or(false);
        let payload_bytes = if is_jsonl {
            let mut lines = vec![serde_json::to_string(&json!({
                "sessionId": native_session_id,
                "projectHash": project_hash,
                "projectPath": ws,
                "title": title,
                "startTime": start_iso,
                "lastUpdated": now_iso,
                "kind": "main"
            }))
            .unwrap()];
            for m in &msgs {
                lines.push(serde_json::to_string(m).unwrap());
            }
            let mut b = lines.join("\n").into_bytes();
            b.push(b'\n');
            b
        } else {
            let payload_obj = json!({
                "sessionId": native_session_id,
                "projectHash": project_hash,
                "projectPath": ws,
                "startTime": start_iso,
                "lastUpdated": now_iso,
                "title": title,
                "messages": msgs
            });
            let mut b = serde_json::to_vec_pretty(&payload_obj).unwrap();
            b.push(b'\n');
            b
        };
        atomic_write_private(target_path, &payload_bytes)?;

        // Write `.project_root` & merge `projects.json` when under `tmp/<slug>/chats/session-*.json`
        // (NEVER pollute `projects.json` with a bogus `"default"` slug for a real workspace!)
        if let Some(chats_dir) = target_path.parent() {
            if chats_dir.file_name().and_then(|n| n.to_str()) == Some("chats") {
                if let Some(slug_dir) = chats_dir.parent() {
                    let slug_name = slug_dir
                        .file_name()
                        .and_then(|n| n.to_str())
                        .unwrap_or("workspace")
                        .to_string();
                    if slug_name != "default" {
                        atomic_write_private(&slug_dir.join(".project_root"), ws.as_bytes())?;
                    }
                    let ghome = gemini_home.map(Path::to_path_buf).or_else(|| {
                        slug_dir
                            .parent()
                            .filter(|p| p.file_name().and_then(|n| n.to_str()) == Some("tmp"))
                            .and_then(|p| p.parent().map(Path::to_path_buf))
                    });
                    if let Some(gh) = ghome {
                        if slug_name != "default" {
                            let pj_path = gh.join("projects.json");
                            let mut root_obj = if pj_path.is_file() {
                                fs::read_to_string(&pj_path)
                                    .ok()
                                    .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                                    .unwrap_or_else(|| json!({"projects": {}}))
                            } else {
                                json!({"projects": {}})
                            };
                            if let Some(map) = root_obj.as_object_mut() {
                                let projects_entry = map
                                    .entry("projects")
                                    .or_insert_with(|| Value::Object(Map::new()));
                                if let Some(pmap) = projects_entry.as_object_mut() {
                                    pmap.entry(ws.clone()).or_insert(Value::String(slug_name));
                                }
                            }
                            let mut pj_bytes = serde_json::to_vec_pretty(&root_obj).unwrap();
                            pj_bytes.push(b'\n');
                            atomic_write_private(&pj_path, &pj_bytes)?;
                        }
                    }
                }
            }
        }

        let digest = sha256_hex(&payload_bytes);
        let locator = target_path.to_string_lossy().into_owned();
        self.record_projection_state(
            session_id,
            "gemini-cli",
            native_session_id,
            &locator,
            msgs_count,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: "gemini-cli".into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes: payload_bytes.len(),
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }

    /// Project canonical session to OpenCode (writes split `storage/{session,message,part}` if under `storage/session/...`, else combined JSON).
    pub fn project_to_opencode(
        &mut self,
        session_id: &str,
        native_session_id: &str,
        target_path: &Path,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        let events = self.list_session(session_id)?;
        let head_seq = events.last().map(|e| e.sequence).unwrap_or(0);
        let meta = self.session_metadata(session_id)?;
        let title = meta
            .as_ref()
            .map(|m| m.title.clone())
            .unwrap_or_else(|| session_id.into());
        let raw_ws = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .unwrap_or_else(|| cwd.to_string());
        let ws = {
            let main_root = crate::adapters::resolve_git_worktree_main_root(&raw_ws);
            if !main_root.is_empty() {
                main_root
            } else {
                let c = canonicalize_workspace_cwd(&raw_ws);
                if c.is_empty() {
                    raw_ws
                } else {
                    c
                }
            }
        };
        let parent_id = meta.as_ref().and_then(|m| m.parent_session_id.clone());

        let sess_info = json!({
            "id": native_session_id,
            "version": "1.0.0",
            "projectID": "global",
            "title": title,
            "directory": ws,
            "parentID": parent_id,
            "time": {"created": now_ms, "updated": now_ms},
            "nexusProvenance": {"canonical_session_id": session_id}
        });

        let (turns, merged_count) = coalesce_turns_from_events(&events);
        let turns_count = turns.len() as u64;
        let is_split_storage = target_path
            .parent()
            .and_then(|p| p.parent())
            .map(|p| p.file_name().and_then(|n| n.to_str()) == Some("session"))
            .unwrap_or(false);

        let (written_bytes, digest) = if is_split_storage {
            let sroot = target_path
                .parent()
                .and_then(|p| p.parent())
                .and_then(|p| p.parent())
                .unwrap_or_else(|| Path::new("."));
            let mut sess_bytes = serde_json::to_vec_pretty(&sess_info).unwrap();
            sess_bytes.push(b'\n');
            atomic_write_private(target_path, &sess_bytes)?;
            let mut composite = sess_bytes;

            for (idx, turn) in turns.iter().enumerate() {
                let mid = format!("msg_{idx:06}");
                let pid = format!("prt_{idx:06}");
                let turn_ts_ms = crate::time_util::rfc3339_to_epoch_ms(&turn.timestamp)
                    .unwrap_or(now_ms)
                    .saturating_add(idx as i64);
                let m_info = json!({
                    "id": mid,
                    "sessionID": native_session_id,
                    "role": turn.role,
                    "time": {"created": turn_ts_ms}
                });
                let p_obj = json!({
                    "id": pid,
                    "sessionID": native_session_id,
                    "messageID": mid,
                    "type": "text",
                    "text": turn.text
                });
                let mpath = sroot
                    .join("message")
                    .join(native_session_id)
                    .join(format!("{mid}.json"));
                let ppath = sroot.join("part").join(&mid).join(format!("{pid}.json"));
                let mut mb = serde_json::to_vec_pretty(&m_info).unwrap();
                mb.push(b'\n');
                let mut pb = serde_json::to_vec_pretty(&p_obj).unwrap();
                pb.push(b'\n');
                // Incremental delta write: skip redundant APFS fsync+rename on unchanged turns!
                let m_same = fs::read(&mpath).map(|b| b == mb).unwrap_or(false);
                if !m_same {
                    atomic_write_private(&mpath, &mb)?;
                }
                let p_same = fs::read(&ppath).map(|b| b == pb).unwrap_or(false);
                if !p_same {
                    atomic_write_private(&ppath, &pb)?;
                }
                composite.extend_from_slice(&mb);
                composite.extend_from_slice(&pb);
            }
            if let Some(oc_root) = sroot.parent() {
                let oc_db = oc_root.join("opencode.db");
                if oc_db.is_file() {
                    let turn_pairs: Vec<(String, String)> = turns
                        .iter()
                        .map(|t| (t.role.clone(), t.text.clone()))
                        .collect();
                    upsert_opencode_v2_db_session(
                        &oc_db,
                        native_session_id,
                        &ws,
                        &title,
                        &turn_pairs,
                        now_ms,
                    )?;
                }
            }
            (composite.len(), sha256_hex(&composite))
        } else {
            let mut messages = Vec::with_capacity(turns.len());
            for (idx, turn) in turns.into_iter().enumerate() {
                let mid = format!("msg_{idx:06}");
                let pid = format!("prt_{idx:06}");
                let m_info = json!({
                    "id": mid,
                    "sessionID": native_session_id,
                    "role": turn.role,
                    "time": {"created": now_ms + (idx as i64)}
                });
                let p_obj = json!({
                    "id": pid,
                    "sessionID": native_session_id,
                    "messageID": mid,
                    "type": "text",
                    "text": turn.text
                });
                messages.push(json!({"info": m_info, "parts": [p_obj]}));
            }
            let combined = json!({"info": sess_info, "messages": messages});
            let mut out = serde_json::to_vec_pretty(&combined).unwrap();
            out.push(b'\n');
            atomic_write_private(target_path, &out)?;
            let d = sha256_hex(&out);
            (out.len(), d)
        };

        let locator = target_path.to_string_lossy().into_owned();
        self.record_projection_state(
            session_id,
            "opencode",
            native_session_id,
            &locator,
            turns_count,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: "opencode".into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes,
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }

    /// Project canonical session to WorkBuddy JSONL + `workbuddy.db` WAL upsert (preserving `section_groups` -> `group_id`/`group_title`).
    pub fn project_to_workbuddy(
        &mut self,
        session_id: &str,
        native_session_id: &str,
        target_jsonl_path: &Path,
        workbuddy_home: Option<&Path>,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        let events = self.list_session(session_id)?;
        let head_seq = events.last().map(|e| e.sequence).unwrap_or(0);
        let meta = self.session_metadata(session_id)?;
        let sections = self.list_session_sections(session_id)?;
        let title = meta
            .as_ref()
            .map(|m| m.title.clone())
            .unwrap_or_else(|| session_id.into());
        let ws = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .unwrap_or_else(|| cwd.to_string());
        let proj_id = meta.as_ref().and_then(|m| m.project_id.clone());
        let parent_sid = meta.as_ref().and_then(|m| m.parent_session_id.clone());
        let first_sec = sections.first();
        let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());

        let (turns, merged_count) = coalesce_turns_from_events(&events);
        let mut lines = vec![
            serde_json::to_string(&json!({
                "type": "workbuddy_session_meta",
                "schema": "workbuddy.session.v1",
                "id": native_session_id,
                "sessionId": native_session_id,
                "title": title,
                "custom_title": title,
                "cwd": ws,
                "project_id": proj_id,
                "group_id": first_sec.map(|(id, _)| id),
                "group_title": first_sec.map(|(_, name)| name),
                "parent_session_id": parent_sid,
                "model": "auto",
                "mode": "craft",
                "created_at": now_iso
            }))
            .unwrap(),
            serde_json::to_string(&json!({
                "type": "session-meta",
                "id": format!("{native_session_id}-smeta"),
                "sessionId": native_session_id,
                "cwd": ws,
                "timestamp": now_ms,
                "meta": {"importedBy": "nexus-memory"}
            }))
            .unwrap(),
            serde_json::to_string(&json!({
                "type": "ai-title",
                "id": format!("{native_session_id}-title"),
                "sessionId": native_session_id,
                "cwd": ws,
                "aiTitle": title,
                "timestamp": now_ms
            }))
            .unwrap(),
        ];

        for (idx, turn) in turns.into_iter().enumerate() {
            let ctype = if turn.role == "user" {
                "input_text"
            } else {
                "output_text"
            };
            lines.push(
                serde_json::to_string(&json!({
                    "id": format!("{native_session_id}-m-{}", idx + 1),
                    "type": "message",
                    "sessionId": native_session_id,
                    "cwd": ws,
                    "role": turn.role,
                    "content": [{"type": ctype, "text": turn.text}],
                    "timestamp": now_ms + (idx as i64) + 1
                }))
                .unwrap(),
            );
        }

        let mut payload_bytes = lines.join("\n").into_bytes();
        payload_bytes.push(b'\n');
        atomic_write_private(target_jsonl_path, &payload_bytes)?;

        // Upsert into `workbuddy.db` if `workbuddy_home` is supplied OR `workbuddy.db` exists in ancestor
        let db_target = if let Some(wbh) = workbuddy_home {
            Some(wbh.join("workbuddy.db"))
        } else {
            let mut found = None;
            let mut cur = target_jsonl_path.parent();
            for _ in 0..3 {
                let Some(d) = cur else { break };
                if d.join("workbuddy.db").is_file() {
                    found = Some(d.join("workbuddy.db"));
                    break;
                }
                cur = d.parent();
            }
            found
        };
        if let Some(dbp) = db_target {
            upsert_workbuddy_sqlite_row(
                &dbp,
                native_session_id,
                &ws,
                &title,
                proj_id.as_deref(),
                first_sec.map(|(id, _)| id.as_str()),
                first_sec.map(|(_, name)| name.as_str()),
                now_ms,
            )?;
        }

        let digest = sha256_hex(&payload_bytes);
        let locator = target_jsonl_path.to_string_lossy().into_owned();
        self.record_projection_state(
            session_id,
            "workbuddy",
            native_session_id,
            &locator,
            payload_bytes.len() as u64,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: "workbuddy".into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes: payload_bytes.len(),
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }

    /// Project canonical session to T3 Code `statev2.sqlite` (`orchestration_v2_projection_*` + `projection_projects`),
    /// refusing writes if `orchestration_v2_projection_runs` shows an active in-flight run on that thread!
    pub fn project_to_t3code(
        &mut self,
        session_id: &str,
        native_thread_id: &str,
        db_or_dir: &Path,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        let db_path = if db_or_dir.extension().and_then(|e| e.to_str()).is_some() {
            db_or_dir.to_path_buf()
        } else {
            db_or_dir.join("userdata").join("statev2.sqlite")
        };
        crate::runtime_guards::reject_live_t3_userdata_write(&db_path)?;
        if let Some(parent) = db_path.parent() {
            if !parent.as_os_str().is_empty() {
                fs::create_dir_all(parent)?;
            }
        }

        let events = self.list_session(session_id)?;
        let head_seq = events.last().map(|e| e.sequence).unwrap_or(0);
        let meta = self.session_metadata(session_id)?;
        let sections = self.list_session_sections(session_id)?;
        let title = meta
            .as_ref()
            .map(|m| m.title.clone())
            .unwrap_or_else(|| session_id.into());
        let ws = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .unwrap_or_else(|| cwd.to_string());
        let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());
        let created_iso = events
            .first()
            .map(|e| e.recorded_at.clone())
            .unwrap_or_else(|| now_iso.clone());

        let mut t3_conn = Connection::open(&db_path)?;
        #[cfg(unix)]
        crate::store::tighten_unix_db_permissions(&db_path)?;
        t3_conn.pragma_update(None, "journal_mode", "WAL")?;
        ensure_t3code_statev2_schema(&t3_conn)?;

        let tx = t3_conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
        let active_run_cnt: i64 = tx.query_row(
            "SELECT COUNT(*) FROM orchestration_v2_projection_runs
             WHERE thread_id = ?1 AND status IN ('running', 'starting', 'preparing')",
            [native_thread_id],
            |r| r.get(0),
        )?;
        if active_run_cnt > 0 {
            return Err(StoreError::Conflict(format!(
                "refusing live projection into T3 Code thread '{native_thread_id}' while {active_run_cnt} run(s) are active"
            )));
        }

        // Resolve or create `projection_projects` row (matching both raw and canonicalized
        // workspace_root so macOS `/tmp` vs `/private/tmp` never creates a duplicate project!).
        let canon_ws = canonicalize_workspace_cwd(&ws);
        let mut existing_proj: Option<(String, Option<String>)> = None;
        {
            let mut pstmt = tx.prepare(
                "SELECT project_id, workspace_root, default_model_selection_json
                 FROM projection_projects WHERE deleted_at IS NULL",
            )?;
            let rows = pstmt.query_map([], |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, Option<String>>(2)?,
                ))
            })?;
            for row in rows.flatten() {
                if row.1 == ws
                    || (!canon_ws.is_empty() && canonicalize_workspace_cwd(&row.1) == canon_ws)
                {
                    existing_proj = Some((row.0, row.2));
                    break;
                }
            }
        }
        let (project_id, proj_default_model_raw) = match existing_proj {
            Some((pid, dm)) => (pid, dm),
            None => {
                let pid = format!("t3proj_{}", &sha256_hex(ws.as_bytes())[..20]);
                let ptitle = Path::new(&ws)
                    .file_name()
                    .and_then(|n| n.to_str())
                    .filter(|s| !s.is_empty())
                    .unwrap_or("Nexus Project");
                tx.execute(
                    "INSERT OR IGNORE INTO projection_projects (
                        project_id, title, workspace_root, scripts_json, created_at, updated_at,
                        deleted_at, auto_pull, has_custom_title, tracked_folders_json
                     ) VALUES (?1, ?2, ?3, '[]', ?4, ?5, NULL, 0, 0, '[]')",
                    params![pid, ptitle, ws, created_iso, now_iso],
                )?;
                (pid, None)
            }
        };

        // Preserve existing thread provider/modelSelection if already present in T3 Code; otherwise
        // inherit project default or use T3 Code v0.1.13 valid `claudeAgent` / `claude-sonnet-5-5`.
        let existing_thread_provider: Option<(String, Option<String>, String)> = tx
            .query_row(
                "SELECT default_provider, provider_instance_id, payload_json
                 FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                [native_thread_id],
                |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)),
            )
            .optional()?;
        let (
            default_provider,
            provider_instance_id,
            model_selection,
            mut active_provider_thread_id,
        ) = if let Some((dp, pi, pj_raw)) = existing_thread_provider {
            let pj: Value = serde_json::from_str(&pj_raw).unwrap_or(Value::Null);
            let pi_str = pi.unwrap_or_else(|| dp.clone());
            let ms = pj
                .get("modelSelection")
                .cloned()
                .filter(|v| v.is_object())
                .unwrap_or_else(|| json!({"instanceId": pi_str, "model": "claude-sonnet-5-5"}));
            let apt = pj
                .get("activeProviderThreadId")
                .and_then(Value::as_str)
                .map(ToString::to_string);
            (dp, pi_str, ms, apt)
        } else if let Some(ms_val) = proj_default_model_raw
            .as_deref()
            .and_then(|s| serde_json::from_str::<Value>(s).ok())
            .filter(|v| v.is_object())
        {
            let pi_str = ms_val
                .get("instanceId")
                .or_else(|| ms_val.get("provider"))
                .and_then(Value::as_str)
                .unwrap_or("claudeAgent")
                .to_string();
            (pi_str.clone(), pi_str, ms_val, None)
        } else {
            (
                "claudeAgent".to_string(),
                "claudeAgent".to_string(),
                json!({"instanceId": "claudeAgent", "model": "claude-sonnet-5-5"}),
                None,
            )
        };

        // If this T3 Code thread has no bound provider thread yet, link it directly to the
        // session's existing native Claude Code / Codex binding on disk so `t3 thread send`
        // natively resumes full prior LLM conversation memory without wasting summary tokens!
        let mut linked_provider_row: Option<(String, String, String)> = None;
        if active_provider_thread_id.is_none() {
            let lookup_harness = match default_provider.as_str() {
                "claudeAgent" => Some("claude-code"),
                "codex" => Some("codex"),
                _ => None,
            };
            if let Some(target_h) = lookup_harness {
                if let Ok(Some(b)) = self.get_binding(session_id, target_h) {
                    if !b.native_session_id.trim().is_empty()
                        && Path::new(&b.native_locator).is_file()
                    {
                        let pt_id = format!("provider-thread:nexus:{}", b.native_session_id);
                        let ps_id = format!("provider-session:nexus:{}", b.native_session_id);
                        active_provider_thread_id = Some(pt_id.clone());
                        linked_provider_row = Some((pt_id, ps_id, b.native_session_id));
                    }
                }
            }
        }

        // Resolve parent lineage only if parent thread exists in T3 Code
        let raw_parent = meta.as_ref().and_then(|m| m.parent_session_id.clone());
        let parent_exists = if let Some(ref p) = raw_parent {
            let c: i64 = tx.query_row(
                "SELECT COUNT(*) FROM orchestration_v2_projection_threads WHERE thread_id = ?1",
                [p],
                |r| r.get(0),
            )?;
            c > 0 && p != native_thread_id
        } else {
            false
        };
        let resolved_parent = if parent_exists { raw_parent } else { None };
        let resolved_root = resolved_parent
            .clone()
            .unwrap_or_else(|| native_thread_id.to_string());
        let resolved_rel = if resolved_parent.is_some() {
            Some(
                meta.as_ref()
                    .and_then(|m| m.relation_kind.clone())
                    .unwrap_or_else(|| "subagent".into()),
            )
        } else {
            None
        };
        let tags: Vec<String> = sections.into_iter().map(|(_, name)| name).collect();

        // Exact T3 Code v0.1.13 Effect Schema payload for `orchestration_v2_projection_threads`!
        let mut thread_payload = json!({
            "createdBy": "system",
            "creationSource": "server",
            "id": native_thread_id,
            "projectId": project_id,
            "title": title,
            "providerInstanceId": provider_instance_id,
            "modelSelection": model_selection,
            "runtimeMode": "full-access",
            "interactionMode": "default",
            "branch": Value::Null,
            "worktreePath": Value::Null,
            "pullRequests": [],
            "activeProviderThreadId": active_provider_thread_id,
            "lineage": {
                "parentThreadId": resolved_parent,
                "relationshipToParent": resolved_rel,
                "rootThreadId": resolved_root
            },
            "forkedFrom": Value::Null,
            "createdAt": created_iso,
            "updatedAt": now_iso,
            "archivedAt": Value::Null,
            "settledOverride": Value::Null,
            "settledAt": Value::Null,
            "snoozedUntil": Value::Null,
            "snoozedAt": Value::Null,
            "lastVisitedAt": now_iso,
            "titleRenamed": true,
            "deletedAt": Value::Null
        });
        if !tags.is_empty() {
            thread_payload
                .as_object_mut()
                .unwrap()
                .insert("tags".into(), json!(tags));
        }
        let thread_payload_str = serde_json::to_string(&thread_payload).unwrap();

        tx.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_threads (
                thread_id, project_id, title, default_provider, runtime_mode, interaction_mode,
                active_provider_thread_id, created_at, updated_at, archived_at, deleted_at,
                payload_json, provider_instance_id, fork_run_ids_json
             ) VALUES (?1, ?2, ?3, ?4, 'full-access', 'default', ?5, ?6, ?7, NULL, NULL, ?8, ?9, NULL)",
            params![
                native_thread_id,
                project_id,
                title,
                default_provider,
                active_provider_thread_id,
                created_iso,
                now_iso,
                thread_payload_str,
                provider_instance_id
            ],
        )?;

        if let Some((pt_id, ps_id, native_id)) = linked_provider_row {
            let pt_payload = json!({
                "id": pt_id,
                "driver": default_provider,
                "providerInstanceId": provider_instance_id,
                "providerSessionId": ps_id,
                "appThreadId": native_thread_id,
                "ownerNodeId": Value::Null,
                "nativeThreadRef": {
                    "driver": default_provider,
                    "nativeId": native_id,
                    "strength": "strong"
                },
                "nativeConversationHeadRef": Value::Null,
                "status": "idle",
                "firstRunOrdinal": 1,
                "lastRunOrdinal": 1,
                "handoffIds": [],
                "forkedFrom": Value::Null,
                "pendingBackgroundTasks": [],
                "contextUsage": Value::Null,
                "nativeMetadata": Value::Null,
                "goal": Value::Null,
                "createdAt": created_iso,
                "updatedAt": now_iso
            });
            let pt_pjson = serde_json::to_string(&pt_payload).unwrap();
            let pt_cols: HashSet<String> = tx
                .prepare("PRAGMA table_info(orchestration_v2_projection_provider_threads)")
                .ok()
                .and_then(|mut s| {
                    s.query_map([], |r| r.get::<_, String>(1))
                        .ok()
                        .map(|rows| rows.filter_map(Result::ok).collect())
                })
                .unwrap_or_default();
            if pt_cols.contains("driver") && pt_cols.contains("provider_instance_id") {
                tx.execute(
                    "INSERT OR IGNORE INTO orchestration_v2_projection_provider_threads (
                        provider_thread_id, thread_id, owner_node_id, provider, provider_session_id,
                        status, first_run_ordinal, last_run_ordinal, updated_at, payload_json,
                        driver, provider_instance_id
                     ) VALUES (?1, ?2, NULL, ?3, ?4, 'idle', 1, 1, ?5, ?6, ?7, ?8)",
                    params![
                        pt_id,
                        native_thread_id,
                        default_provider,
                        ps_id,
                        now_iso,
                        pt_pjson,
                        default_provider,
                        provider_instance_id
                    ],
                )?;
            } else if pt_cols.contains("provider_thread_id") {
                tx.execute(
                    "INSERT OR IGNORE INTO orchestration_v2_projection_provider_threads (
                        provider_thread_id, thread_id, owner_node_id, provider, provider_session_id,
                        status, first_run_ordinal, last_run_ordinal, updated_at, payload_json
                     ) VALUES (?1, ?2, NULL, ?3, ?4, 'idle', 1, 1, ?5, ?6)",
                    params![
                        pt_id,
                        native_thread_id,
                        default_provider,
                        ps_id,
                        now_iso,
                        pt_pjson
                    ],
                )?;
            }
        }

        let mut next_stream_ver: i64 = tx.query_row(
            "SELECT COALESCE(MAX(stream_version), -1) + 1 FROM orchestration_events WHERE stream_id = ?1",
            [native_thread_id],
            |r| r.get(0),
        )?;
        let cmd_id = format!("nexus-live:{native_thread_id}:{head_seq}");
        tx.execute(
            "INSERT OR IGNORE INTO orchestration_events (
                event_id, aggregate_kind, stream_id, stream_version, event_type,
                occurred_at, command_id, causation_event_id, correlation_id,
                actor_kind, payload_json, metadata_json, application_event_version
             ) VALUES (?1, 'thread', ?2, ?3, 'thread.created', ?4, ?5, NULL, ?5, 'server', ?6, '{}', 2)",
            params![
                format!("agent-session-import:v2:thread:{native_thread_id}:created:{head_seq}"),
                native_thread_id,
                next_stream_ver,
                created_iso,
                cmd_id,
                thread_payload_str
            ],
        )?;
        next_stream_ver += 1;

        let (turns, merged_count) = coalesce_turns_from_events(&events);
        let turns_count = turns.len() as u64;
        let mut digest_buf = Vec::new();
        digest_buf.extend_from_slice(title.as_bytes());
        digest_buf.push(b'\n');

        // Clear stale messages/turn_items beyond current turn count if re-projected cleanly
        tx.execute(
            "DELETE FROM orchestration_v2_turn_item_positions WHERE thread_id = ?1",
            [native_thread_id],
        )?;
        tx.execute(
            "DELETE FROM orchestration_v2_projection_turn_items WHERE thread_id = ?1",
            [native_thread_id],
        )?;
        tx.execute(
            "DELETE FROM orchestration_v2_projection_messages WHERE thread_id = ?1",
            [native_thread_id],
        )?;

        for (idx, turn) in turns.into_iter().enumerate() {
            let ordinal = 1_000_001 + (idx as i64);
            let suffix = format!("{idx:06}");
            let msg_id = format!("{native_thread_id}:{suffix}");
            let turn_item_id = format!("turn-item:message:{native_thread_id}:{suffix}");
            let msg_payload = json!({
                "createdBy": if turn.role == "user" { "user" } else { "agent" },
                "creationSource": "server",
                "id": msg_id,
                "threadId": native_thread_id,
                "runId": Value::Null,
                "nodeId": Value::Null,
                "role": turn.role,
                "text": turn.text,
                "attachments": [],
                "streaming": false,
                "createdAt": turn.timestamp,
                "updatedAt": turn.timestamp
            });
            let msg_pjson = serde_json::to_string(&msg_payload).unwrap();
            digest_buf.extend_from_slice(msg_id.as_bytes());
            digest_buf.extend_from_slice(msg_pjson.as_bytes());
            digest_buf.push(b'\n');

            tx.execute(
                "INSERT OR REPLACE INTO orchestration_v2_projection_messages (
                    message_id, thread_id, run_id, node_id, role, streaming,
                    created_at, updated_at, payload_json, search_text
                 ) VALUES (?1, ?2, NULL, NULL, ?3, 0, ?4, ?4, ?5, NULL)",
                params![
                    msg_id,
                    native_thread_id,
                    turn.role,
                    turn.timestamp,
                    msg_pjson
                ],
            )?;

            let item_type = if turn.role == "user" {
                "user_message"
            } else {
                "assistant_message"
            };
            let item_payload = if turn.role == "user" {
                json!({
                    "id": turn_item_id,
                    "threadId": native_thread_id,
                    "runId": Value::Null,
                    "nodeId": Value::Null,
                    "providerThreadId": Value::Null,
                    "providerTurnId": Value::Null,
                    "nativeItemRef": Value::Null,
                    "parentItemId": Value::Null,
                    "ordinal": ordinal,
                    "status": "completed",
                    "title": Value::Null,
                    "startedAt": turn.timestamp,
                    "completedAt": turn.timestamp,
                    "updatedAt": turn.timestamp,
                    "createdBy": "user",
                    "creationSource": "server",
                    "type": "user_message",
                    "messageId": msg_id,
                    "inputIntent": "turn_start",
                    "text": turn.text,
                    "attachments": []
                })
            } else {
                json!({
                    "id": turn_item_id,
                    "threadId": native_thread_id,
                    "runId": Value::Null,
                    "nodeId": Value::Null,
                    "providerThreadId": Value::Null,
                    "providerTurnId": Value::Null,
                    "nativeItemRef": Value::Null,
                    "parentItemId": Value::Null,
                    "ordinal": ordinal,
                    "status": "completed",
                    "title": Value::Null,
                    "startedAt": turn.timestamp,
                    "completedAt": turn.timestamp,
                    "updatedAt": turn.timestamp,
                    "type": "assistant_message",
                    "messageId": msg_id,
                    "text": turn.text,
                    "streaming": false
                })
            };
            let item_pjson = serde_json::to_string(&item_payload).unwrap();
            tx.execute(
                "INSERT OR REPLACE INTO orchestration_v2_projection_turn_items (
                    turn_item_id, thread_id, run_id, node_id, provider_thread_id, provider_turn_id,
                    parent_item_id, ordinal, type, status, updated_at, payload_json, inline_work_output
                 ) VALUES (?1, ?2, NULL, NULL, NULL, NULL, NULL, ?3, ?4, 'completed', ?5, ?6, 0)",
                params![turn_item_id, native_thread_id, ordinal, item_type, turn.timestamp, item_pjson],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO orchestration_v2_turn_item_positions (thread_id, turn_item_id, ordinal)
                 VALUES (?1, ?2, ?3)",
                params![native_thread_id, turn_item_id, ordinal],
            )?;
            tx.execute(
                "INSERT OR IGNORE INTO orchestration_events (
                    event_id, aggregate_kind, stream_id, stream_version, event_type,
                    occurred_at, command_id, causation_event_id, correlation_id,
                    actor_kind, payload_json, metadata_json, application_event_version
                 ) VALUES (?1, 'thread', ?2, ?3, 'message.updated', ?4, ?5, NULL, ?5, 'server', ?6, '{}', 2)",
                params![
                    format!("agent-session-import:v2:message:{native_thread_id}:{suffix}:{head_seq}"),
                    native_thread_id,
                    next_stream_ver,
                    turn.timestamp,
                    cmd_id,
                    msg_pjson
                ],
            )?;
            next_stream_ver += 1;
        }

        tx.execute(
            "INSERT OR REPLACE INTO orchestration_v2_projection_thread_item_counts (thread_id, item_count)
             VALUES (?1, ?2)",
            params![native_thread_id, turns_count as i64],
        )?;

        let max_seq: i64 = tx.query_row(
            "SELECT COALESCE(MAX(sequence), 0) FROM orchestration_events",
            [],
            |r| r.get(0),
        )?;
        tx.execute(
            "INSERT INTO orchestration_v2_projection_metadata (projection_name, schema_version, last_sequence, updated_at)
             VALUES ('thread-projections', 2, ?1, ?2)
             ON CONFLICT(projection_name) DO UPDATE SET last_sequence = excluded.last_sequence, updated_at = excluded.updated_at",
            params![max_seq, now_iso],
        )?;
        tx.commit()?;
        let _ = t3_conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");

        let locator = format!("{}#thread={native_thread_id}", db_path.display());
        let digest = sha256_hex(&digest_buf);
        self.record_projection_state(
            session_id,
            "t3code",
            native_thread_id,
            &locator,
            turns_count,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: "t3code".into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes: digest_buf.len(),
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }

    /// Project canonical session to Claude Desktop 3P `chat` or `cowork` (`local_<sid>/audit.jsonl` + `local_<sid>.json` sidecar).
    pub fn project_to_claude_desktop_3p_local_agent(
        &mut self,
        session_id: &str,
        lane: &str,
        native_session_id: &str,
        target_path: &Path,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        if lane != "claude-desktop-3p-chat" && lane != "claude-desktop-3p-cowork" {
            return Err(StoreError::State(format!(
                "unsupported 3P local-agent lane: {lane}"
            )));
        }
        let events = self.list_session(session_id)?;
        let head_seq = events.last().map(|e| e.sequence).unwrap_or(0);
        let meta = self.session_metadata(session_id)?;
        let title = meta
            .as_ref()
            .map(|m| m.title.clone())
            .unwrap_or_else(|| session_id.into());
        let ws = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .unwrap_or_else(|| cwd.to_string());
        let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());

        let clean_sid = native_session_id
            .strip_prefix("local_")
            .unwrap_or(native_session_id);
        let local_sid = format!("local_{clean_sid}");
        let mode_tag = if lane == "claude-desktop-3p-chat" {
            "chat"
        } else {
            "cowork"
        };

        let (audit_path, sidecar_path) = resolve_3p_local_agent_paths(target_path);
        let (turns, merged_count) = coalesce_turns_from_events(&events);
        let mut initial_msg = String::new();
        let mut lines = vec![serde_json::to_string(&json!({
            "type": "system",
            "subtype": "init",
            "session_id": local_sid,
            "_audit_timestamp": now_iso,
            "cwd": ws,
            "nexus_provenance": {
                "canonical_session_id": session_id,
                "lane": lane
            }
        }))
        .unwrap()];

        for (idx, turn) in turns.into_iter().enumerate() {
            if initial_msg.is_empty() && turn.role == "user" {
                initial_msg = turn.text.chars().take(240).collect();
            }
            let content_val = if turn.role == "user" {
                Value::String(turn.text)
            } else {
                json!([{"type": "text", "text": turn.text}])
            };
            lines.push(
                serde_json::to_string(&json!({
                    "type": turn.role,
                    "session_id": local_sid,
                    "uuid": format!("{clean_sid}-turn-{}", idx + 1),
                    "_audit_timestamp": turn.timestamp,
                    "message": {
                        "role": turn.role,
                        "content": content_val
                    }
                }))
                .unwrap(),
            );
        }

        let mut audit_bytes = lines.join("\n").into_bytes();
        audit_bytes.push(b'\n');
        atomic_write_private(&audit_path, &audit_bytes)?;

        let folders = if mode_tag == "cowork" {
            json!([ws])
        } else {
            json!([])
        };
        let sidecar = json!({
            "sessionId": local_sid,
            "cliSessionId": clean_sid,
            "sessionMode": mode_tag,
            "title": title,
            "initialMessage": initial_msg,
            "model": "claude-sonnet-4-5",
            "createdAt": now_ms,
            "lastActivityAt": now_ms,
            "isArchived": false,
            "cwd": ws,
            "userSelectedFolders": folders,
            "memoryEnabled": true,
            "skillsEnabled": true,
            "pluginsEnabled": false,
            "nexusProvenance": {
                "canonical_session_id": session_id,
                "lane": lane,
                "merged_consecutive_turns": merged_count
            }
        });
        let mut sc_bytes = serde_json::to_vec_pretty(&sidecar).unwrap();
        sc_bytes.push(b'\n');
        atomic_write_private(&sidecar_path, &sc_bytes)?;

        let digest = sha256_hex(&audit_bytes);
        let locator = audit_path.to_string_lossy().into_owned();
        self.record_projection_state(
            session_id,
            lane,
            clean_sid,
            &locator,
            audit_bytes.len() as u64,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: lane.into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes: audit_bytes.len(),
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }

    /// Project canonical session to Claude Desktop (`claude-desktop` or `claude-desktop-3p-code`):
    /// writes BOTH `<claude_dir>/projects/<encoded-cwd>/<sid>.jsonl` AND authentic `local_<sid>.json`
    /// index files into EVERY real discovered `<org>/<user>/` directory under `Claude` & `Claude-3p`!
    #[allow(clippy::too_many_arguments)]
    pub fn project_to_claude_desktop_code(
        &mut self,
        session_id: &str,
        harness_id: &str,
        native_session_id: &str,
        target_path: &Path,
        extra_home: Option<&Path>,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        let meta = self.session_metadata(session_id)?;
        let head_seq = self.session_head_sequence(session_id)?;
        let title = self
            .session_title(session_id)?
            .filter(|t| !t.trim().is_empty() && !t.starts_with("mesh-"))
            .unwrap_or_else(|| session_id.into());
        let raw_ws = meta
            .as_ref()
            .and_then(|m| m.workspace_cwd.clone())
            .filter(|s| !s.trim().is_empty() && s != ".")
            .unwrap_or_else(|| cwd.to_string());
        let ws = {
            let main_root = crate::adapters::resolve_git_worktree_main_root(&raw_ws);
            if !main_root.is_empty() {
                main_root
            } else {
                let c = canonicalize_workspace_cwd(&raw_ws);
                if c.is_empty() {
                    raw_ws
                } else {
                    c
                }
            }
        };
        let clean_sid = native_session_id
            .strip_prefix("local_")
            .unwrap_or(native_session_id);
        let encoded_proj = claude_project_directory_name(&ws);
        // Lightweight SQL aggregates instead of loading all 21 MB of `session_events` into RAM!
        let created_ms: i64 = self
            .conn
            .query_row(
                "SELECT created_at_ms FROM sessions WHERE session_id = ?1",
                [session_id],
                |r| r.get::<_, i64>(0),
            )
            .ok()
            .filter(|&t| t > 0)
            .unwrap_or(now_ms);
        let completed_turns: i64 = self
            .conn
            .query_row(
                "SELECT COUNT(*) FROM session_events
                 WHERE session_id = ?1
                   AND json_extract(event_json, '$.event_type') = 'message.appended'
                   AND json_extract(event_json, '$.payload.role') = 'assistant'",
                [session_id],
                |r| r.get::<_, i64>(0),
            )
            .unwrap_or(1)
            .max(1);

        let (transcript_path, index_paths): (PathBuf, Vec<PathBuf>) = if target_path
            .extension()
            .and_then(|e| e.to_str())
            == Some("json")
        {
            // `target_path` is `local_<sid>.json` index; `extra_home` may be `.claude`, `projects`,
            // `Claude`/`Claude-3p` app support dir, or `home_root` (`P1-9`: NEVER fall into `<home>/projects/`!)
            let cc_projects = extra_home
                .and_then(|h| {
                    let fname = h.file_name().and_then(|n| n.to_str());
                    if fname == Some("projects") {
                        Some(h.to_path_buf())
                    } else if fname == Some(".claude") {
                        Some(h.join("projects"))
                    } else if matches!(fname, Some("Claude") | Some("Claude-3p"))
                        || h.join("claude-code-sessions").is_dir()
                    {
                        None
                    } else {
                        Some(h.join(".claude").join("projects"))
                    }
                })
                .or_else(|| infer_claude_projects_dir_from_3p_index(target_path))
                    .ok_or_else(|| {
                        StoreError::State(
                            "claude_dir (`extra_home`) required when target_path is Claude Desktop code index JSON"
                                .into(),
                        )
                    })?;
            (
                cc_projects
                    .join(&encoded_proj)
                    .join(format!("{clean_sid}.jsonl")),
                vec![target_path.to_path_buf()],
            )
        } else {
            // `target_path` is `.jsonl` transcript; resolve real `<org>/<user>` dirs from `extra_home`!
            let mut idxs = Vec::new();
            if let Some(eh) = extra_home {
                let real_dirs = discover_claude_desktop_code_session_dirs_from_root(eh);
                if !real_dirs.is_empty() {
                    for d in real_dirs {
                        // Scan `d` for ANY pre-existing `local_*.json` whose `cliSessionId == clean_sid`
                        // (Claude Desktop often assigns a different `local_<desktop_uuid>.json` name
                        // than `cliSessionId`!) and update it IN-PLACE instead of creating a duplicate!
                        let existing_match = fs::read_dir(&d)
                            .ok()
                            .into_iter()
                            .flatten()
                            .flatten()
                            .map(|e| e.path())
                            .find(|p| {
                                let fname = p.file_name().and_then(|n| n.to_str()).unwrap_or("");
                                if !fname.starts_with("local_") || !fname.ends_with(".json") {
                                    return false;
                                }
                                fs::read_to_string(p)
                                    .ok()
                                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                                    .and_then(|v| {
                                        v.get("cliSessionId")
                                            .and_then(Value::as_str)
                                            .map(|s| s == clean_sid)
                                    })
                                    .unwrap_or(false)
                            });
                        idxs.push(
                            existing_match
                                .unwrap_or_else(|| d.join(format!("local_{clean_sid}.json"))),
                        );
                    }
                } else if matches!(
                    eh.file_name().and_then(|n| n.to_str()),
                    Some("Claude-3p") | Some("Claude")
                ) {
                    // Isolated test sandbox with an empty Claude-3p root -> keep staged fallback
                    idxs.push(
                        eh.join("claude-code-sessions")
                            .join(DEFAULT_3P_DEVICE_ID)
                            .join(DEFAULT_3P_ORG_ID)
                            .join(format!("local_{clean_sid}.json")),
                    );
                }
            }
            (target_path.to_path_buf(), idxs)
        };

        // Never overwrite an already up-to-date native `claude-code` transcript `.jsonl` when
        // projecting the `claude-desktop` sibling — Claude Desktop only needs its lightweight
        // `local_<sid>.json` index pointing at the lossless native `.jsonl`!
        let cc_already_current = self
            .get_binding(session_id, "claude-code")?
            .map(|b| {
                b.projected_sequence >= head_seq
                    && Path::new(&b.native_locator) == transcript_path
                    && transcript_path.is_file()
            })
            .unwrap_or(false);
        let mut rep = if cc_already_current {
            let loc_str = transcript_path.to_string_lossy().into_owned();
            let cached_guard: Option<(String, u64)> = self
                .conn
                .query_row(
                    "SELECT content_sha256, content_byte_len FROM sync_echo_guards
                     WHERE session_id = ?1 AND harness_id = 'claude-code' AND native_locator = ?2",
                    params![session_id, &loc_str],
                    |r| Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)?.max(0) as u64)),
                )
                .optional()
                .ok()
                .flatten();
            let (digest, total_len) = if let Some((d, l)) = cached_guard {
                if fs::metadata(&transcript_path)
                    .map(|m| m.len() == l)
                    .unwrap_or(false)
                {
                    (d, l)
                } else {
                    crate::adapters::streaming_file_sha256(&transcript_path)?
                }
            } else {
                crate::adapters::streaming_file_sha256(&transcript_path)?
            };
            ProjectionReport {
                session_id: session_id.into(),
                target_harness: harness_id.into(),
                native_locator: loc_str,
                projected_sequence: head_seq,
                written_bytes: total_len as usize,
                content_sha256: digest,
                merged_consecutive_turns: 0,
            }
        } else {
            self.project_to_claude_code(session_id, clean_sid, &transcript_path, &ws, now_ms)?
        };

        let real_ws = fs::canonicalize(&ws)
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_else(|_| ws.clone());
        let effective_encoded_proj = transcript_path
            .parent()
            .filter(|dir| {
                dir.parent()
                    .and_then(|gp| gp.file_name())
                    .and_then(|n| n.to_str())
                    == Some("projects")
            })
            .and_then(|dir| dir.file_name())
            .and_then(|n| n.to_str())
            .filter(|s| !s.trim().is_empty())
            .map(ToString::to_string)
            .unwrap_or_else(|| encoded_proj.clone());

        for idx_path in index_paths {
            let mut idx_payload = if idx_path.is_file() {
                fs::read_to_string(&idx_path)
                    .ok()
                    .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                    .filter(Value::is_object)
                    .unwrap_or_else(|| json!({}))
            } else {
                json!({})
            };
            if let Some(obj) = idx_payload.as_object_mut() {
                let keep_existing_title = obj
                    .get("title")
                    .and_then(Value::as_str)
                    .map(|s| !s.trim().is_empty() && !crate::adapters::is_valid_uuid(s.trim()))
                    .unwrap_or(false);
                obj.entry("sessionId".to_string())
                    .or_insert_with(|| Value::String(format!("local_{clean_sid}")));
                obj.insert(
                    "cliSessionId".to_string(),
                    Value::String(clean_sid.to_string()),
                );
                obj.entry("sessionMode".to_string())
                    .or_insert_with(|| Value::String("code".into()));
                if !keep_existing_title {
                    obj.insert("title".to_string(), Value::String(title.clone()));
                    obj.entry("titleSource".to_string())
                        .or_insert_with(|| Value::String("nexus-memory".into()));
                }
                obj.entry("cwd".to_string())
                    .or_insert_with(|| Value::String(ws.clone()));
                obj.entry("originCwd".to_string())
                    .or_insert_with(|| Value::String(ws.clone()));
                obj.entry("gitAnchorsFolderRealpath".to_string())
                    .or_insert_with(|| Value::String(real_ws.clone()));
                obj.entry("folderPlace".to_string()).or_insert_with(|| {
                    json!({
                        "cwd": ws,
                        "realPath": real_ws
                    })
                });
                obj.insert(
                    "encodedProjectDir".to_string(),
                    Value::String(effective_encoded_proj.clone()),
                );
                obj.entry("model".to_string())
                    .or_insert_with(|| Value::String("claude-sonnet-4-5".into()));
                obj.entry("permissionMode".to_string())
                    .or_insert_with(|| Value::String("default".into()));
                obj.insert("completedTurns".to_string(), json!(completed_turns));
                obj.entry("createdAt".to_string())
                    .or_insert_with(|| json!(created_ms));
                obj.insert("lastActivityAt".to_string(), json!(now_ms));
                obj.insert("lastFocusedAt".to_string(), json!(now_ms));
                obj.insert("lastTurnEdgeAt".to_string(), json!(now_ms));
                obj.insert("indexedAt".to_string(), json!(now_ms));
                obj.insert("isArchived".to_string(), json!(false));
                obj.entry("importedFrom".to_string())
                    .or_insert_with(|| Value::String("nexus-memory:v2".into()));
                obj.insert(
                    "nexusProvenance".to_string(),
                    json!({
                        "canonical_session_id": session_id,
                        "lane": harness_id
                    }),
                );
            }
            let mut idx_bytes = serde_json::to_vec_pretty(&idx_payload).unwrap();
            idx_bytes.push(b'\n');
            atomic_write_private(&idx_path, &idx_bytes)?;
        }

        let locator = transcript_path.to_string_lossy().into_owned();
        self.record_projection_state(
            session_id,
            harness_id,
            clean_sid,
            &locator,
            rep.written_bytes as u64,
            rep.projected_sequence,
            &rep.content_sha256,
            now_ms,
        )?;
        rep.target_harness = harness_id.into();
        Ok(rep)
    }

    /// Backwards-compatible wrapper for `claude-desktop-3p-code`.
    pub fn project_to_claude_desktop_3p_code(
        &mut self,
        session_id: &str,
        native_session_id: &str,
        target_path: &Path,
        extra_home: Option<&Path>,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        self.project_to_claude_desktop_code(
            session_id,
            "claude-desktop-3p-code",
            native_session_id,
            target_path,
            extra_home,
            cwd,
            now_ms,
        )
    }
}

/// Discover all real `<org_id>/<user_id>` directories under `claude-code-sessions/`
/// for BOTH official `Claude` AND `Claude-3p` given either a user `home_root` OR a direct
/// `Claude`/`Claude-3p` app-support root. Never returns bogus staged dirs when real dirs exist!
pub fn discover_claude_desktop_code_session_dirs_from_root(root: &Path) -> Vec<PathBuf> {
    let mut app_roots = Vec::new();
    if root.join("claude-code-sessions").is_dir() {
        app_roots.push(root.to_path_buf());
    } else {
        for base in [
            root.join("Library").join("Application Support"),
            root.join(".config"),
            root.join("AppData").join("Roaming"),
        ] {
            for name in ["Claude", "Claude-3p"] {
                let cand = base.join(name);
                if cand.join("claude-code-sessions").is_dir() {
                    app_roots.push(cand);
                }
            }
        }
    }

    let mut out = Vec::new();
    for app_root in app_roots {
        let ccs = app_root.join("claude-code-sessions");
        let Ok(orgs) = fs::read_dir(&ccs) else {
            continue;
        };
        let mut org_paths: Vec<PathBuf> = orgs.flatten().map(|e| e.path()).collect();
        org_paths.sort();
        for org_dir in org_paths {
            if !org_dir.is_dir() {
                continue;
            }
            let org_name = org_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
            if org_name.is_empty() || org_name.starts_with('.') || org_name == DEFAULT_3P_DEVICE_ID
            {
                continue;
            }
            let Ok(users) = fs::read_dir(&org_dir) else {
                continue;
            };
            let mut user_paths: Vec<PathBuf> = users.flatten().map(|e| e.path()).collect();
            user_paths.sort();
            for user_dir in user_paths {
                if !user_dir.is_dir() {
                    continue;
                }
                let uname = user_dir.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if uname.is_empty() || uname.starts_with('.') || uname == DEFAULT_3P_ORG_ID {
                    continue;
                }
                out.push(user_dir);
            }
        }
    }
    out
}

/// Safely mirror a projected session into an existing OpenCode v2.4+ `opencode.db` SQLite store
/// (`project` + `session_v2` + `session_message` + `session_part`) inside a bounded `busy_timeout`
/// WAL transaction. Never creates an unmigrated `opencode.db`, and fails cleanly with
/// `StoreError::Conflict` if an active OpenCode daemon holds a SQLite write lock.
pub fn upsert_opencode_v2_db_session(
    opencode_db_path: &Path,
    native_session_id: &str,
    workspace_cwd: &str,
    title: &str,
    turns: &[(String, String)],
    now_ms: i64,
) -> Result<bool, StoreError> {
    if !opencode_db_path.is_file() {
        return Ok(false);
    }
    let mut conn = Connection::open_with_flags(
        opencode_db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(std::time::Duration::from_millis(1_000))?;

    let has_v2: bool = conn
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session_v2'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    let has_v1: bool = if has_v2 {
        false
    } else {
        conn.query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='session'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false)
    };
    if !has_v2 && !has_v1 {
        return Ok(false);
    }

    let tx = match conn.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            return Err(StoreError::Conflict(format!(
                "opencode.db busy (active OpenCode process holds write lock): {}",
                opencode_db_path.display()
            )));
        }
        Err(e) => return Err(StoreError::Sql(e)),
    };

    let canon_ws = canonicalize_workspace_cwd(workspace_cwd);
    let dir_val = if canon_ws.is_empty() {
        workspace_cwd.to_string()
    } else {
        canon_ws
    };

    // Match existing project row by worktree, falling back to `global` (creating it if absent)
    let project_id: String = tx
        .query_row(
            "SELECT id FROM project WHERE worktree = ?1 LIMIT 1",
            [&dir_val],
            |r| r.get::<_, String>(0),
        )
        .optional()?
        .or_else(|| {
            tx.query_row(
                "SELECT id FROM project WHERE id = 'global' LIMIT 1",
                [],
                |r| r.get::<_, String>(0),
            )
            .optional()
            .ok()
            .flatten()
        })
        .unwrap_or_else(|| "global".to_string());

    let proj_exists: bool = tx
        .query_row("SELECT 1 FROM project WHERE id = ?1", [&project_id], |_| {
            Ok(true)
        })
        .optional()?
        .unwrap_or(false);
    if !proj_exists {
        let mut pcols = std::collections::HashSet::new();
        {
            let mut stmt = tx.prepare("PRAGMA table_info(project)")?;
            let rows = stmt.query_map([], |r| r.get::<_, String>(1))?;
            for col in rows {
                pcols.insert(col?);
            }
        }
        let proj_name = Path::new(&dir_val)
            .file_name()
            .and_then(|n| n.to_str())
            .filter(|s| !s.trim().is_empty())
            .unwrap_or("nexus-project");
        if pcols.contains("sandboxes") && pcols.contains("vcs") && pcols.contains("name") {
            tx.execute(
                "INSERT INTO project(id, worktree, vcs, name, time_created, time_updated, sandboxes)
                 VALUES (?1, ?2, 'git', ?3, ?4, ?4, '[]')
                 ON CONFLICT(id) DO NOTHING",
                params![project_id, dir_val, proj_name, now_ms],
            )?;
        } else if pcols.contains("name") {
            tx.execute(
                "INSERT INTO project(id, worktree, name, time_created, time_updated)
                 VALUES (?1, ?2, ?3, ?4, ?4)
                 ON CONFLICT(id) DO NOTHING",
                params![project_id, dir_val, proj_name, now_ms],
            )?;
        } else {
            tx.execute(
                "INSERT INTO project(id, worktree, time_created, time_updated)
                 VALUES (?1, ?2, ?3, ?3)
                 ON CONFLICT(id) DO NOTHING",
                params![project_id, dir_val, now_ms],
            )?;
        }
    }

    // Keep OpenCode v2 `project_directory` table synchronized when present (`P2-5`: skip `global`,
    // and match real host column values `type = NULL`, `strategy = NULL | 'git_worktree'`)
    let has_proj_dir: bool = tx
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='project_directory'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if has_proj_dir && project_id != "global" && !dir_val.trim().is_empty() {
        let strategy_opt: Option<&str> =
            if dir_val.contains("worktree") || dir_val.contains("/.t3/worktrees/") {
                Some("git_worktree")
            } else {
                None
            };
        tx.execute(
            "INSERT OR IGNORE INTO project_directory(project_id, directory, type, strategy, time_created)
             VALUES (?1, ?2, NULL, ?3, ?4)",
            params![project_id, dir_val, strategy_opt, now_ms],
        )?;
    }

    let oc_sid = if native_session_id.starts_with("ses_") {
        native_session_id.to_string()
    } else {
        format!("ses_{}", &sha256_hex(native_session_id.as_bytes())[..26])
    };
    let slug = format!("nxm-{}", &sha256_hex(oc_sid.as_bytes())[..8]);

    if has_v2 {
        tx.execute(
            "INSERT INTO session_v2(
                id, project_id, slug, directory, title, version, time_created, time_updated
             ) VALUES (?1, ?2, ?3, ?4, ?5, '2.4.1', ?6, ?6)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                directory = excluded.directory,
                time_updated = MAX(session_v2.time_updated, excluded.time_updated)",
            params![oc_sid, project_id, slug, dir_val, title, now_ms],
        )?;

        for (idx, (role, text)) in turns.iter().enumerate() {
            let mid = format!("msg_{}_{idx:06}", &sha256_hex(oc_sid.as_bytes())[..12]);
            let msg_type = if role == "user" { "user" } else { "assistant" };
            let msg_data = serde_json::to_string(&json!({"role": msg_type})).unwrap();
            let part_data = serde_json::to_string(&json!({"type": "text", "text": text})).unwrap();
            let seq = (idx as i64) + 1;
            let ts = now_ms + (idx as i64);
            tx.execute(
                "INSERT OR REPLACE INTO session_message(id, session_id, type, seq, time_created, time_updated, data)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6)",
                params![mid, oc_sid, msg_type, seq, ts, msg_data],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO session_part(message_id, session_id, ordinal, type, time_created, time_updated, data)
                 VALUES (?1, ?2, 0, 'text', ?3, ?3, ?4)",
                params![mid, oc_sid, ts, part_data],
            )?;
        }

        // Advance `event_sequence` when present so OpenCode's v2 event log stays monotonic
        let has_ev_seq: bool = tx
            .query_row(
                "SELECT 1 FROM sqlite_master WHERE type='table' AND name='event_sequence'",
                [],
                |_| Ok(true),
            )
            .optional()?
            .unwrap_or(false);
        if has_ev_seq {
            let seq_val = (turns.len() as i64).max(1);
            tx.execute(
                "INSERT INTO event_sequence(aggregate_id, seq) VALUES (?1, ?2)
                 ON CONFLICT(aggregate_id) DO UPDATE SET seq = MAX(event_sequence.seq, excluded.seq)",
                params![oc_sid, seq_val],
            )?;
        }
    } else {
        tx.execute(
            "INSERT INTO session(
                id, project_id, slug, directory, title, version, time_created, time_updated
             ) VALUES (?1, ?2, ?3, ?4, ?5, '1.0.0', ?6, ?6)
             ON CONFLICT(id) DO UPDATE SET
                title = excluded.title,
                directory = excluded.directory,
                time_updated = MAX(session.time_updated, excluded.time_updated)",
            params![oc_sid, project_id, slug, dir_val, title, now_ms],
        )?;

        for (idx, (role, text)) in turns.iter().enumerate() {
            let mid = format!("msg_{}_{idx:06}", &sha256_hex(oc_sid.as_bytes())[..12]);
            let pid = format!("prt_{}_{idx:06}", &sha256_hex(oc_sid.as_bytes())[..12]);
            let msg_type = if role == "user" { "user" } else { "assistant" };
            let msg_data = serde_json::to_string(&json!({"role": msg_type})).unwrap();
            let part_data = serde_json::to_string(&json!({"type": "text", "text": text})).unwrap();
            let ts = now_ms + (idx as i64);
            tx.execute(
                "INSERT OR REPLACE INTO message(id, session_id, time_created, time_updated, data)
                 VALUES (?1, ?2, ?3, ?3, ?4)",
                params![mid, oc_sid, ts, msg_data],
            )?;
            tx.execute(
                "INSERT OR REPLACE INTO part(id, message_id, session_id, time_created, time_updated, data)
                 VALUES (?1, ?2, ?3, ?4, ?4, ?5)",
                params![pid, mid, oc_sid, ts, part_data],
            )?;
        }
    }

    tx.commit()?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    Ok(true)
}
