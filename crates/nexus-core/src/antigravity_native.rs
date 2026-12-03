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
    let norm = path_str.replace('\\', "/");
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
    let decoded = String::from_utf8_lossy(&out).into_owned();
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
    if let Some(u_start) = trimmed.find("<user_request>") {
        let body_start = u_start + "<user_request>".len();
        if let Some(u_end_rel) = trimmed[body_start..].find("</user_request>") {
            return trimmed[body_start..body_start + u_end_rel]
                .trim()
                .to_string();
        }
    }
    trimmed.to_string()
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
        if idx > max_idx {
            max_idx = idx;
        }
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
                    // Prefer final answer text (field 1 or field 8); skip pure thinking steps (field 3 only)
                    let raw_text =
                        pb_first_str(&pr_fields, 1).or_else(|| pb_first_str(&pr_fields, 8));
                    if let Some(txt) = raw_text {
                        let cleaned = txt.trim().to_string();
                        if !cleaned.is_empty() {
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

    // 1. Scan existing project JSONs for a matching `folderUri`
    if projects_dir.is_dir() {
        let mut candidates: Vec<PathBuf> = fs::read_dir(&projects_dir)
            .ok()
            .into_iter()
            .flatten()
            .filter_map(|e| e.ok().map(|x| x.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        candidates.sort();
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

    let traj_meta_blob =
        encode_trajectory_metadata_blob(conv_id, folder_uri, project_id, created_ms);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute("DELETE FROM trajectory_meta", [])?;
    tx.execute(
        "INSERT INTO trajectory_meta(trajectory_id, cascade_id, trajectory_type, source)
         VALUES (?1, ?2, 4, 1)",
        params![traj_id, conv_id],
    )?;
    tx.execute(
        "INSERT OR REPLACE INTO trajectory_metadata_blob(id, data) VALUES ('main', ?1)",
        params![&traj_meta_blob],
    )?;
    tx.execute("DELETE FROM steps", [])?;

    for (idx, (role, text, ts_iso)) in turns.iter().enumerate() {
        let step_ms = rfc3339_to_epoch_ms(ts_iso).unwrap_or(now_ms + idx as i64);
        let step_uuid = deterministic_uuid_v4(&format!("ag-step:{conv_id}:{idx}"));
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
            params![idx as i64, step_type, meta_pb, payload_pb],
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
    let step_count = turns.len() as i64;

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

    if has_raw_summary {
        tx.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, status, source, project_id, agent_name,
                parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                app_data_dir, raw_summary, group_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'CASCADE_RUN_STATUS_IDLE', '', ?7, '', ?8, 0, '', '', 0, 0, ?9, ?10, ?11, ?12, ?13)
             ON CONFLICT(conversation_id) DO UPDATE SET
                title = excluded.title,
                preview = excluded.preview,
                step_count = excluded.step_count,
                last_modified_time = excluded.last_modified_time,
                workspace_uris = excluded.workspace_uris,
                status = 'CASCADE_RUN_STATUS_IDLE',
                project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE conversation_summaries.project_id END,
                last_user_input_time = excluded.last_user_input_time,
                last_user_input_step_index = excluded.last_user_input_step_index,
                raw_summary = excluded.raw_summary",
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
        tx.execute(
            "INSERT INTO conversation_summaries (
                conversation_id, title, preview, step_count, last_modified_time,
                workspace_uris, status, source, project_id, agent_name,
                parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                app_data_dir, group_id
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, 'CASCADE_RUN_STATUS_IDLE', '', ?7, '', ?8, 0, '', '', 0, 0, ?9, ?10, ?11, ?12)
             ON CONFLICT(conversation_id) DO UPDATE SET
                title = excluded.title,
                preview = excluded.preview,
                step_count = excluded.step_count,
                last_modified_time = excluded.last_modified_time,
                workspace_uris = excluded.workspace_uris,
                status = 'CASCADE_RUN_STATUS_IDLE',
                project_id = CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE conversation_summaries.project_id END,
                last_user_input_time = excluded.last_user_input_time,
                last_user_input_step_index = excluded.last_user_input_step_index",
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
        let _ = tx.execute(
            "DELETE FROM conversations_fts WHERE conversation_id = ?1",
            [conv_id],
        );
        let mut user_body = String::new();
        let mut agent_body = String::new();
        let mut user_offsets: Vec<[i64; 2]> = Vec::new();
        let mut agent_offsets: Vec<[i64; 2]> = Vec::new();
        for (idx, (role, text, _)) in turns.iter().enumerate() {
            if role == "user" {
                user_offsets.push([idx as i64, user_body.len() as i64]);
                if !user_body.is_empty() {
                    user_body.push('\n');
                }
                user_body.push_str(text);
            } else {
                agent_offsets.push([idx as i64, agent_body.len() as i64]);
                if !agent_body.is_empty() {
                    agent_body.push('\n');
                }
                agent_body.push_str(text);
            }
        }
        let u_off_bytes = serde_json::to_vec(&user_offsets).unwrap_or_else(|_| b"[]".to_vec());
        let a_off_bytes = serde_json::to_vec(&agent_offsets).unwrap_or_else(|_| b"[]".to_vec());
        let last_step = (step_count - 1).max(0);
        let _ = tx.execute(
            "INSERT INTO conversations_fts (
                conversation_id, chunk_index, chunk_first_step, chunk_last_step,
                last_modified_time, step_count, last_step_created_at, archived,
                user_step_byte_offsets, agent_step_byte_offsets,
                title, workspace, project, user_body, agent_body
             ) VALUES (?1, 0, 0, ?2, ?3, ?4, ?3, 0, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                conv_id,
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
    fn file_uri_encode_decode_handles_spaces_and_cjk() {
        let p = "/Volumes/ChatGPT/Real World Interaction";
        let uri = encode_antigravity_file_uri(p);
        assert_eq!(uri, "file:///Volumes/ChatGPT/Real%20World%20Interaction");
        assert_eq!(decode_antigravity_file_uri(&uri).as_deref(), Some(p));
    }
}
