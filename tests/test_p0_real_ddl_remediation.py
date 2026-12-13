"""Comprehensive Real-DDL P0/P1 Remediation Regression Suite for Nexus Memory Migrate (`nmm`).

Every SQLite fixture in this file uses the EXACT real host DDL (including all `NOT NULL`
constraints, primary keys, and foreign keys) extracted from live macOS installations:
- Codex / ChatGPT.app `state_5.sqlite` (64 migrations), `.codex-global-state.sqlite`, `thread_history_1.sqlite`
- Antigravity 2.39.0 `conversation_summaries.db` (+ legacy pre-`group_id` schema), `agyhub_summaries_proto.pb`, `config.json`
- Rust `store.rs` `canonical.sqlite` (`section_groups` & `section_memberships` WITHOUT ROWID)
- OpenCode `opencode.db` (64 migrations: `session_v2`, `session_message`, `session_part` without `id`, `project_directory`, `worktree`)
- WorkBuddy `workbuddy.db` (42-column `sessions` + `workspaces` + `spaces`)
- Cursor `state.vscdb` (`cursorDiskKV` + `ItemTable['composer.composerData']`)
"""

from __future__ import annotations

from contextlib import contextmanager
import json
import os
import sqlite3
import sys
from pathlib import Path
from typing import Iterator

import pytest

from nexus_memory.antigravity_native import (
    encode_field_bytes,
    encode_field_str,
    encode_field_varint,
    decode_pb_fields,
    read_agyhub_summaries_proto,
    write_antigravity_native_conversation,
)
from nexus_memory.bundle import preview, write_bundle
from nexus_memory.claude_code import build_native_sessions, encode_jsonl, parse_claude_code_session
from nexus_memory.claude_desktop_3p import (
    build_desktop_3p_local_agent_sessions,
    parse_local_agent_session,
)
from nexus_memory.codex import merge_codex_state5_and_history_batch
from nexus_memory.ecosystem import (
    build_opencode_sessions,
    build_pi_session,
    merge_opencode_sessions_batch,
    parse_antigravity_brain_dir,
    parse_opencode_sqlite,
    parse_pi_session,
)
from nexus_memory.harnesses_extended import (
    assert_not_live_t3_userdata_path,
    build_t3code_sessions,
    merge_t3code_thread_into_statev2,
    merge_t3code_threads_batch,
    merge_workbuddy_sessions_batch,
    parse_t3code_source,
    parse_workbuddy_home,
)
from nexus_memory.live_bridge import (
    export_canonical_sqlite_to_graphs,
    import_graphs_to_canonical_sqlite,
)
from nexus_memory.matrix import build_matrix_data, evaluate_pair
from nexus_memory.model import ConversationGraph, MessageNode
from nexus_memory.transaction import apply_bundle, rollback_transaction


REAL_CODEX_STATE5_DDL = """
CREATE TABLE projects (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    metadata TEXT NOT NULL DEFAULT '{}',
    position INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE project_roots (
    project_id TEXT NOT NULL REFERENCES projects(id) ON DELETE CASCADE,
    position INTEGER NOT NULL,
    path TEXT NOT NULL,
    PRIMARY KEY (project_id, position)
);
CREATE TABLE project_idempotency_keys (
    key TEXT PRIMARY KEY,
    project_id TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL
);
CREATE TABLE thread_sections (
    id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    appearance TEXT
);
CREATE TABLE threads (
    id TEXT PRIMARY KEY,
    rollout_path TEXT NOT NULL,
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    source TEXT NOT NULL,
    model_provider TEXT NOT NULL,
    cwd TEXT NOT NULL,
    title TEXT NOT NULL,
    sandbox_policy TEXT NOT NULL,
    approval_mode TEXT NOT NULL,
    tokens_used INTEGER NOT NULL DEFAULT 0,
    has_user_event INTEGER NOT NULL DEFAULT 0,
    archived INTEGER NOT NULL DEFAULT 0,
    archived_at INTEGER,
    git_sha TEXT,
    git_branch TEXT,
    git_origin_url TEXT,
    cli_version TEXT NOT NULL DEFAULT '',
    first_user_message TEXT NOT NULL DEFAULT '',
    agent_nickname TEXT,
    agent_role TEXT,
    memory_mode TEXT NOT NULL DEFAULT 'enabled',
    model TEXT,
    reasoning_effort TEXT,
    agent_path TEXT,
    created_at_ms INTEGER,
    updated_at_ms INTEGER,
    thread_source TEXT,
    preview TEXT NOT NULL DEFAULT '',
    recency_at INTEGER NOT NULL DEFAULT 0,
    recency_at_ms INTEGER NOT NULL DEFAULT 0,
    history_mode TEXT NOT NULL DEFAULT 'legacy',
    name TEXT,
    is_pinned INTEGER NOT NULL DEFAULT 0,
    thread_section_id TEXT REFERENCES thread_sections(id) ON DELETE SET NULL,
    section_position INTEGER,
    section_entered_at_ms INTEGER,
    project_id TEXT REFERENCES projects(id) ON DELETE SET NULL,
    originator TEXT,
    daybreak_enabled BOOLEAN,
    creator_user_id TEXT,
    creator_account_id TEXT,
    attached_thread_parent_id TEXT
);
"""

REAL_CODEX_GLOBAL_STATE_DDL = """
CREATE TABLE settings (
    scope TEXT NOT NULL,
    key TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (scope, key)
) WITHOUT ROWID;
"""

REAL_CODEX_HISTORY1_DDL = """
CREATE TABLE thread_history_projection_state (
    thread_id TEXT PRIMARY KEY,
    next_rollout_byte_offset INTEGER NOT NULL,
    next_rollout_ordinal INTEGER NOT NULL
);
CREATE TABLE thread_turns (
    thread_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    rollout_ordinal INTEGER NOT NULL,
    status TEXT NOT NULL,
    error_json TEXT,
    started_at INTEGER,
    completed_at INTEGER,
    duration_ms INTEGER,
    first_user_item_id TEXT,
    final_agent_item_id TEXT,
    rollout_byte_offset INTEGER,
    rollout_end_ordinal INTEGER,
    rollout_end_byte_offset INTEGER,
    root_turn_id TEXT,
    client_turn_id TEXT,
    PRIMARY KEY (thread_id, turn_id)
);
CREATE TABLE thread_items (
    thread_id TEXT NOT NULL,
    turn_id TEXT NOT NULL,
    item_id TEXT NOT NULL,
    rollout_ordinal INTEGER NOT NULL,
    created_at_ms INTEGER NOT NULL,
    item_json TEXT NOT NULL,
    item_type TEXT NOT NULL DEFAULT '',
    updated_at_ordinal INTEGER NOT NULL DEFAULT 0,
    started_at_ms INTEGER,
    completed_at_ms INTEGER,
    PRIMARY KEY (thread_id, turn_id, item_id)
);
"""

REAL_ANTIGRAVITY_SUMMARIES_DDL = """
CREATE TABLE conversation_summaries (
    conversation_id text,
    title text NOT NULL DEFAULT "",
    preview text NOT NULL DEFAULT "",
    step_count integer NOT NULL DEFAULT 0,
    last_modified_time datetime NOT NULL,
    workspace_uris text NOT NULL,
    status text NOT NULL DEFAULT "",
    source text NOT NULL DEFAULT "",
    project_id text NOT NULL DEFAULT "",
    agent_name text NOT NULL DEFAULT "",
    parent_conversation_id text NOT NULL DEFAULT "",
    nesting_depth integer NOT NULL DEFAULT 0,
    battle_id text NOT NULL DEFAULT "",
    winning_conversation_id text NOT NULL DEFAULT "",
    not_fully_idle numeric NOT NULL DEFAULT false,
    killed numeric NOT NULL DEFAULT false,
    last_user_input_time datetime NOT NULL,
    last_user_input_step_index integer NOT NULL DEFAULT -1,
    app_data_dir text NOT NULL DEFAULT "",
    raw_summary blob,
    group_id text NOT NULL DEFAULT "",
    PRIMARY KEY (conversation_id)
);
"""

REAL_RUST_CANONICAL_DDL = """
CREATE TABLE session_events (
    session_id TEXT NOT NULL,
    sequence INTEGER NOT NULL,
    event_id TEXT NOT NULL UNIQUE,
    event_json TEXT NOT NULL,
    PRIMARY KEY (session_id, sequence)
);
CREATE TABLE sessions (
    session_id TEXT PRIMARY KEY,
    project_id TEXT,
    parent_session_id TEXT,
    root_session_id TEXT,
    relation_kind TEXT,
    title TEXT,
    workspace_cwd TEXT,
    head_sequence INTEGER NOT NULL,
    head_hash TEXT NOT NULL,
    status TEXT NOT NULL,
    created_at_ms INTEGER NOT NULL,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE projects (
    project_id TEXT PRIMARY KEY,
    canonical_root_path TEXT NOT NULL UNIQUE,
    title TEXT NOT NULL,
    git_remote TEXT,
    updated_at_ms INTEGER NOT NULL
);
CREATE TABLE section_groups (
    section_id TEXT PRIMARY KEY,
    name TEXT NOT NULL,
    source_origin TEXT NOT NULL,
    updated_at_ms INTEGER NOT NULL
) WITHOUT ROWID;
CREATE TABLE section_memberships (
    section_id TEXT NOT NULL,
    session_id TEXT NOT NULL,
    source_item_key TEXT,
    added_at_ms INTEGER NOT NULL,
    PRIMARY KEY (section_id, session_id)
) WITHOUT ROWID;
"""

REAL_OPENCODE_64M_DDL = """
PRAGMA foreign_keys = ON;
CREATE TABLE project (
    id text PRIMARY KEY,
    worktree text NOT NULL,
    vcs text,
    name text,
    icon_url text,
    icon_color text,
    time_created integer NOT NULL,
    time_updated integer NOT NULL,
    time_initialized integer,
    sandboxes text NOT NULL,
    commands text,
    icon_url_override text,
    time_active integer DEFAULT 0 NOT NULL,
    time_archived integer
);
CREATE TABLE project_directory (
    project_id text NOT NULL,
    directory text NOT NULL,
    type text,
    strategy text,
    time_created integer NOT NULL,
    PRIMARY KEY(project_id, directory),
    FOREIGN KEY (project_id) REFERENCES project(id) ON DELETE CASCADE
);
CREATE TABLE worktree (
    project_id text NOT NULL,
    directory text NOT NULL,
    strategy text,
    time_created integer NOT NULL,
    PRIMARY KEY(project_id, directory),
    FOREIGN KEY (project_id) REFERENCES project(id) ON DELETE CASCADE
);
CREATE TABLE event_sequence (
    aggregate_id text PRIMARY KEY,
    seq integer NOT NULL,
    owner_id text
);
CREATE TABLE session_v2 (
    id text PRIMARY KEY,
    project_id text NOT NULL,
    workspace_id text,
    parent_id text,
    fork_session_id text,
    fork_boundary text,
    slug text NOT NULL,
    directory text NOT NULL,
    path text,
    title text,
    version text NOT NULL,
    share_url text,
    summary_additions integer,
    summary_deletions integer,
    summary_files integer,
    summary_diffs text,
    metadata text,
    cost real DEFAULT 0 NOT NULL,
    tokens_input integer DEFAULT 0 NOT NULL,
    tokens_output integer DEFAULT 0 NOT NULL,
    tokens_reasoning integer DEFAULT 0 NOT NULL,
    tokens_cache_read integer DEFAULT 0 NOT NULL,
    tokens_cache_write integer DEFAULT 0 NOT NULL,
    revert text,
    permission text,
    agent text,
    model text,
    time_created integer NOT NULL,
    time_updated integer NOT NULL,
    time_compacting integer,
    time_archived integer,
    time_suspended integer,
    resume_attempts integer DEFAULT 0 NOT NULL,
    time_idle integer,
    time_viewed integer,
    idle_outcome text,
    time_busy integer,
    FOREIGN KEY (project_id) REFERENCES project(id) ON DELETE CASCADE
);
CREATE TABLE session_message (
    id text PRIMARY KEY,
    session_id text NOT NULL,
    type text NOT NULL,
    seq integer NOT NULL,
    time_created integer NOT NULL,
    time_updated integer NOT NULL,
    data text NOT NULL,
    FOREIGN KEY (session_id) REFERENCES session_v2(id) ON DELETE CASCADE
);
CREATE TABLE session_part (
    message_id text NOT NULL,
    session_id text NOT NULL,
    ordinal integer NOT NULL,
    type text NOT NULL,
    call_id text,
    time_created integer NOT NULL,
    time_updated integer NOT NULL,
    data text NOT NULL,
    PRIMARY KEY (message_id, ordinal),
    FOREIGN KEY (message_id) REFERENCES session_message(id) ON DELETE CASCADE,
    FOREIGN KEY (session_id) REFERENCES session_v2(id) ON DELETE CASCADE
);
"""

REAL_WORKBUDDY_42COL_DDL = """
CREATE TABLE workspaces (
    path TEXT PRIMARY KEY,
    last_opened_at INTEGER NOT NULL
);
CREATE TABLE sessions (
    id TEXT PRIMARY KEY,
    user_id TEXT NOT NULL,
    workspace_path TEXT NOT NULL,
    cwd TEXT NOT NULL,
    title TEXT NOT NULL,
    custom_title TEXT,
    status TEXT NOT NULL DEFAULT 'Pending',
    created_at INTEGER NOT NULL,
    updated_at INTEGER NOT NULL,
    last_activity_at INTEGER,
    deleted_at INTEGER,
    is_playground INTEGER NOT NULL DEFAULT 0,
    source_mode TEXT,
    is_background_automation INTEGER,
    mode TEXT,
    model TEXT,
    expert_id TEXT,
    expert_locale TEXT,
    expert_runtime_identity TEXT,
    expert_marketplace TEXT,
    permission_mode TEXT,
    use_sandbox_cli INTEGER,
    project_id TEXT,
    plugin_context_json TEXT,
    addon_selection TEXT,
    session_settings TEXT,
    last_user_prompt_expert_selection TEXT,
    context_window INTEGER,
    buddy_snapshot_id TEXT,
    buddy_binding_json TEXT,
    thought_level TEXT,
    transport TEXT NOT NULL DEFAULT 'local',
    conversation_origin TEXT,
    visibility TEXT,
    group_id TEXT,
    group_title TEXT,
    agent_dirty INTEGER,
    agent_dirty_at INTEGER,
    agent_last_synced INTEGER,
    verified_at INTEGER,
    unread INTEGER NOT NULL DEFAULT 0,
    space_id TEXT,
    released_from_automation_id TEXT
);
"""


@contextmanager
def _open_db(path: Path) -> Iterator[sqlite3.Connection]:
    """Open SQLite connection, commit on normal exit, and ALWAYS close (required on Windows)."""
    conn = sqlite3.connect(path)
    try:
        yield conn
        conn.commit()
    finally:
        conn.close()


