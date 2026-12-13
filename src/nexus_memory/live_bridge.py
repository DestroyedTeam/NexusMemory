"""Bidirectional Cold-Import & Export Bridge between Python `v0.0.1` `ConversationGraph`
and Rust `nexus-core` v2 `canonical.sqlite` (`nexus.session-event.v1` hash-chained store).

Guarantees:
- Imports any Python `ConversationGraph` (from any of the 22 supported Harnesses!) into
  `canonical.sqlite` with cryptographically valid `nexus.session-event.v1` hash chains,
  preserving `project_id`, `workspace_cwd`, `title`, `section_groups`, structured Claude/MCP
  tool & thinking blocks, FTS5 search index (`session_events_fts`), and parent/root lineage.
- Exports canonical sessions from `canonical.sqlite` back into Python `ConversationGraph`
  objects for offline inspection, archival, or `v0.0.1` differential export.
- Strict zero-credential-leakage: redacts secrets before inserting into `canonical.sqlite`
  and never creates symlinks or escapes target paths.
"""
from __future__ import annotations

import hashlib
import json
import os
import posixpath
import re
import sqlite3
import time
import uuid
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterable

from .live_protocol import (
    GENESIS_HASH,
    MAX_SAFE_SEQUENCE,
    create_session_event,
    validate_session_event,
)
from .model import ConversationGraph, MessageNode, expand_message_node_blocks
from .security import assert_not_live_t3_userdata_path, redact_text, safe_expanduser, sqlite_readonly_uri


def _now_rfc3339() -> str:
    return datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")


