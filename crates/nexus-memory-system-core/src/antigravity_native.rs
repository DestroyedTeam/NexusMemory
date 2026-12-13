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

use crate::adapters::{atomic_write_private, deterministic_uuid_v4, is_valid_uuid};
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

fn pb_first_str_raw(fields: &[(u32, PbValue)], target_field: u32) -> Option<String> {
    for (f, v) in fields {
        if *f == target_field {
            if let PbValue::Bytes(b) = v {
                if let Ok(s) = std::str::from_utf8(b) {
                    return Some(s.to_string());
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

fn pb_all_bytes(fields: &[(u32, PbValue)], target_field: u32) -> Vec<&[u8]> {
    fields
        .iter()
        .filter_map(|(f, v)| {
            if *f == target_field {
                if let PbValue::Bytes(b) = v {
                    return Some(b.as_slice());
                }
            }
            None
        })
        .collect()
}

fn pb_first_varint(fields: &[(u32, PbValue)], target_field: u32) -> Option<u64> {
    for (f, v) in fields {
        if *f == target_field {
            if let PbValue::Varint(n) = v {
                return Some(*n);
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityToolCallSpec {
    pub call_id: String,
    pub tool_name: String,
    pub arguments_json: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityWriteGenericTool {
    pub call_id: String,
    pub tool_name: String,
    pub arguments_json: String,
    pub output: String,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub exit_code: Option<i64>,
    pub is_error: bool,
    pub summary: Option<String>,
    pub verb: Option<String>,
    pub icon: Option<String>,
    pub category: Option<String>,
    pub timestamp: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AntigravityWriteStep {
    UserInput {
        text: String,
        timestamp: String,
    },
    PlannerResponse {
        text: String,
        thinking: Option<String>,
        tool_calls: Vec<AntigravityToolCallSpec>,
        phase_code: u64, // 1 = commentary, 2 = final/tool-calling
        timestamp: String,
    },
    GenericTool(AntigravityWriteGenericTool),
}

fn encode_tool_call_pb(tc: &AntigravityToolCallSpec) -> Vec<u8> {
    let mut out = Vec::new();
    if !tc.call_id.is_empty() {
        encode_field_str(1, &tc.call_id, &mut out);
    }
    if !tc.tool_name.is_empty() {
        encode_field_str(2, &tc.tool_name, &mut out);
    }
    if !tc.arguments_json.is_empty() {
        encode_field_str(3, &tc.arguments_json, &mut out);
    }
    out
}

fn encode_step_metadata_with_tool_pb(
    step_uuid: &str,
    ts_ms: i64,
    source_code: u64,
    tool_call: Option<&AntigravityToolCallSpec>,
) -> Vec<u8> {
    let ts_pb = encode_timestamp_ms(ts_ms);
    let mut out = Vec::new();
    encode_field_bytes(1, &ts_pb, &mut out);
    encode_field_varint(3, source_code, &mut out);
    if let Some(tc) = tool_call {
        let tc_pb = encode_tool_call_pb(tc);
        encode_field_bytes(4, &tc_pb, &mut out);
    }
    encode_field_bytes(6, &ts_pb, &mut out); // viewable_at
    encode_field_bytes(7, &ts_pb, &mut out); // finished_generating_at
    encode_field_bytes(8, &ts_pb, &mut out); // completed_at
    encode_field_str(12, step_uuid, &mut out);
    encode_field_bytes(32, &ts_pb, &mut out); // started_at
    if let Some(tc) = tool_call {
        let low = tc.tool_name.to_ascii_lowercase();
        let tool_source = if low.starts_with("mcp_") || low.contains("mcp") {
            3u64
        } else {
            1u64
        };
        encode_field_varint(38, tool_source, &mut out);
    }
    out
}

fn encode_step_metadata_pb(step_uuid: &str, ts_ms: i64, source_code: u64) -> Vec<u8> {
    encode_step_metadata_with_tool_pb(step_uuid, ts_ms, source_code, None)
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
    encode_planner_step_blobs_rich(text, None, &[], None, 2, step_uuid, ts_ms)
}

pub fn encode_planner_step_blobs_rich(
    text: &str,
    thinking: Option<&str>,
    tool_calls: &[AntigravityToolCallSpec],
    message_id: Option<&str>,
    phase_code: u64,
    step_uuid: &str,
    ts_ms: i64,
) -> (Vec<u8>, Vec<u8>) {
    let meta = encode_step_metadata_pb(step_uuid, ts_ms, 2);
    let mut planner = Vec::new();
    if !text.is_empty() {
        encode_field_str(1, text, &mut planner);
    }
    let mut has_thinking = false;
    if let Some(th) = thinking.map(str::trim).filter(|s| !s.is_empty()) {
        encode_field_str(3, th, &mut planner);
        has_thinking = true;
    }
    if let Some(mid) = message_id.filter(|s| !s.is_empty()) {
        encode_field_str(6, mid, &mut planner);
    }
    for tc in tool_calls {
        let tc_pb = encode_tool_call_pb(tc);
        encode_field_bytes(7, &tc_pb, &mut planner);
    }
    if !text.is_empty() {
        encode_field_str(8, text, &mut planner);
    }
    if has_thinking {
        let mut dur = Vec::new();
        encode_field_varint(1, 1, &mut dur);
        encode_field_bytes(11, &dur, &mut planner);
    }
    encode_field_varint(12, phase_code, &mut planner);

    let mut payload = Vec::new();
    encode_field_varint(1, 15, &mut payload);
    encode_field_varint(4, 3, &mut payload);
    encode_field_bytes(5, &meta, &mut payload);
    encode_field_bytes(20, &planner, &mut payload);
    (meta, payload)
}

pub fn is_shell_tool_name(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    matches!(
        low.as_str(),
        "run_command"
            | "bash"
            | "shell"
            | "shell_command"
            | "exec_command"
            | "commandexecution"
            | "command_execution"
            | "execute_command"
            | "terminal"
    )
}

pub fn extract_command_from_args(args_json: &str) -> Option<String> {
    let val: Value = serde_json::from_str(args_json).ok()?;
    let obj = val.as_object()?;
    for key in ["CommandLine", "command", "cmd", "script"] {
        if let Some(s) = obj.get(key).and_then(Value::as_str) {
            if !s.trim().is_empty() {
                return Some(s.to_string());
            }
        }
    }
    None
}

fn infer_tool_display_meta(tool_name: &str) -> (&'static str, &'static str, &'static str) {
    let low = tool_name.trim().to_ascii_lowercase();
    if is_shell_tool_name(&low) {
        ("Ran", "terminal", "terminal")
    } else if low.contains("edit") || low.contains("patch") || low.contains("replace") {
        ("Edited", "edit_document", "files")
    } else if low.contains("write") || low.contains("create") {
        ("Created", "edit", "edits")
    } else if low.contains("read") || low.contains("view") || low.contains("cat") {
        ("Analyzed", "description", "files")
    } else if low.contains("search")
        || low.contains("grep")
        || low.contains("find")
        || low.contains("glob")
    {
        ("Searched", "travel_explore", "actions")
    } else if low.starts_with("mcp_") || low.contains("mcp") {
        ("MCP", "extension", "actions")
    } else {
        ("Executed", "build", "actions")
    }
}

/// Encode a native Antigravity 2.x `step_type = 132` (`GENERIC_TOOL`) step with full tool call
/// metadata (`f5.f4`), key-value params (`f140.f1`), raw output (`f140.f2.f1`), and native UI
/// renderable display card (`f140.f2.f3` — terminal `RunCommand` `f10.f3` for shell executions
/// and structured Markdown `**Arguments** / **Result**` `f10.f1` for file/MCP/search/edit tools).
pub fn encode_generic_tool_step_blobs(
    tool: &AntigravityWriteGenericTool,
    step_uuid: &str,
    ts_ms: i64,
    fallback_folder_uri: &str,
) -> (i64, Vec<u8>, Vec<u8>) {
    let tc_spec = AntigravityToolCallSpec {
        call_id: tool.call_id.clone(),
        tool_name: tool.tool_name.clone(),
        arguments_json: tool.arguments_json.clone(),
    };
    let meta = encode_step_metadata_with_tool_pb(step_uuid, ts_ms, 2, Some(&tc_spec));
    let status_code: i64 = if tool.is_error || tool.exit_code.unwrap_or(0) != 0 {
        7
    } else {
        3
    };

    let (def_verb, def_icon, def_cat) = infer_tool_display_meta(&tool.tool_name);
    let verb = tool
        .verb
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(def_verb);
    let icon = tool
        .icon
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(def_icon);
    let category = tool
        .category
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .unwrap_or(def_cat);

    let cmd_opt = tool
        .command
        .clone()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| extract_command_from_args(&tool.arguments_json));
    let is_terminal = is_shell_tool_name(&tool.tool_name) || cmd_opt.is_some();

    let mut f140 = Vec::new();
    // 1. Key-value params (`f140.f1` repeated)
    if let Ok(Value::Object(map)) = serde_json::from_str::<Value>(&tool.arguments_json) {
        for (k, v) in map.iter().take(12) {
            let v_str = match v {
                Value::String(s) => s.clone(),
                other => other.to_string(),
            };
            let capped: String = v_str.chars().take(4096).collect();
            let mut kv = Vec::new();
            encode_field_str(1, k, &mut kv);
            encode_field_str(2, &capped, &mut kv);
            encode_field_bytes(1, &kv, &mut f140);
        }
    }

    // 2. Display card (`f140.f2.f3`)
    let mut f3_display = Vec::new();
    encode_field_str(5, verb, &mut f3_display);
    encode_field_str(6, icon, &mut f3_display);
    encode_field_str(7, category, &mut f3_display);

    let title_str = tool
        .summary
        .as_deref()
        .filter(|s| !s.trim().is_empty())
        .or(cmd_opt.as_deref())
        .unwrap_or(&tool.tool_name);
    let title_short: String = title_str.chars().take(240).collect();
    let mut f9_title = Vec::new();
    encode_field_str(1, &title_short, &mut f9_title);
    encode_field_bytes(9, &f9_title, &mut f3_display);

    let mut f10_detail = Vec::new();
    let mut run_cmd_any_pb: Option<Vec<u8>> = None;
    if is_terminal {
        let cmd_text = cmd_opt.unwrap_or_else(|| tool.tool_name.clone());
        let cwd_uri = tool
            .cwd
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(encode_antigravity_file_uri)
            .unwrap_or_else(|| fallback_folder_uri.to_string());
        let exit_code = tool.exit_code.unwrap_or(if tool.is_error { 1 } else { 0 });
        let mut f10_f3 = Vec::new();
        encode_field_str(1, &cmd_text, &mut f10_f3);
        if !cwd_uri.is_empty() {
            encode_field_str(2, &cwd_uri, &mut f10_f3);
        }
        encode_field_varint(3, exit_code.max(0) as u64, &mut f10_f3);
        if !tool.output.is_empty() {
            encode_field_str(4, &tool.output, &mut f10_f3);
        }
        encode_field_bytes(3, &f10_f3, &mut f10_detail);

        // `f140.f2.f6` Any (`type.googleapis.com/exa.cortex.core.tools.RunCommand`)
        let mut rc_inner = Vec::new();
        encode_field_str(5, "zsh", &mut rc_inner);
        encode_field_str(6, &cmd_text, &mut rc_inner);
        let mut any_msg = Vec::new();
        encode_field_str(
            1,
            "type.googleapis.com/exa.cortex.core.tools.RunCommand",
            &mut any_msg,
        );
        encode_field_bytes(2, &rc_inner, &mut any_msg);
        run_cmd_any_pb = Some(any_msg);
    } else {
        // Native Antigravity Markdown card (`f10.f1`)
        let pretty_args = serde_json::from_str::<Value>(&tool.arguments_json)
            .ok()
            .and_then(|v| serde_json::to_string_pretty(&v).ok())
            .unwrap_or_else(|| tool.arguments_json.clone());
        let mut md = String::new();
        if !pretty_args.trim().is_empty() && pretty_args.trim() != "{}" {
            md.push_str("**Arguments**\n```json\n");
            md.push_str(&pretty_args);
            md.push_str("\n```");
        }
        if !tool.output.trim().is_empty() {
            if !md.is_empty() {
                md.push_str("\n\n");
            }
            md.push_str("**Result**\n```\n");
            md.push_str(&tool.output);
            md.push_str("\n```");
        }
        if md.is_empty() {
            md.push_str(&format!("`{}` completed", tool.tool_name));
        }
        encode_field_str(1, &md, &mut f10_detail);
    }
    encode_field_bytes(10, &f10_detail, &mut f3_display);

    // 3. Result wrapper (`f140.f2`)
    let mut f2_res = Vec::new();
    if !tool.output.is_empty() {
        encode_field_str(1, &tool.output, &mut f2_res);
    }
    encode_field_bytes(3, &f3_display, &mut f2_res);
    if let Some(any_pb) = run_cmd_any_pb {
        encode_field_bytes(6, &any_pb, &mut f2_res);
    }
    encode_field_bytes(2, &f2_res, &mut f140);

    let mut payload = Vec::new();
    encode_field_varint(1, 132, &mut payload);
    encode_field_varint(4, status_code as u64, &mut payload);
    encode_field_bytes(5, &meta, &mut payload);
    encode_field_bytes(140, &f140, &mut payload);
    (status_code, meta, payload)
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AntigravityDecodedStepKind {
    UserInput,
    Thinking,
    Assistant,
    ToolCall,
    ToolResult,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AntigravityDecodedStep {
    pub step_idx: i64,
    pub sub_idx: usize,
    pub kind: AntigravityDecodedStepKind,
    pub text: String,
    pub phase: Option<String>,
    pub call_id: Option<String>,
    pub tool_name: Option<String>,
    pub arguments_json: Option<String>,
    pub command: Option<String>,
    pub cwd: Option<String>,
    pub exit_code: Option<i64>,
    pub is_error: bool,
    pub summary: Option<String>,
    pub verb: Option<String>,
    pub icon: Option<String>,
    pub category: Option<String>,
    pub timestamp_ms: i64,
}

fn parse_markdown_tool_card(md: &str) -> (Option<String>, String) {
    let mut parsed_args: Option<String> = None;
    let mut parsed_res: Option<String> = None;
    if let Some(arg_pos) = md.find("**Arguments**") {
        let after = &md[arg_pos + "**Arguments**".len()..];
        if let Some(fence_start) = after.find("```") {
            let after_fence = &after[fence_start + 3..];
            let body_start = after_fence.find('\n').map(|i| i + 1).unwrap_or(0);
            let body = &after_fence[body_start..];
            if let Some(fence_end) = body.find("\n```") {
                let candidate = body[..fence_end].trim();
                if !candidate.is_empty() {
                    parsed_args = Some(candidate.to_string());
                }
            }
        }
    }
    if let Some(res_pos) = md.find("**Result**") {
        let after = &md[res_pos + "**Result**".len()..];
        if let Some(fence_start) = after.find("```") {
            let after_fence = &after[fence_start + 3..];
            let body_start = after_fence.find('\n').map(|i| i + 1).unwrap_or(0);
            let body = &after_fence[body_start..];
            if let Some(fence_end) = body.rfind("\n```") {
                parsed_res = Some(body[..fence_end].to_string());
            } else {
                parsed_res = Some(body.trim_end_matches("```").to_string());
            }
        }
    }
    (parsed_args, parsed_res.unwrap_or_else(|| md.to_string()))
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

fn cap_tool_output_utf8(s: String, max_bytes: usize) -> String {
    if s.len() <= max_bytes {
        return s;
    }
    let head_budget = (max_bytes * 3) / 4;
    let tail_budget = max_bytes / 4;
    let mut head_end = head_budget.min(s.len());
    while head_end > 0 && !s.is_char_boundary(head_end) {
        head_end -= 1;
    }
    let mut tail_start = s.len().saturating_sub(tail_budget);
    while tail_start < s.len() && !s.is_char_boundary(tail_start) {
        tail_start += 1;
    }
    if tail_start <= head_end {
        return s;
    }
    let omitted = tail_start - head_end;
    format!(
        "{}\n... [truncated {omitted} bytes] ...\n{}",
        &s[..head_end],
        &s[tail_start..]
    )
}

/// Read ALL rich steps (`step_type = 14` UserInput, `step_type = 15` PlannerResponse including
/// thinking + interim/final text + toolCalls, and `step_type = 132` GenericTool command executions,
/// file ops, MCP calls, arguments, exit codes & outputs) from a real Antigravity `conversations/<uuid>.db`.
pub fn read_antigravity_conv_db_steps(
    conv_db_path: &Path,
    after_step_idx: i64,
    fallback_ms: i64,
) -> Result<(Vec<AntigravityDecodedStep>, i64), StoreError> {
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
        "SELECT idx, step_type, status, metadata, error_details, step_payload
         FROM steps
         WHERE idx > ?1
         ORDER BY idx ASC",
    )?;
    let rows = stmt.query_map([after_step_idx], |r| {
        Ok((
            r.get::<_, i64>(0)?,
            r.get::<_, i64>(1)?,
            r.get::<_, i64>(2)?,
            r.get::<_, Option<Vec<u8>>>(3)?,
            r.get::<_, Option<Vec<u8>>>(4)?,
            r.get::<_, Option<Vec<u8>>>(5)?,
        ))
    })?;

    let mut steps: Vec<AntigravityDecodedStep> = Vec::new();
    let mut max_idx = after_step_idx;
    let mut emitted_call_ids: HashSet<String> = HashSet::new();
    // Maintain strict 1:1 `tool_call` <-> `tool_result` pairing invariant!
    // `(call_id, tool_name, planner_idx, planner_ts_ms)`
    let mut pending_calls: Vec<(String, String, i64, i64)> = Vec::new();
    let mut pending_batch_anchor: Option<(usize, i64)> = None;
    let mut hit_inflight_barrier = false;

    let drain_pending_calls = |steps: &mut Vec<AntigravityDecodedStep>,
                               pending_calls: &mut Vec<(String, String, i64, i64)>,
                               pending_batch_anchor: &mut Option<(usize, i64)>,
                               reason: &str| {
        for (sub_offset, (cid, tname, pidx, pts)) in pending_calls.drain(..).enumerate() {
            steps.push(AntigravityDecodedStep {
                step_idx: pidx,
                sub_idx: 1000 + sub_offset,
                kind: AntigravityDecodedStepKind::ToolResult,
                text: reason.to_string(),
                phase: None,
                call_id: Some(cid),
                tool_name: Some(tname),
                arguments_json: None,
                command: None,
                cwd: None,
                exit_code: Some(1),
                is_error: true,
                summary: Some(reason.to_string()),
                verb: None,
                icon: None,
                category: None,
                timestamp_ms: pts,
            });
        }
        *pending_batch_anchor = None;
    };

    for row in rows {
        let (idx, step_type, row_status, meta_opt, error_details_opt, payload_opt) = row?;
        let top_fields = payload_opt
            .as_deref()
            .and_then(|b| decode_pb_fields(b).ok());
        let top_status = top_fields
            .as_ref()
            .and_then(|tf| pb_first_varint(tf, 4))
            .unwrap_or(row_status.max(0) as u64);
        let eff_status = if row_status > 0 {
            row_status as u64
        } else {
            top_status
        };
        // CRITICAL STREAMING WATERMARK BARRIER:
        // Never ingest in-flight/streaming steps (`0` UNSPECIFIED, `1` PENDING, `2` RUNNING,
        // `8` GENERATING, `9` WAITING, `11` QUEUED). Halt immediately WITHOUT advancing `max_idx`
        // so the next watcher tick ingests the completed `status = 3` (DONE) / `7` (ERROR) step
        // with zero mid-token truncation or broken Markdown!
        if matches!(eff_status, 0 | 1 | 2 | 8 | 9 | 11) || matches!(top_status, 1 | 2 | 8 | 9 | 11)
        {
            hit_inflight_barrier = true;
            break;
        }
        // Skip aborted/invalid NON-tool steps (`4` INVALID, `6` CANCELED, `12` INTERRUPTED) cleanly.
        // For `step_type == 132` (tool execution), fall through so its paired `ToolResult`
        // (`is_error: true`) is STILL emitted for the preceding `step_type = 15` `ChatToolCall`!
        if matches!(eff_status, 4 | 6 | 12) && step_type != 132 {
            if idx > max_idx {
                max_idx = idx;
            }
            continue;
        }
        // Non-conversational completed steps (e.g. `23` Checkpoint, `101` SystemMessage, `17` Error)
        // advance the cursor without blocking subsequent steps.
        if !matches!(step_type, 14 | 15 | 132) {
            if idx > max_idx {
                max_idx = idx;
            }
            continue;
        }
        let Some(top_fields) = top_fields else {
            if idx > max_idx {
                max_idx = idx;
            }
            continue;
        };
        let meta_bytes = meta_opt
            .as_deref()
            .or_else(|| pb_first_bytes(&top_fields, 5));
        let meta_fields = meta_bytes.and_then(|mb| decode_pb_fields(mb).ok());
        let ts_ms = meta_fields
            .as_ref()
            .and_then(|mf| pb_first_bytes(mf, 1).and_then(pb_decode_timestamp_ms))
            .unwrap_or(fallback_ms);

        if step_type == 14 {
            if !pending_calls.is_empty() {
                drain_pending_calls(
                    &mut steps,
                    &mut pending_calls,
                    &mut pending_batch_anchor,
                    "[Tool call terminated without execution result]",
                );
            }
            if let Some(ui_bytes) = pb_first_bytes(&top_fields, 19) {
                if let Ok(ui_fields) = decode_pb_fields(ui_bytes) {
                    let raw_text = pb_first_str(&ui_fields, 2).or_else(|| {
                        let parts: Vec<String> = pb_all_bytes(&ui_fields, 3)
                            .into_iter()
                            .filter_map(|b| decode_pb_fields(b).ok())
                            .filter_map(|f| pb_first_str(&f, 1))
                            .collect();
                        if parts.is_empty() {
                            None
                        } else {
                            Some(parts.join("\n"))
                        }
                    });
                    if let Some(txt) = raw_text {
                        let cleaned = clean_antigravity_user_text(&txt);
                        if !cleaned.is_empty() {
                            if idx > max_idx {
                                max_idx = idx;
                            }
                            steps.push(AntigravityDecodedStep {
                                step_idx: idx,
                                sub_idx: 0,
                                kind: AntigravityDecodedStepKind::UserInput,
                                text: cleaned,
                                phase: None,
                                call_id: None,
                                tool_name: None,
                                arguments_json: None,
                                command: None,
                                cwd: None,
                                exit_code: None,
                                is_error: false,
                                summary: None,
                                verb: None,
                                icon: None,
                                category: None,
                                timestamp_ms: ts_ms,
                            });
                        }
                    }
                }
            }
        } else if step_type == 15 {
            if !pending_calls.is_empty() {
                drain_pending_calls(
                    &mut steps,
                    &mut pending_calls,
                    &mut pending_batch_anchor,
                    "[Tool call terminated without execution result]",
                );
            }
            let planner_anchor = (steps.len(), max_idx);
            if let Some(pr_bytes) = pb_first_bytes(&top_fields, 20) {
                if let Ok(pr_fields) = decode_pb_fields(pr_bytes) {
                    let mut sub_idx = 0usize;
                    let mut produced_any = false;
                    // 1. Thinking / reasoning (`f20.f3`)
                    if let Some(th) = pb_first_str(&pr_fields, 3) {
                        let cleaned_th = th.trim().to_string();
                        if !cleaned_th.is_empty() {
                            produced_any = true;
                            steps.push(AntigravityDecodedStep {
                                step_idx: idx,
                                sub_idx,
                                kind: AntigravityDecodedStepKind::Thinking,
                                text: cleaned_th,
                                phase: None,
                                call_id: None,
                                tool_name: None,
                                arguments_json: None,
                                command: None,
                                cwd: None,
                                exit_code: None,
                                is_error: false,
                                summary: None,
                                verb: None,
                                icon: None,
                                category: None,
                                timestamp_ms: ts_ms,
                            });
                            sub_idx += 1;
                        }
                    }
                    // 2. Assistant response text (`f20.f1` / `f20.f8`, choosing whichever is richer)
                    let f1_opt = pb_first_str(&pr_fields, 1);
                    let f8_opt = pb_first_str(&pr_fields, 8);
                    let best_text = match (f1_opt, f8_opt) {
                        (Some(a), Some(b)) => {
                            if b.len() > a.len() {
                                Some(b)
                            } else {
                                Some(a)
                            }
                        }
                        (Some(a), None) => Some(a),
                        (None, Some(b)) => Some(b),
                        (None, None) => None,
                    };
                    let phase = match pb_first_varint(&pr_fields, 12) {
                        Some(1) => Some("commentary".to_string()),
                        _ => Some("final_answer".to_string()),
                    };
                    if let Some(txt) = best_text {
                        if !txt.trim().is_empty() {
                            // Preserve leading Markdown indentation (code blocks / nested lists);
                            // trim only trailing whitespace.
                            let cleaned = txt.trim_end().to_string();
                            produced_any = true;
                            steps.push(AntigravityDecodedStep {
                                step_idx: idx,
                                sub_idx,
                                kind: AntigravityDecodedStepKind::Assistant,
                                text: cleaned,
                                phase,
                                call_id: None,
                                tool_name: None,
                                arguments_json: None,
                                command: None,
                                cwd: None,
                                exit_code: None,
                                is_error: false,
                                summary: None,
                                verb: None,
                                icon: None,
                                category: None,
                                timestamp_ms: ts_ms,
                            });
                            sub_idx += 1;
                        }
                    }
                    // 3. Planner tool calls (`f20.f7` repeated)
                    for tc_bytes in pb_all_bytes(&pr_fields, 7) {
                        if let Ok(tc_fields) = decode_pb_fields(tc_bytes) {
                            let cid = pb_first_str(&tc_fields, 1)
                                .unwrap_or_else(|| format!("ag-call-{idx}-{sub_idx}"));
                            let tname =
                                pb_first_str(&tc_fields, 2).unwrap_or_else(|| "tool".to_string());
                            let args =
                                pb_first_str(&tc_fields, 3).unwrap_or_else(|| "{}".to_string());
                            let cmd = extract_command_from_args(&args);
                            produced_any = true;
                            emitted_call_ids.insert(cid.clone());
                            if pending_batch_anchor.is_none() {
                                pending_batch_anchor = Some(planner_anchor);
                            }
                            pending_calls.push((cid.clone(), tname.clone(), idx, ts_ms));
                            steps.push(AntigravityDecodedStep {
                                step_idx: idx,
                                sub_idx,
                                kind: AntigravityDecodedStepKind::ToolCall,
                                text: format!("tool:{tname}"),
                                phase: None,
                                call_id: Some(cid),
                                tool_name: Some(tname),
                                arguments_json: Some(args),
                                command: cmd,
                                cwd: None,
                                exit_code: None,
                                is_error: false,
                                summary: None,
                                verb: None,
                                icon: None,
                                category: None,
                                timestamp_ms: ts_ms,
                            });
                            sub_idx += 1;
                        }
                    }
                    if produced_any && idx > max_idx {
                        max_idx = idx;
                    }
                }
            }
        } else if step_type == 132 {
            // Generic tool execution + result (`meta.f4` ToolCall + `top.f140` GenericToolStep)
            let mut call_id: Option<String> = None;
            let mut tool_name: Option<String> = None;
            let mut args_json: Option<String> = None;
            if let Some(ref mf) = meta_fields {
                if let Some(tc_b) = pb_first_bytes(mf, 4) {
                    if let Ok(tcf) = decode_pb_fields(tc_b) {
                        call_id = pb_first_str(&tcf, 1);
                        tool_name = pb_first_str(&tcf, 2);
                        args_json = pb_first_str(&tcf, 3);
                    }
                }
            }

            let mut kv_args = serde_json::Map::new();
            let mut raw_output: Option<String> = None;
            let mut verb: Option<String> = None;
            let mut icon: Option<String> = None;
            let mut category: Option<String> = None;
            let mut summary: Option<String> = None;
            let mut command: Option<String> = None;
            let mut cwd: Option<String> = None;
            let mut exit_code: Option<i64> = None;
            let mut card_output: Option<String> = None;

            if let Some(f140_b) = pb_first_bytes(&top_fields, 140) {
                if let Ok(f140_f) = decode_pb_fields(f140_b) {
                    // Key-value params (`f140.f1` repeated)
                    for kv_b in pb_all_bytes(&f140_f, 1) {
                        if let Ok(kvf) = decode_pb_fields(kv_b) {
                            if let (Some(k), Some(v)) =
                                (pb_first_str(&kvf, 1), pb_first_str_raw(&kvf, 2))
                            {
                                kv_args.insert(k, Value::String(v));
                            }
                        }
                    }
                    // Result wrapper (`f140.f2`)
                    if let Some(f2_b) = pb_first_bytes(&f140_f, 2) {
                        if let Ok(f2_f) = decode_pb_fields(f2_b) {
                            raw_output = pb_first_str_raw(&f2_f, 1);
                            if let Some(f3_b) = pb_first_bytes(&f2_f, 3) {
                                if let Ok(f3_f) = decode_pb_fields(f3_b) {
                                    verb = pb_first_str(&f3_f, 5);
                                    icon = pb_first_str(&f3_f, 6);
                                    category = pb_first_str(&f3_f, 7);
                                    // `f9`: title / command / file URI summary
                                    for f9_b in pb_all_bytes(&f3_f, 9) {
                                        if let Ok(f9_f) = decode_pb_fields(f9_b) {
                                            if summary.is_none() {
                                                summary = pb_first_str(&f9_f, 1).or_else(|| {
                                                    pb_first_bytes(&f9_f, 2)
                                                        .and_then(|u| decode_pb_fields(u).ok())
                                                        .and_then(|uf| pb_first_str(&uf, 1))
                                                });
                                            }
                                        }
                                    }
                                    // `f10`: detail (terminal `f10.f3` OR Markdown card `f10.f1`)
                                    if let Some(f10_b) = pb_first_bytes(&f3_f, 10) {
                                        if let Ok(f10_f) = decode_pb_fields(f10_b) {
                                            if let Some(term_b) = pb_first_bytes(&f10_f, 3) {
                                                if let Ok(tf) = decode_pb_fields(term_b) {
                                                    command = pb_first_str(&tf, 1);
                                                    cwd = pb_first_str(&tf, 2).map(|u| {
                                                        decode_antigravity_file_uri(&u).unwrap_or(u)
                                                    });
                                                    exit_code =
                                                        pb_first_varint(&tf, 3).map(|n| n as i64);
                                                    card_output = pb_first_str_raw(&tf, 4);
                                                }
                                            } else if let Some(md) = pb_first_str(&f10_f, 1) {
                                                let (md_args, md_res) =
                                                    parse_markdown_tool_card(&md);
                                                if args_json.is_none() && md_args.is_some() {
                                                    args_json = md_args;
                                                }
                                                card_output = Some(md_res);
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }

            let eff_cid = call_id.unwrap_or_else(|| format!("ag-tool-{idx}"));
            let eff_tname = tool_name.unwrap_or_else(|| "tool".to_string());
            let eff_args = args_json.unwrap_or_else(|| {
                if !kv_args.is_empty() {
                    Value::Object(kv_args).to_string()
                } else if let Some(ref c) = command {
                    let mut m = serde_json::Map::new();
                    m.insert("CommandLine".into(), Value::String(c.clone()));
                    if let Some(ref d) = cwd {
                        m.insert("cwd".into(), Value::String(d.clone()));
                    }
                    Value::Object(m).to_string()
                } else if let Some(ref s) = summary {
                    json!({ "target": s }).to_string()
                } else {
                    "{}".to_string()
                }
            });
            if command.is_none() {
                command = extract_command_from_args(&eff_args);
            }
            let error_fallback = error_details_opt
                .as_deref()
                .or_else(|| pb_first_bytes(&top_fields, 31))
                .and_then(|eb| decode_pb_fields(eb).ok())
                .and_then(|ef| {
                    pb_first_str(&ef, 2)
                        .or_else(|| pb_first_str(&ef, 1))
                        .or_else(|| pb_first_str(&ef, 3))
                });
            let status_err_label = match eff_status {
                4 => Some("[Tool step invalid]".to_string()),
                6 => Some("[Tool step canceled]".to_string()),
                12 => Some("[Tool step interrupted]".to_string()),
                _ => None,
            };
            let eff_output_raw = card_output
                .filter(|s| !s.is_empty())
                .or(raw_output)
                .or(error_fallback)
                .or(status_err_label)
                .or_else(|| summary.clone())
                .unwrap_or_default();
            let eff_output = cap_tool_output_utf8(eff_output_raw, 65_536);
            let is_error = matches!(eff_status, 4 | 6 | 7 | 12)
                || top_status == 7
                || exit_code.unwrap_or(0) != 0;

            if idx > max_idx {
                max_idx = idx;
            }
            pending_calls.retain(|(cid, _, _, _)| cid != &eff_cid);
            if pending_calls.is_empty() {
                pending_batch_anchor = None;
            }
            let mut sub_idx = 0usize;
            if emitted_call_ids.insert(eff_cid.clone()) {
                steps.push(AntigravityDecodedStep {
                    step_idx: idx,
                    sub_idx,
                    kind: AntigravityDecodedStepKind::ToolCall,
                    text: format!("tool:{eff_tname}"),
                    phase: None,
                    call_id: Some(eff_cid.clone()),
                    tool_name: Some(eff_tname.clone()),
                    arguments_json: Some(eff_args),
                    command: command.clone(),
                    cwd: cwd.clone(),
                    exit_code: None,
                    is_error: false,
                    summary: summary.clone(),
                    verb: verb.clone(),
                    icon: icon.clone(),
                    category: category.clone(),
                    timestamp_ms: ts_ms,
                });
                sub_idx += 1;
            }
            steps.push(AntigravityDecodedStep {
                step_idx: idx,
                sub_idx,
                kind: AntigravityDecodedStepKind::ToolResult,
                text: eff_output,
                phase: None,
                call_id: Some(eff_cid),
                tool_name: Some(eff_tname),
                arguments_json: None,
                command,
                cwd,
                exit_code,
                is_error,
                summary,
                verb,
                icon,
                category,
                timestamp_ms: ts_ms,
            });
        }
    }
    if !pending_calls.is_empty() {
        let oldest_ts = pending_calls
            .iter()
            .map(|(_, _, _, ts)| *ts)
            .min()
            .unwrap_or(fallback_ms);
        if hit_inflight_barrier || fallback_ms.saturating_sub(oldest_ts) <= 30_000 {
            // Tool batch is still executing in-flight — rewind watermark before the planner
            // step so canonical NEVER receives an unpaired in-flight `tool_call`!
            if let Some((anchor_len, anchor_max)) = pending_batch_anchor {
                steps.truncate(anchor_len);
                max_idx = anchor_max;
            }
        } else {
            // Historical terminated turn whose `step_type = 132` was never recorded.
            drain_pending_calls(
                &mut steps,
                &mut pending_calls,
                &mut pending_batch_anchor,
                "[Tool call terminated without execution result]",
            );
        }
    }
    Ok((steps, max_idx))
}

/// Read user (`step_type = 14`) and planner response (`step_type = 15`) turns from a real
/// Antigravity `conversations/<uuid>.db` SQLite store (compatibility wrapper over
/// `read_antigravity_conv_db_steps`).
pub fn read_antigravity_conv_db_turns(
    conv_db_path: &Path,
    after_step_idx: i64,
    fallback_ms: i64,
) -> Result<(Vec<AntigravityDecodedTurn>, i64), StoreError> {
    let (steps, max_idx) =
        read_antigravity_conv_db_steps(conv_db_path, after_step_idx, fallback_ms)?;
    let turns = steps
        .into_iter()
        .filter_map(|s| match s.kind {
            AntigravityDecodedStepKind::UserInput => Some(AntigravityDecodedTurn {
                step_idx: s.step_idx,
                role: "user".into(),
                text: s.text,
                timestamp_ms: s.timestamp_ms,
            }),
            AntigravityDecodedStepKind::Assistant => Some(AntigravityDecodedTurn {
                step_idx: s.step_idx,
                role: "assistant".into(),
                text: s.text,
                timestamp_ms: s.timestamp_ms,
            }),
            _ => None,
        })
        .collect();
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
    // Normalize workspace path across worktrees, symlinks, and renamed macOS volume aliases
    // so Antigravity never registers two project JSONs for the same canonical folder!
    let canon_ws = crate::adapters::normalize_workspace_alias_path(ws_cwd);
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
        // Prefer projects that already have conversations or exist in `projectsOrder` when
        // deduplicating same-URI candidates.
        let mut matched_projects: Vec<(bool, bool, usize, PathBuf, Value)> = Vec::new();
        for pfile in candidates {
            let Ok(raw) = fs::read_to_string(&pfile) else {
                continue;
            };
            let Ok(val) = serde_json::from_str::<Value>(&raw) else {
                continue;
            };
            let matched_root_idx = val
                .get("projectResources")
                .and_then(|pr| pr.get("resources"))
                .and_then(Value::as_array)
                .and_then(|arr| {
                    arr.iter().position(|r| {
                        r.get("folderUri")
                            .and_then(Value::as_str)
                            .and_then(decode_antigravity_file_uri)
                            .map(|decoded| {
                                let d_canon =
                                    crate::adapters::normalize_workspace_alias_path(&decoded);
                                d_canon == effective_ws || decoded == effective_ws
                            })
                            .unwrap_or(false)
                    })
                });
            let Some(root_idx) = matched_root_idx else {
                continue;
            };
            let conv_len = val
                .pointer("/projectConversations/conversations")
                .and_then(Value::as_array)
                .map(|a| a.len())
                .unwrap_or(0);
            // P2-2: primary-root (`root_idx == 0`) matches strictly outrank secondary-root matches!
            matched_projects.push((
                root_idx > 0,
                conv_len == 0,
                usize::MAX - conv_len,
                pfile,
                val,
            ));
        }
        matched_projects.sort_by(|a, b| {
            a.0.cmp(&b.0)
                .then(a.1.cmp(&b.1))
                .then(a.2.cmp(&b.2))
                .then(a.3.cmp(&b.3))
        });
        if let Some((_, _, _, pfile, mut val)) = matched_projects.into_iter().next() {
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

    // Also append `pid` into Antigravity's platform `app_storage.json` (`projectsOrder`) if present! (`P2-2`)
    if let Some(home_dir) = gemini_home.parent() {
        for app_storage in antigravity_app_storage_candidates(home_dir) {
            if !app_storage.is_file() {
                continue;
            }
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
                                atomic_write_private(&app_storage, &sbytes)?;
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
    let steps: Vec<AntigravityWriteStep> = turns
        .iter()
        .map(|(role, text, ts)| {
            if role == "user" {
                AntigravityWriteStep::UserInput {
                    text: text.clone(),
                    timestamp: ts.clone(),
                }
            } else {
                AntigravityWriteStep::PlannerResponse {
                    text: text.clone(),
                    thinking: None,
                    tool_calls: Vec::new(),
                    phase_code: 2,
                    timestamp: ts.clone(),
                }
            }
        })
        .collect();
    write_antigravity_conv_db_steps_with_preserve(
        conv_db_path,
        conv_id,
        traj_id,
        project_id,
        folder_uri,
        &steps,
        created_ms,
        now_ms,
        preserve_base_max_idx,
    )
}

/// Full-fidelity Antigravity `2.x` writer supporting `step_type = 14` (UserInput),
/// `step_type = 15` (PlannerResponse with `thinking`, `response`, `toolCalls`), AND
/// `step_type = 132` (GenericTool command executions, file ops, MCP calls & results).
#[allow(clippy::too_many_arguments)]
pub fn write_antigravity_conv_db_steps_with_preserve(
    conv_db_path: &Path,
    conv_id: &str,
    traj_id: &str,
    project_id: &str,
    folder_uri: &str,
    steps: &[AntigravityWriteStep],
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

    let conv_short: String = conv_id.chars().take(8).collect();
    for (rel_idx, step) in steps.iter().enumerate() {
        let abs_idx = start_idx + (rel_idx as i64);
        let step_uuid = if preserve_base_max_idx.is_some() {
            deterministic_uuid_v4(&format!("ag-cont-step:{conv_id}:{abs_idx}"))
        } else {
            deterministic_uuid_v4(&format!("ag-step:{conv_id}:{abs_idx}"))
        };
        let (step_type, status_code, meta_pb, payload_pb) = match step {
            AntigravityWriteStep::UserInput { text, timestamp } => {
                let step_ms = rfc3339_to_epoch_ms(timestamp).unwrap_or(now_ms + rel_idx as i64);
                let (m, p) = encode_user_step_blobs(text, &step_uuid, step_ms);
                (14i64, 3i64, m, p)
            }
            AntigravityWriteStep::PlannerResponse {
                text,
                thinking,
                tool_calls,
                phase_code,
                timestamp,
            } => {
                let step_ms = rfc3339_to_epoch_ms(timestamp).unwrap_or(now_ms + rel_idx as i64);
                let msg_id = format!("plan_{conv_short}_{abs_idx}");
                let (m, p) = encode_planner_step_blobs_rich(
                    text,
                    thinking.as_deref(),
                    tool_calls,
                    Some(&msg_id),
                    *phase_code,
                    &step_uuid,
                    step_ms,
                );
                (15i64, 3i64, m, p)
            }
            AntigravityWriteStep::GenericTool(tool) => {
                let step_ms =
                    rfc3339_to_epoch_ms(&tool.timestamp).unwrap_or(now_ms + rel_idx as i64);
                let (st, m, p) =
                    encode_generic_tool_step_blobs(tool, &step_uuid, step_ms, folder_uri);
                (132i64, st, m, p)
            }
        };
        tx.execute(
            "INSERT INTO steps(
                idx, step_type, status, has_subtrajectory,
                metadata, error_details, permissions, task_details, render_info,
                step_payload, step_format
             ) VALUES (?1, ?2, ?3, 0, ?4, NULL, NULL, NULL, NULL, ?5, 0)",
            params![abs_idx, step_type, status_code, meta_pb, payload_pb],
        )?;
    }
    tx.commit()?;
    if preserve_base_max_idx.is_some() {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    } else {
        let _ = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE);");
    }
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
    let step_count = decode_pb_fields(raw_summary_blob)
        .ok()
        .and_then(|f| pb_first_varint(&f, 2))
        .map(|n| n as i64)
        .filter(|&n| n > 0)
        .unwrap_or_else(|| base_count + (turns.len() as i64));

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
                parent_conversation_id = CASE WHEN excluded.parent_conversation_id != '' THEN excluded.parent_conversation_id ELSE conversation_summaries.parent_conversation_id END,
                last_user_input_time = excluded.last_user_input_time,
                last_user_input_step_index = excluded.last_user_input_step_index,
                raw_summary = excluded.raw_summary,
                group_id = CASE WHEN excluded.group_id != '' THEN excluded.group_id ELSE conversation_summaries.group_id END"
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
                parent_conversation_id = CASE WHEN excluded.parent_conversation_id != '' THEN excluded.parent_conversation_id ELSE conversation_summaries.parent_conversation_id END,
                last_user_input_time = excluded.last_user_input_time,
                last_user_input_step_index = excluded.last_user_input_step_index,
                group_id = CASE WHEN excluded.group_id != '' THEN excluded.group_id ELSE conversation_summaries.group_id END"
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
            tx.execute(
                "DELETE FROM conversations_fts WHERE conversation_id = ?1 AND chunk_index >= 1000",
                [conv_id],
            )?;
            (1000i64, base_max + 1)
        } else {
            tx.execute(
                "DELETE FROM conversations_fts WHERE conversation_id = ?1",
                [conv_id],
            )?;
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
        tx.execute(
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
        )?;
    }

    tx.commit()?;
    let _ = rw.execute_batch("PRAGMA wal_checkpoint(PASSIVE);");
    Ok(true)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct AntigravityAnnotationMeta {
    pub title: Option<String>,
    pub project_id: Option<String>,
    pub group_id: Option<String>,
    pub conversation_group_id: Option<String>,
    pub tags: Vec<String>,
    pub pinned: bool,
    pub starred: bool,
}

fn unescape_pbtxt_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => out.push('\\'),
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn parse_pbtxt_entries(raw: &str) -> Vec<(String, String)> {
    let bytes = raw.as_bytes();
    let mut i = 0usize;
    let mut entries = Vec::new();
    while i < bytes.len() {
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let key_start = i;
        while i < bytes.len()
            && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'-')
        {
            i += 1;
        }
        if i == key_start {
            i += 1;
            continue;
        }
        let key = raw[key_start..i].to_string();
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i < bytes.len() && bytes[i] == b':' {
            i += 1;
        }
        while i < bytes.len() && bytes[i].is_ascii_whitespace() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let val_start = i;
        if bytes[i] == b'"' {
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                if bytes[i] == b'"' {
                    i += 1;
                    break;
                }
                i += 1;
            }
        } else if bytes[i] == b'{' {
            let mut depth = 0usize;
            while i < bytes.len() {
                if bytes[i] == b'"' {
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == b'\\' && i + 1 < bytes.len() {
                            i += 2;
                            continue;
                        }
                        if bytes[i] == b'"' {
                            i += 1;
                            break;
                        }
                        i += 1;
                    }
                    continue;
                }
                if bytes[i] == b'{' {
                    depth += 1;
                } else if bytes[i] == b'}' {
                    depth = depth.saturating_sub(1);
                    i += 1;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                i += 1;
            }
        } else {
            while i < bytes.len() && !bytes[i].is_ascii_whitespace() {
                i += 1;
            }
        }
        entries.push((key, raw[val_start..i].to_string()));
    }
    entries
}

/// Parse Antigravity `annotations/<uuid>.pbtxt` for `title`, `project_id`, `group_id`,
/// `conversation_group_id`, and `tags` (including `"section:<Name>"`).
pub fn parse_antigravity_annotation_pbtxt(path: &Path) -> Option<AntigravityAnnotationMeta> {
    let raw = fs::read_to_string(path).ok()?;
    let mut meta = AntigravityAnnotationMeta::default();
    for (k, v) in parse_pbtxt_entries(&raw) {
        let unquoted = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .map(unescape_pbtxt_str)
            .unwrap_or(v);
        match k.as_str() {
            "title" => meta.title = Some(unquoted),
            "project_id" => meta.project_id = Some(unquoted),
            "group_id" => meta.group_id = Some(unquoted),
            "conversation_group_id" => meta.conversation_group_id = Some(unquoted),
            "tags" if !unquoted.trim().is_empty() => {
                meta.tags.push(unquoted);
            }
            "pinned" => {
                meta.pinned = unquoted.eq_ignore_ascii_case("true") || unquoted == "1";
            }
            "starred" => {
                meta.starred = unquoted.eq_ignore_ascii_case("true") || unquoted == "1";
            }
            _ => {}
        }
    }
    Some(meta)
}

fn escape_pbtxt_str(s: &str) -> String {
    s.replace('\\', "\\\\")
        .replace('"', "\\\"")
        .replace('\n', "\\n")
        .replace('\r', "\\r")
}

/// Read-modify-write Antigravity `annotations/<uuid>.pbtxt`, preserving all existing user/app
/// fields (`starred`, `pinned`, `archived`, `permission_preset`, `tags`, `project_id`, `group_id`,
/// `conversation_group_id`) while updating `title`, `last_user_view_time`, and optional project/section.
pub fn write_antigravity_annotation_with_meta(
    ag_root: &Path,
    conv_id: &str,
    title: &str,
    project_id: Option<&str>,
    section_id: Option<&str>,
    section_name: Option<&str>,
    now_ms: i64,
) -> Result<(), StoreError> {
    let ann_dir = ag_root.join("annotations");
    let ann_path = ann_dir.join(format!("{conv_id}.pbtxt"));
    let mut entries = if ann_path.is_file() {
        fs::read_to_string(&ann_path)
            .map(|s| parse_pbtxt_entries(&s))
            .unwrap_or_default()
    } else {
        Vec::new()
    };

    let escaped_title = escape_pbtxt_str(title);
    let secs = (now_ms.max(0) as u64) / 1_000;
    let nanos = ((now_ms.max(0) as u64) % 1_000) * 1_000_000;
    let ts_val = format!("{{seconds:{secs}  nanos:{nanos}}}");

    let upsert_single = |entries: &mut Vec<(String, String)>, key: &str, val: String| {
        if let Some(pos) = entries.iter().position(|(k, _)| k == key) {
            entries[pos].1 = val;
        } else {
            entries.push((key.to_string(), val));
        }
    };

    upsert_single(&mut entries, "title", format!("\"{escaped_title}\""));
    upsert_single(&mut entries, "last_user_view_time", ts_val);

    if let Some(pid) = project_id.map(str::trim).filter(|s| !s.is_empty()) {
        let ep = escape_pbtxt_str(pid);
        upsert_single(&mut entries, "project_id", format!("\"{ep}\""));
    }
    if let Some(sid) = section_id.map(str::trim).filter(|s| !s.is_empty()) {
        let es = escape_pbtxt_str(sid);
        upsert_single(&mut entries, "conversation_group_id", format!("\"{es}\""));
    }
    // Strip any previously polluted UUID pseudo-tags (`tags:"section:<uuid>"`, ER-009)
    // AND when a new valid `section_name` is supplied, strip stale old `tags:"section:<OldName>"`
    // so moving a conversation between sections never leaves duplicate section tags (`P1-6`).
    let new_sec_name_opt = section_name
        .map(str::trim)
        .filter(|s| !s.is_empty() && !is_valid_uuid(s));
    entries.retain(|(k, v)| {
        if k != "tags" {
            return true;
        }
        let unquoted = v
            .strip_prefix('"')
            .and_then(|s| s.strip_suffix('"'))
            .map(unescape_pbtxt_str)
            .unwrap_or_else(|| v.clone());
        if let Some(sec_val) = unquoted.strip_prefix("section:") {
            let trimmed = sec_val.trim();
            if is_valid_uuid(trimmed) {
                return false;
            }
            if let Some(target_sname) = new_sec_name_opt {
                return trimmed.eq_ignore_ascii_case(target_sname);
            }
            true
        } else {
            true
        }
    });
    if let Some(sname) = new_sec_name_opt {
        let sec_tag_val = format!("\"section:{}\"", escape_pbtxt_str(sname));
        let already = entries
            .iter()
            .any(|(k, v)| k == "tags" && v == &sec_tag_val);
        if !already {
            entries.push(("tags".to_string(), sec_tag_val));
        }
    }

    let body = entries
        .into_iter()
        .map(|(k, v)| format!("{k}:{v}"))
        .collect::<Vec<_>>()
        .join("  ");
    atomic_write_private(&ann_path, body.as_bytes())?;
    Ok(())
}

/// Read native Antigravity 2.39+ `~/.gemini/config/config.json::conversationGroups.groups`
/// returning `group_id -> (name, conversationIds)`.
pub fn read_antigravity_conversation_groups(
    gemini_home: &Path,
) -> std::collections::BTreeMap<String, (String, Vec<String>)> {
    let mut out = std::collections::BTreeMap::new();
    let cfg_path = gemini_home.join("config").join("config.json");
    let Ok(raw) = fs::read_to_string(&cfg_path) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return out;
    };
    let Some(groups) = val
        .pointer("/conversationGroups/groups")
        .and_then(Value::as_object)
    else {
        return out;
    };
    for (gid, gval) in groups {
        let name = gval
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .to_string();
        if gid.trim().is_empty() || name.is_empty() || is_valid_uuid(&name) {
            continue;
        }
        let conv_ids: Vec<String> = gval
            .get("conversationIds")
            .and_then(Value::as_array)
            .map(|arr| {
                arr.iter()
                    .filter_map(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToString::to_string)
                    .collect()
            })
            .unwrap_or_default();
        out.insert(gid.clone(), (name, conv_ids));
    }
    out
}

/// Platform candidate paths for Antigravity's real `app_storage.json` (`projectsOrder`).
pub fn antigravity_app_storage_candidates(home_root: &Path) -> Vec<PathBuf> {
    vec![
        home_root
            .join("Library")
            .join("Application Support")
            .join("Antigravity")
            .join("app_storage.json"),
        home_root
            .join(".config")
            .join("Antigravity")
            .join("app_storage.json"),
        home_root
            .join("AppData")
            .join("Roaming")
            .join("Antigravity")
            .join("app_storage.json"),
    ]
}

/// Atomically read-modify-write `~/.gemini/config/config.json::conversationGroups.groups`
/// so Antigravity 2.39+ sidebar groups stay 100% consistent with `conversation_summaries.db::group_id`
/// and `annotations/<uuid>.pbtxt` (preserving all sibling keys like `plugins`, `sidecars`, `userSettings`).
/// Returns `Ok(Some(resolved_group_key))` — the actual matched or created group UUID in `config.json`
/// — so callers write the exact same `group_id` into `conversation_summaries.db` and `annotations/*.pbtxt`
/// (`P1-6`). Also removes `conv_id` from any other group when reassigned.
pub fn upsert_antigravity_conversation_group_member(
    gemini_home: &Path,
    group_id: &str,
    group_name: &str,
    conv_id: &str,
) -> Result<Option<String>, StoreError> {
    let gid_trim = group_id.trim();
    let gname_trim = group_name.trim();
    let cid_trim = conv_id.trim();
    if gid_trim.is_empty()
        || gname_trim.is_empty()
        || is_valid_uuid(gname_trim)
        || cid_trim.is_empty()
    {
        return Ok(None);
    }
    let cfg_path = gemini_home.join("config").join("config.json");
    let mut root = if cfg_path.is_file() {
        let raw = fs::read_to_string(&cfg_path)?;
        serde_json::from_str::<Value>(&raw).map_err(|e| {
            StoreError::State(format!(
                "invalid Antigravity config.json {}: {e}",
                cfg_path.display()
            ))
        })?
    } else {
        json!({})
    };
    let Some(root_obj) = root.as_object_mut() else {
        return Ok(None);
    };
    let cg = root_obj
        .entry("conversationGroups")
        .or_insert_with(|| json!({"groups": {}}));
    let Some(cg_obj) = cg.as_object_mut() else {
        return Ok(None);
    };
    let groups = cg_obj.entry("groups").or_insert_with(|| json!({}));
    let Some(groups_obj) = groups.as_object_mut() else {
        return Ok(None);
    };

    // Match by exact group_id first, else case-insensitive name to avoid duplicate sidebar groups
    let matched_key = if groups_obj.contains_key(gid_trim) {
        Some(gid_trim.to_string())
    } else {
        groups_obj
            .iter()
            .find(|(_, v)| {
                v.get("name")
                    .and_then(Value::as_str)
                    .map(|n| n.eq_ignore_ascii_case(gname_trim))
                    .unwrap_or(false)
            })
            .map(|(k, _)| k.clone())
    };
    let target_key = matched_key.unwrap_or_else(|| gid_trim.to_string());
    let next_order = groups_obj
        .values()
        .filter_map(|v| v.get("sortOrder").and_then(Value::as_i64))
        .max()
        .map(|m| m + 1)
        .unwrap_or(0);

    let mut changed = false;
    // P1-6: remove `cid_trim` from any OTHER group so moving a conversation leaves zero stale copies
    for (other_key, other_val) in groups_obj.iter_mut() {
        if other_key == &target_key {
            continue;
        }
        if let Some(arr) = other_val
            .get_mut("conversationIds")
            .and_then(Value::as_array_mut)
        {
            let before = arr.len();
            arr.retain(|v| v.as_str() != Some(cid_trim));
            if arr.len() != before {
                changed = true;
            }
        }
    }

    let entry = groups_obj.entry(target_key.clone()).or_insert_with(|| {
        changed = true;
        json!({
            "conversationIds": [],
            "name": gname_trim,
            "sortMode": "CONVERSATION_GROUP_SORT_MODE_LAST_UPDATED",
            "sortOrder": next_order
        })
    });
    if let Some(eobj) = entry.as_object_mut() {
        if eobj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .unwrap_or("")
            .is_empty()
        {
            eobj.insert("name".into(), Value::String(gname_trim.to_string()));
            changed = true;
        }
        let ids = eobj
            .entry("conversationIds")
            .or_insert_with(|| Value::Array(Vec::new()));
        if let Some(arr) = ids.as_array_mut() {
            if !arr.iter().any(|v| v.as_str() == Some(cid_trim)) {
                arr.push(Value::String(cid_trim.to_string()));
                changed = true;
            }
        }
    }
    if changed {
        let mut bytes = serde_json::to_vec_pretty(&root)
            .map_err(|e| StoreError::State(format!("encode Antigravity config.json: {e}")))?;
        bytes.push(b'\n');
        atomic_write_private(&cfg_path, &bytes)?;
    }
    Ok(Some(target_key))
}

/// Write Antigravity `annotations/<uuid>.pbtxt` (preserving any existing annotation fields).
pub fn write_antigravity_annotation(
    ag_root: &Path,
    conv_id: &str,
    title: &str,
    now_ms: i64,
) -> Result<(), StoreError> {
    write_antigravity_annotation_with_meta(ag_root, conv_id, title, None, None, None, now_ms)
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
            // Antigravity 2.x schema: `projectConversations.conversations[*].conversationId`
            if let Some(arr) = doc
                .get_mut("projectConversations")
                .and_then(|pc| pc.get_mut("conversations"))
                .and_then(serde_json::Value::as_array_mut)
            {
                let before = arr.len();
                arr.retain(|v| {
                    v.get("conversationId").and_then(serde_json::Value::as_str) != Some(conv_id)
                });
                if arr.len() != before {
                    changed = true;
                }
            }
            // Legacy fallback: top-level `conversation_ids`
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
                let pretty = serde_json::to_string_pretty(&doc).map_err(|e| {
                    StoreError::State(format!("encode Antigravity project json: {e}"))
                })?;
                atomic_write_private(&p, pretty.as_bytes())?;
                touched += 1;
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

    #[test]
    fn streaming_status_barrier_halts_partial_markdown_until_done() {
        let dir =
            std::env::temp_dir().join(format!("ag-stream-barrier-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("conv.db");
        let ts = 1_796_300_100_000i64;

        let initial_steps = vec![AntigravityWriteStep::UserInput {
            text: "Run full audit".into(),
            timestamp: epoch_ms_to_rfc3339(ts).unwrap(),
        }];
        write_antigravity_conv_db_steps_with_preserve(
            &db_path,
            "11111111-1111-4111-8111-111111111111",
            "22222222-2222-4222-8222-222222222222",
            "",
            "file:///repo",
            &initial_steps,
            ts,
            ts,
            None,
        )
        .unwrap();

        // Simulate Antigravity streaming step idx=1 with `status = 8` (GENERATING) and severed Markdown
        let (pm, partial_payload) = encode_planner_step_blobs_rich(
            "已通过现场截屏与 `nexus.db",
            Some("Thinking..."),
            &[],
            Some("msg-stream"),
            2,
            "33333333-3333-4333-8333-333333333333",
            ts + 500,
        );
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "INSERT INTO steps(idx, step_type, status, has_subtrajectory, metadata, step_payload, step_format)
                 VALUES (1, 15, 8, 0, ?1, ?2, 0)",
                params![pm, partial_payload],
            )
            .unwrap();
        }

        // First read: MUST ingest user step idx=0, MUST HALT at status=8 idx=1 without advancing past 0!
        let (steps1, max1) = read_antigravity_conv_db_steps(&db_path, -1, ts).unwrap();
        assert_eq!(max1, 0);
        assert_eq!(steps1.len(), 1);
        assert_eq!(steps1[0].kind, AntigravityDecodedStepKind::UserInput);

        // Incremental read while still streaming: MUST return 0 steps and keep max_idx = 0!
        let (steps2, max2) = read_antigravity_conv_db_steps(&db_path, max1, ts).unwrap();
        assert_eq!(max2, 0);
        assert!(steps2.is_empty());

        // Now Antigravity completes streaming (`status = 3` DONE) with full valid Markdown!
        let full_md = "已通过现场截屏与 `nexus.db` 完整验证。\n\n```rust\nfn ok() {}\n```";
        let (pm2, full_payload) = encode_planner_step_blobs_rich(
            full_md,
            Some("Final thinking."),
            &[],
            Some("msg-stream"),
            2,
            "33333333-3333-4333-8333-333333333333",
            ts + 1500,
        );
        {
            let conn = Connection::open(&db_path).unwrap();
            conn.execute(
                "UPDATE steps SET status = 3, metadata = ?1, step_payload = ?2 WHERE idx = 1",
                params![pm2, full_payload],
            )
            .unwrap();
        }

        let (steps3, max3) = read_antigravity_conv_db_steps(&db_path, max2, ts).unwrap();
        assert_eq!(max3, 1);
        assert_eq!(steps3.len(), 2); // Thinking + Assistant
        assert_eq!(steps3[0].kind, AntigravityDecodedStepKind::Thinking);
        assert_eq!(steps3[1].kind, AntigravityDecodedStepKind::Assistant);
        assert_eq!(steps3[1].text, full_md);

        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn annotation_pbtxt_read_modify_write_and_project_prune_v2() {
        let dir = std::env::temp_dir().join(format!("ag-ann-rmw-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let ann_dir = dir.join("annotations");
        fs::create_dir_all(&ann_dir).unwrap();
        let conv_id = "aaaaaaaa-aaaa-4aaa-8aaa-aaaaaaaaaaaa";
        fs::write(
            ann_dir.join(format!("{conv_id}.pbtxt")),
            "title:\"Old\"  starred:true  pinned:true  tags:\"custom\"  project_id:\"proj-orig\"",
        )
        .unwrap();

        write_antigravity_annotation_with_meta(
            &dir,
            conv_id,
            "New Title",
            Some("proj-orig"),
            Some("sec-1"),
            Some("Core Sync"),
            1_796_300_200_000,
        )
        .unwrap();

        let raw = fs::read_to_string(ann_dir.join(format!("{conv_id}.pbtxt"))).unwrap();
        assert!(raw.contains("starred:true"));
        assert!(raw.contains("pinned:true"));
        assert!(raw.contains("tags:\"custom\""));
        assert!(raw.contains("tags:\"section:Core Sync\""));
        assert!(raw.contains("conversation_group_id:\"sec-1\""));
        assert!(raw.contains("project_id:\"proj-orig\""));

        let parsed =
            parse_antigravity_annotation_pbtxt(&ann_dir.join(format!("{conv_id}.pbtxt"))).unwrap();
        assert_eq!(parsed.title.as_deref(), Some("New Title"));
        assert_eq!(parsed.project_id.as_deref(), Some("proj-orig"));
        assert_eq!(parsed.conversation_group_id.as_deref(), Some("sec-1"));
        assert!(parsed.tags.iter().any(|t| t == "section:Core Sync"));

        // Verify v2 `projectConversations.conversations[*].conversationId` pruning
        let home = dir.join("home");
        let pdir = home.join(".gemini").join("config").join("projects");
        fs::create_dir_all(&pdir).unwrap();
        let pfile = pdir.join("p1.json");
        fs::write(
            &pfile,
            serde_json::to_string_pretty(&json!({
                "id": "p1",
                "name": "Demo",
                "projectConversations": {
                    "conversations": [
                        { "conversationId": conv_id },
                        { "conversationId": "bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb" }
                    ]
                }
            }))
            .unwrap(),
        )
        .unwrap();
        assert_eq!(
            remove_antigravity_project_conversation(&home, conv_id).unwrap(),
            1
        );
        let after: Value = serde_json::from_str(&fs::read_to_string(&pfile).unwrap()).unwrap();
        let convs = after["projectConversations"]["conversations"]
            .as_array()
            .unwrap();
        assert_eq!(convs.len(), 1);
        assert_eq!(
            convs[0]["conversationId"].as_str(),
            Some("bbbbbbbb-bbbb-4bbb-8bbb-bbbbbbbbbbbb")
        );

        let _ = fs::remove_dir_all(&dir);
    }
}
