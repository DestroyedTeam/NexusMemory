"""Reader & Writer for local/self-hosted Claude Code CLI sessions (`~/.claude/projects/`).

Hardened against real Anthropic Messages API & third-party gateway `Invalid Params` errors:
- Strictly merges consecutive same-role messages (`user`+`user`, `assistant`+`assistant`) so
  the projected conversation ALWAYS strictly alternates `user -> assistant -> user -> assistant`.
- Guarantees first turn is `user` (prepends a concise provenance user turn if a source branch
  starts with an `assistant` turn).
- Excludes non-chat `developer` instructions, empty messages, and
  unpaired `tool_use`/`tool_result` from native transcripts (always preserved in `portable.json`).
- 100% backwards-compatible with v0.1 prototype tests and `verify_workspace_routing.py`.
"""

from __future__ import annotations

import json
import os
import re
import uuid
from collections.abc import Callable
from concurrent.futures import ThreadPoolExecutor, as_completed
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from .model import ConversationGraph, LossItem, MessageNode, UsageSummary, content_text, extract_links
from .security import is_ephemeral_scratch_path, is_synthetic_mesh_id

TESTED_CLAUDE_CODE_VERSION = "2.1.335"


def project_directory_name(cwd: str | Path) -> str:
    """Return the observed Claude Code project-folder key for an absolute path."""
    resolved = str(Path(cwd).expanduser().resolve())
    return re.sub(r"[^A-Za-z0-9]", "-", resolved) or "-"


def writeable_leaf_paths(graph: ConversationGraph) -> list[list[MessageNode]]:
    """Return non-empty user/assistant transcript paths for native projection."""
    return [
        [node for node in path if node.role in {"user", "assistant"} and node.text.strip()]
        for path in graph.branch_paths()
    ]


def has_non_text_content(value: Any) -> bool:
    """Detect content that the text-only native projection cannot carry (iterative)."""
    stack: list[Any] = [value]
    while stack:
        cur = stack.pop()
        if isinstance(cur, list):
            stack.extend(cur)
        elif isinstance(cur, dict):
            if any(key in cur for key in ("image", "image_url", "asset_pointer", "file_id", "attachment", "audio", "video")):
                return True
            block_type = cur.get("type")
            if isinstance(block_type, str) and block_type not in {"text", "input_text", "output_text"}:
                return True
            for key, item in cur.items():
                if key != "text" and isinstance(item, (list, dict)):
                    stack.append(item)
    return False


def _coalesce_alternating_turns(source_path: list[MessageNode]) -> tuple[list[dict[str, Any]], int, bool]:
    """Merge consecutive same-role turns and ensure first turn is `user` to prevent 400 Invalid Params.

    Returns `(turns, merged_count, prepended_user_opener)`.
    """
    turns: list[dict[str, Any]] = []
    merged_count = 0
    for node in source_path:
        text = node.text.strip()
        if not text or node.role not in {"user", "assistant"}:
            continue
        if turns and turns[-1]["role"] == node.role:
            turns[-1]["texts"].append(text)
            turns[-1]["source_node_ids"].append(node.node_id)
            if node.usage:
                prev_u = turns[-1]["usage"] or {}
                turns[-1]["usage"] = {
                    "input_tokens": int(prev_u.get("input_tokens") or 0) + int(node.usage.get("input_tokens") or 0),
                    "output_tokens": int(prev_u.get("output_tokens") or 0) + int(node.usage.get("output_tokens") or 0),
                    "cache_read_input_tokens": int(prev_u.get("cache_read_input_tokens") or 0) + int(node.usage.get("cache_read_input_tokens") or 0),
                    "cache_creation_input_tokens": int(prev_u.get("cache_creation_input_tokens") or 0) + int(node.usage.get("cache_creation_input_tokens") or 0),
                }
            merged_count += 1
        else:
            turns.append(
                {
                    "role": node.role,
                    "texts": [text],
                    "timestamp": node.timestamp,
                    "usage": dict(node.usage) if isinstance(node.usage, dict) else None,
                    "is_sidechain": bool(node.is_sidechain),
                    "source_node_ids": [node.node_id],
                }
            )

    prepended_opener = False
    if turns and turns[0]["role"] == "assistant":
        turns.insert(
            0,
            {
                "role": "user",
                "texts": ["[Nexus Memory migrated context opener]"],
                "timestamp": turns[0]["timestamp"],
                "usage": None,
                "is_sidechain": False,
                "source_node_ids": [],
            },
        )
        prepended_opener = True
    return turns, merged_count, prepended_opener


