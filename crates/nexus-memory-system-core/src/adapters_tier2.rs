//! Complete Tier-2 Live Bidirectional Harness Adapters (completing the full 25-target Nexus Memory matrix):
//! - `cursor`: `state.vscdb` (`cursorDiskKV`/`ItemTable` RO WAL CDC + safe projection)
//! - `windsurf`: `cascade/<id>.json` (`windsurf.cascade.v1`)
//! - `cline-roo`: `tasks/<id>/api_conversation_history.json`
//! - `dsh`: DeepSeek Harness V4 JSONL (`dsh_schema_version: 4`)
//! - `goose`: `sessions/<id>.jsonl`
//! - `continue`: `sessions/<id>.json`
//! - `zed`: `threads/<id>.json`
//! - `aider`: `.aider.chat.history.md`
//! - `kiro`: `sessions/cli/<id>.jsonl` (`kiro.cli.v3`) & JSON
//! - `amp`: `threads/T-<id>.json`
//! - `trae`: `trajectories/<id>.json` (`trae.trajectory.v1`)
//! - `warp-oz`: `warp.sqlite` (strictly read-only, token-stripped) & `sessions/<id>.json` (`warp.oz.session.v1`)

use crate::adapters::{
    atomic_write_private, coalesce_turns_from_events, extract_content_text,
    normalize_rfc3339_or_now, sha256_hex, IngestReport, ProjectionReport,
};
use crate::coordinator::ProcessLivenessProbe;
use crate::store::{EventDraft, EventStore, StoreError};
use crate::time_util::{epoch_ms_to_rfc3339, now_rfc3339_utc};
use rusqlite::{params, Connection, OpenFlags, OptionalExtension, TransactionBehavior};
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

pub(crate) fn is_tier2_harness(harness_id: &str) -> bool {
    matches!(
        harness_id,
        "cursor"
            | "windsurf"
            | "cline"
            | "roo"
            | "cline-roo"
            | "dsh"
            | "goose"
            | "continue"
            | "zed"
            | "aider"
            | "kiro"
            | "amp"
            | "trae"
            | "warp"
            | "oz"
            | "warp-oz"
    )
}

/// Harnesses whose current Tier-2 writer emits a synthetic JSON/JSONL interchange format
/// not yet verified to be opened directly by the official upstream GUI app.
pub fn is_experimental_tier_c_write_harness(harness_id: &str) -> bool {
    matches!(
        canonical_tier2_name(harness_id),
        "windsurf" | "trae" | "warp-oz" | "kiro" | "amp" | "zed" | "goose"
    )
}

fn canonical_tier2_name(harness_id: &str) -> &'static str {
    match harness_id {
        "cursor" => "cursor",
        "windsurf" => "windsurf",
        "cline" | "roo" | "cline-roo" => "cline-roo",
        "dsh" => "dsh",
        "goose" => "goose",
        "continue" => "continue",
        "zed" => "zed",
        "aider" => "aider",
        "kiro" => "kiro",
        "amp" => "amp",
        "trae" => "trae",
        "warp" | "oz" | "warp-oz" => "warp-oz",
        _ => "unknown",
    }
}

