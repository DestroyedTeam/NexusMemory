"""Reader and writer for OpenAI Codex CLI (0.154+) rollouts & Codex App databases/snapshots.

Read capabilities:
- Streaming line-by-line reader for `.jsonl` and `.jsonl.zst` (handles >256 MiB rollouts safely)
- Full modern Codex event coverage: `session_meta`, `response_item` (`message`, `developer`,
  `function_call`, `function_call_output`, `custom_tool_call`, `custom_tool_call_output`,
  `agent_message`, `reasoning`, `compaction`), `event_msg` (`user_message`, `agent_message`,
  `token_count`, `turn_aborted`, `interrupted`), `token_usage_record`
- Full `~/.codex` home directory scan (`sessions/`, `archived_sessions/`, `session_index.jsonl`,
  read-only `state_5.sqlite` joining `projects` + `project_roots` + `thread_sections` +
  `thread_spawn_edges` + `thread_attachments`, automatic `.jsonl` -> `.jsonl.zst` resolution,
  and `thread_history_1.sqlite` fallback when a rollout file was pruned)
- Codex App snapshot JSON reader

Write capabilities:
- Real `codex 0.154.0` `exec resume`-verified rollout JSONL builder (`build_codex_rollouts`):
  valid `session_meta` enum values (`source: "cli"`, `originator: "codex_cli_rs"`, `cli_version`,
  `timestamp`, `model_provider`), JSON-stringified `function_call.arguments`, strict tool-call /
  tool-output pairing (prevents `400 Invalid Params`), and exact `sessions/YYYY/MM/DD/rollout-...` paths.
"""

from __future__ import annotations

import base64
import hashlib
import io
import json
import os
import re
import shutil
import sqlite3
import subprocess
import uuid
from collections.abc import Callable, Iterator
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from .model import ConversationGraph, MessageNode, UsageSummary, content_text, extract_links
from .security import (
    assert_not_live_t3_userdata_path,
    atomic_write_bytes,
    is_ephemeral_scratch_path,
    is_synthetic_mesh_id,
    safe_expanduser,
    sqlite_readonly_uri,
)

CODEX_TARGET_CLI_VERSION = "0.173.0"


def read_codex_runtime_profile(codex_home: str | Path | None) -> dict[str, Any]:
    """Read non-secret runtime metadata (`model_provider`, `model`, `creator_user_id`, `creator_account_id`)
    from `<codex_home>/config.toml` and `<codex_home>/auth.json` (never returns tokens)."""
    profile: dict[str, Any] = {
        "model_provider": "openai",
        "model": "gpt-5.4",
        "creator_user_id": None,
        "creator_account_id": None,
    }
    if not codex_home:
        return profile
    home = Path(codex_home).expanduser()
    cfg = home / "config.toml"
    if cfg.is_file():
        try:
            for line in cfg.read_text(encoding="utf-8", errors="replace").splitlines():
                t = line.strip()
                if not t or t.startswith("#"):
                    continue
                if t.startswith("["):
                    break
                if "=" in t:
                    k, v = t.split("=", 1)
                    k = k.strip()
                    val = v.split("#", 1)[0].strip().strip('"').strip("'")
                    if k in {"model_provider", "model"} and val:
                        profile[k] = val
        except OSError:
            pass
    auth = home / "auth.json"
    if auth.is_file():
        try:
            data = json.loads(auth.read_text(encoding="utf-8-sig"))
            toks = data.get("tokens") if isinstance(data, dict) else None
            if isinstance(toks, dict):
                acc = toks.get("account_id")
                if isinstance(acc, str) and acc.strip():
                    profile["creator_account_id"] = acc.strip()
                id_tok = toks.get("id_token")
                if isinstance(id_tok, str) and id_tok.count(".") >= 2:
                    b64 = id_tok.split(".")[1]
                    b64 += "=" * (-len(b64) % 4)
                    claims = json.loads(base64.urlsafe_b64decode(b64))
                    auth_c = claims.get("https://api.openai.com/auth") if isinstance(claims, dict) else None
                    if isinstance(auth_c, dict):
                        uid = auth_c.get("chatgpt_user_id")
                        if isinstance(uid, str) and uid.strip():
                            profile["creator_user_id"] = uid.strip()
                        if not profile["creator_account_id"]:
                            aid = auth_c.get("chatgpt_account_id")
                            if isinstance(aid, str) and aid.strip():
                                profile["creator_account_id"] = aid.strip()
        except (OSError, ValueError, json.JSONDecodeError):
            pass
    return profile


def _iter_rollout_lines(path: Path) -> Iterator[tuple[int, str]]:
    """Stream lines from `.jsonl` or `.jsonl.zst` without loading huge files into RAM."""
    if path.suffix.lower() == ".zst":
        try:
            import zstandard  # type: ignore[import-not-found]

            with path.open("rb") as fh:
                dctx = zstandard.ZstdDecompressor()
                with dctx.stream_reader(fh) as reader:
                    text_stream = io.TextIOWrapper(reader, encoding="utf-8-sig", errors="replace")
                    for idx, line in enumerate(text_stream, 1):
                        yield idx, line
            return
        except ImportError:
            zstd_bin = shutil.which("zstd")
            if not zstd_bin:
                raise ValueError("cannot read .zst rollout: neither python 'zstandard' nor 'zstd' CLI is available")
            proc = subprocess.Popen([zstd_bin, "-dc", str(path)], stdout=subprocess.PIPE, stderr=subprocess.PIPE)
            assert proc.stdout is not None
            try:
                text_stream = io.TextIOWrapper(proc.stdout, encoding="utf-8-sig", errors="replace")
                for idx, line in enumerate(text_stream, 1):
                    yield idx, line
            finally:
                stderr_bytes = proc.stderr.read() if proc.stderr else b""
                rc = proc.wait()
            if rc != 0:
                raise ValueError(f"zstd decompression failed for {path.name}: {stderr_bytes.decode('utf-8', 'replace')}")
            return

    with path.open("r", encoding="utf-8-sig", errors="replace") as fh:
        for idx, line in enumerate(fh, 1):
            yield idx, line


def _read_rollout_text(path: Path) -> str:
    """Backwards-compatible helper returning full rollout text for small files."""
    return "".join(line for _, line in _iter_rollout_lines(path))


def parse_rollout(
    path: str | Path,
    *,
    archived: bool = False,
    retain_raw_records: bool = True,
) -> ConversationGraph:
    """Parse a single Codex CLI rollout `.jsonl` or `.jsonl.zst` file via streaming."""
    source_path = Path(path).expanduser()
    records: list[dict[str, Any]] = []
    record_count = 0
    session_meta: dict[str, Any] = {}
    first_thread_id: str | None = None

    nodes: list[MessageNode] = []
    existing_ids: set[str] = set()
    previous_id: str | None = None
    unmapped_types: dict[str, int] = {}
    all_links: list[str] = []
    seen_links: set[str] = set()
    usage_in = 0
    usage_out = 0
    usage_cache = 0
    usage_reasoning = 0
    interruption_count = 0
    # Cap in-memory raw_records automatically for massive (>25 MB) rollouts so we never OOM
    file_size = source_path.stat().st_size if source_path.is_file() else 0
    keep_raw = retain_raw_records and file_size <= 25 * 1024 * 1024

    for line_number, line in _iter_rollout_lines(source_path):
        if not line.strip():
            continue
        try:
            record = json.loads(line)
        except json.JSONDecodeError as exc:
            raise ValueError(f"invalid JSONL record at line {line_number}: {exc.msg}") from exc
        if not isinstance(record, dict):
            continue

        record_index = record_count
        record_count += 1
        if keep_raw:
            records.append(record)
        if first_thread_id is None and isinstance(record.get("thread_id"), str):
            first_thread_id = record["thread_id"]

        record_type = record.get("type")
        payload = record.get("payload")
        payload = payload if isinstance(payload, dict) else {}

        if record_type == "session_meta":
            if not session_meta:
                session_meta = payload
            continue

        # Token usage accounting (supports both legacy event_msg:token_count & modern token_usage_record)
        if (record_type == "event_msg" and payload.get("type") == "token_count") or record_type == "token_usage_record":
            totals = (
                payload.get("total_token_usage")
                or (payload.get("info") or {}).get("total_token_usage")
                or payload.get("usage")
                or payload
            )
            if isinstance(totals, dict):
                usage_in = max(usage_in, int(totals.get("input_tokens") or 0))
                usage_out = max(usage_out, int(totals.get("output_tokens") or 0))
                usage_cache = max(usage_cache, int(totals.get("cached_input_tokens") or totals.get("cache_read_input_tokens") or 0))
                usage_reasoning = max(usage_reasoning, int(totals.get("reasoning_output_tokens") or 0))
            lbl = "token_count" if record_type == "event_msg" else "token_usage_record"
            unmapped_types[lbl] = unmapped_types.get(lbl, 0) + 1
            continue

        if record_type == "event_msg" and payload.get("type") in {"turn_aborted", "interrupted"}:
            interruption_count += 1
            lbl = str(payload.get("type"))
            unmapped_types[lbl] = unmapped_types.get(lbl, 0) + 1
            continue

        role, content, event_type = _message_payload(record_type, payload)
        if role is None:
            label = str(payload.get("type", record_type or "unknown"))
            unmapped_types[label] = unmapped_types.get(label, 0) + 1
            continue

        text = content_text(content)
        # Deduplicate mirrored `event_msg` (`user_message`/`agent_message`) vs `response_item:message`
        # emitted back-to-back in legacy Codex rollouts so turns are never doubled.
        if nodes and role in {"user", "assistant"}:
            prev = nodes[-1]
            prev_rec_type = prev.raw_record.get("type") if isinstance(prev.raw_record, dict) else None
            if (
                prev.role == role
                and prev.text.strip()
                and prev.text.strip() == text.strip()
                and prev_rec_type in {"event_msg", "response_item"}
                and prev_rec_type != record_type
            ):
                continue

        node_id = _string(record.get("uuid"), payload.get("id"), payload.get("call_id"), record.get("id")) or str(
            record_index
        )
        if node_id in existing_ids:
            node_id = f"{node_id}-{record_index}"
        existing_ids.add(node_id)

        node_links = extract_links(text)
        for u in node_links:
            if u not in seen_links:
                seen_links.add(u)
                all_links.append(u)

        if nodes:
            prev = nodes[-1]
            nodes[-1] = MessageNode(
                node_id=prev.node_id,
                parent_id=prev.parent_id,
                child_ids=(node_id,),
                role=prev.role,
                text=prev.text,
                timestamp=prev.timestamp,
                content=prev.content,
                raw_record=prev.raw_record,
                event_type=prev.event_type,
                parent_tool_use_id=prev.parent_tool_use_id,
                attachments=prev.attachments,
                links=prev.links,
                usage=prev.usage,
                interrupted=prev.interrupted,
                is_sidechain=prev.is_sidechain,
            )
        nodes.append(
            MessageNode(
                node_id=node_id,
                parent_id=previous_id,
                child_ids=(),
                role=role,
                text=text,
                timestamp=record.get("timestamp", payload.get("timestamp")),
                content=content,
                raw_record=record if keep_raw else {"type": record_type, "payload_type": payload.get("type")},
                event_type=event_type,
                links=node_links,
            )
        )
        previous_id = node_id

    source_id = _string(
        session_meta.get("id"),
        session_meta.get("thread_id"),
        session_meta.get("session_id"),
        first_thread_id,
        source_path.stem.removesuffix(".jsonl"),
    ) or source_path.stem
    workspace = _string(session_meta.get("cwd"), session_meta.get("working_directory"))
    roots = (nodes[0].node_id,) if nodes else ()
    title = _string(session_meta.get("title"), session_meta.get("name"))
    usage_summary = (
        UsageSummary(
            input_tokens=usage_in,
            output_tokens=usage_out,
            cache_read_tokens=usage_cache,
            reasoning_tokens=usage_reasoning,
        )
        if (usage_in or usage_out or usage_cache or usage_reasoning)
        else None
    )
    metadata = {
        "parent_session_id": _string(
            session_meta.get("parent_thread_id"), session_meta.get("parent_session_id")
        ),
        "model": _string(session_meta.get("model"), session_meta.get("model_provider")),
        "model_provider": _string(session_meta.get("model_provider")),
        "cli_version": _string(session_meta.get("cli_version")),
        "project_id": _string(session_meta.get("project_id"), session_meta.get("projectId")),
        "project_name": _string(session_meta.get("project_name"), session_meta.get("projectName")),
        "section_id": _string(session_meta.get("section_id"), session_meta.get("sectionId")),
        "section_name": _string(session_meta.get("section_name"), session_meta.get("sectionName")),
        "is_archived": archived or bool(session_meta.get("archived", False)),
        "interruption_count": interruption_count,
        "record_count": record_count,
        "raw_records_omitted_for_size": not keep_raw,
        "unmapped_record_types": unmapped_types,
        "source_file": source_path.name,
    }
    return ConversationGraph(
        source_format="codex_rollout",
        source_id=source_id,
        title=title,
        workspace=workspace,
        nodes=tuple(nodes),
        root_ids=roots,
        active_node_id=nodes[-1].node_id if nodes else None,
        metadata=metadata,
        raw_source={"session_meta": session_meta, "records": records},
        usage=usage_summary,
        links=tuple(all_links),
        app_mode="cli",
    )