def _first_nonempty_str(mapping: dict[str, Any], *keys: str) -> str | None:
    for key in keys:
        val = mapping.get(key)
        if isinstance(val, str) and val.strip():
            return val.strip()
    return None


def _extract_tool_input_dict(mapping: dict[str, Any]) -> dict[str, Any]:
    candidates = [mapping[k] for k in ("input", "arguments", "arguments_json") if k in mapping]
    raw: Any = None
    for val in candidates:
        if val is None or (isinstance(val, str) and not val.strip()):
            continue
        if isinstance(val, dict) and not val and any(
            other is not None
            and not (isinstance(other, str) and not other.strip())
            and not (isinstance(other, dict) and not other)
            for other in candidates
        ):
            continue
        raw = val
        break
    if raw is None:
        return {}
    if isinstance(raw, dict):
        return dict(raw)
    if isinstance(raw, str):
        try:
            parsed = json.loads(raw)
        except json.JSONDecodeError:
            return {"raw": raw}
        return parsed if isinstance(parsed, dict) else {"raw": parsed}
    return {"raw": raw}


def _extract_tool_result_content(mapping: dict[str, Any], fallback: Any = "") -> str | list[Any]:
    for cand in (mapping.get("content"), mapping.get("output"), mapping.get("result"), fallback):
        if cand is None:
            continue
        if isinstance(cand, str):
            if cand:
                return cand
            continue
        if isinstance(cand, list):
            if cand:
                return cand
            continue
        return json.dumps(cand, ensure_ascii=False)
    return ""


def _normalize_claude_list_item(item: dict[str, Any], node: MessageNode) -> dict[str, Any]:
    btype = item.get("type")
    if btype in {"tool_use", "toolCall", "tool_call", "function_call"}:
        return {
            **item,
            "type": "tool_use",
            "id": _first_nonempty_str(item, "id", "call_id", "callId", "tool_use_id"),
            "name": _first_nonempty_str(item, "name", "tool_name", "toolName", "tool"),
            "input": _extract_tool_input_dict(item),
        }
    if btype in {"tool_result", "toolResult", "function_call_output"}:
        parent_tid = (
            node.parent_tool_use_id.strip()
            if isinstance(node.parent_tool_use_id, str) and node.parent_tool_use_id.strip()
            else None
        )
        norm: dict[str, Any] = {
            **item,
            "type": "tool_result",
            "tool_use_id": _first_nonempty_str(item, "tool_use_id", "toolCallId", "call_id", "callId", "id")
            or parent_tid,
            "content": _extract_tool_result_content(item, ""),
        }
        if not isinstance(norm.get("is_error"), bool) and isinstance(item.get("isError"), bool):
            norm["is_error"] = item["isError"]
        return norm
    return item