def _rich_graph(
    ws: Path,
    *,
    source_id: str = "remediation-sess-01",
    section_id: str = "sec-destruction-era",
    section_name: str = "Destruction Era",
    parent_session_id: str | None = None,
) -> ConversationGraph:
    nodes = (
        MessageNode("n1", None, ("n2",), "user", "Run tests and check repo status.", "2026-12-13T01:00:00Z", "Run tests and check repo status.", {}),
        MessageNode("n2", "n1", ("n3",), "thinking", "Need to inspect git status and query MCP.", "2026-12-13T01:00:01Z", {"type": "thinking"}, {}),
        MessageNode("n3", "n2", ("n4",), "assistant", "Checking git status first.", "2026-12-13T01:00:02Z", "Checking git status first.", {}),
        MessageNode(
            "n4",
            "n3",
            ("n5",),
            "tool_call",
            "run_command",
            "2026-12-13T01:00:03Z",
            {"call_id": "call-exec-1", "name": "run_command", "command": "git status -s", "arguments": {"command": "git status -s"}},
            {},
            event_type="tool_use",
        ),
        MessageNode(
            "n5",
            "n4",
            ("n6",),
            "tool_result",
            "M src/app.py\n",
            "2026-12-13T01:00:04Z",
            {"call_id": "call-exec-1", "tool_name": "run_command", "output": "M src/app.py\n", "exit_code": 0, "is_error": False},
            {},
            event_type="tool_result",
            parent_tool_use_id="call-exec-1",
        ),
        MessageNode(
            "n6",
            "n5",
            ("n7",),
            "tool_call",
            "mcp_github_list_issues",
            "2026-12-13T01:00:05Z",
            {"call_id": "call-mcp-2", "name": "mcp_github_list_issues", "arguments": {"repo": "DestroyedTeam/NexusMemory"}},
            {},
            event_type="tool_use",
        ),
        MessageNode(
            "n7",
            "n6",
            ("n8",),
            "tool_result",
            "[]",
            "2026-12-13T01:00:06Z",
            {"call_id": "call-mcp-2", "tool_name": "mcp_github_list_issues", "output": "[]", "is_error": False},
            {},
            event_type="tool_result",
            parent_tool_use_id="call-mcp-2",
        ),
        MessageNode(
            "n8",
            "n7",
            ("n9",),
            "tool_call",
            "dangling_tool",
            "2026-12-13T01:00:07Z",
            {"call_id": "call-orphan-99", "name": "dangling_tool", "arguments": {"x": 1}},
            {},
            event_type="tool_use",
        ),
        MessageNode("n9", "n8", (), "assistant", "Working tree has 1 modified file and 0 open issues.", "2026-12-13T01:00:08Z", "Working tree has 1 modified file and 0 open issues.", {}),
    )
    meta: dict[str, object] = {
        "project_id": "proj-alpha",
        "project_name": "Alpha Project",
        "section_id": section_id,
        "section_name": section_name,
    }
    if parent_session_id:
        meta["parent_session_id"] = parent_session_id
    return ConversationGraph(
        source_format="synthetic",
        source_id=source_id,
        title="Full Remediation Session",
        workspace=str(ws),
        nodes=nodes,
        root_ids=("n1",),
        active_node_id="n9",
        metadata=meta,
        raw_source={},
    )


def test_p0_1_codex_real_64_migration_ddl_dual_layer_and_structured_thread_items(tmp_path: Path) -> None:
    ws = tmp_path / "alpha-repo"
    ws.mkdir()
    codex_home = tmp_path / "codex-home"
    codex_home.mkdir()

    # Seed REAL 64-migration state_5.sqlite, .codex-global-state.sqlite, and thread_history_1.sqlite
    s5 = codex_home / "state_5.sqlite"
    with _open_db(s5) as c:
        c.executescript(REAL_CODEX_STATE5_DDL)
    gs = codex_home / ".codex-global-state.sqlite"
    with _open_db(gs) as c:
        c.executescript(REAL_CODEX_GLOBAL_STATE_DDL)
        c.execute(
            "INSERT INTO settings(scope, key, value) VALUES (?, ?, ?)",
            ("electron-owner-atoms:owner-test", "unified-sidebar-project-order-v1", json.dumps([])),
        )
        c.execute(
            "INSERT INTO settings(scope, key, value) VALUES (?, ?, ?)",
            (
                "electron-owner-atoms:owner-test",
                "sidebar-custom-sections-v3",
                json.dumps(
                    {
                        "acct-1": {
                            "sections": [],
                            "collapsedSectionIds": [],
                            "sectionOrder": [],
                            "threadHostIds": {},
                            "appServerLegacySectionIds": [],
                            "appServerMigratedHostIds": ["local"],
                        }
                    }
                ),
            ),
        )
    th = codex_home / "thread_history_1.sqlite"
    with _open_db(th) as c:
        c.executescript(REAL_CODEX_HISTORY1_DDL)

    bdir = tmp_path / "bundle-codex"
    write_bundle([_rich_graph(ws)], target="codex", cwd=ws, out=bdir)
    tx = apply_bundle(bdir, target_root=codex_home, apply=True)
    assert tx["post_write_verification"]["ok"] is True

    # Verify state_5.sqlite NOT NULL columns & section positioning
    with _open_db(s5) as c:
        proj_rows = c.execute("SELECT id, name, metadata, position, created_at_ms, updated_at_ms FROM projects").fetchall()
        assert len(proj_rows) == 1
        pid, pname, pmeta, ppos, c_ms, u_ms = proj_rows[0]
        assert pmeta == "{}" and ppos == 0 and c_ms > 0 and u_ms > 0
        root_rows = c.execute("SELECT project_id, position, path FROM project_roots").fetchall()
        assert len(root_rows) == 1 and root_rows[0][0] == pid and root_rows[0][1] == 0
        idem_rows = c.execute("SELECT key, project_id, created_at_ms FROM project_idempotency_keys").fetchall()
        assert len(idem_rows) == 1 and idem_rows[0][1] == pid
        legacy_id = idem_rows[0][0]

        sec_rows = c.execute("SELECT id, name, appearance FROM thread_sections").fetchall()
        assert sec_rows == [("sec-destruction-era", "Destruction Era", None)]
        t_rows = c.execute("SELECT id, project_id, thread_section_id, section_position, section_entered_at_ms FROM threads").fetchall()
        assert len(t_rows) == 1
        tid, t_pid, t_sec, t_spos, t_senter = t_rows[0]
        assert t_pid == pid and t_sec == "sec-destruction-era" and t_spos == 0 and t_senter > 0

    # Verify dual-layer .codex-global-state.sqlite synchronization
    with _open_db(gs) as c:
        kv = {(r[0], r[1]): json.loads(r[2]) for r in c.execute("SELECT scope, key, value FROM settings")}
        assert legacy_id in kv[("global", "local-projects")]
        assert legacy_id in kv[("global", "project-order")]
        assert kv[("global", "thread-project-assignments")][tid]["projectId"] == legacy_id
        host_map = kv[("global", "app-server-project-id-by-legacy-project-id-by-host")]
        assert any(m.get(legacy_id) == pid for m in host_map.values() if isinstance(m, dict))
        assert f"codex:project:{legacy_id}" in kv[("electron-owner-atoms:owner-test", "unified-sidebar-project-order-v1")]
        sc_v3 = kv[("electron-owner-atoms:owner-test", "sidebar-custom-sections-v3")]["acct-1"]
        assert any(
            s.get("name") == "Destruction Era"
            and (s.get("hostSectionIds") or {}).get("local") == "sec-destruction-era"
            and f"codex:thread:local:{tid}" in (s.get("itemKeys") or [])
            for s in sc_v3["sections"]
        )
        assert sc_v3["threadHostIds"][tid] == "local"
        assert "custom:sec-destruction-era" in sc_v3["sectionOrder"]
        assert "sec-destruction-era" not in sc_v3["sectionOrder"]
        assert kv[("global", "thread-project-membership-host-ids")][tid] == "local"

    # Verify structured thread_items (paired commandExecution + mcpToolCall + reasoning; zero orphan output)
    with _open_db(th) as c:
        items = [(r[0], json.loads(r[1])) for r in c.execute("SELECT item_type, item_json FROM thread_items ORDER BY rollout_ordinal")]
        types = [t for t, _ in items]
        assert "commandExecution" in types
        assert "mcpToolCall" in types
        assert "reasoning" in types
        assert "agentMessage" in types
        assert "functionCallOutput" not in types
        exec_items = [obj for t, obj in items if t == "commandExecution"]
        assert len(exec_items) == 1
        assert exec_items[0]["command"] == "git status -s"
        assert "src/app.py" in exec_items[0]["aggregatedOutput"]
        assert exec_items[0]["exitCode"] == 0
        mcp_items = [obj for t, obj in items if t == "mcpToolCall"]
        assert len(mcp_items) == 1
        assert mcp_items[0]["server"] == "github" and mcp_items[0]["tool"] == "list_issues"
        raw_dump = json.dumps(items)
        assert "unpaired_tool_call" not in raw_dump and "nexus-result-" not in raw_dump

    # Verify pristine rollback restores .codex-global-state.sqlite & state_5.sqlite cleanly
    rb = rollback_transaction(tx["journal_dir"])
    assert rb["ok"] is True


def test_p0_2_claude_code_assistant_list_tool_use_pairing_and_3p_chat_cowork_scope(tmp_path: Path) -> None:
    ws = tmp_path / "claude-proj"
    ws.mkdir()
    nodes = (
        MessageNode("u1", None, ("a1",), "user", "Check file", "2026-12-13T01:00:00Z", [{"type": "input_text", "text": "Check file"}], {}),
        MessageNode(
            "a1",
            "u1",
            ("u2",),
            "assistant",
            "Reading file",
            "2026-12-13T01:00:01Z",
            [
                {"type": "thinking", "thinking": "Inspect README"},
                {"type": "output_text", "text": "Reading file"},
                {"type": "tool_use", "id": "toolu_valid_1", "name": "Read", "input": {"path": "README.md"}},
                {"type": "tool_use", "id": "toolu_orphan_9", "name": "Bash", "input": {"cmd": "ls"}},
            ],
            {},
        ),
        MessageNode(
            "u2",
            "a1",
            ("tr_bad",),
            "user",
            "Result",
            "2026-12-13T01:00:02Z",
            [
                {"type": "input_text", "text": "Follow-up after tool"},
                {"type": "tool_result", "tool_use_id": "toolu_valid_1", "content": "# Readme"},
            ],
            {},
        ),
        MessageNode(
            "tr_bad",
            "u2",
            ("a2",),
            "tool_result",
            "empty id result",
            "2026-12-13T01:00:03Z",
            {"tool_use_id": "", "content": "orphan"},
            {},
        ),
        MessageNode("a2", "tr_bad", (), "assistant", "All checked.", "2026-12-13T01:00:04Z", "All checked.", {}),
    )
    graph = ConversationGraph(
        source_format="synthetic",
        source_id="claude-p0-2",
        title="Claude P0-2",
        workspace=str(ws),
        nodes=nodes,
        root_ids=("u1",),
        active_node_id="a2",
        metadata={"section_id": "sec-1", "section_name": "Destruction Era"},
        raw_source={},
    )

    sessions, losses = build_native_sessions(graph, cwd=ws)
    assert len(sessions) == 1
    recs = sessions[0]["records"]
    raw_text = encode_jsonl(recs).decode("utf-8")
    assert "nexus-migrated" not in raw_text
    assert '"input_text"' not in raw_text
    assert '"output_text"' not in raw_text
    assert '"tool_use_id": ""' not in raw_text
    assert any(l["feature"] == "unpaired_tool_events_omitted_for_api_validity" for l in losses)

    # Verify strict 1:1 adjacent tool_use -> tool_result & stop_reason == "tool_use"
    asst_tool_idx = next(
        i for i, r in enumerate(recs)
        if r["type"] == "assistant"
        and isinstance(r["message"]["content"], list)
        and any(b.get("type") == "tool_use" for b in r["message"]["content"])
    )
    asst_msg = recs[asst_tool_idx]["message"]
    assert asst_msg["stop_reason"] == "tool_use"
    tool_ids = [b["id"] for b in asst_msg["content"] if b.get("type") == "tool_use"]
    assert tool_ids == ["toolu_valid_1"]
    next_user = recs[asst_tool_idx + 1]
    assert next_user["type"] == "user"
    assert isinstance(next_user["message"]["content"], list)
    assert next_user["message"]["content"][0]["type"] == "tool_result"
    assert next_user["message"]["content"][0]["tool_use_id"] == "toolu_valid_1"

    # Claude Desktop 3P Chat/Cowork: preserves rich tool_use/tool_result/thinking & remaps real <device>/<org> scope!
    chat_sessions, chat_losses = build_desktop_3p_local_agent_sessions(graph, lane="claude-desktop-3p-chat", cwd=ws)
    assert len(chat_sessions) == 1
    chat_sdir = tmp_path / "local_chat_test"
    chat_sdir.mkdir()
    (chat_sdir / "audit.jsonl").write_bytes(encode_jsonl(chat_sessions[0]["records"]))
    parsed_chat = parse_local_agent_session(chat_sdir)
    assert any(
        isinstance(n.content, list) and any(b.get("type") == "tool_use" for b in n.content if isinstance(b, dict))
        for n in parsed_chat.nodes
    )
    assert any(l["feature"] == "sidebar_section_group" for l in chat_losses)

    # Real local-agent-mode-sessions/<real-dev>/<real-org> scope remapping in transaction.py
    bdir = tmp_path / "bundle-3p-chat"
    write_bundle([graph], target="claude-desktop-3p-chat", cwd=ws, out=bdir)
    c3p_root = tmp_path / "Claude-3p"
    real_scope = c3p_root / "local-agent-mode-sessions" / "real-device-abc" / "real-org-xyz"
    real_scope.mkdir(parents=True)
    tx = apply_bundle(bdir, target_root=c3p_root, apply=True)
    assert tx["post_write_verification"]["ok"] is True
    assert list(real_scope.glob("local_*.json")), "Expected sidecar remapped into real <dev>/<org> scope!"
    assert list(real_scope.glob("local_*/audit.jsonl")), "Expected audit.jsonl remapped into real <dev>/<org> scope!"
    assert not (c3p_root / "local-agent-mode-sessions" / "ant-did-nexus-staged").exists()


