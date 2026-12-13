from __future__ import annotations

import json
import sqlite3
from pathlib import Path

from nexus_memory.antigravity_native import read_antigravity_conv_db_steps, write_antigravity_native_conversation
from nexus_memory.claude_code import build_native_sessions, encode_jsonl, parse_claude_code_session
from nexus_memory.codex import build_codex_rollouts, parse_rollout
from nexus_memory.harnesses_extended import build_t3code_sessions, merge_t3code_threads_batch, parse_t3code_source
from nexus_memory.live_bridge import export_canonical_sqlite_to_graphs, import_graphs_to_canonical_sqlite
from nexus_memory.model import ConversationGraph, MessageNode


def _graph(tmp_path: Path) -> ConversationGraph:
    nodes = (
        MessageNode("u", None, ("t",), "user", "Prompt **with Markdown**", "2026-01-01T00:00:00Z", "Prompt **with Markdown**", {}),
        MessageNode("t", "u", ("a",), "thinking", "private reasoning", "2026-01-01T00:00:01Z", {"type": "thinking", "signature": "sig"}, {}),
        MessageNode("a", "t", ("c",), "assistant", "Answer *formatted*", "2026-01-01T00:00:02Z", "Answer *formatted*", {}),
        MessageNode("c", "a", ("r",), "tool_call", "tool:run_command", "2026-01-01T00:00:03Z", {"call_id": "call-1", "name": "run_command", "command": "printf hi", "arguments": {"command": "printf hi"}}, {}, event_type="tool_use"),
        MessageNode("r", "c", (), "tool_result", "stdout\n", "2026-01-01T00:00:04Z", {"call_id": "call-1", "tool_name": "run_command", "command": "printf hi", "output": "stdout\n", "exit_code": 0}, {}, event_type="tool_result"),
    )
    return ConversationGraph(
        source_format="fixture",
        source_id="four-harness-fidelity",
        title="Fidelity fixture",
        workspace=str(tmp_path),
        nodes=nodes,
        root_ids=("u",),
        active_node_id="r",
        metadata={"project_id": "project-1", "project_name": "Project One", "section_id": "section-1", "section_name": "Section One"},
        raw_source={},
    )


def test_antigravity_rich_steps_round_trip(tmp_path: Path) -> None:
    root = tmp_path / "antigravity"
    root.mkdir()
    graph = _graph(tmp_path)
    turns = [{"role": n.role, "text": n.text, "timestamp": n.timestamp, "content": n.content, "event_type": n.event_type} for n in graph.nodes]
    turns[3]["content"] = graph.nodes[3].content
    turns[4]["content"] = graph.nodes[4].content
    write_antigravity_native_conversation(root, conv_id="conv-1", title=graph.title or "", workspace=str(tmp_path), turns=turns, now_ms=1760000000000, group_id="section-1")
    steps, _ = read_antigravity_conv_db_steps(root / "conversations" / "conv-1.db")
    assert [s["role"] for s in steps] == ["user", "thinking", "assistant", "tool_call", "tool_result"]
    assert "Markdown" in steps[0]["text"]
    assert steps[3]["call_id"] == "call-1"
    assert steps[4]["exit_code"] == 0


def test_claude_codex_and_t3_preserve_rich_events(tmp_path: Path) -> None:
    graph = _graph(tmp_path)
    cc_sessions, _ = build_native_sessions(graph, cwd=tmp_path)
    cc_path = tmp_path / "claude.jsonl"
    cc_path.write_bytes(encode_jsonl(cc_sessions[0]["records"]))
    cc = parse_claude_code_session(cc_path)
    assert any(isinstance(n.content, list) and any(b.get("type") == "thinking" for b in n.content if isinstance(b, dict)) for n in cc.nodes)
    assert any(isinstance(n.content, list) and any(b.get("type") == "tool_use" for b in n.content if isinstance(b, dict)) for n in cc.nodes)

    cx_sessions, _ = build_codex_rollouts(graph, cwd=tmp_path)
    cx_path = tmp_path / "rollout.jsonl"
    cx_path.write_bytes(encode_jsonl(cx_sessions[0]["records"]))
    cx = parse_rollout(cx_path)
    assert any(n.role == "thinking" for n in cx.nodes)
    assert any(n.role == "tool_call" for n in cx.nodes)

    t3_sessions, _ = build_t3code_sessions(graph, cwd=tmp_path)
    state = tmp_path / "statev2.sqlite"
    merge_t3code_threads_batch(state, [t3_sessions[0]["payload"]])
    t3 = parse_t3code_source(state, include_settled=True)
    assert t3 and any(n.event_type == "reasoning" for n in t3[0].nodes)
    assert t3[0].metadata["section_id"] == "section-1"


def test_live_bridge_preserves_tool_and_section_metadata(tmp_path: Path) -> None:
    db = tmp_path / "canonical.sqlite"
    conn = sqlite3.connect(db)
    conn.executescript("""
      CREATE TABLE session_events(session_id TEXT, sequence INTEGER, event_id TEXT UNIQUE, event_json TEXT, PRIMARY KEY(session_id,sequence));
      CREATE TABLE sessions(session_id TEXT PRIMARY KEY, project_id TEXT, parent_session_id TEXT, root_session_id TEXT, relation_kind TEXT, title TEXT, workspace_cwd TEXT, head_sequence INTEGER, head_hash TEXT, status TEXT, created_at_ms INTEGER, updated_at_ms INTEGER);
      CREATE TABLE projects(project_id TEXT PRIMARY KEY, canonical_root_path TEXT UNIQUE, title TEXT, git_remote TEXT, updated_at_ms INTEGER);
    """)
    conn.close()
    graph = _graph(tmp_path)
    import_graphs_to_canonical_sqlite(db, [graph], redact_secrets=False)
    exported = export_canonical_sqlite_to_graphs(db, session_id=graph.source_id)[0]
    assert exported.metadata["project_id"] == "project-1"
    assert [n.role for n in exported.nodes] == [n.role for n in graph.nodes]
    assert exported.nodes[3].content["call_id"] == "call-1"


