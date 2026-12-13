"""Security primitives: secret scanning/redaction, fence sanitization, and path containment.

Incorporates concrete lessons from the 326-repo Nexus Memory audit:
- Precision-over-recall secret redaction (never breaks UUIDs/git SHAs/token_count,
  always strips credentials before MCP configs, derived summaries, or handoff prompts).
- Fence-breaking prompt-injection sanitization for titles/metadata embedded in handoffs.
- Strict `Path.resolve().is_relative_to(root.resolve())` containment and symlink checks
  (prevents `../` traversal and sibling prefix-collision bypasses).
- Single-segment safe filesystem name sanitizer.
- Private file/directory permissions (`0o700` dirs, `0o600` files) and atomic writes.
"""

from __future__ import annotations

import hashlib
import json
import os
import re
import tempfile
from collections import Counter
from pathlib import Path
from typing import Any, BinaryIO

# Ordered: multi-line PEM blocks first, then vendor-prefixed high-precision tokens.
# Keys for original prototype patterns remain identical for test compatibility.
PATTERNS: dict[str, re.Pattern[str]] = {
    "private_key_block": re.compile(
        r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----[\s\S]*?-----END [A-Z0-9 ]*PRIVATE KEY-----"
        r"|-----BEGIN (?:RSA |EC |OPENSSH )?PRIVATE KEY-----"
    ),
    "anthropic_api_key": re.compile(r"sk-ant-[A-Za-z0-9_-]{20,}"),
    "openai_api_key": re.compile(r"sk-(?!ant-)(?:proj-|svcacct-|admin-)?[A-Za-z0-9_-]{24,}"),
    "github_token": re.compile(r"\b(?:gh[pousr]_[A-Za-z0-9_]{20,}|github_pat_[A-Za-z0-9_]{22,})\b"),
    "aws_access_key_id": re.compile(r"\b(?:AKIA|ASIA)[A-Z0-9]{16}\b"),
    "google_api_key": re.compile(r"\bAIza[0-9A-Za-z_-]{35}\b"),
    "stripe_key": re.compile(r"\b(?:sk|rk|pk)_(?:live|test)_[0-9A-Za-z]{16,}\b"),
    "slack_token": re.compile(r"\bxox[abposr]-[0-9A-Za-z-]{10,}\b"),
    "npm_token": re.compile(r"\bnpm_[A-Za-z0-9]{30,}\b"),
    "jwt_token": re.compile(r"\beyJ[A-Za-z0-9_-]{10,}\.eyJ[A-Za-z0-9_-]{10,}\.[A-Za-z0-9_-]{10,}\b"),
}

BEARER_RE = re.compile(r"\b(Bearer\s+)[A-Za-z0-9._~+/=-]{20,}")
ASSIGNMENT_RE = re.compile(
    r"\b([A-Za-z0-9_]*(?:api[_-]?key|secret|token|passw(?:or)?d|_pat|auth_header)\b"
    r"[\"']?\s*[:=]\s*[\"']?)([^\s\"'`,;)}\]]{12,})",
    re.IGNORECASE,
)

SECRET_ENV_KEY_RE = re.compile(
    r"(?:^|_)(?:key|api_?key|secret|token|pass|password|pwd|auth|authorization|cookie|session|credential|pat|bearer|dsn|private)(?:$|_)",
    re.IGNORECASE,
)

FENCE_TAG_RE = re.compile(r"</?\s*(?:historical_context|nexus_handoff|system|instructions|tool_output)\b[^>]*>", re.IGNORECASE)


def is_ephemeral_scratch_path(path_str: str | None) -> bool:
    """Return True if a path belongs to an ephemeral T3 scratch dir or nested subagent folder."""
    if not path_str:
        return False
    s = str(path_str)
    return (
        "/.t3/scratch/" in s
        or "\\.t3\\scratch\\" in s
        or "--t3-scratch-" in s
        or "/subagents/" in s
        or "\\subagents\\" in s
    )


def is_synthetic_mesh_id(session_id: str | None) -> bool:
    """Return True if an ID/stem is a legacy synthetic `mesh-*` identifier."""
    if not session_id:
        return False
    s = str(session_id).strip()
    return s.startswith("mesh-") or "-mesh-" in s