def test_p0_3_antigravity_three_layer_agyhub_config_groups_pbtxt_and_rollback(tmp_path: Path) -> None:
    gemini_home = tmp_path / ".gemini"
    ag_root = gemini_home / "antigravity"
    cfg_dir = gemini_home / "config"
    ann_dir = ag_root / "annotations"
    ag_root.mkdir(parents=True)
    cfg_dir.mkdir(parents=True)
    ann_dir.mkdir(parents=True)
    ws = tmp_path / "my-workspace"
    ws.mkdir()

    # Seed REAL conversation_summaries.db
    with _open_db(ag_root / "conversation_summaries.db") as c:
        c.executescript(REAL_ANTIGRAVITY_SUMMARIES_DDL)

    # Seed existing agyhub_summaries_proto.pb with an existing entry + unknown top-level field 99
    old_entry = encode_field_str(1, "existing-conv-0") + encode_field_bytes(2, b"\x0a\x03old")
    agyhub_pb = ag_root / "agyhub_summaries_proto.pb"
    agyhub_pb.write_bytes(encode_field_bytes(1, old_entry) + encode_field_varint(99, 42))

    # Seed existing config.json with unrelated keys
    cfg_json = cfg_dir / "config.json"
    cfg_json.write_text(json.dumps({"theme": "obsidian", "conversationGroups": {"groups": {}}}, indent=2), encoding="utf-8")

    # Seed existing .pbtxt with two-space timestamp + starred + polluted UUID section tag
    conv_id = "11111111-2222-4333-8444-555555555555"
    ann_file = ann_dir / f"{conv_id}.pbtxt"
    ann_file.write_text(
        'title:"Old"  last_user_view_time:{seconds:1700000000  nanos:123000000}  starred:true  '
        'tags:"section:01a11a37-a2b7-7c22-aab1-fbb7c78b23c2"  tags:"keep-tag"',
        encoding="utf-8",
    )

    # Direct write_antigravity_native_conversation verifies pbtxt non-tearing, agyhub.pb, config.json, project dedup
    res = write_antigravity_native_conversation(
        ag_root,
        conv_id=conv_id,
        title="Clean AG Title",
        workspace=str(ws),
        turns=[{"role": "user", "text": "Hello AG", "timestamp": "2026-12-13T01:00:00Z"}],
        now_ms=1765600000123,
        group_id="grp-de-1",
        section_name="Destruction Era",
    )
    assert res["agyhub_updated"] is True
    assert res["config_group_updated"] is True

    # pbtxt: no torn nanos, starred preserved, polluted UUID tag stripped, readable section tag added
    ann_out = ann_file.read_text(encoding="utf-8")
    assert "starred:true" in ann_out
    assert 'tags:"keep-tag"' in ann_out
    assert "01a11a37-a2b7-7c22-aab1-fbb7c78b23c2" not in ann_out
    assert 'tags:"section:Destruction Era"' in ann_out
    assert "  nanos:" not in ann_out

    # agyhub_summaries_proto.pb: both existing-conv-0 & new conv_id present + unknown field 99 preserved
    proto_map = read_agyhub_summaries_proto(ag_root)
    assert "existing-conv-0" in proto_map and conv_id in proto_map
    top_fields = decode_pb_fields(agyhub_pb.read_bytes())
    assert any(f == 99 and k == "varint" and v == 42 for f, k, v in top_fields)

    # config.json::conversationGroups updated cleanly with valid UUID key + unrelated key preserved
    from nexus_memory.antigravity_native import _is_uuid_like

    gid_de = res["group_id"]
    assert _is_uuid_like(gid_de) and gid_de != "grp-de-1"
    cfg_after = json.loads(cfg_json.read_text(encoding="utf-8"))
    assert cfg_after["theme"] == "obsidian"
    assert "grp-de-1" not in cfg_after["conversationGroups"]["groups"]
    g_obj = cfg_after["conversationGroups"]["groups"][gid_de]
    assert g_obj["name"] == "Destruction Era"
    assert conv_id in g_obj["conversationIds"]
    assert g_obj["sortMode"] == "CONVERSATION_GROUP_SORT_MODE_LAST_UPDATED"

    # UUID-only section_name MUST NOT pollute config.json
    write_antigravity_native_conversation(
        ag_root,
        conv_id="22222222-2222-4333-8444-555555555555",
        title="UUID Guard",
        workspace=str(ws),
        turns=[{"role": "user", "text": "Hi", "timestamp": "2026-12-13T01:00:00Z"}],
        now_ms=1765600000999,
        group_id="aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
        section_name="aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee",
    )
    cfg_after2 = json.loads(cfg_json.read_text(encoding="utf-8"))
    assert "aaaaaaaa-bbbb-4ccc-8ddd-eeeeeeeeeeee" not in cfg_after2["conversationGroups"]["groups"]
    # Same workspace URI must NOT duplicate project JSONs
    assert len(list((cfg_dir / "projects").glob("*.json"))) == 1

    # Moving conv_id to a new group removes it from the old group & replaces old section tag
    res_moved = write_antigravity_native_conversation(
        ag_root,
        conv_id=conv_id,
        title="Clean AG Title",
        workspace=str(ws),
        turns=[{"role": "user", "text": "Hello AG", "timestamp": "2026-12-13T01:00:00Z"}],
        now_ms=1765600001234,
        group_id="grp-moved-2",
        section_name="Moved Section",
    )
    gid_moved = res_moved["group_id"]
    assert _is_uuid_like(gid_moved) and gid_moved != "grp-moved-2" and gid_moved != gid_de
    cfg_moved = json.loads(cfg_json.read_text(encoding="utf-8"))
    assert conv_id not in cfg_moved["conversationGroups"]["groups"][gid_de]["conversationIds"]
    assert conv_id in cfg_moved["conversationGroups"]["groups"][gid_moved]["conversationIds"]
    ann_moved = ann_file.read_text(encoding="utf-8")
    assert 'tags:"section:Moved Section"' in ann_moved and 'tags:"section:Destruction Era"' not in ann_moved

    # Reader resolves human-readable section_name into ConversationGraph.metadata
    parsed_graphs = parse_antigravity_brain_dir(ag_root)
    by_id = {g.source_id: g for g in parsed_graphs}
    assert by_id[conv_id].metadata["section_name"] == "Moved Section"

    # Pre-group_id legacy conversation_summaries.db schema must not crash
    legacy_root = tmp_path / "legacy-ag"
    legacy_root.mkdir()
    with _open_db(legacy_root / "conversation_summaries.db") as c:
        c.execute(
            """CREATE TABLE conversation_summaries (
                conversation_id text PRIMARY KEY, title text NOT NULL, preview text NOT NULL,
                step_count integer NOT NULL, last_modified_time datetime NOT NULL, workspace_uris text NOT NULL,
                status text NOT NULL, source text NOT NULL, project_id text NOT NULL, agent_name text NOT NULL,
                parent_conversation_id text NOT NULL, nesting_depth integer NOT NULL, battle_id text NOT NULL,
                winning_conversation_id text NOT NULL, not_fully_idle numeric NOT NULL, killed numeric NOT NULL,
                last_user_input_time datetime NOT NULL, last_user_input_step_index integer NOT NULL,
                app_data_dir text NOT NULL, raw_summary blob
            )"""
        )
    res_legacy = write_antigravity_native_conversation(
        legacy_root,
        conv_id="legacy-c1",
        title="Legacy",
        workspace=str(ws),
        turns=[{"role": "user", "text": "Hi", "timestamp": "2026-12-13T01:00:00Z"}],
        now_ms=1765600000123,
        group_id="grp-1",
    )
    assert res_legacy["summary_updated"] is True

    # Full transaction apply_bundle + rollback must back up and restore agyhub_summaries_proto.pb & config.json!
    bdir = tmp_path / "bundle-ag"
    write_bundle([_rich_graph(ws, section_id="grp-tx-1", section_name="Tx Section")], target="antigravity", cwd=ws, out=bdir)
    pre_pb = agyhub_pb.read_bytes()
    pre_cfg = cfg_json.read_text(encoding="utf-8")
    tx = apply_bundle(bdir, target_root=ag_root, apply=True)
    assert tx["post_write_verification"]["ok"] is True
    assert "Tx Section" in cfg_json.read_text(encoding="utf-8")
    rb = rollback_transaction(tx["journal_dir"])
    assert rb["ok"] is True
    assert agyhub_pb.read_bytes() == pre_pb
    assert cfg_json.read_text(encoding="utf-8") == pre_cfg


def test_p0_4_live_bridge_real_rust_canonical_ddl_not_null_and_empty_text_tools(tmp_path: Path) -> None:
    ws = tmp_path / "bridge-ws"
    ws.mkdir()
    db = tmp_path / "canonical.sqlite"
    with _open_db(db) as c:
        c.executescript(REAL_RUST_CANONICAL_DDL)

    g_readable = ConversationGraph(
        source_format="codex_rollout",
        source_id="bridge-sess-1",
        title="Bridge Test",
        workspace=str(ws),
        nodes=(
            MessageNode("u1", None, ("tc1",), "user", "Search symbols", "2026-12-13T01:00:00Z", "Search symbols", {}),
            MessageNode(
                "tc1",
                "u1",
                ("tr1",),
                "tool_call",
                "",  # EMPTY TEXT tool_call must NOT be dropped!
                "2026-12-13T01:00:01Z",
                {"call_id": "cid-empty-1", "tool_name": "grep", "arguments": {"pattern": "TODO"}},
                {},
                event_type="tool_use",
            ),
            MessageNode(
                "tr1",
                "tc1",
                (),
                "tool_result",
                "",  # EMPTY TEXT tool_result must NOT be dropped!
                "2026-12-13T01:00:02Z",
                {"call_id": "cid-empty-1", "tool_name": "grep", "output": "a.py:1:TODO", "exit_code": 0},
                {},
                event_type="tool_result",
            ),
        ),
        root_ids=("u1",),
        active_node_id="tr1",
        metadata={"project_id": "proj-1", "section_id": "sec-de", "section_name": "Destruction Era"},
        raw_source={},
    )
    g_uuid_only = ConversationGraph(
        source_format="antigravity_transcript",
        source_id="bridge-sess-2",
        title="UUID Section Guard",
        workspace=str(ws),
        nodes=(MessageNode("u1", None, (), "user", "Hello", "2026-12-13T01:00:00Z", "Hello", {}),),
        root_ids=("u1",),
        active_node_id="u1",
        metadata={"section_id": "01a11a37-a2b7-7c22-aab1-fbb7c78b23c2"},
        raw_source={},
    )

    res = import_graphs_to_canonical_sqlite(db, [g_readable, g_uuid_only], redact_secrets=False)
    assert res["sessions_imported"] == 2

    with _open_db(db) as c:
        sg_rows = c.execute("SELECT section_id, name, source_origin, updated_at_ms FROM section_groups").fetchall()
        assert len(sg_rows) == 1
        assert sg_rows[0][0] == "sec-de" and sg_rows[0][1] == "Destruction Era"
        assert sg_rows[0][2] == "codex_rollout" and sg_rows[0][3] > 0
        sm_rows = c.execute("SELECT section_id, session_id, added_at_ms FROM section_memberships").fetchall()
        assert any(r[0] == "sec-de" and r[1] == "bridge-sess-1" and r[2] > 0 for r in sm_rows)

    exported = export_canonical_sqlite_to_graphs(db, session_id="bridge-sess-1")[0]
    assert [n.role for n in exported.nodes] == ["user", "tool_call", "tool_result"]
    assert exported.nodes[1].content["call_id"] == "cid-empty-1"
    assert exported.metadata["section_name"] == "Destruction Era"


def test_p0_4_opencode_real_64_migration_ddl_session_part_parent_id_and_v2_tool_result(tmp_path: Path) -> None:
    ws = tmp_path / "oc-repo"
    ws.mkdir()
    oc_db = tmp_path / "opencode.db"
    with _open_db(oc_db) as c:
        c.executescript(REAL_OPENCODE_64M_DDL)

    graph = _rich_graph(ws, source_id="oc-child-1", parent_session_id="oc-parent-0")
    sessions, losses = build_opencode_sessions(graph, cwd=ws)
    assert len(sessions) == 1
    assert any(l["feature"] == "sidebar_section_group" for l in losses)

    payload = sessions[0]["payload"]
    assert payload["info"]["parentID"] == "oc-parent-0"
    metas = merge_opencode_sessions_batch(oc_db, [payload])
    sid = metas[0]["session_id"]

    with _open_db(oc_db) as c:
        # Confirm real schema has NO id column on session_part, and session_part rows were written!
        sp_cols = [r[1] for r in c.execute("PRAGMA table_info(session_part)")]
        assert "id" not in sp_cols
        parent_row = c.execute("SELECT parent_id FROM session_v2 WHERE id = ?", (sid,)).fetchone()
        assert parent_row == ("oc-parent-0",)
        part_rows = c.execute("SELECT type, call_id FROM session_part WHERE session_id = ? ORDER BY ordinal", (sid,)).fetchall()
        part_types = {r[0] for r in part_rows}
        assert {"text", "reasoning", "tool"} <= part_types
        assert any(r[1] == "call-exec-1" for r in part_rows)
        assert c.execute("SELECT COUNT(*) FROM project_directory").fetchone()[0] >= 1
        assert c.execute("SELECT COUNT(*) FROM worktree").fetchone()[0] >= 1

    # Round-trip parse_opencode_sqlite must recover BOTH tool_call AND tool_result AND thinking!
    parsed = parse_opencode_sqlite(oc_db, include_subagents=True)
    assert parsed
    roles = [n.role for n in parsed[0].nodes]
    assert "thinking" in roles and "tool_call" in roles and "tool_result" in roles


def test_p0_4_t3_live_hard_fence_active_run_guard_and_message_tool_separation(tmp_path: Path) -> None:
    live_t3_root = Path.home() / ".t3"
    live_t3_ud = live_t3_root / "userdata"
    with pytest.raises(PermissionError, match="V1 hard fence"):
        assert_not_live_t3_userdata_path(live_t3_ud / "statev2.sqlite")
    # Case-insensitive & dot-dot traversal & non-existent nested path bypasses must ALSO be blocked!
    with pytest.raises(PermissionError, match="V1 hard fence"):
        assert_not_live_t3_userdata_path(Path.home() / ".T3" / "UserData" / "new_sub" / "statev2.sqlite")
    with pytest.raises(PermissionError, match="V1 hard fence"):
        assert_not_live_t3_userdata_path(Path.home() / "sandbox" / ".." / ".t3" / "userdata" / "statev2.sqlite")
    with pytest.raises(PermissionError, match="V1 hard fence"):
        merge_t3code_threads_batch(live_t3_ud / "statev2.sqlite", [])
    with pytest.raises(PermissionError, match="V1 hard fence"):
        merge_t3code_thread_into_statev2(live_t3_ud / "statev2.sqlite", {})

    ws = tmp_path / "t3-ws"
    ws.mkdir()
    bdir = tmp_path / "bundle-t3"
    write_bundle([_rich_graph(ws)], target="t3code", cwd=ws, out=bdir)

    # Symlink pointing to live ~/.t3/userdata (even with non-existent tail) must also be blocked unconditionally
    sym_dir = tmp_path / "sneaky_t3_link"
    try:
        sym_dir.symlink_to(live_t3_root, target_is_directory=True)
    except OSError:
        sym_dir = None  # Windows runners without symlink privilege
    if sym_dir is not None:
        with pytest.raises(PermissionError, match="V1 hard fence"):
            assert_not_live_t3_userdata_path(sym_dir / "UserData" / "future" / "statev2.sqlite")
        with pytest.raises(PermissionError, match="V1 hard fence"):
            apply_bundle(bdir, target_root=sym_dir, apply=False)
    with pytest.raises(PermissionError, match="V1 hard fence"):
        apply_bundle(bdir, target_root=live_t3_root, apply=True)

    # Offline sandbox: strict message/tool separation, active-run refusal, thread_item_counts
    sandbox_t3 = tmp_path / "sandbox-t3"
    tx = apply_bundle(bdir, target_root=sandbox_t3, apply=True)
    assert tx["post_write_verification"]["ok"] is True
    db = sandbox_t3 / "userdata" / "statev2.sqlite"
    with _open_db(db) as c:
        msg_rows = c.execute("SELECT role, payload_json FROM orchestration_v2_projection_messages").fetchall()
        assert all(r[0] in {"user", "assistant"} for r in msg_rows)
        assert not any("git status -s" in str(r[1]) for r in msg_rows)
        item_types = {r[0] for r in c.execute("SELECT type FROM orchestration_v2_projection_turn_items")}
        assert {"user_message", "assistant_message", "reasoning", "command_execution", "dynamic_tool"} <= item_types
        tid = c.execute("SELECT thread_id FROM orchestration_v2_projection_threads LIMIT 1").fetchone()[0]
        cnt_row = c.execute(
            "SELECT item_count FROM orchestration_v2_projection_thread_item_counts WHERE thread_id = ?", (tid,)
        ).fetchone()
        assert cnt_row is not None and cnt_row[0] >= 5

        # Inject active run -> subsequent merge targeting same thread MUST raise RuntimeError
        c.execute(
            "INSERT INTO orchestration_v2_projection_runs (run_id, thread_id, ordinal, provider, status, requested_at, payload_json) "
            "VALUES ('run-live-1', ?, 1, 'codex', 'running', '2026-12-13T01:00:00Z', '{}')",
            (tid,),
        )
        c.commit()

    t3_sessions, _ = build_t3code_sessions(_rich_graph(ws), cwd=ws)
    t3_sessions[0]["payload"]["threadId"] = tid
    with pytest.raises(RuntimeError, match="active run"):
        merge_t3code_threads_batch(db, [t3_sessions[0]["payload"]], on_collision="skip")


