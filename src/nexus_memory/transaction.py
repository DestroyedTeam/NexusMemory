"""Transactional Apply, Verify, and Hash-Verified Rollback Engine.

Safety invariants (distilled from 326 audited repos):
- Dry-run by default (`apply=False`); mutates nothing unless `--apply` is explicitly supplied.
- Enforces two-stage write gate (`corrupt_config` + `cloud_sync_gate`).
- Strict path containment (`ensure_within_root`) on every source and destination path.
- Collision policy defaults to `refuse` (never silently overwrites/merges existing sessions).
- Pre-apply pristine backup tar.gz (`0o600`) + pre-apply tree SHA-256 + `transaction.json` (`0o600`).
- Atomic temp-file + `os.replace` writes (`0o600`).
- Immediate post-write readback verification (including dual-key Claude Desktop 3P Code check
  preventing wrong-project basename false positives!).
- Exact rollback restoring pre-apply pristine tree hash.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import shutil
import sqlite3
import sys
import tarfile
import tempfile
import uuid
from collections.abc import Callable
from datetime import UTC, datetime
from pathlib import Path
from typing import Any

from .claude_desktop_3p import verify_desktop_3p_code_join
from .lifecycle import (
    DEFAULT_MAX_KEEP_TRANSACTIONS,
    cleanup_transaction_backup,
    prune_reclaimable_storage,
    reclaim_memory,
)
from .harnesses_extended import _upsert_cursor_item_table_composer
from .security import (
    TIER_C_EXPERIMENTAL_LANES,
    assert_not_live_t3_userdata_path,
    assert_tier_c_live_guard,
    atomic_copy_file,
    atomic_write_bytes,
    atomic_write_json,
    atomic_write_stream,
    ensure_private_dir,
    ensure_within_root,
    is_strict_temp_sandbox_path,
    safe_expanduser,
    scan_secret_markers,
    sha256_file,
    sqlite_readonly_uri,
)
from .write_gate import GateConfig, check_write_gate


def _read_first_nonempty_line(path: Path) -> str:
    """Read only the first non-empty line without loading a potentially huge JSONL file into RAM."""
    with path.open("r", encoding="utf-8-sig", errors="replace") as fh:
        for line in fh:
            stripped = line.strip()
            if stripped:
                return stripped
    return "{}"


def compute_tree_sha256(root: str | Path) -> tuple[int, str]:
    """Compute deterministic `(file_count, sha256_hex)` over all regular files in `root` using streaming I/O."""
    base = safe_expanduser(root)
    h = hashlib.sha256()
    if not base.exists():
        return 0, h.hexdigest()
    files = sorted(p for p in base.rglob("*") if p.is_file() and not p.is_symlink())
    for fp in files:
        rel = fp.relative_to(base).as_posix().encode("utf-8")
        h.update(rel + b"\x00" + bytes.fromhex(sha256_file(fp)) + b"\n")
    return len(files), h.hexdigest()


def verify_bundle(bundle_dir: str | Path) -> dict[str, Any]:
    """Verify canonical bundle integrity: manifest, portable graph, asset SHA-256s, secret redaction, staged sessions."""
    root = safe_expanduser(bundle_dir).resolve()
    errors: list[str] = []
    checks: dict[str, Any] = {}

    manifest_p = root / "manifest.json"
    portable_p = root / "portable.json"
    if not manifest_p.is_file():
        errors.append("missing manifest.json")
    if not portable_p.is_file():
        errors.append("missing portable.json")
    if errors:
        return {"ok": False, "bundle": str(root), "errors": errors, "checks": checks}

    manifest = json.loads(manifest_p.read_text(encoding="utf-8"))
    portable = json.loads(portable_p.read_text(encoding="utf-8"))
    checks["schema_manifest"] = manifest.get("schema")
    checks["schema_portable"] = portable.get("schema")

    # 1. Verify every staged target session file exists inside bundle root and parses cleanly
    verified_sessions = 0
    for sess in manifest.get("target_sessions", []):
        rel = sess.get("target_relative_path")
        if not rel:
            continue
        try:
            fp = ensure_within_root(root / rel, root)
        except ValueError as exc:
            errors.append(f"unsafe target_relative_path {rel}: {exc}")
            continue
        if not fp.is_file():
            errors.append(f"missing staged session file: {rel}")
            continue
        if fp.suffix == ".jsonl":
            with fp.open("r", encoding="utf-8") as fh:
                for ln, line in enumerate(fh, 1):
                    if line.strip():
                        try:
                            json.loads(line)
                        except json.JSONDecodeError as exc:
                            errors.append(f"corrupt JSONL in {rel}:{ln}: {exc.msg}")
        elif fp.suffix == ".json":
            try:
                with fp.open("r", encoding="utf-8") as fh:
                    json.load(fh)
            except json.JSONDecodeError as exc:
                errors.append(f"corrupt JSON in {rel}: {exc.msg}")

        # Verify companion sidecar / index / UI files if present
        for extra_key in ("sidecar_relative_path", "index_relative_path", "ui_messages_relative_path"):
            extra_rel = sess.get(extra_key)
            if extra_rel:
                try:
                    ep = ensure_within_root(root / extra_rel, root)
                    if not ep.is_file():
                        errors.append(f"missing companion file {extra_rel}")
                    else:
                        json.loads(ep.read_text(encoding="utf-8"))
                except (ValueError, json.JSONDecodeError) as exc:
                    errors.append(f"invalid companion file {extra_rel}: {exc}")
        for sp_rel in sess.get("split_relative_paths", []) or []:
            try:
                sp = ensure_within_root(root / sp_rel, root)
                if not sp.is_file():
                    errors.append(f"missing split file {sp_rel}")
                else:
                    json.loads(sp.read_text(encoding="utf-8"))
            except (ValueError, json.JSONDecodeError) as exc:
                errors.append(f"invalid split file {sp_rel}: {exc}")
        verified_sessions += 1
    checks["verified_staged_sessions"] = verified_sessions

    # 2. Verify SHA-256 of every binary asset listed in portable.json
    verified_assets = 0
    for asset in portable.get("assets", []):
        rel = asset.get("relative_bundle_path")
        expected_sha = asset.get("sha256")
        if not rel or not expected_sha:
            continue
        try:
            ap = ensure_within_root(root / rel, root)
        except ValueError as exc:
            errors.append(f"unsafe asset path {rel}: {exc}")
            continue
        if not ap.is_file():
            errors.append(f"missing asset binary: {rel}")
            continue
        actual_sha = sha256_file(ap)
        if actual_sha != expected_sha:
            errors.append(f"asset SHA-256 mismatch for {rel}: expected {expected_sha}, got {actual_sha}")
        else:
            verified_assets += 1
    checks["verified_assets"] = verified_assets
    del portable

    # 3. Verify HANDOFF_REPORT.md and resources/mcp.sanitized.json contain ZERO unredacted raw secret markers
    for clean_rel in ("HANDOFF_REPORT.md", "resources/mcp.sanitized.json", "resources/codex-mcp.sanitized.toml"):
        cp = root / clean_rel
        if cp.is_file():
            hits = scan_secret_markers(cp.read_text(encoding="utf-8", errors="replace"))
            if hits:
                errors.append(f"unredacted secret markers found in {clean_rel}: {hits}")
    checks["redaction_audit_clean"] = not any("unredacted secret" in e for e in errors)

    # 4. Verify dual-key Claude Desktop 3P Code join inside staged bundle if applicable
    code_joins = 0
    if manifest.get("target_lane") in {"claude-desktop-3p-code", "claude-desktop-3p-all"}:
        for sess in manifest.get("target_sessions", []):
            idx_rel = sess.get("index_relative_path")
            if idx_rel:
                jres = verify_desktop_3p_code_join(root / idx_rel, root / "claude_sessions")
                if not jres["ok"]:
                    errors.append(f"desktop 3p code join check failed for {idx_rel}: {jres}")
                else:
                    code_joins += 1
    checks["verified_desktop_3p_code_joins"] = code_joins

    file_count, tree_sha = compute_tree_sha256(root)
    checks["bundle_file_count"] = file_count
    checks["bundle_tree_sha256"] = tree_sha
    return {"ok": len(errors) == 0, "bundle": str(root), "errors": errors, "checks": checks}


def _target_skills_subdir(lane: str, target_root: Path | None = None) -> Path:
    if lane == "pi":
        if target_root is not None and target_root.name == "agent":
            return Path("skills")
        return Path("agent") / "skills"
    return Path("skills")


def _target_mcp_relpath(lane: str) -> tuple[str, Path, str]:
    """Return `(bundle_rel, target_rel, op_kind)` for sanitized MCP template deployment."""
    if lane == "codex":
        return "resources/codex-mcp.sanitized.toml", Path("config.nexus-mcp.toml"), "mcp-codex-toml"
    if lane in {"claude-desktop-3p-chat", "claude-desktop-3p-cowork", "claude-desktop-3p-code", "claude-desktop-3p-all"}:
        return "resources/mcp.sanitized.json", Path("claude_desktop_config.json"), "mcp-json-merge"
    if lane in {"claude-code", "gemini-cli"}:
        return "resources/mcp.sanitized.json", Path("settings.json"), "mcp-json-merge"
    return "resources/mcp.sanitized.json", Path("mcp.json"), "mcp-json-merge"


_TIER_C_EXPERIMENTAL_LANES = TIER_C_EXPERIMENTAL_LANES
_is_temp_or_sandbox_path = is_strict_temp_sandbox_path
_assert_tier_c_live_guard = assert_tier_c_live_guard


def _resolve_antigravity_app_storage_file(ag_root: Path) -> Path | None:
    """Locate existing platform `app_storage.json` relative to `ag_root.parent.parent` ONLY for canonical `.gemini/antigravity` roots."""
    gemini_home = ag_root.parent
    if gemini_home.name != ".gemini":
        return None
    try:
        from .antigravity_native import resolve_antigravity_app_storage_path  # type: ignore[attr-defined]

        cand = resolve_antigravity_app_storage_path(gemini_home)
        if isinstance(cand, Path) and cand.is_file() and not cand.is_symlink():
            return cand
    except (ImportError, AttributeError):
        pass

    home_base = gemini_home.parent
    if sys.platform == "darwin":
        rel_candidates = (
            Path("Library") / "Application Support" / "Antigravity" / "app_storage.json",
            Path(".config") / "Antigravity" / "app_storage.json",
            Path("AppData") / "Roaming" / "Antigravity" / "app_storage.json",
        )
    elif sys.platform == "win32":
        rel_candidates = (
            Path("AppData") / "Roaming" / "Antigravity" / "app_storage.json",
            Path("Library") / "Application Support" / "Antigravity" / "app_storage.json",
            Path(".config") / "Antigravity" / "app_storage.json",
        )
    else:
        rel_candidates = (
            Path(".config") / "Antigravity" / "app_storage.json",
            Path("Library") / "Application Support" / "Antigravity" / "app_storage.json",
            Path("AppData") / "Roaming" / "Antigravity" / "app_storage.json",
        )
    for rel_c in rel_candidates:
        p = home_base / rel_c
        if p.is_file() and not p.is_symlink():
            return p
    return None


def _detect_antigravity_cid_collisions(troot: Path, cid: str) -> list[str]:
    """Pre-check Antigravity native collisions across `conversations/<cid>.db`, `annotations/<cid>.pbtxt`, `brain/<cid>`, and `conversation_summaries.db`."""
    if not cid:
        return []
    found: list[str] = []
    conv_db = troot / "conversations" / f"{cid}.db"
    if conv_db.exists():
        found.append(str(conv_db))
    ann_pb = troot / "annotations" / f"{cid}.pbtxt"
    if ann_pb.exists():
        found.append(str(ann_pb))
    brain_dir = troot / "brain" / cid
    if brain_dir.exists():
        found.append(str(brain_dir))
    sum_db = troot / "conversation_summaries.db"
    if sum_db.exists():
        conn = sqlite3.connect(sqlite_readonly_uri(sum_db), uri=True, timeout=3.0)
        try:
            tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
            if "conversation_summaries" in tables:
                tcols = {r[1] for r in conn.execute("PRAGMA table_info(conversation_summaries)")}
                id_col = "conversation_id" if "conversation_id" in tcols else ("id" if "id" in tcols else None)
                if id_col and conn.execute(f"SELECT 1 FROM conversation_summaries WHERE {id_col} = ?", (cid,)).fetchone():
                    found.append(f"{sum_db} ({id_col}={cid})")
        except sqlite3.OperationalError as exc:
            if "no such table" not in str(exc).lower():
                raise
        finally:
            conn.close()
    return found


def _detect_db_merge_collisions(src: Path, dst: Path, kind: str) -> list[str]:
    """Read-only pre-flight collision inspection for `*-db-merge` and `*-vscdb-merge` operations."""
    if not dst.exists():
        return []
    found: list[str] = []
    conn = sqlite3.connect(sqlite_readonly_uri(dst), uri=True, timeout=3.0)
    try:
        tables = {r[0] for r in conn.execute("SELECT name FROM sqlite_master WHERE type='table'")}
        if kind == "cursor-vscdb-merge":
            if "cursorDiskKV" in tables:
                payload = json.loads(src.read_text(encoding="utf-8-sig"))
                ckey = str(payload.get("composer_key") or "")
                if ckey and conn.execute("SELECT 1 FROM cursorDiskKV WHERE key = ?", (ckey,)).fetchone():
                    found.append(f"{dst} ({ckey})")
        elif kind == "t3code-statev2-merge":
            if "orchestration_v2_projection_threads" in tables:
                payload = json.loads(src.read_text(encoding="utf-8-sig"))
                sid = str(payload.get("threadId") or payload.get("id") or src.stem)
                if sid and conn.execute("SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id = ?", (sid,)).fetchone():
                    found.append(f"{dst} (thread_id={sid})")
        elif kind == "workbuddy-db-merge":
            if "sessions" in tables:
                hdr_line = _read_first_nonempty_line(src)
                hdr = json.loads(hdr_line) if hdr_line else {}
                sid = str((hdr.get("id") or hdr.get("sessionId") or src.stem) if isinstance(hdr, dict) else src.stem)
                if sid and conn.execute("SELECT 1 FROM sessions WHERE id = ?", (sid,)).fetchone():
                    found.append(f"{dst} (session_id={sid})")
        elif kind == "opencode-db-merge":
            payload = json.loads(src.read_text(encoding="utf-8-sig"))
            info = payload.get("info") if isinstance(payload, dict) else {}
            sid = str((info.get("id") if isinstance(info, dict) else None) or payload.get("id") or src.stem)
            if sid:
                if "session_v2" in tables and conn.execute("SELECT 1 FROM session_v2 WHERE id = ?", (sid,)).fetchone():
                    found.append(f"{dst} (session_v2.id={sid})")
                elif "session" in tables and conn.execute("SELECT 1 FROM session WHERE id = ?", (sid,)).fetchone():
                    found.append(f"{dst} (session.id={sid})")
        elif kind == "goose-db-merge":
            if "sessions" in tables:
                first_line = _read_first_nonempty_line(src)
                hdr = json.loads(first_line) if first_line else {}
                sid = str((hdr.get("id") if isinstance(hdr, dict) and "role" not in hdr else None) or src.stem)
                if sid and conn.execute("SELECT 1 FROM sessions WHERE id = ?", (sid,)).fetchone():
                    found.append(f"{dst} (session_id={sid})")
        elif kind == "cline-db-merge":
            sid = src.parent.name
            if sid:
                for tbl, col in (("sessions", "id"), ("tasks", "id")):
                    if tbl in tables:
                        tcols = {r[1] for r in conn.execute(f"PRAGMA table_info({tbl})")}
                        if col in tcols and conn.execute(f"SELECT 1 FROM {tbl} WHERE {col} = ?", (sid,)).fetchone():
                            found.append(f"{dst} ({tbl}.{col}={sid})")
                            break
        elif kind == "zed-threads-db-merge":
            if "threads" in tables:
                payload = json.loads(src.read_text(encoding="utf-8-sig"))
                sid = str((payload.get("id") if isinstance(payload, dict) else None) or src.stem)
                if sid and conn.execute("SELECT 1 FROM threads WHERE id = ?", (sid,)).fetchone():
                    found.append(f"{dst} (thread_id={sid})")
        elif kind == "kiro-db-merge":
            if "conversations_v2" in tables:
                first_line = _read_first_nonempty_line(src)
                hdr = json.loads(first_line) if first_line else {}
                cid = str((hdr.get("conversation_id") if isinstance(hdr, dict) else None) or src.stem)
                cwd = str((hdr.get("cwd") if isinstance(hdr, dict) else None) or "")
                kcols = {r[1] for r in conn.execute("PRAGMA table_info(conversations_v2)")}
                if cid and "conversation_id" in kcols:
                    if conn.execute("SELECT 1 FROM conversations_v2 WHERE conversation_id = ?", (cid,)).fetchone():
                        found.append(f"{dst} (conversation_id={cid})")
                elif cid and "key" in kcols and cwd:
                    row = conn.execute("SELECT value FROM conversations_v2 WHERE key = ?", (cwd,)).fetchone()
                    if row and row[0] and cid in str(row[0]):
                        found.append(f"{dst} (conversation_id={cid})")
        elif kind == "antigravity-native-db":
            cid = dst.stem
            if "steps" in tables:
                found.append(str(dst))
    except sqlite3.OperationalError as exc:
        if "no such table" in str(exc).lower():
            return []
        raise
    finally:
        conn.close()
    return found


def _plan_apply_operations(
    bundle_root: Path,
    manifest: dict[str, Any],
    *,
    target_root: Path,
    claude_dir: Path | None = None,
    include_skills: bool = False,
    include_mcp: bool = False,
    include_instructions: bool = False,
) -> list[tuple[Path, Path, str]]:
    """Return list of `(src_in_bundle, dst_in_target, kind)` operations cleanly validated."""
    ops: list[tuple[Path, Path, str]] = []
    lane = str(manifest.get("target_lane") or "claude-code")
    assert_not_live_t3_userdata_path(target_root)
    if claude_dir is not None:
        assert_not_live_t3_userdata_path(claude_dir)
    if lane == "t3code":
        assert_not_live_t3_userdata_path(target_root / "userdata" / "statev2.sqlite")

    for sess in manifest.get("target_sessions", []):
        rel = sess.get("target_relative_path")
        if not rel:
            continue
        src = ensure_within_root(bundle_root / rel, bundle_root)

        if lane == "claude-code":
            # Map claude_sessions/<project_key>/conversation-NNN/<sid>.jsonl -> <target_root>/projects/<project_key>/<sid>.jsonl
            parts = Path(rel).parts
            project_key = parts[1] if len(parts) >= 3 else "default"
            dst = ensure_within_root(target_root / "projects" / project_key / Path(rel).name, target_root)
            ops.append((src, dst, "claude-code-transcript"))
        elif lane in {"claude-desktop-3p-chat", "claude-desktop-3p-cowork"}:
            # Map claude_desktop_3p/local-agent-mode-sessions/... -> <target_root>/local-agent-mode-sessions/<real-dev>/<real-org>/...
            from .claude_desktop_3p import DEFAULT_3P_DEVICE_ID, discover_claude_desktop_scope_dirs

            rel_under_3p = Path(*Path(rel).parts[1:])
            real_dirs = discover_claude_desktop_scope_dirs(target_root, subdir="local-agent-mode-sessions")
            side_rel = sess.get("sidecar_relative_path")
            if real_dirs and DEFAULT_3P_DEVICE_ID in rel_under_3p.parts:
                # rel_under_3p is local-agent-mode-sessions/<dev>/<org>/local_<sid>/audit.jsonl
                tail_parts = rel_under_3p.parts[3:] if len(rel_under_3p.parts) >= 4 else (rel_under_3p.parent.name, rel_under_3p.name)
                for rdir in real_dirs:
                    dst_audit = ensure_within_root(rdir.joinpath(*tail_parts), target_root)
                    ops.append((src, dst_audit, "desktop-3p-audit"))
                    if side_rel:
                        side_src = ensure_within_root(bundle_root / side_rel, bundle_root)
                        side_under_3p = Path(*Path(side_rel).parts[1:])
                        dst_side = ensure_within_root(rdir / side_under_3p.name, target_root)
                        ops.append((side_src, dst_side, "desktop-3p-sidecar"))
            else:
                dst_audit = ensure_within_root(target_root / rel_under_3p, target_root)
                ops.append((src, dst_audit, "desktop-3p-audit"))
                if side_rel:
                    side_src = ensure_within_root(bundle_root / side_rel, bundle_root)
                    side_under_3p = Path(*Path(side_rel).parts[1:])
                    dst_side = ensure_within_root(target_root / side_under_3p, target_root)
                    ops.append((side_src, dst_side, "desktop-3p-sidecar"))
        elif lane == "claude-desktop-3p-code":
            idx_rel = sess.get("index_relative_path")
            if idx_rel:
                idx_src = ensure_within_root(bundle_root / idx_rel, bundle_root)
                idx_under_3p = Path(*Path(idx_rel).parts[1:])
                from .claude_desktop_3p import DEFAULT_3P_DEVICE_ID, discover_claude_desktop_scope_dirs

                real_dirs = discover_claude_desktop_scope_dirs(target_root, subdir="claude-code-sessions")
                if real_dirs and DEFAULT_3P_DEVICE_ID in idx_under_3p.parts:
                    for rdir in real_dirs:
                        dst_idx = ensure_within_root(rdir / idx_under_3p.name, target_root)
                        ops.append((idx_src, dst_idx, "desktop-3p-code-index"))
                else:
                    dst_idx = ensure_within_root(target_root / idx_under_3p, target_root)
                    ops.append((idx_src, dst_idx, "desktop-3p-code-index"))
            cc_base = claude_dir or (target_root / "_claude_projects_mirror")
            parts = Path(rel).parts
            project_key = parts[1] if len(parts) >= 2 else "default"
            dst_tr = ensure_within_root(cc_base / "projects" / project_key / Path(rel).name, cc_base)
            ops.append((src, dst_tr, "claude-code-transcript"))
        elif lane == "claude-desktop-3p-all":
            if sess.get("index_relative_path"):
                idx_rel = sess["index_relative_path"]
                idx_src = ensure_within_root(bundle_root / idx_rel, bundle_root)
                idx_under_3p = Path(*Path(idx_rel).parts[1:])
                from .claude_desktop_3p import DEFAULT_3P_DEVICE_ID, discover_claude_desktop_scope_dirs

                real_dirs = discover_claude_desktop_scope_dirs(target_root, subdir="claude-code-sessions")
                if real_dirs and DEFAULT_3P_DEVICE_ID in idx_under_3p.parts:
                    for rdir in real_dirs:
                        ops.append((idx_src, ensure_within_root(rdir / idx_under_3p.name, target_root), "desktop-3p-code-index"))
                else:
                    ops.append((idx_src, ensure_within_root(target_root / idx_under_3p, target_root), "desktop-3p-code-index"))
                cc_base = claude_dir or (target_root / "_claude_projects_mirror")
                parts = Path(rel).parts
                project_key = parts[1] if len(parts) >= 2 else "default"
                dst_tr = ensure_within_root(cc_base / "projects" / project_key / Path(rel).name, cc_base)
                ops.append((src, dst_tr, "claude-code-transcript"))
            else:
                from .claude_desktop_3p import DEFAULT_3P_DEVICE_ID, discover_claude_desktop_scope_dirs

                rel_under_3p = Path(*Path(rel).parts[1:])
                real_dirs = discover_claude_desktop_scope_dirs(target_root, subdir="local-agent-mode-sessions")
                side_rel = sess.get("sidecar_relative_path")
                if real_dirs and DEFAULT_3P_DEVICE_ID in rel_under_3p.parts:
                    tail_parts = rel_under_3p.parts[3:] if len(rel_under_3p.parts) >= 4 else (rel_under_3p.parent.name, rel_under_3p.name)
                    for rdir in real_dirs:
                        ops.append((src, ensure_within_root(rdir.joinpath(*tail_parts), target_root), "desktop-3p-audit"))
                        if side_rel:
                            side_src = ensure_within_root(bundle_root / side_rel, bundle_root)
                            side_under_3p = Path(*Path(side_rel).parts[1:])
                            ops.append((side_src, ensure_within_root(rdir / side_under_3p.name, target_root), "desktop-3p-sidecar"))
                else:
                    ops.append((src, ensure_within_root(target_root / rel_under_3p, target_root), "desktop-3p-audit"))
                    if side_rel:
                        side_src = ensure_within_root(bundle_root / side_rel, bundle_root)
                        ops.append((side_src, ensure_within_root(target_root / Path(*Path(side_rel).parts[1:]), target_root), "desktop-3p-sidecar"))
        elif lane == "codex":
            rel_parts = Path(rel).parts
            rel_under_codex = Path(*rel_parts[1:]) if len(rel_parts) >= 2 and rel_parts[0] == "codex_sessions" else (Path("sessions") / Path(rel).name)
            dst = ensure_within_root(target_root / rel_under_codex, target_root)
            ops.append((src, dst, "codex-rollout"))
        elif lane == "antigravity":
            rel_under_ag = Path(*Path(rel).parts[1:])
            dst = ensure_within_root(target_root / rel_under_ag, target_root)
            ops.append((src, dst, "antigravity-transcript"))
            full_src = src.with_name("transcript_full.jsonl")
            if full_src.is_file():
                ops.append((full_src, dst.with_name("transcript_full.jsonl"), "antigravity-transcript-full"))
            side_rel = sess.get("sidecar_relative_path")
            if side_rel:
                side_src = ensure_within_root(bundle_root / side_rel, bundle_root)
                ops.append((side_src, ensure_within_root(target_root / Path(*Path(side_rel).parts[1:]), target_root), "antigravity-meta"))
        elif lane == "cursor":
            db_dst = ensure_within_root(target_root / "User" / "globalStorage" / "state.vscdb", target_root)
            ops.append((src, db_dst, "cursor-vscdb-merge"))
        elif lane == "opencode":
            split_paths = sess.get("split_relative_paths") or []
            if split_paths:
                for sp_rel in split_paths:
                    sp_src = ensure_within_root(bundle_root / sp_rel, bundle_root)
                    sp_under = Path(*Path(sp_rel).parts[1:])
                    ops.append((sp_src, ensure_within_root(target_root / sp_under, target_root), "opencode-split-file"))
            else:
                dst = ensure_within_root(target_root / "storage" / "session" / Path(rel).name, target_root)
                ops.append((src, dst, "opencode-session"))
            db_dst = ensure_within_root(target_root / "opencode.db", target_root)
            ops.append((src, db_dst, "opencode-db-merge"))
        elif lane == "pi":
            parts = Path(rel).parts
            project_key = parts[1] if len(parts) >= 2 else "default"
            pi_agent_base = target_root if target_root.name == "agent" else (target_root / "agent")
            dst = ensure_within_root(pi_agent_base / "sessions" / project_key / Path(rel).name, target_root)
            ops.append((src, dst, "pi-session"))
        elif lane == "dsh":
            rel_parts = Path(rel).parts
            rel_under_dsh = Path(*rel_parts[1:]) if len(rel_parts) >= 2 and rel_parts[0] == "dsh_sessions" else Path(Path(rel).name)
            dst = ensure_within_root(target_root / "sessions" / rel_under_dsh, target_root)
            ops.append((src, dst, "dsh-v4-session"))
            zstd_rel = sess.get("zstd_relative_path")
            if zstd_rel and (bundle_root / zstd_rel).is_file():
                zsrc = ensure_within_root(bundle_root / zstd_rel, bundle_root)
                zparts = Path(zstd_rel).parts
                zunder = Path(*zparts[1:]) if len(zparts) >= 2 and zparts[0] == "dsh_sessions" else Path(Path(zstd_rel).name)
                zdst = ensure_within_root(target_root / "sessions" / zunder, target_root)
                ops.append((zsrc, zdst, "dsh-v4-session-zstd"))
        elif lane == "gemini-cli":
            from .ecosystem import resolve_gemini_project_slug

            ws_cwd = str(sess.get("cwd") or "")
            resolved_slug = resolve_gemini_project_slug(target_root, ws_cwd) if ws_cwd else Path(rel).parts[2]
            dst = ensure_within_root(target_root / "tmp" / resolved_slug / "chats" / Path(rel).name, target_root)
            ops.append((src, dst, "gemini-cli-session"))
        elif lane == "cline-roo":
            sid = sess.get("session_id") or Path(rel).parent.name
            dst = ensure_within_root(target_root / "tasks" / sid / "api_conversation_history.json", target_root)
            ops.append((src, dst, "cline-roo-task"))
            data_api_dst = ensure_within_root(target_root / "data" / "tasks" / sid / "api_conversation_history.json", target_root)
            ops.append((src, data_api_dst, "cline-roo-task"))
            ui_rel = sess.get("ui_messages_relative_path")
            if ui_rel:
                ui_src = ensure_within_root(bundle_root / ui_rel, bundle_root)
                data_ui_dst = ensure_within_root(target_root / "data" / "tasks" / sid / "ui_messages.json", target_root)
                ops.append((ui_src, data_ui_dst, "cline-ui-messages"))
            db_dst = ensure_within_root(target_root / "data" / "db" / "sessions.db", target_root)
            ops.append((src, db_dst, "cline-db-merge"))
        elif lane == "goose":
            dst = ensure_within_root(target_root / "sessions" / Path(rel).name, target_root)
            ops.append((src, dst, "goose-session"))
            db_dst = ensure_within_root(target_root / "sessions" / "sessions.db", target_root)
            ops.append((src, db_dst, "goose-db-merge"))
        elif lane == "continue":
            dst = ensure_within_root(target_root / "sessions" / Path(rel).name, target_root)
            ops.append((src, dst, "continue-session"))
        elif lane == "zed":
            dst = ensure_within_root(target_root / "threads" / Path(rel).name, target_root)
            ops.append((src, dst, "zed-thread"))
            db_dst = ensure_within_root(target_root / "threads" / "threads.db", target_root)
            ops.append((src, db_dst, "zed-threads-db-merge"))
        elif lane == "aider":
            total_aider = len(manifest.get("target_sessions", []))
            fname = ".aider.chat.history.md" if total_aider == 1 else f".aider.chat.history.{sess.get('session_id', 'imported')}.md"
            dst = ensure_within_root(target_root / fname, target_root)
            ops.append((src, dst, "aider-history"))
        elif lane == "workbuddy":
            from .harnesses_extended import workbuddy_project_dir_name

            wb_cwd = str(sess.get("cwd") or "")
            wb_proj_key = workbuddy_project_dir_name(wb_cwd) if wb_cwd else "workspace"
            proj_dst = ensure_within_root(target_root / "projects" / wb_proj_key / Path(rel).name, target_root)
            ops.append((src, proj_dst, "workbuddy-project-session"))
            db_dst = ensure_within_root(target_root / "workbuddy.db", target_root)
            ops.append((src, db_dst, "workbuddy-db-merge"))
        elif lane == "t3code":
            db_dst = ensure_within_root(target_root / "userdata" / "statev2.sqlite", target_root)
            ops.append((src, db_dst, "t3code-statev2-merge"))
        elif lane == "kiro":
            dst = ensure_within_root(target_root / "sessions" / "cli" / Path(rel).name, target_root)
            ops.append((src, dst, "kiro-session"))
            db_dst = ensure_within_root(target_root / "data.sqlite3", target_root)
            ops.append((src, db_dst, "kiro-db-merge"))
        elif lane == "amp":
            dst = ensure_within_root(target_root / "threads" / Path(rel).name, target_root)
            ops.append((src, dst, "amp-thread"))
        elif lane == "trae":
            dst = ensure_within_root(target_root / "trajectories" / Path(rel).name, target_root)
            ops.append((src, dst, "trae-trajectory"))
        elif lane == "warp-oz":
            dst = ensure_within_root(target_root / "sessions" / Path(rel).name, target_root)
            ops.append((src, dst, "warp-oz-session"))
        elif lane == "windsurf":
            dst = ensure_within_root(target_root / "cascade" / Path(rel).name, target_root)
            ops.append((src, dst, "windsurf-cascade"))

    # Companion index / registry files for codex, continue, & gemini-cli
    if lane == "codex":
        codex_idx = bundle_root / "codex_sessions" / "session_index.jsonl"
        if codex_idx.is_file():
            ops.append((codex_idx, ensure_within_root(target_root / "session_index.jsonl", target_root), "codex-session-index-merge"))
    elif lane == "continue":
        cont_idx = bundle_root / "continue_sessions" / "sessions.json"
        if cont_idx.is_file():
            ops.append((cont_idx, ensure_within_root(target_root / "sessions" / "sessions.json", target_root), "continue-sessions-index-merge"))
    elif lane == "gemini-cli":
        g_tmp = bundle_root / "gemini_sessions" / "tmp"
        if g_tmp.is_dir():
            for pr in sorted(g_tmp.glob("*/.project_root")):
                if pr.is_file():
                    rel_pr = pr.relative_to(bundle_root / "gemini_sessions")
                    ops.append((pr, ensure_within_root(target_root / rel_pr, target_root), "gemini-project-root"))
        g_proj = bundle_root / "gemini_sessions" / "projects.json"
        if g_proj.is_file():
            ops.append((g_proj, ensure_within_root(target_root / "projects.json", target_root), "gemini-projects-merge"))

    if include_skills and (bundle_root / "resources" / "skills").is_dir():
        skills_src = bundle_root / "resources" / "skills"
        raw_skills_root = target_root / _target_skills_subdir(lane, target_root)
        if raw_skills_root.is_symlink():
            raise PermissionError(f"refusing to overwrite hub-managed symlink skills directory: {raw_skills_root}")
        skills_dst_root = ensure_within_root(raw_skills_root, target_root)
        for sf in sorted(skills_src.rglob("*")):
            if sf.is_file() and not sf.is_symlink():
                rel_sf = sf.relative_to(skills_src)
                raw_dst_sf = skills_dst_root / rel_sf
                if raw_dst_sf.is_symlink() or any(
                    (skills_dst_root / Path(*rel_sf.parts[:i])).is_symlink()
                    for i in range(1, len(rel_sf.parts))
                ):
                    raise PermissionError(f"refusing to overwrite hub-managed symlink skill path: {raw_dst_sf}")
                ops.append((ensure_within_root(sf, skills_src), ensure_within_root(raw_dst_sf, skills_dst_root), "skill-file"))

    if include_mcp:
        mcp_json_src = bundle_root / "resources" / "mcp.sanitized.json"
        has_servers = False
        if mcp_json_src.is_file():
            try:
                parsed_mcp = json.loads(mcp_json_src.read_text(encoding="utf-8-sig"))
                has_servers = isinstance(parsed_mcp, dict) and bool(parsed_mcp.get("mcpServers"))
            except (OSError, json.JSONDecodeError):
                has_servers = False
        if has_servers:
            mcp_bundle_rel, mcp_target_rel, mcp_kind = _target_mcp_relpath(lane)
            mcp_src = bundle_root / mcp_bundle_rel
            if mcp_src.is_file():
                raw_mcp_dst = target_root / mcp_target_rel
                if raw_mcp_dst.is_symlink():
                    raise PermissionError(f"refusing to overwrite hub-managed symlink MCP config: {raw_mcp_dst}")
                ops.append((ensure_within_root(mcp_src, bundle_root), ensure_within_root(raw_mcp_dst, target_root), mcp_kind))

    if include_instructions and (bundle_root / "resources" / "instructions").is_dir():
        inst_src = bundle_root / "resources" / "instructions"
        inst_dst_root = ensure_within_root(target_root / "instructions", target_root)
        for inf in sorted(inst_src.rglob("*")):
            if inf.is_file() and not inf.is_symlink():
                rel_inf = inf.relative_to(inst_src)
                ops.append((ensure_within_root(inf, inst_src), ensure_within_root(inst_dst_root / rel_inf, inst_dst_root), "instruction-file"))

    for _src_op, dst_op, _kind_op in ops:
        assert_not_live_t3_userdata_path(dst_op)

    return ops


def _expand_sqlite_companions(paths: list[Path], root: Path) -> list[Path]:
    """Include SQLite `-wal` and `-shm` companion paths for any SQLite DB destination."""
    out: list[Path] = []
    seen: set[Path] = set()
    for p in paths:
        for cand in (
            [p, p.with_name(p.name + "-wal"), p.with_name(p.name + "-shm")]
            if p.suffix in {".sqlite", ".sqlite3", ".db", ".vscdb"}
            else [p]
        ):
            try:
                safe = ensure_within_root(cand, root)
            except ValueError:
                continue
            if safe not in seen:
                seen.add(safe)
                out.append(safe)
    return out


def _create_scoped_backup(
    root: Path,
    touched_paths: list[Path],
    archive_path: Path,
) -> dict[str, Any]:
    """Archive ONLY pre-existing files in `touched_paths` (plus SQLite WAL/SHM companions) into a `0o600` tar.gz.

    Never touches or wipes unrelated files in live Harness homes (e.g. `~/.t3/tools`, `~/.codex`).
    """
    ensure_private_dir(archive_path.parent)
    expanded = _expand_sqlite_companions(touched_paths, root)
    created_rel: list[str] = []
    modified_meta: list[dict[str, Any]] = []
    with tarfile.open(archive_path, "w:gz") as tf:
        for p in sorted(expanded):
            rel = p.relative_to(root).as_posix()
            if p.is_file() and not p.is_symlink():
                tf.add(p, arcname=rel, recursive=False)
                modified_meta.append(
                    {
                        "rel_path": rel,
                        "sha256": sha256_file(p),
                        "mode": p.stat().st_mode & 0o777,
                    }
                )
            else:
                created_rel.append(rel)
    try:
        archive_path.chmod(0o600)
    except OSError:
        pass
    h = hashlib.sha256()
    for item in modified_meta:
        h.update(f"{item['rel_path']}\x00{item['sha256']}\n".encode("utf-8"))
    return {
        "backup_sha256": sha256_file(archive_path),
        "backup_bytes": archive_path.stat().st_size if archive_path.is_file() else 0,
        "scoped_pre_sha256": h.hexdigest(),
        "created_rel_paths": created_rel,
        "modified_files": modified_meta,
    }


def apply_bundle(
    bundle_dir: str | Path,
    *,
    target_root: str | Path,
    claude_dir: str | Path | None = None,
    tx_dir: str | Path | None = None,
    apply: bool = False,
    on_collision: str = "refuse",  # refuse | skip | rename
    include_skills: bool = False,
    include_mcp: bool = False,
    include_instructions: bool = False,
    gate_config: GateConfig | None = None,
    allow_cloud_sync_path: str | Path | None = None,
    allow_experimental: bool = False,
    on_progress: Callable[[str, int, int, str], None] | None = None,
    cleanup_backup_after_verify: bool = False,
    auto_prune_keep: int | None = DEFAULT_MAX_KEEP_TRANSACTIONS,
) -> dict[str, Any]:
    """Dry-run or transactionally apply a verified bundle to `target_root` with backup & verification."""
    if on_collision not in {"refuse", "skip", "rename"}:
        raise ValueError(f"invalid on_collision policy: {on_collision}")

    assert_not_live_t3_userdata_path(bundle_dir)
    assert_not_live_t3_userdata_path(target_root)
    if claude_dir is not None:
        assert_not_live_t3_userdata_path(claude_dir)
    if tx_dir is not None:
        assert_not_live_t3_userdata_path(tx_dir)

    broot = safe_expanduser(bundle_dir).resolve()
    troot = safe_expanduser(target_root).resolve()
    croot = safe_expanduser(claude_dir).resolve() if claude_dir else None

    assert_not_live_t3_userdata_path(broot)
    assert_not_live_t3_userdata_path(broot / ".transactions")
    assert_not_live_t3_userdata_path(troot)
    if croot is not None:
        assert_not_live_t3_userdata_path(croot)
    if tx_dir is not None:
        assert_not_live_t3_userdata_path(safe_expanduser(tx_dir))

    # Pre-check bundle integrity
    bcheck = verify_bundle(broot)
    if not bcheck["ok"]:
        raise ValueError(f"refusing to apply invalid bundle: {bcheck['errors']}")

    manifest = json.loads((broot / "manifest.json").read_text(encoding="utf-8"))
    lane = str(manifest.get("target_lane") or "claude-code")
    if lane == "antigravity":
        assert_not_live_t3_userdata_path(troot.parent / "config")
    assert_tier_c_live_guard(lane, troot, allow_experimental=allow_experimental)

    ops = _plan_apply_operations(
        broot,
        manifest,
        target_root=troot,
        claude_dir=croot,
        include_skills=include_skills,
        include_mcp=include_mcp,
        include_instructions=include_instructions,
    )

    # Check collisions deterministically before mutating anything
    resolved_ops: list[dict[str, Any]] = []
    collisions: list[str] = []
    ag_cid_collisions_checked: dict[str, list[str]] = {}
    ag_cid_remap: dict[str, str] = {}
    d3p_lam_collisions_checked: dict[tuple[Path, str], list[str]] = {}
    d3p_lam_remap: dict[tuple[Path, str], str] = {}
    pre_existing_oc_storage_sids: set[str] = set()
    if lane == "opencode":
        oc_sess_dir = troot / "storage" / "session"
        if oc_sess_dir.is_dir():
            for sf in oc_sess_dir.rglob("*.json"):
                if sf.is_file():
                    pre_existing_oc_storage_sids.add(sf.stem)
        oc_msg_dir = troot / "storage" / "message"
        if oc_msg_dir.is_dir():
            for md in oc_msg_dir.iterdir():
                if md.is_dir():
                    pre_existing_oc_storage_sids.add(md.name)

    for src, dst, kind in ops:
        final_dst = dst
        action = "create"
        if lane == "antigravity" and kind in {"antigravity-transcript", "antigravity-transcript-full", "antigravity-meta"}:
            brain_root = troot / "brain"
            rel_under_brain = dst.relative_to(brain_root)
            orig_cid = rel_under_brain.parts[0]
            sub_rel = Path(*rel_under_brain.parts[1:])
            if orig_cid not in ag_cid_collisions_checked:
                cid_cols = _detect_antigravity_cid_collisions(troot, orig_cid)
                ag_cid_collisions_checked[orig_cid] = cid_cols
                for col_entry in cid_cols:
                    if col_entry not in collisions:
                        collisions.append(col_entry)
                if cid_cols and on_collision == "rename":
                    new_cid = str(uuid.uuid4())
                    while _detect_antigravity_cid_collisions(troot, new_cid) or new_cid in ag_cid_remap.values():
                        new_cid = str(uuid.uuid4())
                    ag_cid_remap[orig_cid] = new_cid
            if ag_cid_collisions_checked[orig_cid]:
                if on_collision == "refuse":
                    action = "collision_refused"
                elif on_collision == "skip":
                    action = "skip_existing"
                elif on_collision == "rename":
                    final_dst = ensure_within_root(brain_root / ag_cid_remap[orig_cid] / sub_rel, troot)
                    action = "create_renamed"
        elif kind in {"desktop-3p-audit", "desktop-3p-sidecar"}:
            if kind == "desktop-3p-audit":
                scope_dir = dst.parent.parent
                orig_local_sid = dst.parent.name
            else:
                scope_dir = dst.parent
                orig_local_sid = dst.stem
            lam_key = (scope_dir, orig_local_sid)
            if lam_key not in d3p_lam_collisions_checked:
                lam_cols: list[str] = []
                cand_side = scope_dir / f"{orig_local_sid}.json"
                cand_dir = scope_dir / orig_local_sid
                cand_audit = cand_dir / "audit.jsonl"
                if cand_side.exists():
                    lam_cols.append(str(cand_side))
                if cand_audit.exists():
                    lam_cols.append(str(cand_audit))
                elif cand_dir.exists():
                    lam_cols.append(str(cand_dir))
                d3p_lam_collisions_checked[lam_key] = lam_cols
                for col_entry in lam_cols:
                    if col_entry not in collisions:
                        collisions.append(col_entry)
                if lam_cols and on_collision == "rename":
                    new_local_sid = f"local_{uuid.uuid4()}"
                    while (
                        (scope_dir / f"{new_local_sid}.json").exists()
                        or (scope_dir / new_local_sid).exists()
                        or new_local_sid in d3p_lam_remap.values()
                    ):
                        new_local_sid = f"local_{uuid.uuid4()}"
                    d3p_lam_remap[lam_key] = new_local_sid
            if d3p_lam_collisions_checked[lam_key]:
                if on_collision == "refuse":
                    action = "collision_refused"
                elif on_collision == "skip":
                    action = "skip_existing"
                elif on_collision == "rename":
                    new_local_sid = d3p_lam_remap[lam_key]
                    if kind == "desktop-3p-audit":
                        final_dst = ensure_within_root(scope_dir / new_local_sid / dst.name, troot)
                    else:
                        final_dst = ensure_within_root(scope_dir / f"{new_local_sid}{dst.suffix}", troot)
                    action = "create_renamed"
        elif dst.exists():
            if kind == "mcp-json-merge":
                action = "merge_existing"
                try:
                    cur_mcp_doc = json.loads(dst.read_text(encoding="utf-8-sig"))
                    add_mcp_doc = json.loads(src.read_text(encoding="utf-8-sig"))
                    cur_srvs = cur_mcp_doc.get("mcpServers") if isinstance(cur_mcp_doc, dict) and isinstance(cur_mcp_doc.get("mcpServers"), dict) else {}
                    add_srvs = add_mcp_doc.get("mcpServers") if isinstance(add_mcp_doc, dict) and isinstance(add_mcp_doc.get("mcpServers"), dict) else {}
                    overlap = sorted(set(cur_srvs.keys()) & set(add_srvs.keys()))
                    if overlap:
                        collisions.append(f"{dst} (mcpServers: {', '.join(overlap)})")
                        if on_collision == "refuse":
                            action = "collision_refused"
                except (OSError, json.JSONDecodeError):
                    collisions.append(f"{dst} (unreadable_json)")
                    if on_collision == "refuse":
                        action = "collision_refused"
            elif kind in {
                "codex-session-index-merge",
                "continue-sessions-index-merge",
                "gemini-projects-merge",
            }:
                action = "merge_existing"
            elif kind in {
                "cursor-vscdb-merge",
                "t3code-statev2-merge",
                "workbuddy-db-merge",
                "opencode-db-merge",
                "goose-db-merge",
                "cline-db-merge",
                "zed-threads-db-merge",
                "kiro-db-merge",
            }:
                db_cols = _detect_db_merge_collisions(src, dst, kind)
                if db_cols:
                    collisions.extend(db_cols)
                    action = "collision_refused" if on_collision == "refuse" else "merge_existing"
                else:
                    action = "merge_existing"
            elif kind == "gemini-project-root":
                action = "skip_existing"
            else:
                collisions.append(str(dst))
                if on_collision == "refuse":
                    action = "collision_refused"
                elif on_collision == "skip":
                    action = "skip_existing"
                elif on_collision == "rename":
                    suffix = uuid.uuid4().hex[:8]
                    final_dst = dst.with_name(f"{dst.stem}-nexus-{suffix}{dst.suffix}")
                    action = "create_renamed"
        assert_not_live_t3_userdata_path(dst)
        assert_not_live_t3_userdata_path(final_dst)
        resolved_ops.append(
            {
                "kind": kind,
                "src": str(src),
                "dst": str(final_dst),
                "original_dst": str(dst),
                "action": action,
                "src_sha256": sha256_file(src),
            }
        )

    plan_summary = {
        "schema": "nexus-memory.apply-plan.v1",
        "dry_run": not apply,
        "bundle": str(broot),
        "target_root": str(troot),
        "claude_dir": str(croot) if croot else None,
        "target_lane": manifest.get("target_lane"),
        "on_collision": on_collision,
        "operation_count": len(resolved_ops),
        "collisions": collisions,
        "operations": resolved_ops,
    }

    if not apply:
        return plan_summary

    # Stage 1 & 2 Write Gate check
    for write_root in [troot, *([croot] if croot else [])]:
        gate = check_write_gate(write_root, gate_config=gate_config, allow_cloud_sync_path=allow_cloud_sync_path)
        if not gate.allowed:
            raise PermissionError(f"write gate blocked apply on {write_root}: {gate.reason}")

    if collisions and on_collision == "refuse":
        raise FileExistsError(
            f"collision policy 'refuse' blocked apply; {len(collisions)} destination path(s) already exist: {collisions[:3]}"
        )

    tx_id = f"tx-{datetime.now(UTC).strftime('%Y%m%dT%H%M%SZ')}-{uuid.uuid4().hex[:8]}"
    journal_root = safe_expanduser(tx_dir).resolve() if tx_dir else (broot / ".transactions" / tx_id)
    assert_not_live_t3_userdata_path(journal_root)
    ensure_private_dir(journal_root)

    # Record scoped pre-apply pristine backups (only touched files + SQLite WAL/SHM companions; never wipes unrelated files!)
    if on_progress is not None:
        on_progress("backup", 0, 1, "正在打包 0600 写前备份…")
    ensure_private_dir(troot)
    primary_touched = [
        Path(op["dst"])
        for op in resolved_ops
        if op["action"] != "skip_existing" and Path(op["dst"]).resolve().is_relative_to(troot)
    ]
    if lane == "codex":
        for extra_db in (
            troot / "state_5.sqlite",
            troot / "thread_history_1.sqlite",
            troot / ".codex-global-state.sqlite",
        ):
            if extra_db.is_file():
                primary_touched.append(extra_db)
    elif lane == "antigravity":
        primary_touched.append(troot / "conversation_summaries.db")
        primary_touched.append(troot / "agyhub_summaries_proto.pb")
        for op in resolved_ops:
            if op["action"] != "skip_existing" and op["kind"] == "antigravity-transcript":
                tp = Path(op["dst"])
                cdir = tp.parents[2] if tp.parent.name == "logs" else tp.parent
                cid = cdir.name
                primary_touched.append(troot / "conversations" / f"{cid}.db")
                primary_touched.append(troot / "annotations" / f"{cid}.pbtxt")
    backup_tar = journal_root / "pristine_target_backup.tar.gz"
    primary_bk = _create_scoped_backup(troot, primary_touched, backup_tar)
    backup_sha = primary_bk["backup_sha256"]
    pre_count = len(primary_bk["modified_files"])
    pre_sha = primary_bk["scoped_pre_sha256"]

    ag_cfg_backup: dict[str, Any] | None = None
    ag_app_storage_backup: dict[str, Any] | None = None
    ag_cfg_pre_files: set[str] = set()
    ag_cfg_root = troot.parent / "config"
    if lane == "antigravity" and troot.parent.name == ".gemini":
        ag_cfg_touched: list[Path] = []
        if ag_cfg_root.is_dir():
            cfg_cand = ag_cfg_root / "config.json"
            if cfg_cand.is_file() and not cfg_cand.is_symlink():
                ag_cfg_touched.append(cfg_cand)
            proj_dir = ag_cfg_root / "projects"
            if proj_dir.is_dir():
                for pf in sorted(proj_dir.glob("*.json")):
                    if pf.is_file() and not pf.is_symlink():
                        ag_cfg_touched.append(pf)
            ag_cfg_pre_files = {p.relative_to(ag_cfg_root).as_posix() for p in ag_cfg_touched}
        ag_cfg_tar = journal_root / "pristine_antigravity_config_backup.tar.gz"
        ag_cfg_bk = _create_scoped_backup(ag_cfg_root, ag_cfg_touched, ag_cfg_tar)
        ag_cfg_backup = {
            "root": str(ag_cfg_root),
            "rollback_mode": "scoped",
            "pre_file_count": len(ag_cfg_bk["modified_files"]),
            "pre_tree_sha256": ag_cfg_bk["scoped_pre_sha256"],
            "backup_archive": str(ag_cfg_tar),
            "backup_sha256": ag_cfg_bk["backup_sha256"],
            "created_rel_paths": list(ag_cfg_bk["created_rel_paths"]),
            "modified_files": ag_cfg_bk["modified_files"],
        }

        ag_app_storage_file = _resolve_antigravity_app_storage_file(troot)
        if ag_app_storage_file is not None:
            assert_not_live_t3_userdata_path(ag_app_storage_file)
            ag_app_root = ag_app_storage_file.parent
            ag_app_tar = journal_root / "pristine_antigravity_app_storage_backup.tar.gz"
            ag_app_bk = _create_scoped_backup(ag_app_root, [ag_app_storage_file], ag_app_tar)
            ag_app_storage_backup = {
                "root": str(ag_app_root),
                "rollback_mode": "scoped",
                "pre_file_count": len(ag_app_bk["modified_files"]),
                "pre_tree_sha256": ag_app_bk["scoped_pre_sha256"],
                "backup_archive": str(ag_app_tar),
                "backup_sha256": ag_app_bk["backup_sha256"],
                "created_rel_paths": list(ag_app_bk["created_rel_paths"]),
                "modified_files": ag_app_bk["modified_files"],
            }

    extra_backup: dict[str, Any] | None = None
    if croot is not None:
        ensure_private_dir(croot)
        c_touched = [
            Path(op["dst"])
            for op in resolved_ops
            if op["action"] != "skip_existing" and Path(op["dst"]).resolve().is_relative_to(croot)
        ]
        c_backup_tar = journal_root / "pristine_claude_backup.tar.gz"
        c_bk = _create_scoped_backup(croot, c_touched, c_backup_tar)
        extra_backup = {
            "root": str(croot),
            "rollback_mode": "scoped",
            "pre_file_count": len(c_bk["modified_files"]),
            "pre_tree_sha256": c_bk["scoped_pre_sha256"],
            "backup_archive": str(c_backup_tar),
            "backup_sha256": c_bk["backup_sha256"],
            "created_rel_paths": c_bk["created_rel_paths"],
            "modified_files": c_bk["modified_files"],
        }
    if on_progress is not None:
        on_progress("backup", 1, 1, "0600 原始备份已完成")

    def _compute_total_backup_bytes() -> int:
        return (
            int(primary_bk.get("backup_bytes") or 0)
            + (
                int(Path(extra_backup["backup_archive"]).stat().st_size)
                if extra_backup and Path(extra_backup["backup_archive"]).is_file()
                else 0
            )
            + (
                int(Path(ag_cfg_backup["backup_archive"]).stat().st_size)
                if ag_cfg_backup and Path(ag_cfg_backup["backup_archive"]).is_file()
                else 0
            )
            + (
                int(Path(ag_app_storage_backup["backup_archive"]).stat().st_size)
                if ag_app_storage_backup and Path(ag_app_storage_backup["backup_archive"]).is_file()
                else 0
            )
        )

    def _sync_ag_cfg_created_paths() -> None:
        if lane != "antigravity" or not ag_cfg_root.is_dir() or ag_cfg_backup is None:
            return
        post_cfg_files: set[str] = set()
        cfg_cand = ag_cfg_root / "config.json"
        if cfg_cand.is_file() and not cfg_cand.is_symlink():
            post_cfg_files.add(cfg_cand.relative_to(ag_cfg_root).as_posix())
        proj_dir = ag_cfg_root / "projects"
        if proj_dir.is_dir():
            for pf in sorted(proj_dir.glob("*.json")):
                if pf.is_file() and not pf.is_symlink():
                    post_cfg_files.add(pf.relative_to(ag_cfg_root).as_posix())
        newly_created_cfg = sorted(post_cfg_files - ag_cfg_pre_files)
        existing_created = set(ag_cfg_backup.get("created_rel_paths", []))
        for rel_c in newly_created_cfg:
            if rel_c not in existing_created:
                ag_cfg_backup["created_rel_paths"].append(rel_c)

    # Write initial in_progress transaction receipt BEFORE executing any target mutations
    tx_record: dict[str, Any] = {
        "schema": "nexus-memory.transaction.v2",
        "status": "in_progress",
        "rollback_mode": "scoped",
        "transaction_id": tx_id,
        "applied_at": datetime.now(UTC).isoformat(),
        "bundle": str(broot),
        "target_lane": manifest.get("target_lane"),
        "target_root": str(troot),
        "pre_file_count": pre_count,
        "pre_tree_sha256": pre_sha,
        "post_file_count": 0,
        "post_tree_sha256": "",
        "backup_archive": str(backup_tar),
        "backup_sha256": backup_sha,
        "backup_bytes": _compute_total_backup_bytes(),
        "created_rel_paths": primary_bk["created_rel_paths"],
        "modified_files": primary_bk["modified_files"],
        "claude_dir_backup": extra_backup,
        "antigravity_config_backup": ag_cfg_backup,
        "antigravity_app_storage_backup": ag_app_storage_backup,
        "written_files": [],
        "journal_dir": str(journal_root),
    }
    atomic_write_json(journal_root / "transaction.json", tx_record, mode=0o600)

    # Execute atomic writes (batching all t3code-statev2-merge ops per SQLite DB into ONE transaction!)
    written_files: list[dict[str, Any]] = []
    active_ops = [op for op in resolved_ops if op["action"] != "skip_existing"]
    total_ops = len(active_ops)
    done_ops = 0

    t3_groups: dict[str, list[dict[str, Any]]] = {}
    wb_groups: dict[str, list[dict[str, Any]]] = {}
    oc_groups: dict[str, list[dict[str, Any]]] = {}
    goose_groups: dict[str, list[dict[str, Any]]] = {}
    cline_groups: dict[str, list[dict[str, Any]]] = {}
    zed_groups: dict[str, list[dict[str, Any]]] = {}
    kiro_groups: dict[str, list[dict[str, Any]]] = {}
    other_ops: list[dict[str, Any]] = []
    for op in active_ops:
        k = op["kind"]
        if k == "t3code-statev2-merge":
            t3_groups.setdefault(str(op["dst"]), []).append(op)
        elif k == "workbuddy-db-merge":
            wb_groups.setdefault(str(op["dst"]), []).append(op)
        elif k == "opencode-db-merge":
            oc_groups.setdefault(str(op["dst"]), []).append(op)
        elif k == "goose-db-merge":
            goose_groups.setdefault(str(op["dst"]), []).append(op)
        elif k == "cline-db-merge":
            cline_groups.setdefault(str(op["dst"]), []).append(op)
        elif k == "zed-threads-db-merge":
            zed_groups.setdefault(str(op["dst"]), []).append(op)
        elif k == "kiro-db-merge":
            kiro_groups.setdefault(str(op["dst"]), []).append(op)
        else:
            other_ops.append(op)

    try:
        # Execute other_ops before DB merges that reference task paths (e.g. cline-db-merge)
        for op in other_ops:
            src = Path(op["src"])
            dst = Path(op["dst"])
            assert_not_live_t3_userdata_path(dst)
            if op["action"] == "merge_existing" and op["kind"] == "codex-session-index-merge":
                existing_lines = [l for l in dst.read_text(encoding="utf-8", errors="replace").splitlines() if l.strip()]
                existing_ids: set[str] = set()
                for ln in existing_lines:
                    try:
                        obj = json.loads(ln)
                        if isinstance(obj, dict) and obj.get("id"):
                            existing_ids.add(str(obj["id"]))
                    except json.JSONDecodeError:
                        continue
                new_lines = list(existing_lines)
                for ln in src.read_text(encoding="utf-8").splitlines():
                    if not ln.strip():
                        continue
                    try:
                        obj = json.loads(ln)
                        if isinstance(obj, dict) and str(obj.get("id") or "") not in existing_ids:
                            new_lines.append(ln.strip())
                    except json.JSONDecodeError:
                        continue
                atomic_write_bytes(dst, ("\n".join(new_lines) + "\n").encode("utf-8"), mode=0o600)
            elif op["action"] == "merge_existing" and op["kind"] == "continue-sessions-index-merge":
                try:
                    cur_arr = json.loads(dst.read_text(encoding="utf-8-sig"))
                    if not isinstance(cur_arr, list):
                        cur_arr = []
                except (json.JSONDecodeError, OSError):
                    cur_arr = []
                add_arr = json.loads(src.read_text(encoding="utf-8-sig"))
                seen_cids = {str(item.get("sessionId")) for item in cur_arr if isinstance(item, dict) and item.get("sessionId")}
                merged_arr = list(cur_arr)
                for item in add_arr if isinstance(add_arr, list) else []:
                    if isinstance(item, dict) and str(item.get("sessionId") or "") not in seen_cids:
                        merged_arr.append(item)
                        if item.get("sessionId"):
                            seen_cids.add(str(item["sessionId"]))
                atomic_write_json(dst, merged_arr, mode=0o600)
            elif op["kind"] == "cursor-vscdb-merge":
                payload = json.loads(src.read_text(encoding="utf-8-sig"))
                ensure_private_dir(dst.parent)
                conn = sqlite3.connect(dst, timeout=20.0)
                try:
                    conn.execute("CREATE TABLE IF NOT EXISTS cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)")
                    kv_col_decl = ""
                    for kv_info in conn.execute("PRAGMA table_info(cursorDiskKV)"):
                        if str(kv_info[1]).lower() == "value":
                            kv_col_decl = str(kv_info[2] or "").upper()
                            break
                    kv_use_blob = "BLOB" in kv_col_decl
                    ckey = str(payload["composer_key"])
                    composer_obj = dict(payload.get("composer") or {})
                    bubbles_obj = dict(payload.get("bubbles") or {})
                    existing = conn.execute("SELECT 1 FROM cursorDiskKV WHERE key = ?", (ckey,)).fetchone()
                    if existing and on_collision == "refuse":
                        raise FileExistsError(f"cursor composer key already exists in state.vscdb: {ckey}")
                    if existing and on_collision == "rename":
                        old_cid = str(composer_obj.get("composerId") or ckey.removeprefix("composerData:"))
                        new_cid = str(uuid.uuid4())
                        while conn.execute("SELECT 1 FROM cursorDiskKV WHERE key = ?", (f"composerData:{new_cid}",)).fetchone():
                            new_cid = str(uuid.uuid4())
                        ckey = f"composerData:{new_cid}"
                        composer_obj["composerId"] = new_cid
                        remapped_bubbles: dict[str, Any] = {}
                        old_prefix = f"bubbleId:{old_cid}:"
                        for bkey, bval in bubbles_obj.items():
                            bkey_str = str(bkey)
                            new_bkey = f"bubbleId:{new_cid}:{bkey_str[len(old_prefix):]}" if bkey_str.startswith(old_prefix) else bkey_str
                            remapped_bubbles[new_bkey] = bval
                        bubbles_obj = remapped_bubbles
                        existing = None
                    if not existing or on_collision != "skip":
                        comp_json = json.dumps(composer_obj, ensure_ascii=False)
                        conn.execute(
                            "INSERT OR REPLACE INTO cursorDiskKV (key, value) VALUES (?, ?)",
                            (ckey, comp_json.encode("utf-8") if kv_use_blob else comp_json),
                        )
                        for bkey, bval in bubbles_obj.items():
                            b_json = json.dumps(bval, ensure_ascii=False)
                            conn.execute(
                                "INSERT OR REPLACE INTO cursorDiskKV (key, value) VALUES (?, ?)",
                                (str(bkey), b_json.encode("utf-8") if kv_use_blob else b_json),
                            )
                        _upsert_cursor_item_table_composer(conn, composer_obj)
                    conn.commit()
                    try:
                        conn.execute("PRAGMA wal_checkpoint(PASSIVE)")
                    except sqlite3.Error:
                        pass
                finally:
                    conn.close()
                try:
                    dst.chmod(0o600)
                except OSError:
                    pass
            elif op["action"] == "merge_existing" and op["kind"] == "mcp-json-merge":
                if dst.is_symlink():
                    raise PermissionError(f"refusing to overwrite hub-managed symlink MCP config: {dst}")
                raw_cur = json.loads(dst.read_text(encoding="utf-8-sig"))
                if not isinstance(raw_cur, dict):
                    raise ValueError(f"refusing to merge MCP config into non-object JSON file: {dst}")
                add_obj = json.loads(src.read_text(encoding="utf-8-sig"))
                cur_servers = dict(raw_cur.get("mcpServers") or {}) if isinstance(raw_cur.get("mcpServers"), dict) else {}
                add_servers = add_obj.get("mcpServers") if isinstance(add_obj, dict) and isinstance(add_obj.get("mcpServers"), dict) else {}
                for srv_name, srv_cfg in add_servers.items():
                    if srv_name in cur_servers:
                        if on_collision == "refuse":
                            raise FileExistsError(f"MCP server already exists in {dst.name}: {srv_name}")
                        if on_collision == "skip":
                            continue
                        if on_collision == "rename":
                            cand_name = f"{srv_name}-nexus"
                            idx_r = 2
                            while cand_name in cur_servers:
                                cand_name = f"{srv_name}-nexus-{idx_r}"
                                idx_r += 1
                            cur_servers[cand_name] = srv_cfg
                    else:
                        cur_servers[srv_name] = srv_cfg
                raw_cur["mcpServers"] = cur_servers
                atomic_write_json(dst, raw_cur, mode=0o600)
            elif op["action"] == "merge_existing" and op["kind"] == "gemini-projects-merge":
                from .ecosystem import resolve_gemini_project_slug

                try:
                    cur_obj = json.loads(dst.read_text(encoding="utf-8-sig"))
                    if not isinstance(cur_obj, dict):
                        cur_obj = {"projects": {}}
                except (json.JSONDecodeError, OSError):
                    cur_obj = {"projects": {}}
                add_obj = json.loads(src.read_text(encoding="utf-8-sig"))
                projs = {k: v for k, v in (cur_obj.get("projects") or {}).items() if v != "default"}
                for k, v in (add_obj.get("projects") or {}).items():
                    if not isinstance(k, str) or not k.strip():
                        continue
                    if k not in projs:
                        slug = str(v) if isinstance(v, str) and v.strip() and v != "default" else resolve_gemini_project_slug(troot, k)
                        projs[k] = slug
                cur_obj["projects"] = projs
                atomic_write_json(dst, cur_obj, mode=0o600)
            else:
                if op["kind"] == "skill-file" and dst.is_symlink():
                    raise PermissionError(f"refusing to overwrite hub-managed symlink skill file: {dst}")
                if op["kind"] == "pi-session" and op["action"] == "create_renamed":
                    raw_lines = src.read_text(encoding="utf-8", errors="replace").splitlines()
                    if raw_lines:
                        try:
                            hdr = json.loads(raw_lines[0])
                            if isinstance(hdr, dict) and hdr.get("type") == "session":
                                hdr["id"] = dst.stem
                                raw_lines[0] = json.dumps(hdr, ensure_ascii=False)
                        except json.JSONDecodeError:
                            pass
                    atomic_write_bytes(dst, ("\n".join(raw_lines) + "\n").encode("utf-8"), mode=0o600)
                elif op["kind"] == "claude-code-transcript" and op["action"] == "create_renamed":
                    orig_sid_cc = Path(op.get("original_dst") or dst).stem
                    new_sid_cc = dst.stem
                    rewritten_cc: list[str] = []
                    for ln_cc in src.read_text(encoding="utf-8", errors="replace").splitlines():
                        if not ln_cc.strip():
                            continue
                        try:
                            obj_cc = json.loads(ln_cc)
                            if isinstance(obj_cc, dict) and obj_cc.get("sessionId") == orig_sid_cc:
                                obj_cc["sessionId"] = new_sid_cc
                            rewritten_cc.append(json.dumps(obj_cc, ensure_ascii=False))
                        except json.JSONDecodeError:
                            rewritten_cc.append(ln_cc)
                    atomic_write_bytes(dst, ("\n".join(rewritten_cc) + "\n").encode("utf-8"), mode=0o600)
                elif op["kind"] == "antigravity-meta" and op["action"] == "create_renamed":
                    new_ag_cid = dst.parent.name
                    try:
                        meta_ag_obj = json.loads(src.read_text(encoding="utf-8-sig"))
                    except json.JSONDecodeError:
                        meta_ag_obj = {}
                    if isinstance(meta_ag_obj, dict):
                        if "conversation_id" in meta_ag_obj:
                            meta_ag_obj["conversation_id"] = new_ag_cid
                        if "id" in meta_ag_obj:
                            meta_ag_obj["id"] = new_ag_cid
                        if "session_id" in meta_ag_obj:
                            meta_ag_obj["session_id"] = new_ag_cid
                        atomic_write_json(dst, meta_ag_obj, mode=0o600)
                    else:
                        atomic_copy_file(src, dst, mode=0o600)
                elif op["kind"] == "desktop-3p-sidecar" and op["action"] == "create_renamed":
                    orig_local_sid = Path(op.get("original_dst") or dst).stem
                    new_local_sid = dst.stem
                    try:
                        side_obj = json.loads(src.read_text(encoding="utf-8-sig"))
                    except json.JSONDecodeError:
                        side_obj = None
                    if isinstance(side_obj, dict):
                        side_obj["sessionId"] = new_local_sid
                        if (
                            isinstance(side_obj.get("cliSessionId"), str)
                            and side_obj["cliSessionId"] == orig_local_sid.removeprefix("local_")
                        ):
                            side_obj["cliSessionId"] = new_local_sid.removeprefix("local_")
                        atomic_write_json(dst, side_obj, mode=0o600)
                    else:
                        atomic_copy_file(src, dst, mode=0o600)
                elif op["kind"] == "desktop-3p-audit" and op["action"] == "create_renamed":
                    orig_local_sid = Path(op.get("original_dst") or dst).parent.name
                    new_local_sid = dst.parent.name
                    rewritten_audit: list[str] = []
                    for ln_a in src.read_text(encoding="utf-8", errors="replace").splitlines():
                        if not ln_a.strip():
                            continue
                        try:
                            obj_a = json.loads(ln_a)
                            if isinstance(obj_a, dict):
                                if obj_a.get("session_id") == orig_local_sid:
                                    obj_a["session_id"] = new_local_sid
                                if obj_a.get("sessionId") == orig_local_sid:
                                    obj_a["sessionId"] = new_local_sid
                            rewritten_audit.append(json.dumps(obj_a, ensure_ascii=False))
                        except json.JSONDecodeError:
                            rewritten_audit.append(ln_a)
                    out_audit = ("\n".join(rewritten_audit) + "\n") if rewritten_audit else ""
                    atomic_write_bytes(dst, out_audit.encode("utf-8"), mode=0o600)
                else:
                    atomic_copy_file(src, dst, mode=0o600)
            written_files.append({**op, "written_sha256": sha256_file(dst)})
            done_ops += 1
            if on_progress is not None:
                on_progress("apply", done_ops, max(total_ops, 1), dst.name)

        # Synchronize Claude Desktop 3P Code sidecar index `cliSessionId` and `sessionId` on collision rename
        if lane in {"claude-desktop-3p-code", "claude-desktop-3p-all"}:
            renamed_3p_sids: dict[str, str] = {}
            for wf in written_files:
                if wf.get("kind") == "claude-code-transcript" and wf.get("action") == "create_renamed":
                    orig_stem = Path(wf.get("original_dst") or wf["dst"]).stem
                    new_stem = Path(wf["dst"]).stem
                    if orig_stem and new_stem and orig_stem != new_stem:
                        renamed_3p_sids[orig_stem] = new_stem
            for wf in written_files:
                if wf.get("kind") != "desktop-3p-code-index":
                    continue
                idx_dst = Path(wf["dst"])
                if not idx_dst.is_file():
                    continue
                try:
                    idx_doc = json.loads(idx_dst.read_text(encoding="utf-8-sig"))
                except (OSError, json.JSONDecodeError):
                    continue
                if not isinstance(idx_doc, dict):
                    continue
                changed_idx = False
                cur_cli_sid = str(idx_doc.get("cliSessionId") or "").removeprefix("local_")
                if cur_cli_sid in renamed_3p_sids:
                    idx_doc["cliSessionId"] = renamed_3p_sids[cur_cli_sid]
                    changed_idx = True
                if wf.get("action") == "create_renamed" and idx_dst.stem and idx_doc.get("sessionId") != idx_dst.stem:
                    idx_doc["sessionId"] = idx_dst.stem
                    changed_idx = True
                if changed_idx:
                    atomic_write_json(idx_dst, idx_doc, mode=0o600)
                    wf["written_sha256"] = sha256_file(idx_dst)
                    wf["src_sha256"] = wf["written_sha256"]
                    wf["post_synced"] = True

        # Post-copy native SQLite index sync for Codex 0.173+ (`state_5.sqlite` + `thread_history_1.sqlite` + `.codex-global-state.sqlite`)
        if lane == "codex":
            codex_rollouts = [Path(w["dst"]) for w in written_files if w.get("kind") == "codex-rollout" and Path(w["dst"]).is_file()]
            if codex_rollouts and (
                (troot / "state_5.sqlite").is_file()
                or (troot / "thread_history_1.sqlite").is_file()
                or (troot / ".codex-global-state.sqlite").is_file()
            ):
                from .codex import merge_codex_state5_and_history_batch

                merge_codex_state5_and_history_batch(troot, codex_rollouts)
                for wf in written_files:
                    if wf.get("kind") == "codex-rollout" and Path(wf["dst"]).is_file():
                        wf["written_sha256"] = sha256_file(wf["dst"])
                        wf["post_synced"] = True

        # Post-copy native 5-component Antigravity 2.x sync (`conversations/<uuid>.db`, `conversation_summaries.db`
        # non-NULL `raw_summary` + FTS5, `annotations/<uuid>.pbtxt`, and `~/.gemini/config/projects/<uuid>.json`)
        if lane == "antigravity":
            ag_transcripts = [Path(w["dst"]) for w in written_files if w.get("kind") == "antigravity-transcript" and Path(w["dst"]).is_file()]
            if ag_transcripts:
                from .antigravity_native import write_antigravity_native_conversation

                now_ag_ms = int(datetime.now(UTC).timestamp() * 1000)
                for tpath in ag_transcripts:
                    conv_dir = tpath.parents[2] if tpath.parent.name == "logs" else tpath.parent
                    cid = conv_dir.name
                    meta_f = conv_dir / "metadata.json"
                    meta_d = {}
                    if meta_f.is_file():
                        try:
                            meta_d = json.loads(meta_f.read_text(encoding="utf-8-sig"))
                        except (OSError, json.JSONDecodeError):
                            meta_d = {}
                    turns_ag: list[dict[str, Any]] = []
                    for ln in tpath.read_text(encoding="utf-8", errors="replace").splitlines():
                        if not ln.strip():
                            continue
                        try:
                            rec = json.loads(ln)
                        except json.JSONDecodeError:
                            continue
                        rt = rec.get("type")
                        ts_r = str(rec.get("created_at") or "")
                        body = str(rec.get("content") or "")
                        if rt == "USER_INPUT":
                            body = body.replace("<USER_REQUEST>", "").replace("</USER_REQUEST>", "").strip()
                            if body:
                                turns_ag.append({"role": "user", "text": body, "timestamp": ts_r})
                        elif rt == "PLANNER_RESPONSE" and body.strip():
                            turns_ag.append({"role": "assistant", "text": body.strip(), "timestamp": ts_r, "thinking": rec.get("thinking"), "tool_calls": rec.get("tool_calls") or [], "phase": rec.get("phase") or "final_answer"})
                        elif rt == "THINKING" and body.strip():
                            turns_ag.append({"role": "thinking", "text": body, "timestamp": ts_r, "phase": "commentary"})
                        elif rt == "TOOL_CALL":
                            turns_ag.append({"role": "tool_call", "text": "", "timestamp": ts_r, "content": {"call_id": rec.get("call_id"), "tool_name": rec.get("tool"), "arguments": rec.get("arguments", {})}})
                        elif rt == "TOOL_RESULT":
                            turns_ag.append({"role": "tool_result", "text": body, "timestamp": ts_r, "content": {"call_id": rec.get("call_id"), "tool_name": rec.get("tool"), "output": body, "exit_code": rec.get("exit_code"), "is_error": rec.get("is_error", False)}})
                    if turns_ag:
                        write_antigravity_native_conversation(
                            troot,
                            conv_id=cid,
                            title=str(meta_d.get("title") or cid),
                            workspace=str(meta_d.get("workspace") or ""),
                            turns=turns_ag,
                            now_ms=now_ag_ms,
                            group_id=str(meta_d.get("section_id") or meta_d.get("group_id") or ""),
                            section_name=str(meta_d.get("section_name") or ""),
                        )
                _sync_ag_cfg_created_paths()

        # Batch-merge T3 Code threads per statev2.sqlite (single SQLite transaction, parent-before-child ordering)
        if t3_groups:
            from .harnesses_extended import merge_t3code_threads_batch

            for dst_str, group_ops in t3_groups.items():
                dst = Path(dst_str)
                assert_not_live_t3_userdata_path(dst)
                ensure_private_dir(dst.parent)
                payloads = [json.loads(Path(op["src"]).read_text(encoding="utf-8-sig")) for op in group_ops]
                base_done = done_ops

                def _t3_progress(phase: str, done_in_batch: int, batch_total: int, label: str) -> None:
                    if on_progress is not None:
                        on_progress("apply", base_done + done_in_batch, max(total_ops, 1), label)

                metas = merge_t3code_threads_batch(
                    dst,
                    payloads,
                    on_collision=on_collision,
                    on_progress=_t3_progress if on_progress is not None else None,
                )
                db_sha = sha256_file(dst) if dst.is_file() else ""
                for op, meta in zip(group_ops, metas):
                    written_files.append({**op, "t3code_thread_id": meta.get("thread_id"), "written_sha256": db_sha})
                done_ops += len(group_ops)

        # Batch-merge WorkBuddy sessions into workbuddy.db
        if wb_groups:
            from .harnesses_extended import merge_workbuddy_sessions_batch

            for dst_str, group_ops in wb_groups.items():
                dst = Path(dst_str)
                assert_not_live_t3_userdata_path(dst)
                ensure_private_dir(dst.parent)
                wb_entries: list[dict[str, Any]] = []
                for op in group_ops:
                    first_line = _read_first_nonempty_line(Path(op["src"]))
                    try:
                        hdr = json.loads(first_line)
                    except json.JSONDecodeError:
                        hdr = {}
                    wb_entries.append(hdr if isinstance(hdr, dict) else {})
                wb_metas = merge_workbuddy_sessions_batch(dst, wb_entries, on_collision=on_collision)
                renamed_wb: dict[str, str] = {}
                for meta in wb_metas:
                    if isinstance(meta.get("renamed_ids"), dict):
                        renamed_wb.update({str(k): str(v) for k, v in meta["renamed_ids"].items()})
                if renamed_wb:
                    for wf in written_files:
                        if wf.get("kind") != "workbuddy-project-session":
                            continue
                        cur_dst = Path(wf["dst"])
                        old_sid = Path(wf.get("original_dst") or cur_dst).stem
                        new_sid = renamed_wb.get(old_sid) or renamed_wb.get(cur_dst.stem)
                        if not new_sid or new_sid == cur_dst.stem or not cur_dst.is_file():
                            continue
                        new_dst = cur_dst.with_name(f"{new_sid}{cur_dst.suffix}")
                        rewritten_lines: list[str] = []
                        for ln in cur_dst.read_text(encoding="utf-8", errors="replace").splitlines():
                            if not ln.strip():
                                continue
                            try:
                                obj = json.loads(ln)
                                if isinstance(obj, dict):
                                    if obj.get("id") == old_sid:
                                        obj["id"] = new_sid
                                    if obj.get("sessionId") == old_sid:
                                        obj["sessionId"] = new_sid
                                rewritten_lines.append(json.dumps(obj, ensure_ascii=False))
                            except json.JSONDecodeError:
                                rewritten_lines.append(ln)
                        atomic_write_bytes(new_dst, ("\n".join(rewritten_lines) + "\n").encode("utf-8"), mode=0o600)
                        old_rel = cur_dst.relative_to(troot).as_posix()
                        cur_dst.unlink(missing_ok=True)
                        wf["dst"] = str(new_dst)
                        wf["written_sha256"] = sha256_file(new_dst)
                        wf["src_sha256"] = wf["written_sha256"]
                        wf["post_synced"] = True
                        if old_rel in primary_bk["created_rel_paths"]:
                            primary_bk["created_rel_paths"].remove(old_rel)
                        new_rel = new_dst.relative_to(troot).as_posix()
                        if new_rel not in primary_bk["created_rel_paths"]:
                            primary_bk["created_rel_paths"].append(new_rel)
                db_sha = sha256_file(dst) if dst.is_file() else ""
                for op, meta in zip(group_ops, wb_metas):
                    written_files.append({**op, "workbuddy_session_id": meta.get("session_id"), "written_sha256": db_sha})
                done_ops += len(group_ops)
                if on_progress is not None:
                    on_progress("apply", done_ops, max(total_ops, 1), dst.name)

        # Batch-merge OpenCode sessions into opencode.db (v2.4 session_v2 + v1 compatible)
        if oc_groups:
            from .ecosystem import merge_opencode_sessions_batch

            for dst_str, group_ops in oc_groups.items():
                dst = Path(dst_str)
                assert_not_live_t3_userdata_path(dst)
                ensure_private_dir(dst.parent)
                payloads = [json.loads(Path(op["src"]).read_text(encoding="utf-8-sig")) for op in group_ops]
                oc_metas = merge_opencode_sessions_batch(
                    dst,
                    payloads,
                    on_collision=on_collision,
                    extra_existing_sids=pre_existing_oc_storage_sids,
                )
                renamed_oc: dict[str, str] = {}
                mid_remap_oc: dict[tuple[str, str], str] = {}
                for meta in oc_metas:
                    rmap = meta.get("renamed_ids")
                    if isinstance(rmap, dict):
                        m_rmap = meta.get("renamed_message_ids")
                        for k_sid, v_sid in rmap.items():
                            old_s, new_s = str(k_sid), str(v_sid)
                            renamed_oc[old_s] = new_s
                            if isinstance(m_rmap, dict):
                                for old_m, new_m in m_rmap.items():
                                    mid_remap_oc[(old_s, str(old_m))] = str(new_m)
                if renamed_oc:
                    for wf in written_files:
                        if wf.get("kind") != "opencode-split-file":
                            continue
                        cur_p = Path(wf["dst"])
                        orig_p = Path(wf.get("original_dst") or cur_p)
                        orig_rel = orig_p.relative_to(troot)
                        if len(orig_rel.parts) >= 4 and orig_rel.parts[:2] == ("storage", "message"):
                            m_sid = orig_rel.parts[2]
                            old_mid = Path(orig_rel.parts[3]).stem
                            if m_sid in renamed_oc and (m_sid, old_mid) not in mid_remap_oc:
                                new_sid_m = renamed_oc[m_sid]
                                if cur_p != orig_p or (troot / "storage" / "message" / new_sid_m / f"{old_mid}.json").exists():
                                    mid_remap_oc[(m_sid, old_mid)] = f"msg_{uuid.uuid4().hex[:26]}"
                                else:
                                    mid_remap_oc[(m_sid, old_mid)] = old_mid
                    for wf in written_files:
                        if wf.get("kind") not in {"opencode-split-file", "opencode-session"}:
                            continue
                        cur_p = Path(wf["dst"])
                        if not cur_p.is_file():
                            continue
                        orig_p = Path(wf.get("original_dst") or cur_p)
                        orig_rel = orig_p.relative_to(troot)
                        try:
                            oc_doc = json.loads(cur_p.read_text(encoding="utf-8-sig"))
                        except (OSError, json.JSONDecodeError):
                            continue
                        if not isinstance(oc_doc, dict):
                            continue
                        new_oc_dst: Path | None = None
                        if wf.get("kind") == "opencode-session":
                            old_sid_oc = Path(orig_rel.name).stem
                            changed_oc_doc = False
                            if old_sid_oc in renamed_oc:
                                new_sid_oc = renamed_oc[old_sid_oc]
                                if isinstance(oc_doc.get("info"), dict):
                                    oc_doc["info"]["id"] = new_sid_oc
                                if "id" in oc_doc:
                                    oc_doc["id"] = new_sid_oc
                                if isinstance(oc_doc.get("messages"), list):
                                    for m_entry in oc_doc["messages"]:
                                        if isinstance(m_entry, dict) and m_entry.get("id"):
                                            om = str(m_entry["id"])
                                            if (old_sid_oc, om) in mid_remap_oc:
                                                m_entry["id"] = mid_remap_oc[(old_sid_oc, om)]
                                new_oc_dst = orig_p.with_name(f"{new_sid_oc}{orig_p.suffix}")
                                changed_oc_doc = True
                            for pkey in ("parentID", "parent_id", "parentId"):
                                if isinstance(oc_doc.get(pkey), str) and oc_doc[pkey] in renamed_oc:
                                    oc_doc[pkey] = renamed_oc[oc_doc[pkey]]
                                    changed_oc_doc = True
                                if isinstance(oc_doc.get("info"), dict) and isinstance(oc_doc["info"].get(pkey), str) and oc_doc["info"][pkey] in renamed_oc:
                                    oc_doc["info"][pkey] = renamed_oc[oc_doc["info"][pkey]]
                                    changed_oc_doc = True
                            if changed_oc_doc and new_oc_dst is None:
                                new_oc_dst = cur_p
                        elif len(orig_rel.parts) >= 3 and orig_rel.parts[:2] == ("storage", "session"):
                            old_sid_oc = Path(orig_rel.name).stem
                            changed_oc_doc = False
                            if old_sid_oc in renamed_oc:
                                new_sid_oc = renamed_oc[old_sid_oc]
                                oc_doc["id"] = new_sid_oc
                                if isinstance(oc_doc.get("info"), dict):
                                    oc_doc["info"]["id"] = new_sid_oc
                                new_oc_dst = troot.joinpath(*orig_rel.parts[:-1], f"{new_sid_oc}{orig_p.suffix}")
                                changed_oc_doc = True
                            for pkey in ("parentID", "parent_id", "parentId"):
                                if isinstance(oc_doc.get(pkey), str) and oc_doc[pkey] in renamed_oc:
                                    oc_doc[pkey] = renamed_oc[oc_doc[pkey]]
                                    changed_oc_doc = True
                                if isinstance(oc_doc.get("info"), dict) and isinstance(oc_doc["info"].get(pkey), str) and oc_doc["info"][pkey] in renamed_oc:
                                    oc_doc["info"][pkey] = renamed_oc[oc_doc["info"][pkey]]
                                    changed_oc_doc = True
                            if changed_oc_doc and new_oc_dst is None:
                                new_oc_dst = cur_p
                        elif len(orig_rel.parts) >= 4 and orig_rel.parts[:2] == ("storage", "message"):
                            old_sid_oc = orig_rel.parts[2]
                            old_mid_oc = Path(orig_rel.parts[3]).stem
                            if old_sid_oc in renamed_oc:
                                new_sid_oc = renamed_oc[old_sid_oc]
                                new_mid_oc = mid_remap_oc.get((old_sid_oc, old_mid_oc), old_mid_oc)
                                oc_doc["sessionID"] = new_sid_oc
                                oc_doc["id"] = new_mid_oc
                                new_oc_dst = troot / "storage" / "message" / new_sid_oc / f"{new_mid_oc}.json"
                        elif len(orig_rel.parts) >= 4 and orig_rel.parts[:2] == ("storage", "part"):
                            old_mid_oc = orig_rel.parts[2]
                            old_prt_oc = Path(orig_rel.parts[3]).stem
                            doc_sid_oc = str(oc_doc.get("sessionID") or "")
                            if doc_sid_oc in renamed_oc:
                                new_sid_oc = renamed_oc[doc_sid_oc]
                                new_mid_oc = mid_remap_oc.get((doc_sid_oc, old_mid_oc), old_mid_oc)
                                if new_mid_oc != old_mid_oc or cur_p != orig_p:
                                    ord_match = re.match(r"^(prt_\d+_)", old_prt_oc)
                                    if ord_match:
                                        new_prt_oc = f"{ord_match.group(1)}{uuid.uuid4().hex[:16]}"
                                    else:
                                        new_prt_oc = f"{old_prt_oc}_{uuid.uuid4().hex[:8]}"
                                else:
                                    new_prt_oc = old_prt_oc
                                oc_doc["sessionID"] = new_sid_oc
                                oc_doc["messageID"] = new_mid_oc
                                oc_doc["id"] = new_prt_oc
                                new_oc_dst = troot / "storage" / "part" / new_mid_oc / f"{new_prt_oc}.json"
                        if new_oc_dst is not None:
                            new_oc_dst = ensure_within_root(new_oc_dst, troot)
                            atomic_write_json(new_oc_dst, oc_doc, mode=0o600)
                            old_rel_oc = cur_p.relative_to(troot).as_posix()
                            if new_oc_dst != cur_p:
                                cur_p.unlink(missing_ok=True)
                                _prune_empty_parents(cur_p, troot)
                                if old_rel_oc in primary_bk["created_rel_paths"]:
                                    primary_bk["created_rel_paths"].remove(old_rel_oc)
                            new_rel_oc = new_oc_dst.relative_to(troot).as_posix()
                            if new_rel_oc not in primary_bk["created_rel_paths"]:
                                primary_bk["created_rel_paths"].append(new_rel_oc)
                            wf["dst"] = str(new_oc_dst)
                            wf["written_sha256"] = sha256_file(new_oc_dst)
                            wf["src_sha256"] = wf["written_sha256"]
                            wf["post_synced"] = True
                db_sha = sha256_file(dst) if dst.is_file() else ""
                for op, meta in zip(group_ops, oc_metas):
                    written_files.append({**op, "opencode_session_id": meta.get("session_id"), "written_sha256": db_sha})
                done_ops += len(group_ops)
                if on_progress is not None:
                    on_progress("apply", done_ops, max(total_ops, 1), dst.name)

        # Batch-merge Block Goose sessions into sessions/sessions.db
        if goose_groups:
            from .ecosystem import merge_goose_sessions_batch

            for dst_str, group_ops in goose_groups.items():
                dst = Path(dst_str)
                assert_not_live_t3_userdata_path(dst)
                ensure_private_dir(dst.parent)
                g_entries = []
                for op in group_ops:
                    recs = [json.loads(l) for l in Path(op["src"]).read_text(encoding="utf-8-sig").splitlines() if l.strip()]
                    hdr = recs[0] if recs and isinstance(recs[0], dict) and "role" not in recs[0] else {}
                    g_entries.append({
                        "session_id": hdr.get("id") or Path(op["src"]).stem,
                        "title": hdr.get("description") or Path(op["src"]).stem,
                        "cwd": hdr.get("working_dir") or "",
                        "records": recs,
                    })
                g_metas = merge_goose_sessions_batch(dst, g_entries, on_collision=on_collision)
                db_sha = sha256_file(dst) if dst.is_file() else ""
                for op, meta in zip(group_ops, g_metas):
                    written_files.append({**op, "goose_session_id": meta.get("session_id"), "written_sha256": db_sha})
                done_ops += len(group_ops)
                if on_progress is not None:
                    on_progress("apply", done_ops, max(total_ops, 1), dst.name)

        # Batch-merge Cline CLI sessions into data/db/sessions.db
        if cline_groups:
            from .ecosystem import merge_cline_sessions_batch

            sess_by_id = {
                str(s.get("session_id")): s for s in manifest.get("target_sessions", []) if isinstance(s, dict)
            }
            for dst_str, group_ops in cline_groups.items():
                dst = Path(dst_str)
                assert_not_live_t3_userdata_path(dst)
                ensure_private_dir(dst.parent)
                c_entries = []
                for op in group_ops:
                    sid = Path(op["src"]).parent.name
                    meta_s = sess_by_id.get(sid, {})
                    api_path = troot / "data" / "tasks" / sid / "api_conversation_history.json"
                    ui_path = troot / "data" / "tasks" / sid / "ui_messages.json"
                    c_entries.append({
                        "session_id": sid,
                        "title": meta_s.get("title") or sid,
                        "cwd": meta_s.get("cwd") or str(troot),
                        "api_history_path": str(api_path),
                        "ui_messages_path": str(ui_path) if ui_path.is_file() else "",
                    })
                c_metas = merge_cline_sessions_batch(dst, c_entries, on_collision=on_collision)
                db_sha = sha256_file(dst) if dst.is_file() else ""
                for op, meta in zip(group_ops, c_metas):
                    written_files.append({**op, "cline_session_id": meta.get("session_id"), "written_sha256": db_sha})
                done_ops += len(group_ops)
                if on_progress is not None:
                    on_progress("apply", done_ops, max(total_ops, 1), dst.name)

        # Batch-merge Zed threads into threads/threads.db
        if zed_groups:
            from .ecosystem import merge_zed_threads_batch

            for dst_str, group_ops in zed_groups.items():
                dst = Path(dst_str)
                assert_not_live_t3_userdata_path(dst)
                ensure_private_dir(dst.parent)
                payloads = [json.loads(Path(op["src"]).read_text(encoding="utf-8-sig")) for op in group_ops]
                z_metas = merge_zed_threads_batch(dst, payloads, on_collision=on_collision)
                db_sha = sha256_file(dst) if dst.is_file() else ""
                for op, meta in zip(group_ops, z_metas):
                    written_files.append({**op, "zed_thread_id": meta.get("thread_id"), "written_sha256": db_sha})
                done_ops += len(group_ops)
                if on_progress is not None:
                    on_progress("apply", done_ops, max(total_ops, 1), dst.name)

        # Batch-merge AWS Kiro sessions into data.sqlite3
        if kiro_groups:
            from .harnesses_extended import merge_kiro_sessions_batch

            for dst_str, group_ops in kiro_groups.items():
                dst = Path(dst_str)
                assert_not_live_t3_userdata_path(dst)
                ensure_private_dir(dst.parent)
                k_entries = []
                for op in group_ops:
                    recs = [json.loads(l) for l in Path(op["src"]).read_text(encoding="utf-8-sig").splitlines() if l.strip()]
                    hdr = recs[0] if recs and isinstance(recs[0], dict) and recs[0].get("type") == "kiro_session_meta" else {}
                    k_entries.append({
                        "session_id": hdr.get("conversation_id") or Path(op["src"]).stem,
                        "title": hdr.get("title") or Path(op["src"]).stem,
                        "cwd": hdr.get("cwd") or str(troot),
                        "records": recs,
                    })
                k_metas = merge_kiro_sessions_batch(
                    dst,
                    k_entries,
                    on_collision=on_collision,
                    allow_experimental=allow_experimental,
                )
                db_sha = sha256_file(dst) if dst.is_file() else ""
                for op, meta in zip(group_ops, k_metas):
                    written_files.append({**op, "kiro_conversation_id": meta.get("session_id"), "written_sha256": db_sha})
                done_ops += len(group_ops)
                if on_progress is not None:
                    on_progress("apply", done_ops, max(total_ops, 1), dst.name)

        # Refresh final SHA-256 on shared merge targets (e.g. multiple sessions merged into one SQLite DB)
        final_hash_cache: dict[str, str] = {}
        for wf in written_files:
            if wf.get("action") == "merge_existing" or str(wf.get("kind") or "").endswith("-merge"):
                dpath = str(wf["dst"])
                if dpath not in final_hash_cache and Path(dpath).is_file():
                    final_hash_cache[dpath] = sha256_file(dpath)
                if dpath in final_hash_cache:
                    wf["written_sha256"] = final_hash_cache[dpath]

        post_count = len(written_files)
        post_h = hashlib.sha256()
        for wf in written_files:
            post_h.update(f"{wf['dst']}\x00{wf['written_sha256']}\n".encode("utf-8"))
        post_sha = post_h.hexdigest()
        tx_record.update(
            {
                "status": "committed",
                "post_file_count": post_count,
                "post_tree_sha256": post_sha,
                "backup_bytes": _compute_total_backup_bytes(),
                "created_rel_paths": primary_bk["created_rel_paths"],
                "antigravity_config_backup": ag_cfg_backup,
                "antigravity_app_storage_backup": ag_app_storage_backup,
                "written_files": written_files,
            }
        )
        atomic_write_json(journal_root / "transaction.json", tx_record, mode=0o600)
    except Exception as exc:
        _sync_ag_cfg_created_paths()
        tx_record.update(
            {
                "status": "failed_rolling_back",
                "failed_at": datetime.now(UTC).isoformat(),
                "error": f"{type(exc).__name__}: {exc}",
                "created_rel_paths": primary_bk["created_rel_paths"],
                "antigravity_config_backup": ag_cfg_backup,
                "antigravity_app_storage_backup": ag_app_storage_backup,
                "written_files": written_files,
            }
        )
        try:
            atomic_write_json(journal_root / "transaction.json", tx_record, mode=0o600)
        except Exception:
            pass
        try:
            rb_outcome = rollback_transaction(journal_root, cleanup_backup=False)
            tx_record["status"] = "rolled_back_after_failure" if rb_outcome.get("ok") else "rollback_failed"
            tx_record["rolled_back"] = bool(rb_outcome.get("ok"))
            tx_record["auto_rollback"] = rb_outcome
            atomic_write_json(journal_root / "transaction.json", tx_record, mode=0o600)
        except Exception as rb_exc:
            tx_record["status"] = "rollback_failed"
            tx_record["rollback_error"] = f"{type(rb_exc).__name__}: {rb_exc}"
            try:
                atomic_write_json(journal_root / "transaction.json", tx_record, mode=0o600)
            except Exception:
                pass
        raise

    # Immediate post-write readback verification
    if on_progress is not None:
        on_progress("verify", 0, 1, "正在执行写后 SHA-256 与数据库读回校验…")
    vresult = verify_transaction(journal_root)
    if on_progress is not None:
        on_progress("verify", 1, 1, "读回校验通过" if vresult.get("ok") else "读回校验发现异常")
    tx_record["post_write_verification"] = vresult
    atomic_write_json(journal_root / "transaction.json", tx_record, mode=0o600)

    if vresult.get("ok"):
        if cleanup_backup_after_verify:
            tx_record["auto_cleanup"] = cleanup_transaction_backup(
                journal_root,
                remove_bundle=False,
                mark_confirmed=True,
                keep_receipt=True,
                dry_run=False,
            )
            tx_record["backup_cleaned"] = True
        elif auto_prune_keep is not None and auto_prune_keep > 0 and journal_root.parent.is_dir():
            prune_res = prune_reclaimable_storage(
                extra_roots=[journal_root.parent],
                max_keep_transactions=int(auto_prune_keep),
                clean_sandboxes=False,
                clean_bundles=False,
                include_temp=False,
                include_desktop=False,
                dry_run=False,
            )
            if prune_res.get("pruned_transactions"):
                tx_record["auto_prune"] = prune_res

    reclaim_memory()
    return tx_record


def verify_transaction(tx_dir: str | Path) -> dict[str, Any]:
    """Readback-verify every file written in a transaction (hashes, parse validity, and dual-key 3P Code join)."""
    jroot = safe_expanduser(tx_dir).resolve()
    tx_file = jroot / "transaction.json" if jroot.is_dir() else jroot
    tx = json.loads(tx_file.read_text(encoding="utf-8"))
    errors: list[str] = []
    checked = 0
    code_joins = 0

    cc_root = Path(tx["claude_dir_backup"]["root"]) if tx.get("claude_dir_backup") else (Path(tx["target_root"]) / "_claude_projects_mirror")
    for wf in tx.get("written_files", []):
        dst = Path(wf["dst"])
        if not dst.is_file():
            errors.append(f"missing written file: {dst}")
            continue
        actual = sha256_file(dst)
        expected_hash = (
            wf["written_sha256"]
            if (
                wf.get("post_synced")
                or wf.get("action") in {"merge_existing", "create_renamed"}
                or str(wf.get("kind") or "").endswith("-merge")
            )
            else wf["src_sha256"]
        )
        if actual != expected_hash:
            errors.append(f"hash mismatch on {dst}: expected {expected_hash}, got {actual}")
        if wf.get("kind") == "t3code-statev2-merge" and wf.get("t3code_thread_id"):
            conn = sqlite3.connect(sqlite_readonly_uri(dst), uri=True)
            try:
                trow = conn.execute(
                    "SELECT 1 FROM orchestration_v2_projection_threads WHERE thread_id = ?",
                    (wf["t3code_thread_id"],),
                ).fetchone()
                if not trow:
                    errors.append(f"t3code thread missing after merge: {wf['t3code_thread_id']}")
            finally:
                conn.close()
        if wf.get("kind") == "desktop-3p-code-index":
            jres = verify_desktop_3p_code_join(dst, cc_root / "projects")
            if not jres["ok"]:
                errors.append(f"3p code dual-key join failed for {dst}: {jres}")
            else:
                code_joins += 1
        checked += 1

    return {
        "ok": len(errors) == 0,
        "transaction_id": tx.get("transaction_id"),
        "checked_files": checked,
        "verified_code_joins": code_joins,
        "errors": errors,
    }


def _prune_empty_parents(path: Path, stop_root: Path) -> None:
    cur = path.parent
    stop = stop_root.resolve()
    while cur.resolve() != stop and cur.resolve().is_relative_to(stop):
        try:
            cur.rmdir()
        except OSError:
            break
        cur = cur.parent


def _restore_scoped_backup(
    root: Path,
    archive_path: Path,
    expected_archive_sha: str,
    expected_scoped_sha: str,
    created_rel_paths: list[str],
    modified_files: list[dict[str, Any]],
) -> dict[str, Any]:
    """Surgically roll back ONLY files created/modified by this transaction — NEVER wipes unrelated files."""
    if not archive_path.is_file():
        raise FileNotFoundError(f"backup archive already cleaned or missing: {archive_path}")
    actual_arch_sha = sha256_file(archive_path)
    if actual_arch_sha != expected_archive_sha:
        raise ValueError(f"backup archive SHA-256 mismatch: expected {expected_archive_sha}, got {actual_arch_sha}")

    # 1. Remove files newly created by this transaction
    for rel in created_rel_paths:
        target_path = ensure_within_root(root / rel, root)
        if target_path.is_file() or target_path.is_symlink():
            target_path.unlink(missing_ok=True)
            _prune_empty_parents(target_path, root)

    # 2. Restore exact pre-apply bytes & permissions of modified files (streaming, constant RAM)
    mode_by_rel = {item["rel_path"]: int(item.get("mode", 0o600)) for item in modified_files}
    with tarfile.open(archive_path, "r:gz") as tf:
        for member in tf.getmembers():
            if member.issym() or member.islnk():
                raise ValueError(f"refusing symlink in backup archive: {member.name}")
            if member.isfile():
                target_path = ensure_within_root(root / member.name, root)
                extracted = tf.extractfile(member)
                if extracted is not None:
                    with extracted:
                        mode = mode_by_rel.get(member.name, (member.mode & 0o777) or 0o600)
                        atomic_write_stream(target_path, extracted, mode=mode)

    # 3. Verify every created file is removed and every modified file matches its pre-apply SHA-256
    h = hashlib.sha256()
    all_gone = True
    for rel in created_rel_paths:
        if ensure_within_root(root / rel, root).exists():
            all_gone = False
    for item in modified_files:
        p = ensure_within_root(root / item["rel_path"], root)
        if not p.is_file():
            h.update(b"MISSING\n")
        else:
            h.update(f"{item['rel_path']}\x00{sha256_file(p)}\n".encode("utf-8"))
    restored_sha = h.hexdigest()
    return {
        "root": str(root),
        "rollback_mode": "scoped",
        "restored_file_count": len(modified_files),
        "removed_created_count": len(created_rel_paths),
        "restored_tree_sha256": restored_sha,
        "expected_pristine_sha256": expected_scoped_sha,
        "exact_match": all_gone and (restored_sha == expected_scoped_sha),
    }


def _restore_from_backup(root: Path, archive_path: Path, expected_archive_sha: str, expected_tree_sha: str) -> dict[str, Any]:
    """Legacy full-tree restore (safe non-destructive extraction preserving original file modes)."""
    if not archive_path.is_file():
        raise FileNotFoundError(f"backup archive already cleaned or missing: {archive_path}")
    actual_arch_sha = sha256_file(archive_path)
    if actual_arch_sha != expected_archive_sha:
        raise ValueError(f"backup archive SHA-256 mismatch: expected {expected_archive_sha}, got {actual_arch_sha}")
    ensure_private_dir(root)
    with tarfile.open(archive_path, "r:gz") as tf:
        for member in tf.getmembers():
            if member.issym() or member.islnk():
                continue
            target_path = ensure_within_root(root / member.name, root, allow_root=True)
            if member.isdir():
                target_path.mkdir(parents=True, exist_ok=True)
            elif member.isfile():
                extracted = tf.extractfile(member)
                if extracted is not None:
                    with extracted:
                        mode = (member.mode & 0o777) or 0o600
                        atomic_write_stream(target_path, extracted, mode=mode)
    restored_count, restored_sha = compute_tree_sha256(root)
    return {
        "root": str(root),
        "restored_file_count": restored_count,
        "restored_tree_sha256": restored_sha,
        "expected_pristine_sha256": expected_tree_sha,
        "exact_match": restored_sha == expected_tree_sha,
    }


def _prevalidate_backup_archive(
    archive_path: Path,
    expected_sha: str,
    *,
    label: str,
    scoped: bool = True,
) -> None:
    """Verify a backup archive exists, matches its recorded SHA-256, and contains no unsafe symlinks before any restore touches disk."""
    if not archive_path.is_file() or archive_path.is_symlink():
        raise FileNotFoundError(f"{label} backup archive already cleaned or missing: {archive_path}")
    actual_sha = sha256_file(archive_path)
    if actual_sha != expected_sha:
        raise ValueError(f"{label} backup archive SHA-256 mismatch: expected {expected_sha}, got {actual_sha}")
    with tarfile.open(archive_path, "r:gz") as tf:
        for member in tf.getmembers():
            if scoped and (member.issym() or member.islnk()):
                raise ValueError(f"refusing symlink in {label} backup archive: {member.name}")


def rollback_transaction(tx_dir: str | Path, *, cleanup_backup: bool = False) -> dict[str, Any]:
    """Restore target directory (and optional claude_dir / Antigravity config & app_storage) to exact pre-apply pristine SHA-256."""
    jroot = safe_expanduser(tx_dir).resolve()
    tx_file = jroot / "transaction.json" if jroot.is_dir() else jroot
    assert_not_live_t3_userdata_path(jroot)
    assert_not_live_t3_userdata_path(tx_file)
    tx = json.loads(tx_file.read_text(encoding="utf-8"))

    # Pre-validate ALL backup archives and target roots BEFORE mutating any file on disk
    assert_not_live_t3_userdata_path(tx["target_root"])
    _prevalidate_backup_archive(
        Path(tx["backup_archive"]),
        str(tx["backup_sha256"]),
        label="primary",
        scoped=(tx.get("rollback_mode") == "scoped"),
    )
    if tx.get("claude_dir_backup"):
        cb_pre = tx["claude_dir_backup"]
        assert_not_live_t3_userdata_path(cb_pre["root"])
        _prevalidate_backup_archive(
            Path(cb_pre["backup_archive"]),
            str(cb_pre["backup_sha256"]),
            label="claude_dir_backup",
            scoped=(cb_pre.get("rollback_mode") == "scoped"),
        )
    if tx.get("antigravity_config_backup"):
        acb_pre = tx["antigravity_config_backup"]
        assert_not_live_t3_userdata_path(acb_pre["root"])
        _prevalidate_backup_archive(
            Path(acb_pre["backup_archive"]),
            str(acb_pre["backup_sha256"]),
            label="antigravity_config_backup",
            scoped=True,
        )
    if tx.get("antigravity_app_storage_backup"):
        aasb_pre = tx["antigravity_app_storage_backup"]
        assert_not_live_t3_userdata_path(aasb_pre["root"])
        _prevalidate_backup_archive(
            Path(aasb_pre["backup_archive"]),
            str(aasb_pre["backup_sha256"]),
            label="antigravity_app_storage_backup",
            scoped=True,
        )

    if tx.get("rollback_mode") == "scoped":
        primary = _restore_scoped_backup(
            Path(tx["target_root"]),
            Path(tx["backup_archive"]),
            tx["backup_sha256"],
            tx["pre_tree_sha256"],
            tx.get("created_rel_paths", []),
            tx.get("modified_files", []),
        )
    else:
        primary = _restore_from_backup(
            Path(tx["target_root"]),
            Path(tx["backup_archive"]),
            tx["backup_sha256"],
            tx["pre_tree_sha256"],
        )
    extra = None
    if tx.get("claude_dir_backup"):
        cb = tx["claude_dir_backup"]
        if cb.get("rollback_mode") == "scoped":
            extra = _restore_scoped_backup(
                Path(cb["root"]),
                Path(cb["backup_archive"]),
                cb["backup_sha256"],
                cb["pre_tree_sha256"],
                cb.get("created_rel_paths", []),
                cb.get("modified_files", []),
            )
        else:
            extra = _restore_from_backup(
                Path(cb["root"]),
                Path(cb["backup_archive"]),
                cb["backup_sha256"],
                cb["pre_tree_sha256"],
            )

    ag_cfg_restore = None
    if tx.get("antigravity_config_backup"):
        acb = tx["antigravity_config_backup"]
        ag_cfg_restore = _restore_scoped_backup(
            Path(acb["root"]),
            Path(acb["backup_archive"]),
            acb["backup_sha256"],
            acb["pre_tree_sha256"],
            acb.get("created_rel_paths", []),
            acb.get("modified_files", []),
        )

    ag_app_storage_restore = None
    if tx.get("antigravity_app_storage_backup"):
        aasb = tx["antigravity_app_storage_backup"]
        ag_app_storage_restore = _restore_scoped_backup(
            Path(aasb["root"]),
            Path(aasb["backup_archive"]),
            aasb["backup_sha256"],
            aasb["pre_tree_sha256"],
            aasb.get("created_rel_paths", []),
            aasb.get("modified_files", []),
        )

    ok = (
        primary["exact_match"]
        and (extra["exact_match"] if extra is not None else True)
        and (ag_cfg_restore["exact_match"] if ag_cfg_restore is not None else True)
        and (ag_app_storage_restore["exact_match"] if ag_app_storage_restore is not None else True)
    )
    cleanup_res = None
    if ok:
        tx["rolled_back"] = True
        tx["rolled_back_at"] = datetime.now(UTC).isoformat()
        atomic_write_json(tx_file, tx, mode=0o600)
        if cleanup_backup:
            cleanup_res = cleanup_transaction_backup(
                tx_file.parent,
                remove_bundle=False,
                mark_confirmed=False,
                keep_receipt=True,
                dry_run=False,
            )
    reclaim_memory()
    return {
        "ok": ok,
        "transaction_id": tx.get("transaction_id"),
        "primary_restore": primary,
        "claude_dir_restore": extra,
        "antigravity_config_restore": ag_cfg_restore,
        "antigravity_app_storage_restore": ag_app_storage_restore,
        "backup_cleanup": cleanup_res,
    }