def _resolve_codex_rollout_path(raw_path: str | None, root: Path, thread_id: str) -> Path | None:
    """Resolve a Codex rollout path even when compressed to `.jsonl.zst` or archived."""
    candidates: list[Path] = []
    if raw_path:
        p = Path(raw_path)
        candidates.append(p)
        if p.suffix == ".jsonl":
            candidates.append(p.with_suffix(".jsonl.zst"))
        # Relative fallback inside given root (supports isolated/copied CODEX_HOME)
        try:
            idx = p.parts.index("sessions")
            rel = Path(*p.parts[idx:])
            candidates.append(root / rel)
            if rel.suffix == ".jsonl":
                candidates.append((root / rel).with_suffix(".jsonl.zst"))
        except ValueError:
            pass
    for c in candidates:
        if c.is_file():
            return c
    # Filename match fallback inside root/sessions and root/archived_sessions
    for sub in ("sessions", "archived_sessions"):
        sd = root / sub
        if sd.is_dir():
            for match in sd.rglob(f"*{thread_id}*.jsonl*"):
                if match.is_file():
                    return match
    return None


def _parse_thread_from_history_sqlite(
    dbh: Path,
    thread_id: str,
    meta_row: dict[str, Any],
) -> ConversationGraph | None:
    """Fallback reader using `thread_history_1.sqlite` (`thread_items`) if rollout file is absent."""
    if not dbh.is_file():
        return None
    try:
        conn = sqlite3.connect(sqlite_readonly_uri(dbh), uri=True)
        rows = conn.execute(
            "SELECT item_id, item_type, item_json, created_at_ms FROM thread_items WHERE thread_id = ? ORDER BY rollout_ordinal ASC",
            (thread_id,),
        ).fetchall()
        conn.close()
    except sqlite3.Error:
        return None
    if not rows:
        return None

    nodes: list[MessageNode] = []
    prev_id: str | None = None
    for idx, (item_id, item_type, item_json, created_ms) in enumerate(rows):
        try:
            obj = json.loads(item_json) if isinstance(item_json, str) else {}
        except json.JSONDecodeError:
            continue
        itype = str(item_type or obj.get("type") or "")
        if itype == "userMessage":
            role, ev = "user", "message"
            text = content_text(obj.get("content", ""))
        elif itype in {"agentMessage", "assistantMessage"}:
            role, ev = "assistant", "message"
            text = content_text(obj.get("content", obj.get("text", "")))
        elif itype in {"reasoning", "thinking"}:
            role, ev = "thinking", "thinking"
            value = obj.get("summary") or obj.get("content") or obj.get("text", "")
            text = content_text(value)
        elif itype in {"commandExecution", "mcpToolCall", "dynamicToolCall", "webSearch", "web_search_call"}:
            role, ev = "tool_call", "tool_use"
            text = content_text(obj.get("command", obj.get("name", obj.get("query", obj.get("text", itype)))))
        elif itype in {"fileChange", "file_change"}:
            role, ev = "tool_result", "tool_result"
            text = content_text(obj.get("output", obj.get("content", obj.get("text", ""))))
        elif itype == "subAgentActivity":
            role, ev = "system", "subagent_activity"
            text = f"subagent:{obj.get('kind', '')} {obj.get('agentThreadId', '')}".strip()
        else:
            continue
        nid = str(item_id or f"th-{idx}")
        if nodes:
            p = nodes[-1]
            nodes[-1] = MessageNode(
                p.node_id, p.parent_id, (nid,), p.role, p.text, p.timestamp, p.content, p.raw_record,
                event_type=p.event_type, links=p.links,
            )
        nodes.append(
            MessageNode(
                node_id=nid,
                parent_id=prev_id,
                child_ids=(),
                role=role,
                text=text,
                timestamp=created_ms,
                content=obj,
                raw_record=obj,
                event_type=ev,
                links=extract_links(text),
            )
        )
        prev_id = nid
    return ConversationGraph(
        source_format="codex_thread_history_sqlite",
        source_id=thread_id,
        title=_string(meta_row.get("title"), meta_row.get("name")),
        workspace=_string(meta_row.get("cwd")),
        nodes=tuple(nodes),
        root_ids=(nodes[0].node_id,) if nodes else (),
        active_node_id=nodes[-1].node_id if nodes else None,
        metadata={"source_file": dbh.name},
        raw_source={"thread_meta": meta_row},
        app_mode="cli",
    )


