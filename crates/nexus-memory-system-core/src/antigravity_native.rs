//! Native Antigravity `2.x` Storage Engine (Zero-Dependency Protobuf Wire Codec +
//! `conversations/<uuid>.db` + `conversation_summaries.db` `raw_summary` & FTS5 +
//! `~/.gemini/config/projects/<project_uuid>.json` Project Registry + `annotations/*.pbtxt`).
//!
//! Empirically verified against live Antigravity `2.37.0`:
//! - Conversations live in `~/.gemini/antigravity/conversations/<uuid>.db` (SQLite WAL) with
//!   protobuf-encoded `steps` (`step_type = 14` UserInput, `step_type = 15` PlannerResponse)
//!   and `trajectory_metadata_blob`.
//! - The sidebar & search index live in `~/.gemini/antigravity/conversation_summaries.db`
//!   (`conversation_summaries.raw_summary` protobuf BLOB MUST be non-NULL!) + `conversations_fts`.
//! - Project-to-conversation binding lives in `~/.gemini/config/projects/<project_uuid>.json`
//!   (`projectResources.resources[*].folderUri` + `projectConversations.conversations[*]`).

use crate::adapters::{
    atomic_write_private, canonicalize_workspace_cwd, deterministic_uuid_v4, is_valid_uuid,
};
use crate::store::StoreError;
use crate::time_util::{epoch_ms_to_rfc3339, now_rfc3339_utc, rfc3339_to_epoch_ms};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::fs;
use std::path::{Path, PathBuf};

// ── Zero-Dependency Protobuf Wire Codec ──────────────────────────────────────

#[derive(Debug, Clone)]
pub enum PbValue {
    Varint(u64),
    Fixed64(u64),
    Bytes(Vec<u8>),
    Fixed32(u32),
}

pub fn encode_varint(mut v: u64, out: &mut Vec<u8>) {
    loop {
        let mut b = (v & 0x7f) as u8;
        v >>= 7;
        if v != 0 {
            b |= 0x80;
        }
        out.push(b);
        if v == 0 {
            break;
        }
    }
}

pub fn encode_field_varint(field: u32, v: u64, out: &mut Vec<u8>) {
    encode_varint((field as u64) << 3, out);
    encode_varint(v, out);
}

pub fn encode_field_bytes(field: u32, data: &[u8], out: &mut Vec<u8>) {
    encode_varint(((field as u64) << 3) | 2, out);
    encode_varint(data.len() as u64, out);
    out.extend_from_slice(data);
}

pub fn encode_field_str(field: u32, s: &str, out: &mut Vec<u8>) {
    encode_field_bytes(field, s.as_bytes(), out);
}

pub fn encode_timestamp_ms(ms: i64) -> Vec<u8> {
    let clamped = ms.max(0) as u64;
    let secs = clamped / 1_000;
    let nanos = (clamped % 1_000) * 1_000_000;
    let mut out = Vec::with_capacity(16);
    encode_field_varint(1, secs, &mut out);
    if nanos > 0 {
        encode_field_varint(2, nanos, &mut out);
    }
    out
}

pub fn decode_pb_fields(data: &[u8]) -> Result<Vec<(u32, PbValue)>, StoreError> {
    let mut i = 0usize;
    let n = data.len();
    let mut out = Vec::new();
    while i < n {
        let key = read_varint(data, &mut i)?;
        let field = (key >> 3) as u32;
        let wtype = (key & 7) as u8;
        if field == 0 {
            return Err(StoreError::State("invalid protobuf field number 0".into()));
        }
        match wtype {
            0 => {
                let v = read_varint(data, &mut i)?;
                out.push((field, PbValue::Varint(v)));
            }
            1 => {
                if i + 8 > n {
                    return Err(StoreError::State("truncated protobuf fixed64".into()));
                }
                let mut arr = [0u8; 8];
                arr.copy_from_slice(&data[i..i + 8]);
                i += 8;
                out.push((field, PbValue::Fixed64(u64::from_le_bytes(arr))));
            }
            2 => {
                let len = read_varint(data, &mut i)? as usize;
                if i + len > n {
                    return Err(StoreError::State("truncated protobuf bytes".into()));
                }
                out.push((field, PbValue::Bytes(data[i..i + len].to_vec())));
                i += len;
            }
            5 => {
                if i + 4 > n {
                    return Err(StoreError::State("truncated protobuf fixed32".into()));
                }
                let mut arr = [0u8; 4];
                arr.copy_from_slice(&data[i..i + 4]);
                i += 4;
                out.push((field, PbValue::Fixed32(u32::from_le_bytes(arr))));
            }
            other => {
                return Err(StoreError::State(format!(
                    "unsupported protobuf wire type {other}"
                )));
            }
        }
    }
    Ok(out)
}

fn read_varint(data: &[u8], i: &mut usize) -> Result<u64, StoreError> {
    let mut val = 0u64;
    let mut shift = 0u32;
    while *i < data.len() {
        let b = data[*i];
        *i += 1;
        val |= ((b & 0x7f) as u64) << shift;
        if (b & 0x80) == 0 {
            return Ok(val);
        }
        shift += 7;
        if shift >= 64 {
            return Err(StoreError::State("protobuf varint overflow".into()));
        }
    }
    Err(StoreError::State("truncated protobuf varint".into()))
}

fn pb_first_str(fields: &[(u32, PbValue)], target_field: u32) -> Option<String> {
    for (f, v) in fields {
        if *f == target_field {
            if let PbValue::Bytes(b) = v {
                if let Ok(s) = std::str::from_utf8(b) {
                    if !s.trim().is_empty() {
                        return Some(s.to_string());
                    }
                }
            }
        }
    }
    None
}

fn pb_first_bytes(fields: &[(u32, PbValue)], target_field: u32) -> Option<&[u8]> {
    for (f, v) in fields {
        if *f == target_field {
            if let PbValue::Bytes(b) = v {
                return Some(b.as_slice());
            }
        }
    }
    None
}

fn pb_decode_timestamp_ms(data: &[u8]) -> Option<i64> {
    let fields = decode_pb_fields(data).ok()?;
    let mut secs: u64 = 0;
    let mut nanos: u64 = 0;
    for (f, v) in fields {
        if let PbValue::Varint(n) = v {
            match f {
                1 => secs = n,
                2 => nanos = n,
                _ => {}
            }
        }
    }
    if secs == 0 {
        None
    } else {
        Some((secs as i64).saturating_mul(1_000) + ((nanos / 1_000_000) as i64))
    }
}

// ── URI & Datetime Helpers ───────────────────────────────────────────────────