def _normalize_ts(ts: Any) -> str:
    if isinstance(ts, str) and ts.strip():
        cand = ts.strip()
        try:
            iso = cand[:-1] + "+00:00" if cand.endswith("Z") else cand
            parsed = datetime.fromisoformat(iso)
            if parsed.tzinfo is not None:
                return cand
        except ValueError:
            pass
    if isinstance(ts, (int, float)) and ts > 0:
        secs = ts / 1000.0 if ts > 1e11 else float(ts)
        return datetime.fromtimestamp(secs, tz=timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    return _now_rfc3339()


def _safe_id(raw: str, prefix: str) -> str:
    cleaned = "".join(ch if (ch.isalnum() or ch in "-_.:") else "_" for ch in raw.strip())
    if not cleaned:
        cleaned = hashlib.sha256(raw.encode("utf-8")).hexdigest()[:16]
    return f"{prefix}:{cleaned}"[:240]


def _readable_name(value: str) -> str:
    value = value.strip()
    if not value:
        return ""
    if re.fullmatch(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", value, re.I):
        return ""
    try:
        uuid.UUID(value)
    except ValueError:
        return value
    return ""


def _normalize_workspace_path(raw: str | None) -> str | None:
    if not raw or not raw.strip():
        return None
    s = raw.strip()
    if "://" in s:
        return s.rstrip("/") or s
    if s in {"/", "."}:
        return s
    if s.startswith("/") and "\\" not in s:
        return posixpath.normpath(s)
    return os.path.normpath(s)


def _deterministic_project_id(canonical_root_path: str) -> str:
    return str(uuid.uuid5(uuid.NAMESPACE_URL, f"nms-project:{canonical_root_path}"))


def _deterministic_section_id(section_name: str) -> str:
    return str(uuid.uuid5(uuid.NAMESPACE_URL, f"nms-section:{section_name.strip().lower()}"))


def _redacted_content(value: Any) -> Any:
    if isinstance(value, str):
        return redact_text(value)[0]
    if isinstance(value, list):
        return [_redacted_content(item) for item in value]
    if isinstance(value, dict):
        return {key: _redacted_content(item) for key, item in value.items()}
    return value


def _needs_json_encoding(value: Any, depth: int = 0) -> bool:
    # The hash-chain protocol rejects floats, large integers and deep payloads.
    if depth > 63 or isinstance(value, float):
        return True
    if isinstance(value, int) and not isinstance(value, bool):
        return abs(value) > MAX_SAFE_SEQUENCE
    if isinstance(value, (list, dict)):
        items = value.values() if isinstance(value, dict) else value
        return any(_needs_json_encoding(item, depth + 1) for item in items)
    return False


def _message_content(payload: dict[str, Any], text: str) -> Any:
    if "content" in payload:
        return payload["content"]
    if isinstance(payload.get("nexus_content_json"), str):
        return json.loads(payload["nexus_content_json"])
    return {k: payload[k] for k in _TOOL_FIELDS if k in payload} or text


_TOOL_FIELDS = (
    "call_id",
    "tool_name",
    "name",
    "arguments_json",
    "arguments",
    "input",
    "command",
    "cwd",
    "output",
    "exit_code",
    "is_error",
    "thinking",
)


def _extract_fts_fields(ev: dict[str, Any]) -> tuple[str, str]:
    pl = ev.get("payload") if isinstance(ev.get("payload"), dict) else {}
    role = str(pl.get("role") or ev.get("event_type") or "")
    parts: list[str] = []
    seen: set[str] = set()
    for key in ("text", "title", "tool_name", "arguments_json", "output", "thinking", "command"):
        val = pl.get(key)
        if isinstance(val, str):
            trimmed = val.strip()
            if trimmed and trimmed not in seen:
                seen.add(trimmed)
                parts.append(trimmed)
    return role, "\n".join(parts)


def _sync_event_fts(
    conn: sqlite3.Connection,
    fts_cols: list[str],
    sid: str,
    ev: dict[str, Any],
    fallback_title: str,
) -> None:
    if not fts_cols:
        return
    eid = str(ev.get("event_id") or "")
    if "event_id" in fts_cols and eid:
        conn.execute("DELETE FROM session_events_fts WHERE event_id = ?", (eid,))
    fts_role, fts_text = _extract_fts_fields(ev)
    if not fts_text:
        return
    pl = ev.get("payload") if isinstance(ev.get("payload"), dict) else {}
    col_values: dict[str, Any] = {
        "session_id": sid,
        "event_id": eid,
        "role": fts_role,
        "content_text": fts_text,
        "text_content": fts_text,
        "event_type": str(ev.get("event_type") or ""),
        "title": str(pl.get("title") or fallback_title or ""),
    }
    present = [c for c in fts_cols if c in col_values]
    if not present:
        return
    conn.execute(
        f"INSERT INTO session_events_fts ({','.join(present)}) VALUES ({','.join('?' for _ in present)})",
        [col_values[c] for c in present],
    )


def _ensure_fts_for_existing_event(
    conn: sqlite3.Connection,
    fts_cols: list[str],
    sid: str,
    raw_event_json: str,
    fallback_title: str,
) -> None:
    if not fts_cols:
        return
    try:
        ev = json.loads(raw_event_json)
    except json.JSONDecodeError:
        return
    if not isinstance(ev, dict):
        return
    eid = str(ev.get("event_id") or "")
    if "event_id" in fts_cols and eid:
        already = conn.execute("SELECT 1 FROM session_events_fts WHERE event_id = ? LIMIT 1", (eid,)).fetchone()
        if already:
            return
    _sync_event_fts(conn, fts_cols, sid, ev, fallback_title)


def _section_columns(conn: sqlite3.Connection) -> tuple[set[str], set[str]]:
    return (
        {r[1] for r in conn.execute("PRAGMA table_info(section_groups)")},
        {r[1] for r in conn.execute("PRAGMA table_info(section_memberships)")},
    )


def _column(columns: set[str], *names: str) -> str | None:
    return next((name for name in names if name in columns), None)


def _resolve_section(
    conn: sqlite3.Connection,
    columns: tuple[set[str], set[str]],
    raw_sec_id: str,
    raw_name: str,
) -> tuple[str, str]:
    groups, _ = columns
    gid = _column(groups, "section_id", "group_id", "id")
    label = _column(groups, "name", "title")
    sec_name = _readable_name(raw_name) or _readable_name(raw_sec_id)

    if sec_name and not raw_sec_id:
        if gid and label:
            row = conn.execute(
                f"SELECT {gid}, {label} FROM section_groups WHERE lower(trim({label})) = lower(?) ORDER BY {gid} LIMIT 1",
                (sec_name.strip(),),
            ).fetchone()
            if row and row[0]:
                existing_label = _readable_name(str(row[1] or ""))
                return str(row[0]), (existing_label or sec_name)
        return _deterministic_section_id(sec_name), sec_name

    if sec_name and raw_sec_id:
        return raw_sec_id, sec_name

    if raw_sec_id and gid:
        if label:
            row = conn.execute(
                f"SELECT {label} FROM section_groups WHERE {gid} = ? LIMIT 1",
                (raw_sec_id,),
            ).fetchone()
            if row is not None:
                return raw_sec_id, _readable_name(str(row[0] or ""))
        else:
            row = conn.execute(
                f"SELECT 1 FROM section_groups WHERE {gid} = ? LIMIT 1",
                (raw_sec_id,),
            ).fetchone()
            if row is not None:
                return raw_sec_id, ""
    return "", ""


def _write_section(
    conn: sqlite3.Connection,
    columns: tuple[set[str], set[str]],
    sid: str,
    sec_id: str,
    name: str,
    origin: str,
    source_key: Any,
    now_ms: int,
) -> None:
    if not sec_id:
        return
    groups, members = columns
    gid = _column(groups, "section_id", "group_id", "id")
    if not gid:
        return
    if name:
        values = {
            "section_id": sec_id,
            "group_id": sec_id,
            "id": sec_id,
            "name": name,
            "title": name,
            "source_origin": origin,
            "updated_at_ms": now_ms,
        }
        active = [key for key in values if key in groups]
        conflict = "ON CONFLICT DO NOTHING"
        if {"section_id", "updated_at_ms"} <= groups:
            updates = [f"{key}=excluded.{key}" for key in ("name", "title") if key in groups]
            updates.append("updated_at_ms=MAX(section_groups.updated_at_ms, excluded.updated_at_ms)")
            conflict = "ON CONFLICT(section_id) DO UPDATE SET " + ",".join(updates)
        conn.execute(
            f"INSERT INTO section_groups ({','.join(active)}) VALUES ({','.join('?' for _ in active)}) {conflict}",
            [values[key] for key in active],
        )
    elif not conn.execute(f"SELECT 1 FROM section_groups WHERE {gid}=?", (sec_id,)).fetchone():
        return
    if members & {"session_id", "thread_id"} and members & {"section_id", "group_id"}:
        values = {
            "session_id": sid,
            "thread_id": sid,
            "section_id": sec_id,
            "group_id": sec_id,
            "source_item_key": source_key,
            "added_at_ms": now_ms,
        }
        active = [key for key in values if key in members]
        conn.execute(
            f"INSERT INTO section_memberships ({','.join(active)}) VALUES ({','.join('?' for _ in active)}) "
            "ON CONFLICT DO NOTHING",
            [values[key] for key in active],
        )


def _ensure_minimal_canonical_schema(conn: sqlite3.Connection) -> None:
    conn.executescript(
        """
        CREATE TABLE IF NOT EXISTS session_events (
            session_id TEXT NOT NULL,
            sequence INTEGER NOT NULL CHECK(sequence > 0),
            event_id TEXT NOT NULL UNIQUE,
            event_json TEXT NOT NULL,
            PRIMARY KEY(session_id, sequence)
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
            head_hash TEXT NOT NULL,
            status TEXT NOT NULL DEFAULT 'active',
            created_at_ms INTEGER NOT NULL,
            updated_at_ms INTEGER NOT NULL
        ) WITHOUT ROWID;
        CREATE VIRTUAL TABLE IF NOT EXISTS session_events_fts USING fts5(
            session_id UNINDEXED,
            event_id UNINDEXED,
            role UNINDEXED,
            content_text,
            tokenize = 'unicode61'
        );
        """
    )


def _resolve_and_upsert_project(
    conn: sqlite3.Connection,
    *,
    has_projects_table: bool,
    raw_ws: str | None,
    ws: str | None,
    explicit_pid: str | None,
    project_name_hint: str | None,
    now_ms: int,
) -> tuple[str | None, bool]:
    synth_pid = _deterministic_project_id(ws) if (ws and ws not in {"/", "."}) else None
    if not has_projects_table or not ws:
        return (explicit_pid or synth_pid), False

    lookup_paths = [ws]
    if raw_ws and raw_ws != ws:
        lookup_paths.append(raw_ws)
    for cand_path in lookup_paths:
        existing_proj = conn.execute(
            "SELECT project_id FROM projects WHERE canonical_root_path = ?",
            (cand_path,),
        ).fetchone()
        if existing_proj and existing_proj[0]:
            resolved_pid = str(existing_proj[0])
            conn.execute(
                "UPDATE projects SET updated_at_ms = MAX(updated_at_ms, ?) WHERE project_id = ?",
                (now_ms, resolved_pid),
            )
            return resolved_pid, True

    cand_pid = explicit_pid or synth_pid
    if not cand_pid:
        return None, False

    conflict_row = conn.execute(
        "SELECT canonical_root_path FROM projects WHERE project_id = ?",
        (cand_pid,),
    ).fetchone()
    if conflict_row and conflict_row[0] and _normalize_workspace_path(str(conflict_row[0])) != ws:
        cand_pid = synth_pid or f"proj-{hashlib.sha256(ws.encode('utf-8')).hexdigest()[:24]}"
        second_conflict = conn.execute(
            "SELECT canonical_root_path FROM projects WHERE project_id = ?",
            (cand_pid,),
        ).fetchone()
        if second_conflict and second_conflict[0] and _normalize_workspace_path(str(second_conflict[0])) != ws:
            cand_pid = f"proj-{hashlib.sha256(ws.encode('utf-8')).hexdigest()[:24]}"

    proj_title = (project_name_hint or "").strip() or Path(ws).name or cand_pid
    conn.execute(
        """INSERT INTO projects(project_id, canonical_root_path, title, git_remote, updated_at_ms)
        VALUES (?, ?, ?, NULL, ?)
        ON CONFLICT(project_id) DO UPDATE SET
            title = COALESCE(NULLIF(excluded.title, ''), projects.title),
            updated_at_ms = MAX(projects.updated_at_ms, excluded.updated_at_ms)""",
        (cand_pid, ws, proj_title, now_ms),
    )
    return cand_pid, True


def _build_block_payload(
    blk: dict[str, Any],
    *,
    node: MessageNode,
    single_block: bool,
    orig_content: Any,
    block_node_id: str | None,
    block_parent_id: str | None,
    src_fmt: str,
    ws: str | None,
    redact_secrets: bool,
) -> dict[str, Any] | None:
    kind = blk.get("kind")
    payload: dict[str, Any] = {"source_harness": src_fmt}
    if block_node_id:
        payload["node_id"] = block_node_id
    if block_parent_id:
        payload["parent_node_id"] = block_parent_id

    if kind == "thinking":
        think_txt = str(blk.get("text") or "").strip()
        if redact_secrets and think_txt:
            think_txt, _ = redact_text(think_txt)
        if not think_txt:
            return None
        sig = blk.get("signature")
        if redact_secrets and isinstance(sig, str):
            sig, _ = redact_text(sig)
        redacted_flag = bool(blk.get("redacted"))
        if single_block and isinstance(orig_content, dict):
            b_content: Any = {**orig_content, "thinking": think_txt}
        else:
            b_content = {
                "type": "redacted_thinking" if redacted_flag else "thinking",
                "thinking": think_txt,
            }
            if isinstance(sig, str) and sig:
                b_content["signature"] = sig
        payload.update(
            {
                "role": "thinking",
                "event_type": "thinking",
                "text": think_txt,
                "thinking": think_txt,
            }
        )
        if ws:
            payload["cwd"] = ws
        if _needs_json_encoding(b_content):
            payload["nexus_content_json"] = json.dumps(b_content, ensure_ascii=False)
        else:
            payload["content"] = b_content
        return payload

    if kind == "tool_use":
        call_id = str(blk.get("call_id") or "").strip()
        tool_name = str(blk.get("name") or "").strip()
        inp_raw = blk.get("input") if isinstance(blk.get("input"), dict) else {}
        inp = _redacted_content(inp_raw) if redact_secrets else dict(inp_raw)
        cmd = blk.get("command")
        if isinstance(cmd, str) and redact_secrets:
            cmd, _ = redact_text(cmd)
        cwd_val = blk.get("cwd")
        if isinstance(cwd_val, str) and redact_secrets:
            cwd_val, _ = redact_text(cwd_val)
        args_json = json.dumps(inp, ensure_ascii=False, sort_keys=True)

        if single_block and node.role == "tool_call" and (node.text or "").strip():
            text = (node.text or "").strip()
            if redact_secrets:
                text, _ = redact_text(text)
        else:
            label_head = f"tool:{tool_name}" if tool_name else "tool_call"
            detail = str(cmd).strip() if isinstance(cmd, str) and cmd.strip() else (args_json if inp else "")
            text = f"{label_head} {detail}".strip()[:400] or "tool_call"
            if redact_secrets:
                text, _ = redact_text(text)

        if single_block and isinstance(orig_content, dict):
            b_content = dict(orig_content)
            if call_id and not b_content.get("call_id"):
                b_content["call_id"] = call_id
            if tool_name and not b_content.get("tool_name") and not b_content.get("name"):
                b_content["tool_name"] = tool_name
            if inp and "arguments" not in b_content and "input" not in b_content:
                b_content["input"] = inp
                b_content["arguments"] = inp
        else:
            b_content = {
                "type": "tool_use",
                "id": call_id,
                "call_id": call_id,
                "name": tool_name,
                "tool_name": tool_name,
                "input": inp,
                "arguments": inp,
                "arguments_json": args_json,
            }
            if isinstance(cmd, str) and cmd:
                b_content["command"] = cmd
            if isinstance(cwd_val, str) and cwd_val:
                b_content["cwd"] = cwd_val

        payload.update(
            {
                "role": "tool_call",
                "event_type": "tool_use",
                "text": text,
                "arguments_json": args_json,
            }
        )
        if call_id:
            payload["call_id"] = call_id
        if tool_name:
            payload["tool_name"] = tool_name
            payload["name"] = tool_name
        if not _needs_json_encoding(inp):
            payload["arguments"] = inp
            payload["input"] = inp
        if isinstance(cmd, str) and cmd:
            payload["command"] = cmd
        eff_cwd = cwd_val if isinstance(cwd_val, str) and cwd_val else ws
        if eff_cwd:
            payload["cwd"] = eff_cwd
        if _needs_json_encoding(b_content):
            payload["nexus_content_json"] = json.dumps(b_content, ensure_ascii=False)
        else:
            payload["content"] = b_content
        return payload

    if kind == "tool_result":
        call_id = str(blk.get("call_id") or "").strip()
        tool_name = str(blk.get("name") or "").strip()
        out_str = str(blk.get("output") or "")
        if redact_secrets and out_str:
            out_str, _ = redact_text(out_str)
        is_error = bool(blk.get("is_error"))
        exit_code = blk.get("exit_code")
        text = out_str.strip() or (f"tool_result:{tool_name or call_id}" if (tool_name or call_id) else "tool_result")

        if single_block and isinstance(orig_content, dict):
            b_content = dict(orig_content)
            if call_id and not b_content.get("call_id") and not b_content.get("tool_use_id"):
                b_content["call_id"] = call_id
            if "output" not in b_content and "content" not in b_content:
                b_content["output"] = out_str
        else:
            b_content = {
                "type": "tool_result",
                "tool_use_id": call_id,
                "call_id": call_id,
                "content": out_str,
                "output": out_str,
                "is_error": is_error,
            }
            if tool_name:
                b_content["tool_name"] = tool_name
                b_content["name"] = tool_name
            if isinstance(exit_code, int) and not isinstance(exit_code, bool):
                b_content["exit_code"] = exit_code

        payload.update(
            {
                "role": "tool_result",
                "event_type": "tool_result",
                "text": text,
                "output": out_str,
                "is_error": is_error,
            }
        )
        if call_id:
            payload["call_id"] = call_id
        if tool_name:
            payload["tool_name"] = tool_name
            payload["name"] = tool_name
        if isinstance(exit_code, int) and not isinstance(exit_code, bool) and not _needs_json_encoding(exit_code):
            payload["exit_code"] = exit_code
        if ws:
            payload["cwd"] = ws
        if _needs_json_encoding(b_content):
            payload["nexus_content_json"] = json.dumps(b_content, ensure_ascii=False)
        else:
            payload["content"] = b_content
        return payload

    # kind == "text"
    txt = str(blk.get("text") or "").strip()
    if not txt:
        return None
    if redact_secrets:
        txt, _ = redact_text(txt)
    raw_role = str(blk.get("role") or node.role or "user")
    if raw_role == "developer":
        role = "system"
    elif raw_role in {"user", "assistant", "thinking", "system", "tool_call", "tool_result", "tool"}:
        role = raw_role
    else:
        role = "user"
    ev_kind = (
        node.event_type
        if (single_block and node.event_type and node.event_type not in {"tool_use", "tool_result", "thinking"})
        else "message"
    )
    payload.update(
        {
            "role": role,
            "event_type": ev_kind,
            "text": txt,
        }
    )
    if ws:
        payload["cwd"] = ws
    if single_block and isinstance(orig_content, (dict, list)):
        if _needs_json_encoding(orig_content):
            payload["nexus_content_json"] = json.dumps(orig_content, ensure_ascii=False)
        else:
            payload["content"] = orig_content
    return payload


def _upsert_session_row(
    conn: sqlite3.Connection,
    session_cols: set[str],
    *,
    sid: str,
    proj_id: str | None,
    parent_sid: str | None,
    root_sid: str,
    rel_kind: str | None,
    title: str,
    ws: str | None,
    seq: int,
    prev_hash: str,
    now_ms: int,
) -> None:
    if "session_id" not in session_cols:
        return
    values: dict[str, Any] = {
        "session_id": sid,
        "project_id": proj_id,
        "parent_session_id": parent_sid,
        "root_session_id": root_sid,
        "relation_kind": rel_kind,
        "title": title,
        "workspace_cwd": ws,
        "head_sequence": seq,
        "head_hash": prev_hash,
        "status": "active",
        "created_at_ms": now_ms,
        "updated_at_ms": now_ms,
    }
    active = [k for k in values if k in session_cols]
    updates: list[str] = []
    if "head_sequence" in session_cols:
        updates.append("head_sequence = excluded.head_sequence")
    if "head_hash" in session_cols:
        updates.append("head_hash = excluded.head_hash")
    if "project_id" in session_cols:
        updates.append("project_id = COALESCE(excluded.project_id, sessions.project_id)")
    if "parent_session_id" in session_cols:
        updates.append("parent_session_id = COALESCE(excluded.parent_session_id, sessions.parent_session_id)")
    if "root_session_id" in session_cols:
        updates.append(
            "root_session_id = CASE "
            "WHEN (sessions.root_session_id IS NULL OR sessions.root_session_id = '' OR sessions.root_session_id = sessions.session_id) "
            "AND excluded.root_session_id IS NOT NULL AND excluded.root_session_id != '' AND excluded.root_session_id != excluded.session_id "
            "THEN excluded.root_session_id "
            "ELSE COALESCE(NULLIF(sessions.root_session_id, ''), excluded.root_session_id) END"
        )
    if "relation_kind" in session_cols:
        updates.append("relation_kind = COALESCE(excluded.relation_kind, sessions.relation_kind)")
    if "workspace_cwd" in session_cols:
        updates.append("workspace_cwd = COALESCE(excluded.workspace_cwd, sessions.workspace_cwd)")
    if "title" in session_cols:
        updates.append(
            "title = CASE WHEN (sessions.title IS NULL OR sessions.title = '' OR sessions.title = sessions.session_id) "
            "AND excluded.title IS NOT NULL AND excluded.title != '' THEN excluded.title ELSE sessions.title END"
        )
    if "updated_at_ms" in session_cols:
        updates.append("updated_at_ms = MAX(sessions.updated_at_ms, excluded.updated_at_ms)")

    conflict = f"ON CONFLICT(session_id) DO UPDATE SET {', '.join(updates)}" if updates else "ON CONFLICT(session_id) DO NOTHING"
    conn.execute(
        f"INSERT INTO sessions ({', '.join(active)}) VALUES ({', '.join('?' for _ in active)}) {conflict}",
        [values[k] for k in active],
    )


def import_graphs_to_canonical_sqlite(
    db_path: str | Path,
    graphs: Iterable[ConversationGraph],
    *,
    actor_id: str = "python:cold-import",
    redact_secrets: bool = True,
) -> dict[str, Any]:
    """Cold-import one or more Python `ConversationGraph`s into Rust `canonical.sqlite`.

    Requires `canonical.sqlite` to have been initialized by `nexus-core` (Schema v1–v7)
    or creates minimal compatible v7 tables if absent.
    """
    p = safe_expanduser(db_path)
    assert_not_live_t3_userdata_path(p)
    p.parent.mkdir(parents=True, exist_ok=True)
    conn = sqlite3.connect(str(p), timeout=5.0)
    conn.execute("PRAGMA journal_mode = WAL")
    conn.execute("PRAGMA busy_timeout = 5000")

    sessions_imported = 0
    events_appended = 0
    projects_upserted = 0
    now_ms = int(time.time() * 1000)

    try:
        conn.execute("BEGIN IMMEDIATE")
        tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        if "session_events" not in tables:
            _ensure_minimal_canonical_schema(conn)
            tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}

        columns = _section_columns(conn)
        session_cols = {r[1] for r in conn.execute("PRAGMA table_info(sessions)")} if "sessions" in tables else set()
        fts_cols = (
            [r[1] for r in conn.execute("PRAGMA table_info(session_events_fts)")]
            if "session_events_fts" in tables
            else []
        )

        for graph in graphs:
            sid = (graph.source_id or "").strip()
            if not sid:
                sid = f"pyimp-{hashlib.sha256((graph.title or 'untitled').encode()).hexdigest()[:16]}"
            title = (graph.title or sid).strip()[:240]
            if redact_secrets and title:
                title, _ = redact_text(title)
            raw_ws = (graph.workspace or "").strip() or None
            ws = _normalize_workspace_path(raw_ws)
            explicit_pid = str(graph.metadata.get("project_id") or "").strip() or None
            project_name_hint = str(graph.metadata.get("project_name") or "").strip() or None

            # 1. Resolve & deduplicate project BEFORE emitting `session.created`
            proj_id, did_upsert_proj = _resolve_and_upsert_project(
                conn,
                has_projects_table=("projects" in tables),
                raw_ws=raw_ws,
                ws=ws,
                explicit_pid=explicit_pid,
                project_name_hint=project_name_hint,
                now_ms=now_ms,
            )
            if did_upsert_proj:
                projects_upserted += 1

            # 2. Resolve section (including `section_name`-only sources) BEFORE `session.created`
            raw_sec_id = str(graph.metadata.get("section_id") or graph.metadata.get("group_id") or "").strip()
            raw_sec_name = str(graph.metadata.get("section_name") or graph.metadata.get("group_title") or "")
            sec_id, sec_name = _resolve_section(conn, columns, raw_sec_id, raw_sec_name)

            # 3. Resolve lineage (`parent_session_id`, `root_session_id`, `relation_kind`)
            parent_sid = (
                str(
                    graph.metadata.get("parent_session_id")
                    or graph.metadata.get("parent_thread_id")
                    or ""
                ).strip()
                or None
            )
            raw_root_sid = (
                str(
                    graph.metadata.get("root_session_id")
                    or graph.metadata.get("root_thread_id")
                    or ""
                ).strip()
                or None
            )
            root_sid = raw_root_sid or parent_sid or sid
            rel_kind = (
                str(graph.metadata.get("relation_kind") or "").strip()
                or ("subagent" if (parent_sid and graph.metadata.get("subagent_role")) else None)
            )

            # Fetch current chain head if session already exists
            row = conn.execute(
                "SELECT event_json FROM session_events WHERE session_id = ? ORDER BY sequence DESC LIMIT 1",
                (sid,),
            ).fetchone()
            if row:
                prev_ev = validate_session_event(json.loads(row[0]))
                seq = int(prev_ev["sequence"])
                prev_hash = str(prev_ev["event_hash"])
                fencing_floor = int(prev_ev["fencing_token"])
            else:
                seq = 0
                prev_hash = GENESIS_HASH
                fencing_floor = 1

            fencing_token = str(max(1, fencing_floor))
            src_fmt = graph.source_format or "python-import"

            # Emit `session.created` if brand new
            meta_eid = _safe_id(f"{sid}-meta", "py")
            if seq == 0:
                meta_payload: dict[str, Any] = {
                    "source_harness": src_fmt,
                    "title": title,
                }
                if ws:
                    meta_payload["cwd"] = ws
                if proj_id:
                    meta_payload["project_id"] = proj_id
                if sec_id:
                    meta_payload["section_id"] = sec_id
                if sec_name:
                    meta_payload["section_name"] = sec_name
                if parent_sid:
                    meta_payload["parent_session_id"] = parent_sid
                if raw_root_sid or parent_sid:
                    meta_payload["root_session_id"] = root_sid
                if rel_kind:
                    meta_payload["relation_kind"] = rel_kind
                seq += 1
                ev = create_session_event(
                    event_id=meta_eid,
                    session_id=sid,
                    sequence=seq,
                    actor_id=actor_id,
                    fencing_token=fencing_token,
                    event_type="session.created",
                    recorded_at=_now_rfc3339(),
                    payload=meta_payload,
                    prev_hash=prev_hash,
                )
                raw_ev = json.dumps(ev, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
                cur = conn.execute(
                    "INSERT OR IGNORE INTO session_events(session_id, sequence, event_id, event_json) VALUES (?, ?, ?, ?)",
                    (sid, seq, ev["event_id"], raw_ev),
                )
                if cur.rowcount > 0:
                    _sync_event_fts(conn, fts_cols, sid, ev, title)
                    prev_hash = ev["event_hash"]
                    events_appended += 1
            elif fts_cols:
                existing_meta = conn.execute(
                    "SELECT event_json FROM session_events WHERE event_id = ?",
                    (meta_eid,),
                ).fetchone()
                if existing_meta and existing_meta[0]:
                    _ensure_fts_for_existing_event(conn, fts_cols, sid, str(existing_meta[0]), title)

            for idx, node in enumerate(graph.nodes):
                orig_content = node.content
                if redact_secrets and isinstance(orig_content, (dict, list)):
                    orig_content = _redacted_content(orig_content)
                blocks = expand_message_node_blocks(node)
                if not blocks:
                    continue
                single_block = len(blocks) == 1
                base_nid = str(node.node_id) if node.node_id else f"n{idx}"
                prev_part_nid: str | None = str(node.parent_id) if node.parent_id else None

                for b_idx, blk in enumerate(blocks):
                    is_last_block = b_idx == len(blocks) - 1
                    if single_block:
                        eid = _safe_id(f"{sid}-{node.node_id or idx}", "py")
                        block_nid: str | None = str(node.node_id) if node.node_id else None
                    else:
                        eid = _safe_id(f"{sid}-{node.node_id or idx}-b{b_idx}", "py")
                        block_nid = base_nid if is_last_block else f"{base_nid}:part{b_idx}"

                    existing_ev = conn.execute(
                        "SELECT event_json FROM session_events WHERE event_id = ?",
                        (eid,),
                    ).fetchone()
                    if existing_ev:
                        if fts_cols and existing_ev[0]:
                            _ensure_fts_for_existing_event(conn, fts_cols, sid, str(existing_ev[0]), title)
                        if block_nid:
                            prev_part_nid = block_nid
                        continue

                    payload = _build_block_payload(
                        blk,
                        node=node,
                        single_block=single_block,
                        orig_content=orig_content,
                        block_node_id=block_nid,
                        block_parent_id=prev_part_nid,
                        src_fmt=src_fmt,
                        ws=ws,
                        redact_secrets=redact_secrets,
                    )
                    if payload is None:
                        continue

                    seq += 1
                    ev = create_session_event(
                        event_id=eid,
                        session_id=sid,
                        sequence=seq,
                        actor_id=actor_id,
                        fencing_token=fencing_token,
                        event_type="message.appended",
                        recorded_at=_normalize_ts(node.timestamp),
                        payload=payload,
                        prev_hash=prev_hash,
                    )
                    raw_ev = json.dumps(ev, ensure_ascii=False, sort_keys=True, separators=(",", ":"))
                    conn.execute(
                        "INSERT INTO session_events(session_id, sequence, event_id, event_json) VALUES (?, ?, ?, ?)",
                        (sid, seq, ev["event_id"], raw_ev),
                    )
                    _sync_event_fts(conn, fts_cols, sid, ev, title)
                    prev_hash = ev["event_hash"]
                    events_appended += 1
                    if block_nid:
                        prev_part_nid = block_nid

            if "sessions" in tables:
                _upsert_session_row(
                    conn,
                    session_cols,
                    sid=sid,
                    proj_id=proj_id,
                    parent_sid=parent_sid,
                    root_sid=root_sid,
                    rel_kind=rel_kind,
                    title=title,
                    ws=ws,
                    seq=seq,
                    prev_hash=prev_hash,
                    now_ms=now_ms,
                )
            if sec_id:
                _write_section(
                    conn,
                    columns,
                    sid,
                    sec_id,
                    sec_name,
                    src_fmt,
                    graph.metadata.get("source_item_key"),
                    now_ms,
                )
            sessions_imported += 1

        conn.commit()
    except Exception:
        conn.rollback()
        raise
    finally:
        conn.close()

    return {
        "sessions_imported": sessions_imported,
        "events_appended": events_appended,
        "projects_upserted": projects_upserted,
    }


def export_canonical_sqlite_to_graphs(
    db_path: str | Path,
    *,
    session_id: str | None = None,
) -> list[ConversationGraph]:
    """Read & cryptographically verify sessions from Rust `canonical.sqlite` into `ConversationGraph`s."""
    p = Path(db_path)
    if not p.is_file():
        return []
    conn = sqlite3.connect(sqlite_readonly_uri(p), uri=True)
    conn.row_factory = sqlite3.Row
    graphs: list[ConversationGraph] = []
    try:
        tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        if "session_events" not in tables:
            return []
        if session_id:
            sids = [session_id]
        else:
            sids = [
                str(r[0])
                for r in conn.execute(
                    "SELECT DISTINCT session_id FROM session_events ORDER BY session_id ASC"
                )
            ]

        session_cols = {r[1] for r in conn.execute("PRAGMA table_info(sessions)")} if "sessions" in tables else set()
        groups, members = _section_columns(conn)
        gid = _column(groups, "section_id", "group_id", "id")
        label = _column(groups, "name", "title")
        mid = _column(members, "section_id", "group_id")
        session_col = _column(members, "session_id", "thread_id")

        for sid in sids:
            rows = conn.execute(
                "SELECT event_json FROM session_events WHERE session_id = ? ORDER BY sequence ASC",
                (sid,),
            ).fetchall()
            if not rows:
                continue
            prev_ev: dict[str, Any] | None = None
            raw_nodes: list[dict[str, Any]] = []
            seen_nids: set[str] = set()
            title = sid
            ws: str | None = None
            proj_id: str | None = None
            section_id: str | None = None
            section_name: str | None = None
            parent_session_id: str | None = None
            root_session_id: str | None = None
            relation_kind: str | None = None
            prev_node_id: str | None = None

            if "sessions" in tables and "session_id" in session_cols:
                want_cols = [
                    c
                    for c in (
                        "project_id",
                        "parent_session_id",
                        "root_session_id",
                        "relation_kind",
                        "title",
                        "workspace_cwd",
                    )
                    if c in session_cols
                ]
                if want_cols:
                    srow = conn.execute(
                        f"SELECT {', '.join(want_cols)} FROM sessions WHERE session_id = ?",
                        (sid,),
                    ).fetchone()
                    if srow is not None:
                        smap = {c: srow[c] for c in want_cols}
                        if isinstance(smap.get("title"), str) and smap["title"].strip():
                            title = smap["title"].strip()
                        if isinstance(smap.get("workspace_cwd"), str) and smap["workspace_cwd"].strip():
                            ws = smap["workspace_cwd"].strip()
                        if isinstance(smap.get("project_id"), str) and smap["project_id"].strip():
                            proj_id = smap["project_id"].strip()
                        if isinstance(smap.get("parent_session_id"), str) and smap["parent_session_id"].strip():
                            parent_session_id = smap["parent_session_id"].strip()
                        if isinstance(smap.get("root_session_id"), str) and smap["root_session_id"].strip():
                            root_session_id = smap["root_session_id"].strip()
                        if isinstance(smap.get("relation_kind"), str) and smap["relation_kind"].strip():
                            relation_kind = smap["relation_kind"].strip()

            for idx, r in enumerate(rows):
                ev = validate_session_event(json.loads(r[0]), previous_event=prev_ev)
                prev_ev = ev
                pl = ev["payload"]
                if isinstance(pl.get("title"), str) and pl["title"].strip():
                    title = pl["title"].strip()
                if isinstance(pl.get("cwd"), str) and pl["cwd"].strip() and not ws:
                    ws = pl["cwd"].strip()
                if isinstance(pl.get("project_id"), str) and pl["project_id"].strip() and not proj_id:
                    proj_id = pl["project_id"].strip()
                if isinstance(pl.get("section_id"), str) and pl["section_id"].strip():
                    section_id = pl["section_id"].strip()
                if isinstance(pl.get("section_name"), str) and pl["section_name"].strip():
                    section_name = _readable_name(pl["section_name"]) or section_name
                if isinstance(pl.get("parent_session_id"), str) and pl["parent_session_id"].strip() and not parent_session_id:
                    parent_session_id = pl["parent_session_id"].strip()
                if isinstance(pl.get("root_session_id"), str) and pl["root_session_id"].strip() and (
                    not root_session_id or root_session_id == sid
                ):
                    root_session_id = pl["root_session_id"].strip()
                if isinstance(pl.get("relation_kind"), str) and pl["relation_kind"].strip() and not relation_kind:
                    relation_kind = pl["relation_kind"].strip()

                if ev["event_type"] != "message.appended":
                    continue
                role = str(pl.get("role") or "user")
                text = str(pl.get("text") or "")
                nid = str(pl.get("node_id") or ev["event_id"])
                if nid in seen_nids:
                    nid = f"{nid}-{idx}"
                seen_nids.add(nid)
                if "node_id" in pl:
                    pid = str(pl["parent_node_id"]) if pl.get("parent_node_id") else None
                else:
                    pid = str(pl["parent_node_id"]) if pl.get("parent_node_id") else prev_node_id

                default_ev_type = (
                    "tool_use"
                    if role == "tool_call"
                    else ("tool_result" if role in {"tool_result", "tool"} else ("thinking" if role == "thinking" else "message"))
                )
                parent_tu = (
                    str(pl["call_id"])
                    if role in {"tool_result", "tool"} and isinstance(pl.get("call_id"), str) and pl["call_id"].strip()
                    else None
                )
                raw_nodes.append(
                    {
                        "node_id": nid,
                        "parent_id": pid,
                        "role": role,
                        "text": text,
                        "timestamp": ev["recorded_at"],
                        "content": _message_content(pl, text),
                        "raw_record": ev,
                        "event_type": str(pl.get("event_type") or default_ev_type),
                        "parent_tool_use_id": parent_tu,
                    }
                )
                prev_node_id = nid

            child_map: dict[str, list[str]] = {n["node_id"]: [] for n in raw_nodes}
            for n in raw_nodes:
                pid = n["parent_id"]
                if pid is not None:
                    if pid in child_map and pid != n["node_id"]:
                        if n["node_id"] not in child_map[pid]:
                            child_map[pid].append(n["node_id"])
                    else:
                        n["parent_id"] = None

            nodes = [
                MessageNode(
                    node_id=n["node_id"],
                    parent_id=n["parent_id"],
                    child_ids=tuple(child_map[n["node_id"]]),
                    role=n["role"],
                    text=n["text"],
                    timestamp=n["timestamp"],
                    content=n["content"],
                    raw_record=n["raw_record"],
                    event_type=n["event_type"],
                    parent_tool_use_id=n["parent_tool_use_id"],
                )
                for n in raw_nodes
            ]

            if (not section_id or not section_name) and gid and label and mid and session_col:
                match = conn.execute(
                    f"SELECT g.{gid}, g.{label} FROM section_memberships m JOIN section_groups g ON m.{mid}=g.{gid} "
                    f"WHERE m.{session_col}=? AND (? IS NULL OR g.{gid}=?) ORDER BY g.{gid} LIMIT 1",
                    (sid, section_id, section_id),
                ).fetchone()
                if match:
                    section_id = match[0]
                    section_name = section_name or _readable_name(match[1] or "") or None

            roots = tuple(n.node_id for n in nodes if not n.parent_id)
            active = nodes[-1].node_id if nodes else None
            graphs.append(
                ConversationGraph(
                    source_format="nexus_canonical_v2",
                    source_id=sid,
                    title=title,
                    workspace=ws,
                    nodes=tuple(nodes),
                    root_ids=roots,
                    active_node_id=active,
                    metadata={
                        "project_id": proj_id,
                        "section_id": section_id,
                        "section_name": section_name,
                        "parent_session_id": parent_session_id,
                        "root_session_id": root_session_id or parent_session_id or sid,
                        "relation_kind": relation_kind,
                        "event_count": len(rows),
                    },
                    raw_source={"canonical_session_id": sid},
                )
            )
    finally:
        conn.close()
    return graphs