def parse_codex_home(
    codex_home: str | Path,
    *,
    section_filter: str | None = None,
    project_filter: str | None = None,
    limit: int | None = None,
    include_subagents: bool = False,
    on_progress: Callable[[str, int, int, str], None] | None = None,
) -> list[ConversationGraph]:
    """Read Codex sessions with full `state_5.sqlite` Projects, Project Roots, Sections & Spawn Edges.

    Supports filtering BEFORE reading large rollout files (`section_filter`, `project_filter`, `limit`)
    so querying a single section like `Destruction Era` or one project is instantaneous!
    """
    root = Path(codex_home).expanduser()
    titles_by_id: dict[str, str] = {}
    meta_by_id: dict[str, dict[str, Any]] = {}
    projects_by_id: dict[str, dict[str, Any]] = {}
    project_roots: list[tuple[str, str, str]] = []  # (path, project_id, project_name)
    sections_by_id: dict[str, dict[str, Any]] = {}
    parent_by_child: dict[str, str] = {}

    idx_file = root / "session_index.jsonl"
    if idx_file.is_file():
        for line in idx_file.read_text(encoding="utf-8", errors="replace").splitlines():
            if not line.strip():
                continue
            try:
                row = json.loads(line)
                tid = _string(row.get("id"), row.get("thread_id"))
                title = _string(row.get("thread_name"), row.get("title"), row.get("name"))
                if tid and title:
                    titles_by_id[tid] = title
            except json.JSONDecodeError:
                continue

    db_path = root / "state_5.sqlite"
    if db_path.is_file():
        try:
            conn = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
            conn.row_factory = sqlite3.Row
            tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            if "projects" in tables:
                for row in conn.execute("SELECT id, name FROM projects"):
                    projects_by_id[str(row["id"])] = {"id": str(row["id"]), "name": row["name"]}
            if "project_roots" in tables:
                for row in conn.execute("SELECT project_id, path FROM project_roots"):
                    pid = str(row["project_id"])
                    if row["path"]:
                        pname = (projects_by_id.get(pid) or {}).get("name") or Path(row["path"]).name
                        project_roots.append((_normalize_codex_project_path(row["path"]), pid, str(pname)))
                # Match longest root prefix first
                project_roots.sort(key=lambda x: len(x[0]), reverse=True)
            if "thread_sections" in tables:
                for row in conn.execute("SELECT id, name FROM thread_sections"):
                    sections_by_id[str(row["id"])] = {"id": str(row["id"]), "name": row["name"]}
            if "thread_spawn_edges" in tables:
                for row in conn.execute("SELECT parent_thread_id, child_thread_id FROM thread_spawn_edges"):
                    parent_by_child[str(row["child_thread_id"])] = str(row["parent_thread_id"])
            if "threads" in tables:
                for row in conn.execute("SELECT * FROM threads"):
                    d = dict(row)
                    tid = _string(d.get("id"), d.get("thread_id"))
                    if tid:
                        meta_by_id[tid] = d
                        if isinstance(d.get("title"), str) and d["title"]:
                            titles_by_id.setdefault(tid, d["title"])
            conn.close()
        except sqlite3.Error:
            pass

    def resolve_project(db_row: dict[str, Any], cwd: str | None) -> tuple[str | None, str | None]:
        pid = _string(db_row.get("project_id"))
        if pid and pid in projects_by_id:
            return pid, projects_by_id[pid].get("name")
        if cwd:
            norm = _normalize_codex_project_path(cwd)
            for root_p, r_pid, r_name in project_roots:
                if norm == root_p or norm.startswith(root_p.rstrip("/") + "/"):
                    return r_pid, r_name
        return pid, None

    def enrich_graph(graph: ConversationGraph, db_row: dict[str, Any]) -> ConversationGraph:
        tid = graph.source_id
        title = graph.title or titles_by_id.get(tid) or _string(db_row.get("title"), db_row.get("name"))
        workspace = graph.workspace or _string(db_row.get("cwd"), db_row.get("workspace"))
        meta = dict(graph.metadata)
        pid, pname = resolve_project(db_row, workspace)
        if pid and not meta.get("project_id"):
            meta["project_id"] = pid
        if pname and not meta.get("project_name"):
            meta["project_name"] = pname
        sec_id = _string(db_row.get("thread_section_id"))
        if sec_id:
            meta["section_id"] = sec_id
            sec = sections_by_id.get(sec_id)
            if sec and sec.get("name"):
                meta["section_name"] = sec["name"]
        parent_id = (
            meta.get("parent_session_id")
            or _string(db_row.get("attached_thread_parent_id"), db_row.get("parent_thread_id"))
            or parent_by_child.get(tid)
        )
        if parent_id:
            meta["parent_session_id"] = parent_id
            # Compute nesting depth along parent_by_child chain
            depth = 1
            cur_p = parent_id
            seen_chain = {tid, cur_p}
            while cur_p in parent_by_child and parent_by_child[cur_p] not in seen_chain:
                cur_p = parent_by_child[cur_p]
                seen_chain.add(cur_p)
                depth += 1
            meta.setdefault("nesting_depth", depth)
            meta.setdefault("root_session_id", cur_p)
        else:
            meta.setdefault("nesting_depth", 0)
        if db_row.get("model") and not meta.get("model"):
            meta["model"] = db_row["model"]
        if db_row.get("archived"):
            meta["is_archived"] = True
        return ConversationGraph(
            source_format=graph.source_format,
            source_id=graph.source_id,
            title=title,
            workspace=workspace,
            nodes=graph.nodes,
            root_ids=graph.root_ids,
            active_node_id=graph.active_node_id,
            metadata=meta,
            raw_source=graph.raw_source,
            assets=graph.assets,
            usage=graph.usage,
            links=graph.links,
            app_mode=graph.app_mode,
        )

    graphs: list[ConversationGraph] = []
    seen_ids: set[str] = set()

    # Fast path when filtering via state_5.sqlite metadata (avoids scanning thousands of unrelated rollouts!)
    if meta_by_id and (section_filter or project_filter):
        sec_needle = section_filter.casefold() if section_filter else None
        proj_needle = project_filter.casefold() if project_filter else None
        dbh = root / "thread_history_1.sqlite"
        matched_items: list[tuple[str, dict[str, Any]]] = []
        for tid, db_row in meta_by_id.items():
            if is_synthetic_mesh_id(tid):
                continue
            if is_ephemeral_scratch_path(_string(db_row.get("cwd"))):
                continue
            if not include_subagents and (
                _string(db_row.get("agent_role"))
                or _string(db_row.get("attached_thread_parent_id"))
                or (tid in parent_by_child and not section_filter and not _string(db_row.get("thread_section_id")))
            ):
                continue
            sec_id = _string(db_row.get("thread_section_id"))
            sec_name = (sections_by_id.get(sec_id or "") or {}).get("name") or ""
            pid, pname = resolve_project(db_row, _string(db_row.get("cwd")))
            if sec_needle and sec_needle not in sec_name.casefold() and sec_needle not in (sec_id or "").casefold():
                continue
            if proj_needle and proj_needle not in (pname or "").casefold() and proj_needle not in (pid or "").casefold():
                continue
            matched_items.append((tid, db_row))
            if limit and len(matched_items) >= limit:
                break

        def _load_one_meta(item: tuple[str, dict[str, Any]]) -> ConversationGraph | None:
            tid, db_row = item
            rp = _resolve_codex_rollout_path(_string(db_row.get("rollout_path")), root, tid)
            graph: ConversationGraph | None = None
            if rp is not None:
                try:
                    graph = parse_rollout(rp, archived=bool(db_row.get("archived")))
                except (OSError, ValueError):
                    graph = None
            if graph is None:
                graph = _parse_thread_from_history_sqlite(dbh, tid, db_row)
            return enrich_graph(graph, db_row) if graph is not None else None

        total_m = len(matched_items)
        if total_m >= 4:
            workers = min(8, os.cpu_count() or 4, total_m)
            out_map: dict[int, ConversationGraph] = {}
            done = 0
            with ThreadPoolExecutor(max_workers=workers) as pool:
                futs = {pool.submit(_load_one_meta, item): idx for idx, item in enumerate(matched_items)}
                for fut in as_completed(futs):
                    idx = futs[fut]
                    g = fut.result()
                    if g is not None:
                        out_map[idx] = g
                    done += 1
                    if on_progress is not None:
                        lbl = (g.title if g else matched_items[idx][0]) or ""
                        on_progress("parse", done, total_m, str(lbl))
            graphs = [out_map[i] for i in sorted(out_map)]
        else:
            for idx, item in enumerate(matched_items, 1):
                g = _load_one_meta(item)
                if g is not None:
                    graphs.append(g)
                if on_progress is not None:
                    on_progress("parse", idx, max(total_m, 1), str((g.title if g else item[0]) or ""))
        return graphs

    def _rollout_is_subagent_or_scratch(fp: Path) -> bool:
        try:
            for idx, ln in _iter_rollout_lines(fp):
                if idx > 3:
                    break
                s = ln.strip()
                if not s:
                    continue
                obj = json.loads(s)
                if isinstance(obj, dict) and obj.get("type") == "session_meta":
                    p = obj.get("payload") or {}
                    if isinstance(p, dict):
                        if is_ephemeral_scratch_path(_string(p.get("cwd"))):
                            return True
                        if not include_subagents and _string(p.get("agent_role")):
                            return True
                    return False
        except (OSError, ValueError, json.JSONDecodeError):
            return False
        return False

    # General scan across sessions/ and archived_sessions/ (parallelized for large rollout sets)
    candidates: list[tuple[Path, bool]] = []
    for subdir, is_arch in (("sessions", False), ("archived_sessions", True)):
        base = root / subdir
        if not base.is_dir():
            continue
        files = sorted(
            [
                p
                for p in base.rglob("*")
                if p.is_file()
                and (p.name.endswith(".jsonl") or p.name.endswith(".jsonl.zst"))
                and not is_synthetic_mesh_id(p.stem)
            ],
            key=lambda p: p.stat().st_mtime,
            reverse=True,
        )
        for fp in files:
            if _rollout_is_subagent_or_scratch(fp):
                continue
            candidates.append((fp, is_arch))
    if limit:
        candidates = candidates[:limit]

    total_c = len(candidates)

    def _load_one_file(item: tuple[Path, bool]) -> ConversationGraph | None:
        fp, is_arch = item
        try:
            g = parse_rollout(fp, archived=is_arch)
        except (OSError, ValueError):
            return None
        if is_synthetic_mesh_id(g.source_id) or is_ephemeral_scratch_path(g.workspace):
            return None
        db_row = meta_by_id.get(g.source_id, {})
        if not include_subagents and (
            _string(db_row.get("agent_role"))
            or _string(db_row.get("attached_thread_parent_id"))
            or (g.source_id in parent_by_child and not _string(db_row.get("thread_section_id")))
        ):
            return None
        return enrich_graph(g, db_row)

    if total_c >= 4:
        workers = min(8, os.cpu_count() or 4, total_c)
        out_map2: dict[int, ConversationGraph] = {}
        done = 0
        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = {pool.submit(_load_one_file, item): idx for idx, item in enumerate(candidates)}
            for fut in as_completed(futs):
                idx = futs[fut]
                g = fut.result()
                if g is not None:
                    out_map2[idx] = g
                done += 1
                if on_progress is not None:
                    on_progress("parse", done, total_c, str((g.title if g else candidates[idx][0].name) or ""))
        for i in sorted(out_map2):
            g = out_map2[i]
            if g.source_id not in seen_ids:
                seen_ids.add(g.source_id)
                graphs.append(g)
    else:
        for idx, item in enumerate(candidates, 1):
            g = _load_one_file(item)
            if g is not None and g.source_id not in seen_ids:
                seen_ids.add(g.source_id)
                graphs.append(g)
            if on_progress is not None:
                on_progress("parse", idx, max(total_c, 1), str((g.title if g else item[0].name) or ""))
    return graphs


def parse_codex_app_snapshot(path: str | Path) -> list[ConversationGraph]:
    """Read a Codex App local Projects + sidebar Sections snapshot JSON (source-qualified membership)."""
    source_path = Path(path).expanduser()
    data = json.loads(source_path.read_text(encoding="utf-8-sig"))
    projects_by_id: dict[str, dict[str, Any]] = {}
    for proj in data.get("projects", []):
        if isinstance(proj, dict):
            pid = _string(proj.get("id"), proj.get("project_id"))
            if pid:
                projects_by_id[pid] = proj

    section_by_thread: dict[str, dict[str, Any]] = {}
    for sec in data.get("sections", data.get("sidebar_sections", [])):
        if not isinstance(sec, dict):
            continue
        sid = _string(sec.get("id"), sec.get("section_id"))
        sname = _string(sec.get("name"), sec.get("title"))
        for item_key in sec.get("item_keys", sec.get("thread_ids", [])):
            if isinstance(item_key, str):
                bare = item_key.split(":")[-1]
                section_by_thread[item_key] = {"section_id": sid, "section_name": sname, "source_item_key": item_key}
                section_by_thread[bare] = {"section_id": sid, "section_name": sname, "source_item_key": item_key}

    graphs: list[ConversationGraph] = []
    for idx, thread in enumerate(data.get("threads", data.get("sessions", []))):
        if not isinstance(thread, dict):
            continue
        tid = _string(thread.get("id"), thread.get("thread_id")) or f"codex-app-{idx}"
        pid = _string(thread.get("project_id"), thread.get("projectId"))
        proj = projects_by_id.get(pid or "", {})
        sec = section_by_thread.get(tid, {})
        workspace = _string(thread.get("cwd"), proj.get("workspace"), proj.get("path"))
        nodes: list[MessageNode] = []
        prev_id: str | None = None
        for m_idx, msg in enumerate(thread.get("messages", [])):
            if not isinstance(msg, dict):
                continue
            nid = _string(msg.get("id")) or f"{tid}-m{m_idx}"
            role = _string(msg.get("role")) or "user"
            content = msg.get("content", "")
            text = content_text(content)
            if nodes:
                prev = nodes[-1]
                nodes[-1] = MessageNode(
                    prev.node_id, prev.parent_id, (nid,), prev.role, prev.text, prev.timestamp, prev.content, prev.raw_record,
                    event_type=prev.event_type, links=prev.links,
                )
            nodes.append(
                MessageNode(
                    node_id=nid,
                    parent_id=prev_id,
                    child_ids=(),
                    role=role,
                    text=text,
                    timestamp=msg.get("timestamp"),
                    content=content,
                    raw_record=msg,
                    links=extract_links(text),
                )
            )
            prev_id = nid

        graphs.append(
            ConversationGraph(
                source_format="codex_app_snapshot",
                source_id=tid,
                title=_string(thread.get("title"), thread.get("name")),
                workspace=workspace,
                nodes=tuple(nodes),
                root_ids=(nodes[0].node_id,) if nodes else (),
                active_node_id=nodes[-1].node_id if nodes else None,
                metadata={
                    "project_id": pid,
                    "project_name": _string(thread.get("project_name"), proj.get("name"), proj.get("title")),
                    "section_id": _string(thread.get("section_id"), sec.get("section_id")),
                    "section_name": _string(thread.get("section_name"), sec.get("section_name")),
                    "section_item_key": sec.get("source_item_key"),
                    "parent_session_id": _string(thread.get("parent_thread_id"), thread.get("parent_session_id")),
                    "source_file": source_path.name,
                },
                raw_source=thread,
                app_mode="desktop-app",
            )
        )
    return graphs