def test_antigravity_streaming_barrier_and_annotation_preserve(tmp_path: Path) -> None:
    from nexus_memory.antigravity_native import _is_uuid_like, encode_planner_step_blobs_rich

    root = tmp_path / ".gemini" / "antigravity"
    ann_dir = root / "annotations"
    ann_dir.mkdir(parents=True)
    (ann_dir / "conv-stream.pbtxt").write_text('title:"Old"  starred:true  tags:"keep-me"', encoding="utf-8")

    res = write_antigravity_native_conversation(
        root,
        conv_id="conv-stream",
        title="Streaming Test",
        workspace=str(tmp_path),
        turns=[{"role": "user", "text": "Inspect DB", "timestamp": "2026-01-01T00:00:00Z"}],
        now_ms=1760000000000,
        group_id="sec-9",
        section_name="Release Stream",
    )
    resolved_gid = res["group_id"]
    assert _is_uuid_like(resolved_gid) and resolved_gid != "sec-9"
    ann_raw = (ann_dir / "conv-stream.pbtxt").read_text(encoding="utf-8")
    assert "starred:true" in ann_raw
    assert 'tags:"keep-me"' in ann_raw
    assert f'conversation_group_id:"{resolved_gid}"' in ann_raw
    assert 'conversation_group_id:"sec-9"' not in ann_raw

    db_path = root / "conversations" / "conv-stream.db"
    meta_pb, partial_pb = encode_planner_step_blobs_rich(
        "Truncated `backtick",
        step_uuid="33333333-3333-4333-8333-333333333333",
        ts_ms=1760000001000,
    )
    conn = sqlite3.connect(db_path)
    try:
        conn.execute(
            "INSERT INTO steps(idx, step_type, status, has_subtrajectory, metadata, step_payload, step_format) VALUES (1, 15, 8, 0, ?, ?, 0)",
            (meta_pb, partial_pb),
        )
        conn.commit()
    finally:
        conn.close()

    steps_mid, _ = read_antigravity_conv_db_steps(db_path)
    assert [s["role"] for s in steps_mid] == ["user"]

    meta_pb2, full_pb = encode_planner_step_blobs_rich(
        "Complete `backtick` answer.",
        step_uuid="33333333-3333-4333-8333-333333333333",
        ts_ms=1760000002000,
    )
    conn = sqlite3.connect(db_path)
    try:
        conn.execute("UPDATE steps SET status = 3, metadata = ?, step_payload = ? WHERE idx = 1", (meta_pb2, full_pb))
        conn.commit()
    finally:
        conn.close()

    steps_done, _ = read_antigravity_conv_db_steps(db_path)
    assert [s["role"] for s in steps_done] == ["user", "assistant"]
    assert steps_done[1]["text"] == "Complete `backtick` answer."


def test_antigravity_empty_group_id_does_not_clobber_existing_summary(tmp_path: Path) -> None:
    from nexus_memory.antigravity_native import _is_uuid_like

    root = tmp_path / ".gemini" / "antigravity"
    root.mkdir(parents=True)
    summaries = root / "conversation_summaries.db"
    conn = sqlite3.connect(summaries)
    try:
        conn.execute(
            """CREATE TABLE conversation_summaries (
                conversation_id TEXT PRIMARY KEY,
                title TEXT, preview TEXT, step_count INTEGER, last_modified_time TEXT,
                workspace_uris TEXT, status TEXT, source TEXT, project_id TEXT, agent_name TEXT,
                parent_conversation_id TEXT, nesting_depth INTEGER, battle_id TEXT,
                winning_conversation_id TEXT, not_fully_idle INTEGER, killed INTEGER,
                last_user_input_time TEXT, last_user_input_step_index INTEGER,
                app_data_dir TEXT, raw_summary BLOB, group_id TEXT
            )"""
        )
        conn.commit()
    finally:
        conn.close()

    res1 = write_antigravity_native_conversation(
        root,
        conv_id="conv-preserve-grp",
        title="Preserve Group",
        workspace=str(tmp_path),
        turns=[{"role": "user", "text": "Hello", "timestamp": "2026-01-01T00:00:00Z"}],
        now_ms=1760000000000,
        group_id="sec-existing-1",
        section_name="Existing Section",
    )
    expected_gid = res1["group_id"]
    assert _is_uuid_like(expected_gid) and expected_gid != "sec-existing-1"
    # Second write with empty group_id MUST NOT clobber existing group_id!
    write_antigravity_native_conversation(
        root,
        conv_id="conv-preserve-grp",
        title="Preserve Group Updated",
        workspace=str(tmp_path),
        turns=[{"role": "user", "text": "Hello again", "timestamp": "2026-01-01T00:00:01Z"}],
        now_ms=1760000001000,
        group_id="",
    )
    conn = sqlite3.connect(summaries)
    try:
        row = conn.execute(
            "SELECT group_id, title FROM conversation_summaries WHERE conversation_id = 'conv-preserve-grp'"
        ).fetchone()
        assert row == (expected_gid, "Preserve Group Updated")
    finally:
        conn.close()
