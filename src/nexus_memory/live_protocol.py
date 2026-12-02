"""Pure-Python conformance oracle for the v1 live session-event envelope.

This module validates protocol records only. It is not a persistence engine or
lock coordinator; a writer must obtain its fencing token from the authoritative
session coordinator before appending events.
"""
from __future__ import annotations

import hashlib
import hmac
import json
import re
from collections.abc import Mapping
from datetime import datetime
from typing import Any

SCHEMA_ID = "nexus.session-event.v1"
GENESIS_HASH = "0" * 64
MAX_SAFE_SEQUENCE = 9_007_199_254_740_991
MAX_U64 = 18_446_744_073_709_551_615
EVENT_TYPES = frozenset(
    {
        "session.created",
        "session.forked",
        "session.archived",
        "turn.submitted",
        "turn.started",
        "message.appended",
        "turn.completed",
        "turn.failed",
        "conflict.recorded",
    }
)
_EVENT_FIELDS = frozenset(
    {
        "schema", "event_id", "session_id", "sequence", "actor_id",
        "fencing_token", "event_type", "recorded_at", "payload",
        "prev_hash", "event_hash",
    }
)
_HEX_256 = re.compile(r"^[0-9a-f]{64}$")
_RFC3339 = re.compile(
    r"^\d{4}-\d{2}-\d{2}T\d{2}:\d{2}:\d{2}(?:\.\d+)?(?:Z|[+-]\d{2}:\d{2})$"
)
_U64_TEXT = re.compile(r"^[1-9][0-9]{0,19}$")


class ProtocolValidationError(ValueError):
    """Raised when a v1 event violates the protocol contract."""


def _validate_identifier(value: Any, name: str) -> None:
    if not isinstance(value, str) or not value.strip():
        raise ProtocolValidationError(f"{name} must be a non-empty string")
    if len(value) > 256 or any(ord(ch) < 0x20 for ch in value):
        raise ProtocolValidationError(f"{name} must be <=256 chars without control characters")


def _assert_json_value(value: Any, path: str = "payload", depth: int = 0) -> None:
    """Reject floats and non-string object keys for cross-language stable hashes."""
    if depth > 64:
        raise ProtocolValidationError(f"{path} exceeds maximum nesting depth")
    if value is None or isinstance(value, (str, bool)):
        return
    if isinstance(value, int):
        if abs(value) > MAX_SAFE_SEQUENCE:
            raise ProtocolValidationError(f"{path} integer exceeds the JSON safe-integer range")
        return
    if isinstance(value, list):
        for index, item in enumerate(value):
            _assert_json_value(item, f"{path}[{index}]", depth + 1)
        return
    if isinstance(value, Mapping):
        for key, item in value.items():
            if not isinstance(key, str):
                raise ProtocolValidationError(f"{path} object keys must be strings")
            _assert_json_value(item, f"{path}.{key}", depth + 1)
        return
    raise ProtocolValidationError(f"{path} contains unsupported JSON value {type(value).__name__}")


def _validate_timestamp(value: Any) -> None:
    if not isinstance(value, str) or not _RFC3339.fullmatch(value):
        raise ProtocolValidationError("recorded_at must be an RFC3339 timestamp with timezone")
    candidate = value[:-1] + "+00:00" if value.endswith("Z") else value
    try:
        parsed = datetime.fromisoformat(candidate)
    except ValueError as exc:
        raise ProtocolValidationError("recorded_at must be a valid RFC3339 timestamp") from exc
    if parsed.tzinfo is None or parsed.utcoffset() is None:
        raise ProtocolValidationError("recorded_at must include a UTC offset")


def _canonical_json(value: Any) -> bytes:
    _assert_json_value(value)
    try:
        return json.dumps(
            value, ensure_ascii=False, allow_nan=False, sort_keys=True, separators=(",", ":")
        ).encode("utf-8")
    except (TypeError, ValueError) as exc:
        raise ProtocolValidationError(f"event contains non-JSON data: {exc}") from exc


def _body_hash(body: Mapping[str, Any]) -> str:
    return hashlib.sha256(_canonical_json(body)).hexdigest()