def build_codex_rollouts(
    graph: ConversationGraph,
    *,
    cwd: str | Path,
    model_provider: str = "openai",
    cli_version: str = CODEX_TARGET_CLI_VERSION,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Project a canonical ConversationGraph into real `codex 0.154+`-verified rollout JSONL.

    Guarantees:
    - Valid `session_meta` Rust enum values (`source: "cli"`, `originator: "codex_cli_rs"`, `cli_version`, `timestamp`)
    - JSON-stringified `function_call.arguments`
    - Strict `call_id` pairing (drops unpaired tool calls/outputs so Responses API never rejects with Invalid Params)
    - Standard `sessions/YYYY/MM/DD/rollout-YYYY-MM-DDTHH-MM-SS-<uuid>.jsonl` naming
    """
    sessions: list[dict[str, Any]] = []
    losses: list[dict[str, Any]] = []
    raw_paths = graph.branch_paths()
    if not raw_paths:
        losses.append({"feature": "empty_conversation", "disposition": "skipped_zero_node_conversation"})
        return sessions, losses

    resolved_cwd = str(Path(graph.workspace or cwd).expanduser().resolve())
    now_dt = datetime.now(UTC)
    now_iso = now_dt.isoformat(timespec="milliseconds").replace("+00:00", "Z")
    date_sub = now_dt.strftime("%Y/%m/%d")
    ts_slug = now_dt.strftime("%Y-%m-%dT%H-%M-%S")

    for branch_index, path in enumerate(raw_paths, 1):
        thread_id = str(uuid.uuid4())
        title = graph.title or f"Imported {graph.source_format} {graph.source_id}"
        if len(raw_paths) > 1:
            title = f"{title} [branch {branch_index}]"

        # Pair each result with one preceding call. A set intersection alone
        # would also admit duplicate outputs and results preceding their calls.
        tool_events: dict[int, list[tuple[dict[str, Any], bool, str]]] = {}
        pending = set()
        paired = set()
        for index, node in enumerate(path):
            result = node.role in {"tool_result", "tool"} or (
                node.role == "user"
                and isinstance(node.content, list)
                and any(isinstance(b, dict) and b.get("type") == "tool_result" for b in node.content)
            )
            if isinstance(node.content, list) and (result or node.role == "assistant"):
                kind = "tool_result" if result else "tool_use"
                blocks = [b for b in node.content if isinstance(b, dict) and b.get("type") == kind]
                if result and not blocks and node.role in {"tool_result", "tool"}:
                    blocks = [{}]
            elif result or node.role == "tool_call":
                blocks = [node.content if isinstance(node.content, dict) else {}]
            else:
                continue
            for block in blocks:
                cid = str(block.get("call_id") or block.get("tool_use_id" if result else "id") or node.parent_tool_use_id or "")
                if cid and not result:
                    pending.add(cid)
                elif result and cid in pending:
                    paired.add(cid)
                tool_events.setdefault(index, []).append((block, result, cid))

        meta_payload: dict[str, Any] = {
            "id": thread_id,
            "session_id": thread_id,
            "title": title,
            "timestamp": now_iso,
            "cwd": resolved_cwd,
            "runtime_workspace_roots": [resolved_cwd],
            "originator": "codex_cli_rs",
            "cli_version": cli_version,
            "source": "cli",
            "thread_source": "user",
            "model_provider": model_provider,
        }
        for key in ("project_id", "project_name", "parent_session_id", "creator_account_id"):
            value = graph.metadata.get(key)
            if value:
                meta_payload[key] = value
        sec_name_val = _readable_section_name(graph.metadata.get("section_name") or graph.metadata.get("group_title"))
        sec_id_val = str(graph.metadata.get("section_id") or graph.metadata.get("group_id") or "").strip()
        if sec_name_val:
            meta_payload["section_name"] = sec_name_val
            if sec_id_val:
                meta_payload["section_id"] = sec_id_val
        records: list[dict[str, Any]] = [
            {
                "timestamp": now_iso,
                "ordinal": 0,
                "type": "session_meta",
                "payload": meta_payload,
            }
        ]
        source_node_ids: list[str] = []
        dropped_unpaired_tools = 0
        active_turn_id: str | None = None
        active_turn_started_sec: int = int(now_dt.timestamp())
        active_turn_started_ms: int = int(now_dt.timestamp() * 1000)
        last_agent_message: str | None = None
        last_ts = now_iso
        model_name = str(graph.metadata.get("model") or "gpt-5.4")

        def _append_rec(rec: dict[str, Any]) -> None:
            rec["ordinal"] = len(records)
            records.append(rec)

        def _parse_epoch_ms(ts_str: str) -> int:
            try:
                return int(datetime.fromisoformat(ts_str.replace("Z", "+00:00")).timestamp() * 1000)
            except ValueError:
                return int(now_dt.timestamp() * 1000)

        def _open_turn(ts_str: str) -> str:
            nonlocal active_turn_id, last_agent_message, active_turn_started_sec, active_turn_started_ms
            tid_turn = str(uuid.uuid4())
            active_turn_id = tid_turn
            last_agent_message = None
            active_turn_started_ms = _parse_epoch_ms(ts_str)
            active_turn_started_sec = active_turn_started_ms // 1000
            _append_rec(
                {
                    "timestamp": ts_str,
                    "type": "event_msg",
                    "payload": {
                        "type": "task_started",
                        "turn_attribution": {
                            "turn_id": tid_turn,
                            "turn_trigger": "user",
                            "parent_turn_id": None,
                            "initiating_agent_path": None,
                            "root_turn_id": tid_turn,
                        },
                        "turn_id": tid_turn,
                        "root_turn_id": tid_turn,
                        "started_at": active_turn_started_sec,
                        "collaboration_mode_kind": "default",
                    },
                }
            )
            _append_rec(
                {
                    "timestamp": ts_str,
                    "type": "turn_context",
                    "payload": {
                        "turn_id": tid_turn,
                        "root_turn_id": tid_turn,
                        "cwd": resolved_cwd,
                        "approval_policy": "on-request",
                        "sandbox_policy": {"type": "danger-full-access"},
                        "model": model_name,
                        "collaboration_mode": {
                            "mode": "default",
                            "settings": {
                                "model": model_name,
                                "reasoning_effort": "medium",
                                "developer_instructions": None,
                            },
                        },
                    },
                }
            )
            return tid_turn

        def _close_turn(ts_str: str) -> None:
            nonlocal active_turn_id, last_agent_message
            if active_turn_id is None:
                return
            end_ms = max(active_turn_started_ms, _parse_epoch_ms(ts_str))
            _append_rec(
                {
                    "timestamp": ts_str,
                    "type": "event_msg",
                    "payload": {
                        "type": "task_complete",
                        "turn_id": active_turn_id,
                        "root_turn_id": active_turn_id,
                        "last_agent_message": last_agent_message,
                        "started_at": active_turn_started_sec,
                        "completed_at": end_ms // 1000,
                        "duration_ms": max(0, end_ms - active_turn_started_ms),
                    },
                }
            )
            active_turn_id = None
            last_agent_message = None

        emitted_calls = set()

        def emit_tool(block: dict[str, Any], result: bool, cid: str) -> None:
            nonlocal dropped_unpaired_tools
            if cid not in paired or result != (cid in emitted_calls):
                dropped_unpaired_tools += 1
                return
            if active_turn_id is None:
                _open_turn(ts)
            if result:
                paired.remove(cid)
                value = block.get("output", block.get("content", node.text))
                payload = {
                    "type": "function_call_output",
                    "call_id": cid,
                    "output": value if isinstance(value, str) else json.dumps(value, ensure_ascii=False),
                }
                for key in ("exit_code", "exitCode", "is_error", "isError", "status"):
                    if key in block:
                        payload[key] = block[key]
            else:
                emitted_calls.add(cid)
                args = block.get("arguments", block.get("input", {}))
                if isinstance(args, dict):
                    args = {**{k: block[k] for k in ("command", "cmd", "cwd") if k in block}, **args}
                payload = {
                    "type": "function_call",
                    "call_id": cid,
                    "name": block.get("name") or "tool",
                    "arguments": args if isinstance(args, str) else json.dumps(args, ensure_ascii=False),
                }
            _append_rec({"timestamp": ts, "type": "response_item", "payload": payload})
            if not source_node_ids or source_node_ids[-1] != node.node_id:
                source_node_ids.append(node.node_id)

        final_indices = set()
        need_final = True
        for index in reversed(range(len(path))):
            node = path[index]
            if node.role == "user" and node.text.strip():
                need_final = True
            elif need_final and node.role == "assistant" and node.text.strip():
                final_indices.add(index)
                need_final = False

        for index, node in enumerate(path):
            ts = node.timestamp if isinstance(node.timestamp, str) and node.timestamp else now_iso
            last_ts = ts
            ts_ms = _parse_epoch_ms(ts)
            is_user_tool_list = (
                node.role == "user"
                and isinstance(node.content, list)
                and any(isinstance(b, dict) and b.get("type") == "tool_result" for b in node.content)
            )
            if is_user_tool_list:
                for event in tool_events.get(index, []):
                    emit_tool(*event)
                user_text = "\n\n".join(
                    str(b.get("text") or "").strip()
                    for b in node.content
                    if isinstance(b, dict) and b.get("type") in {"text", "input_text"} and str(b.get("text") or "").strip()
                )
            else:
                user_text = node.text if node.role == "user" else ""

            if node.role == "user" and user_text.strip():
                _close_turn(ts)
                turn_id = _open_turn(ts)
                u_item_id = str(uuid.uuid4())
                _append_rec(
                    {
                        "timestamp": ts,
                        "type": "response_item",
                        "payload": {
                            "type": "message",
                            "role": "user",
                            "content": [{"type": "input_text", "text": user_text}],
                        },
                    }
                )
                _append_rec(
                    {
                        "timestamp": ts,
                        "type": "event_msg",
                        "payload": {
                            "type": "user_message",
                            "message": user_text,
                            "images": [],
                            "local_images": [],
                            "text_elements": [],
                        },
                    }
                )
                _append_rec(
                    {
                        "timestamp": ts,
                        "type": "event_msg",
                        "payload": {
                            "type": "item_completed",
                            "thread_id": thread_id,
                            "turn_id": turn_id,
                            "item": {
                                "type": "UserMessage",
                                "id": u_item_id,
                                "content": [{"type": "text", "text": user_text, "text_elements": []}],
                            },
                            "started_at_ms": ts_ms,
                            "completed_at_ms": ts_ms,
                        },
                    }
                )
                if not source_node_ids or source_node_ids[-1] != node.node_id:
                    source_node_ids.append(node.node_id)
            elif node.role == "thinking":
                if active_turn_id is None:
                    _open_turn(ts)
                _append_rec({
                    "timestamp": ts,
                    "type": "response_item",
                    "payload": {
                        "type": "reasoning", "id": f"rs_{uuid.uuid4().hex}",
                        "summary": [{"type": "summary_text", "text": node.text}],
                        "content": [{"type": "reasoning_text", "text": node.text}],
                    },
                })
                source_node_ids.append(node.node_id)
            elif node.role == "assistant":
                if isinstance(node.content, list):
                    for b in node.content:
                        if isinstance(b, dict) and b.get("type") == "thinking":
                            th_txt = str(b.get("thinking") or b.get("text") or "").strip()
                            if th_txt:
                                if active_turn_id is None:
                                    _open_turn(ts)
                                _append_rec({
                                    "timestamp": ts,
                                    "type": "response_item",
                                    "payload": {
                                        "type": "reasoning",
                                        "id": f"rs_{uuid.uuid4().hex}",
                                        "summary": [{"type": "summary_text", "text": th_txt}],
                                        "content": [{"type": "reasoning_text", "text": th_txt}],
                                    },
                                })
                                if not source_node_ids or source_node_ids[-1] != node.node_id:
                                    source_node_ids.append(node.node_id)
                    asst_text = "\n\n".join(
                        str(b.get("text") or "").strip()
                        for b in node.content
                        if (isinstance(b, str) and b.strip())
                        or (isinstance(b, dict) and b.get("type") in {"text", "output_text"} and str(b.get("text") or "").strip())
                    )
                else:
                    asst_text = node.text
                if asst_text.strip():
                    if active_turn_id is None:
                        _open_turn(ts)
                    assert active_turn_id is not None
                    phase = "final_answer" if index in final_indices else "commentary"
                    a_item_id = f"msg_{uuid.uuid4().hex[:24]}"
                    _append_rec(
                        {
                            "timestamp": ts,
                            "type": "event_msg",
                            "payload": {
                                "type": "agent_message",
                                "message": asst_text,
                                "phase": phase,
                            },
                        }
                    )
                    _append_rec(
                        {
                            "timestamp": ts,
                            "type": "event_msg",
                            "payload": {
                                "type": "item_completed",
                                "thread_id": thread_id,
                                "turn_id": active_turn_id,
                                "item": {
                                    "type": "AgentMessage",
                                    "id": a_item_id,
                                    "content": [{"type": "Text", "text": asst_text}],
                                    "phase": phase,
                                },
                                "started_at_ms": ts_ms,
                                "completed_at_ms": ts_ms,
                            },
                        }
                    )
                    _append_rec(
                        {
                            "timestamp": ts,
                            "type": "response_item",
                            "payload": {
                                "type": "message",
                                "status": "completed",
                                "id": a_item_id,
                                "role": "assistant",
                                "content": [{"type": "output_text", "text": asst_text, "annotations": [], "logprobs": []}],
                                "phase": phase,
                            },
                        }
                    )
                    last_agent_message = asst_text
                    if not source_node_ids or source_node_ids[-1] != node.node_id:
                        source_node_ids.append(node.node_id)
            if not is_user_tool_list:
                for event in tool_events.get(index, []):
                    emit_tool(*event)

        _close_turn(last_ts)

        if dropped_unpaired_tools:
            losses.append(
                {
                    "feature": "unpaired_tool_events_omitted_for_api_validity",
                    "disposition": f"omitted {dropped_unpaired_tools} unpaired tool_call/tool_result to prevent Responses API Invalid Params; retained in portable.json",
                }
            )

        sessions.append(
            {
                "session_id": thread_id,
                "branch_index": branch_index,
                "title": title,
                "cwd": resolved_cwd,
                "rollout_rel_subpath": f"{date_sub}/rollout-{ts_slug}-{thread_id}.jsonl",
                "session_index_entry": {"id": thread_id, "thread_name": title, "updated_at": now_iso},
                "source_node_ids": source_node_ids,
                "records": records,
            }
        )

    if len(raw_paths) > 1:
        losses.append(
            {
                "feature": "branch_topology",
                "disposition": "one_codex_rollout_per_leaf_path; exact graph retained in portable.json",
            }
        )
    if graph.assets:
        losses.append(
            {
                "feature": "binary_attachments",
                "disposition": "archived_in_bundle_assets_with_sha256; codex rollout carries text/references only",
            }
        )
    return sessions, losses


def _reasoning_strings(value: Any) -> list[str]:
    parts = value if isinstance(value, list) else [value]
    return [content_text(part) for part in parts if part]


def _tool_history_item(call: dict[str, Any], result: dict[str, Any], cwd: str) -> dict[str, Any]:
    name = str(call.get("name") or "tool")
    args = call.get("arguments", call.get("input", {}))
    if isinstance(args, str):
        try:
            args = json.loads(args)
        except json.JSONDecodeError:
            args = {"input": args}
    if not isinstance(args, dict):
        args = {"input": args}
    output = result.get("output", "")
    details = output if isinstance(output, dict) else {}
    if not isinstance(output, str):
        output = json.dumps(output, ensure_ascii=False)
    failed = any(
        obj.get("is_error") or obj.get("isError") or obj.get("status") in ("failed", "error")
        for obj in (result, details)
    )
    code = next(
        (obj[k] for obj in (result, details) for k in ("exit_code", "exitCode") if obj.get(k) is not None), None
    )
    if code is None and (match := re.search(r"(?:Process exited with code|Exit code:)\s*(-?\d+)", output)):
        code = match[1]
    exit_code = int(code) if code is not None else int(failed)
    status = "failed" if failed or exit_code else "completed"
    if (
        name.lower() in {"bash", "shell", "run_command", "exec_command", "command_execution"}
        or {"command", "cmd"} & args.keys()
    ):
        cmd = args.get("command") or args.get("cmd") or args.get("input") or name
        return {
            "type": "commandExecution",
            "id": f"exec-{uuid.uuid4()}",
            "pluginId": None,
            "scriptPath": None,
            "command": " ".join(map(str, cmd)) if isinstance(cmd, list) else str(cmd),
            "cwd": args.get("cwd") or args.get("workdir") or cwd,
            "processId": None,
            "source": "unifiedExecStartup",
            "status": status,
            "commandActions": [],
            "aggregatedOutput": output,
            "exitCode": exit_code,
            "durationMs": 0,
        }
    match = re.fullmatch(r"mcp__(.+?)__(.+)|mcp_([^_]+)_(.+)", name)
    server, tool = (match[1] or match[3], match[2] or match[4]) if match else ("nexus", name)
    return {
        "type": "mcpToolCall",
        "id": f"mcp-{uuid.uuid4()}",
        "server": server,
        "tool": tool,
        "status": status,
        "arguments": args,
        "appContext": None,
        "pluginId": None,
        "readOnlyHint": None,
        "result": {"content": [{"type": "text", "text": output}]},
        "error": {"message": output} if status == "failed" else None,
        "durationMs": 0,
    }


def _normalize_codex_project_path(raw_path: str) -> str:
    if not raw_path or not raw_path.strip():
        return ""
    path = os.path.abspath(os.path.expanduser(raw_path))
    if os.path.exists(path):
        path = os.path.realpath(path)
    # The same NexusHub mount can appear under Documents or /Volumes, even offline.
    alias = Path.home() / "Documents" / "NexusHub"
    mount = Path("/Volumes/NexusHub")
    if Path(path).is_relative_to(alias):
        path = str(mount / Path(path).relative_to(alias))
    return os.path.realpath(path) if os.path.exists(path) else path


def _deterministic_uuid_v7(seed: str, now_ms: int) -> str:
    bits = int.from_bytes(hashlib.sha256(seed.encode()).digest()[:10], "big")
    value = (now_ms << 80) | (7 << 76) | (((bits >> 64) & 0xFFF) << 64) | (2 << 62) | (bits & ((1 << 62) - 1))
    return str(uuid.UUID(int=value))


def _insert_codex_row(
    conn: sqlite3.Connection, table: str, columns: set[str], values: dict[str, Any], conflict: str = ""
) -> None:
    fields = [key for key in values if key in columns]
    conn.execute(
        f"INSERT INTO {table} ({','.join(fields)}) VALUES ({','.join('?' * len(fields))}) {conflict}",
        [values[key] for key in fields],
    )


_UUID_SECTION_RE = re.compile(
    r"^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$",
    re.IGNORECASE,
)


def _readable_section_name(value: Any) -> str:
    name = str(value or "").strip()
    if not name or _UUID_SECTION_RE.match(name):
        return ""
    try:
        uuid.UUID(name)
    except ValueError:
        return name
    return ""


def _deterministic_codex_section_id(section_name: str) -> str:
    return str(uuid.uuid5(uuid.NAMESPACE_URL, f"nexus-codex-section:{section_name.strip().lower()}"))


class _CodexGlobalState:
    """Batch changes to the attached settings database inside the state_5 transaction."""

    def __init__(
        self,
        conn: sqlite3.Connection,
        home: Path,
        *,
        default_account_id: str | None = None,
    ):
        self.host = f"local:{home.resolve()}"
        self.default_account_id = (default_account_id or "").strip() or None
        self.active_account_id: str | None = None
        self.values: dict[tuple[str, str], Any] = {}
        self.original: dict[tuple[str, str], str] = {}
        self.roots: dict[str, str] = {}
        for scope, key, raw in conn.execute("""
            SELECT scope, key, value FROM desktop.settings
            WHERE (scope='global' AND key IN ('local-projects','project-order','thread-project-assignments',
                   'app-server-project-id-by-legacy-project-id-by-host',
                   'projectless-thread-ids','thread-project-membership-host-ids',
                   'active-account-id','activeAccountId','current-account-id'))
               OR (scope GLOB 'electron-owner-atoms:*' AND key IN
                   ('unified-sidebar-project-order-v1','sidebar-custom-sections-v3',
                    'active-account-id','activeAccountId','current-account-id'))
        """):
            value = json.loads(raw)
            if key in {"active-account-id", "activeAccountId", "current-account-id"}:
                if isinstance(value, str) and value.strip() and not self.active_account_id:
                    self.active_account_id = value.strip()
                continue
            self.values[scope, key] = value
            self.original[scope, key] = json.dumps(value, ensure_ascii=False)
        for key, project in self.values.get(("global", "local-projects"), {}).items():
            for root in project.get("rootPaths") or []:
                if path := _normalize_codex_project_path(root):
                    self.roots.setdefault(path, project.get("id") or key)

    def project(self, tid: str, pid: str, legacy: str, name: str, root: str, now_ms: int) -> None:
        self.roots[root] = legacy
        projects = self.values.setdefault(("global", "local-projects"), {})
        project = projects.setdefault(legacy, {"id": legacy, "name": name, "createdAt": now_ms})
        roots = project.setdefault("rootPaths", [])
        if not any(_normalize_codex_project_path(r) == root for r in roots):
            roots.append(root)
        project["updatedAt"] = now_ms
        hosts = self.values.setdefault(("global", "app-server-project-id-by-legacy-project-id-by-host"), {})
        hosts.setdefault(self.host, {})
        for host, mapping in hosts.items():
            if host.startswith("local:") and _normalize_codex_project_path(
                host[6:]
            ) == _normalize_codex_project_path(self.host[6:]):
                mapping[legacy] = pid
        order = self.values.setdefault(("global", "project-order"), [])
        if legacy not in order:
            order.append(legacy)
        assignments = self.values.setdefault(("global", "thread-project-assignments"), {})
        assignments[tid] = {"projectKind": "local", "projectId": legacy}
        projectless = self.values.get(("global", "projectless-thread-ids"))
        if isinstance(projectless, list) and tid in projectless:
            self.values[("global", "projectless-thread-ids")] = [x for x in projectless if x != tid]
        membership_hosts = self.values.setdefault(("global", "thread-project-membership-host-ids"), {})
        if isinstance(membership_hosts, dict):
            membership_hosts[tid] = "local"
        item = f"codex:project:{legacy}"
        for (_, key), value in self.values.items():
            if key == "unified-sidebar-project-order-v1" and item not in value:
                value.append(item)

    def _select_account_dict(
        self,
        accounts: dict[str, Any],
        sid: str,
        norm_name: str,
        creator_account_id: str | None = None,
        *,
        create_if_missing: bool = True,
    ) -> dict[str, Any] | None:
        acct_hint = (creator_account_id or "").strip()
        if acct_hint:
            existing_acct = accounts.get(acct_hint)
            if isinstance(existing_acct, dict):
                return existing_acct
            if not create_if_missing:
                return None
            accounts[acct_hint] = {}
            return accounts[acct_hint]

        active_hint = (self.active_account_id or self.default_account_id or "").strip()
        if active_hint and isinstance(accounts.get(active_hint), dict):
            return accounts[active_hint]

        # Prefer an account that already owns a matching section
        for acct in accounts.values():
            if not isinstance(acct, dict):
                continue
            for sec in acct.get("sections") or []:
                if not isinstance(sec, dict):
                    continue
                if (
                    (sec.get("hostSectionIds") or {}).get("local") == sid
                    or (sid and sec.get("id") == sid)
                    or (norm_name and str(sec.get("name") or "").strip().lower() == norm_name)
                ):
                    return acct

        # Otherwise prefer the single/first account that already owns custom sections
        for acct in accounts.values():
            if isinstance(acct, dict) and acct.get("sections"):
                return acct

        # Otherwise use the first existing account dict (never fanning out across all accounts)
        for acct in accounts.values():
            if isinstance(acct, dict):
                return acct

        if not create_if_missing:
            return None
        fallback_key = active_hint or "local"
        accounts[fallback_key] = {}
        return accounts[fallback_key]

    def resolve_local_section_id(
        self,
        sid: str,
        name: str,
        creator_account_id: str | None = None,
    ) -> str:
        clean_name = _readable_section_name(name)
        norm_name = clean_name.lower()
        if not norm_name and not sid:
            return ""
        for (_, key), accounts in self.values.items():
            if key != "sidebar-custom-sections-v3" or not isinstance(accounts, dict):
                continue
            account = self._select_account_dict(
                accounts,
                sid,
                norm_name,
                creator_account_id,
                create_if_missing=False,
            )
            if not isinstance(account, dict):
                continue
            for sec in account.get("sections") or []:
                if not isinstance(sec, dict):
                    continue
                if (
                    (sid and (sec.get("hostSectionIds") or {}).get("local") == sid)
                    or (sid and sec.get("id") == sid)
                    or (norm_name and str(sec.get("name") or "").strip().lower() == norm_name)
                ):
                    local_id = str((sec.get("hostSectionIds") or {}).get("local") or "").strip()
                    if local_id:
                        return local_id
        return ""

    def section(
        self,
        tid: str,
        sid: str,
        name: str,
        creator_account_id: str | None = None,
    ) -> None:
        clean_name = _readable_section_name(name)
        if not sid or not clean_name:
            return
        norm_name = clean_name.lower()
        for (_, key), accounts in self.values.items():
            if key != "sidebar-custom-sections-v3" or not isinstance(accounts, dict):
                continue
            account = self._select_account_dict(
                accounts,
                sid,
                norm_name,
                creator_account_id,
                create_if_missing=True,
            )
            if not isinstance(account, dict):
                continue
            sections = account.setdefault("sections", [])
            section = next(
                (
                    sec
                    for sec in sections
                    if isinstance(sec, dict)
                    and (
                        (sec.get("hostSectionIds") or {}).get("local") == sid
                        or sec.get("id") == sid
                        or str(sec.get("name") or "").strip().lower() == norm_name
                    )
                ),
                None,
            )
            if section is None:
                section = {"id": sid, "name": clean_name, "appearance": None, "hostSectionIds": {"local": sid}}
                sections.append(section)
            else:
                if not _readable_section_name(section.get("name")):
                    section["name"] = clean_name
                host_ids = dict(section.get("hostSectionIds") or {})
                if not str(host_ids.get("local") or "").strip():
                    host_ids["local"] = sid
                section["hostSectionIds"] = host_ids
            items = section.get("itemKeys") or []
            section["itemKeys"] = list(dict.fromkeys([*items, f"codex:thread:local:{tid}"]))
            order = account.setdefault("sectionOrder", [])
            order_key = f"custom:{section['id']}"
            if section["id"] in order:
                order = [order_key if x == section["id"] else x for x in order]
                account["sectionOrder"] = list(dict.fromkeys(order))
            elif order_key not in order:
                order.append(order_key)
            account.setdefault("threadHostIds", {})[tid] = "local"

    def flush(self, conn: sqlite3.Connection) -> bool:
        changed = False
        for (scope, key), value in self.values.items():
            raw = json.dumps(value, ensure_ascii=False)
            if self.original.get((scope, key)) == raw:
                continue
            if (scope, key) in self.original:
                conn.execute("UPDATE desktop.settings SET value=? WHERE scope=? AND key=?", (raw, scope, key))
            else:
                conn.execute("INSERT INTO desktop.settings(scope,key,value) VALUES(?,?,?)", (scope, key, raw))
            changed = True
        return changed


def merge_codex_state5_and_history_batch(
    codex_home: str | Path,
    rollout_paths: list[Path],
) -> dict[str, Any]:
    """Synchronize applied Codex 0.173+ rollouts into `state_5.sqlite` (`history_mode='paginated'`,
    `creator_user_id`/`creator_account_id`, `project_roots` match) AND `thread_history_1.sqlite`
    (`thread_turns`, `thread_items`, `thread_history_projection_state`)."""
    home = safe_expanduser(codex_home)
    assert_not_live_t3_userdata_path(home)
    rollout_paths = [safe_expanduser(rp) for rp in rollout_paths]
    for rp in rollout_paths:
        assert_not_live_t3_userdata_path(rp)
    state5 = home / "state_5.sqlite"
    hist1 = home / "thread_history_1.sqlite"
    desktop_db = home / ".codex-global-state.sqlite"
    assert_not_live_t3_userdata_path(state5)
    assert_not_live_t3_userdata_path(hist1)
    assert_not_live_t3_userdata_path(desktop_db)
    profile = read_codex_runtime_profile(home)
    now_ms = int(datetime.now(UTC).timestamp() * 1000)

    parsed_entries: list[dict[str, Any]] = []
    for rp in rollout_paths:
        if not rp.is_file():
            continue
        raw_lines = [ln for ln in rp.read_text(encoding="utf-8", errors="replace").splitlines() if ln.strip()]
        if not raw_lines:
            continue
        objs: list[dict[str, Any]] = []
        for ln in raw_lines:
            try:
                v = json.loads(ln)
                if isinstance(v, dict):
                    objs.append(v)
            except json.JSONDecodeError:
                continue
        if not objs:
            continue
        # Enrich session_meta with target account/provider profile when present and normalize ordinals
        if objs[0].get("type") == "session_meta" and isinstance(objs[0].get("payload"), dict):
            sm = objs[0]["payload"]
            if profile["creator_user_id"] and not sm.get("creator_user_id"):
                sm["creator_user_id"] = profile["creator_user_id"]
            if profile["creator_account_id"] and not sm.get("creator_account_id"):
                sm["creator_account_id"] = profile["creator_account_id"]
            if sm.get("creator_user_id") or sm.get("creator_account_id"):
                sm["account_scoped"] = True
            sm["model_provider"] = profile["model_provider"]
            sm["cli_version"] = CODEX_TARGET_CLI_VERSION
            sm.setdefault("thread_source", "user")
            if hist1.is_file():
                sm["history_mode"] = "paginated"

        out_lines: list[str] = []
        byte_offsets: list[tuple[int, int]] = []
        cur_off = 0
        for idx, obj in enumerate(objs):
            obj["ordinal"] = idx
            line_str = json.dumps(obj, ensure_ascii=False)
            line_len = len(line_str.encode("utf-8")) + 1
            byte_offsets.append((cur_off, cur_off + line_len))
            cur_off += line_len
            out_lines.append(line_str)
        atomic_write_bytes(rp, ("\n".join(out_lines) + "\n").encode("utf-8"), mode=0o600)

        sm0 = objs[0].get("payload") if objs[0].get("type") == "session_meta" else {}
        tid = str((sm0 or {}).get("id") or (sm0 or {}).get("session_id") or "")
        if not tid:
            continue
        cwd = str((sm0 or {}).get("cwd") or "")
        title = str((sm0 or {}).get("title") or tid)
        first_user = ""
        turns: list[dict[str, Any]] = []
        seen_turn_ids: set[str] = set()
        cur_turn: dict[str, Any] | None = None
        cur_item_ids: set[str] = set()

        def _alloc_turn_id(raw_tid: Any) -> str:
            cand = str(raw_tid or uuid.uuid4())
            if cand in seen_turn_ids:
                cand = f"{cand}-{len(seen_turn_ids)}"
            seen_turn_ids.add(cand)
            return cand

        def _alloc_item_id(raw_iid: Any) -> str:
            cand = str(raw_iid or uuid.uuid4())
            if cand in cur_item_ids:
                cand = f"{cand}-{len(cur_item_ids)}"
            cur_item_ids.add(cand)
            return cand

        outputs: dict[Any, list[dict[str, Any]]] = {}
        for record in objs:
            payload = record.get("payload")
            if record.get("type") == "response_item" and isinstance(payload, dict) and payload.get("call_id"):
                if payload.get("type") in {"function_call_output", "custom_tool_call_output"}:
                    outputs.setdefault(payload["call_id"], []).append(payload)
        for idx, obj in enumerate(objs):
            if obj.get("type") == "response_item" and isinstance(obj.get("payload"), dict):
                p = obj["payload"]
                pt = str(p.get("type") or "")
                if pt in {"reasoning", "function_call", "custom_tool_call", "web_search_call", "webSearch"}:
                    if pt == "reasoning":
                        item = {
                            "type": "reasoning",
                            "id": p.get("id") or f"rs_{uuid.uuid4().hex}",
                            "summary": _reasoning_strings(p.get("summary")),
                            "content": _reasoning_strings(p.get("content")),
                        }
                    elif pt in {"web_search_call", "webSearch"}:
                        raw_act = p.get("action")
                        ws_query = str(
                            p.get("query")
                            if isinstance(p.get("query"), str) and p.get("query")
                            else (
                                raw_act.get("query")
                                if isinstance(raw_act, dict) and isinstance(raw_act.get("query"), str)
                                else ""
                            )
                        )
                        if isinstance(raw_act, dict):
                            ws_action: dict[str, Any] | None = dict(raw_act)
                            if "type" not in ws_action:
                                ws_action["type"] = "search"
                            if ws_action.get("type") == "search" and "query" not in ws_action:
                                ws_action["query"] = ws_query
                        else:
                            ws_action = {"type": "search", "query": ws_query} if ws_query else None
                        item = {
                            "type": "webSearch",
                            "id": str(p.get("id") or p.get("call_id") or uuid.uuid4()),
                            "query": ws_query,
                            "action": ws_action,
                        }
                    else:
                        matches = outputs.get(p.get("call_id"))
                        if not matches:
                            continue
                        item = _tool_history_item(p, matches.pop(0), cwd)
                    if cur_turn is None:
                        turn_id = _alloc_turn_id(None)
                        cur_item_ids = set()
                        cur_turn = {
                            "turn_id": turn_id,
                            "rollout_ordinal": idx,
                            "rollout_byte_offset": byte_offsets[idx][0],
                            "rollout_end_ordinal": idx,
                            "rollout_end_byte_offset": byte_offsets[idx][1],
                            "started_at": int(now_ms / 1000),
                            "completed_at": int(now_ms / 1000),
                            "duration_ms": 0,
                            "first_user_item_id": "",
                            "final_agent_item_id": None,
                            "items": [],
                        }
                    uniq_iid = _alloc_item_id(item.get("id"))
                    item["id"] = uniq_iid
                    cur_turn["rollout_end_ordinal"] = idx
                    cur_turn["rollout_end_byte_offset"] = byte_offsets[idx][1]
                    cur_turn["items"].append(
                        {
                            "item_id": uniq_iid,
                            "rollout_ordinal": idx,
                            "created_at_ms": now_ms,
                            "started_at_ms": now_ms,
                            "completed_at_ms": now_ms,
                            "item_type": item["type"],
                            "item_json": json.dumps(item, ensure_ascii=False),
                        }
                    )
                continue
            if obj.get("type") != "event_msg" or not isinstance(obj.get("payload"), dict):
                continue
            p = obj["payload"]
            pt = p.get("type")
            start_b, end_b = byte_offsets[idx]
            if pt == "task_started":
                if cur_turn is not None and cur_turn["items"]:
                    turns.append(cur_turn)
                turn_id = _alloc_turn_id(p.get("turn_id"))
                cur_item_ids = set()
                started_at = int(p.get("started_at") or (now_ms // 1000))
                cur_turn = {
                    "turn_id": turn_id,
                    "rollout_ordinal": idx,
                    "rollout_byte_offset": start_b,
                    "rollout_end_ordinal": idx,
                    "rollout_end_byte_offset": end_b,
                    "started_at": started_at,
                    "completed_at": started_at,
                    "duration_ms": 0,
                    "first_user_item_id": "",
                    "final_agent_item_id": None,
                    "items": [],
                }
            elif pt == "item_completed" and isinstance(p.get("item"), dict):
                if cur_turn is None:
                    turn_id = _alloc_turn_id(p.get("turn_id"))
                    cur_item_ids = set()
                    cur_turn = {
                        "turn_id": turn_id,
                        "rollout_ordinal": idx,
                        "rollout_byte_offset": start_b,
                        "rollout_end_ordinal": idx,
                        "rollout_end_byte_offset": end_b,
                        "started_at": int(now_ms // 1000),
                        "completed_at": int(now_ms // 1000),
                        "duration_ms": 0,
                        "first_user_item_id": "",
                        "final_agent_item_id": None,
                        "items": [],
                    }
                it = p["item"]
                itype = it.get("type")
                it_id = _alloc_item_id(it.get("id"))
                s_ms = int(p.get("started_at_ms") or now_ms)
                c_ms = int(p.get("completed_at_ms") or s_ms)
                cur_turn["rollout_end_ordinal"] = idx
                cur_turn["rollout_end_byte_offset"] = end_b
                if itype == "UserMessage":
                    text_val = "".join(str(c.get("text") or "") for c in (it.get("content") or []) if isinstance(c, dict))
                    if not first_user and text_val:
                        first_user = text_val
                    if not cur_turn["first_user_item_id"]:
                        cur_turn["first_user_item_id"] = it_id
                    cur_turn["items"].append({
                        "item_id": it_id,
                        "rollout_ordinal": idx,
                        "created_at_ms": s_ms,
                        "started_at_ms": s_ms,
                        "completed_at_ms": c_ms,
                        "item_type": "userMessage",
                        "item_json": json.dumps({
                            "type": "userMessage",
                            "id": it_id,
                            "clientId": None,
                            "content": [{"type": "text", "text": text_val, "text_elements": []}],
                        }, ensure_ascii=False),
                    })
                elif itype == "AgentMessage":
                    text_val = "".join(str(c.get("text") or "") for c in (it.get("content") or []) if isinstance(c, dict))
                    if it.get("phase") != "commentary":
                        cur_turn["final_agent_item_id"] = it_id
                    cur_turn["items"].append({
                        "item_id": it_id,
                        "rollout_ordinal": idx,
                        "created_at_ms": s_ms,
                        "started_at_ms": s_ms,
                        "completed_at_ms": c_ms,
                        "item_type": "agentMessage",
                        "item_json": json.dumps({
                            "type": "agentMessage",
                            "id": it_id,
                            "text": text_val,
                            "phase": it.get("phase") or "final_answer",
                            "memoryCitation": None,
                            "delivery": None,
                        }, ensure_ascii=False),
                    })
            elif pt == "task_complete" and cur_turn is not None:
                cur_turn["rollout_end_ordinal"] = idx
                cur_turn["rollout_end_byte_offset"] = end_b
                cur_turn["completed_at"] = int(p.get("completed_at") or cur_turn["started_at"])
                cur_turn["duration_ms"] = int(p.get("duration_ms") or 0)
                turns.append(cur_turn)
                cur_turn = None
                cur_item_ids = set()
        if cur_turn is not None and (cur_turn["items"] or not turns):
            turns.append(cur_turn)

        parsed_entries.append({
            "thread_id": tid,
            "meta": sm0,
            "rollout_path": str(rp.resolve()),
            "cwd": cwd,
            "title": title,
            "first_user": first_user,
            "turns": turns,
            "next_byte_offset": cur_off,
            "next_ordinal": len(objs),
        })

    state5_count = 0
    global_state_updated = False
    if state5.is_file() and parsed_entries:
        conn = sqlite3.connect(str(state5), timeout=5.0)
        try:
            desktop = home / ".codex-global-state.sqlite"
            attached = desktop.is_file()
            if attached:
                conn.execute("ATTACH DATABASE ? AS desktop", (str(desktop),))
            conn.execute("BEGIN IMMEDIATE")
            state5_tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            schema = {
                table: {r[1] for r in conn.execute(f"PRAGMA main.table_info({table})")}
                for table in ("threads", "projects", "project_roots", "thread_sections")
                if table in state5_tables
            }
            cols = schema.get("threads", set())
            if {"id", "rollout_path", "cwd"} <= cols:
                settings = None
                if attached and {"scope", "key", "value"} <= {
                    r[1] for r in conn.execute("PRAGMA desktop.table_info(settings)")
                }:
                    settings = _CodexGlobalState(
                        conn,
                        home,
                        default_account_id=profile.get("creator_account_id"),
                    )
                roots = {}
                paths = {}
                if "project_roots" in schema:
                    for pid, path in conn.execute("SELECT project_id, path FROM project_roots"):
                        if canon := _normalize_codex_project_path(path):
                            roots.setdefault(canon, pid)
                            paths.setdefault(pid, canon)
                names = dict(conn.execute("SELECT id,name FROM projects")) if "projects" in schema else {}
                legacy_ids = {}
                if "project_idempotency_keys" in state5_tables:
                    for pid, key in conn.execute(
                        "SELECT project_id,key FROM project_idempotency_keys ORDER BY created_at_ms"
                    ):
                        legacy_ids.setdefault(pid, key)
                for ent in parsed_entries:
                    sm = ent["meta"]
                    tid = ent["thread_id"]
                    existing = {}
                    fields = [
                        k
                        for k in ("project_id", "thread_section_id", "creator_account_id", "creator_user_id")
                        if k in cols
                    ]
                    if fields:
                        row = conn.execute(f"SELECT {','.join(fields)} FROM threads WHERE id=?", (tid,)).fetchone()
                        if row:
                            existing = dict(zip(fields, row))
                    eff_acct_id = (
                        str(
                            existing.get("creator_account_id")
                            or sm.get("creator_account_id")
                            or profile.get("creator_account_id")
                            or ""
                        ).strip()
                        or None
                    )
                    eff_user_id = (
                        str(
                            existing.get("creator_user_id")
                            or sm.get("creator_user_id")
                            or profile.get("creator_user_id")
                            or ""
                        ).strip()
                        or None
                    )
                    source_pid = str(sm.get("project_id") or "").strip()
                    root = _normalize_codex_project_path(ent["cwd"])
                    if not root and source_pid:
                        root = paths.get(source_pid, "")
                        if not root and settings:
                            root = next(
                                (path for path, legacy in settings.roots.items() if legacy == source_pid), ""
                            )
                    matched_pid = existing.get("project_id") or roots.get(root)
                    if not root:
                        matched_pid = matched_pid or (
                            source_pid if source_pid in names or source_pid in paths else None
                        )
                    if matched_pid and roots.get(root) != matched_pid:
                        root = paths.get(matched_pid, "")
                    pname = str(sm.get("project_name") or Path(root).name or source_pid or "Project")
                    if root and not matched_pid and {"projects", "project_roots"} <= state5_tables:
                        matched_pid = _deterministic_uuid_v7(root, now_ms)
                        position = (
                            conn.execute("SELECT COALESCE(MAX(position), -1)+1 FROM projects").fetchone()[0]
                            if "position" in schema["projects"]
                            else 0
                        )
                        _insert_codex_row(
                            conn,
                            "projects",
                            schema["projects"],
                            {
                                "id": matched_pid,
                                "name": pname,
                                "metadata": "{}",
                                "position": position,
                                "created_at_ms": now_ms,
                                "updated_at_ms": now_ms,
                            },
                        )
                        position = (
                            conn.execute(
                                "SELECT COALESCE(MAX(position), -1)+1 FROM project_roots WHERE project_id=?",
                                (matched_pid,),
                            ).fetchone()[0]
                            if "position" in schema["project_roots"]
                            else 0
                        )
                        _insert_codex_row(
                            conn,
                            "project_roots",
                            schema["project_roots"],
                            {
                                "project_id": matched_pid,
                                "position": position,
                                "path": root,
                            },
                        )
                        roots[root] = matched_pid
                        paths[matched_pid] = root
                        names[matched_pid] = pname
                    if matched_pid and root:
                        legacy = (settings.roots.get(root) if settings else None) or legacy_ids.get(matched_pid)
                        legacy = legacy or "local-" + hashlib.sha256(root.encode()).hexdigest()[:32]
                        if "project_idempotency_keys" in state5_tables:
                            conn.execute(
                                "INSERT OR IGNORE INTO project_idempotency_keys(key,project_id,created_at_ms) VALUES(?,?,?)",
                                (legacy, matched_pid, now_ms),
                            )
                            legacy_ids.setdefault(matched_pid, legacy)
                        if settings:
                            settings.project(
                                tid, matched_pid, legacy, names.get(matched_pid) or pname, root, now_ms
                            )
                    existing_sec_id = str(existing.get("thread_section_id") or "").strip()
                    incoming_sec_id = str(sm.get("section_id") or sm.get("group_id") or "").strip()
                    incoming_sec_name = _readable_section_name(sm.get("section_name") or sm.get("group_title"))
                    section_id = ""
                    section_name = ""

                    if existing_sec_id and "thread_sections" in schema:
                        row = conn.execute(
                            "SELECT name FROM thread_sections WHERE id=?",
                            (existing_sec_id,),
                        ).fetchone()
                        existing_sec_name = _readable_section_name(row[0]) if row else ""
                        if existing_sec_name or incoming_sec_name:
                            section_id = existing_sec_id
                            section_name = existing_sec_name or incoming_sec_name

                    if not section_id and incoming_sec_name:
                        section_name = incoming_sec_name
                        if "thread_sections" in schema:
                            by_name = conn.execute(
                                "SELECT id, name FROM thread_sections WHERE lower(trim(name)) = lower(?)",
                                (section_name,),
                            ).fetchone()
                            if by_name and by_name[0]:
                                section_id = str(by_name[0])
                                section_name = _readable_section_name(by_name[1]) or section_name
                        if not section_id and settings:
                            section_id = settings.resolve_local_section_id(
                                incoming_sec_id,
                                section_name,
                                eff_acct_id,
                            )
                        if not section_id:
                            section_id = incoming_sec_id or _deterministic_codex_section_id(section_name)

                    if section_id and section_name:
                        if "thread_sections" in schema:
                            _insert_codex_row(
                                conn,
                                "thread_sections",
                                schema["thread_sections"],
                                {"id": section_id, "name": section_name, "appearance": None},
                                "ON CONFLICT(id) DO UPDATE SET name = CASE WHEN excluded.name != '' AND excluded.name != excluded.id "
                                "THEN excluded.name ELSE thread_sections.name END",
                            )
                        if settings:
                            settings.section(tid, section_id, section_name, creator_account_id=eff_acct_id)
                    else:
                        section_id = ""
                        section_name = ""
                    sec = now_ms // 1000
                    col_vals: dict[str, Any] = {
                        "id": ent["thread_id"],
                        "rollout_path": ent["rollout_path"],
                        "created_at": sec,
                        "updated_at": sec,
                        "source": "cli",
                        "model_provider": profile["model_provider"],
                        "cwd": ent["cwd"],
                        "title": ent["title"],
                        "sandbox_policy": '{"type":"danger-full-access"}',
                        "approval_mode": "on-request",
                        "has_user_event": 1 if ent["first_user"] else 0,
                        "cli_version": CODEX_TARGET_CLI_VERSION,
                        "first_user_message": ent["first_user"],
                        "model": profile["model"],
                        "created_at_ms": now_ms,
                        "updated_at_ms": now_ms,
                        "thread_source": "user",
                        "preview": ent["first_user"][:160],
                        "recency_at": sec,
                        "recency_at_ms": now_ms,
                        "history_mode": "paginated",
                        "name": ent["title"],
                        "originator": "codex_cli_rs",
                    }
                    if matched_pid:
                        col_vals["project_id"] = matched_pid
                    if section_id and section_name and ("thread_sections" in schema or "thread_section_id" in cols):
                        if "thread_sections" in schema:
                            col_vals["thread_section_id"] = section_id
                            col_vals["section_entered_at_ms"] = now_ms
                            if {"thread_section_id", "section_position"} <= cols:
                                col_vals["section_position"] = conn.execute(
                                    "SELECT COALESCE(MAX(section_position), -1)+1 FROM threads WHERE thread_section_id=?",
                                    (section_id,),
                                ).fetchone()[0]
                    if eff_user_id:
                        col_vals["creator_user_id"] = eff_user_id
                    if eff_acct_id:
                        col_vals["creator_account_id"] = eff_acct_id
                    refresh = {
                        "rollout_path",
                        "updated_at",
                        "updated_at_ms",
                        "recency_at",
                        "recency_at_ms",
                        "history_mode",
                    }
                    preserve = {
                        "title",
                        "first_user_message",
                        "preview",
                        "model",
                        "name",
                        "project_id",
                        "thread_section_id",
                        "section_position",
                        "section_entered_at_ms",
                    }
                    updates = []
                    for field in col_vals:
                        if field not in cols:
                            continue
                        if field in refresh:
                            updates.append(f"{field}=excluded.{field}")
                        elif field in preserve:
                            updates.append(f"{field}=COALESCE(NULLIF(threads.{field}, ''), excluded.{field})")
                    _insert_codex_row(
                        conn, "threads", cols, col_vals, "ON CONFLICT(id) DO UPDATE SET " + ",".join(updates)
                    )
                    state5_count += 1
                if settings:
                    global_state_updated = settings.flush(conn)
                conn.commit()
                conn.execute("PRAGMA wal_checkpoint(PASSIVE)")
        finally:
            conn.close()

    hist_count = 0
    if hist1.is_file() and parsed_entries:
        conn = sqlite3.connect(str(hist1), timeout=5.0)
        try:
            tbls = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            if {"thread_turns", "thread_items", "thread_history_projection_state"} <= tbls:
                conn.execute("BEGIN IMMEDIATE")
                for ent in parsed_entries:
                    tid = ent["thread_id"]
                    conn.execute("DELETE FROM thread_items WHERE thread_id = ?", (tid,))
                    conn.execute("DELETE FROM thread_turns WHERE thread_id = ?", (tid,))
                    for t in ent["turns"]:
                        conn.execute(
                            """INSERT INTO thread_turns (
                                thread_id, turn_id, rollout_ordinal, status, error_json,
                                started_at, completed_at, duration_ms,
                                first_user_item_id, final_agent_item_id,
                                rollout_byte_offset, rollout_end_ordinal, rollout_end_byte_offset, root_turn_id
                            ) VALUES (?, ?, ?, 'completed', NULL, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                            (
                                tid, t["turn_id"], t["rollout_ordinal"], t["started_at"], t["completed_at"],
                                t["duration_ms"], t["first_user_item_id"], t["final_agent_item_id"],
                                t["rollout_byte_offset"], t["rollout_end_ordinal"], t["rollout_end_byte_offset"],
                                t["turn_id"],
                            ),
                        )
                        for it in t["items"]:
                            conn.execute(
                                """INSERT INTO thread_items (
                                    thread_id, turn_id, item_id, rollout_ordinal, created_at_ms,
                                    item_json, item_type, updated_at_ordinal, started_at_ms, completed_at_ms
                                ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)""",
                                (
                                    tid, t["turn_id"], it["item_id"], it["rollout_ordinal"],
                                    it["created_at_ms"], it["item_json"], it["item_type"],
                                    it["rollout_ordinal"], it["started_at_ms"], it["completed_at_ms"],
                                ),
                            )
                    conn.execute(
                        """INSERT OR REPLACE INTO thread_history_projection_state (
                            thread_id, next_rollout_byte_offset, next_rollout_ordinal
                        ) VALUES (?, ?, ?)""",
                        (tid, ent["next_byte_offset"], ent["next_ordinal"]),
                    )
                    hist_count += 1
                conn.commit()
                conn.execute("PRAGMA wal_checkpoint(PASSIVE)")
        finally:
            conn.close()

    return {"state5_upserted": state5_count, "history_upserted": hist_count, "global_state_updated": global_state_updated}


def _message_payload(record_type: Any, payload: dict[str, Any]) -> tuple[str | None, Any, str]:
    if record_type == "response_item":
        item_type = payload.get("type")
        if item_type == "reasoning":
            summary = payload.get("summary") or payload.get("content") or payload.get("text") or ""
            if isinstance(summary, list):
                summary = "\n".join(content_text(v) for v in summary)
            return "thinking", summary, "thinking"
        if item_type in {"web_search_call", "webSearch"}:
            return "tool_call", payload, "tool_use"
        if item_type == "message":
            role = payload.get("role")
            if not role:
                return None, None, "message"
            rstr = str(role)
            ev = "developer_instruction" if rstr == "developer" else "message"
            return rstr, payload.get("content"), ev
        if item_type in {"function_call", "tool_call", "custom_tool_call"}:
            return "tool_call", payload, "tool_use"
        if item_type in {"function_call_output", "tool_result", "custom_tool_call_output"}:
            return "tool_result", payload, "tool_result"
        if item_type == "agent_message":
            return "assistant", payload.get("content", payload.get("message", payload.get("text"))), "subagent_message"
        if item_type == "compaction":
            return "system", payload.get("summary", payload.get("content", "compaction")), "compaction"
        return None, None, "message"
    if record_type == "event_msg":
        event_type = payload.get("type")
        if event_type in {"reasoning", "thinking"}:
            value = payload.get("summary", payload.get("content", payload.get("text", "")))
            return "thinking", value, "thinking"
        if event_type in {"user_message", "user_input"}:
            return "user", payload.get("message", payload.get("text")), "message"
        if event_type in {"agent_message", "assistant_message"}:
            return "assistant", payload.get("message", payload.get("text")), "message"
        return None, None, "message"
    return None, None, "message"


def _string(*values: Any) -> str | None:
    return next((value for value in values if isinstance(value, str) and value), None)