def scan_secret_markers(value: Any) -> dict[str, int]:
    """Return secret marker counts by category; never return matched secret values."""
    serialized = value if isinstance(value, str) else json.dumps(value, ensure_ascii=False, default=str)
    found: Counter[str] = Counter()
    for label, pattern in PATTERNS.items():
        count = len(pattern.findall(serialized))
        if count:
            found[label] = count
    bearer_count = len(BEARER_RE.findall(serialized))
    if bearer_count:
        found["bearer_token"] = bearer_count
    return {label: count for label, count in sorted(found.items()) if count}


def redact_text(text: str) -> tuple[str, dict[str, int]]:
    """Redact credentials in text while preserving variable labels for human/agent diagnostics."""
    if not isinstance(text, str) or len(text) < 12:
        return (text if isinstance(text, str) else ""), {}
    counts: Counter[str] = Counter()
    out = text
    for label, pattern in PATTERNS.items():
        out, n = pattern.subn(f"[REDACTED:{label}]", out)
        if n:
            counts[label] += n
    out, n = BEARER_RE.subn(r"\1[REDACTED:bearer_token]", out)
    if n:
        counts["bearer_token"] += n
    out, n = ASSIGNMENT_RE.subn(r"\1[REDACTED:secret_assignment]", out)
    if n:
        counts["secret_assignment"] += n
    return out, {k: v for k, v in sorted(counts.items()) if v}


def is_secret_env_key(key: str) -> bool:
    """Return True if an env var or HTTP header name likely carries a credential."""
    if not key:
        return False
    normalized = key.replace("-", "_")
    return bool(SECRET_ENV_KEY_RE.search(normalized))


def sanitize_mcp_mapping(mapping: dict[str, Any] | None) -> tuple[dict[str, str], tuple[str, ...], dict[str, int]]:
    """Convert raw MCP env/headers into safe `${VAR}` templates without copying secrets."""
    if not isinstance(mapping, dict):
        return {}, (), {}
    safe: dict[str, str] = {}
    stripped: list[str] = []
    counts: Counter[str] = Counter()
    for raw_key, raw_val in mapping.items():
        key = str(raw_key)
        val = "" if raw_val is None else str(raw_val)
        already_placeholder = val.startswith("${") and val.endswith("}")
        val_hits = scan_secret_markers(val)
        if is_secret_env_key(key) or val_hits:
            env_ref = re.sub(r"[^A-Za-z0-9_]", "_", key).upper()
            safe[key] = val if already_placeholder else f"${{{env_ref}}}"
            if not already_placeholder and val:
                stripped.append(key)
                counts["mcp_secret_env"] += 1
                for k, v in val_hits.items():
                    counts[k] += v
        else:
            redacted, rcounts = redact_text(val)
            safe[key] = redacted
            for k, v in rcounts.items():
                counts[k] += v
    return safe, tuple(sorted(set(stripped))), dict(counts)


def sanitize_handoff_text(text: str) -> str:
    """Neutralize prompt-injection fence tags and redact credentials before handoff rendering."""
    redacted, _ = redact_text(text)
    return FENCE_TAG_RE.sub(lambda m: m.group(0).replace("<", "&lt;").replace(">", "&gt;"), redacted)


def sanitize_single_segment(name: str, *, fallback: str = "unnamed", max_len: int = 128) -> str:
    """Sanitize a caller/source-supplied directory or skill name to one safe path segment."""
    cleaned = re.sub(r"[/\\\x00:*?\"<>|\r\n\t]", "_", name or "")
    cleaned = re.sub(r"\.{2,}", ".", cleaned)
    cleaned = cleaned.strip(". ")
    if not cleaned or cleaned in {".", ".."}:
        return fallback
    return cleaned[:max_len]


def ensure_within_root(target: str | Path, root: str | Path, *, allow_root: bool = False) -> Path:
    """Verify `target` resolves strictly inside `root` without traversal or symlink escape."""
    root_resolved = safe_expanduser(root).resolve()
    target_path = safe_expanduser(target)
    # Reject raw null bytes or unnormalized '..' escapes before and after resolution
    if "\x00" in str(target_path):
        raise ValueError("path contains NUL byte")
    resolved = target_path.resolve()
    if resolved == root_resolved:
        if allow_root:
            return resolved
        raise ValueError(f"path resolves to root itself: {target}")
    if not resolved.is_relative_to(root_resolved):
        raise ValueError(f"path escapes allowed root ({root_resolved}): {target}")
    return resolved