fn ts_value_to_rfc3339(val: Option<&Value>, fallback_ms: i64) -> String {
    match val {
        Some(Value::String(s)) => normalize_rfc3339_or_now(Some(s), fallback_ms),
        Some(Value::Number(n)) => {
            if let Some(raw) = n.as_i64() {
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

struct ParsedTurn {
    id: String,
    role: String,
    text: String,
    ts: String,
}

impl EventStore {
    /// Unified O(delta) incremental ingest dispatcher for all 12 Tier-2 Harnesses!
    #[allow(clippy::too_many_arguments)]
    pub fn ingest_tier2_session(
        &mut self,
        session_id: &str,
        harness_id: &str,
        native_session_id: &str,
        path: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        let canon_h = canonical_tier2_name(harness_id);
        match canon_h {
            "cursor" => self.ingest_cursor_vscdb(
                session_id,
                native_session_id,
                path,
                lease_id,
                now_ms,
                probe,
            ),
            "warp-oz"
                if path
                    .extension()
                    .and_then(|e| e.to_str())
                    .map(|e| e == "sqlite" || e == "db")
                    .unwrap_or(false) =>
            {
                self.ingest_warp_sqlite(
                    session_id,
                    native_session_id,
                    path,
                    lease_id,
                    now_ms,
                    probe,
                )
            }
            _ => self.ingest_tier2_file(
                session_id,
                canon_h,
                native_session_id,
                path,
                lease_id,
                now_ms,
                probe,
            ),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_cursor_vscdb(
        &mut self,
        session_id: &str,
        native_composer_id: &str,
        db_path: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        if !db_path.is_file() {
            return Err(StoreError::NotFound(format!(
                "Cursor state.vscdb missing: {}",
                db_path.display()
            )));
        }
        let ro = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let _ = ro.busy_timeout(std::time::Duration::from_millis(1000));
        let kv_table: String = {
            let has_disk: i64 = ro.query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='cursorDiskKV'",
                [],
                |r| r.get(0),
            )?;
            if has_disk > 0 {
                "cursorDiskKV".into()
            } else {
                "ItemTable".into()
            }
        };
        let comp_key = format!("composerData:{native_composer_id}");
        let raw_comp: String = ro
            .query_row(
                &format!("SELECT CAST(value AS TEXT) FROM {kv_table} WHERE key = ?1"),
                [&comp_key],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "Cursor composer '{native_composer_id}' not found in {}",
                    db_path.display()
                ))
            })?;
        let comp: Value = serde_json::from_str(&raw_comp)
            .map_err(|e| StoreError::State(format!("invalid Cursor composerData JSON: {e}")))?;

        let title = comp
            .get("name")
            .or_else(|| comp.get("title"))
            .and_then(Value::as_str)
            .unwrap_or(native_composer_id)
            .to_string();
        let ws = comp
            .get("workspacePath")
            .or_else(|| comp.get("cwd"))
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let entries = comp
            .get("conversation")
            .or_else(|| comp.get("fullConversationHeadersOnly"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();

        let mut digest_buf = raw_comp.as_bytes().to_vec();
        let mut parsed_turns = Vec::new();
        for (idx, ent) in entries.iter().enumerate() {
            let bid = ent.get("bubbleId").and_then(Value::as_str);
            let bubble_val = if let Some(b) = bid {
                let bkey = format!("bubbleId:{native_composer_id}:{b}");
                if let Ok(Some(braw)) = ro
                    .query_row(
                        &format!("SELECT CAST(value AS TEXT) FROM {kv_table} WHERE key = ?1"),
                        [&bkey],
                        |r| r.get::<_, String>(0),
                    )
                    .optional()
                {
                    digest_buf.extend_from_slice(braw.as_bytes());
                    serde_json::from_str::<Value>(&braw).unwrap_or_else(|_| ent.clone())
                } else {
                    ent.clone()
                }
            } else {
                ent.clone()
            };
            let is_user = matches!(
                bubble_val.get("type"),
                Some(Value::Number(n)) if n.as_i64() == Some(1)
            ) || bubble_val.get("type").and_then(Value::as_str) == Some("user");
            let text = bubble_val
                .get("text")
                .or_else(|| bubble_val.get("rawText"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if text.is_empty() {
                continue;
            }
            parsed_turns.push(ParsedTurn {
                id: bid
                    .map(ToString::to_string)
                    .unwrap_or_else(|| format!("cur-{idx}")),
                role: if is_user {
                    "user".into()
                } else {
                    "assistant".into()
                },
                text,
                ts: ts_value_to_rfc3339(
                    bubble_val
                        .get("createdAt")
                        .or_else(|| comp.get("createdAt")),
                    now_ms,
                ),
            });
        }

        let locator = format!("{}#composer={native_composer_id}", db_path.display());
        let digest = sha256_hex(&digest_buf);
        if let Some(suppressed) = self.check_echo_guard(
            session_id,
            "cursor",
            &locator,
            &digest,
            parsed_turns.len() as u64,
        )? {
            return Ok(suppressed);
        }

        self.commit_structured_turns(
            session_id,
            "cursor",
            native_composer_id,
            &locator,
            Some(title),
            ws,
            parsed_turns,
            lease_id,
            now_ms,
            probe,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_warp_sqlite(
        &mut self,
        session_id: &str,
        native_conv_id: &str,
        db_path: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        if !db_path.is_file() {
            return Err(StoreError::NotFound(format!(
                "Warp warp.sqlite missing: {}",
                db_path.display()
            )));
        }
        let ro = Connection::open_with_flags(
            db_path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        let _ = ro.busy_timeout(std::time::Duration::from_millis(1000));
        // Support both Warp's `summary` column and newer `conversation_data` column safely
        let mut conv_cols: Vec<String> = Vec::new();
        if let Ok(mut stmt) = ro.prepare("PRAGMA table_info(agent_conversations)") {
            if let Ok(rows) = stmt.query_map([], |r| r.get::<_, String>(1)) {
                for name in rows.flatten() {
                    conv_cols.push(name);
                }
            }
        }
        let meta_expr = if conv_cols.iter().any(|c| c == "summary") {
            "COALESCE(summary, '{}')"
        } else if conv_cols.iter().any(|c| c == "conversation_data") {
            "COALESCE(conversation_data, '{}')"
        } else {
            "'{}'"
        };
        let summary_raw: String = ro
            .query_row(
                &format!("SELECT {meta_expr} FROM agent_conversations WHERE conversation_id = ?1"),
                [native_conv_id],
                |r| r.get(0),
            )
            .optional()?
            .ok_or_else(|| {
                StoreError::NotFound(format!(
                    "Warp conversation '{native_conv_id}' not found in {}",
                    db_path.display()
                ))
            })?;
        let summary_val: Value = serde_json::from_str(&summary_raw).unwrap_or(Value::Null);
        let title = summary_val
            .get("title")
            .or_else(|| summary_val.get("initial_query"))
            .and_then(Value::as_str)
            .unwrap_or(native_conv_id)
            .to_string();
        let mut ws = summary_val
            .get("initial_working_directory")
            .and_then(Value::as_str)
            .map(ToString::to_string);

        let mut turns = Vec::new();
        let mut digest_buf = summary_raw.as_bytes().to_vec();
        if let Ok(mut stmt) = ro.prepare(
            "SELECT exchange_id, start_ts, input, working_directory FROM ai_queries
             WHERE conversation_id = ?1 ORDER BY start_ts ASC, id ASC",
        ) {
            let rows = stmt.query_map([native_conv_id], |r| {
                Ok((
                    r.get::<_, Option<String>>(0)?,
                    r.get::<_, Option<String>>(1)?,
                    r.get::<_, Option<String>>(2)?,
                    r.get::<_, Option<String>>(3)?,
                ))
            })?;
            for (idx, row) in rows.enumerate() {
                let (ex_id, start_ts, inp_raw, wd) = row?;
                if ws.is_none() {
                    ws = wd.filter(|s| !s.trim().is_empty());
                }
                let raw_str = inp_raw.unwrap_or_default();
                digest_buf.extend_from_slice(raw_str.as_bytes());
                if let Ok(Value::Array(parts)) = serde_json::from_str::<Value>(&raw_str) {
                    for (sub_i, part) in parts.iter().enumerate() {
                        if let Some(qobj) = part.get("Query").and_then(Value::as_object) {
                            let qtxt = qobj
                                .get("text")
                                .and_then(Value::as_str)
                                .unwrap_or("")
                                .trim();
                            if !qtxt.is_empty() {
                                turns.push(ParsedTurn {
                                    id: format!(
                                        "{}-q-{sub_i}",
                                        ex_id.as_deref().unwrap_or(&idx.to_string())
                                    ),
                                    role: "user".into(),
                                    text: qtxt.to_string(),
                                    ts: normalize_rfc3339_or_now(start_ts.as_deref(), now_ms),
                                });
                            }
                        } else if let Some(arobj) =
                            part.get("ActionResult").and_then(Value::as_object)
                        {
                            let out_txt =
                                extract_content_text(arobj.get("result").unwrap_or(&Value::Null));
                            if !out_txt.trim().is_empty() {
                                turns.push(ParsedTurn {
                                    id: arobj
                                        .get("id")
                                        .and_then(Value::as_str)
                                        .map(ToString::to_string)
                                        .unwrap_or_else(|| format!("{idx}-ar-{sub_i}")),
                                    role: "tool_result".into(),
                                    text: out_txt.trim().chars().take(4000).collect(),
                                    ts: normalize_rfc3339_or_now(start_ts.as_deref(), now_ms),
                                });
                            }
                        }
                    }
                }
            }
        }
        if turns.is_empty() {
            if let Some(iq) = summary_val
                .get("initial_query")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                turns.push(ParsedTurn {
                    id: format!("{native_conv_id}-init"),
                    role: "user".into(),
                    text: iq.to_string(),
                    ts: epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc()),
                });
            }
        }

        let locator = format!("{}#conv={native_conv_id}", db_path.display());
        let digest = sha256_hex(&digest_buf);
        if let Some(suppressed) =
            self.check_echo_guard(session_id, "warp-oz", &locator, &digest, turns.len() as u64)?
        {
            return Ok(suppressed);
        }

        self.commit_structured_turns(
            session_id,
            "warp-oz",
            native_conv_id,
            &locator,
            Some(title),
            ws,
            turns,
            lease_id,
            now_ms,
            probe,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn ingest_tier2_file(
        &mut self,
        session_id: &str,
        canon_h: &str,
        native_session_id: &str,
        path: &Path,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        if !path.is_file() {
            return Err(StoreError::NotFound(format!(
                "{canon_h} session file missing: {}",
                path.display()
            )));
        }
        let locator = path.to_string_lossy().into_owned();
        let bytes = fs::read(path)?;
        let digest = sha256_hex(&bytes);
        if let Some(suppressed) =
            self.check_echo_guard(session_id, canon_h, &locator, &digest, bytes.len() as u64)?
        {
            return Ok(suppressed);
        }

        let raw_text = String::from_utf8_lossy(&bytes);
        let mut title: Option<String> = None;
        let mut ws: Option<String> = None;
        let mut turns: Vec<ParsedTurn> = Vec::new();

        match canon_h {
            "aider" => {
                title = Some(format!("Aider History ({native_session_id})"));
                ws = path.parent().map(|p| p.to_string_lossy().into_owned());
                let mut cur_user: Option<String> = None;
                let mut cur_asst: Vec<String> = Vec::new();
                let mut block_idx = 0usize;
                let flush_block = |u: &mut Option<String>,
                                   a: &mut Vec<String>,
                                   bidx: &mut usize,
                                   out: &mut Vec<ParsedTurn>| {
                    if let Some(utxt) = u.take() {
                        *bidx += 1;
                        let ts = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());
                        if !utxt.trim().is_empty() {
                            out.push(ParsedTurn {
                                id: format!("aider-u-{bidx}"),
                                role: "user".into(),
                                text: utxt.trim().to_string(),
                                ts: ts.clone(),
                            });
                        }
                        let atxt = a.join("\n").trim().to_string();
                        a.clear();
                        if !atxt.is_empty() {
                            out.push(ParsedTurn {
                                id: format!("aider-a-{bidx}"),
                                role: "assistant".into(),
                                text: atxt,
                                ts,
                            });
                        }
                    }
                };
                for line in raw_text.lines() {
                    if let Some(rest) = line.strip_prefix("#### ") {
                        flush_block(&mut cur_user, &mut cur_asst, &mut block_idx, &mut turns);
                        cur_user = Some(rest.to_string());
                    } else if cur_user.is_some() {
                        cur_asst.push(line.to_string());
                    }
                }
                flush_block(&mut cur_user, &mut cur_asst, &mut block_idx, &mut turns);
            }
            "dsh" | "goose" | "kiro"
                if path.extension().and_then(|e| e.to_str()) == Some("jsonl") =>
            {
                for (idx, ln) in raw_text.lines().enumerate() {
                    let t = ln.trim();
                    if t.is_empty() {
                        continue;
                    }
                    let Ok(rec) = serde_json::from_str::<Value>(t) else {
                        continue;
                    };
                    let rtype = rec.get("type").and_then(Value::as_str).unwrap_or("");
                    if matches!(rtype, "session_header" | "meta" | "kiro_session_meta")
                        || (canon_h == "goose" && rec.get("role").is_none())
                    {
                        if let Some(tt) = rec
                            .get("title")
                            .or_else(|| rec.get("description"))
                            .and_then(Value::as_str)
                        {
                            title = Some(tt.to_string());
                        }
                        if let Some(c) = rec
                            .get("cwd")
                            .or_else(|| rec.get("workspace"))
                            .or_else(|| rec.get("working_dir"))
                            .and_then(Value::as_str)
                        {
                            ws = Some(c.to_string());
                        }
                        continue;
                    }
                    let role = rec.get("role").and_then(Value::as_str).unwrap_or(rtype);
                    if !matches!(
                        role,
                        "user" | "assistant" | "system" | "tool_call" | "tool_result"
                    ) {
                        continue;
                    }
                    let txt = extract_content_text(
                        rec.get("content")
                            .or_else(|| rec.get("text"))
                            .unwrap_or(&Value::Null),
                    );
                    if txt.trim().is_empty() {
                        continue;
                    }
                    turns.push(ParsedTurn {
                        id: rec
                            .get("id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("{canon_h}-{idx}")),
                        role: role.to_string(),
                        text: txt,
                        ts: ts_value_to_rfc3339(
                            rec.get("timestamp").or_else(|| rec.get("created")),
                            now_ms,
                        ),
                    });
                }
            }
            "cline-roo" => {
                let arr: Value = serde_json::from_str(&raw_text)
                    .map_err(|e| StoreError::State(format!("invalid cline-roo JSON: {e}")))?;
                if let Some(items) = arr.as_array() {
                    for (idx, m) in items.iter().enumerate() {
                        let role = m.get("role").and_then(Value::as_str).unwrap_or("user");
                        let txt = extract_content_text(m.get("content").unwrap_or(&Value::Null));
                        if txt.trim().is_empty() {
                            continue;
                        }
                        turns.push(ParsedTurn {
                            id: format!("cline-{idx}"),
                            role: role.to_string(),
                            text: txt,
                            ts: ts_value_to_rfc3339(m.get("ts"), now_ms),
                        });
                    }
                }
            }
            _ => {
                // JSON object-based harnesses: windsurf, continue, zed, amp, trae, warp-oz JSON, kiro JSON
                let data: Value = serde_json::from_str(&raw_text)
                    .map_err(|e| StoreError::State(format!("invalid {canon_h} JSON: {e}")))?;
                title = data
                    .get("title")
                    .or_else(|| data.get("summary"))
                    .and_then(Value::as_str)
                    .map(ToString::to_string);
                ws = data
                    .get("workspace")
                    .or_else(|| data.get("cwd"))
                    .or_else(|| data.get("workspaceDirectory"))
                    .or_else(|| data.get("working_directory"))
                    .or_else(|| data.get("worktree"))
                    .or_else(|| {
                        data.get("env")
                            .and_then(|e| e.get("initial"))
                            .and_then(|i| i.get("cwd"))
                    })
                    .and_then(Value::as_str)
                    .map(ToString::to_string);

                let items: Vec<Value> = match canon_h {
                    "windsurf" => data
                        .get("steps")
                        .or_else(|| data.get("messages"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    "continue" => data
                        .get("history")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    "warp-oz" => data
                        .get("blocks")
                        .or_else(|| data.get("messages"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    "trae" => data
                        .get("llm_interactions")
                        .or_else(|| data.get("messages"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    "kiro" => data
                        .get("history")
                        .or_else(|| data.get("messages"))
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                    _ => data
                        .get("messages")
                        .and_then(Value::as_array)
                        .cloned()
                        .unwrap_or_default(),
                };

                for (idx, raw_item) in items.iter().enumerate() {
                    let item = if canon_h == "continue" {
                        raw_item.get("message").unwrap_or(raw_item)
                    } else {
                        raw_item
                    };
                    if canon_h == "kiro"
                        && item.get("user").is_some()
                        && item.get("assistant").is_some()
                    {
                        let ut = extract_content_text(item.get("user").unwrap());
                        let at = extract_content_text(item.get("assistant").unwrap());
                        let ts = epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc());
                        if !ut.trim().is_empty() {
                            turns.push(ParsedTurn {
                                id: format!("kiro-u-{idx}"),
                                role: "user".into(),
                                text: ut,
                                ts: ts.clone(),
                            });
                        }
                        if !at.trim().is_empty() {
                            turns.push(ParsedTurn {
                                id: format!("kiro-a-{idx}"),
                                role: "assistant".into(),
                                text: at,
                                ts,
                            });
                        }
                        continue;
                    }
                    let role = item.get("role").and_then(Value::as_str).unwrap_or_else(|| {
                        let kind = item
                            .get("type")
                            .or_else(|| item.get("kind"))
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        if kind == "user_input" || kind == "user_query" {
                            "user"
                        } else {
                            "assistant"
                        }
                    });
                    let txt = extract_content_text(
                        item.get("segments")
                            .or_else(|| item.get("content"))
                            .or_else(|| item.get("text"))
                            .unwrap_or(&Value::Null),
                    );
                    if txt.trim().is_empty() {
                        continue;
                    }
                    turns.push(ParsedTurn {
                        id: item
                            .get("id")
                            .and_then(Value::as_str)
                            .map(ToString::to_string)
                            .unwrap_or_else(|| format!("{canon_h}-{idx}")),
                        role: role.to_string(),
                        text: txt,
                        ts: ts_value_to_rfc3339(
                            item.get("timestamp").or_else(|| item.get("createdAt")),
                            now_ms,
                        ),
                    });
                }
            }
        }

        self.commit_structured_turns(
            session_id,
            canon_h,
            native_session_id,
            &locator,
            title,
            ws,
            turns,
            lease_id,
            now_ms,
            probe,
        )
    }

    #[allow(clippy::too_many_arguments)]
    fn commit_structured_turns(
        &mut self,
        session_id: &str,
        canon_h: &str,
        native_session_id: &str,
        locator: &str,
        title: Option<String>,
        ws: Option<String>,
        turns: Vec<ParsedTurn>,
        lease_id: Option<&str>,
        now_ms: i64,
        probe: &dyn ProcessLivenessProbe,
    ) -> Result<IngestReport, StoreError> {
        let existing_cursor = self
            .get_binding(session_id, canon_h)?
            .map(|b| b.ingest_byte_offset as usize)
            .unwrap_or(0);
        let session_is_empty = self.session_head_sequence(session_id)? == 0;
        let total = turns.len();
        let skip_n = if existing_cursor <= total {
            existing_cursor
        } else {
            0
        };

        let mut drafts = Vec::new();
        if existing_cursor == 0 && session_is_empty && (title.is_some() || ws.is_some()) {
            let mut mp = BTreeMap::new();
            mp.insert("source_harness".into(), Value::String(canon_h.into()));
            if let Some(t) = title.filter(|s| !s.trim().is_empty()) {
                mp.insert("title".into(), Value::String(t));
            }
            if let Some(c) = ws.as_ref().filter(|s| !s.trim().is_empty()) {
                mp.insert("cwd".into(), Value::String(c.clone()));
            }
            drafts.push(EventDraft {
                event_id: format!("t2-{canon_h}-{session_id}-meta"),
                session_id: session_id.into(),
                actor_id: format!("ingest:{canon_h}"),
                fencing_token: "1".into(),
                event_type: "session.created".into(),
                recorded_at: epoch_ms_to_rfc3339(now_ms).unwrap_or_else(|_| now_rfc3339_utc()),
                payload: mp,
            });
        }

        for turn in turns.into_iter().skip(skip_n) {
            let mut p = BTreeMap::new();
            p.insert("role".into(), Value::String(turn.role));
            p.insert("text".into(), Value::String(turn.text));
            p.insert("source_harness".into(), Value::String(canon_h.into()));
            if let Some(ref c) = ws {
                p.insert("cwd".into(), Value::String(c.clone()));
            }
            drafts.push(EventDraft {
                event_id: format!("t2-{canon_h}-{session_id}-{}", turn.id),
                session_id: session_id.into(),
                actor_id: format!("ingest:{canon_h}"),
                fencing_token: "1".into(),
                event_type: "message.appended".into(),
                recorded_at: turn.ts,
                payload: p,
            });
        }

        self.commit_ingested_drafts(
            session_id,
            canon_h,
            native_session_id,
            locator,
            total as u64,
            drafts,
            lease_id,
            now_ms,
            probe,
        )
    }

    /// Unified projection dispatcher for all 12 Tier-2 Harnesses!
    #[allow(clippy::too_many_arguments)]
    pub fn project_tier2_session(
        &mut self,
        session_id: &str,
        target_harness: &str,
        native_session_id: &str,
        target_path: &Path,
        cwd: &str,
        now_ms: i64,
    ) -> Result<ProjectionReport, StoreError> {
        let canon_h = canonical_tier2_name(target_harness);
        if is_experimental_tier_c_write_harness(canon_h)
            && !crate::runtime_guards::is_experimental_tier_c_write_allowed(target_path)
        {
            return Err(StoreError::Conflict(format!(
                "experimental Tier-C synthetic writer for `{canon_h}` is disabled by default on live $HOME (read-only degradation per V7); set NMS_ALLOW_EXPERIMENTAL_TIER_C_WRITES=1 to opt in"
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
        let (turns, merged_count) = coalesce_turns_from_events(&events);
        let turns_count = turns.len() as u64;

        if canon_h == "cursor" {
            if let Some(parent) = target_path.parent() {
                if !parent.as_os_str().is_empty() {
                    fs::create_dir_all(parent)?;
                }
            }
            let mut cur_conn = Connection::open(target_path)?;
            #[cfg(unix)]
            crate::store::tighten_unix_db_permissions(target_path)?;
            cur_conn.execute_batch(
                "CREATE TABLE IF NOT EXISTS cursorDiskKV (key TEXT PRIMARY KEY, value TEXT);
                 CREATE TABLE IF NOT EXISTS ItemTable (key TEXT PRIMARY KEY, value TEXT);",
            )?;
            let mut headers = Vec::with_capacity(turns.len());
            let mut bubbles = Vec::with_capacity(turns.len());
            for (idx, t) in turns.iter().enumerate() {
                let bid = format!("{native_session_id}-b-{}", idx + 1);
                let btype = if t.role == "user" { 1 } else { 2 };
                headers.push(json!({"bubbleId": bid, "type": btype}));
                let bkey = format!("bubbleId:{native_session_id}:{bid}");
                let bval = serde_json::to_string(&json!({
                    "bubbleId": bid,
                    "type": btype,
                    "text": t.text,
                    "rawText": t.text,
                    "createdAt": now_ms + (idx as i64)
                }))
                .unwrap();
                bubbles.push((bkey, bval));
            }
            let comp_key = format!("composerData:{native_session_id}");
            let comp_val = serde_json::to_string(&json!({
                "composerId": native_session_id,
                "name": title,
                "workspacePath": ws,
                "createdAt": now_ms,
                "lastUpdatedAt": now_ms,
                "fullConversationHeadersOnly": headers,
                "nexusProvenance": {"canonical_session_id": session_id}
            }))
            .unwrap();
            let mut digest_buf = comp_val.as_bytes().to_vec();
            let tx = cur_conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
            tx.execute(
                "INSERT OR REPLACE INTO cursorDiskKV(key, value) VALUES (?1, ?2)",
                params![comp_key, comp_val],
            )?;
            for (bkey, bval) in bubbles {
                digest_buf.extend_from_slice(bval.as_bytes());
                tx.execute(
                    "INSERT OR REPLACE INTO cursorDiskKV(key, value) VALUES (?1, ?2)",
                    params![bkey, bval],
                )?;
            }
            // Keep Cursor sidebar composer index (`ItemTable['composer.composerData']`) in sync!
            // P1-8: Real Cursor `ItemTable.value` is stored as `BLOB` -> ALWAYS `CAST(value AS TEXT)`!
            let mut index_root: Value = tx
                .query_row(
                    "SELECT CAST(value AS TEXT) FROM ItemTable WHERE key = 'composer.composerData'",
                    [],
                    |r| r.get::<_, String>(0),
                )
                .optional()?
                .and_then(|raw| serde_json::from_str::<Value>(&raw).ok())
                .filter(Value::is_object)
                .unwrap_or_else(|| json!({"allComposers": []}));
            if let Some(root_obj) = index_root.as_object_mut() {
                let arr_val = root_obj
                    .entry("allComposers".to_string())
                    .or_insert_with(|| Value::Array(Vec::new()));
                if !arr_val.is_array() {
                    *arr_val = Value::Array(Vec::new());
                }
                if let Some(arr) = arr_val.as_array_mut() {
                    if let Some(existing) = arr.iter_mut().find(|item| {
                        item.get("composerId").and_then(Value::as_str) == Some(native_session_id)
                    }) {
                        if let Some(obj) = existing.as_object_mut() {
                            obj.insert("name".into(), Value::String(title.clone()));
                            obj.insert("lastUpdatedAt".into(), json!(now_ms));
                            obj.entry("type".to_string())
                                .or_insert_with(|| Value::String("head".into()));
                        }
                    } else {
                        arr.push(json!({
                            "composerId": native_session_id,
                            "name": title,
                            "createdAt": now_ms,
                            "lastUpdatedAt": now_ms,
                            "type": "head"
                        }));
                    }
                }
            }
            let index_str = serde_json::to_string(&index_root).unwrap();
            tx.execute(
                "INSERT OR REPLACE INTO ItemTable(key, value) VALUES ('composer.composerData', ?1)",
                params![index_str],
            )?;
            tx.commit()?;

            let locator = format!("{}#composer={native_session_id}", target_path.display());
            let digest = sha256_hex(&digest_buf);
            self.record_projection_state(
                session_id,
                "cursor",
                native_session_id,
                &locator,
                turns_count,
                head_seq,
                &digest,
                now_ms,
            )?;
            return Ok(ProjectionReport {
                session_id: session_id.into(),
                target_harness: "cursor".into(),
                native_locator: locator,
                projected_sequence: head_seq,
                written_bytes: digest_buf.len(),
                content_sha256: digest,
                merged_consecutive_turns: merged_count,
            });
        }

        let out_bytes: Vec<u8> = match canon_h {
            "windsurf" => {
                let steps: Vec<Value> = turns
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        json!({
                            "id": format!("{native_session_id}-s-{}", i + 1),
                            "type": if t.role == "user" { "user_input" } else { "planner_response" },
                            "role": t.role,
                            "text": t.text,
                            "timestamp": t.timestamp
                        })
                    })
                    .collect();
                let mut b = serde_json::to_vec_pretty(&json!({
                    "schema": "windsurf.cascade.v1",
                    "cascadeId": native_session_id,
                    "title": title,
                    "workspace": ws,
                    "steps": steps
                }))
                .unwrap();
                b.push(b'\n');
                b
            }
            "cline-roo" => {
                let arr: Vec<Value> = turns
                    .iter()
                    .map(|t| {
                        json!({
                            "role": t.role,
                            "content": [{"type": "text", "text": t.text}]
                        })
                    })
                    .collect();
                let mut b = serde_json::to_vec_pretty(&Value::Array(arr)).unwrap();
                b.push(b'\n');
                b
            }
            "dsh" => {
                let mut lines = vec![serde_json::to_string(&json!({
                    "type": "session_header",
                    "dsh_schema_version": 4,
                    "session_id": native_session_id,
                    "title": title,
                    "cwd": ws,
                    "timestamp": now_iso
                }))
                .unwrap()];
                for (i, t) in turns.iter().enumerate() {
                    lines.push(
                        serde_json::to_string(&json!({
                            "id": format!("{native_session_id}-d-{}", i + 1),
                            "role": t.role,
                            "content": t.text,
                            "timestamp": t.timestamp
                        }))
                        .unwrap(),
                    );
                }
                let mut b = lines.join("\n").into_bytes();
                b.push(b'\n');
                b
            }
            "goose" => {
                let now_sec = now_ms / 1_000;
                let mut lines = vec![serde_json::to_string(&json!({
                    "id": native_session_id,
                    "description": title,
                    "working_dir": ws,
                    "message_count": turns.len()
                }))
                .unwrap()];
                for (i, t) in turns.iter().enumerate() {
                    lines.push(
                        serde_json::to_string(&json!({
                            "id": format!("gm-{i}"),
                            "role": t.role,
                            "created": now_sec + (i as i64),
                            "content": [{"type": "text", "text": t.text}]
                        }))
                        .unwrap(),
                    );
                }
                let mut b = lines.join("\n").into_bytes();
                b.push(b'\n');
                b
            }
            "continue" => {
                let hist: Vec<Value> = turns
                    .iter()
                    .map(|t| {
                        json!({
                            "message": {"role": t.role, "content": t.text},
                            "contextItems": []
                        })
                    })
                    .collect();
                let mut b = serde_json::to_vec_pretty(&json!({
                    "sessionId": native_session_id,
                    "title": title,
                    "workspaceDirectory": ws,
                    "history": hist
                }))
                .unwrap();
                b.push(b'\n');
                b
            }
            "zed" => {
                let msgs: Vec<Value> = turns
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        json!({
                            "id": format!("{native_session_id}-z-{}", i + 1),
                            "role": t.role,
                            "timestamp": t.timestamp,
                            "segments": [{"type": "text", "text": t.text}]
                        })
                    })
                    .collect();
                let mut b = serde_json::to_vec_pretty(&json!({
                    "id": native_session_id,
                    "summary": title,
                    "cwd": ws,
                    "messages": msgs
                }))
                .unwrap();
                b.push(b'\n');
                b
            }
            "aider" => {
                let mut md_lines = vec![
                    format!("# aider chat started at {now_iso}"),
                    format!("# Synced by Nexus Memory: {title}"),
                    String::new(),
                ];
                for t in &turns {
                    if t.role == "user" {
                        let mut lit = t.text.lines();
                        if let Some(first) = lit.next() {
                            md_lines.push(format!("#### {first}"));
                        }
                        for extra in lit {
                            md_lines.push(extra.to_string());
                        }
                    } else {
                        md_lines.push(t.text.clone());
                    }
                    md_lines.push(String::new());
                }
                let mut b = md_lines.join("\n").into_bytes();
                b.push(b'\n');
                b
            }
            "kiro" => {
                let mut lines = vec![serde_json::to_string(&json!({
                    "type": "kiro_session_meta",
                    "schema": "kiro.cli.v3",
                    "conversation_id": native_session_id,
                    "title": title,
                    "cwd": ws,
                    "timestamp": now_iso
                }))
                .unwrap()];
                for (i, t) in turns.iter().enumerate() {
                    lines.push(
                        serde_json::to_string(&json!({
                            "id": format!("km-{i}"),
                            "role": t.role,
                            "content": t.text,
                            "timestamp": t.timestamp
                        }))
                        .unwrap(),
                    );
                }
                let mut b = lines.join("\n").into_bytes();
                b.push(b'\n');
                b
            }
            "amp" => {
                let msgs: Vec<Value> = turns
                    .iter()
                    .map(|t| {
                        json!({
                            "role": t.role,
                            "content": [{"type": "text", "text": t.text}]
                        })
                    })
                    .collect();
                let mut b = serde_json::to_vec_pretty(&json!({
                    "v": 1,
                    "id": native_session_id,
                    "title": title,
                    "created": now_ms,
                    "env": {"initial": {"cwd": ws}},
                    "messages": msgs
                }))
                .unwrap();
                b.push(b'\n');
                b
            }
            "trae" => {
                let msgs: Vec<Value> = turns
                    .iter()
                    .map(|t| {
                        json!({
                            "role": t.role,
                            "content": t.text,
                            "timestamp": t.timestamp
                        })
                    })
                    .collect();
                let mut b = serde_json::to_vec_pretty(&json!({
                    "schema": "trae.trajectory.v1",
                    "id": native_session_id,
                    "title": title,
                    "workspace": ws,
                    "model": "auto",
                    "messages": msgs
                }))
                .unwrap();
                b.push(b'\n');
                b
            }
            "warp-oz" => {
                let blocks: Vec<Value> = turns
                    .iter()
                    .enumerate()
                    .map(|(i, t)| {
                        json!({
                            "id": format!("{native_session_id}-b-{}", i + 1),
                            "kind": if t.role == "user" { "user_query" } else { "agent_response" },
                            "role": t.role,
                            "text": t.text,
                            "timestamp": t.timestamp
                        })
                    })
                    .collect();
                let mut b = serde_json::to_vec_pretty(&json!({
                    "schema": "warp.oz.session.v1",
                    "conversation_id": native_session_id,
                    "title": title,
                    "working_directory": ws,
                    "agent_mode": "oz",
                    "blocks": blocks
                }))
                .unwrap();
                b.push(b'\n');
                b
            }
            other => {
                return Err(StoreError::State(format!(
                    "unsupported Tier-2 projection target: {other}"
                )));
            }
        };

        self.maybe_record_initial_backup_once(target_path, now_ms);
        atomic_write_private(target_path, &out_bytes)?;
        let digest = sha256_hex(&out_bytes);
        let locator = target_path.to_string_lossy().into_owned();
        self.record_projection_state(
            session_id,
            canon_h,
            native_session_id,
            &locator,
            turns_count,
            head_seq,
            &digest,
            now_ms,
        )?;

        Ok(ProjectionReport {
            session_id: session_id.into(),
            target_harness: canon_h.into(),
            native_locator: locator,
            projected_sequence: head_seq,
            written_bytes: out_bytes.len(),
            content_sha256: digest,
            merged_consecutive_turns: merged_count,
        })
    }
}
