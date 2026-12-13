"""Pure-stdlib Native Antigravity 2.x Storage Engine for Nexus Memory Migrate.

Mirrors `crates/nexus-core/src/antigravity_native.rs` with zero external dependencies:
- Protobuf wire encoder & decoder for `steps` (`step_type = 14` UserInput, `15` PlannerResponse),
  `trajectory_metadata_blob`, and `conversation_summaries.raw_summary`.
- Native reader for `~/.gemini/antigravity/conversations/<uuid>.db`.
- Native 5-component writer for offline migration apply:
  1. `<gemini_home>/config/projects/<project_uuid>.json` (+ `app_storage.json` `projectsOrder`)
  2. `<ag_root>/conversations/<conv_uuid>.db` (SQLite WAL with protobuf steps)
  3. `<ag_root>/conversation_summaries.db` (non-NULL `raw_summary` BLOB + `conversations_fts`,
     with active-run safety guard refusing overwrite when `CASCADE_RUN_STATUS_RUNNING`)
  4. `<ag_root>/annotations/<conv_uuid>.pbtxt`
  5. `<ag_root>/brain/<conv_uuid>/.system_generated/logs/transcript.jsonl` + `metadata.json`
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import sqlite3
import sys
import urllib.parse
import uuid
from collections.abc import Iterator
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from .security import (
    assert_not_live_t3_userdata_path,
    atomic_write_bytes,
    atomic_write_json,
    ensure_private_dir,
    get_real_user_home_dirs,
    safe_expanduser,
    sqlite_readonly_uri,
)


# ── Zero-Dependency Protobuf Wire Codec ──────────────────────────────────────


def encode_varint(v: int) -> bytes:
    if v < 0:
        v &= (1 << 64) - 1
    out = bytearray()
    while True:
        b = v & 0x7F
        v >>= 7
        if v:
            b |= 0x80
        out.append(b)
        if not v:
            break
    return bytes(out)


def encode_field_varint(field: int, v: int) -> bytes:
    return encode_varint(field << 3) + encode_varint(v)


def encode_field_bytes(field: int, data: bytes) -> bytes:
    return encode_varint((field << 3) | 2) + encode_varint(len(data)) + data


def encode_field_str(field: int, s: str) -> bytes:
    return encode_field_bytes(field, s.encode("utf-8"))


def encode_timestamp_ms(ms: int) -> bytes:
    clamped = max(0, int(ms))
    secs = clamped // 1000
    nanos = (clamped % 1000) * 1_000_000
    out = encode_field_varint(1, secs)
    if nanos:
        out += encode_field_varint(2, nanos)
    return out


def decode_pb_fields(data: bytes) -> list[tuple[int, str, Any]]:
    return [(field, kind, value) for field, kind, value, _, _ in _pb_fields_with_offsets(data)]


def _pb_fields_with_offsets(data: bytes) -> Iterator[tuple[int, str, Any, int, int]]:
    i = 0
    n = len(data)
    while i < n:
        start = i
        key, i = _read_varint(data, i)
        field = key >> 3
        wtype = key & 7
        if field == 0:
            raise ValueError("invalid protobuf field 0")
        if wtype == 0:
            v, i = _read_varint(data, i)
            kind, value = "varint", v
        elif wtype == 1:
            if i + 8 > n:
                raise ValueError("truncated fixed64")
            kind, value = "fixed64", int.from_bytes(data[i : i + 8], "little")
            i += 8
        elif wtype == 2:
            ln, i = _read_varint(data, i)
            if i + ln > n:
                raise ValueError("truncated bytes")
            kind, value = "bytes", data[i : i + ln]
            i += ln
        elif wtype == 5:
            if i + 4 > n:
                raise ValueError("truncated fixed32")
            kind, value = "fixed32", int.from_bytes(data[i : i + 4], "little")
            i += 4
        else:
            raise ValueError(f"unsupported wire type {wtype}")
        yield field, kind, value, start, i


def _read_varint(data: bytes, i: int) -> tuple[int, int]:
    val = 0
    shift = 0
    n = len(data)
    while i < n:
        b = data[i]
        i += 1
        val |= (b & 0x7F) << shift
        if not (b & 0x80):
            return val, i
        shift += 7
        if shift >= 64:
            raise ValueError("varint overflow")
    raise ValueError("truncated varint")


def _pb_first_str(fields: list[tuple[int, str, Any]], target: int) -> str | None:
    for f, kind, val in fields:
        if f == target and kind == "bytes":
            try:
                s = val.decode("utf-8")
                if s.strip():
                    return s
            except UnicodeDecodeError:
                pass
    return None


def _pb_first_bytes(fields: list[tuple[int, str, Any]], target: int) -> bytes | None:
    for f, kind, val in fields:
        if f == target and kind == "bytes":
            return val
    return None


def _pb_all_bytes(fields: list[tuple[int, str, Any]], target: int) -> list[bytes]:
    return [val for field, kind, val in fields if field == target and kind == "bytes"]


def _pb_first_raw_str(fields: list[tuple[int, str, Any]], target: int) -> str | None:
    """Return a string field without treating whitespace-only values as absent."""
    for field, kind, val in fields:
        if field == target and kind == "bytes":
            try:
                return val.decode("utf-8")
            except UnicodeDecodeError:
                return None
    return None


def _pb_first_varint(fields: list[tuple[int, str, Any]], target: int) -> int | None:
    for field, kind, val in fields:
        if field == target and kind == "varint":
            return int(val)
    return None


def _pb_best_str(fields: list[tuple[int, str, Any]], *targets: int) -> str | None:
    values = [_pb_first_raw_str(fields, target) for target in targets]
    values = [value for value in values if value and value.strip()]
    return max(values, key=len) if values else None


def _pb_decode_timestamp_ms(blob: bytes) -> int | None:
    try:
        fields = decode_pb_fields(blob)
    except ValueError:
        return None
    secs = 0
    nanos = 0
    for f, kind, val in fields:
        if kind == "varint":
            if f == 1:
                secs = int(val)
            elif f == 2:
                nanos = int(val)
    if secs <= 0:
        return None
    return secs * 1000 + (nanos // 1_000_000)


# ── Helpers ──────────────────────────────────────────────────────────────────


def deterministic_uuid_v4(seed: str) -> str:
    digest = bytearray(hashlib.sha256(seed.encode("utf-8")).digest()[:16])
    digest[6] = (digest[6] & 0x0F) | 0x40
    digest[8] = (digest[8] & 0x3F) | 0x80
    return str(uuid.UUID(bytes=bytes(digest)))


def encode_antigravity_file_uri(path_str: str) -> str:
    if path_str.startswith("file://"):
        return path_str
    norm = path_str.replace("\\", "/")
    if not norm.startswith("/"):
        norm = "/" + norm
    return "file://" + urllib.parse.quote(norm, safe="/-_.~:")


def decode_antigravity_file_uri(uri: str) -> str | None:
    s = uri.strip()
    if not s.startswith("file://"):
        return None
    decoded = urllib.parse.unquote(s[len("file://") :])
    if len(decoded) >= 3 and decoded[0] == "/" and decoded[1].isalpha() and decoded[2] == ":":
        decoded = decoded[1:]
    if not decoded or decoded in ("/", "\\"):
        return None
    return str(Path(decoded))


def epoch_ms_to_antigravity_sqlite_ts(ms: int) -> str:
    dt = datetime.fromtimestamp(max(0, ms) / 1000.0, tz=UTC)
    return dt.strftime("%Y-%m-%d %H:%M:%S.%f+00:00")


def iso_to_epoch_ms(ts_str: str | None, fallback_ms: int) -> int:
    if not ts_str or not isinstance(ts_str, str):
        return fallback_ms
    try:
        dt = datetime.fromisoformat(ts_str.replace("Z", "+00:00"))
        if dt.tzinfo is None:
            dt = dt.replace(tzinfo=UTC)
        return int(dt.timestamp() * 1000)
    except ValueError:
        return fallback_ms


# ── Protobuf Message Builders ────────────────────────────────────────────────


def encode_workspace_info_pb(folder_uri: str) -> bytes:
    return encode_field_str(1, folder_uri)


def encode_trajectory_metadata_blob(conv_id: str, folder_uri: str, project_id: str, created_ms: int) -> bytes:
    out = bytearray()
    if folder_uri:
        out += encode_field_bytes(1, encode_workspace_info_pb(folder_uri))
    out += encode_field_bytes(2, encode_timestamp_ms(created_ms))
    out += encode_field_str(6, conv_id)
    if folder_uri:
        out += encode_field_str(7, folder_uri)
    if project_id:
        out += encode_field_str(18, project_id)
    return bytes(out)


def _encode_step_meta_pb(step_uuid: str, ts_ms: int, source_code: int, *, tool_name: str | None = None) -> bytes:
    ts_pb = encode_timestamp_ms(ts_ms)
    out = bytearray()
    out += encode_field_bytes(1, ts_pb)
    out += encode_field_varint(3, source_code)
    out += encode_field_bytes(6, ts_pb)
    out += encode_field_bytes(7, ts_pb)
    out += encode_field_bytes(8, ts_pb)
    out += encode_field_str(12, step_uuid)
    out += encode_field_bytes(32, ts_pb)
    if tool_name is not None:
        low = tool_name.strip().lower()
        out += encode_field_varint(38, 3 if (low.startswith("mcp_") or "mcp" in low) else 1)
    return bytes(out)


def encode_user_step_blobs(text: str, step_uuid: str, ts_ms: int) -> tuple[bytes, bytes]:
    meta = _encode_step_meta_pb(step_uuid, ts_ms, 4)
    item_msg = encode_field_str(1, text)
    user_input = encode_field_str(2, text) + encode_field_bytes(3, item_msg)
    payload = (
        encode_field_varint(1, 14)
        + encode_field_varint(4, 3)
        + encode_field_bytes(5, meta)
        + encode_field_bytes(19, user_input)
    )
    return meta, payload


def encode_planner_step_blobs(text: str, step_uuid: str, ts_ms: int) -> tuple[bytes, bytes]:
    meta = _encode_step_meta_pb(step_uuid, ts_ms, 2)
    planner = encode_field_str(1, text) + encode_field_str(8, text) + encode_field_varint(12, 2)
    payload = (
        encode_field_varint(1, 15)
        + encode_field_varint(4, 3)
        + encode_field_bytes(5, meta)
        + encode_field_bytes(20, planner)
    )
    return meta, payload


def encode_planner_step_blobs_rich(
    text: str,
    *,
    thinking: str | None = None,
    tool_calls: list[dict[str, Any]] | None = None,
    message_id: str | None = None,
    phase: str | int = "final_answer",
    step_uuid: str,
    ts_ms: int,
) -> tuple[bytes, bytes]:
    """Encode the Antigravity 2.x f20 planner response without losing rich fields."""
    meta = _encode_step_meta_pb(step_uuid, ts_ms, 2)
    planner = bytearray()
    if text:
        planner += encode_field_str(1, text) + encode_field_str(8, text)
    if thinking:
        planner += encode_field_str(3, thinking)
    if message_id:
        planner += encode_field_str(6, message_id)
    for call in tool_calls or []:
        tc = bytearray()
        if call.get("call_id") or call.get("id"):
            tc += encode_field_str(1, str(call.get("call_id") or call.get("id")))
        if call.get("tool_name") or call.get("name"):
            tc += encode_field_str(2, str(call.get("tool_name") or call.get("name")))
        args = call.get("arguments_json", call.get("arguments", call.get("input", {})))
        if not isinstance(args, str):
            args = json.dumps(args, ensure_ascii=False, separators=(",", ":"))
        tc += encode_field_str(3, args)
        planner += encode_field_bytes(7, bytes(tc))
    if thinking:
        planner += encode_field_bytes(11, encode_field_varint(1, 1))
    phase_code = 1 if phase in {1, "1", "commentary"} else 2
    planner += encode_field_varint(12, phase_code)
    payload = encode_field_varint(1, 15) + encode_field_varint(4, 3) + encode_field_bytes(5, meta) + encode_field_bytes(20, bytes(planner))
    return meta, payload


def encode_generic_tool_step_blobs(
    tool: dict[str, Any], *, step_uuid: str, ts_ms: int, fallback_folder_uri: str = ""
) -> tuple[int, bytes, bytes]:
    """Encode a native step_type=132 tool card, including terminal Any metadata."""
    name = str(tool.get("tool_name") or tool.get("name") or "tool")
    call_id = str(tool.get("call_id") or tool.get("id") or "")
    args = tool.get("arguments_json", tool.get("arguments", tool.get("input", {})))
    if not isinstance(args, str):
        args = json.dumps(args, ensure_ascii=False, separators=(",", ":"))
    output = str(tool.get("output") or tool.get("text") or "")
    command = str(tool.get("command") or _command_from_args(args) or "")
    cwd = str(tool.get("cwd") or "")
    exit_code = int(tool.get("exit_code") if tool.get("exit_code") is not None else (1 if tool.get("is_error") else 0))
    status = 7 if bool(tool.get("is_error")) or exit_code != 0 else 3
    meta = _encode_step_meta_pb(step_uuid, ts_ms, 2, tool_name=name)
    tc = encode_field_str(1, call_id) + encode_field_str(2, name) + encode_field_str(3, args)
    # metadata.f4 is the native ToolCall envelope.
    meta += encode_field_bytes(4, tc)
    verb, icon, category = _infer_tool_display(name)
    verb = str(tool.get("verb") or verb)
    icon = str(tool.get("icon") or icon)
    category = str(tool.get("category") or category)
    summary = str(tool.get("summary") or command or name)
    f3 = encode_field_str(5, verb) + encode_field_str(6, icon) + encode_field_str(7, category)
    f3 += encode_field_bytes(9, encode_field_str(1, summary[:240]))
    shell = bool(command) or name.strip().lower() in {"run_command", "bash", "shell", "shell_command", "exec_command", "commandexecution", "command_execution", "execute_command", "terminal"}
    if shell:
        cwd_uri = encode_antigravity_file_uri(cwd) if cwd else fallback_folder_uri
        terminal = encode_field_str(1, command or name)
        if cwd_uri:
            terminal += encode_field_str(2, cwd_uri)
        terminal += encode_field_varint(3, max(0, exit_code))
        if output:
            terminal += encode_field_str(4, output)
        f10 = encode_field_bytes(3, terminal)
        rc_inner = encode_field_str(5, "zsh") + encode_field_str(6, command or name)
        f2_any = encode_field_str(1, "type.googleapis.com/exa.cortex.core.tools.RunCommand") + encode_field_bytes(2, rc_inner)
    else:
        pretty = args
        try:
            pretty = json.dumps(json.loads(args), ensure_ascii=False, indent=2)
        except (TypeError, json.JSONDecodeError):
            pass
        md = ""
        if pretty.strip() and pretty.strip() != "{}":
            md = "**Arguments**\n```json\n" + pretty + "\n```"
        if output:
            md += ("\n\n" if md else "") + "**Result**\n```\n" + output + "\n```"
        if not md:
            md = f"`{name}` completed"
        f10 = encode_field_str(1, md)
        f2_any = None
    f3 += encode_field_bytes(10, f10)
    f2 = (encode_field_str(1, output) if output else b"") + encode_field_bytes(3, f3)
    if f2_any:
        f2 += encode_field_bytes(6, f2_any)
    f140 = b""
    try:
        arg_obj = json.loads(args)
        if isinstance(arg_obj, dict):
            for key, value in list(arg_obj.items())[:12]:
                value_s = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, separators=(",", ":"))
                f140 += encode_field_bytes(1, encode_field_str(1, str(key)) + encode_field_str(2, str(value_s)[:4096]))
    except (TypeError, json.JSONDecodeError):
        pass
    f140 += encode_field_bytes(2, f2)
    payload = encode_field_varint(1, 132) + encode_field_varint(4, status) + encode_field_bytes(5, meta) + encode_field_bytes(140, f140)
    return status, meta, payload


def encode_raw_summary_blob(
    *,
    title: str,
    step_count: int,
    created_ms: int,
    last_mod_ms: int,
    last_user_ms: int,
    last_user_idx: int,
    traj_id: str,
    folder_uri: str,
    traj_meta_blob: bytes,
) -> bytes:
    out = bytearray()
    out += encode_field_str(1, title)
    out += encode_field_varint(2, max(0, step_count))
    out += encode_field_bytes(3, encode_timestamp_ms(last_mod_ms))
    out += encode_field_str(4, traj_id)
    out += encode_field_varint(5, 1)  # CASCADE_RUN_STATUS_IDLE
    out += encode_field_bytes(7, encode_timestamp_ms(created_ms))
    if folder_uri:
        out += encode_field_bytes(9, encode_workspace_info_pb(folder_uri))
    out += encode_field_bytes(10, encode_timestamp_ms(last_user_ms))
    ann = encode_field_str(1, title) + encode_field_bytes(7, encode_timestamp_ms(last_mod_ms))
    out += encode_field_bytes(15, ann)
    if last_user_idx >= 0:
        out += encode_field_varint(16, last_user_idx)
    if traj_meta_blob:
        out += encode_field_bytes(17, traj_meta_blob)
    out += encode_field_varint(22, 4)
    out += encode_field_varint(28, 4)
    return bytes(out)


# ── Native Reader: `conversations/<uuid>.db` ─────────────────────────────────


def _parse_markdown_tool_card(md: str) -> tuple[str | None, str]:
    args: str | None = None
    result = md
    marker = "**Arguments**"
    if marker in md:
        after = md.split(marker, 1)[1]
        start = after.find("```")
        if start >= 0:
            body = after[start + 3 :]
            if body.startswith("json"):
                body = body[4:]
            body = body.lstrip("\r\n")
            end = body.find("\n```")
            args = body[:end].strip() if end >= 0 else body.strip().rstrip("`")
    marker = "**Result**"
    if marker in md:
        after = md.split(marker, 1)[1]
        start = after.find("```")
        if start >= 0:
            body = after[start + 3 :]
            if body.startswith("text"):
                body = body[4:]
            body = body.lstrip("\r\n")
            end = body.rfind("\n```")
            result = body[:end] if end >= 0 else body.rstrip("`")
    return args, result


def _command_from_args(args_json: str) -> str | None:
    try:
        value = json.loads(args_json)
    except (TypeError, json.JSONDecodeError):
        return None
    if isinstance(value, dict):
        for key in ("CommandLine", "command", "cmd", "script"):
            if isinstance(value.get(key), str) and value[key].strip():
                return value[key]
    return None


def _infer_tool_display(tool_name: str) -> tuple[str, str, str]:
    low = tool_name.strip().lower()
    if low in {"run_command", "bash", "shell", "shell_command", "exec_command", "commandexecution", "command_execution", "execute_command", "terminal"}:
        return "Ran", "terminal", "terminal"
    if any(k in low for k in ("edit", "patch", "replace")):
        return "Edited", "edit_document", "files"
    if any(k in low for k in ("write", "create")):
        return "Created", "edit", "edits"
    if any(k in low for k in ("read", "view", "cat")):
        return "Analyzed", "description", "files"
    if any(k in low for k in ("search", "grep", "find", "glob")):
        return "Searched", "travel_explore", "actions"
    if "mcp" in low:
        return "MCP", "extension", "actions"
    return "Executed", "build", "actions"


def _decode_antigravity_steps(conn: sqlite3.Connection, fallback_ms: int) -> list[dict[str, Any]]:
    """Decode all rich Antigravity step records in their native chronological order.

    Enforces the streaming watermark barrier: stops immediately at any in-flight/streaming
    step (`status` in `{0, 1, 2, 8, 9, 11}`) so half-written Markdown fragments are never
    migrated, accepts completed/compacted/error steps (`{3, 5, 7}`), and skips aborted steps
    (`{4, 6, 12}`).
    """
    out: list[dict[str, Any]] = []
    emitted_calls: set[str] = set()
    cols = {r[1] for r in conn.execute("PRAGMA table_info(steps)").fetchall()}
    has_err_col = "error_details" in cols
    select_sql = (
        "SELECT idx, step_type, status, metadata, error_details, step_payload FROM steps ORDER BY idx ASC"
        if has_err_col
        else "SELECT idx, step_type, status, metadata, NULL, step_payload FROM steps ORDER BY idx ASC"
    )
    rows = conn.execute(select_sql)
    for idx, step_type, row_status, mblob, err_blob, pblob in rows:
        top = None
        if isinstance(pblob, (bytes, bytearray)):
            try:
                top = decode_pb_fields(bytes(pblob))
            except ValueError:
                top = None
        top_status = int(_pb_first_varint(top, 4) or 0) if top is not None else 0
        row_st = int(row_status or 0)
        eff_status = row_st if row_st > 0 else top_status
        # Streaming barrier: halt immediately on in-flight non-terminal steps!
        if eff_status in {0, 1, 2, 8, 9, 11} or top_status in {1, 2, 8, 9, 11}:
            break
        # Skip aborted/invalid NON-tool steps cleanly; for step_type=132 fall through so
        # its paired ToolResult (is_error=True) is still emitted for the planner's ChatToolCall.
        if eff_status in {4, 6, 12} and step_type != 132:
            continue
        if step_type not in {14, 15, 132} or top is None:
            continue
        raw_meta = bytes(mblob) if isinstance(mblob, (bytes, bytearray)) else _pb_first_bytes(top, 5)
        ts_ms = fallback_ms
        if raw_meta:
            try:
                mfields = decode_pb_fields(raw_meta)
                ts_ms = _pb_decode_timestamp_ms(_pb_first_bytes(mfields, 1) or b"") or fallback_ms
            except ValueError:
                pass
        ts_iso = datetime.fromtimestamp(ts_ms / 1000.0, tz=UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")

        def add(role: str, text: str, *, event_type: str | None = None, **extra: Any) -> None:
            if text is None or (not text.strip() and role not in {"tool_call", "tool_result"}):
                return
            rec: dict[str, Any] = {"idx": idx, "role": role, "text": text, "timestamp": ts_iso}
            if event_type:
                rec["event_type"] = event_type
            rec.update(extra)
            out.append(rec)

        if step_type == 14:
            ui_b = _pb_first_bytes(top, 19)
            if not ui_b:
                continue
            try:
                ui_f = decode_pb_fields(ui_b)
            except ValueError:
                continue
            # f19.f2 is the complete prompt in current Antigravity. Older 2.x
            # stores split it over repeated f19.f3.f1 messages.
            text = _pb_first_raw_str(ui_f, 2)
            if not text:
                parts: list[str] = []
                for part_b in _pb_all_bytes(ui_f, 3):
                    try:
                        part = _pb_first_raw_str(decode_pb_fields(part_b), 1)
                    except ValueError:
                        part = None
                    if part:
                        parts.append(part)
                text = "".join(parts)
            if text and text.strip():
                add("user", text.strip(), event_type="message")
        elif step_type == 15:
            pr_b = _pb_first_bytes(top, 20)
            if not pr_b:
                continue
            try:
                pr = decode_pb_fields(pr_b)
            except ValueError:
                continue
            thinking = _pb_first_raw_str(pr, 3)
            if thinking and thinking.strip():
                add("thinking", thinking.strip(), event_type="thinking", phase=None)
            text = _pb_best_str(pr, 1, 8)
            phase_code = _pb_first_varint(pr, 12)
            phase = "commentary" if phase_code == 1 else "final_answer"
            if text and text.strip():
                add("assistant", text.rstrip(), event_type="message", phase=phase)
            for tc_b in _pb_all_bytes(pr, 7):
                try:
                    tc = decode_pb_fields(tc_b)
                except ValueError:
                    continue
                call_id = _pb_first_str(tc, 1) or f"ag-call-{idx}-{len(out)}"
                tool_name = _pb_first_str(tc, 2) or "tool"
                args = _pb_first_raw_str(tc, 3) or "{}"
                emitted_calls.add(call_id)
                add("tool_call", f"tool:{tool_name}", event_type="tool_use", content={"call_id": call_id, "name": tool_name, "arguments": args}, call_id=call_id, tool_name=tool_name, arguments_json=args, command=_command_from_args(args))
        else:
            call_id = tool_name = args_json = None
            if raw_meta:
                try:
                    mf = decode_pb_fields(raw_meta)
                    tc_b = _pb_first_bytes(mf, 4)
                    if tc_b:
                        tc = decode_pb_fields(tc_b)
                        call_id, tool_name, args_json = _pb_first_str(tc, 1), _pb_first_str(tc, 2), _pb_first_raw_str(tc, 3)
                except ValueError:
                    pass
            kv: dict[str, str] = {}
            raw_output = verb = icon = category = summary = command = cwd = card_output = None
            exit_code: int | None = None
            f140_b = _pb_first_bytes(top, 140)
            if f140_b:
                try:
                    f140 = decode_pb_fields(f140_b)
                    for kv_b in _pb_all_bytes(f140, 1):
                        try:
                            kf = decode_pb_fields(kv_b)
                            k, v = _pb_first_str(kf, 1), _pb_first_raw_str(kf, 2)
                            if k and v is not None:
                                kv[k] = v
                        except ValueError:
                            continue
                    f2_b = _pb_first_bytes(f140, 2)
                    if f2_b:
                        f2 = decode_pb_fields(f2_b)
                        raw_output = _pb_first_raw_str(f2, 1)
                        f3_b = _pb_first_bytes(f2, 3)
                        if f3_b:
                            f3 = decode_pb_fields(f3_b)
                            verb, icon, category = _pb_first_str(f3, 5), _pb_first_str(f3, 6), _pb_first_str(f3, 7)
                            for f9_b in _pb_all_bytes(f3, 9):
                                try:
                                    f9 = decode_pb_fields(f9_b)
                                    summary = summary or _pb_first_str(f9, 1)
                                except ValueError:
                                    pass
                            f10_b = _pb_first_bytes(f3, 10)
                            if f10_b:
                                f10 = decode_pb_fields(f10_b)
                                term_b = _pb_first_bytes(f10, 3)
                                if term_b:
                                    term = decode_pb_fields(term_b)
                                    command, cwd, exit_code, card_output = _pb_first_raw_str(term, 1), _pb_first_raw_str(term, 2), _pb_first_varint(term, 3), _pb_first_raw_str(term, 4)
                                    if cwd:
                                        cwd = decode_antigravity_file_uri(cwd) or cwd
                                else:
                                    md = _pb_first_raw_str(f10, 1)
                                    if md:
                                        md_args, card_output = _parse_markdown_tool_card(md)
                                        args_json = args_json or md_args
                except ValueError:
                    pass
            tool_name = tool_name or "tool"
            call_id = call_id or f"ag-tool-{idx}"
            if not args_json:
                args_json = json.dumps(kv, ensure_ascii=False) if kv else (json.dumps({"CommandLine": command, "cwd": cwd}, ensure_ascii=False) if command else json.dumps({"target": summary}, ensure_ascii=False) if summary else "{}")
            command = command or _command_from_args(args_json)
            err_fallback = None
            raw_err_b = bytes(err_blob) if isinstance(err_blob, (bytes, bytearray)) else _pb_first_bytes(top, 31)
            if raw_err_b:
                try:
                    ef = decode_pb_fields(raw_err_b)
                    err_fallback = _pb_first_raw_str(ef, 2) or _pb_first_raw_str(ef, 1) or _pb_first_raw_str(ef, 3)
                except ValueError:
                    pass
            status_err_label = {
                4: "[Tool step invalid]",
                6: "[Tool step canceled]",
                12: "[Tool step interrupted]",
            }.get(eff_status)
            output = (
                card_output
                if card_output is not None and card_output != ""
                else (raw_output or err_fallback or status_err_label or summary or "")
            )
            is_error = eff_status in {4, 6, 7, 12} or top_status == 7 or bool(exit_code and exit_code != 0)
            if call_id not in emitted_calls:
                emitted_calls.add(call_id)
                add("tool_call", f"tool:{tool_name}", event_type="tool_use", content={"call_id": call_id, "name": tool_name, "arguments": args_json}, call_id=call_id, tool_name=tool_name, arguments_json=args_json, command=command, cwd=cwd, summary=summary, verb=verb, icon=icon, category=category)
            add("tool_result", output, event_type="tool_result", content={"call_id": call_id, "tool_name": tool_name, "output": output, "exit_code": exit_code, "is_error": is_error}, call_id=call_id, tool_name=tool_name, command=command, cwd=cwd, exit_code=exit_code, is_error=is_error, summary=summary, verb=verb, icon=icon, category=category)
    return out


def read_antigravity_conv_db_steps(conv_db_path: Path, *, fallback_ms: int | None = None) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    """Read rich step events from an Antigravity 2.x conversation database."""
    steps: list[dict[str, Any]] = []
    meta: dict[str, Any] = {}
    if not conv_db_path.is_file():
        return steps, meta
    fallback_ms = fallback_ms or int(datetime.now(UTC).timestamp() * 1000)
    conn = sqlite3.connect(sqlite_readonly_uri(conv_db_path), uri=True, timeout=2.0)
    try:
        has_steps = conn.execute(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='steps'"
        ).fetchone()
        if not has_steps:
            return steps, meta
        # Decode trajectory_metadata_blob if present
        try:
            tmb = conn.execute("SELECT data FROM trajectory_metadata_blob LIMIT 1").fetchone()
            if tmb and isinstance(tmb[0], (bytes, bytearray)):
                tfields = decode_pb_fields(bytes(tmb[0]))
                ws_uri = _pb_first_str(tfields, 7)
                if not ws_uri:
                    ws_b = _pb_first_bytes(tfields, 1)
                    if ws_b:
                        ws_uri = _pb_first_str(decode_pb_fields(ws_b), 1)
                if ws_uri:
                    decoded_ws = decode_antigravity_file_uri(ws_uri)
                    if decoded_ws:
                        meta["workspace"] = decoded_ws
                pid = _pb_first_str(tfields, 18)
                if pid:
                    meta["project_id"] = pid
                cid = _pb_first_str(tfields, 6)
                if cid:
                    meta["conversation_id"] = cid
        except (sqlite3.Error, ValueError):
            pass

        steps = _decode_antigravity_steps(conn, fallback_ms)
    finally:
        conn.close()
    if conv_db_path.parent.name == "conversations":
        groups = read_antigravity_conversation_groups(conv_db_path.parent.parent)
        cid = meta.get("conversation_id") or conv_db_path.stem
        for gid, group in groups.items():
            ids = group.get("conversationIds")
            if isinstance(ids, list) and cid in ids:
                meta["section_id"] = meta["group_id"] = gid
                name = str(group.get("name") or "").strip()
                if name and not _is_uuid_like(name):
                    meta["section_name"] = name
                break
    return steps, meta


def read_antigravity_conv_db_turns(conv_db_path: Path) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    """Compatibility reader returning only user/assistant turn events."""
    steps, meta = read_antigravity_conv_db_steps(conv_db_path)
    return [s for s in steps if s.get("role") in {"user", "assistant"}], meta


# ── Native 5-Component Writer for Apply ──────────────────────────────────────


def _is_uuid_like(val: str) -> bool:
    return bool(re.fullmatch(r"[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}", val.strip(), re.I))


def _parse_pbtxt_fields(raw: str) -> list[tuple[str, str]]:
    """Return top-level names and raw values, including quotes or braces."""
    fields = []
    pattern = re.compile(r"[A-Za-z_]\w*\s*:\s*")
    pos = 0
    while pos < len(raw):
        match = pattern.search(raw, pos)
        if not match:
            break
        name = match.group().partition(":")[0].strip()
        start = pos = match.end()
        depth = 0
        quoted = False
        while pos < len(raw):
            char = raw[pos]
            if quoted and char == "\\":
                pos += 2
                continue
            if char == '"':
                quoted = not quoted
            elif not quoted:
                if char == "{":
                    depth += 1
                elif char == "}":
                    depth -= 1
                elif not depth and (char.isspace() or char in ",;"):
                    break
            pos += 1
            if not quoted and not depth and char in ('"', '}'):
                break
        if pos > start:
            fields.append((name, raw[start:pos]))
    return fields


def _agyhub_entries(data: bytes) -> Iterator[tuple[str | None, bytes | None, int, int]]:
    for field, kind, value, start, end in _pb_fields_with_offsets(data):
        if field == 1 and kind == "bytes":
            try:
                entry = decode_pb_fields(value)
            except ValueError:
                continue  # Keep opaque entries intact during replacement.
            yield _pb_first_str(entry, 1), _pb_first_bytes(entry, 2), start, end


def read_agyhub_summaries_proto(ag_root: Path) -> dict[str, bytes]:
    path = ag_root / "agyhub_summaries_proto.pb"
    if not path.is_file():
        return {}
    try:
        return {cid: blob for cid, blob, _, _ in _agyhub_entries(path.read_bytes()) if cid and blob is not None}
    except ValueError:
        return {}


def upsert_agyhub_summaries_proto(ag_root: Path, conv_id: str, raw_summary_blob: bytes) -> bool:
    ag_root = safe_expanduser(ag_root)
    assert_not_live_t3_userdata_path(ag_root)
    path = ag_root / "agyhub_summaries_proto.pb"
    if not path.is_file() or not raw_summary_blob:
        return False
    data = path.read_bytes()
    out = bytearray()
    cursor = 0
    try:
        for cid, _, start, end in _agyhub_entries(data):
            if cid == conv_id:
                out.extend(data[cursor:start])
                cursor = end
    except ValueError:
        return False
    out.extend(data[cursor:])
    entry = encode_field_str(1, conv_id) + encode_field_bytes(2, raw_summary_blob)
    out.extend(encode_field_bytes(1, entry))
    atomic_write_bytes(path, bytes(out), mode=0o600)
    return True


def _group_config(ag_root: Path) -> tuple[dict[str, Any], dict[str, Any]]:
    if ag_root.parent.name != ".gemini":
        return {}, {}
    path = ag_root.parent / "config" / "config.json"
    config = json.loads(path.read_text(encoding="utf-8-sig")) if path.is_file() else {}
    if not isinstance(config, dict) or not isinstance(config.setdefault("conversationGroups", {}), dict):
        raise ValueError("invalid Antigravity conversationGroups config")
    groups = config["conversationGroups"].setdefault("groups", {})
    if not isinstance(groups, dict):
        raise ValueError("invalid Antigravity groups map")
    return config, groups


def read_antigravity_conversation_groups(ag_root: Path) -> dict[str, dict[str, Any]]:
    try:
        _, groups = _group_config(ag_root)
    except (OSError, ValueError):
        return {}
    return {gid: group for gid, group in groups.items() if isinstance(group, dict)}


def _safe_group_sort_order(group_obj: dict[str, Any]) -> int:
    raw = group_obj.get("sortOrder", -1)
    if raw is None or isinstance(raw, bool):
        return -1
    try:
        return int(raw)
    except (TypeError, ValueError):
        return -1


def _upsert_antigravity_conversation_group_with_name(
    ag_root: Path, conv_id: str, *, group_id: str = "", section_name: str = ""
) -> tuple[str, str, bool]:
    ag_root = safe_expanduser(ag_root)
    assert_not_live_t3_userdata_path(ag_root)
    group_id = (group_id or "").strip()
    name = (section_name or "").strip()
    readable_name = name if (name and not _is_uuid_like(name)) else ""
    if ag_root.parent.name != ".gemini":
        return "", readable_name, False
    assert_not_live_t3_userdata_path(ag_root.parent)
    config, groups = _group_config(ag_root)

    existing_grp = groups.get(group_id) if group_id else None
    existing_gname_raw = str(existing_grp.get("name") or "").strip() if isinstance(existing_grp, dict) else ""
    existing_gname = existing_gname_raw if (existing_gname_raw and not _is_uuid_like(existing_gname_raw)) else ""
    has_valid_existing = isinstance(existing_grp, dict) and bool(existing_gname)

    changed = False
    if not has_valid_existing:
        if not readable_name:
            return "", "", False
        matched_gid = next(
            (
                gid
                for gid, g in groups.items()
                if isinstance(g, dict)
                and str(g.get("name") or "").strip().lower() == readable_name.lower()
                and not _is_uuid_like(str(g.get("name") or "").strip())
            ),
            None,
        )
        if matched_gid is not None:
            group_id = matched_gid
        else:
            if not group_id or not _is_uuid_like(group_id):
                group_id = deterministic_uuid_v4(f"ag-group:{readable_name.lower()}")
                while group_id in groups:
                    group_id = str(uuid.uuid4())
            next_sort_order = (
                max((_safe_group_sort_order(g) for g in groups.values() if isinstance(g, dict)), default=-1) + 1
            )
            groups[group_id] = {
                "name": readable_name,
                "conversationIds": [],
                "sortOrder": next_sort_order,
                "sortMode": "CONVERSATION_GROUP_SORT_MODE_LAST_UPDATED",
            }
            changed = True

    group = groups[group_id]
    if not isinstance(group, dict) or not isinstance(group.setdefault("conversationIds", []), list):
        raise ValueError("invalid Antigravity conversation group")
    canonical_raw = str(group.get("name") or "").strip()
    canonical_name = canonical_raw if (canonical_raw and not _is_uuid_like(canonical_raw)) else readable_name

    for other_gid, other_group in groups.items():
        if other_gid == group_id or not isinstance(other_group, dict):
            continue
        other_ids = other_group.get("conversationIds")
        if isinstance(other_ids, list) and conv_id in other_ids:
            other_group["conversationIds"] = [c for c in other_ids if c != conv_id]
            changed = True
    if conv_id not in group["conversationIds"]:
        group["conversationIds"].append(conv_id)
        changed = True
    if not changed:
        return group_id, canonical_name, False
    directory = ensure_private_dir(ag_root.parent / "config")
    atomic_write_json(directory / "config.json", config, mode=0o600)
    return group_id, canonical_name, True


def upsert_antigravity_conversation_group(
    ag_root: Path, conv_id: str, *, group_id: str = "", section_name: str = ""
) -> tuple[str, bool]:
    resolved_gid, _canonical_name, changed = _upsert_antigravity_conversation_group_with_name(
        ag_root, conv_id, group_id=group_id, section_name=section_name
    )
    return resolved_gid, changed


def read_antigravity_summaries(ag_root: Path) -> dict[str, dict[str, Any]]:
    """Resolve native group membership even on pre-group_id summary schemas."""
    summaries: dict[str, dict[str, Any]] = {cid: {"raw_summary": blob} for cid, blob in read_agyhub_summaries_proto(ag_root).items()}
    db = ag_root / "conversation_summaries.db"
    if db.is_file():
        conn = sqlite3.connect(sqlite_readonly_uri(db), uri=True)
        try:
            conn.row_factory = sqlite3.Row
            if any(r[1] == "conversation_id" for r in conn.execute("PRAGMA table_info(conversation_summaries)")):
                for row in conn.execute("SELECT * FROM conversation_summaries"):
                    summaries.setdefault(row["conversation_id"], {}).update(dict(row))
        finally:
            conn.close()
    groups = read_antigravity_conversation_groups(ag_root)
    for gid, group in groups.items():
        ids = group.get("conversationIds")
        if isinstance(ids, list):
            for cid in ids:
                if isinstance(cid, str):
                    item = summaries.setdefault(cid, {})
                    if not item.get("group_id"):
                        item["group_id"] = gid
    for item in summaries.values():
        gid = item.get("group_id")
        if gid:
            item["section_id"] = gid
            name = str(groups.get(gid, {}).get("name") or "").strip()
            item["section_name"] = name if name and not _is_uuid_like(name) else None
    return summaries


def resolve_antigravity_app_storage_path(gemini_home: Path) -> Path | None:
    """Resolve platform-specific Antigravity `app_storage.json` relative to canonical `.gemini` parent ONLY.

    Strictly requires `gemini_home` to be `.gemini` (or `.gemini/antigravity`) so standalone non-`.gemini`
    sandboxes under `$HOME` can NEVER walk up and touch the host's live `app_storage.json`.
    """
    gh = safe_expanduser(gemini_home)
    if gh.name == "antigravity" and gh.parent.name == ".gemini":
        base_home = gh.parent.parent
    elif gh.name == ".gemini":
        base_home = gh.parent
    else:
        return None
    mac_rel = Path("Library") / "Application Support" / "Antigravity" / "app_storage.json"
    linux_rel = Path(".config") / "Antigravity" / "app_storage.json"
    win_rel = Path("AppData") / "Roaming" / "Antigravity" / "app_storage.json"
    if sys.platform == "darwin":
        ordered_rels = (mac_rel, linux_rel, win_rel)
    elif os.name == "nt" or sys.platform == "win32":
        ordered_rels = (win_rel, mac_rel, linux_rel)
    else:
        ordered_rels = (linux_rel, mac_rel, win_rel)
    for rel in ordered_rels:
        cand = base_home / rel
        if cand.is_file() and not cand.is_symlink():
            return cand
    return None


def _normalize_antigravity_workspace_path(raw_path: str) -> str:
    """Canonicalize workspace paths across symlinks and `/Volumes/NexusHub` mount aliases."""
    if not raw_path or not raw_path.strip():
        return ""
    expanded = safe_expanduser(raw_path.strip())
    path = os.path.abspath(str(expanded))
    if os.path.exists(path):
        path = os.path.realpath(path)
    path_posix = path.replace("\\", "/")
    if path_posix.startswith("/System/Volumes/Data/Users/"):
        path_posix = path_posix[len("/System/Volumes/Data") :]
    if path_posix.startswith("/Volumes/NexusHub/Users/"):
        path_posix = path_posix[len("/Volumes/NexusHub") :]
    mount = Path("/Volumes/NexusHub")
    p_obj = Path(path_posix)
    mapped = False
    for home_dir in get_real_user_home_dirs():
        alias = home_dir / "Documents" / "NexusHub"
        try:
            if p_obj.is_relative_to(alias):
                path_posix = (mount / p_obj.relative_to(alias)).as_posix()
                mapped = True
                break
        except ValueError:
            continue
    if not mapped:
        path_posix = re.sub(
            r"^/(?:Users|home)/[^/]+/Documents/NexusHub(?=/|$)",
            "/Volumes/NexusHub",
            path_posix,
        )
    final_path = str(Path(path_posix)) if os.name == "nt" and ":" in path_posix[:3] else path_posix
    if os.path.exists(final_path):
        final_path = os.path.realpath(final_path)
    if len(final_path) > 1:
        final_path = final_path.rstrip("/\\")
    return final_path


def resolve_or_register_antigravity_project(
    gemini_home: Path,
    ws_cwd: str,
    conv_id: str,
    now_ms: int,
) -> tuple[str, str]:
    """Match or create `<gemini_home>/config/projects/<uuid>.json` & register `conv_id`."""
    gemini_home = safe_expanduser(gemini_home)
    assert_not_live_t3_userdata_path(gemini_home)
    if not ws_cwd or ws_cwd in {".", "/"}:
        return "", ""
    try:
        effective_ws = str(safe_expanduser(ws_cwd).resolve())
    except OSError:
        effective_ws = ws_cwd
    canon_ws = _normalize_antigravity_workspace_path(ws_cwd)
    folder_uri = encode_antigravity_file_uri(effective_ws)
    projects_dir = gemini_home / "config" / "projects"
    now_iso = datetime.fromtimestamp(now_ms / 1000.0, tz=UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")

    if projects_dir.is_dir():
        matched_candidates: list[tuple[tuple[int, int, int], Path, dict[str, Any]]] = []
        for idx, pfile in enumerate(sorted(projects_dir.glob("*.json"))):
            try:
                val = json.loads(pfile.read_text(encoding="utf-8-sig"))
            except (OSError, json.JSONDecodeError):
                continue
            if not isinstance(val, dict):
                continue
            resources = ((val.get("projectResources") or {}).get("resources")) or []
            matched = False
            for r in resources:
                if not isinstance(r, dict):
                    continue
                dec = decode_antigravity_file_uri(str(r.get("folderUri") or ""))
                if not dec:
                    continue
                dec_canon = _normalize_antigravity_workspace_path(dec)
                try:
                    same_folder = safe_expanduser(dec).samefile(effective_ws)
                except OSError:
                    same_folder = False
                if (canon_ws and dec_canon == canon_ws) or dec == effective_ws or same_folder:
                    matched = True
                    break
            if not matched:
                continue
            convs_raw = ((val.get("projectConversations") or {}).get("conversations"))
            convs_list = convs_raw if isinstance(convs_raw, list) else []
            has_conv = 1 if any(isinstance(c, dict) and c.get("conversationId") == conv_id for c in convs_list) else 0
            conv_count = sum(1 for c in convs_list if isinstance(c, dict) and c.get("conversationId"))
            matched_candidates.append(((has_conv, conv_count, -idx), pfile, val))

        if matched_candidates:
            matched_candidates.sort(key=lambda item: item[0], reverse=True)
            _, best_pfile, best_val = matched_candidates[0]
            pid = str(best_val.get("id") or best_pfile.stem)
            pname = str(best_val.get("name") or Path(effective_ws).name or "Workspace")
            pc = best_val.get("projectConversations")
            if not isinstance(pc, dict):
                pc = {"conversations": []}
                best_val["projectConversations"] = pc
            convs = pc.get("conversations")
            if not isinstance(convs, list):
                convs = []
                pc["conversations"] = convs
            if not any(isinstance(c, dict) and c.get("conversationId") == conv_id for c in convs):
                convs.insert(0, {"conversationId": conv_id})
                best_val["updatedAt"] = now_iso
                atomic_write_json(best_pfile, best_val, mode=0o600)
            return pid, pname

    pid = deterministic_uuid_v4(f"ag-proj:{canon_ws or effective_ws}")
    pname = Path(effective_ws).name or "Workspace"
    ensure_private_dir(projects_dir)
    proj_file = projects_dir / f"{pid}.json"
    atomic_write_json(
        proj_file,
        {
            "id": pid,
            "name": pname,
            "projectConversations": {"conversations": [{"conversationId": conv_id}]},
            "projectResources": {"resources": [{"folderUri": folder_uri}]},
            "permissionGrants": {"permissionGrants": {}, "v2Migrated": True},
            "updatedAt": now_iso,
            "backendType": "BACKEND_TYPE_LOCAL",
        },
        mode=0o600,
    )
    # Also register into Antigravity's platform `app_storage.json` (`projectsOrder`) if present
    app_storage = resolve_antigravity_app_storage_path(gemini_home)
    if app_storage is not None and app_storage.is_file():
        assert_not_live_t3_userdata_path(app_storage)
        try:
            st = json.loads(app_storage.read_text(encoding="utf-8-sig"))
            if isinstance(st, dict):
                raw_order = st.get("projectsOrder")
                order = (
                    json.loads(raw_order)
                    if isinstance(raw_order, str)
                    else (raw_order if isinstance(raw_order, list) else [])
                )
                if isinstance(order, list) and pid not in order:
                    order.insert(0, pid)
                    st["projectsOrder"] = (
                        json.dumps(order) if isinstance(raw_order, str) or raw_order is None else order
                    )
                    atomic_write_json(app_storage, st, mode=0o600)
        except (OSError, json.JSONDecodeError):
            pass
    return pid, pname


def write_antigravity_native_conversation(
    ag_root: Path,
    *,
    conv_id: str,
    title: str,
    workspace: str,
    turns: list[tuple[str, str, str] | dict[str, Any]],
    now_ms: int,
    group_id: str = "",
    section_name: str = "",
) -> dict[str, Any]:
    """Write native Antigravity 2.x `conversations/<uuid>.db`, `annotations/<uuid>.pbtxt`,
    `config/projects/<project_uuid>.json`, and `conversation_summaries.db` (`raw_summary` + FTS5)."""
    ag_root = safe_expanduser(ag_root)
    assert_not_live_t3_userdata_path(ag_root)
    assert_not_live_t3_userdata_path(ag_root.parent)
    # Accept the historical tuple API as well as lossless MessageNode-like
    # dictionaries.  The latter is what the transaction writer uses so rich
    # intermediate events survive native projection.
    rich_turns: list[dict[str, Any]] = []
    for item in turns:
        if isinstance(item, dict):
            rich_turns.append(dict(item))
        else:
            role, text, ts = item
            rich_turns.append({"role": role, "text": text, "timestamp": ts})
    turns = rich_turns
    group_id = str(group_id or "").strip()
    try:
        effective_ws = str(safe_expanduser(workspace).resolve()) if workspace and workspace != "." else ""
    except OSError:
        effective_ws = workspace or ""
    folder_uri = encode_antigravity_file_uri(effective_ws) if effective_ws else ""
    created_ms = iso_to_epoch_ms(str(turns[0].get("timestamp") or ""), now_ms) if turns else now_ms
    traj_id = deterministic_uuid_v4(f"ag-traj:{conv_id}")

    summaries_db = ag_root / "conversation_summaries.db"
    # Active-run guard: NEVER overwrite a conversation Antigravity marks RUNNING!
    if summaries_db.is_file():
        ro = sqlite3.connect(sqlite_readonly_uri(summaries_db), uri=True, timeout=2.0)
        try:
            row = ro.execute(
                "SELECT COALESCE(status, ''), COALESCE(not_fully_idle, 0) FROM conversation_summaries WHERE conversation_id = ?",
                (conv_id,),
            ).fetchone()
            if row and (row[0] == "CASCADE_RUN_STATUS_RUNNING" or int(row[1] or 0) != 0):
                raise RuntimeError(f"refusing overwrite of active Antigravity conversation '{conv_id}' (status={row[0]})")
        except sqlite3.Error:
            pass
        finally:
            ro.close()

    raw_section_name = (section_name or "").strip()
    section_name = "" if _is_uuid_like(raw_section_name) else raw_section_name
    config_group_updated = False
    if group_id or raw_section_name:
        group_id, section_name, config_group_updated = _upsert_antigravity_conversation_group_with_name(
            ag_root, conv_id, group_id=group_id, section_name=raw_section_name
        )

    # 1. Project registry under `<gemini_home>/config/projects/<uuid>.json`
    gemini_home = ag_root.parent if ag_root.parent.name == ".gemini" else None
    proj_id, proj_name = ("", "")
    if gemini_home is not None and effective_ws:
        proj_id, proj_name = resolve_or_register_antigravity_project(gemini_home, effective_ws, conv_id, now_ms)

    # 2. `conversations/<uuid>.db`
    convs_dir = ensure_private_dir(ag_root / "conversations")
    conv_db = convs_dir / f"{conv_id}.db"
    traj_meta_blob = encode_trajectory_metadata_blob(conv_id, folder_uri, proj_id, created_ms)
    c = sqlite3.connect(str(conv_db), timeout=5.0)
    try:
        c.executescript(
            """
            PRAGMA journal_mode=WAL;
            PRAGMA synchronous=NORMAL;
            PRAGMA user_version=1;
            CREATE TABLE IF NOT EXISTS `trajectory_meta` (`trajectory_id` text,`cascade_id` text,`trajectory_type` integer,`source` integer,PRIMARY KEY (`trajectory_id`));
            CREATE TABLE IF NOT EXISTS `steps` (`idx` integer,`step_type` integer NOT NULL DEFAULT 0,`status` integer NOT NULL DEFAULT 0,`has_subtrajectory` numeric NOT NULL DEFAULT false,`metadata` blob,`error_details` blob,`permissions` blob,`task_details` blob,`render_info` blob,`step_payload` blob,`step_format` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
            CREATE INDEX IF NOT EXISTS `idx_steps_status` ON `steps`(`status`);
            CREATE INDEX IF NOT EXISTS `idx_steps_step_type` ON `steps`(`step_type`);
            CREATE TABLE IF NOT EXISTS `gen_metadata` (`idx` integer,`data` blob,`size` integer NOT NULL DEFAULT 0,PRIMARY KEY (`idx`));
            CREATE TABLE IF NOT EXISTS `executor_metadata` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
            CREATE TABLE IF NOT EXISTS `parent_references` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
            CREATE TABLE IF NOT EXISTS `trajectory_metadata_blob` (`id` text DEFAULT "main",`data` blob,PRIMARY KEY (`id`));
            CREATE TABLE IF NOT EXISTS `battle_mode_infos` (`idx` integer,`data` blob,PRIMARY KEY (`idx`));
            """
        )
        c.execute("BEGIN IMMEDIATE")
        c.execute("DELETE FROM trajectory_meta")
        c.execute(
            "INSERT INTO trajectory_meta(trajectory_id, cascade_id, trajectory_type, source) VALUES (?, ?, 4, 1)",
            (traj_id, conv_id),
        )
        c.execute("INSERT OR REPLACE INTO trajectory_metadata_blob(id, data) VALUES ('main', ?)", (traj_meta_blob,))
        c.execute("DELETE FROM steps")
        for idx, item in enumerate(turns):
            role = str(item.get("role") or "assistant")
            text = str(item.get("text") or "")
            ts_iso = str(item.get("timestamp") or "")
            step_ms = iso_to_epoch_ms(ts_iso, now_ms + idx)
            step_uuid = deterministic_uuid_v4(f"ag-step:{conv_id}:{idx}")
            step_status = 3
            if role == "user":
                stype = 14
                meta_pb, payload_pb = encode_user_step_blobs(text, step_uuid, step_ms)
            elif role == "thinking":
                stype = 15
                meta_pb, payload_pb = encode_planner_step_blobs_rich("", thinking=text, phase=item.get("phase", "commentary"), step_uuid=step_uuid, ts_ms=step_ms)
            elif role in {"tool_call", "tool_result", "tool"}:
                stype = 132
                tool = dict(item)
                content = item.get("content")
                if isinstance(content, dict):
                    tool = {**content, **tool}
                if role == "tool_call":
                    # Tool calls are represented natively by the planner's
                    # repeated f20.f7; a standalone call still gets a rich
                    # planner step so no call is lost.
                    meta_pb, payload_pb = encode_planner_step_blobs_rich("", tool_calls=[tool], phase=item.get("phase", "commentary"), step_uuid=step_uuid, ts_ms=step_ms)
                    stype = 15
                else:
                    step_status, meta_pb, payload_pb = encode_generic_tool_step_blobs(tool, step_uuid=step_uuid, ts_ms=step_ms, fallback_folder_uri=folder_uri)
            else:
                stype = 15
                meta_pb, payload_pb = encode_planner_step_blobs_rich(
                    text,
                    thinking=item.get("thinking"),
                    tool_calls=item.get("tool_calls") if isinstance(item.get("tool_calls"), list) else None,
                    message_id=item.get("message_id"),
                    phase=item.get("phase", "final_answer"),
                    step_uuid=step_uuid,
                    ts_ms=step_ms,
                )
            c.execute(
                """INSERT INTO steps(
                    idx, step_type, status, has_subtrajectory,
                    metadata, error_details, permissions, task_details, render_info,
                    step_payload, step_format
                ) VALUES (?, ?, ?, 0, ?, NULL, NULL, NULL, NULL, ?, 0)""",
                (idx, stype, step_status, meta_pb, payload_pb),
            )
        c.commit()
        c.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    finally:
        c.close()

    # 3. `annotations/<uuid>.pbtxt` (read-modify-write to preserve starred/pinned/tags/project_id)
    ann_dir = ensure_private_dir(ag_root / "annotations")
    ann_path = ann_dir / f"{conv_id}.pbtxt"
    escaped = title.replace("\\", "\\\\").replace('"', '\\"').replace("\n", "\\n")
    secs = max(0, now_ms) // 1000
    nanos = (max(0, now_ms) % 1000) * 1_000_000
    ts_token = f"{{seconds:{secs} nanos:{nanos}}}"
    existing_raw = ann_path.read_text(encoding="utf-8", errors="replace") if ann_path.is_file() else ""
    parts_pb: list[str] = [f'title:"{escaped}"', f"last_user_view_time:{ts_token}"]
    if proj_id:
        ep = proj_id.replace("\\", "\\\\").replace('"', '\\"')
        parts_pb.append(f'project_id:"{ep}"')
    if group_id:
        eg = group_id.replace("\\", "\\\\").replace('"', '\\"')
        parts_pb.append(f'conversation_group_id:"{eg}"')
    tags: set[str] = set()
    for key, value in _parse_pbtxt_fields(existing_raw):
        if key in {"title", "last_user_view_time", "nanos"}:
            continue
        if (key == "project_id" and proj_id) or (key == "conversation_group_id" and group_id):
            continue
        if key == "tags":
            try:
                tag = json.loads(value)
            except ValueError:
                tag = value
            if isinstance(tag, str):
                if tag in tags or (tag.startswith("section:") and _is_uuid_like(tag[8:])):
                    continue
                if section_name and not _is_uuid_like(section_name) and tag.startswith("section:") and tag != f"section:{section_name}":
                    continue
                tags.add(tag)
        parts_pb.append(f"{key}:{value}")
    if section_name and not _is_uuid_like(section_name) and f"section:{section_name}" not in tags:
        parts_pb.append("tags:" + json.dumps(f"section:{section_name}", ensure_ascii=False))
    atomic_write_bytes(ann_path, "  ".join(parts_pb).encode("utf-8"), mode=0o600)

    # 4. `conversation_summaries.db` (if initialized by Antigravity)
    summary_updated = agyhub_updated = False
    has_summary_db = summaries_db.is_file()
    if has_summary_db or (ag_root / "agyhub_summaries_proto.pb").is_file():
        last_user_idx = -1
        last_user_ms = now_ms
        for idx, item in enumerate(turns):
            role = str(item.get("role") or "")
            ts_iso = str(item.get("timestamp") or "")
            if role == "user":
                last_user_idx = idx
                last_user_ms = iso_to_epoch_ms(ts_iso, now_ms)
        preview = (str(turns[-1].get("text") or "")[:160]) if turns else ""
        raw_summary = encode_raw_summary_blob(
            title=title,
            step_count=len(turns),
            created_ms=created_ms,
            last_mod_ms=now_ms,
            last_user_ms=last_user_ms,
            last_user_idx=last_user_idx,
            traj_id=traj_id,
            folder_uri=folder_uri,
            traj_meta_blob=traj_meta_blob,
        )
        agyhub_updated = upsert_agyhub_summaries_proto(ag_root, conv_id, raw_summary)
    if has_summary_db:
        rw = sqlite3.connect(str(summaries_db), timeout=5.0)
        try:
            cols = {r[1] for r in rw.execute("PRAGMA table_info(conversation_summaries)").fetchall()}
            if {"conversation_id", "title", "workspace_uris", "last_modified_time", "last_user_input_time"} <= cols:
                ws_uris_json = json.dumps([folder_uri]) if folder_uri else "[]"
                last_mod_sql = epoch_ms_to_antigravity_sqlite_ts(now_ms)
                last_user_sql = epoch_ms_to_antigravity_sqlite_ts(last_user_ms)
                rw.execute("BEGIN IMMEDIATE")
                values = {
                    "conversation_id": conv_id, "title": title, "preview": preview, "step_count": len(turns),
                    "last_modified_time": last_mod_sql, "workspace_uris": ws_uris_json,
                    "status": "CASCADE_RUN_STATUS_IDLE", "source": "", "project_id": proj_id, "agent_name": "",
                    "parent_conversation_id": "", "nesting_depth": 0, "battle_id": "", "winning_conversation_id": "",
                    "not_fully_idle": 0, "killed": 0, "last_user_input_time": last_user_sql,
                    "last_user_input_step_index": last_user_idx, "app_data_dir": ag_root.name or "antigravity",
                    "raw_summary": raw_summary, "group_id": group_id,
                }
                active = [key for key in values if key in cols]
                update = {"title", "preview", "step_count", "last_modified_time", "workspace_uris", "status",
                          "last_user_input_time", "last_user_input_step_index", "raw_summary"}
                if proj_id:
                    update.add("project_id")
                if group_id:
                    update.add("group_id")
                assignments = [f"{key}=excluded.{key}" for key in active if key in update]
                rw.execute(
                    f"INSERT INTO conversation_summaries ({','.join(active)}) VALUES ({','.join('?' for _ in active)}) "
                    f"ON CONFLICT(conversation_id) DO UPDATE SET {','.join(assignments)}",
                    [values[key] for key in active],
                )
                has_fts = rw.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversations_fts'").fetchone()
                if has_fts:
                    rw.execute("DELETE FROM conversations_fts WHERE conversation_id = ?", (conv_id,))
                    u_body = "\n".join(str(item.get("text") or "") for item in turns if item.get("role") == "user")
                    a_body = "\n".join(str(item.get("text") or "") for item in turns if item.get("role") != "user")
                    rw.execute(
                        """INSERT INTO conversations_fts (
                            conversation_id, chunk_index, chunk_first_step, chunk_last_step,
                            last_modified_time, step_count, last_step_created_at, archived,
                            user_step_byte_offsets, agent_step_byte_offsets,
                            title, workspace, project, user_body, agent_body
                        ) VALUES (?, 0, 0, ?, ?, ?, ?, 0, X'5B5D', X'5B5D', ?, ?, ?, ?, ?)""",
                        (conv_id, max(0, len(turns) - 1), now_ms // 1000, len(turns), now_ms // 1000, title, effective_ws, proj_name, u_body, a_body),
                    )
                rw.commit()
                rw.execute("PRAGMA wal_checkpoint(PASSIVE)")
                summary_updated = True
        finally:
            rw.close()

    return {"conv_db": str(conv_db), "project_id": proj_id, "summary_updated": summary_updated,
            "agyhub_updated": agyhub_updated, "config_group_updated": config_group_updated, "group_id": group_id}