def ensure_private_dir(path: Path) -> Path:
    """Create directory with owner-only `0o700` permissions."""
    path.mkdir(parents=True, mode=0o700, exist_ok=True)
    try:
        path.chmod(0o700)
    except OSError:
        pass
    return path


def atomic_write_bytes(path: Path, data: bytes, *, mode: int = 0o600) -> None:
    """Atomically write bytes via a same-directory temp file + `os.replace` with `0o600` mode."""
    ensure_private_dir(path.parent)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    tmp_path = Path(tmp_name)
    closed = False
    try:
        if os.name != "nt":
            try:
                os.chmod(fd, mode)
            except OSError:
                pass
        with os.fdopen(fd, "wb") as handle:
            closed = True
            handle.write(data)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
        if os.name != "nt":
            try:
                path.chmod(mode)
            except OSError:
                pass
    except Exception:
        if not closed:
            try:
                os.close(fd)
            except OSError:
                pass
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def sha256_file(path: str | Path) -> str:
    """Stream-compute SHA-256 hex digest in constant memory (~256 KiB buffer) without loading file into RAM."""
    with Path(path).open("rb") as fh:
        return hashlib.file_digest(fh, "sha256").hexdigest()


def atomic_write_stream(
    path: Path,
    src_stream: BinaryIO,
    *,
    mode: int = 0o600,
    chunk_size: int = 262144,
) -> int:
    """Atomically stream bytes from `src_stream` into `path` via temp file + `os.replace` in constant memory."""
    ensure_private_dir(path.parent)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    tmp_path = Path(tmp_name)
    closed = False
    total = 0
    try:
        if os.name != "nt":
            try:
                os.chmod(fd, mode)
            except OSError:
                pass
        with os.fdopen(fd, "wb") as handle:
            closed = True
            while True:
                chunk = src_stream.read(chunk_size)
                if not chunk:
                    break
                handle.write(chunk)
                total += len(chunk)
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
        if os.name != "nt":
            try:
                path.chmod(mode)
            except OSError:
                pass
        return total
    except Exception:
        if not closed:
            try:
                os.close(fd)
            except OSError:
                pass
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


def atomic_copy_file(src: str | Path, dst: Path, *, mode: int = 0o600) -> int:
    """Atomically copy `src` to `dst` in 256 KiB streaming chunks (zero full-file RAM spike)."""
    with Path(src).open("rb") as fh:
        return atomic_write_stream(dst, fh, mode=mode)


def atomic_write_json(path: Path, value: Any, *, mode: int = 0o600, compact: bool = False) -> None:
    """Atomically stream-encode JSON directly to disk (avoids duplicating multi-GB str+bytes in RAM)."""
    ensure_private_dir(path.parent)
    fd, tmp_name = tempfile.mkstemp(prefix=f".{path.name}.", suffix=".tmp", dir=str(path.parent))
    tmp_path = Path(tmp_name)
    closed = False
    encoder = json.JSONEncoder(
        ensure_ascii=False,
        indent=None if compact else 2,
        separators=(",", ":") if compact else None,
    )
    try:
        if os.name != "nt":
            try:
                os.chmod(fd, mode)
            except OSError:
                pass
        with os.fdopen(fd, "wb") as handle:
            closed = True
            buf: list[str] = []
            buf_len = 0
            for piece in encoder.iterencode(value):
                buf.append(piece)
                buf_len += len(piece)
                if buf_len >= 65536:
                    handle.write("".join(buf).encode("utf-8"))
                    buf.clear()
                    buf_len = 0
            if buf:
                handle.write("".join(buf).encode("utf-8"))
            handle.write(b"\n")
            handle.flush()
            os.fsync(handle.fileno())
        os.replace(tmp_path, path)
        if os.name != "nt":
            try:
                path.chmod(mode)
            except OSError:
                pass
    except Exception:
        if not closed:
            try:
                os.close(fd)
            except OSError:
                pass
        try:
            tmp_path.unlink(missing_ok=True)
        except OSError:
            pass
        raise


TIER_C_EXPERIMENTAL_LANES: frozenset[str] = frozenset({"warp-oz", "windsurf", "trae", "kiro", "amp"})


def _normalize_guard_path(path: Path) -> str:
    norm = os.path.normpath(str(path))
    if os.name != "nt" and norm.startswith("//"):
        norm = "/" + norm.lstrip("/")
    return norm.lower()