def test_p1_honest_loss_items_matrix_cursor_workbuddy_pi_and_db_collision_preflight(tmp_path: Path) -> None:
    ws = tmp_path / "p1-ws"
    ws.mkdir()
    graph = _rich_graph(ws)

    # 1. All coalescing targets MUST emit explicit LossItems and align with matrix.py
    coalescing_targets = (
        "cursor", "dsh", "gemini-cli", "cline-roo", "goose", "aider",
        "continue", "zed", "workbuddy", "kiro", "amp", "trae", "warp-oz", "windsurf",
    )
    mdata = build_matrix_data()
    cap_by_id = {h["id"]: h for h in mdata["harnesses"]}
    for tgt in coalescing_targets:
        assert cap_by_id[tgt]["native_tool_events"] is False, f"{tgt} falsely claimed native_tool_events=True"
        plan = preview([graph], target=tgt, cwd=ws)
        feats = {l["feature"] for l in plan["losses"]}
        assert "tool_calls_and_results" in feats, f"{tgt} silently dropped tools without LossItem"
        assert "thinking_blocks" in feats, f"{tgt} silently dropped thinking without LossItem"
        if tgt != "workbuddy":
            assert "sidebar_section_group" in feats, f"{tgt} silently dropped section without LossItem"
        if tgt in {"warp-oz", "windsurf", "trae", "kiro", "amp"}:
            assert cap_by_id[tgt]["tier"] == "tier_c" and cap_by_id[tgt]["experimental_write"] is True
            assert "experimental_tier_c_write_format" in feats

    pair_tier_c = evaluate_pair("codex-cli", "windsurf")
    assert pair_tier_c["experimental_write"] is True and pair_tier_c["warnings"]
    from nexus_memory.transaction import _assert_tier_c_live_guard

    with pytest.raises(PermissionError, match="Tier-C target"):
        _assert_tier_c_live_guard("windsurf", Path.home() / ".codeium" / "windsurf", allow_experimental=False)
    _assert_tier_c_live_guard("windsurf", Path.home() / ".codeium" / "windsurf", allow_experimental=True)
    _assert_tier_c_live_guard("windsurf", tmp_path / "sandbox-ws", allow_experimental=False)

    # 2. Cursor ItemTable['composer.composerData'] (real BLOB column) index update + non-destructive rename + refuse pre-flight
    b_cur = tmp_path / "bundle-cursor"
    write_bundle([graph], target="cursor", cwd=ws, out=b_cur)
    cur_root = tmp_path / "cursor-root"
    vscdb = cur_root / "User" / "globalStorage" / "state.vscdb"
    vscdb.parent.mkdir(parents=True)
    with _open_db(vscdb) as c:
        c.execute("CREATE TABLE ItemTable (key TEXT UNIQUE ON CONFLICT REPLACE, value BLOB)")
        c.execute("INSERT INTO ItemTable (key, value) VALUES ('composer.composerData', ?)", (b'{"allComposers": []}',))
    tx1 = apply_bundle(b_cur, target_root=cur_root, apply=True)
    assert tx1["post_write_verification"]["ok"] is True
    with _open_db(vscdb) as c:
        item_row = c.execute("SELECT value FROM ItemTable WHERE key = 'composer.composerData'").fetchone()
        assert item_row is not None
        assert isinstance(item_row[0], bytes), f"Expected BLOB bytes in ItemTable, got {type(item_row[0])}"
        cdoc = json.loads(item_row[0].decode("utf-8"))
        assert len(cdoc["allComposers"]) == 1

    # Dry-run refuse pre-flight MUST detect collision in state.vscdb BEFORE writing!
    dry_cur = apply_bundle(b_cur, target_root=cur_root, apply=False, on_collision="refuse")
    assert dry_cur["collisions"], "Expected pre-flight collision detection on cursor state.vscdb"
    with pytest.raises(FileExistsError):
        apply_bundle(b_cur, target_root=cur_root, apply=True, on_collision="refuse")

    # Rename MUST keep original composer AND add a second renamed composer!
    tx2 = apply_bundle(b_cur, target_root=cur_root, apply=True, on_collision="rename")
    assert tx2["post_write_verification"]["ok"] is True
    with _open_db(vscdb) as c:
        ckeys = [r[0] for r in c.execute("SELECT key FROM cursorDiskKV WHERE key LIKE 'composerData:%'")]
        assert len(ckeys) == 2
        cdoc2 = json.loads(c.execute("SELECT value FROM ItemTable WHERE key = 'composer.composerData'").fetchone()[0])
        assert len(cdoc2["allComposers"]) == 2

    # 3. WorkBuddy ON CONFLICT DO UPDATE preserves existing native columns & rename keeps DB+JSONL in lockstep
    wb_root = tmp_path / "wb-root"
    wb_root.mkdir()
    wb_db = wb_root / "workbuddy.db"
    with _open_db(wb_db) as c:
        c.executescript(REAL_WORKBUDDY_42COL_DDL)
        c.execute(
            "INSERT INTO sessions(id, user_id, workspace_path, cwd, title, status, created_at, updated_at, model, group_id, group_title, space_id) "
            "VALUES ('wb-existing', 'uid-native', ?, ?, 'Native Title', 'completed', 1700000000000, 1700000000000, 'claude-opus-5-5', 'grp-orig', 'Orig Group', 'space-9')",
            (str(ws), str(ws)),
        )
    # Real ON CONFLICT(id) DO UPDATE execution via on_collision='overwrite' preserves native columns while updating timestamp!
    merge_workbuddy_sessions_batch(
        wb_db,
        [{"id": "wb-existing", "cwd": str(ws), "title": "Overwrite Attempt", "model": "auto", "updatedAt": 1700000555000}],
        on_collision="overwrite",
    )
    with _open_db(wb_db) as c:
        row = c.execute("SELECT title, model, group_id, space_id, created_at, updated_at, user_id FROM sessions WHERE id = 'wb-existing'").fetchone()
        assert row == ("Native Title", "claude-opus-5-5", "grp-orig", "space-9", 1700000000000, 1700000555000, "uid-native")

    b_wb = tmp_path / "bundle-wb"
    write_bundle([graph], target="workbuddy", cwd=ws, out=b_wb)
    tx_wb1 = apply_bundle(b_wb, target_root=wb_root, apply=True)
    assert tx_wb1["post_write_verification"]["ok"] is True
    # Pre-flight refuse catches DB collision BEFORE touching disk
    dry_wb = apply_bundle(b_wb, target_root=wb_root, apply=False, on_collision="refuse")
    assert dry_wb["collisions"]
    with pytest.raises(FileExistsError):
        apply_bundle(b_wb, target_root=wb_root, apply=True, on_collision="refuse")
    # Rename creates distinct DB row AND matching renamed JSONL so parse_workbuddy_home loads both with nodes!
    tx_wb2 = apply_bundle(b_wb, target_root=wb_root, apply=True, on_collision="rename")
    assert tx_wb2["post_write_verification"]["ok"] is True
    wb_parsed = parse_workbuddy_home(wb_root)
    migrated_nonempty = [g for g in wb_parsed if g.source_id != "wb-existing" and len(g.nodes) >= 2]
    assert len(migrated_nonempty) == 2

    # 4. Pi valid roles + round-trip + no double agent/agent/ path
    pi_sessions, _ = build_pi_session(graph, cwd=ws)
    pi_file = tmp_path / "pi_test.jsonl"
    pi_file.write_bytes(encode_jsonl(pi_sessions[0]["records"]))
    pi_roles = [r["message"]["role"] for r in pi_sessions[0]["records"] if r.get("type") == "message"]
    assert set(pi_roles) <= {"user", "assistant", "toolResult"}
    pi_roundtrip = parse_pi_session(pi_file)
    rt_roles = [n.role for n in pi_roundtrip.nodes]
    assert "thinking" in rt_roles and "tool_call" in rt_roles and "tool_result" in rt_roles

    b_pi = tmp_path / "bundle-pi"
    write_bundle([graph], target="pi", cwd=ws, out=b_pi)
    pi_agent_root = tmp_path / ".pi" / "agent"
    pi_agent_root.mkdir(parents=True)
    tx_pi = apply_bundle(b_pi, target_root=pi_agent_root, apply=True)
    assert tx_pi["post_write_verification"]["ok"] is True
    assert not (pi_agent_root / "agent").exists(), "Double agent/agent/ path bug regressed!"


# ─────────────────────────────────────────────────────────────────────────────
# PR #26 Round 1 Chief Auditor Regression Suite (4 P0 + 7 P1 + 4 P2)
# ─────────────────────────────────────────────────────────────────────────────


