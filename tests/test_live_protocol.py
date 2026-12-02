from __future__ import annotations

import json
from pathlib import Path

import pytest

from nexus_memory.live_protocol import (
    GENESIS_HASH,
    MAX_U64,
    ProtocolValidationError,
    create_session_event,
    parse_session_event,
    serialize_session_event,
    validate_session_event,
)

STAMP = "2026-11-27T03:00:00Z"


def make_event(**overrides):
    args = {
        "event_id": "evt-1", "session_id": "sess-1", "sequence": 1,
        "actor_id": "harness:codex", "fencing_token": "1",
        "event_type": "session.created", "recorded_at": STAMP,
        "payload": {"project_id": "proj-1", "title": "demo"},
    }
    args.update(overrides)
    return create_session_event(**args)


def test_canonical_serialization_is_deterministic_and_round_trips():
    left = make_event(payload={"a": 1, "b": 2})
    right = make_event(payload={"b": 2, "a": 1})
    assert left["event_hash"] == right["event_hash"]
    encoded = serialize_session_event(left)
    assert encoded == serialize_session_event(right)
    assert parse_session_event(encoded) == left


def test_fixture_chain_validates_and_increases_fencing_token():
    fixture = Path(__file__).parent / "fixtures/live_protocol/v1_chain.jsonl"
    previous = None
    events = []
    for line in fixture.read_bytes().splitlines():
        current = parse_session_event(line, previous_event=previous)
        events.append(current)
        previous = current
    assert [x["sequence"] for x in events] == [1, 2]
    assert [x["fencing_token"] for x in events] == ["7", "8"]


def test_schema_matches_envelope_and_disallows_unknown_top_level_fields():
    schema_path = Path(__file__).parents[1] / "schemas/nexus.session-event.v1.schema.json"
    schema = json.loads(schema_path.read_text())
    assert set(schema["required"]) == set(make_event())
    assert schema["additionalProperties"] is False


def test_rejects_unknown_missing_and_non_json_fields():
    with pytest.raises(ProtocolValidationError, match="unsupported event_type"):
        make_event(event_type="arbitrary.write")
    original = make_event()
    without = {k: v for k, v in original.items() if k != "actor_id"}
    with pytest.raises(ProtocolValidationError, match="missing event fields"):
        validate_session_event(without)
    with pytest.raises(ProtocolValidationError, match="unsupported JSON value float"):
        make_event(payload={"not_deterministic": 1.25})
    with pytest.raises(ProtocolValidationError, match="object keys must be strings"):
        make_event(payload={1: "not-json-key"})


@pytest.mark.parametrize(
    "overrides, message",
    [
        ({"sequence": True}, "positive safe integer"),
        ({"sequence": 9_007_199_254_740_992}, "positive safe integer"),
        ({"fencing_token": "0"}, "canonical positive u64"),
        ({"fencing_token": "01"}, "canonical positive u64"),
        ({"fencing_token": str(MAX_U64 + 1)}, "canonical positive u64"),
        ({"recorded_at": "2026-11-27T03:00:00"}, "RFC3339 timestamp with timezone"),
    ],
)
def test_rejects_invalid_numbers_and_timestamps(overrides, message):
    with pytest.raises(ProtocolValidationError, match=message):
        make_event(**overrides)


def test_rejects_tampered_hash_and_duplicate_json_keys():
    created = make_event()
    tampered = dict(created, payload={"title": "tampered"})
    with pytest.raises(ProtocolValidationError, match="event_hash does not match"):
        validate_session_event(tampered)
    with pytest.raises(ProtocolValidationError, match="duplicate JSON key"):
        parse_session_event(b'{"schema":"nexus.session-event.v1","schema":"other"}')


def test_rejects_non_contiguous_cross_session_and_stale_chain():
    first = make_event(fencing_token="7")
    stale = make_event(
        event_id="evt-2", sequence=2, event_type="turn.started",
        fencing_token="6", prev_hash=first["event_hash"], payload={},
    )
    with pytest.raises(ProtocolValidationError, match="stale fencing_token"):
        validate_session_event(stale, previous_event=first)
    gap = make_event(
        event_id="evt-3", sequence=3, event_type="turn.started",
        fencing_token="8", prev_hash=first["event_hash"], payload={},
    )
    with pytest.raises(ProtocolValidationError, match="sequence must be contiguous"):
        validate_session_event(gap, previous_event=first)
    other_session = make_event(
        event_id="evt-2", session_id="sess-other", sequence=2,
        event_type="turn.started", fencing_token="8",
        prev_hash=first["event_hash"], payload={},
    )
    with pytest.raises(ProtocolValidationError, match="cannot cross sessions"):
        validate_session_event(other_session, previous_event=first)


def test_first_event_requires_genesis_hash():
    with pytest.raises(ProtocolValidationError, match="first event must link"):
        make_event(prev_hash="a" * 64)
    assert make_event()["prev_hash"] == GENESIS_HASH