def create_session_event(
    *,
    event_id: str,
    session_id: str,
    sequence: int,
    actor_id: str,
    fencing_token: str,
    event_type: str,
    recorded_at: str,
    payload: Mapping[str, Any],
    prev_hash: str = GENESIS_HASH,
) -> dict[str, Any]:
    """Create a validated envelope; counters are per-session and tokens are decimal u64 strings."""
    if isinstance(sequence, bool) or not isinstance(sequence, int) or not 1 <= sequence <= MAX_SAFE_SEQUENCE:
        raise ProtocolValidationError("sequence must be a positive safe integer")
    if not isinstance(payload, Mapping):
        raise ProtocolValidationError("payload must be an object")
    event: dict[str, Any] = {
        "schema": SCHEMA_ID,
        "event_id": event_id,
        "session_id": session_id,
        "sequence": sequence,
        "actor_id": actor_id,
        "fencing_token": fencing_token,
        "event_type": event_type,
        "recorded_at": recorded_at,
        "payload": dict(payload),
        "prev_hash": prev_hash,
    }
    event["event_hash"] = _body_hash(event)
    return validate_session_event(event)


def validate_session_event(
    event: Mapping[str, Any], *, previous_event: Mapping[str, Any] | None = None
) -> dict[str, Any]:
    """Validate an event and optionally its contiguous hash-chain predecessor."""
    if not isinstance(event, Mapping):
        raise ProtocolValidationError("event must be a mapping")
    keys = set(event)
    missing, extra = _EVENT_FIELDS - keys, keys - _EVENT_FIELDS
    if missing:
        raise ProtocolValidationError(f"missing event fields: {', '.join(sorted(missing))}")
    if extra:
        raise ProtocolValidationError(f"unknown event fields: {', '.join(sorted(extra))}")
    if event["schema"] != SCHEMA_ID:
        raise ProtocolValidationError(f"schema must be {SCHEMA_ID}")
    for name in ("event_id", "session_id", "actor_id"):
        _validate_identifier(event[name], name)
    sequence = event["sequence"]
    if isinstance(sequence, bool) or not isinstance(sequence, int) or not 1 <= sequence <= MAX_SAFE_SEQUENCE:
        raise ProtocolValidationError("sequence must be a positive safe integer")
    token_text = event["fencing_token"]
    if not isinstance(token_text, str) or not _U64_TEXT.fullmatch(token_text) or int(token_text) > MAX_U64:
        raise ProtocolValidationError("fencing_token must be a canonical positive u64 decimal string")
    if not isinstance(event["event_type"], str) or event["event_type"] not in EVENT_TYPES:
        raise ProtocolValidationError(f"unsupported event_type: {event['event_type']!r}")
    _validate_timestamp(event["recorded_at"])
    if not isinstance(event["payload"], Mapping):
        raise ProtocolValidationError("payload must be an object")
    _assert_json_value(event["payload"])
    for name in ("prev_hash", "event_hash"):
        if not isinstance(event[name], str) or not _HEX_256.fullmatch(event[name]):
            raise ProtocolValidationError(f"{name} must be a lowercase SHA-256 hex digest")

    body = {key: event[key] for key in event if key != "event_hash"}
    if not hmac.compare_digest(_body_hash(body), event["event_hash"]):
        raise ProtocolValidationError("event_hash does not match canonical event body")
    if sequence == 1 and event["prev_hash"] != GENESIS_HASH:
        raise ProtocolValidationError("first event must link to GENESIS_HASH")

    if previous_event is not None:
        previous = validate_session_event(previous_event)
        if event["session_id"] != previous["session_id"]:
            raise ProtocolValidationError("event chain cannot cross sessions")
        if sequence != previous["sequence"] + 1:
            raise ProtocolValidationError("event sequence must be contiguous")
        if event["prev_hash"] != previous["event_hash"]:
            raise ProtocolValidationError("prev_hash does not match preceding event")
        if int(token_text) < int(previous["fencing_token"]):
            raise ProtocolValidationError("stale fencing_token is not allowed")
    return dict(event)


def serialize_session_event(event: Mapping[str, Any]) -> bytes:
    """Return one canonical UTF-8 JSON record for an append-only log."""
    return _canonical_json(validate_session_event(event))


def parse_session_event(
    raw: bytes | str, *, previous_event: Mapping[str, Any] | None = None
) -> dict[str, Any]:
    """Parse and validate one event; duplicate JSON object keys are rejected."""
    try:
        text = raw.decode("utf-8") if isinstance(raw, bytes) else raw
        if not isinstance(text, str):
            raise TypeError("input must be UTF-8 bytes or str")
        event = json.loads(text, object_pairs_hook=_unique_object)
    except (UnicodeDecodeError, json.JSONDecodeError, TypeError) as exc:
        raise ProtocolValidationError(f"invalid event JSON: {exc}") from exc
    return validate_session_event(event, previous_event=previous_event)


def _unique_object(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    result: dict[str, Any] = {}
    for key, value in pairs:
        if key in result:
            raise ProtocolValidationError(f"duplicate JSON key: {key}")
        result[key] = value
    return result