/// Percent-encode a local path into an Antigravity `file:///...` URI (encoding spaces, `#`, `?`, `%`, and non-ASCII).
pub fn encode_antigravity_file_uri(path_str: &str) -> String {
    if path_str.starts_with("file://") {
        return path_str.to_string();
    }
    let stripped = path_str
        .strip_prefix(r"\\?\")
        .or_else(|| path_str.strip_prefix("//?/"))
        .unwrap_or(path_str);
    let norm = stripped.replace('\\', "/");
    let mut out = String::with_capacity(norm.len() + 16);
    out.push_str("file://");
    if !norm.starts_with('/') {
        out.push('/');
    }
    for &b in norm.as_bytes() {
        let keep =
            b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.' | b'~' | b':');
        if keep {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

pub fn decode_antigravity_file_uri(uri: &str) -> Option<String> {
    let trimmed = uri.trim();
    let rest = trimmed.strip_prefix("file://")?;
    let bytes = rest.as_bytes();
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
    let mut decoded = String::from_utf8_lossy(&out).into_owned();
    let b = decoded.as_bytes();
    if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        decoded.remove(0);
    }
    if decoded.is_empty() || decoded == "/" {
        None
    } else {
        Some(decoded)
    }
}

/// Format epoch ms into Antigravity SQLite `conversation_summaries` timestamp:
/// `YYYY-MM-DD HH:MM:SS.ffffff+00:00`.
pub fn epoch_ms_to_antigravity_sqlite_ts(ms: i64) -> String {
    let iso = epoch_ms_to_rfc3339(ms).unwrap_or_else(|_| now_rfc3339_utc());
    // Convert `2026-12-03T12:34:56.789Z` or `2026-12-03T12:34:56Z` -> `2026-12-03 12:34:56.789000+00:00`
    let base = iso.trim_end_matches('Z').replace('T', " ");
    if let Some((prefix, frac)) = base.split_once('.') {
        let mut padded = frac.to_string();
        while padded.len() < 6 {
            padded.push('0');
        }
        padded.truncate(6);
        format!("{prefix}.{padded}+00:00")
    } else {
        let sub_ms = (ms.rem_euclid(1_000)) as u64;
        format!("{base}.{:06}+00:00", sub_ms * 1_000)
    }
}

// ── Antigravity Protobuf Encoders ────────────────────────────────────────────

pub fn encode_workspace_info_pb(folder_uri: &str) -> Vec<u8> {
    let mut out = Vec::new();
    encode_field_str(1, folder_uri, &mut out);
    out
}

pub fn encode_trajectory_metadata_blob(
    conv_id: &str,
    folder_uri: &str,
    project_id: &str,
    created_ms: i64,
) -> Vec<u8> {
    let mut out = Vec::new();
    if !folder_uri.is_empty() {
        let ws = encode_workspace_info_pb(folder_uri);
        encode_field_bytes(1, &ws, &mut out);
    }
    encode_field_bytes(2, &encode_timestamp_ms(created_ms), &mut out);
    encode_field_str(6, conv_id, &mut out);
    if !folder_uri.is_empty() {
        encode_field_str(7, folder_uri, &mut out);
    }
    if !project_id.is_empty() {
        encode_field_str(18, project_id, &mut out);
    }
    out
}

fn encode_step_metadata_pb(step_uuid: &str, ts_ms: i64, source_code: u64) -> Vec<u8> {
    let mut out = Vec::new();
    encode_field_bytes(1, &encode_timestamp_ms(ts_ms), &mut out);
    encode_field_varint(3, source_code, &mut out);
    encode_field_str(12, step_uuid, &mut out);
    out
}

pub fn encode_user_step_blobs(text: &str, step_uuid: &str, ts_ms: i64) -> (Vec<u8>, Vec<u8>) {
    let meta = encode_step_metadata_pb(step_uuid, ts_ms, 4);
    let mut item_msg = Vec::new();
    encode_field_str(1, text, &mut item_msg);

    let mut user_input = Vec::new();
    encode_field_str(2, text, &mut user_input);
    encode_field_bytes(3, &item_msg, &mut user_input);

    let mut payload = Vec::new();
    encode_field_varint(1, 14, &mut payload);
    encode_field_varint(4, 3, &mut payload);
    encode_field_bytes(5, &meta, &mut payload);
    encode_field_bytes(19, &user_input, &mut payload);
    (meta, payload)
}

pub fn encode_planner_step_blobs(text: &str, step_uuid: &str, ts_ms: i64) -> (Vec<u8>, Vec<u8>) {
    let meta = encode_step_metadata_pb(step_uuid, ts_ms, 2);
    let mut planner = Vec::new();
    encode_field_str(1, text, &mut planner);
    encode_field_str(8, text, &mut planner);
    encode_field_varint(12, 2, &mut planner);

    let mut payload = Vec::new();
    encode_field_varint(1, 15, &mut payload);
    encode_field_varint(4, 3, &mut payload);
    encode_field_bytes(5, &meta, &mut payload);
    encode_field_bytes(20, &planner, &mut payload);
    (meta, payload)
}

#[allow(clippy::too_many_arguments)]
pub fn encode_raw_summary_blob(
    title: &str,
    step_count: u64,
    created_ms: i64,
    last_mod_ms: i64,
    last_user_ms: i64,
    last_user_idx: i64,
    traj_id: &str,
    folder_uri: &str,
    traj_meta_blob: &[u8],
) -> Vec<u8> {
    let mut out = Vec::new();
    encode_field_str(1, title, &mut out);
    encode_field_varint(2, step_count, &mut out);
    encode_field_bytes(3, &encode_timestamp_ms(last_mod_ms), &mut out);
    encode_field_str(4, traj_id, &mut out);
    encode_field_varint(5, 1, &mut out); // CASCADE_RUN_STATUS_IDLE
    encode_field_bytes(7, &encode_timestamp_ms(created_ms), &mut out);
    if !folder_uri.is_empty() {
        let ws = encode_workspace_info_pb(folder_uri);
        encode_field_bytes(9, &ws, &mut out);
    }
    encode_field_bytes(10, &encode_timestamp_ms(last_user_ms), &mut out);

    let mut ann = Vec::new();
    encode_field_str(1, title, &mut ann);
    encode_field_bytes(7, &encode_timestamp_ms(last_mod_ms), &mut ann);
    encode_field_bytes(15, &ann, &mut out);

    if last_user_idx >= 0 {
        encode_field_varint(16, last_user_idx as u64, &mut out);
    }
    if !traj_meta_blob.is_empty() {
        encode_field_bytes(17, traj_meta_blob, &mut out);
    }
    encode_field_varint(22, 4, &mut out);
    encode_field_varint(28, 4, &mut out);
    out
}

// ── Native Reader: `~/.gemini/antigravity/conversations/<uuid>.db` ───────────

#[derive(Debug, Clone)]
pub struct AntigravityDecodedTurn {
    pub step_idx: i64,
    pub role: String,
    pub text: String,
    pub timestamp_ms: i64,
}

fn clean_antigravity_user_text(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    // Strip T3 Code ACP system-instruction wrapper and unwrap `<user_request>...</user_request>`
    // so synced titles and message bubbles stay human-readable instead of XML boilerplate!
    while let Some(start) = s.find("<t3_code_instructions>") {
        if let Some(end_rel) = s[start..].find("</t3_code_instructions>") {
            let after = start + end_rel + "</t3_code_instructions>".len();
            s.replace_range(start..after, "");
        } else {
            break;
        }
    }
    while let Some(start) = s.find("<system-reminder") {
        if let Some(end_rel) = s[start..].find("</system-reminder>") {
            let after = start + end_rel + "</system-reminder>".len();
            s.replace_range(start..after, "");
        } else {
            break;
        }
    }
    let trimmed = s.trim();
    let unwrapped = if let Some(u_start) = trimmed.find("<user_request>") {
        let body_start = u_start + "<user_request>".len();
        if let Some(u_end_rel) = trimmed[body_start..].find("</user_request>") {
            trimmed[body_start..body_start + u_end_rel].trim()
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    // T3 Code injects synthetic `Context handoff (...): Provider context handoff. ...` preambles
    // before the user's real message (`\n\nUser message:\n<real prompt>`) when taking over or
    // switching providers. Strip the synthetic handoff digest and keep ONLY the real user prompt!
    if unwrapped.starts_with("Context handoff (")
        || unwrapped.starts_with("Provider context handoff.")
    {
        if let Some(marker_pos) = unwrapped.rfind("\n\nUser message:\n") {
            return unwrapped[marker_pos + "\n\nUser message:\n".len()..]
                .trim()
                .to_string();
        }
        if let Some(marker_pos) = unwrapped.rfind("\nUser message:\n") {
            return unwrapped[marker_pos + "\nUser message:\n".len()..]
                .trim()
                .to_string();
        }
        return String::new();
    }
    unwrapped.to_string()
}

/// Read user (`step_type = 14`) and planner response (`step_type = 15`) turns from a real
/// Antigravity `conversations/<uuid>.db` SQLite store.
pub fn read_antigravity_conv_db_turns(
    conv_db_path: &Path,
    after_step_idx: i64,
    fallback_ms: i64,
) -> Result<(Vec<AntigravityDecodedTurn>, i64), StoreError> {
    if !conv_db_path.is_file() {
        return Ok((Vec::new(), after_step_idx));
    }
    let ro = Connection::open_with_flags(
        conv_db_path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    let _ = ro.busy_timeout(std::time::Duration::from_millis(1_000));
    let has_steps: bool = ro
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='steps'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);
    if !has_steps {
        return Ok((Vec::new(), after_step_idx));
    }
    let mut stmt = ro.prepare(
        "SELECT idx, step_type, metadata, step_payload
         FROM steps
         WHERE idx > ?1 AND step_type IN (14, 15)
         ORDER BY idx ASC",
    )?;
    let rows = stmt.query_map([after_step_idx], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, Option<Vec<u8>>>(2)?,
            r.get::<_, Option<Vec<u8>>>(3)?,
        ))
    })?;

    let mut turns = Vec::new();
    let mut max_idx = after_step_idx;
    for row in rows {
        let (idx, step_type, meta_opt, payload_opt) = row?;
        let Some(payload_bytes) = payload_opt else {
            continue;
        };
        let Ok(top_fields) = decode_pb_fields(&payload_bytes) else {
            continue;
        };
        let ts_ms = meta_opt
            .as_deref()
            .or_else(|| pb_first_bytes(&top_fields, 5))
            .and_then(|mb| decode_pb_fields(mb).ok())
            .and_then(|mf| pb_first_bytes(&mf, 1).and_then(pb_decode_timestamp_ms))
            .unwrap_or(fallback_ms);

        if step_type == 14 {
            if let Some(ui_bytes) = pb_first_bytes(&top_fields, 19) {
                if let Ok(ui_fields) = decode_pb_fields(ui_bytes) {
                    let raw_text = pb_first_str(&ui_fields, 2).or_else(|| {
                        pb_first_bytes(&ui_fields, 3)
                            .and_then(|b| decode_pb_fields(b).ok())
                            .and_then(|f| pb_first_str(&f, 1))
                    });
                    if let Some(txt) = raw_text {
                        let cleaned = clean_antigravity_user_text(&txt);
                        if !cleaned.is_empty() {
                            if idx > max_idx {
                                max_idx = idx;
                            }
                            turns.push(AntigravityDecodedTurn {
                                step_idx: idx,
                                role: "user".into(),
                                text: cleaned,
                                timestamp_ms: ts_ms,
                            });
                        }
                    }
                }
            }
        } else if step_type == 15 {
            if let Some(pr_bytes) = pb_first_bytes(&top_fields, 20) {
                if let Ok(pr_fields) = decode_pb_fields(pr_bytes) {
                    // Prefer final answer text (field 1 or field 8); skip pure thinking /
                    // in-progress streaming steps WITHOUT advancing `max_idx` past them so
                    // once Antigravity flushes the final text in-place, the next poll ingests it!
                    let raw_text =
                        pb_first_str(&pr_fields, 1).or_else(|| pb_first_str(&pr_fields, 8));
                    if let Some(txt) = raw_text {
                        let cleaned = txt.trim().to_string();
                        if !cleaned.is_empty() {
                            if idx > max_idx {
                                max_idx = idx;
                            }
                            turns.push(AntigravityDecodedTurn {
                                step_idx: idx,
                                role: "assistant".into(),
                                text: cleaned,
                                timestamp_ms: ts_ms,
                            });
                        }
                    }
                }
            }
        }
    }
    Ok((turns, max_idx))
}

// ── Native Project Registry: `~/.gemini/config/projects/<uuid>.json` ─────────

/// Find an existing Antigravity project in `<gemini_home>/config/projects/*.json` whose
/// `folderUri` matches `ws_cwd`, OR create a clean native project JSON if none matches,
/// and idempotently register `conv_id` inside `projectConversations.conversations`.
/// Returns `(project_uuid, project_name)`.
pub fn resolve_or_register_antigravity_project(
    gemini_home: &Path,
    ws_cwd: &str,
    conv_id: &str,
    now_ms: i64,
) -> Result<(String, String), StoreError> {
    let projects_dir = gemini_home.join("config").join("projects");
    let canon_ws = canonicalize_workspace_cwd(ws_cwd);
    let effective_ws = if canon_ws.is_empty() {
        ws_cwd.to_string()
    } else {
        canon_ws
    };
    let folder_uri = encode_antigravity_file_uri(&effective_ws);
    let now_iso = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());

    // 1. Scan existing project JSONs: FIRST check if `conv_id` is ALREADY registered in ANY
    //    existing project (preserve its authentic project membership!), else match `folderUri`.
    if projects_dir.is_dir() {
        let mut candidates: Vec<PathBuf> = fs::read_dir(&projects_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        candidates.sort();
        for pfile in &candidates {
            let Ok(raw) = fs::read_to_string(pfile) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let has_conv = val
                .get("projectConversations")
                .and_then(|pc| pc.get("conversations"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter().any(|item| {
                        item.get("conversationId").and_then(Value::as_str) == Some(conv_id)
                    })
                })
                .unwrap_or(false);
            if has_conv {
                let pid = val
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .map(ToString::to_string)
                    .or_else(|| {
                        pfile
                            .file_stem()
                            .and_then(|s| s.to_str())
                            .map(ToString::to_string)
                    })
                    .unwrap_or_default();
                let pname = val
                    .get("name")
                    .and_then(Value::as_str)
                    .filter(|s| !s.trim().is_empty())
                    .unwrap_or("Workspace")
                    .to_string();
                return Ok((pid, pname));
            }
        }
        for pfile in candidates {
            let Ok(raw) = fs::read_to_string(&pfile) else {
                continue;
            };
            let Ok(mut val) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let matches_ws = val
                .get("projectResources")
                .and_then(|pr| pr.get("resources"))
                .and_then(Value::as_array)
                .map(|arr| {
                    arr.iter().any(|r| {
                        r.get("folderUri")
                            .and_then(Value::as_str)
                            .and_then(decode_antigravity_file_uri)
                            .map(|decoded| {
                                let d_canon = canonicalize_workspace_cwd(&decoded);
                                d_canon == effective_ws || decoded == effective_ws
                            })
                            .unwrap_or(false)
                    })
                })
                .unwrap_or(false);
            if !matches_ws {
                continue;
            }
            let pid = val
                .get("id")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .map(ToString::to_string)
                .or_else(|| {
                    pfile
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(ToString::to_string)
                })
                .unwrap_or_else(|| deterministic_uuid_v4(&format!("ag-proj:{effective_ws}")));
            let pname = val
                .get("name")
                .and_then(Value::as_str)
                .filter(|s| !s.trim().is_empty())
                .unwrap_or("Workspace")
                .to_string();

            // Idempotently add `conv_id` to `projectConversations.conversations` (at front so newest appears first)
            if let Some(root_obj) = val.as_object_mut() {
                let pc = root_obj
                    .entry("projectConversations")
                    .or_insert_with(|| json!({"conversations": []}));
                if let Some(pc_obj) = pc.as_object_mut() {
                    let arr = pc_obj
                        .entry("conversations")
                        .or_insert_with(|| Value::Array(Vec::new()));
                    if let Some(vec) = arr.as_array_mut() {
                        let already = vec.iter().any(|item| {
                            item.get("conversationId").and_then(Value::as_str) == Some(conv_id)
                        });
                        if !already {
                            vec.insert(0, json!({"conversationId": conv_id}));
                            root_obj.insert("updatedAt".into(), Value::String(now_iso.clone()));
                            let mut bytes = serde_json::to_vec_pretty(&val).unwrap();
                            bytes.push(b'\n');
                            atomic_write_private(&pfile, &bytes)?;
                        }
                    }
                }
            }
            return Ok((pid, pname));
        }
    }

    // 2. No existing project matched — create a clean native project JSON if workspace is valid
    if effective_ws.trim().is_empty() || effective_ws == "." || effective_ws == "/" {
        return Ok((String::new(), String::new()));
    }
    let pid = deterministic_uuid_v4(&format!("ag-proj:{effective_ws}"));
    let pname = Path::new(&effective_ws)
        .file_name()
        .and_then(|n| n.to_str())
        .filter(|s| !s.trim().is_empty())
        .unwrap_or("Workspace")
        .to_string();
    let proj_file = projects_dir.join(format!("{pid}.json"));
    let proj_json = json!({
        "id": pid,
        "name": pname,
        "projectConversations": {
            "conversations": [
                { "conversationId": conv_id }
            ]
        },
        "projectResources": {
            "resources": [
                { "folderUri": folder_uri }
            ]
        },
        "permissionGrants": {
            "permissionGrants": {},
            "v2Migrated": true
        },
        "updatedAt": now_iso,
        "backendType": "BACKEND_TYPE_LOCAL"
    });
    let mut bytes = serde_json::to_vec_pretty(&proj_json).unwrap();
    bytes.push(b'\n');
    atomic_write_private(&proj_file, &bytes)?;

    // Also append `pid` into Antigravity's `app_storage.json` (`projectsOrder`) if present!
    if let Some(home_dir) = gemini_home.parent() {
        let app_storage = home_dir
            .join("Library")
            .join("Application Support")
            .join("Antigravity")
            .join("app_storage.json");
        if app_storage.is_file() {
            if let Ok(raw) = fs::read_to_string(&app_storage) {
                if let Ok(mut storage_val) = serde_json::from_str::<Value>(&raw) {
                    if let Some(obj) = storage_val.as_object_mut() {
                        let mut order: Vec<String> = obj
                            .get("projectsOrder")
                            .and_then(Value::as_str)
                            .and_then(|s| serde_json::from_str::<Vec<String>>(s).ok())
                            .unwrap_or_default();
                        if !order.contains(&pid) {
                            order.insert(0, pid.clone());
                            if let Ok(encoded_order) = serde_json::to_string(&order) {
                                obj.insert("projectsOrder".into(), Value::String(encoded_order));
                                let mut sbytes = serde_json::to_vec_pretty(&storage_val).unwrap();
                                sbytes.push(b'\n');
                                let _ = atomic_write_private(&app_storage, &sbytes);
                            }
                        }
                    }
                }
            }
        }
    }

    Ok((pid, pname))
}

// ── Native Writer: `conversations/<uuid>.db` + `conversation_summaries.db` ───

/// Create/update an authentic Antigravity `conversations/<uuid>.db` SQLite WAL database
/// containing protobuf-encoded `steps` (`step_type = 14 / 15`), `trajectory_meta`,
/// `trajectory_metadata_blob`, and all auxiliary tables expected by Antigravity `2.x`.
#[allow(clippy::too_many_arguments)]
pub fn write_antigravity_conv_db(
    conv_db_path: &Path,
    conv_id: &str,
    traj_id: &str,
    project_id: &str,
    folder_uri: &str,
    turns: &[(String, String, String)], // (role, text, rfc3339_ts)
    created_ms: i64,
    now_ms: i64,
) -> Result<Vec<u8>, StoreError> {
    write_antigravity_conv_db_with_preserve(
        conv_db_path,
        conv_id,
        traj_id,
        project_id,
        folder_uri,
        turns,
        created_ms,
        now_ms,
        None,
    )
}

/// Non-destructive variant of `write_antigravity_conv_db`: when `preserve_base_max_idx` is
/// `Some(base_max_idx)`, ALL pre-existing native `steps WHERE idx <= base_max_idx`,
/// `trajectory_meta`, `trajectory_metadata_blob`, and auxiliary tables are kept 100% UNTOUCHED,
/// and continuation turns are inserted starting at `idx = base_max_idx + 1`!
#[allow(clippy::too_many_arguments)]
pub fn write_antigravity_conv_db_with_preserve(
    conv_db_path: &Path,
    conv_id: &str,
    traj_id: &str,
    project_id: &str,
    folder_uri: &str,
    turns: &[(String, String, String)], // (role, text, rfc3339_ts)
    created_ms: i64,
    now_ms: i64,
    preserve_base_max_idx: Option<i64>,
) -> Result<Vec<u8>, StoreError> {
    if let Some(parent) = conv_db_path.parent() {
        fs::create_dir_all(parent)?;
    }
    let mut conn = Connection::open(conv_db_path)?;
    conn.busy_timeout(std::time::Duration::from_millis(1_000))?;
    conn.execute_batch(
        "PRAGMA journal_mode=WAL;
         PRAGMA synchronous=NORMAL;
         PRAGMA user_version=1;
         CREATE TABLE IF NOT EXISTS `trajectory_meta` (`trajectory_id` text,`cascade_id` text,`trajectory_type` integer,`source` integer,PRIMARY KEY (`trajectory_id`));
         CREATE TABLE IF NOT EXISTS `steps` (`idx` integer,`step_type` integer NOT NULL DEFAULT 0,`status` integer NOT NULL DEFAULT 0,`has_subtrajectory` numeric NOT NULL DEFAULT false,`metadata` blob,`error_details` blob,`permissions` blob,`task_details` blob,`render_info` blob,`step_payload` blob,`step_format` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
         CREATE INDEX IF NOT EXISTS `idx_steps_status` ON `steps`(`status`);
         CREATE INDEX IF NOT EXISTS `idx_steps_step_type` ON `steps`(`step_type`);
         CREATE TABLE IF NOT EXISTS `gen_metadata` (`idx` integer,`data` blob,`size` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
         CREATE TABLE IF NOT EXISTS `executor_metadata` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
         CREATE TABLE IF NOT EXISTS `parent_references` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
         CREATE TABLE IF NOT EXISTS `trajectory_metadata_blob` (`id` text DEFAULT \"main\",`data` blob,PRIMARY KEY (`id`));
         CREATE TABLE IF NOT EXISTS `battle_mode_infos` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));",
    )?;

    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    let (traj_meta_blob, start_idx) = if let Some(base_max_idx) = preserve_base_max_idx {
        // Preserve existing `trajectory_meta`, `trajectory_metadata_blob`, and steps `0..=base_max_idx`!
        let existing_blob: Option<Vec<u8>> = tx
            .query_row(
                "SELECT data FROM trajectory_metadata_blob WHERE id = 'main'",
                [],
                |r| r.get(0),
            )
            .optional()?
            .filter(|b: &Vec<u8>| !b.is_empty());
        let blob = existing_blob.unwrap_or_else(|| {
            encode_trajectory_metadata_blob(conv_id, folder_uri, project_id, created_ms)
        });
        tx.execute("DELETE FROM steps WHERE idx > ?1", [base_max_idx])?;
        (blob, base_max_idx + 1)
    } else {
        let blob = encode_trajectory_metadata_blob(conv_id, folder_uri, project_id, created_ms);
        tx.execute("DELETE FROM trajectory_meta", [])?;
        tx.execute(
            "INSERT INTO trajectory_meta(trajectory_id, cascade_id, trajectory_type, source)
             VALUES (?1, ?2, 4, 1)",
            params![traj_id, conv_id],
        )?;
        tx.execute(
            "INSERT OR REPLACE INTO trajectory_metadata_blob(id, data) VALUES ('main', ?1)",
            params![&blob],
        )?;
        tx.execute("DELETE FROM steps", [])?;
        (blob, 0i64)
    };

    for (rel_idx, (role, text, ts_iso)) in turns.iter().enumerate() {
        let abs_idx = start_idx + (rel_idx as i64);
        let step_ms = rfc3339_to_epoch_ms(ts_iso).unwrap_or(now_ms + rel_idx as i64);
        let step_uuid = if preserve_base_max_idx.is_some() {
            deterministic_uuid_v4(&format!("ag-cont-step:{conv_id}:{abs_idx}"))
        } else {
            deterministic_uuid_v4(&format!("ag-step:{conv_id}:{abs_idx}"))
        };
        let (step_type, meta_pb, payload_pb) = if role == "user" {
            let (m, p) = encode_user_step_blobs(text, &step_uuid, step_ms);
            (14i64, m, p)
        } else {
            let (m, p) = encode_planner_step_blobs(text, &step_uuid, step_ms);
            (15i64, m, p)
        };
        tx.execute(
            "INSERT INTO steps(
                idx, step_type, status, has_subtrajectory,
                metadata, error_details, permissions, task_details, render_info,
                step_payload, step_format
             ) VALUES (?1, ?2, 3, 0, ?3, NULL, NULL, NULL, NULL, ?4, 0)",
            params![abs_idx, step_type, meta_pb, payload_pb],
        )?;
    }
    tx.commit()?;
    let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    Ok(traj_meta_blob)
}

/// Upsert an authentic row (WITH non-NULL `raw_summary` protobuf BLOB!) into Antigravity's
/// `conversation_summaries.db` + `conversations_fts`.
#[allow(clippy::too_many_arguments)]
pub fn upsert_antigravity_summary_and_fts(
    summaries_db_path: &Path,
    conv_id: &str,
    title: &str,
    preview: &str,
    folder_uri: &str,
    workspace_path: &str,
    project_id: &str,
    project_name: &str,
    parent_id: &str,
    group_id: &str,
    turns: &[(String, String, String)],
    last_user_idx: i64,
    last_user_ms: i64,
    now_ms: i64,
    raw_summary_blob: &[u8],
) -> Result<bool, StoreError> {
    upsert_antigravity_summary_and_fts_with_preserve(
        summaries_db_path,
        conv_id,
        title,
        preview,
        folder_uri,
        workspace_path,
        project_id,
        project_name,
        parent_id,
        group_id,
        turns,
        last_user_idx,
        last_user_ms,
        now_ms,
        raw_summary_blob,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn upsert_antigravity_summary_and_fts_with_preserve(
    summaries_db_path: &Path,
    conv_id: &str,
    title: &str,
    preview: &str,
    folder_uri: &str,
    workspace_path: &str,
    project_id: &str,
    project_name: &str,
    parent_id: &str,
    group_id: &str,
    turns: &[(String, String, String)],
    last_user_idx: i64,
    last_user_ms: i64,
    now_ms: i64,
    raw_summary_blob: &[u8],
    preserve_base_max_idx: Option<i64>,
) -> Result<bool, StoreError> {
    if !summaries_db_path.is_file() {
        return Ok(false);
    }
    let mut rw = Connection::open_with_flags(
        summaries_db_path,
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    rw.busy_timeout(std::time::Duration::from_millis(1_000))?;
    let cols: HashSet<String> = rw
        .prepare("PRAGMA table_info(conversation_summaries)")
        .ok()
        .and_then(|mut s| {
            s.query_map([], |r| r.get::<_, String>(1))
                .ok()
                .map(|rows| rows.filter_map(Result::ok).collect())
        })
        .unwrap_or_default();
    if !cols.contains("conversation_id")
        || !cols.contains("title")
        || !cols.contains("workspace_uris")
        || !cols.contains("last_modified_time")
        || !cols.contains("last_user_input_time")
    {
        return Ok(false);
    }
    let has_raw_summary = cols.contains("raw_summary");
    let has_fts: bool = rw
        .query_row(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversations_fts'",
            [],
            |_| Ok(true),
        )
        .optional()?
        .unwrap_or(false);

    let ws_uris_json = if folder_uri.is_empty() {
        "[]".to_string()
    } else {
        serde_json::to_string(&vec![folder_uri]).unwrap_or_else(|_| "[]".into())
    };
    let app_data_dir = summaries_db_path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|n| n.to_str())
        .unwrap_or("antigravity");
    let last_mod_sql_ts = epoch_ms_to_antigravity_sqlite_ts(now_ms);
    let last_user_sql_ts = epoch_ms_to_antigravity_sqlite_ts(last_user_ms);
    let base_count = preserve_base_max_idx.map(|m| m + 1).unwrap_or(0);
    let step_count = base_count + (turns.len() as i64);

    let tx = match rw.transaction_with_behavior(TransactionBehavior::Immediate) {
        Ok(t) => t,
        Err(rusqlite::Error::SqliteFailure(err, _))
            if matches!(
                err.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            ) =>
        {
            return Err(StoreError::Conflict(format!(
                "antigravity conversation_summaries.db busy: {}",
                summaries_db_path.display()
            )));
        }
        Err(e) => return Err(StoreError::Sql(e)),
    };

    let (title_update_expr, ws_update_expr, proj_update_expr) = if preserve_base_max_idx.is_some() {
        (
            "CASE WHEN conversation_summaries.title != '' THEN conversation_summaries.title ELSE excluded.title END",
            "CASE WHEN conversation_summaries.workspace_uris != '' AND conversation_summaries.workspace_uris != '[]' THEN conversation_summaries.workspace_uris ELSE excluded.workspace_uris END",
            "CASE WHEN conversation_summaries.project_id != '' THEN conversation_summaries.project_id ELSE excluded.project_id END",
        )
    } else {
        (
            "excluded.title",
            "excluded.workspace_uris",
            "CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE conversation_summaries.project_id END",
        )
    };

    if has_raw_summary {
        let sql = format!(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, status, source, project_id, agent_name,
                parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                app_data_dir, raw_summary, group_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'CASCADE_RUN_STATUS_IDLE', '', ?7, '', ?8, 0, '', '', 0, 0, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(conversation_id) DO UPDATE SET
                title = {title_update_expr},
                preview = excluded.preview,
                step_count = excluded.step_count,
                last_modified_time = excluded.last_modified_time,
                workspace_uris = {ws_update_expr},
                status = 'CASCADE_RUN_STATUS_IDLE',
                project_id = {proj_update_expr},
                last_user_input_time = excluded.last_user_input_time,
                last_user_input_step_index = excluded.last_user_input_step_index,
                raw_summary = excluded.raw_summary"
        );
        tx.execute(
            &sql,
            params![
                conv_id,
                title,
                preview,
                step_count,
                last_mod_sql_ts,
                ws_uris_json,
                project_id,
                parent_id,
                last_user_sql_ts,
                last_user_idx,
                app_data_dir,
                raw_summary_blob,
                group_id
            ],
        )?;
    } else {
        let sql = format!(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, status, source, project_id, agent_name,
                parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                app_data_dir, group_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'CASCADE_RUN_STATUS_IDLE', '', ?7, '', ?8, 0, '', '', 0, 0, ?9, ?10, ?11, ?12)
             ON CONFLICT(conversation_id) DO UPDATE SET
                title = {title_update_expr},
                preview = excluded.preview,
                step_count = excluded.step_count,
                last_modified_time = excluded.last_modified_time,
                workspace_uris = {ws_update_expr},
                status = 'CASCADE_RUN_STATUS_IDLE',
                project_id = {proj_update_expr},
                last_user_input_time = excluded.last_user_input_time,
                last_user_input_step_index = excluded.last_user_input_step_index"
        );
        tx.execute(
            &sql,
            params![
                conv_id,
                title,
                preview,
                step_count,
                last_mod_sql_ts,
                ws_uris_json,
                project_id,
                parent_id,
                last_user_sql_ts,
                last_user_idx,
                app_data_dir,
                group_id
            ],
        )?;
    }

    if has_fts {
        let (chunk_idx, chunk_first_step) = if let Some(base_max) = preserve_base_max_idx {
            // Preserve all original native FTS chunks (< 1000) and upsert continuation chunk 1000!
            let _ = tx.execute(
                "DELETE FROM conversations_fts WHERE conversation_id = ?1 AND chunk_index >= 1000",
                [conv_id],
            );
            (1000i64, base_max + 1)
        } else {
            let _ = tx.execute(
                "DELETE FROM conversations_fts WHERE conversation_id = ?1",
                [conv_id],
            );
            (0i64, 0i64)
        };
        let mut user_body = String::new();
        let mut agent_body = String::new();
        let mut user_offsets: Vec<[i64; 2]> = Vec::new();
        let mut agent_offsets: Vec<[i64; 2]> = Vec::new();
        for (idx, (role, text, _)) in turns.iter().enumerate() {
            let abs_step = chunk_first_step + (idx as i64);
            if role == "user" {
                user_offsets.push([abs_step, user_body.len() as i64]);
                if !user_body.is_empty() {
                    user_body.push('\n');
                }
                user_body.push_str(text);
            } else {
                agent_offsets.push([abs_step, agent_body.len() as i64]);
                if !agent_body.is_empty() {
                    agent_body.push('\n');
                }
                agent_body.push_str(text);
            }
        }
        let u_off_bytes = serde_json::to_vec(&user_offsets).unwrap_or_else(|_| b"[]".to_vec());
        let a_off_bytes = serde_json::to_vec(&agent_offsets).unwrap_or_else(|_| b"[]".to_vec());
        let last_step = (step_count - 1).max(chunk_first_step);
        let _ = tx.execute(
            "INSERT INTO conversations_fts (
                conversation_id, chunk_index, chunk_first_step, chunk_last_step,
                last_modified_time, step_count, last_step_created_at, archived,
                user_step_byte_offsets, agent_step_byte_offsets,
                title, workspace, project, user_body, agent_body
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?5, 0, ?7, ?8, ?9, ?10, ?11, ?12, ?13)",
            params![
                conv_id,
                chunk_idx,
                chunk_first_step,
                last_step,
                now_ms / 1_000,
                step_count,
                u_off_bytes,
                a_off_bytes,
                title,
                workspace_path,
                project_name,
                user_body,
                agent_body
            ],
        );
    }

    tx.commit()?;
    let _ = rw.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    Ok(true)
}

/// Write Antigravity `annotations/<uuid>.pbtxt`.
pub fn write_antigravity_annotation(
    ag_root: &Path,
    conv_id: &str,
    title: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    let ann_dir = ag_root.join("annotations");
    let escaped = title.replace('\\', "\\\\").replace('"', "\\\"");
    let secs = (now_ms.max(0) as u64) / 1_000;
    let nanos = ((now_ms.max(0) as u64) % 1_000) * 1_000_000;
    let body =
        format!("title:\"{escaped}\"  last_user_view_time:{{seconds:{secs}  nanos:{nanos}}}");
    atomic_write_private(&ann_dir.join(format!("{conv_id}.pbtxt")), body.as_bytes())?;
    Ok(())
}

/// Losslessly upsert `(conv_id, raw_summary_blob)` into Antigravity 2.x's
/// `agyhub_summaries_proto.pb` (`repeated MapEntry { string id = 1; bytes raw_summary = 2; } = 1`).
/// Without updating `agyhub_summaries_proto.pb`, Antigravity's hub daemon overwrites
/// `conversation_summaries.db` back to the stale cached `step_count`/`last_modified_time` on startup!
pub fn upsert_agyhub_summaries_proto(
    ag_root: &Path,
    conv_id: &str,
    raw_summary_blob: &[u8],
) -> Result<bool, StoreError> {
    let pb_path = ag_root.join("agyhub_summaries_proto.pb");
    if !pb_path.is_file() || raw_summary_blob.is_empty() {
        return Ok(false);
    }
    let existing = fs::read(&pb_path)?;
    let Ok(top_fields) = decode_pb_fields(&existing) else {
        return Ok(false);
    };
    let mut out = Vec::with_capacity(existing.len() + raw_summary_blob.len() + 64);
    for (field_num, val) in top_fields {
        if field_num == 1 {
            if let PbValue::Bytes(entry_bytes) = val {
                let is_target = decode_pb_fields(&entry_bytes)
                    .ok()
                    .and_then(|sub| pb_first_str(&sub, 1))
                    .map(|id| id == conv_id)
                    .unwrap_or(false);
                if is_target {
                    continue;
                }
                encode_field_bytes(1, &entry_bytes, &mut out);
                continue;
            }
        }
        match val {
            PbValue::Varint(v) => encode_field_varint(field_num, v, &mut out),
            PbValue::Bytes(b) => encode_field_bytes(field_num, &b, &mut out),
            PbValue::Fixed64(v) => {
                encode_varint(((field_num as u64) << 3) | 1, &mut out);
                out.extend_from_slice(&v.to_le_bytes());
            }
            PbValue::Fixed32(v) => {
                encode_varint(((field_num as u64) << 3) | 5, &mut out);
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    let mut new_entry = Vec::with_capacity(conv_id.len() + raw_summary_blob.len() + 16);
    encode_field_str(1, conv_id, &mut new_entry);
    encode_field_bytes(2, raw_summary_blob, &mut new_entry);
    encode_field_bytes(1, &new_entry, &mut out);
    atomic_write_private(&pb_path, &out)?;
    Ok(true)
}

/// Losslessly remove `conv_id` from Antigravity 2.x's `agyhub_summaries_proto.pb` so Antigravity's
/// hub daemon never resurrects a deleted/GC'd conversation back into `conversation_summaries.db`.
pub fn remove_agyhub_summaries_proto_entry(
    ag_root: &Path,
    conv_id: &str,
) -> Result<bool, StoreError> {
    let pb_path = ag_root.join("agyhub_summaries_proto.pb");
    if !pb_path.is_file() {
        return Ok(false);
    }
    let existing = fs::read(&pb_path)?;
    let Ok(top_fields) = decode_pb_fields(&existing) else {
        return Ok(false);
    };
    let mut out = Vec::with_capacity(existing.len());
    let mut removed = false;
    for (field_num, val) in top_fields {
        if field_num == 1 {
            if let PbValue::Bytes(entry_bytes) = val {
                let is_target = decode_pb_fields(&entry_bytes)
                    .ok()
                    .and_then(|sub| pb_first_str(&sub, 1))
                    .map(|id| id == conv_id)
                    .unwrap_or(false);
                if is_target {
                    removed = true;
                    continue;
                }
                encode_field_bytes(1, &entry_bytes, &mut out);
                continue;
            }
        }
        match val {
            PbValue::Varint(v) => encode_field_varint(field_num, v, &mut out),
            PbValue::Bytes(b) => encode_field_bytes(field_num, &b, &mut out),
            PbValue::Fixed64(v) => {
                encode_varint(((field_num as u64) << 3) | 1, &mut out);
                out.extend_from_slice(&v.to_le_bytes());
            }
            PbValue::Fixed32(v) => {
                encode_varint(((field_num as u64) << 3) | 5, &mut out);
                out.extend_from_slice(&v.to_le_bytes());
            }
        }
    }
    if removed {
        atomic_write_private(&pb_path, &out)?;
    }
    Ok(removed)
}

/// Remove `conv_id` from any `~/.gemini/config/projects/*.json` conversation list.
pub fn remove_antigravity_project_conversation(
    home_root: &Path,
    conv_id: &str,
) -> Result<usize, StoreError> {
    let projects_dir = home_root.join(".gemini").join("config").join("projects");
    if !projects_dir.is_dir() {
        return Ok(0);
    }
    let mut touched = 0usize;
    if let Ok(entries) = fs::read_dir(&projects_dir) {
        for ent in entries.flatten() {
            let p = ent.path();
            if p.extension().and_then(|e| e.to_str()) != Some("json") {
                continue;
            }
            let Ok(raw) = fs::read_to_string(&p) else {
                continue;
            };
            let Ok(mut doc) = serde_json::from_str::<serde_json::Value>(&raw) else {
                continue;
            };
            let mut changed = false;
            if let Some(arr) = doc
                .get_mut("conversation_ids")
                .and_then(serde_json::Value::as_array_mut)
            {
                let before = arr.len();
                arr.retain(|v| v.as_str() != Some(conv_id));
                if arr.len() != before {
                    changed = true;
                }
            }
            if changed {
                if let Ok(pretty) = serde_json::to_string_pretty(&doc) {
                    let _ = atomic_write_private(&p, pretty.as_bytes());
                    touched += 1;
                }
            }
        }
    }
    Ok(touched)
}

/// Ensure an Antigravity conversation ID is always a strict UUID (never `mesh-*`).
pub fn normalize_antigravity_conv_id(raw_id: &str) -> String {
    if is_valid_uuid(raw_id) {
        raw_id.to_string()
    } else {
        deterministic_uuid_v4(&format!("antigravity:{raw_id}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protobuf_roundtrip_user_and_planner_steps() {
        let ts = 1_796_300_000_123i64;
        let (um, up) = encode_user_step_blobs(
            "你好 Antigravity!",
            "11111111-1111-4111-8111-111111111111",
            ts,
        );
        assert!(!um.is_empty());
        let top = decode_pb_fields(&up).unwrap();
        let ui = pb_first_bytes(&top, 19).unwrap();
        let ui_f = decode_pb_fields(ui).unwrap();
        assert_eq!(pb_first_str(&ui_f, 2).as_deref(), Some("你好 Antigravity!"));

        let (_pm, pp) = encode_planner_step_blobs(
            "已收到同步会话！",
            "22222222-2222-4222-8222-222222222222",
            ts + 500,
        );
        let ptop = decode_pb_fields(&pp).unwrap();
        let pr = pb_first_bytes(&ptop, 20).unwrap();
        let pr_f = decode_pb_fields(pr).unwrap();
        assert_eq!(pb_first_str(&pr_f, 1).as_deref(), Some("已收到同步会话！"));
        assert_eq!(pb_first_str(&pr_f, 8).as_deref(), Some("已收到同步会话！"));
    }

    #[test]
    fn file_uri_encode_decode_handles_spaces_cjk_and_windows_drives() {
        let p = "/Volumes/ChatGPT/Real World Interaction";
        let uri = encode_antigravity_file_uri(p);
        assert_eq!(uri, "file:///Volumes/ChatGPT/Real%20World%20Interaction");
        assert_eq!(decode_antigravity_file_uri(&uri).as_deref(), Some(p));

        let win_uri = encode_antigravity_file_uri(r"\\?\C:\Users\Runner\My Repo");
        assert_eq!(win_uri, "file:///C:/Users/Runner/My%20Repo");
        assert_eq!(
            decode_antigravity_file_uri(&win_uri).as_deref(),
            Some("C:/Users/Runner/My Repo")
        );
    }

    #[test]
    fn clean_antigravity_user_text_unwraps_t3_instructions_and_context_handoff() {
        let raw = "<t3_code_instructions>\nInternal rules\n</t3_code_instructions>\n\n<user_request>\nContext handoff (manual_context):\nProvider context handoff. Thread: c1f46ab0.\nLong summary...\n\nUser message:\n继续排查 Mac 端问题\n</user_request>";
        assert_eq!(clean_antigravity_user_text(raw), "继续排查 Mac 端问题");

        let pure_handoff = "<user_request>\nContext handoff (manual_context):\nProvider context handoff.\n</user_request>";
        assert_eq!(clean_antigravity_user_text(pure_handoff), "");
    }

    #[test]
    fn agyhub_summaries_proto_upsert_and_remove_preserves_siblings() {
        let dir = std::env::temp_dir().join(format!("agyhub-rm-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("agyhub_summaries_proto.pb"), []).unwrap();

        let b1 = encode_raw_summary_blob(
            "Keep Me",
            2,
            1000,
            2000,
            1000,
            0,
            "id-keep",
            "file:///repo",
            &[],
        );
        let b2 = encode_raw_summary_blob(
            "Drop Me",
            2,
            1000,
            2000,
            1000,
            0,
            "id-drop",
            "file:///repo",
            &[],
        );
        assert!(upsert_agyhub_summaries_proto(&dir, "id-keep", &b1).unwrap());
        assert!(upsert_agyhub_summaries_proto(&dir, "id-drop", &b2).unwrap());
        assert!(remove_agyhub_summaries_proto_entry(&dir, "id-drop").unwrap());
        assert!(!remove_agyhub_summaries_proto_entry(&dir, "id-drop").unwrap());

        let raw = fs::read(dir.join("agyhub_summaries_proto.pb")).unwrap();
        let fields = decode_pb_fields(&raw).unwrap();
        let ids: Vec<String> = fields
            .iter()
            .filter_map(|(f, v)| {
                if *f == 1 {
                    if let PbValue::Bytes(eb) = v {
                        return decode_pb_fields(eb).ok().and_then(|s| pb_first_str(&s, 1));
                    }
                }
                None
            })
            .collect();
        assert_eq!(ids, vec!["id-keep".to_string()]);
        let _ = fs::remove_dir_all(&dir);
    }
}