def _node_blocks(node: MessageNode) -> list[dict[str, Any]]:
    data = node.content if isinstance(node.content, dict) else {}
    if node.role in {"user", "assistant"}:
        if isinstance(node.content, list):
            return [_normalize_claude_list_item(item, node) for item in node.content if isinstance(item, dict)]
        if node.event_type in {"tool_use", "tool_call", "function_call"} and data:
            return [
                {
                    "type": "tool_use",
                    "id": _first_nonempty_str(data, "id", "call_id", "callId", "tool_use_id"),
                    "name": _first_nonempty_str(data, "name", "tool_name", "toolName", "tool"),
                    "input": _extract_tool_input_dict(data),
                }
            ]
        if node.event_type in {"tool_result", "function_call_output"} and data:
            parent_tid = (
                node.parent_tool_use_id.strip()
                if isinstance(node.parent_tool_use_id, str) and node.parent_tool_use_id.strip()
                else None
            )
            return [
                {
                    "type": "tool_result",
                    "tool_use_id": _first_nonempty_str(data, "tool_use_id", "toolCallId", "call_id", "callId", "id")
                    or parent_tid,
                    "content": _extract_tool_result_content(data, node.text),
                    "is_error": data.get("is_error")
                    if isinstance(data.get("is_error"), bool)
                    else (data.get("isError") if isinstance(data.get("isError"), bool) else None),
                }
            ]
        return [{"type": "text", "text": node.text}]
    if node.role == "thinking":
        return [
            {
                "type": "thinking",
                "thinking": _first_nonempty_str(data, "thinking", "summary", "text") or node.text,
                "signature": _first_nonempty_str(data, "signature"),
            }
        ]
    if node.role == "tool_call":
        return [
            {
                "type": "tool_use",
                "id": _first_nonempty_str(data, "id", "call_id", "callId", "tool_use_id"),
                "name": _first_nonempty_str(data, "name", "tool_name", "toolName", "tool"),
                "input": _extract_tool_input_dict(data),
            }
        ]
    if node.role in {"tool_result", "tool"}:
        parent_tid = (
            node.parent_tool_use_id.strip()
            if isinstance(node.parent_tool_use_id, str) and node.parent_tool_use_id.strip()
            else None
        )
        fallback_val = node.content if isinstance(node.content, list) else node.text
        is_err = (
            data.get("is_error")
            if isinstance(data.get("is_error"), bool)
            else (data.get("isError") if isinstance(data.get("isError"), bool) else None)
        )
        return [
            {
                "type": "tool_result",
                "tool_use_id": _first_nonempty_str(data, "tool_use_id", "toolCallId", "call_id", "callId", "id")
                or parent_tid,
                "content": _extract_tool_result_content(data, fallback_val),
                "is_error": is_err,
            }
        ]
    return []


def _claude_block(role: str, block: dict[str, Any]) -> dict[str, Any] | None:
    def present(key: str) -> bool:
        return isinstance(block.get(key), str) and bool(block[key].strip())

    kind = block.get("type")
    if kind in ("text", "input_text" if role == "user" else "output_text") and present("text"):
        return {"type": "text", "text": block["text"]}
    if role == "assistant":
        if kind == "thinking" and present("thinking"):
            result = {"type": kind, "thinking": block["thinking"]}
            if present("signature") and block["signature"].strip() != "nexus-migrated":
                result["signature"] = block["signature"]
            return result
        if kind == "redacted_thinking" and present("data"):
            return {"type": kind, "data": block["data"]}
        if kind == "tool_use" and present("id") and present("name") and isinstance(block.get("input"), dict):
            return {k: block[k] for k in ("type", "id", "name", "input")}
    elif kind in ("image", "document") and isinstance(block.get("source"), dict):
        keys = ["type", "source", "cache_control"]
        if kind == "document":
            keys.extend(["title", "context", "citations"])
        return {k: block[k] for k in keys if k in block}
    elif kind == "tool_result" and present("tool_use_id") and isinstance(block.get("content"), (str, list)):
        result = {k: block[k] for k in ("type", "tool_use_id", "content")}
        if isinstance(block.get("is_error"), bool):
            result["is_error"] = block["is_error"]
        return result
    return None


def _merge_usage(target: dict[str, Any], usage: dict[str, Any] | None) -> None:
    for key, value in (usage or {}).items():
        previous = target.get(key, 0)
        target[key] = previous + value if isinstance(previous, int) and isinstance(value, int) else value


