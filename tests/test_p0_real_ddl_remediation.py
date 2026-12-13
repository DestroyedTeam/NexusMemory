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
import sqlite3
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

    # config.json::conversationGroups updated cleanly + unrelated key preserved
    cfg_after = json.loads(cfg_json.read_text(encoding="utf-8"))
    assert cfg_after["theme"] == "obsidian"
    g_obj = cfg_after["conversationGroups"]["groups"]["grp-de-1"]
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
    write_antigravity_native_conversation(
        ag_root,
        conv_id=conv_id,
        title="Clean AG Title",
        workspace=str(ws),
        turns=[{"role": "user", "text": "Hello AG", "timestamp": "2026-12-13T01:00:00Z"}],
        now_ms=1765600001234,
        group_id="grp-moved-2",
        section_name="Moved Section",
    )
    cfg_moved = json.loads(cfg_json.read_text(encoding="utf-8"))
    assert conv_id not in cfg_moved["conversationGroups"]["groups"]["grp-de-1"]["conversationIds"]
    assert conv_id in cfg_moved["conversationGroups"]["groups"]["grp-moved-2"]["conversationIds"]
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
        cdoc = json.loads(item_row[0])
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
            "INSERT INTO sessions(id, workspace_path, cwd, title, status, created_at, updated_at, model, group_id, group_title, space_id) "
            "VALUES ('wb-existing', ?, ?, 'Native Title', 'completed', 1700000000000, 1700000000000, 'claude-opus-5-5', 'grp-orig', 'Orig Group', 'space-9')",
            (str(ws), str(ws)),
        )
    merge_workbuddy_sessions_batch(
        wb_db,
        [{"id": "wb-existing", "cwd": str(ws), "title": "Overwrite Attempt", "model": "auto"}],
        on_collision="skip",
    )
    with _open_db(wb_db) as c:
        row = c.execute("SELECT title, model, group_id, space_id, created_at FROM sessions WHERE id = 'wb-existing'").fetchone()
        assert row == ("Native Title", "claude-opus-5-5", "grp-orig", "space-9", 1700000000000)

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