def test_pr26_r1_p0_v1_v7_and_claude3p_fences(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """Verify P0-1 (unconditional V1 fence across ALL lanes), P0-2 (V7 Tier-C bypass hardening), P0-3 (3P plugin-cache/skills-plugin exclusion), and P1-6 (matrix.py t3code)."""
    from nexus_memory.antigravity_native import write_antigravity_native_conversation
    from nexus_memory.claude_desktop_3p import discover_claude_desktop_scope_dirs
    from nexus_memory.harnesses_extended import merge_kiro_sessions_batch
    from nexus_memory.matrix import HARNESS_BY_ID
    from nexus_memory.security import assert_not_live_t3_userdata_path, assert_tier_c_live_guard, get_real_user_home_dirs

    ws = tmp_path / "ws-r1"
    ws.mkdir()
    graph = _rich_graph(ws, source_id="r1-fence-test")

    real_homes = get_real_user_home_dirs()
    assert real_homes, "Expected at least one real user home"
    real_home = real_homes[-1]  # OS passwd home on POSIX / user home on Windows
    live_ag_acp = real_home / ".t3" / "userdata" / "providers" / "antigravity" / "abc123" / "antigravity-acp"

    # P0-1: antigravity bundle targeting live ~/.t3/userdata/providers/antigravity/... MUST be refused in BOTH dry-run & apply
    b_ag = tmp_path / "bundle-ag-v1"
    write_bundle([graph], target="antigravity", cwd=ws, out=b_ag)
    with pytest.raises(PermissionError, match="V1 hard fence"):
        apply_bundle(b_ag, target_root=live_ag_acp, apply=False)
    with pytest.raises(PermissionError, match="V1 hard fence"):
        apply_bundle(b_ag, target_root=live_ag_acp, apply=True)

    # P0-1: --claude-dir, --tx-dir, write_bundle(out=...), and write_antigravity_native_conversation inside live ~/.t3/userdata/ MUST ALL be refused
    b_cc = tmp_path / "bundle-cc-v1"
    write_bundle([graph], target="claude-code", cwd=ws, out=b_cc)
    with pytest.raises(PermissionError, match="V1 hard fence"):
        apply_bundle(b_cc, target_root=tmp_path / "cc-ok", claude_dir=live_ag_acp, apply=False)
    with pytest.raises(PermissionError, match="V1 hard fence"):
        apply_bundle(b_cc, target_root=tmp_path / "cc-ok", tx_dir=live_ag_acp / "tx", apply=False)
    with pytest.raises(PermissionError, match="V1 hard fence"):
        write_bundle([graph], target="claude-code", cwd=ws, out=live_ag_acp / "bundle")
    with pytest.raises(PermissionError, match="V1 hard fence"):
        write_antigravity_native_conversation(
            live_ag_acp, conv_id="c-v1", title="Blocked", workspace=str(ws), turns=[], now_ms=1700000000000
        )

    # P0-1 + P0-2: Even when HOME="" (Path.home() may raise RuntimeError) or HOME="/tmp/fake", OS passwd home is STILL protected!
    if os.name != "nt":
        monkeypatch.setenv("HOME", "")
        with pytest.raises(PermissionError, match="V1 hard fence"):
            assert_not_live_t3_userdata_path(live_ag_acp)
        with pytest.raises(PermissionError, match="Tier-C"):
            assert_tier_c_live_guard("windsurf", real_home / ".codeium" / "windsurf", allow_experimental=False)
        monkeypatch.setenv("HOME", str(tmp_path / "fake-home"))
        with pytest.raises(PermissionError, match="Tier-C"):
            assert_tier_c_live_guard("windsurf", real_home / ".codeium" / "windsurf", allow_experimental=False)

    # P0-2: ~/pytest-project/.warp and ~/nexus-sandbox-work/.warp MUST NOT be falsely exempted!
    with pytest.raises(PermissionError, match="Tier-C"):
        assert_tier_c_live_guard("warp-oz", real_home / "pytest-project" / ".warp", allow_experimental=False)
    with pytest.raises(PermissionError, match="Tier-C"):
        assert_tier_c_live_guard("warp-oz", real_home / "nexus-sandbox-work" / ".warp", allow_experimental=False)

    # P0-2: dry-run apply_bundle(apply=False) & merge_kiro_sessions_batch enforce Tier-C live-home guard
    b_ws = tmp_path / "bundle-ws-v7"
    write_bundle([graph], target="windsurf", cwd=ws, out=b_ws)
    with pytest.raises(PermissionError, match="Tier-C"):
        apply_bundle(b_ws, target_root=real_home / ".codeium" / "windsurf", apply=False, allow_experimental=False)
    with pytest.raises(PermissionError, match="Tier-C"):
        merge_kiro_sessions_batch(real_home / ".kiro" / "data.sqlite3", [], allow_experimental=False)

    # P0-3: Claude Desktop 3P scope discovery MUST exclude plugin-cache/* and skills-plugin/*
    c3p_root = tmp_path / "Claude-3p"
    lam = c3p_root / "local-agent-mode-sessions"
    (lam / "plugin-cache" / "3420b44c").mkdir(parents=True)
    (lam / "skills-plugin" / "383695e3-e1c9-46a9-abb4-aa4c4c944314").mkdir(parents=True)
    (lam / "skills-plugin" / "00000000-0000-4000-8000-000000000001").mkdir(parents=True)
    real_scope = lam / "03977648-0f7b-45e1-a178-41ac0088a722" / "383695e3-e1c9-46a9-abb4-aa4c4c944314"
    real_scope.mkdir(parents=True)
    discovered = discover_claude_desktop_scope_dirs(c3p_root, subdir="local-agent-mode-sessions")
    assert discovered == [real_scope], f"Unexpected scope dirs: {discovered}"

    # P1-6: matrix.py t3code descriptor is consistent with V1 live read-only policy
    t3_desc = HARNESS_BY_ID["t3code"]
    assert t3_desc.tier == "read_only"
    assert t3_desc.write_supported is False
    assert t3_desc.native_sections is False
    assert "read-only" in t3_desc.notes.lower()


def test_pr26_r1_p0_claude_list_blocks_four_targets_and_opencode(tmp_path: Path) -> None:
    """Verify P0-4 (Claude list-content blocks across Antigravity, T3 Code, live_bridge, Pi), P1-4 (FTS/lineage/project isolation), P1-5, P2-2, and P2-4."""
    from nexus_memory.claude_code import build_native_sessions, parse_claude_code_session
    from nexus_memory.claude_desktop_3p import build_desktop_3p_code_sessions
    from nexus_memory.ecosystem import (
        build_antigravity_sessions,
        build_opencode_sessions,
        build_pi_session,
        parse_antigravity_transcript,
        parse_pi_session,
    )
    from nexus_memory.harnesses_extended import build_t3code_sessions, merge_t3code_threads_batch
    from nexus_memory.live_bridge import export_canonical_sqlite_to_graphs, import_graphs_to_canonical_sqlite

    ws = tmp_path / "ws-claude-rich"
    ws.mkdir()

    # Build a real 6-event Claude Code JSONL containing:
    # 1. user text
    # 2. assistant [thinking, tool_use] (no text!)
    # 3. user [tool_result] (pure tool result)
    # 4. assistant [tool_use] (tool_use-only turn!)
    # 5. user [tool_result, text] (mixed tool_result + user text, with >4000 char tool output!)
    # 6. assistant [text]
    long_output = "OUT_" + ("x" * 4500)
    cc_file = tmp_path / "claude-rich-src.jsonl"
    cc_records = [
        {
            "type": "user",
            "uuid": "u1",
            "parentUuid": None,
            "sessionId": "cc-rich-001",
            "cwd": str(ws),
            "timestamp": "2026-12-13T10:00:00Z",
            "message": {"role": "user", "content": "Inspect repo status"},
        },
        {
            "type": "assistant",
            "uuid": "a1",
            "parentUuid": "u1",
            "sessionId": "cc-rich-001",
            "cwd": str(ws),
            "timestamp": "2026-12-13T10:00:01Z",
            "message": {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "PRIVATE_CHAIN_OF_THOUGHT_SECRET"},
                    {"type": "tool_use", "id": "toolu_01", "name": "Bash", "input": {"command": "git status"}},
                ],
                "stop_reason": "tool_use",
            },
        },
        {
            "type": "user",
            "uuid": "u2",
            "parentUuid": "a1",
            "sessionId": "cc-rich-001",
            "cwd": str(ws),
            "timestamp": "2026-12-13T10:00:02Z",
            "message": {
                "role": "user",
                "content": [{"type": "tool_result", "tool_use_id": "toolu_01", "content": "On branch main"}],
            },
        },
        {
            "type": "assistant",
            "uuid": "a2",
            "parentUuid": "u2",
            "sessionId": "cc-rich-001",
            "cwd": str(ws),
            "timestamp": "2026-12-13T10:00:03Z",
            "message": {
                "role": "assistant",
                "content": [{"type": "tool_use", "id": "toolu_02", "name": "Read", "input": {"path": "README.md"}}],
                "stop_reason": "tool_use",
            },
        },
        {
            "type": "user",
            "uuid": "u3",
            "parentUuid": "a2",
            "sessionId": "cc-rich-001",
            "cwd": str(ws),
            "timestamp": "2026-12-13T10:00:04Z",
            "message": {
                "role": "user",
                "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_02", "content": long_output},
                    {"type": "text", "text": "Now summarize it"},
                ],
            },
        },
        {
            "type": "assistant",
            "uuid": "a3",
            "parentUuid": "u3",
            "sessionId": "cc-rich-001",
            "cwd": str(ws),
            "timestamp": "2026-12-13T10:00:05Z",
            "message": {"role": "assistant", "content": [{"type": "text", "text": "All checks look clean."}]},
        },
    ]
    cc_file.write_bytes(encode_jsonl(cc_records))
    g_cc = parse_claude_code_session(cc_file)
    g_cc = ConversationGraph(
        source_format=g_cc.source_format,
        source_id=g_cc.source_id,
        title="Rich Claude List Blocks",
        workspace=str(ws),
        nodes=g_cc.nodes,
        root_ids=g_cc.root_ids,
        active_node_id=g_cc.active_node_id,
        metadata={
            **g_cc.metadata,
            "section_name": "SecNameOnly",
            "parent_session_id": "parent-sess-99",
            "root_session_id": "root-sess-01",
            "relation_kind": "subagent",
        },
        raw_source=g_cc.raw_source,
    )

    # 1. Antigravity: NO private thinking leaked to PLANNER_RESPONSE, NO tool_result as <USER_REQUEST>, tool_use-only kept, honest LossItem emitted!
    ag_sessions, ag_losses = build_antigravity_sessions(g_cc, cwd=ws)
    ag_recs = ag_sessions[0]["records"]
    planner_texts = [r["content"] for r in ag_recs if r.get("type") == "PLANNER_RESPONSE"]
    user_texts = [r["content"] for r in ag_recs if r.get("type") == "USER_INPUT"]
    tool_calls = [r for r in ag_recs if r.get("type") == "TOOL_CALL"]
    tool_results = [r for r in ag_recs if r.get("type") == "TOOL_RESULT"]
    thinkings = [r for r in ag_recs if r.get("type") == "THINKING"]
    assert not any("PRIVATE_CHAIN_OF_THOUGHT_SECRET" in t for t in planner_texts)
    assert any("PRIVATE_CHAIN_OF_THOUGHT_SECRET" in r["content"] for r in thinkings)
    assert not any("On branch main" in t for t in user_texts), "tool_result leaked as fake <USER_REQUEST>!"
    assert {r["call_id"] for r in tool_calls} == {"toolu_01", "toolu_02"}
    assert {r["call_id"] for r in tool_results} == {"toolu_01", "toolu_02"}
    assert any(l.get("feature") == "tool_calls_and_results" for l in ag_losses)
    ag_tfile = tmp_path / "ag-rt" / "brain" / "c1" / ".system_generated" / "logs" / "transcript.jsonl"
    ag_tfile.parent.mkdir(parents=True)
    ag_tfile.write_bytes(encode_jsonl(ag_recs))
    ag_rt = parse_antigravity_transcript(ag_tfile.parents[2])
    assert any(n.role == "tool_call" for n in ag_rt.nodes)
    assert any(n.role == "tool_result" for n in ag_rt.nodes)
    assert not any(n.role == "user" and "On branch main" in n.text for n in ag_rt.nodes)

    # 2. T3 Code: preserves real callId/toolName/input/arguments/output, includes pullRequests:[], refuses 'pending' run
    t3_sessions, _ = build_t3code_sessions(g_cc, cwd=ws)
    t3_db = tmp_path / "t3-r1" / "userdata" / "statev2.sqlite"
    merge_t3code_threads_batch(t3_db, [t3_sessions[0]["payload"]])
    with _open_db(t3_db) as c:
        tp = json.loads(c.execute("SELECT payload_json FROM orchestration_v2_projection_threads").fetchone()[0])
        assert tp["pullRequests"] == []
        items = [json.loads(r[0]) for r in c.execute("SELECT payload_json FROM orchestration_v2_projection_turn_items ORDER BY ordinal")]
        cmd_items = [it for it in items if it["type"] in {"command_execution", "dynamic_tool"} and it.get("callId") in {"toolu_01", "toolu_02"}]
        assert len(cmd_items) >= 4
        assert any(it.get("toolName") == "Bash" and it.get("input", {}).get("command") == "git status" for it in cmd_items)
        assert any(it.get("toolName") == "Read" and it.get("callId") == "toolu_02" for it in cmd_items)
        # Active-run guard MUST also block 'pending' status!
        tid = tp["id"]
        c.execute(
            "INSERT INTO orchestration_v2_projection_runs(run_id, thread_id, ordinal, provider, status, requested_at, payload_json) "
            "VALUES ('run-pend', ?, 1, 'claudeAgent', 'pending', '2026-12-13T10:00:10Z', '{}')",
            (tid,),
        )
    with pytest.raises(RuntimeError, match="active run"):
        merge_t3code_threads_batch(t3_db, [t3_sessions[0]["payload"]], on_collision="skip")

    # 3. LiveBridge: preserves Claude list tool_use, populates session_events_fts (MATCH), lineage, section_name-only, and isolates /a/app vs /b/app
    canon_db = tmp_path / "canonical.sqlite"
    with _open_db(canon_db) as c:
        c.executescript(REAL_RUST_CANONICAL_DDL)
        c.execute(
            "CREATE VIRTUAL TABLE IF NOT EXISTS session_events_fts "
            "USING fts5(session_id UNINDEXED, event_id UNINDEXED, role UNINDEXED, content_text)"
        )
    ws_a = tmp_path / "a" / "app"
    ws_b = tmp_path / "b" / "app"
    ws_a.mkdir(parents=True)
    ws_b.mkdir(parents=True)
    g_a = _rich_graph(ws_a, source_id="same-base-a")
    g_b = _rich_graph(ws_b, source_id="same-base-b")
    import_graphs_to_canonical_sqlite(canon_db, [g_cc, g_a, g_b])
    with _open_db(canon_db) as c:
        ev_rows = c.execute("SELECT event_json FROM session_events WHERE session_id = 'cc-rich-001'").fetchall()
        payloads_txt = json.dumps([r[0] for r in ev_rows])
        assert "toolu_01" in payloads_txt and "toolu_02" in payloads_txt, "Empty-text Claude tool_use dropped in live_bridge!"
        fts_hits = c.execute("SELECT session_id FROM session_events_fts WHERE session_events_fts MATCH 'Inspect'").fetchall()
        assert any(r[0] == "cc-rich-001" for r in fts_hits), "session_events_fts not populated!"
        srow = c.execute("SELECT parent_session_id, root_session_id, relation_kind FROM sessions WHERE session_id = 'cc-rich-001'").fetchone()
        assert srow == ("parent-sess-99", "root-sess-01", "subagent")
        sec_rows = c.execute("SELECT name FROM section_groups").fetchall()
        assert any(r[0] == "SecNameOnly" for r in sec_rows)
        proj_roots = {r[0] for r in c.execute("SELECT canonical_root_path FROM projects").fetchall()}
        assert str(ws_a.resolve()) in proj_roots and str(ws_b.resolve()) in proj_roots
    exported = export_canonical_sqlite_to_graphs(canon_db)
    exp_cc = next(g for g in exported if g.source_id == "cc-rich-001")
    assert exp_cc.metadata.get("parent_session_id") == "parent-sess-99"
    assert exp_cc.metadata.get("root_session_id") == "root-sess-01"

    # 4. Pi: preserves exact id/name/arguments and matching toolCallId across round-trip!
    pi_sessions, _ = build_pi_session(g_cc, cwd=ws)
    pi_recs = pi_sessions[0]["records"]
    pi_calls = [
        blk
        for r in pi_recs
        if r.get("type") == "message" and r["message"]["role"] == "assistant"
        for blk in (r["message"].get("content") or [])
        if isinstance(blk, dict) and blk.get("type") == "toolCall"
    ]
    pi_results = [r["message"] for r in pi_recs if r.get("type") == "message" and r["message"]["role"] == "toolResult"]
    assert {c["id"] for c in pi_calls} == {"toolu_01", "toolu_02"}
    assert {c["name"] for c in pi_calls} == {"Bash", "Read"}
    assert {r["toolCallId"] for r in pi_results} == {"toolu_01", "toolu_02"}
    pi_file = tmp_path / "pi-r1.jsonl"
    pi_file.write_bytes(encode_jsonl(pi_recs))
    pi_rt = parse_pi_session(pi_file)
    assert any(
        n.role == "tool_call" and isinstance(n.content, dict) and n.content.get("call_id") == "toolu_01" and n.content.get("name") == "Bash"
        for n in pi_rt.nodes
    )
    assert any(
        n.role == "tool_result" and isinstance(n.content, dict) and n.content.get("call_id") == "toolu_01"
        for n in pi_rt.nodes
    )

    # 5. OpenCode (P2-4): mixed user(tool_result + text) keeps BOTH tool output AND user text, and emits tool_output_truncation LossItem!
    oc_sessions, oc_losses = build_opencode_sessions(g_cc, cwd=ws)
    oc_msgs = oc_sessions[0]["payload"]["messages"]
    assert any(
        p.get("type") == "tool" and p.get("callID") == "toolu_02" and "OUT_" in str((p.get("state") or {}).get("output") or "")
        for m in oc_msgs
        for p in (m.get("content") if isinstance(m.get("content"), list) else [])
    )
    assert any(
        m.get("type") == "user" and "Now summarize it" in str(m.get("text") or "")
        for m in oc_msgs
    )
    assert any(l.get("feature") == "tool_output_truncation" for l in oc_losses)

    # 6. P1-5 (Claude _node_blocks explicit None/"" fallback) + P2-2 (Claude & 3P-Code sidebar_section_group LossItem)
    none_nodes = (
        MessageNode("n1", None, ("n2",), "user", "hi", "2026-12-13T10:00:00Z", "hi", {}),
        MessageNode(
            "n2",
            "n1",
            ("n3",),
            "tool_call",
            "",
            "2026-12-13T10:00:01Z",
            {"id": "", "call_id": "call_fb_1", "name": "Bash", "input": None, "arguments": {"command": "echo hi"}},
            {},
            event_type="tool_use",
        ),
        MessageNode(
            "n3",
            "n2",
            ("n4",),
            "tool_result",
            "",
            "2026-12-13T10:00:02Z",
            {"tool_use_id": "", "call_id": "call_fb_1", "content": None, "output": "hi"},
            {},
            event_type="tool_result",
            parent_tool_use_id="call_fb_1",
        ),
        MessageNode("n4", "n3", (), "assistant", "done", "2026-12-13T10:00:03Z", "done", {}),
    )
    g_none = ConversationGraph(
        source_format="seed",
        source_id="none-fb",
        title="None Fallback",
        workspace=str(ws),
        nodes=none_nodes,
        root_ids=("n1",),
        active_node_id="n4",
        metadata={"section_name": "LostSection"},
        raw_source={},
    )
    cc_out, cc_losses = build_native_sessions(g_none, cwd=ws)
    cc_blocks = [
        blk
        for rec in cc_out[0]["records"]
        if isinstance(rec.get("message", {}).get("content"), list)
        for blk in rec["message"]["content"]
    ]
    assert any(b.get("type") == "tool_use" and b.get("id") == "call_fb_1" and b.get("input") == {"command": "echo hi"} for b in cc_blocks)
    assert any(b.get("type") == "tool_result" and b.get("tool_use_id") == "call_fb_1" and b.get("content") == "hi" for b in cc_blocks)
    assert any(l.get("feature") == "sidebar_section_group" for l in cc_losses)
    _, c3p_losses = build_desktop_3p_code_sessions(g_none, cwd=ws)
    assert any(l.get("feature") == "sidebar_section_group" for l in c3p_losses)