def _native_rich_turns_with_losses(source_path: list[MessageNode]) -> tuple[list[dict[str, Any]], bool, list[dict[str, Any]]]:
    # Pair only across adjacent projected roles. Filter empty turns and merge
    # again afterwards, since an entire turn can consist of orphan events.
    grouped: list[dict[str, Any]] = []
    dropped = 0
    for node in source_path:
        role = "user" if node.role in {"user", "tool_result", "tool"} else "assistant"
        blocks = []
        for raw in _node_blocks(node):
            block = _claude_block(role, raw)
            if block:
                blocks.append(block)
            elif raw.get("type") in ("tool_use", "tool_result"):
                dropped += 1
        if not blocks:
            continue
        if not grouped or grouped[-1]["role"] != role:
            grouped.append({"role": role, "timestamp": node.timestamp, "blocks": [], "source_node_ids": [], "usage": {}})
        turn = grouped[-1]
        turn["blocks"].extend(blocks)
        turn["source_node_ids"].append(node.node_id)
        _merge_usage(turn["usage"], node.usage)

    seen: set[str] = set()
    turns: list[dict[str, Any]] = []
    pending: list[str] = []
    for i, turn in enumerate(grouped):
        blocks = turn["blocks"]
        if turn["role"] == "assistant":
            following = grouped[i + 1]["blocks"] if i + 1 < len(grouped) else []
            available = {b["tool_use_id"] for b in following if b["type"] == "tool_result"}
            pending = []
            kept = []
            for block in blocks:
                if block["type"] == "tool_use":
                    cid = block["id"]
                    if cid in seen or cid not in available:
                        dropped += 1
                        continue
                    seen.add(cid)
                    pending.append(cid)
                kept.append(block)
        else:
            results = {b["tool_use_id"]: b for b in reversed(blocks) if b["type"] == "tool_result"}
            kept = [results[cid] for cid in pending] + [b for b in blocks if b["type"] != "tool_result"]
            dropped += len(blocks) - len(kept)
        if not kept:
            continue
        turn["blocks"] = kept
        if turns and turns[-1]["role"] == turn["role"]:
            _merge_usage(turns[-1]["usage"], turn["usage"])
            turns[-1]["blocks"].extend(kept)
            turns[-1]["source_node_ids"].extend(turn["source_node_ids"])
        else:
            turns.append(turn)
    order = {"thinking": 0, "redacted_thinking": 0, "tool_result": 0, "tool_use": 2}
    for turn in turns:
        turn["blocks"].sort(key=lambda block: order.get(block["type"], 1))
    prepended = bool(turns and turns[0]["role"] == "assistant")
    if prepended:
        turns.insert(0, {"role": "user", "timestamp": turns[0]["timestamp"], "blocks": [{"type": "text", "text": "[Nexus Memory migrated context opener]"}], "source_node_ids": [], "usage": {}})
    losses = [{"feature": "unpaired_tool_events_omitted_for_api_validity",
               "disposition": "preserved_in_portable_sidecar", "count": dropped}] if dropped else []
    return turns, prepended, losses


def _native_rich_turns(source_path: list[MessageNode]) -> tuple[list[dict[str, Any]], bool]:
    turns, prepended, _ = _native_rich_turns_with_losses(source_path)
    return turns, prepended


def _stop_reason(blocks: list[dict[str, Any]]) -> str:
    return "tool_use" if any(b["type"] == "tool_use" for b in blocks) else "end_turn"