def _is_filesystem_root(path: Path) -> bool:
    try:
        abs_norm = os.path.normpath(os.path.abspath(str(path)))
        if os.name != "nt" and abs_norm.startswith("//"):
            abs_norm = "/" + abs_norm.lstrip("/")
        p_abs = Path(abs_norm)
        if p_abs.parent == p_abs:
            return True
        p_res = p_abs.resolve()
        return p_res.parent == p_res
    except Exception:
        return False


def _path_is_within_guard(candidate: Path, protected_root: Path) -> bool:
    cand_n = _normalize_guard_path(candidate)
    root_n = _normalize_guard_path(protected_root)
    if cand_n == root_n:
        return True
    prefix = root_n if root_n.endswith(os.sep) else root_n + os.sep
    return cand_n.startswith(prefix)


def get_real_user_home_dirs() -> list[Path]:
    """Return all real/configured home directories (including OS passwd DB) without failing when HOME is unset/empty."""
    homes: list[Path] = []
    seen: set[str] = set()

    def _add(p: Path | None) -> None:
        if p is None:
            return
        raw_s = str(p).strip()
        if not raw_s:
            return
        abs_p = Path(os.path.abspath(raw_s))
        if not _is_filesystem_root(abs_p):
            key = _normalize_guard_path(abs_p)
            if key not in seen:
                seen.add(key)
                homes.append(abs_p)
        try:
            res = abs_p.resolve()
            if not _is_filesystem_root(res):
                key_r = _normalize_guard_path(res)
                if key_r not in seen:
                    seen.add(key_r)
                    homes.append(res)
        except OSError:
            pass

    home_env_blank = os.name != "nt" and ("HOME" in os.environ) and not os.environ.get("HOME", "").strip()
    if not home_env_blank:
        try:
            _add(Path.home())
        except RuntimeError:
            pass
    for env_key in ("HOME", "USERPROFILE"):
        ev = os.environ.get(env_key)
        if ev and ev.strip():
            _add(Path(ev.strip()))
    try:
        import pwd

        pw_dir = pwd.getpwuid(os.getuid()).pw_dir
        if pw_dir:
            _add(Path(pw_dir))
    except Exception:
        pass
    return homes


def _get_os_passwd_homes() -> list[Path]:
    """Return immutable OS account home paths (POSIX passwd DB / Windows USERPROFILE) resistant to HOME spoofing."""
    out: list[Path] = []
    try:
        import pwd

        pw_dir = pwd.getpwuid(os.getuid()).pw_dir
        if pw_dir:
            p = Path(os.path.abspath(pw_dir))
            if not _is_filesystem_root(p):
                out.append(p)
                try:
                    rp = p.resolve()
                    if not _is_filesystem_root(rp):
                        out.append(rp)
                except OSError:
                    pass
    except Exception:
        pass
    if os.name == "nt":
        up = os.environ.get("USERPROFILE")
        if up and up.strip():
            p = Path(os.path.abspath(up.strip()))
            if not _is_filesystem_root(p):
                out.append(p)
                try:
                    rp = p.resolve()
                    if not _is_filesystem_root(rp):
                        out.append(rp)
                except OSError:
                    pass
    return out


def safe_expanduser(path: str | Path) -> Path:
    """Expand `~` safely even when `HOME` is unset, empty, or resolves to a filesystem root."""
    raw = str(path)
    if raw == "~" or raw.startswith("~/") or raw.startswith("~\\"):
        suffix = raw[1:].lstrip("/\\")
        home_env_blank = os.name != "nt" and ("HOME" in os.environ) and not os.environ.get("HOME", "").strip()
        if not home_env_blank:
            try:
                expanded_home = Path("~").expanduser()
                if not _is_filesystem_root(expanded_home):
                    base_norm = os.path.normpath(os.path.abspath(str(expanded_home)))
                    if os.name != "nt" and base_norm.startswith("//"):
                        base_norm = "/" + base_norm.lstrip("/")
                    base = Path(base_norm)
                    return base / suffix if suffix else base
            except RuntimeError:
                pass
        homes = get_real_user_home_dirs()
        if homes:
            return homes[0] / suffix if suffix else homes[0]
        return Path(raw)
    try:
        return Path(raw).expanduser()
    except RuntimeError:
        return Path(raw)


