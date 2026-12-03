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
import sqlite3
import urllib.parse
import uuid
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from .security import atomic_write_bytes, atomic_write_json, ensure_private_dir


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
    i = 0
    n = len(data)
    out: list[tuple[int, str, Any]] = []
    while i < n:
        key, i = _read_varint(data, i)
        field = key >> 3
        wtype = key & 7
        if field == 0:
            raise ValueError("invalid protobuf field 0")
        if wtype == 0:
            v, i = _read_varint(data, i)
            out.append((field, "varint", v))
        elif wtype == 1:
            if i + 8 > n:
                raise ValueError("truncated fixed64")
            out.append((field, "fixed64", int.from_bytes(data[i : i + 8], "little")))
            i += 8
        elif wtype == 2:
            ln, i = _read_varint(data, i)
            if i + ln > n:
                raise ValueError("truncated bytes")
            out.append((field, "bytes", data[i : i + ln]))
            i += ln
        elif wtype == 5:
            if i + 4 > n:
                raise ValueError("truncated fixed32")
            out.append((field, "fixed32", int.from_bytes(data[i : i + 4], "little")))
            i += 4
        else:
            raise ValueError(f"unsupported wire type {wtype}")
    return out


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


def _encode_step_meta_pb(step_uuid: str, ts_ms: int, source_code: int) -> bytes:
    return (
        encode_field_bytes(1, encode_timestamp_ms(ts_ms))
        + encode_field_varint(3, source_code)
        + encode_field_str(12, step_uuid)
    )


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