def parse_claude_code_session(path: str | Path) -> ConversationGraph:
    """Read a local Claude Code CLI `.jsonl` session file into a ConversationGraph."""
    source_path = Path(path).expanduser()
    records: list[dict[str, Any]] = []
    for line_num, line in enumerate(source_path.read_text(encoding="utf-8-sig").splitlines(), 1):
        if not line.strip():
            continue
        try:
            rec = json.loads(line)
        except json.JSONDecodeError as exc:
            raise ValueError(f"invalid Claude Code JSONL at line {line_num}: {exc.msg}") from exc
        if isinstance(rec, dict):
            records.append(rec)

    session_id = source_path.stem
    title: str | None = None
    workspace: str | None = None
    version: str | None = None
    git_branch: str | None = None
    model_name: str | None = None
    compaction_count = 0
    total_in = 0
    total_out = 0
    total_cache_read = 0
    total_cache_create = 0
    all_links: list[str] = []
    seen_links: set[str] = set()

    raw_nodes: list[dict[str, Any]] = []
    seen_uuids: set[str] = set()

    for idx, rec in enumerate(records):
        rtype = rec.get("type")
        if isinstance(rec.get("sessionId"), str) and rec["sessionId"]:
            session_id = rec["sessionId"]
        if not workspace and isinstance(rec.get("cwd"), str) and rec["cwd"]:
            workspace = rec["cwd"]
        if not version and isinstance(rec.get("version"), str) and rec["version"]:
            version = rec["version"]
        if not git_branch and isinstance(rec.get("gitBranch"), str) and rec["gitBranch"]:
            git_branch = rec["gitBranch"]

        if rtype == "custom-title":
            if isinstance(rec.get("customTitle"), str) and rec["customTitle"]:
                title = rec["customTitle"]
            continue
        if rtype == "summary":
            compaction_count += 1
            if not title and isinstance(rec.get("summary"), str) and rec["summary"]:
                title = rec["summary"]
            raw_nodes.append(
                {
                    "node_id": f"summary-{idx}",
                    "parent_id": raw_nodes[-1]["node_id"] if raw_nodes else None,
                    "role": "system",
                    "text": str(rec.get("summary") or ""),
                    "timestamp": rec.get("timestamp"),
                    "content": rec.get("summary"),
                    "raw_record": rec,
                    "event_type": "compaction",
                    "usage": None,
                    "is_sidechain": False,
                }
            )
            continue
        if rtype not in {"user", "assistant", "system"}:
            continue

        msg = rec.get("message") if isinstance(rec.get("message"), dict) else {}
        role = str(msg.get("role") or rtype)
        content = msg.get("content")
        if not model_name and isinstance(msg.get("model"), str) and msg["model"]:
            model_name = msg["model"]
        usage = msg.get("usage") if isinstance(msg.get("usage"), dict) else None
        if usage:
            total_in += int(usage.get("input_tokens") or 0)
            total_out += int(usage.get("output_tokens") or 0)
            total_cache_read += int(usage.get("cache_read_input_tokens") or 0)
            total_cache_create += int(usage.get("cache_creation_input_tokens") or 0)

        nid = str(rec.get("uuid") or f"cc-{idx}")
        if nid in seen_uuids:
            nid = f"{nid}-dup-{idx}"
        seen_uuids.add(nid)

        parent_id = rec.get("parentUuid")
        parent_id = str(parent_id) if isinstance(parent_id, str) and parent_id else None
        if parent_id and parent_id not in seen_uuids:
            parent_id = raw_nodes[-1]["node_id"] if raw_nodes else None

        # Extract tool_use / tool_result cleanly when blocks are present
        event_type = "message"
        if isinstance(content, list):
            btypes = {b.get("type") for b in content if isinstance(b, dict)}
            if "tool_result" in btypes and "text" not in btypes:
                event_type = "tool_result"
            elif "tool_use" in btypes and "text" not in btypes:
                event_type = "tool_use"

        text = content_text(content)
        node_links = extract_links(text)
        for u in node_links:
            if u not in seen_links:
                seen_links.add(u)
                all_links.append(u)

        raw_nodes.append(
            {
                "node_id": nid,
                "parent_id": parent_id,
                "role": role,
                "text": text,
                "timestamp": rec.get("timestamp"),
                "content": content,
                "raw_record": rec,
                "event_type": event_type,
                "usage": usage,
                "links": node_links,
                "is_sidechain": bool(rec.get("isSidechain", False)),
            }
        )

    child_map: dict[str, list[str]] = {n["node_id"]: [] for n in raw_nodes}
    for n in raw_nodes:
        pid = n["parent_id"]
        if pid in child_map and n["node_id"] not in child_map[pid]:
            child_map[pid].append(n["node_id"])
    nodes = tuple(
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
            links=n.get("links", ()),
            usage=n["usage"],
            is_sidechain=n["is_sidechain"],
        )
        for n in raw_nodes
    )
    root_ids = tuple(n.node_id for n in nodes if n.parent_id is None or n.parent_id not in child_map)
    usage_summary = (
        UsageSummary(
            input_tokens=total_in,
            output_tokens=total_out,
            cache_read_tokens=total_cache_read,
            cache_creation_tokens=total_cache_create,
        )
        if (total_in or total_out or total_cache_read or total_cache_create)
        else None
    )
    return ConversationGraph(
        source_format="claude_code_jsonl",
        source_id=session_id,
        title=title or (nodes[0].text[:80].strip() if nodes and nodes[0].text.strip() else session_id),
        workspace=workspace,
        nodes=nodes,
        root_ids=root_ids,
        active_node_id=nodes[-1].node_id if nodes else None,
        metadata={
            "claude_code_version": version,
            "git_branch": git_branch,
            "model": model_name,
            "encoded_project_dir": source_path.parent.name,
            "compaction_count": compaction_count,
            "record_count": len(records),
            "source_file": source_path.name,
        },
        raw_source={"records": records},
        usage=usage_summary,
        links=tuple(all_links),
        app_mode="cli",
    )