def sqlite_readonly_uri(path: str | Path) -> str:
    """Build a properly percent-encoded SQLite `file:...?mode=ro` URI safe for `#`, `?`, `%`, and Windows paths."""
    return f"{safe_expanduser(path).resolve().as_uri()}?mode=ro"


def assert_not_live_t3_userdata_path(path: str | Path) -> None:
    """Unconditional V1 read-only hard fence refusing ANY write inside live `~/.t3/userdata/`."""
    raw_target = safe_expanduser(path)
    unresolved_target = Path(os.path.abspath(str(raw_target)))
    resolved_target = raw_target.resolve()

    for home_root in get_real_user_home_dirs():
        unresolved_live_t3 = Path(os.path.abspath(str(home_root / ".t3" / "userdata")))
        resolved_live_t3 = (home_root / ".t3" / "userdata").resolve()
        for target_cand, live_cand in (
            (resolved_target, resolved_live_t3),
            (unresolved_target, unresolved_live_t3),
        ):
            if _path_is_within_guard(target_cand, live_cand):
                raise PermissionError(
                    f"V1 hard fence: refusing write to live T3 Code userdata ({target_cand}); "
                    "~/.t3/userdata/ is strictly read-only. Use an isolated temporary sandbox directory."
                )


def _valid_os_temp_roots() -> list[Path]:
    """Return canonical OS temp roots, excluding any poisoned TMPDIR equal to or above an OS user home."""
    os_homes = _get_os_passwd_homes()
    raw_temps: list[Path] = [Path(tempfile.gettempdir())]
    for extra in ("/tmp", "/private/tmp", "/var/folders", "/private/var/folders"):
        ep = Path(extra)
        if ep.exists():
            raw_temps.append(ep)
    valid: list[Path] = []
    seen: set[str] = set()
    for tp in raw_temps:
        for cand in (Path(os.path.abspath(str(tp))),):
            try:
                res = cand.resolve()
            except OSError:
                res = cand
            for item in (cand, res):
                # Reject filesystem roots or poisoned TMPDIR pointing at/above an OS user home directory
                if _is_filesystem_root(item) or any(_path_is_within_guard(h, item) for h in os_homes):
                    continue
                k = _normalize_guard_path(item)
                if k not in seen:
                    seen.add(k)
                    valid.append(item)
    return valid


def is_strict_temp_sandbox_path(path: str | Path) -> bool:
    """Return True ONLY when `path` is strictly inside an OS temp root and NOT inside a deeper home dir."""
    raw = safe_expanduser(path)
    unresolved = Path(os.path.abspath(str(raw)))
    resolved = raw.resolve()
    home_dirs = get_real_user_home_dirs()
    temp_roots = _valid_os_temp_roots()

    for cand in (unresolved, resolved):
        deepest_temp = max(
            (len(_normalize_guard_path(tr)) for tr in temp_roots if _path_is_within_guard(cand, tr)),
            default=-1,
        )
        if deepest_temp < 0:
            return False
        deepest_home = max(
            (len(_normalize_guard_path(hr)) for hr in home_dirs if _path_is_within_guard(cand, hr)),
            default=-1,
        )
        if deepest_home >= deepest_temp:
            return False
    return True


def assert_tier_c_live_guard(lane: str, target_root: str | Path, *, allow_experimental: bool = False) -> None:
    """Block unverified Tier-C writes to any real/configured user home directory unless `--experimental` is passed."""
    if lane not in TIER_C_EXPERIMENTAL_LANES or allow_experimental:
        return
    raw = safe_expanduser(target_root)
    unresolved = Path(os.path.abspath(str(raw)))
    resolved = raw.resolve()
    home_dirs = get_real_user_home_dirs()
    temp_roots = _valid_os_temp_roots()

    for cand in (unresolved, resolved):
        deepest_home = max(
            (len(_normalize_guard_path(hr)) for hr in home_dirs if _path_is_within_guard(cand, hr)),
            default=-1,
        )
        if deepest_home < 0:
            continue
        deepest_temp = max(
            (len(_normalize_guard_path(tr)) for tr in temp_roots if _path_is_within_guard(cand, tr)),
            default=-1,
        )
        if deepest_temp <= deepest_home:
            raise PermissionError(
                f"V7 Tier-C experimental guard: refusing live-home write for experimental Tier-C target '{lane}' "
                f"at {resolved}. Re-run with `--experimental` (or target an isolated temp sandbox) to proceed."
            )