def test_pr26_r1_p1_codex_antigravity_tx_atomic_and_renames(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """Verify P1-1 (Codex 7-acct isolation, webSearch, section_name-only, task_started flush), P1-2 (AG app_storage backup, ghost group_id, <cid>.db refuse/rename), P1-3 (atomic rollback & pre-validate), P1-7 (Pi skills, OpenCode & 3P-Code rename), and P2-3 (URI encoding & corrupt DB error)."""
    from nexus_memory.antigravity_native import (
        resolve_or_register_antigravity_project,
        upsert_antigravity_conversation_group,
        write_antigravity_native_conversation,
    )
    from nexus_memory.codex import build_codex_rollouts, merge_codex_state5_and_history_batch
    from nexus_memory.model import ResourceBundle, SkillRecord
    from nexus_memory.security import sqlite_readonly_uri
    from nexus_memory.transaction import _detect_db_merge_collisions

    ws = tmp_path / "ws-p1"
    ws.mkdir()

    # ── P1-1: Codex 7-account isolation, hostSectionIds.local preservation, section_name-only, webSearch, pre-task_started flush ──
    codex_home = tmp_path / "codex-7acct"
    codex_home.mkdir()
    with _open_db(codex_home / "state_5.sqlite") as c:
        c.executescript(REAL_CODEX_STATE5_DDL)
        c.execute("INSERT INTO thread_sections(id, name, appearance) VALUES ('native-sec-1', 'Release Alpha', NULL)")
    with _open_db(codex_home / "thread_history_1.sqlite") as c:
        c.executescript(REAL_CODEX_HISTORY1_DDL)
    with _open_db(codex_home / ".codex-global-state.sqlite") as c:
        c.executescript(REAL_CODEX_GLOBAL_STATE_DDL)
        # Seed 7 accounts in sidebar-custom-sections-v3; account 'acct-2' owns existing native section!
        acct_map = {}
        for i in range(1, 8):
            aid = f"acct-{i}"
            acct_map[aid] = (
                {
                    "sections": [
                        {
                            "id": "custom-ui-id",
                            "name": "Release Alpha",
                            "itemKeys": [],
                            "hostSectionIds": {"local": "native-sec-1"},
                        }
                    ],
                    "sectionOrder": ["custom:custom-ui-id"],
                    "threadHostIds": {},
                }
                if i == 2
                else {"sections": [], "sectionOrder": [], "threadHostIds": {}}
            )
        c.execute(
            "INSERT INTO settings(scope, key, value) VALUES ('electron-owner-atoms:owner-test', 'sidebar-custom-sections-v3', ?)",
            (json.dumps(acct_map),),
        )

    # Graph with section_name-only (different case!) + creator_account_id='acct-2' + web_search_call + pre-task_started turn
    g_sec = _rich_graph(ws, source_id="cx-7acct", section_id=None, section_name="release alpha")
    g_sec = ConversationGraph(
        source_format=g_sec.source_format,
        source_id=g_sec.source_id,
        title=g_sec.title,
        workspace=g_sec.workspace,
        nodes=g_sec.nodes,
        root_ids=g_sec.root_ids,
        active_node_id=g_sec.active_node_id,
        metadata={**g_sec.metadata, "creator_account_id": "acct-2"},
        raw_source=g_sec.raw_source,
    )
    cx_rollouts, cx_losses = build_codex_rollouts(g_sec, cwd=ws)
    assert not any(l.get("feature") == "sidebar_section_group" for l in cx_losses), "False Codex section LossItem!"
    rpath = codex_home / "sessions" / "2026" / "12" / "13" / "rollout-2026-12-13T10-00-00-019d0000-0000-7000-8000-000000000777.jsonl"
    rpath.parent.mkdir(parents=True)
    # Inject a pre-task_started user_message AND a web_search_call record to test P1-1(c) & P2-4!
    extra_records = list(cx_rollouts[0]["records"])
    extra_records.insert(
        1,
        {
            "timestamp": "2026-12-13T09:59:59Z",
            "type": "event_msg",
            "payload": {
                "type": "item_completed",
                "item": {"type": "UserMessage", "id": "pre-u1", "content": [{"type": "text", "text": "Pre-task-started message"}]},
            },
        },
    )
    extra_records.insert(
        2,
        {
            "timestamp": "2026-12-13T10:00:00Z",
            "type": "event_msg",
            "payload": {"type": "task_started", "turn_id": "turn-explicit-1"},
        },
    )
    extra_records.append(
        {
            "timestamp": "2026-12-13T10:00:05Z",
            "type": "response_item",
            "payload": {"type": "web_search_call", "id": "ws-1", "query": "codex webSearch schema", "action": {"type": "search", "query": "codex webSearch schema"}},
        }
    )
    rpath.write_bytes(encode_jsonl(extra_records))
    merge_codex_state5_and_history_batch(codex_home, [rpath])

    with _open_db(codex_home / "state_5.sqlite") as c:
        trow = c.execute("SELECT id, thread_section_id FROM threads").fetchone()
        assert trow[1] == "native-sec-1", f"Expected case-insensitive reuse of native-sec-1, got {trow}"
    with _open_db(codex_home / ".codex-global-state.sqlite") as c:
        all_accts = json.loads(
            c.execute(
                "SELECT value FROM settings WHERE scope = 'electron-owner-atoms:owner-test' AND key = 'sidebar-custom-sections-v3'"
            ).fetchone()[0]
        )
        for i in range(1, 8):
            val = all_accts[f"acct-{i}"]
            if i == 2:
                sec = next(s for s in val["sections"] if s["id"] == "custom-ui-id")
                assert sec["hostSectionIds"]["local"] == "native-sec-1"
                assert any(trow[0] in k for k in sec["itemKeys"])
            else:
                assert val["sections"] == [] and val["sectionOrder"] == [], f"Polluted non-target account acct-{i}!"
    with _open_db(codex_home / "thread_history_1.sqlite") as c:
        raw_items = [json.loads(r[0]) for r in c.execute("SELECT item_json FROM thread_items")]
        assert any(it.get("type") == "webSearch" and it.get("query") == "codex webSearch schema" for it in raw_items)
        assert not any(it.get("type") == "dynamicToolCall" and it.get("id") == "ws-1" for it in raw_items)
        assert any(
            it.get("type") == "userMessage"
            and any("Pre-task-started message" in str(ct.get("text") or "") for ct in (it.get("content") or []))
            for it in raw_items
        ), "Pre-task_started turn was overwritten!"

    # ── P1-2: Antigravity app_storage.json backup/rollback, ghost group_id rejection, <cid>.db refuse/rename, project dedup ──
    fake_ag_home = tmp_path / "ag-fake-home"
    ag_root = fake_ag_home / ".gemini" / "antigravity"
    ag_cfg = fake_ag_home / ".gemini" / "config"
    ag_cfg.mkdir(parents=True)
    if sys.platform == "darwin":
        app_storage = fake_ag_home / "Library" / "Application Support" / "Antigravity" / "app_storage.json"
    elif sys.platform == "win32":
        app_storage = fake_ag_home / "AppData" / "Roaming" / "Antigravity" / "app_storage.json"
    else:
        app_storage = fake_ag_home / ".config" / "Antigravity" / "app_storage.json"
    app_storage.parent.mkdir(parents=True)
    orig_app_storage_bytes = json.dumps({"projectsOrder": "[\"existing-proj\"]"}).encode("utf-8")
    app_storage.write_bytes(orig_app_storage_bytes)

    # Ghost group_id with empty/UUID section_name MUST return ("", False) and NOT leak into .pbtxt!
    gid_empty, changed_empty = upsert_antigravity_conversation_group(ag_root, "conv-ghost", group_id="ghost-999", section_name="")
    assert (gid_empty, changed_empty) == ("", False)
    write_antigravity_native_conversation(
        ag_root, conv_id="conv-ghost", title="Ghost Test", workspace=str(ws), turns=[("user", "hi", "2026-12-13T10:00:00Z")], now_ms=1700000000000, group_id="ghost-999", section_name=""
    )
    assert "conversation_group_id" not in (ag_root / "annotations" / "conv-ghost.pbtxt").read_text(encoding="utf-8")

    # Apply Antigravity bundle -> mutates platform app_storage.json -> rollback restores app_storage.json byte-for-byte!
    ws_ag2 = tmp_path / "ws-ag-p12-unique"
    ws_ag2.mkdir()
    before_tx_ag_bytes = app_storage.read_bytes()
    b_ag = tmp_path / "bundle-ag-p12"
    write_bundle([_rich_graph(ws_ag2, source_id="ag-p12", section_name="AgSec")], target="antigravity", cwd=ws_ag2, out=b_ag)
    tx_ag = apply_bundle(b_ag, target_root=ag_root, apply=True)
    assert tx_ag["antigravity_app_storage_backup"] is not None
    assert app_storage.read_bytes() != before_tx_ag_bytes
    # Colliding conversations/<cid>.db MUST be caught by refuse AND cleanly remapped by rename!
    dry_ag_ref = apply_bundle(b_ag, target_root=ag_root, apply=False, on_collision="refuse")
    assert dry_ag_ref["collisions"], "Expected Antigravity <cid>.db collision detection!"
    with pytest.raises(FileExistsError):
        apply_bundle(b_ag, target_root=ag_root, apply=True, on_collision="refuse")
    tx_ag_ren = apply_bundle(b_ag, target_root=ag_root, apply=True, on_collision="rename")
    assert tx_ag_ren["post_write_verification"]["ok"] is True
    assert len(list((ag_root / "conversations").glob("*.db"))) >= 3  # conv-ghost + orig + renamed
    rb_ren = rollback_transaction(tx_ag_ren["journal_dir"], cleanup_backup=True)
    assert rb_ren["ok"] is True
    rb_ag = rollback_transaction(tx_ag["journal_dir"], cleanup_backup=True)
    assert rb_ag["ok"] is True
    assert app_storage.read_bytes() == before_tx_ag_bytes

    # Project dedup prefers project with most conversations
    pdir = ag_cfg / "projects"
    pdir.mkdir(parents=True, exist_ok=True)
    from nexus_memory.antigravity_native import encode_antigravity_file_uri

    ws_dedup = tmp_path / "ws-dedup"
    ws_dedup.mkdir()
    uri_d = encode_antigravity_file_uri(str(ws_dedup.resolve()))
    (pdir / "00000000-0000-4000-8000-00000000000a.json").write_text(
        json.dumps(
            {
                "id": "00000000-0000-4000-8000-00000000000a",
                "projectResources": {"resources": [{"folderUri": uri_d}]},
                "projectConversations": {"conversations": []},
            }
        ),
        encoding="utf-8",
    )
    (pdir / "ffffffff-0000-4000-8000-00000000000b.json").write_text(
        json.dumps(
            {
                "id": "ffffffff-0000-4000-8000-00000000000b",
                "projectResources": {"resources": [{"folderUri": uri_d}]},
                "projectConversations": {"conversations": [{"conversationId": "c1"}, {"conversationId": "c2"}]},
            }
        ),
        encoding="utf-8",
    )
    chosen_pid, _ = resolve_or_register_antigravity_project(fake_ag_home / ".gemini", str(ws_dedup), "c-new", 1700000000000)
    assert chosen_pid == "ffffffff-0000-4000-8000-00000000000b"

    # ── P1-3: apply_bundle mid-flight failure auto-rolls back & writes transaction.json; rollback pre-validates secondary archives ──
    b_atom = tmp_path / "bundle-atomic"
    write_bundle([_rich_graph(ws, source_id="atom-1")], target="t3code", cwd=ws, out=b_atom)
    t3_atom = tmp_path / "t3-atom"
    tx_dir_atom = tmp_path / "tx-atom-fail"
    import nexus_memory.harnesses_extended as he_mod

    orig_t3_merge = he_mod.merge_t3code_threads_batch

    def _boom(*args: Any, **kwargs: Any) -> Any:
        raise RuntimeError("injected mid-flight failure")

    monkeypatch.setattr(he_mod, "merge_t3code_threads_batch", _boom)
    with pytest.raises(RuntimeError, match="injected mid-flight failure"):
        apply_bundle(b_atom, target_root=t3_atom, tx_dir=tx_dir_atom, apply=True)
    monkeypatch.setattr(he_mod, "merge_t3code_threads_batch", orig_t3_merge)
    tx_fail_doc = json.loads((tx_dir_atom / "transaction.json").read_text(encoding="utf-8"))
    assert tx_fail_doc["status"] == "rolled_back_after_failure"
    assert tx_fail_doc["rolled_back"] is True

    # Secondary backup archive corruption MUST fail rollback_transaction BEFORE touching primary target!
    b_3p = tmp_path / "bundle-3p-preval"
    write_bundle([_rich_graph(ws, source_id="c3p-preval")], target="claude-desktop-3p-code", cwd=ws, out=b_3p)
    c3p_t = tmp_path / "c3p-preval-app"
    cc_t = tmp_path / "cc-preval-dir"
    tx_3p = apply_bundle(b_3p, target_root=c3p_t, claude_dir=cc_t, apply=True)
    # Tamper secondary backup archive (`pristine_claude_backup.tar.gz`)
    Path(tx_3p["claude_dir_backup"]["backup_archive"]).write_bytes(b"corrupted-secondary")
    primary_before = list(c3p_t.rglob("*.json"))
    with pytest.raises(ValueError, match="SHA-256 mismatch"):
        rollback_transaction(tx_3p["journal_dir"])
    assert list(c3p_t.rglob("*.json")) == primary_before, "Primary target was mutated before secondary archive pre-validation!"

    # ── P1-7: Pi skills under ~/.pi/agent/skills (no agent/agent/skills), OpenCode rename & 3P-Code rename sync ──
    skill_src = ws / "demo-skill"
    skill_src.mkdir()
    skill_md = skill_src / "SKILL.md"
    skill_md.write_text("# Demo Skill\n", encoding="utf-8")
    res_bundle = ResourceBundle(
        skills=(
            SkillRecord(
                name="demo-skill",
                source_harness="claude-code",
                scope="user",
                source_path=str(skill_src),
                files=({"rel_path": "SKILL.md", "sha256": "0" * 64, "size_bytes": skill_md.stat().st_size},),
            ),
        )
    )
    b_pi_sk = tmp_path / "bundle-pi-skills"
    write_bundle([_rich_graph(ws, source_id="pi-sk")], target="pi", cwd=ws, out=b_pi_sk, resources=res_bundle)
    pi_agent_dir = tmp_path / "pi-home" / "agent"
    pi_agent_dir.mkdir(parents=True)
    tx_pi_sk = apply_bundle(b_pi_sk, target_root=pi_agent_dir, include_skills=True, apply=True)
    assert tx_pi_sk["post_write_verification"]["ok"] is True
    assert (pi_agent_dir / "skills" / "demo-skill" / "SKILL.md").is_file()
    assert not (pi_agent_dir / "agent").exists()

    # OpenCode rename synchronizes storage/ split files
    b_oc_ren = tmp_path / "bundle-oc-ren"
    write_bundle([_rich_graph(ws, source_id="oc-ren-1")], target="opencode", cwd=ws, out=b_oc_ren)
    oc_t = tmp_path / "oc-ren-target"
    apply_bundle(b_oc_ren, target_root=oc_t, apply=True)
    tx_oc_ren = apply_bundle(b_oc_ren, target_root=oc_t, apply=True, on_collision="rename")
    assert tx_oc_ren["post_write_verification"]["ok"] is True
    assert len(list((oc_t / "storage" / "session").rglob("*.json"))) == 2

    # 3P-Code rename keeps sidecar cliSessionId in sync with renamed .jsonl!
    tx_3p_ren = apply_bundle(b_3p, target_root=c3p_t, claude_dir=cc_t, apply=True, on_collision="rename")
    assert tx_3p_ren["post_write_verification"]["ok"] is True
    assert tx_3p_ren["post_write_verification"]["verified_code_joins"] >= 1

    # ── P2-3: SQLite URI encoding for `#?%` paths + corrupt SQLite DB does NOT silently return [] ──
    weird_dir = tmp_path / ("dir#1%2 3" if os.name == "nt" else "dir#1?2%3")
    weird_dir.mkdir()
    weird_db = weird_dir / "test.sqlite"
    with _open_db(weird_db) as c:
        c.execute("CREATE TABLE t (id TEXT)")
        c.execute("INSERT INTO t VALUES ('ok')")
    ro = sqlite3.connect(sqlite_readonly_uri(weird_db), uri=True)
    try:
        assert ro.execute("SELECT id FROM t").fetchone()[0] == "ok"
    finally:
        ro.close()

    corrupt_db = tmp_path / "corrupt.sqlite"
    corrupt_db.write_bytes(b"NOT A VALID SQLITE FILE")
    dummy_src = tmp_path / "dummy.json"
    dummy_src.write_text('{"threadId": "t1"}', encoding="utf-8")
    with pytest.raises(sqlite3.DatabaseError):
        _detect_db_merge_collisions(dummy_src, corrupt_db, "t3code-statev2-merge")


def test_pr26_r2_v1_v7_opencode_3p_and_ag_ghost_group(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    """Verify PR #26 Round 2 fixes: P0-1 (3 missed V1 write entrypoints), P0-2 (HOME='' + '~' + '/' prefix), P1-1 (OpenCode DB/storage msg ID parity & 3P-Code index-only rename), and P1-2 (non-.gemini non-UUID ghost group_id)."""
    import tempfile

    from nexus_memory.antigravity_native import write_antigravity_native_conversation
    from nexus_memory.codex import merge_codex_state5_and_history_batch
    from nexus_memory.live_bridge import import_graphs_to_canonical_sqlite
    from nexus_memory.model import ResourceBundle
    from nexus_memory.resources import stage_resources_to_bundle
    from nexus_memory.security import (
        _path_is_within_guard,
        assert_not_live_t3_userdata_path,
        assert_tier_c_live_guard,
        get_real_user_home_dirs,
        safe_expanduser,
    )

    ws = tmp_path / "ws-r2"
    ws.mkdir()
    real_homes = get_real_user_home_dirs()
    assert real_homes
    real_home = real_homes[-1]
    live_t3_sub = real_home / ".t3" / "userdata" / "r2-probe"

    # ── P0-1: 3 previously missed V1 write entrypoints MUST refuse live ~/.t3/userdata/ ──
    with pytest.raises(PermissionError, match="V1 hard fence"):
        merge_codex_state5_and_history_batch(live_t3_sub, [])
    with pytest.raises(PermissionError, match="V1 hard fence"):
        merge_codex_state5_and_history_batch(tmp_path / "cx-ok", [live_t3_sub / "rollout.jsonl"])
    with pytest.raises(PermissionError, match="V1 hard fence"):
        import_graphs_to_canonical_sqlite(live_t3_sub / "canonical.sqlite", [])
    with pytest.raises(PermissionError, match="V1 hard fence"):
        stage_resources_to_bundle(ResourceBundle(), bundle_resources_dir=live_t3_sub / "res", target_harness="codex")
    assert not live_t3_sub.exists()

    # ── P0-2: POSIX HOME="" + "~" expansion & root "/" prefix guard ──
    root_anchor = Path(real_home.anchor)
    assert _path_is_within_guard(real_home / ".warp", root_anchor) is True
    if os.name != "nt":
        monkeypatch.setenv("HOME", "")
        assert Path("/") not in get_real_user_home_dirs()
        expanded = safe_expanduser("~/.codeium/windsurf")
        assert expanded != Path("/.codeium/windsurf")
        assert str(expanded).startswith(str(real_home))
        with pytest.raises(PermissionError, match="Tier-C"):
            assert_tier_c_live_guard("windsurf", "~/.codeium/windsurf", allow_experimental=False)
        with pytest.raises(PermissionError, match="V1 hard fence"):
            assert_not_live_t3_userdata_path("~/.t3/userdata/statev2.sqlite")
        monkeypatch.setenv("TMPDIR", "/")
        monkeypatch.setattr(tempfile, "tempdir", None)
        with pytest.raises(PermissionError, match="Tier-C"):
            assert_tier_c_live_guard("windsurf", real_home / ".codeium" / "windsurf", allow_experimental=False)
        monkeypatch.delenv("TMPDIR", raising=False)
        monkeypatch.setattr(tempfile, "tempdir", None)

    # ── P1-1(a): OpenCode rename keeps opencode.db session_message IDs 100% identical to storage/message & storage/part ──
    b_oc = tmp_path / "bundle-oc-r2"
    write_bundle([_rich_graph(ws, source_id="oc-r2-parity")], target="opencode", cwd=ws, out=b_oc)
    oc_root = tmp_path / "oc-r2-target"
    tx_oc1 = apply_bundle(b_oc, target_root=oc_root, apply=True)
    assert tx_oc1["post_write_verification"]["ok"] is True
    tx_oc2 = apply_bundle(b_oc, target_root=oc_root, apply=True, on_collision="rename")
    assert tx_oc2["post_write_verification"]["ok"] is True
    renamed_oc_sids = [wf["opencode_session_id"] for wf in tx_oc2["written_files"] if wf.get("opencode_session_id")]
    assert len(renamed_oc_sids) == 1
    new_oc_sid = renamed_oc_sids[0]
    with _open_db(oc_root / "opencode.db") as c:
        db_mids = {r[0] for r in c.execute("SELECT id FROM session_message WHERE session_id = ?", (new_oc_sid,))}
    storage_msg_dir = oc_root / "storage" / "message" / new_oc_sid
    assert storage_msg_dir.is_dir()
    storage_mids = {p.stem for p in storage_msg_dir.glob("*.json")}
    assert db_mids and db_mids == storage_mids, f"DB vs storage message ID mismatch: {db_mids} != {storage_mids}"
    for mid in db_mids:
        assert (oc_root / "storage" / "part" / mid).is_dir(), f"Missing storage/part/{mid} for renamed OpenCode message"

    # ── P1-1(b): Claude Desktop 3P Code index-only rename MUST update idx_doc["sessionId"] = idx_dst.stem ──
    b_3p = tmp_path / "bundle-3p-r2"
    write_bundle([_rich_graph(ws, source_id="c3p-r2-idx")], target="claude-desktop-3p-code", cwd=ws, out=b_3p)
    c3p_root = tmp_path / "c3p-r2-app"
    cc_root = tmp_path / "cc-r2-dir"
    tx_3p1 = apply_bundle(b_3p, target_root=c3p_root, claude_dir=cc_root, apply=True)
    assert tx_3p1["post_write_verification"]["ok"] is True
    # Remove ONLY the Claude JSONL transcript so only local_<sid>.json collides on the 2nd apply!
    for jfile in list(cc_root.rglob("*.jsonl")):
        jfile.unlink()
    tx_3p2 = apply_bundle(b_3p, target_root=c3p_root, claude_dir=cc_root, apply=True, on_collision="rename")
    assert tx_3p2["post_write_verification"]["ok"] is True
    idx_files = sorted((c3p_root / "claude-code-sessions").rglob("local_*.json"))
    assert len(idx_files) == 2
    idx_sids = set()
    for idxf in idx_files:
        doc = json.loads(idxf.read_text(encoding="utf-8"))
        assert doc["sessionId"] == idxf.stem, f"Stale duplicate sessionId in {idxf.name}: {doc['sessionId']}"
        idx_sids.add(doc["sessionId"])
    assert len(idx_sids) == 2

    # ── P1-2: Standalone non-.gemini Antigravity root MUST reject non-UUID ghost group_id with empty section_name ──
    standalone_ag = tmp_path / "standalone-ag"
    write_antigravity_native_conversation(
        standalone_ag,
        conv_id="conv-orphan-r2",
        title="Standalone Ghost Check",
        workspace=str(ws),
        turns=[("user", "hello", "2026-12-13T10:00:00Z")],
        now_ms=1700000000000,
        group_id="custom:orphan-group-123",
        section_name="",
    )
    ann_txt = (standalone_ag / "annotations" / "conv-orphan-r2.pbtxt").read_text(encoding="utf-8")
    assert "conversation_group_id" not in ann_txt
    assert "orphan-group-123" not in ann_txt
    with _open_db(standalone_ag / "conversation_summaries.db") as c:
        cols = {r[1] for r in c.execute("PRAGMA table_info(conversation_summaries)")}
        if "group_id" in cols:
            grow = c.execute(
                "SELECT group_id FROM conversation_summaries WHERE conversation_id = 'conv-orphan-r2'"
            ).fetchone()
            assert grow is not None and not grow[0]


def test_pr26_r3_adversarial_fences_ag_isolation_opencode_and_3p_rename(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """PR #26 Round 3 adversarial regressions:
    - P0-1: `~//...`, `HOME='/tmp/..'`, POSIX `//` & `TMPDIR='//Users/...'` cannot bypass V1/V7
    - P0-2: V1 fences on `desktop_ui._safe_emit`, `lifecycle` cleanup/delete, `rollback_transaction`, `codex` DB symlinks + P2-2 `~/` rollout
    - P0-3: Non-`.gemini` Antigravity target never escapes to `../config` or touches/overwrites host `app_storage.json`
    - P1-1: OpenCode `on_collision='rename'` preserves `prt_NNNN_` ordinal sort order on multi-part responses
    - P1-2: OpenCode `storage/`-only collision produces clean synced rename + multi-session `parentID` sync
    - P1-3: Antigravity `_upsert_antigravity_conversation_group_with_name` converts non-UUID `group_id` to UUID
    - P1-4: Claude Desktop 3P Chat & Cowork `on_collision='rename'` keeps paired `local_<uuid>.json` + `local_<uuid>/audit.jsonl`
    """
    import re
    import shutil
    import sys
    import tempfile

    from nexus_memory.antigravity_native import (
        _is_uuid_like,
        resolve_antigravity_app_storage_path,
        write_antigravity_native_conversation,
    )
    from nexus_memory.claude_desktop_3p import parse_claude_desktop_3p_root
    from nexus_memory.codex import merge_codex_state5_and_history_batch
    from nexus_memory.desktop_ui import _safe_emit
    from nexus_memory.lifecycle import cleanup_transaction_backup, delete_bundle_dir
    from nexus_memory.security import (
        _path_is_within_guard,
        _valid_os_temp_roots,
        assert_not_live_t3_userdata_path,
        assert_tier_c_live_guard,
        get_real_user_home_dirs,
        safe_expanduser,
    )
    from nexus_memory.transaction import _resolve_antigravity_app_storage_file

    ws = tmp_path / "ws-r3"
    ws.mkdir()

    # ── P0-1: ~//..., HOME="/tmp/..", POSIX // & TMPDIR="//Users/..." MUST NEVER bypass V1/V7 ──
    with pytest.raises(PermissionError, match="V1 hard fence"):
        assert_not_live_t3_userdata_path("~//.t3/userdata/statev2.sqlite")
    if os.name != "nt":
        real_home = get_real_user_home_dirs()[0]
        assert _path_is_within_guard(real_home, Path("//")) is True
        assert _path_is_within_guard(Path(f"/{real_home}/.t3/userdata/statev2.sqlite"), real_home / ".t3" / "userdata") is True

        for poisoned_home in ("", "   ", "/", "/tmp/.."):
            monkeypatch.setenv("HOME", poisoned_home)
            exp_t3 = safe_expanduser("~//.t3/userdata/statev2.sqlite")
            assert exp_t3 == real_home / ".t3" / "userdata" / "statev2.sqlite"
            with pytest.raises(PermissionError, match="V1 hard fence"):
                assert_not_live_t3_userdata_path("~//.t3/userdata/statev2.sqlite")
            with pytest.raises(PermissionError, match="V1 hard fence"):
                assert_not_live_t3_userdata_path("~/.t3/userdata/statev2.sqlite")
            with pytest.raises(PermissionError, match="Tier-C"):
                assert_tier_c_live_guard("windsurf", "~//.codeium/windsurf", allow_experimental=False)
            with pytest.raises(PermissionError, match="Tier-C"):
                assert_tier_c_live_guard("windsurf", "~/.codeium/windsurf", allow_experimental=False)
        monkeypatch.setenv("HOME", str(real_home))

        # Poisoned TMPDIR="//Users/<user>" or "//" MUST NOT enter _valid_os_temp_roots()!
        double_slash_home = "/" + str(real_home)
        for bad_tmp in ("//", double_slash_home):
            monkeypatch.setenv("TMPDIR", bad_tmp)
            monkeypatch.setattr(tempfile, "tempdir", None)
            t_roots = _valid_os_temp_roots()
            assert all(not _path_is_within_guard(real_home, tr) for tr in t_roots), f"Poisoned TMPDIR leaked: {bad_tmp} -> {t_roots}"
            with pytest.raises(PermissionError, match="Tier-C"):
                assert_tier_c_live_guard("windsurf", real_home / ".codeium" / "windsurf", allow_experimental=False)
        monkeypatch.delenv("TMPDIR", raising=False)
        monkeypatch.setattr(tempfile, "tempdir", None)

    # ── P0-2 & P2-2: V1 fences on _safe_emit, lifecycle, rollback_transaction, codex DB symlinks + ~/ rollout ──
    fake_home = tmp_path / "fake-home-p02"
    fake_t3 = fake_home / ".t3" / "userdata"
    fake_t3.mkdir(parents=True)
    monkeypatch.setenv("HOME", str(fake_home))
    monkeypatch.setenv("USERPROFILE", str(fake_home))

    with pytest.raises(PermissionError, match="V1 hard fence"):
        _safe_emit("blocked", out_file=str(fake_t3 / "emit-out.json"))
    assert not (fake_t3 / "emit-out.json").exists()

    # Fake verified bundle & transaction sitting inside fake_t3 MUST be blocked by lifecycle & rollback_transaction!
    fake_t3_bundle = fake_t3 / "fake-bundle"
    fake_t3_bundle.mkdir(parents=True)
    (fake_t3_bundle / "manifest.json").write_text(json.dumps({"schema": "nexus-memory.bundle-manifest.v1"}), encoding="utf-8")
    (fake_t3_bundle / "portable.json").write_text("{}", encoding="utf-8")
    with pytest.raises(PermissionError, match="V1 hard fence"):
        delete_bundle_dir(fake_t3_bundle, dry_run=False)
    assert fake_t3_bundle.is_dir()

    fake_t3_tx = fake_t3 / "fake-tx"
    fake_t3_tx.mkdir(parents=True)
    (fake_t3_tx / "transaction.json").write_text(
        json.dumps({"schema": "nexus-memory.transaction.v2", "transaction_id": "tx-fake", "target_root": str(tmp_path / "other")}),
        encoding="utf-8",
    )
    with pytest.raises(PermissionError, match="V1 hard fence"):
        cleanup_transaction_backup(fake_t3_tx, dry_run=False)
    with pytest.raises(PermissionError, match="V1 hard fence"):
        rollback_transaction(fake_t3_tx)

    if os.name != "nt":
        cx_symlink_home = tmp_path / "codex-symlink-sb"
        cx_symlink_home.mkdir()
        (cx_symlink_home / "state_5.sqlite").symlink_to(fake_t3 / "statev2.sqlite")
        with pytest.raises(PermissionError, match="V1 hard fence"):
            merge_codex_state5_and_history_batch(cx_symlink_home, [])
        (cx_symlink_home / "state_5.sqlite").unlink()
        (cx_symlink_home / ".codex-global-state.sqlite").symlink_to(fake_t3 / "statev2.sqlite")
        with pytest.raises(PermissionError, match="V1 hard fence"):
            merge_codex_state5_and_history_batch(cx_symlink_home, [])

    # P2-2: ~/... rollout_path passed to merge_codex_state5_and_history_batch MUST expand cleanly
    cx_tilde_home = fake_home / "codex-tilde-sb"
    cx_tilde_home.mkdir()
    with _open_db(cx_tilde_home / "state_5.sqlite") as c:
        c.execute("CREATE TABLE threads (id TEXT PRIMARY KEY, rollout_path TEXT, cwd TEXT, title TEXT)")
    tilde_rollout = fake_home / "codex-tilde-rollout.jsonl"
    tilde_rollout.write_text(
        json.dumps({"type": "session_meta", "payload": {"id": "tid-tilde-1", "cwd": str(ws), "title": "Tilde Rollout"}})
        + "\n"
        + json.dumps({"type": "event_msg", "payload": {"type": "user_message", "message": "Hello tilde"}})
        + "\n",
        encoding="utf-8",
    )
    res_tilde = merge_codex_state5_and_history_batch(cx_tilde_home, [Path("~/codex-tilde-rollout.jsonl")])
    assert res_tilde["state5_upserted"] == 1
    assert json.loads(tilde_rollout.read_text(encoding="utf-8").splitlines()[0]).get("ordinal") == 0

    # ── P0-3: Non-.gemini Antigravity target NEVER escapes to ../config or touches/overwrites host app_storage.json ──
    if sys.platform == "darwin":
        host_app_storage = fake_home / "Library" / "Application Support" / "Antigravity" / "app_storage.json"
    elif sys.platform == "win32":
        host_app_storage = fake_home / "AppData" / "Roaming" / "Antigravity" / "app_storage.json"
    else:
        host_app_storage = fake_home / ".config" / "Antigravity" / "app_storage.json"
    host_app_storage.parent.mkdir(parents=True, exist_ok=True)
    orig_as_bytes = json.dumps({"projectsOrder": '["live-proj-keep"]'}).encode("utf-8")
    host_app_storage.write_bytes(orig_as_bytes)

    standalone_sb = fake_home / "Desktop" / "ag-sandbox"
    standalone_sb.mkdir(parents=True)
    assert resolve_antigravity_app_storage_path(standalone_sb) is None
    assert _resolve_antigravity_app_storage_file(standalone_sb) is None

    b_ag_sb = tmp_path / "bundle-ag-p03"
    write_bundle(
        [_rich_graph(ws, source_id="ag-p03-iso", section_id="sec-9", section_name="Release Stream")],
        target="antigravity",
        cwd=ws,
        out=b_ag_sb,
    )
    tx_ag_sb = apply_bundle(b_ag_sb, target_root=standalone_sb, apply=True)
    assert tx_ag_sb["post_write_verification"]["ok"] is True
    assert tx_ag_sb["antigravity_config_backup"] is None
    assert tx_ag_sb["antigravity_app_storage_backup"] is None
    assert not (fake_home / "Desktop" / "config").exists(), "Non-.gemini Antigravity escaped to ../config!"
    assert host_app_storage.read_bytes() == orig_as_bytes
    ann_files = list((standalone_sb / "annotations").glob("*.pbtxt"))
    assert len(ann_files) == 1
    ann_sb_txt = ann_files[0].read_text(encoding="utf-8")
    assert 'tags:"section:Release Stream"' in ann_sb_txt
    assert "conversation_group_id" not in ann_sb_txt

    # Simulate live host app_storage mutation before rollback -> rollback MUST NOT touch host app_storage.json!
    mutated_as_bytes = json.dumps({"projectsOrder": '["live-proj-keep","new-user-proj"]'}).encode("utf-8")
    host_app_storage.write_bytes(mutated_as_bytes)
    rb_ag_sb = rollback_transaction(tx_ag_sb["journal_dir"])
    assert rb_ag_sb["ok"] is True
    assert rb_ag_sb["antigravity_app_storage_restore"] is None
    assert host_app_storage.read_bytes() == mutated_as_bytes

    # ── P1-3: Non-UUID group_id under canonical .gemini/antigravity MUST normalize to valid UUID ──
    canon_ag = tmp_path / "p13-home" / ".gemini" / "antigravity"
    canon_ag.mkdir(parents=True)
    res_p13 = write_antigravity_native_conversation(
        canon_ag,
        conv_id="conv-p13-uuid",
        title="P1-3 UUID Group",
        workspace=str(ws),
        turns=[("user", "hi", "2026-12-13T10:00:00Z")],
        now_ms=1700000000000,
        group_id="sec-9",
        section_name="Release Stream",
    )
    p13_gid = res_p13["group_id"]
    assert _is_uuid_like(p13_gid) and p13_gid != "sec-9"
    p13_cfg = json.loads((canon_ag.parent / "config" / "config.json").read_text(encoding="utf-8"))
    assert "sec-9" not in p13_cfg["conversationGroups"]["groups"]
    assert p13_cfg["conversationGroups"]["groups"][p13_gid]["name"] == "Release Stream"
    p13_ann = (canon_ag / "annotations" / "conv-p13-uuid.pbtxt").read_text(encoding="utf-8")
    assert f'conversation_group_id:"{p13_gid}"' in p13_ann
    assert "sec-9" not in p13_ann

    # ── P1-1: OpenCode multi-part response preserves prt_NNNN_ ordinal order on collision rename ──
    multi_nodes = (
        MessageNode("u1", None, ("r1",), "user", "Run three tools", "2026-12-13T10:00:00Z", "Run three tools", {}),
        MessageNode("r1", "u1", ("tc1",), "thinking", "Step 1 think", "2026-12-13T10:00:01Z", {"type": "thinking", "thinking": "Step 1 think"}, {}),
        MessageNode("tc1", "r1", ("tr1",), "tool_call", "tool:shell", "2026-12-13T10:00:02Z", {"call_id": "c1", "name": "shell", "arguments": {"cmd": "echo 1"}}, {}, event_type="tool_use"),
        MessageNode("tr1", "tc1", ("a1",), "tool_result", "1", "2026-12-13T10:00:03Z", {"call_id": "c1", "tool_name": "shell", "output": "1"}, {}, event_type="tool_result"),
        MessageNode("a1", "tr1", ("tc2",), "assistant", "Middle text", "2026-12-13T10:00:04Z", "Middle text", {}),
        MessageNode("tc2", "a1", ("tr2",), "tool_call", "tool:shell", "2026-12-13T10:00:05Z", {"call_id": "c2", "name": "shell", "arguments": {"cmd": "echo 2"}}, {}, event_type="tool_use"),
        MessageNode("tr2", "tc2", ("tc3",), "tool_result", "2", "2026-12-13T10:00:06Z", {"call_id": "c2", "tool_name": "shell", "output": "2"}, {}, event_type="tool_result"),
        MessageNode("tc3", "tr2", ("tr3",), "tool_call", "tool:shell", "2026-12-13T10:00:07Z", {"call_id": "c3", "name": "shell", "arguments": {"cmd": "echo 3"}}, {}, event_type="tool_use"),
        MessageNode("tr3", "tc3", ("a2",), "tool_result", "3", "2026-12-13T10:00:08Z", {"call_id": "c3", "tool_name": "shell", "output": "3"}, {}, event_type="tool_result"),
        MessageNode("a2", "tr3", (), "assistant", "Final text", "2026-12-13T10:00:09Z", "Final text", {}),
    )
    multi_graph = ConversationGraph(
        source_format="claude_code",
        source_id="oc-multipart-p11",
        title="OpenCode 6-part Order",
        workspace=str(ws),
        nodes=multi_nodes,
        root_ids=("u1",),
        active_node_id="a2",
        metadata={},
        raw_source={},
    )
    b_oc_ord = tmp_path / "bundle-oc-p11"
    write_bundle([multi_graph], target="opencode", cwd=ws, out=b_oc_ord)
    oc_ord_root = tmp_path / "oc-p11-target"
    apply_bundle(b_oc_ord, target_root=oc_ord_root, apply=True)
    tx_oc_ord2 = apply_bundle(b_oc_ord, target_root=oc_ord_root, apply=True, on_collision="rename")
    assert tx_oc_ord2["post_write_verification"]["ok"] is True
    new_ord_sid = [wf["opencode_session_id"] for wf in tx_oc_ord2["written_files"] if wf.get("opencode_session_id")][0]
    with _open_db(oc_ord_root / "opencode.db") as c:
        asst_mid = c.execute(
            "SELECT id FROM session_message WHERE session_id = ? AND type = 'assistant' ORDER BY seq",
            (new_ord_sid,),
        ).fetchone()[0]
        db_part_types = [
            r[0]
            for r in c.execute(
                "SELECT type FROM session_part WHERE session_id = ? AND message_id = ? ORDER BY ordinal",
                (new_ord_sid, asst_mid),
            )
        ]
    part_files = sorted((oc_ord_root / "storage" / "part" / asst_mid).glob("*.json"))
    assert len(part_files) == 6
    assert [re.match(r"^(prt_\d+_)", pf.stem).group(1) for pf in part_files] == [f"prt_{i:04d}_" for i in range(6)]
    storage_part_types = [json.loads(pf.read_text(encoding="utf-8"))["type"] for pf in part_files]
    assert storage_part_types == db_part_types == ["reasoning", "tool", "text", "tool", "tool", "text"]

    # ── P1-2(a): OpenCode storage/-only collision (opencode.db deleted) cleanly renames BOTH DB & storage/ ──
    for db_junk in ("opencode.db", "opencode.db-wal", "opencode.db-shm"):
        (oc_ord_root / db_junk).unlink(missing_ok=True)
    orig_storage_sids = sorted(p.stem for p in (oc_ord_root / "storage" / "session").rglob("*.json"))
    orig_msg_counts = {sid: len(list((oc_ord_root / "storage" / "message" / sid).glob("*.json"))) for sid in orig_storage_sids}
    tx_oc_asym = apply_bundle(b_oc_ord, target_root=oc_ord_root, apply=True, on_collision="rename")
    assert tx_oc_asym["post_write_verification"]["ok"] is True
    asym_sid = [wf["opencode_session_id"] for wf in tx_oc_asym["written_files"] if wf.get("opencode_session_id")][0]
    assert asym_sid not in orig_storage_sids
    assert not list((oc_ord_root / "storage").rglob("*-nexus-*.json")), "Stale *-nexus-*.json leaked in OpenCode storage!"
    asym_sess_files = list((oc_ord_root / "storage" / "session").rglob(f"{asym_sid}.json"))
    assert len(asym_sess_files) == 1
    assert json.loads(asym_sess_files[0].read_text(encoding="utf-8"))["id"] == asym_sid
    for sid, cnt in orig_msg_counts.items():
        assert len(list((oc_ord_root / "storage" / "message" / sid).glob("*.json"))) == cnt
    rb_asym = rollback_transaction(tx_oc_asym["journal_dir"])
    assert rb_asym["ok"] is True
    assert not (oc_ord_root / "opencode.db").exists()

    # ── P1-2(b): Multi-session OpenCode parent+child rename updates parentID in BOTH DB & storage/session ──
    g_parent = _rich_graph(ws, source_id="oc-parent-p12")
    g_child = ConversationGraph(
        source_format="claude_code",
        source_id="oc-child-p12",
        title="Child Session",
        workspace=str(ws),
        nodes=g_parent.nodes,
        root_ids=g_parent.root_ids,
        active_node_id=g_parent.active_node_id,
        metadata={"parent_session_id": "oc-parent-p12"},
        raw_source={},
    )
    b_oc_pc = tmp_path / "bundle-oc-pc"
    write_bundle([g_parent, g_child], target="opencode", cwd=ws, out=b_oc_pc)
    # Wire child's parentID explicitly to the parent's staged OpenCode session ID in both payload & split session JSON
    pc_manifest = json.loads((b_oc_pc / "manifest.json").read_text(encoding="utf-8"))
    p_meta, c_meta = pc_manifest["target_sessions"][0], pc_manifest["target_sessions"][1]
    p_orig_sid = p_meta["session_id"]
    c_orig_sid = c_meta["session_id"]
    c_pld_path = b_oc_pc / c_meta["target_relative_path"]
    c_pld_obj = json.loads(c_pld_path.read_text(encoding="utf-8"))
    c_pld_obj["info"]["parentID"] = p_orig_sid
    c_pld_path.write_text(json.dumps(c_pld_obj, ensure_ascii=False, indent=2), encoding="utf-8")
    for sp_rel in c_meta.get("split_relative_paths", []):
        if "/storage/session/" in sp_rel or sp_rel.startswith("opencode_sessions/storage/session/"):
            sp_p = b_oc_pc / sp_rel
            sp_obj = json.loads(sp_p.read_text(encoding="utf-8"))
            sp_obj["parentID"] = p_orig_sid
            sp_p.write_text(json.dumps(sp_obj, ensure_ascii=False, indent=2), encoding="utf-8")
    oc_pc_root = tmp_path / "oc-pc-target"
    apply_bundle(b_oc_pc, target_root=oc_pc_root, apply=True)
    tx_oc_pc2 = apply_bundle(b_oc_pc, target_root=oc_pc_root, apply=True, on_collision="rename")
    assert tx_oc_pc2["post_write_verification"]["ok"] is True
    pc_new_sids = [wf["opencode_session_id"] for wf in tx_oc_pc2["written_files"] if wf.get("opencode_session_id")]
    assert len(pc_new_sids) == 2
    p_new_sid, c_new_sid = pc_new_sids[0], pc_new_sids[1]
    assert p_new_sid != p_orig_sid and c_new_sid != c_orig_sid
    with _open_db(oc_pc_root / "opencode.db") as c:
        db_parent = c.execute("SELECT parent_id FROM session_v2 WHERE id = ?", (c_new_sid,)).fetchone()[0]
    assert db_parent == p_new_sid
    c_new_sess_file = list((oc_pc_root / "storage" / "session").rglob(f"{c_new_sid}.json"))[0]
    assert json.loads(c_new_sess_file.read_text(encoding="utf-8")).get("parentID") == p_new_sid
    # Asymmetric parent-only collision: remove child from DB & storage so ONLY parent collides -> child's parentID MUST still update!
    with _open_db(oc_pc_root / "opencode.db") as c:
        c.execute("DELETE FROM session_v2 WHERE id = ?", (c_orig_sid,))
        c.commit()
    for stale_c in list((oc_pc_root / "storage" / "session").rglob(f"{c_orig_sid}.json")):
        stale_c.unlink()
    shutil.rmtree(oc_pc_root / "storage" / "message" / c_orig_sid, ignore_errors=True)
    tx_oc_pc3 = apply_bundle(b_oc_pc, target_root=oc_pc_root, apply=True, on_collision="rename")
    assert tx_oc_pc3["post_write_verification"]["ok"] is True
    pc3_sids = [wf["opencode_session_id"] for wf in tx_oc_pc3["written_files"] if wf.get("opencode_session_id")]
    p3_new_sid, c3_kept_sid = pc3_sids[0], pc3_sids[1]
    assert p3_new_sid != p_orig_sid and c3_kept_sid == c_orig_sid
    c3_sess_file = list((oc_pc_root / "storage" / "session").rglob(f"{c_orig_sid}.json"))[0]
    assert json.loads(c3_sess_file.read_text(encoding="utf-8")).get("parentID") == p3_new_sid

    # ── P1-4: Claude Desktop 3P Chat & Cowork on_collision="rename" preserves paired local_<uuid> layout ──
    for lane_3p, expect_key in (("claude-desktop-3p-chat", "chat"), ("claude-desktop-3p-cowork", "cowork")):
        b_lam = tmp_path / f"bundle-{lane_3p}-p14"
        write_bundle([_rich_graph(ws, source_id=f"src-{lane_3p}")], target=lane_3p, cwd=ws, out=b_lam)
        lam_root = tmp_path / f"target-{lane_3p}-p14"
        tx_lam1 = apply_bundle(b_lam, target_root=lam_root, apply=True)
        assert tx_lam1["post_write_verification"]["ok"] is True
        lam_base = lam_root / "local-agent-mode-sessions"
        orig_sidecar = list(lam_base.rglob("local_*.json"))[0]
        orig_sid_dir = orig_sidecar.with_suffix("")
        assert (orig_sid_dir / "audit.jsonl").is_file()

        tx_lam2 = apply_bundle(b_lam, target_root=lam_root, apply=True, on_collision="rename")
        assert tx_lam2["post_write_verification"]["ok"] is True
        assert not [p for p in lam_base.rglob("*") if p.is_file() and "-nexus-" in p.name], (
            f"Broken generic rename artifact leaked for {lane_3p}!"
        )
        sidecars = sorted(lam_base.rglob("local_*.json"))
        assert len(sidecars) == 2
        seen_sids: set[str] = set()
        for sc in sidecars:
            sdoc = json.loads(sc.read_text(encoding="utf-8"))
            assert sdoc["sessionId"] == sc.stem, f"Sidecar sessionId mismatch in {sc.name}: {sdoc['sessionId']}"
            seen_sids.add(sdoc["sessionId"])
            s_audit = sc.with_suffix("") / "audit.jsonl"
            assert s_audit.is_file(), f"Missing paired audit.jsonl for {sc.name}"
            assert list(sc.with_suffix("").glob("*.jsonl")) == [s_audit], f"Old session dir polluted in {sc.with_suffix('')}"
            audit_sids = {
                json.loads(ln).get("session_id")
                for ln in s_audit.read_text(encoding="utf-8").splitlines()
                if ln.strip() and json.loads(ln).get("session_id")
            }
            assert audit_sids == {sc.stem}, f"Stale session_id inside {s_audit}: {audit_sids}"
        assert len(seen_sids) == 2
        parsed_3p = parse_claude_desktop_3p_root(lam_root, lanes=(expect_key,))
        assert len(parsed_3p[expect_key]) == 2
        assert all(len(g.nodes) >= 2 for g in parsed_3p[expect_key])
        rb_lam2 = rollback_transaction(tx_lam2["journal_dir"])
        assert rb_lam2["ok"] is True
        assert len(list(lam_base.rglob("local_*.json"))) == 1