def _claude_jsonl_is_sidechain_or_scratch(fp: Path) -> bool:
    try:
        with fp.open("r", encoding="utf-8", errors="replace") as fh:
            for idx, line in enumerate(fh):
                if idx >= 8:
                    break
                s = line.strip()
                if not s:
                    continue
                try:
                    obj = json.loads(s)
                except json.JSONDecodeError:
                    continue
                if not isinstance(obj, dict):
                    continue
                if obj.get("isSidechain") is True:
                    return True
                cwd = obj.get("cwd")
                if isinstance(cwd, str) and is_ephemeral_scratch_path(cwd):
                    return True
                if obj.get("type") in {"user", "assistant"}:
                    return False
    except OSError:
        return False
    return False


def parse_claude_code_dir(
    claude_dir: str | Path,
    *,
    limit: int | None = None,
    include_subagents: bool = False,
    on_progress: Callable[[str, int, int, str], None] | None = None,
) -> list[ConversationGraph]:
    """Read Claude Code CLI sessions under `<claude_dir>/projects/*/*.jsonl` (parallelized for speed)."""
    root = Path(claude_dir).expanduser()
    projects_dir = root / "projects" if (root / "projects").is_dir() else root
    graphs: list[ConversationGraph] = []
    if not projects_dir.is_dir():
        return graphs
    raw_files = [
        fp
        for fp in projects_dir.rglob("*.jsonl")
        if fp.is_file()
        and not is_synthetic_mesh_id(fp.stem)
        and not is_ephemeral_scratch_path(str(fp))
        and fp.stat().st_size > 0
    ]
    if not include_subagents:
        raw_files = [fp for fp in raw_files if not _claude_jsonl_is_sidechain_or_scratch(fp)]
    files = sorted(raw_files, key=lambda p: p.stat().st_mtime, reverse=True)
    if limit:
        files = files[:limit]
    total = len(files)
    if total >= 4:
        workers = min(8, os.cpu_count() or 4, total)
        out_map: dict[int, ConversationGraph] = {}
        done = 0

        def _safe_parse(fp: Path) -> ConversationGraph | None:
            try:
                return parse_claude_code_session(fp)
            except (OSError, ValueError):
                return None

        with ThreadPoolExecutor(max_workers=workers) as pool:
            futs = {pool.submit(_safe_parse, fp): idx for idx, fp in enumerate(files)}
            for fut in as_completed(futs):
                idx = futs[fut]
                g = fut.result()
                if g is not None:
                    out_map[idx] = g
                done += 1
                if on_progress is not None:
                    on_progress("parse", done, total, str((g.title if g else files[idx].name) or ""))
        graphs = [out_map[i] for i in sorted(out_map)]
    else:
        for idx, fp in enumerate(files, 1):
            try:
                g = parse_claude_code_session(fp)
                graphs.append(g)
            except (OSError, ValueError):
                g = None
            if on_progress is not None:
                on_progress("parse", idx, max(total, 1), str((g.title if g else fp.name) or ""))
    return graphs