def read_antigravity_conv_db_turns(conv_db_path: Path) -> tuple[list[dict[str, Any]], dict[str, Any]]:
    """Decode `(turns, meta)` from an Antigravity 2.x `conversations/<uuid>.db` SQLite store."""
    turns: list[dict[str, Any]] = []
    meta: dict[str, Any] = {}
    if not conv_db_path.is_file():
        return turns, meta
    conn = sqlite3.connect(f"file:{conv_db_path}?mode=ro", uri=True, timeout=2.0)
    try:
        has_steps = conn.execute(
            "SELECT 1 FROM sqlite_master WHERE type='table' AND name='steps'"
        ).fetchone()
        if not has_steps:
            return turns, meta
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

        for idx, step_type, mblob, pblob in conn.execute(
            "SELECT idx, step_type, metadata, step_payload FROM steps WHERE step_type IN (14, 15) ORDER BY idx ASC"
        ):
            if not isinstance(pblob, (bytes, bytearray)):
                continue
            try:
                top = decode_pb_fields(bytes(pblob))
            except ValueError:
                continue
            ts_ms = None
            raw_meta = bytes(mblob) if isinstance(mblob, (bytes, bytearray)) else _pb_first_bytes(top, 5)
            if raw_meta:
                try:
                    mfields = decode_pb_fields(raw_meta)
                    ts_b = _pb_first_bytes(mfields, 1)
                    if ts_b:
                        ts_ms = _pb_decode_timestamp_ms(ts_b)
                except ValueError:
                    pass
            ts_iso = (
                datetime.fromtimestamp(ts_ms / 1000.0, tz=UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")
                if ts_ms
                else None
            )
            if step_type == 14:
                ui_b = _pb_first_bytes(top, 19)
                if not ui_b:
                    continue
                try:
                    ui_f = decode_pb_fields(ui_b)
                except ValueError:
                    continue
                txt = _pb_first_str(ui_f, 2)
                if not txt:
                    sub = _pb_first_bytes(ui_f, 3)
                    if sub:
                        try:
                            txt = _pb_first_str(decode_pb_fields(sub), 1)
                        except ValueError:
                            txt = None
                if txt and txt.strip():
                    turns.append({"idx": idx, "role": "user", "text": txt.strip(), "timestamp": ts_iso})
            elif step_type == 15:
                pr_b = _pb_first_bytes(top, 20)
                if not pr_b:
                    continue
                try:
                    pr_f = decode_pb_fields(pr_b)
                except ValueError:
                    continue
                txt = _pb_first_str(pr_f, 1) or _pb_first_str(pr_f, 8)
                if txt and txt.strip():
                    turns.append({"idx": idx, "role": "assistant", "text": txt.strip(), "timestamp": ts_iso})
    finally:
        conn.close()
    return turns, meta


# ── Native 5-Component Writer for Apply ──────────────────────────────────────


def resolve_or_register_antigravity_project(
    gemini_home: Path,
    ws_cwd: str,
    conv_id: str,
    now_ms: int,
) -> tuple[str, str]:
    """Match or create `<gemini_home>/config/projects/<uuid>.json` & register `conv_id`."""
    if not ws_cwd or ws_cwd in {".", "/"}:
        return "", ""
    try:
        effective_ws = str(Path(ws_cwd).expanduser().resolve())
    except OSError:
        effective_ws = ws_cwd
    folder_uri = encode_antigravity_file_uri(effective_ws)
    projects_dir = gemini_home / "config" / "projects"
    now_iso = datetime.fromtimestamp(now_ms / 1000.0, tz=UTC).isoformat(timespec="milliseconds").replace("+00:00", "Z")

    if projects_dir.is_dir():
        for pfile in sorted(projects_dir.glob("*.json")):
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
                try:
                    dec_res = str(Path(dec).expanduser().resolve())
                except OSError:
                    dec_res = dec
                if dec == effective_ws or dec_res == effective_ws:
                    matched = True
                    break
            if not matched:
                continue
            pid = str(val.get("id") or pfile.stem)
            pname = str(val.get("name") or Path(effective_ws).name or "Workspace")
            pc = val.setdefault("projectConversations", {"conversations": []})
            convs = pc.setdefault("conversations", [])
            if not any(isinstance(c, dict) and c.get("conversationId") == conv_id for c in convs):
                convs.insert(0, {"conversationId": conv_id})
                val["updatedAt"] = now_iso
                atomic_write_json(pfile, val, mode=0o600)
            return pid, pname

    pid = deterministic_uuid_v4(f"ag-proj:{effective_ws}")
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
    # Also register into Antigravity's `app_storage.json` (`projectsOrder`) if present
    app_storage = gemini_home.parent / "Library" / "Application Support" / "Antigravity" / "app_storage.json"
    if app_storage.is_file():
        try:
            st = json.loads(app_storage.read_text(encoding="utf-8-sig"))
            if isinstance(st, dict):
                raw_order = st.get("projectsOrder")
                order = json.loads(raw_order) if isinstance(raw_order, str) else []
                if isinstance(order, list) and pid not in order:
                    order.insert(0, pid)
                    st["projectsOrder"] = json.dumps(order)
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
    turns: list[tuple[str, str, str]],
    now_ms: int,
) -> dict[str, Any]:
    """Write native Antigravity 2.x `conversations/<uuid>.db`, `annotations/<uuid>.pbtxt`,
    `config/projects/<project_uuid>.json`, and `conversation_summaries.db` (`raw_summary` + FTS5)."""
    try:
        effective_ws = str(Path(workspace).expanduser().resolve()) if workspace and workspace != "." else ""
    except OSError:
        effective_ws = workspace or ""
    folder_uri = encode_antigravity_file_uri(effective_ws) if effective_ws else ""
    created_ms = iso_to_epoch_ms(turns[0][2], now_ms) if turns else now_ms
    traj_id = deterministic_uuid_v4(f"ag-traj:{conv_id}")

    summaries_db = ag_root / "conversation_summaries.db"
    # Active-run guard: NEVER overwrite a conversation Antigravity marks RUNNING!
    if summaries_db.is_file():
        ro = sqlite3.connect(f"file:{summaries_db}?mode=ro", uri=True, timeout=2.0)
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
        for idx, (role, text, ts_iso) in enumerate(turns):
            step_ms = iso_to_epoch_ms(ts_iso, now_ms + idx)
            step_uuid = deterministic_uuid_v4(f"ag-step:{conv_id}:{idx}")
            if role == "user":
                stype = 14
                meta_pb, payload_pb = encode_user_step_blobs(text, step_uuid, step_ms)
            else:
                stype = 15
                meta_pb, payload_pb = encode_planner_step_blobs(text, step_uuid, step_ms)
            c.execute(
                """INSERT INTO steps(
                    idx, step_type, status, has_subtrajectory,
                    metadata, error_details, permissions, task_details, render_info,
                    step_payload, step_format
                ) VALUES (?, ?, 3, 0, ?, NULL, NULL, NULL, NULL, ?, 0)""",
                (idx, stype, meta_pb, payload_pb),
            )
        c.commit()
        c.execute("PRAGMA wal_checkpoint(TRUNCATE)")
    finally:
        c.close()

    # 3. `annotations/<uuid>.pbtxt`
    ann_dir = ensure_private_dir(ag_root / "annotations")
    escaped = title.replace("\\", "\\\\").replace('"', '\\"')
    secs = max(0, now_ms) // 1000
    nanos = (max(0, now_ms) % 1000) * 1_000_000
    atomic_write_bytes(
        ann_dir / f"{conv_id}.pbtxt",
        f'title:"{escaped}"  last_user_view_time:{{seconds:{secs}  nanos:{nanos}}}'.encode("utf-8"),
        mode=0o600,
    )

    # 4. `conversation_summaries.db` (if initialized by Antigravity)
    summary_updated = False
    if summaries_db.is_file():
        last_user_idx = -1
        last_user_ms = now_ms
        for idx, (role, _, ts_iso) in enumerate(turns):
            if role == "user":
                last_user_idx = idx
                last_user_ms = iso_to_epoch_ms(ts_iso, now_ms)
        preview = (turns[-1][1][:160]) if turns else ""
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
        rw = sqlite3.connect(str(summaries_db), timeout=5.0)
        try:
            cols = {r[1] for r in rw.execute("PRAGMA table_info(conversation_summaries)").fetchall()}
            if {"conversation_id", "title", "workspace_uris", "last_modified_time", "last_user_input_time"} <= cols:
                ws_uris_json = json.dumps([folder_uri]) if folder_uri else "[]"
                last_mod_sql = epoch_ms_to_antigravity_sqlite_ts(now_ms)
                last_user_sql = epoch_ms_to_antigravity_sqlite_ts(last_user_ms)
                rw.execute("BEGIN IMMEDIATE")
                if "raw_summary" in cols:
                    rw.execute(
                        """INSERT INTO conversation_summaries (
                            conversation_id, title, preview, step_count, last_modified_time,
                            workspace_uris, status, source, project_id, agent_name,
                            parent_conversation_id, nesting_depth, battle_id, winning_conversation_id,
                            not_fully_idle, killed, last_user_input_time, last_user_input_step_index,
                            app_data_dir, raw_summary, group_id
                        ) VALUES (?, ?, ?, ?, ?, ?, 'CASCADE_RUN_STATUS_IDLE', '', ?, '', '', 0, '', '', 0, 0, ?, ?, ?, ?, '')
                        ON CONFLICT(conversation_id) DO UPDATE SET
                            title=excluded.title, preview=excluded.preview, step_count=excluded.step_count,
                            last_modified_time=excluded.last_modified_time, workspace_uris=excluded.workspace_uris,
                            status='CASCADE_RUN_STATUS_IDLE',
                            project_id=CASE WHEN excluded.project_id != '' THEN excluded.project_id ELSE conversation_summaries.project_id END,
                            last_user_input_time=excluded.last_user_input_time,
                            last_user_input_step_index=excluded.last_user_input_step_index,
                            raw_summary=excluded.raw_summary""",
                        (
                            conv_id, title, preview, len(turns), last_mod_sql, ws_uris_json,
                            proj_id, last_user_sql, last_user_idx, ag_root.name or "antigravity", raw_summary,
                        ),
                    )
                has_fts = rw.execute("SELECT 1 FROM sqlite_master WHERE type='table' AND name='conversations_fts'").fetchone()
                if has_fts:
                    rw.execute("DELETE FROM conversations_fts WHERE conversation_id = ?", (conv_id,))
                    u_body = "\n".join(t for r, t, _ in turns if r == "user")
                    a_body = "\n".join(t for r, t, _ in turns if r != "user")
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

    return {"conv_db": str(conv_db), "project_id": proj_id, "summary_updated": summary_updated}
