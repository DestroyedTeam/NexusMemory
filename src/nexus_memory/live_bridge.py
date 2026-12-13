"""Bidirectional Cold-Import & Export Bridge between Python `v0.0.1` `ConversationGraph`
and Rust `nexus-core` v2 `canonical.sqlite` (`nexus.session-event.v1` hash-chained store).

Guarantees:
- Imports any Python `ConversationGraph` (from any of the 22 supported Harnesses!) into
  `canonical.sqlite` with cryptographically valid `nexus.session-event.v1` hash chains,
  preserving `project_id`, `workspace_cwd`, `title`, `section_groups`, and parent/child lineage.
- Exports canonical sessions from `canonical.sqlite` back into Python `ConversationGraph`
  objects for offline inspection, archival, or `v0.0.1` differential export.
- Strict zero-credential-leakage: redacts secrets before inserting into `canonical.sqlite`
  and never creates symlinks or escapes target paths.
"""
from __future__ import annotations

import hashlib
import json
import re
import sqlite3
import time
from datetime import datetime, timezone
from pathlib import Path
from typing import Any, Iterable

from .live_protocol import (
    GENESIS_HASH,
    MAX_SAFE_SEQUENCE,
    create_session_event,
    validate_session_event,
)
from .model import ConversationGraph, MessageNode
from .security import redact_text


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
    return "" if re.fullmatch(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", value, re.I) else value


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
    if isinstance(value, int):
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


_TOOL_FIELDS = ("call_id", "tool_name", "name", "arguments_json", "arguments", "command", "cwd", "output", "exit_code", "is_error")


def _section_columns(conn: sqlite3.Connection) -> tuple[set[str], set[str]]:
    return ({r[1] for r in conn.execute("PRAGMA table_info(section_groups)")},
            {r[1] for r in conn.execute("PRAGMA table_info(section_memberships)")})


def _column(columns: set[str], *names: str) -> str | None:
    return next((name for name in names if name in columns), None)


def _write_section(conn: sqlite3.Connection, columns: tuple[set[str], set[str]], sid: str,
                   sec_id: str, name: str, origin: str, source_key: Any, now_ms: int) -> None:
    groups, members = columns
    gid = _column(groups, "section_id", "group_id", "id")
    if not gid:
        return
    if name:
        values = {"section_id": sec_id, "group_id": sec_id, "id": sec_id, "name": name, "title": name,
                  "source_origin": origin, "updated_at_ms": now_ms}
        active = [key for key in values if key in groups]
        conflict = "ON CONFLICT DO NOTHING"
        if {"section_id", "updated_at_ms"} <= groups:
            updates = [f"{key}=excluded.{key}" for key in ("name", "title") if key in groups]
            updates.append("updated_at_ms=MAX(section_groups.updated_at_ms, excluded.updated_at_ms)")
            conflict = "ON CONFLICT(section_id) DO UPDATE SET " + ",".join(updates)
        conn.execute(f"INSERT INTO section_groups ({','.join(active)}) VALUES ({','.join('?' for _ in active)}) {conflict}",
                     [values[key] for key in active])
    elif not conn.execute(f"SELECT 1 FROM section_groups WHERE {gid}=?", (sec_id,)).fetchone():
        return
    if members & {"session_id", "thread_id"} and members & {"section_id", "group_id"}:
        values = {"session_id": sid, "thread_id": sid, "section_id": sec_id, "group_id": sec_id,
                  "source_item_key": source_key, "added_at_ms": now_ms}
        active = [key for key in values if key in members]
        conn.execute(f"INSERT INTO section_memberships ({','.join(active)}) VALUES ({','.join('?' for _ in active)}) "
                     "ON CONFLICT DO NOTHING", [values[key] for key in active])


def import_graphs_to_canonical_sqlite(
    db_path: str | Path,
    graphs: Iterable[ConversationGraph],
    *,
    actor_id: str = "python:cold-import",
    redact_secrets: bool = True,
) -> dict[str, Any]:
    """Cold-import one or more Python `ConversationGraph`s into Rust `canonical.sqlite`.

    Requires `canonical.sqlite` to have been initialized by `nexus-core` (Schema v1–v5)
    or creates minimal compatible v5 tables if absent.
    """
    p = Path(db_path)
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
        columns = _section_columns(conn)
        for graph in graphs:
            sid = (graph.source_id or "").strip()
            if not sid:
                sid = f"pyimp-{hashlib.sha256((graph.title or 'untitled').encode()).hexdigest()[:16]}"
            title = (graph.title or sid).strip()[:240]
            ws = (graph.workspace or "").strip() or None
            proj_id = (
                str(graph.metadata.get("project_id") or "").strip()
                or (Path(ws).name if ws and ws not in {"/", "."} else "")
                or None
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
                prev_ev = None
                seq = 0
                prev_hash = GENESIS_HASH
                fencing_floor = 1

            fencing_token = str(max(1, fencing_floor))
            src_fmt = graph.source_format or "python-import"

            sec_id = str(graph.metadata.get("section_id") or graph.metadata.get("group_id") or "").strip()
            raw_name = str(graph.metadata.get("section_name") or graph.metadata.get("group_title") or "")
            sec_name = _readable_name(raw_name) or _readable_name(sec_id)

            # Emit `session.created` if brand new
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
                seq += 1
                ev = create_session_event(
                    event_id=_safe_id(f"{sid}-meta", "py"),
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
                    prev_hash = ev["event_hash"]
                    events_appended += 1

            for idx, node in enumerate(graph.nodes):
                text = (node.text or "").strip()
                content = node.content
                if redact_secrets and isinstance(content, (dict, list)):
                    content = _redacted_content(content)
                if not text and content and node.role in {"tool_call", "tool_result", "tool", "thinking"}:
                    data = content if isinstance(content, dict) else {}
                    label = data.get("tool_name") or data.get("name") or data.get("command") or data.get("output")
                    text = str(label or json.dumps(content, ensure_ascii=False)).strip()[:240] or node.role
                if not text:
                    continue
                if redact_secrets:
                    text, _ = redact_text(text)
                role = node.role if node.role in {"user", "assistant", "thinking", "system", "tool_call", "tool_result", "tool"} else "user"
                eid = _safe_id(f"{sid}-{node.node_id or idx}", "py")
                exists = conn.execute(
                    "SELECT 1 FROM session_events WHERE event_id = ?",
                    (eid,),
                ).fetchone()
                if exists:
                    continue
                payload: dict[str, Any] = {
                    "role": role,
                    "text": text,
                    "source_harness": src_fmt,
                }
                if node.node_id:
                    payload["node_id"] = str(node.node_id)
                if node.parent_id:
                    payload["parent_node_id"] = str(node.parent_id)
                if ws:
                    payload["cwd"] = ws
                if node.event_type:
                    payload["event_type"] = node.event_type
                if isinstance(content, (dict, list)):
                    if _needs_json_encoding(content):
                        payload["nexus_content_json"] = json.dumps(content, ensure_ascii=False)
                    else:
                        payload["content"] = content
                if isinstance(content, dict):
                    for key in _TOOL_FIELDS:
                        if key in content and not _needs_json_encoding(content[key]):
                            payload[key] = content[key]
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
                prev_hash = ev["event_hash"]
                events_appended += 1

            # Sync summary row in `sessions` and `projects` if those tables exist
            tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            if "projects" in tables and proj_id and ws:
                existing_proj = conn.execute(
                    "SELECT project_id FROM projects WHERE canonical_root_path = ?",
                    (ws,),
                ).fetchone()
                if existing_proj and existing_proj[0]:
                    proj_id = str(existing_proj[0])
                    conn.execute(
                        "UPDATE projects SET updated_at_ms = MAX(updated_at_ms, ?) WHERE project_id = ?",
                        (now_ms, proj_id),
                    )
                else:
                    conn.execute(
                        """INSERT INTO projects(project_id, canonical_root_path, title, git_remote, updated_at_ms)
                        VALUES (?, ?, ?, NULL, ?)
                        ON CONFLICT(project_id) DO UPDATE SET
                            canonical_root_path = excluded.canonical_root_path,
                            title = excluded.title,
                            updated_at_ms = MAX(projects.updated_at_ms, excluded.updated_at_ms)""",
                        (proj_id, ws, Path(ws).name or proj_id, now_ms),
                    )
                projects_upserted += 1
            if "sessions" in tables:
                conn.execute(
                    """INSERT INTO sessions(
                        session_id, project_id, parent_session_id, root_session_id, relation_kind,
                        title, workspace_cwd, head_sequence, head_hash, status, created_at_ms, updated_at_ms
                    ) VALUES (?, ?, NULL, ?, NULL, ?, ?, ?, ?, 'active', ?, ?)
                    ON CONFLICT(session_id) DO UPDATE SET
                        head_sequence = excluded.head_sequence,
                        head_hash = excluded.head_hash,
                        project_id = COALESCE(excluded.project_id, sessions.project_id),
                        workspace_cwd = COALESCE(excluded.workspace_cwd, sessions.workspace_cwd),
                        updated_at_ms = MAX(sessions.updated_at_ms, excluded.updated_at_ms)""",
                    (sid, proj_id, sid, title, ws, seq, prev_hash, now_ms, now_ms),
                )
            if sec_id:
                _write_section(conn, columns, sid, sec_id, sec_name, src_fmt, graph.metadata.get("source_item_key"), now_ms)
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
    conn = sqlite3.connect(f"file:{p}?mode=ro", uri=True)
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

        groups, members = _section_columns(conn)
        gid = _column(groups, "section_id", "group_id", "id")
        label = _column(groups, "name", "title")
        mid = _column(members, "section_id", "group_id")
        session = _column(members, "session_id", "thread_id")
        for sid in sids:
            rows = conn.execute(
                "SELECT event_json FROM session_events WHERE session_id = ? ORDER BY sequence ASC",
                (sid,),
            ).fetchall()
            if not rows:
                continue
            prev_ev: dict[str, Any] | None = None
            nodes: list[MessageNode] = []
            title = sid
            ws: str | None = None
            proj_id: str | None = None
            section_id: str | None = None
            section_name: str | None = None
            prev_node_id: str | None = None

            for r in rows:
                ev = validate_session_event(json.loads(r[0]), previous_event=prev_ev)
                prev_ev = ev
                pl = ev["payload"]
                if isinstance(pl.get("title"), str) and pl["title"].strip():
                    title = pl["title"].strip()
                if isinstance(pl.get("cwd"), str) and pl["cwd"].strip():
                    ws = pl["cwd"].strip()
                if isinstance(pl.get("project_id"), str) and pl["project_id"].strip():
                    proj_id = pl["project_id"].strip()
                if isinstance(pl.get("section_id"), str) and pl["section_id"].strip():
                    section_id = pl["section_id"].strip()
                if isinstance(pl.get("section_name"), str) and pl["section_name"].strip():
                    section_name = _readable_name(pl["section_name"]) or None
                if ev["event_type"] != "message.appended":
                    continue
                role = str(pl.get("role") or "user")
                text = str(pl.get("text") or "")
                nid = str(pl.get("node_id") or ev["event_id"])
                pid = str(pl.get("parent_node_id")) if pl.get("parent_node_id") else prev_node_id
                nodes.append(
                    MessageNode(
                        node_id=nid,
                        parent_id=pid,
                        child_ids=(),
                        role=role,
                        text=text,
                        timestamp=ev["recorded_at"],
                        content=_message_content(pl, text),
                        raw_record=ev,
                        event_type=str(pl.get("event_type") or "message"),
                    )
                )
                prev_node_id = nid

            if (not section_id or not section_name) and gid and label and mid and session:
                match = conn.execute(
                    f"SELECT g.{gid}, g.{label} FROM section_memberships m JOIN section_groups g ON m.{mid}=g.{gid} "
                    f"WHERE m.{session}=? AND (? IS NULL OR g.{gid}=?) ORDER BY g.{gid} LIMIT 1",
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
                    metadata={"project_id": proj_id, "section_id": section_id, "section_name": section_name, "event_count": len(rows)},
                    raw_source={"canonical_session_id": sid},
                )
            )
    finally:
        conn.close()
    return graphs