def build_native_sessions(
    graph: ConversationGraph,
    *,
    cwd: str | Path,
    version: str = TESTED_CLAUDE_CODE_VERSION,
) -> tuple[list[dict[str, Any]], list[dict[str, Any]]]:
    """Build strictly alternating, gateway-safe Claude Code CLI transcripts (one per source leaf)."""
    sessions: list[dict[str, Any]] = []
    losses: list[dict[str, Any]] = []
    raw_paths = graph.branch_paths()
    if not raw_paths:
        losses.append({"feature": "empty_conversation", "disposition": "no_writeable_native_turns"})
        return sessions, losses

    timestamp_fallback = datetime.now(UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")
    resolved_cwd = str(Path(cwd).expanduser().resolve())
    model_name = str(graph.metadata.get("model") or "unknown")
    total_merged = 0

    for branch_index, source_path in enumerate(raw_paths, 1):
        turns, prepended_opener, omitted = _native_rich_turns_with_losses(source_path)
        losses.extend(omitted)
        merged = sum(max(0, len(t["source_node_ids"]) - 1) for t in turns)
        total_merged += merged
        session_id = str(uuid.uuid4())
        records: list[dict[str, Any]] = []
        parent_uuid: str | None = None
        flat_source_ids: list[str] = []

        for turn in turns:
            record_uuid = str(uuid.uuid4())
            timestamp = _timestamp(turn["timestamp"]) or timestamp_fallback
            blocks = turn["blocks"]
            joined_text = "\n\n".join(str(b.get("text") or b.get("thinking") or "") for b in blocks if isinstance(b, dict) and (b.get("type") in {"text", "thinking"}))
            flat_source_ids.extend(turn["source_node_ids"])
            common: dict[str, Any] = {
                "parentUuid": parent_uuid,
                "isSidechain": False,
                "userType": "external",
                "cwd": resolved_cwd,
                "sessionId": session_id,
                "version": version,
                "gitBranch": str(graph.metadata.get("git_branch") or ""),
                "uuid": record_uuid,
                "timestamp": timestamp,
            }
            if turn["role"] == "user":
                content: Any = joined_text if all(b.get("type") == "text" for b in blocks if isinstance(b, dict)) else blocks
                common.update({"type": "user", "message": {"role": "user", "content": content}})
            else:
                node_usage = turn["usage"] or {}
                common.update(
                    {
                        "type": "assistant",
                        "message": {
                            "id": f"msg_nexus_{uuid.uuid4().hex}",
                            "type": "message",
                            "role": "assistant",
                            "model": model_name,
                            "content": blocks,
                            "stop_reason": _stop_reason(blocks),
                            "stop_sequence": None,
                            "usage": {
                                "input_tokens": int(node_usage.get("input_tokens") or 0),
                                "cache_creation_input_tokens": int(node_usage.get("cache_creation_input_tokens") or 0),
                                "cache_read_input_tokens": int(node_usage.get("cache_read_input_tokens") or 0),
                                "output_tokens": int(node_usage.get("output_tokens") or 0),
                            },
                        },
                    }
                )
            records.append(common)
            parent_uuid = record_uuid

        title = graph.title or f"Imported {graph.source_format} {graph.source_id}"
        if len(raw_paths) > 1:
            title = f"{title} [branch {branch_index}]"
        records.append({"type": "custom-title", "customTitle": title, "sessionId": session_id})
        sessions.append(
            {
                "session_id": session_id,
                "branch_index": branch_index,
                "title": title,
                "cwd": resolved_cwd,
                "source_node_ids": flat_source_ids,
                "merged_consecutive_turns": merged,
                "prepended_user_opener": prepended_opener,
                "records": records,
            }
        )

    if total_merged:
        losses.append(
            {
                "feature": "consecutive_same_role_coalescing",
                "disposition": f"merged {total_merged} consecutive same-role turn(s) for strict user/assistant API alternation; exact per-turn splits kept in portable.json",
            }
        )
    for node in graph.nodes:
        if has_non_text_content(node.content) and node.role not in {"tool_call", "tool_result", "tool"}:
            losses.append({"source_node_id": node.node_id, "feature": "typed_content_blocks_or_attachments", "disposition": "supported blocks projected natively; original preserved in portable.json"})
    if len(raw_paths) > 1:
        losses.append(
            {
                "feature": "branch_topology",
                "disposition": "one_native_session_per_leaf_path; exact graph retained in portable.json",
            }
        )
    if any(str(graph.metadata.get(k) or "").strip() for k in ("section_name", "section_id", "group_title", "group_id")):
        sec_loss = LossItem(
            feature="sidebar_section_group",
            disposition="archived_sidecar_only",
            source_id=graph.source_id,
            target_capability="claude-code:native_sections=False",
            reason="Claude Code CLI does not support native sidebar section groups; section membership preserved in portable.json hierarchy.",
        ).to_dict()
        sec_loss["count"] = 1
        losses.append(sec_loss)
    return sessions, losses


def encode_jsonl(records: list[dict[str, Any]]) -> bytes:
    return ("".join(json.dumps(record, ensure_ascii=False, separators=(",", ":")) + "\n" for record in records)).encode("utf-8")


def _timestamp(value: Any) -> str | None:
    if isinstance(value, str) and value:
        return value
    if isinstance(value, (int, float)) and not isinstance(value, bool):
        try:
            return datetime.fromtimestamp(float(value), UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")
        except (OverflowError, OSError, ValueError):
            return None
    return None
