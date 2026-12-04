"""Native Fidelity & Regression Suite for Nexus Memory Migrate (6 Audit Defect Classes)."""

from __future__ import annotations

import base64
import json
import sqlite3
from pathlib import Path

import pytest

from nexus_memory.antigravity_native import (
    read_antigravity_conv_db_turns,
    write_antigravity_native_conversation,
)
from nexus_memory.bundle import write_bundle
from nexus_memory.claude_code import build_native_sessions, parse_claude_code_dir
from nexus_memory.claude_desktop_3p import (
    DEFAULT_3P_DEVICE_ID,
    discover_claude_desktop_scope_dirs,
    parse_claude_desktop_3p_root,
)
from nexus_memory.codex import CODEX_TARGET_CLI_VERSION, parse_codex_home
from nexus_memory.ecosystem import (
    load_any_source,
    parse_antigravity_brain_dir,
    resolve_gemini_project_slug,
)
from nexus_memory.harnesses_extended import parse_t3code_source
from nexus_memory.model import ConversationGraph, McpServerRecord, MessageNode, ResourceBundle
from nexus_memory.resources import detect_external_mcp_hub, stage_resources_to_bundle
from nexus_memory.transaction import apply_bundle, rollback_transaction


def _sample_graph(workspace: str, source_id: str = "11111111-2222-4333-8444-555555555555") -> ConversationGraph:
    u = MessageNode(
        node_id="n-u1",
        parent_id=None,
        child_ids=("n-a1",),
        role="user",
        text="Check native fidelity across Codex, Antigravity, Claude, and Gemini.",
        timestamp="2026-12-03T10:00:00Z",
        content="Check native fidelity across Codex, Antigravity, Claude, and Gemini.",
        raw_record={},
    )
    a = MessageNode(
        node_id="n-a1",
        parent_id="n-u1",
        child_ids=(),
        role="assistant",
        text="All native stores verified with full fidelity.",
        timestamp="2026-12-03T10:00:05Z",
        content="All native stores verified with full fidelity.",
        raw_record={},
    )
    return ConversationGraph(
        source_format="claude_code_jsonl",
        source_id=source_id,
        title="Native Fidelity Test Session",
        workspace=workspace,
        nodes=(u, a),
        root_ids=("n-u1",),
        active_node_id="n-a1",
        metadata={"model": "gpt-5.4"},
        raw_source={},
    )


def _fake_jwt(payload: dict) -> str:
    hdr = base64.urlsafe_b64encode(b'{"alg":"none"}').decode().rstrip("=")
    body = base64.urlsafe_b64encode(json.dumps(payload).encode()).decode().rstrip("=")
    return f"{hdr}.{body}.sig"


def test_codex_0173_state5_history_sync_and_filter_and_rollback(tmp_path: Path) -> None:
    ws = tmp_path / "AlphaRepo"
    ws.mkdir()
    codex_home = tmp_path / ".codex"
    (codex_home / "sessions" / "2026" / "12" / "03").mkdir(parents=True)

    # Real auth.json JWT + config.toml
    jwt = _fake_jwt(
        {
            "https://api.openai.com/auth": {
                "chatgpt_user_id": "user-real-123",
                "chatgpt_account_id": "acct-real-456",
            }
        }
    )
    (codex_home / "auth.json").write_text(json.dumps({"tokens": {"id_token": jwt}}), encoding="utf-8")
    (codex_home / "config.toml").write_text('model = "gpt-5.4"\nmodel_provider = "openai"\n', encoding="utf-8")

    # Initialize state_5.sqlite + thread_history_1.sqlite with real 0.173 schema
    s5 = sqlite3.connect(codex_home / "state_5.sqlite")
    s5.executescript(
        """
        CREATE TABLE project_roots (project_id TEXT, path TEXT);
        CREATE TABLE threads (
            id TEXT PRIMARY KEY, rollout_path TEXT, created_at INTEGER, updated_at INTEGER,
            source TEXT, model_provider TEXT, cwd TEXT, title TEXT, sandbox_policy TEXT,
            approval_mode TEXT, has_user_event INTEGER, cli_version TEXT, first_user_message TEXT,
            model TEXT, created_at_ms INTEGER, updated_at_ms INTEGER, thread_source TEXT,
            preview TEXT, recency_at INTEGER, recency_at_ms INTEGER, history_mode TEXT,
            name TEXT, originator TEXT, project_id TEXT, creator_user_id TEXT,
            creator_account_id TEXT, agent_role TEXT, attached_thread_parent_id TEXT
        );
        """
    )
    s5.execute("INSERT INTO project_roots VALUES ('proj-alpha', ?)", (str(ws.resolve()),))
    s5.commit()
    s5.close()

    h1 = sqlite3.connect(codex_home / "thread_history_1.sqlite")
    h1.executescript(
        """
        CREATE TABLE thread_turns (
            thread_id TEXT, turn_id TEXT, rollout_ordinal INTEGER, status TEXT, error_json TEXT,
            started_at INTEGER, completed_at INTEGER, duration_ms INTEGER,
            first_user_item_id TEXT, final_agent_item_id TEXT,
            rollout_byte_offset INTEGER, rollout_end_ordinal INTEGER, rollout_end_byte_offset INTEGER, root_turn_id TEXT
        );
        CREATE TABLE thread_items (
            thread_id TEXT, turn_id TEXT, item_id TEXT, rollout_ordinal INTEGER, created_at_ms INTEGER,
            item_json TEXT, item_type TEXT, updated_at_ordinal INTEGER, started_at_ms INTEGER, completed_at_ms INTEGER
        );
        CREATE TABLE thread_history_projection_state (
            thread_id TEXT PRIMARY KEY, next_rollout_byte_offset INTEGER, next_rollout_ordinal INTEGER
        );
        """
    )
    h1.commit()
    h1.close()

    # Add subagent + scratch + mesh-* noise rollouts to confirm default parse excludes them
    noise_dir = codex_home / "sessions" / "2026" / "12" / "03"
    (noise_dir / "rollout-mesh-fake.jsonl").write_text(
        json.dumps({"type": "session_meta", "payload": {"id": "mesh-fake", "cwd": str(ws)}}) + "\n",
        encoding="utf-8",
    )
    (noise_dir / "rollout-subagent.jsonl").write_text(
        json.dumps({"type": "session_meta", "payload": {"id": "sub-1", "cwd": str(ws), "agent_role": "explorer"}}) + "\n",
        encoding="utf-8",
    )
    (noise_dir / "rollout-scratch.jsonl").write_text(
        json.dumps({"type": "session_meta", "payload": {"id": "scr-1", "cwd": "/tmp/.t3/scratch/x"}}) + "\n",
        encoding="utf-8",
    )

    bundle_dir = tmp_path / "bundle-codex"
    write_bundle([_sample_graph(str(ws))], out=bundle_dir, cwd=ws, target="codex")
    tx = apply_bundle(bundle_dir, target_root=codex_home, apply=True)

    # Verify rollout lines have sequential ordinal + 0.173 cli_version + creator_user_id
    rollouts = [Path(w["dst"]) for w in tx["written_files"] if w["kind"] == "codex-rollout"]
    assert len(rollouts) == 1
    lines = [json.loads(ln) for ln in rollouts[0].read_text(encoding="utf-8").splitlines() if ln.strip()]
    assert [ln["ordinal"] for ln in lines] == list(range(len(lines)))
    assert lines[0]["payload"]["cli_version"] == CODEX_TARGET_CLI_VERSION
    assert lines[0]["payload"]["history_mode"] == "paginated"
    assert lines[0]["payload"]["creator_user_id"] == "user-real-123"
    assert lines[0]["payload"]["creator_account_id"] == "acct-real-456"
    assert any(ln["type"] == "turn_context" for ln in lines)
    assert any(ln["type"] == "event_msg" and ln["payload"].get("type") == "user_message" for ln in lines)

    # Verify state_5.sqlite paginated + project_id + account IDs
    s5_check = sqlite3.connect(codex_home / "state_5.sqlite")
    row = s5_check.execute(
        "SELECT history_mode, project_id, creator_user_id, creator_account_id, cli_version FROM threads"
    ).fetchone()
    s5_check.close()
    assert row == ("paginated", "proj-alpha", "user-real-123", "acct-real-456", CODEX_TARGET_CLI_VERSION)

    # Verify thread_history_1.sqlite turns + items + projection_state
    h1_check = sqlite3.connect(codex_home / "thread_history_1.sqlite")
    assert h1_check.execute("SELECT COUNT(*) FROM thread_turns").fetchone()[0] == 1
    assert h1_check.execute("SELECT COUNT(*) FROM thread_items").fetchone()[0] == 2
    assert h1_check.execute("SELECT COUNT(*) FROM thread_history_projection_state").fetchone()[0] == 1
    h1_check.close()

    # Verify parse_codex_home returns ONLY our 1 real migrated session (skips mesh-*, subagent, scratch!)
    parsed = parse_codex_home(codex_home)
    assert len(parsed) == 1
    assert parsed[0].title == "Native Fidelity Test Session"

    # Verify rollback cleanly restores state_5.sqlite & thread_history_1.sqlite to 0 rows!
    rb = rollback_transaction(tx["journal_dir"])
    assert rb["ok"] is True
    assert rb["primary_restore"]["exact_match"] is True
    s5_rb = sqlite3.connect(codex_home / "state_5.sqlite")
    assert s5_rb.execute("SELECT COUNT(*) FROM threads").fetchone()[0] == 0
    s5_rb.close()


def test_antigravity_2x_five_component_roundtrip_and_active_guard(tmp_path: Path) -> None:
    ws = tmp_path / "BetaRepo"
    ws.mkdir()
    gemini_home = tmp_path / ".gemini"
    ag_root = gemini_home / "antigravity"
    ag_root.mkdir(parents=True)

    # Create Antigravity conversation_summaries.db schema
    sdb = sqlite3.connect(ag_root / "conversation_summaries.db")
    sdb.executescript(
        """
        CREATE TABLE conversation_summaries (
            conversation_id TEXT PRIMARY KEY, title TEXT, preview TEXT, step_count INTEGER,
            last_modified_time TEXT, workspace_uris TEXT, status TEXT, source TEXT,
            project_id TEXT, agent_name TEXT, parent_conversation_id TEXT, nesting_depth INTEGER,
            battle_id TEXT, winning_conversation_id TEXT, not_fully_idle INTEGER, killed INTEGER,
            last_user_input_time TEXT, last_user_input_step_index INTEGER, app_data_dir TEXT,
            raw_summary BLOB, group_id TEXT
        );
        CREATE TABLE conversations_fts (
            conversation_id TEXT, chunk_index INTEGER, chunk_first_step INTEGER, chunk_last_step INTEGER,
            last_modified_time INTEGER, step_count INTEGER, last_step_created_at INTEGER, archived INTEGER,
            user_step_byte_offsets BLOB, agent_step_byte_offsets BLOB,
            title TEXT, workspace TEXT, project TEXT, user_body TEXT, agent_body TEXT
        );
        """
    )
    # Insert poisoned NULL-summary row + killed row + subagent row + active RUNNING row
    sdb.execute(
        "INSERT INTO conversation_summaries VALUES ('mesh-poison','Bad','',0,'','[]','CASCADE_RUN_STATUS_IDLE','','','','',0,'','',0,0,'',-1,'',NULL,'')"
    )
    sdb.execute(
        "INSERT INTO conversation_summaries VALUES ('running-conv','Active','',1,'','[]','CASCADE_RUN_STATUS_RUNNING','','','','',0,'','',1,0,'',0,'',X'0801','')"
    )
    sdb.commit()
    sdb.close()

    bundle_dir = tmp_path / "bundle-ag"
    write_bundle([_sample_graph(str(ws))], out=bundle_dir, cwd=ws, target="antigravity")
    tx = apply_bundle(bundle_dir, target_root=ag_root, apply=True)

    tr_paths = [Path(w["dst"]) for w in tx["written_files"] if w["kind"] == "antigravity-transcript"]
    assert len(tr_paths) == 1
    cid = tr_paths[0].parents[2].name

    # 1. Verify conversations/<uuid>.db protobuf steps decode cleanly
    conv_db = ag_root / "conversations" / f"{cid}.db"
    assert conv_db.is_file()
    c_uv = sqlite3.connect(conv_db)
    assert c_uv.execute("PRAGMA user_version").fetchone()[0] == 1
    c_uv.close()
    turns, meta = read_antigravity_conv_db_turns(conv_db)
    assert [t["role"] for t in turns] == ["user", "assistant"]
    assert "native fidelity" in turns[0]["text"]
    assert meta["workspace"] == str(ws.resolve())

    # 2. Verify conversation_summaries.db has non-NULL raw_summary + FTS row
    sdb2 = sqlite3.connect(ag_root / "conversation_summaries.db")
    r_sum = sdb2.execute("SELECT raw_summary, project_id FROM conversation_summaries WHERE conversation_id = ?", (cid,)).fetchone()
    r_fts = sdb2.execute("SELECT title, user_body FROM conversations_fts WHERE conversation_id = ?", (cid,)).fetchone()
    sdb2.close()
    assert r_sum is not None and isinstance(r_sum[0], bytes) and len(r_sum[0]) > 20
    assert r_sum[1] != ""
    assert r_fts is not None and "native fidelity" in r_fts[1]

    # 3. Verify ~/.gemini/config/projects/<project_uuid>.json created and includes cid
    proj_files = list((gemini_home / "config" / "projects").glob("*.json"))
    assert len(proj_files) == 1
    pdoc = json.loads(proj_files[0].read_text(encoding="utf-8"))
    assert any(c.get("conversationId") == cid for c in pdoc["projectConversations"]["conversations"])

    # 4. Verify annotations/<uuid>.pbtxt created
    assert (ag_root / "annotations" / f"{cid}.pbtxt").is_file()

    # 5. Verify active-run guard refuses overwriting RUNNING conversation
    with pytest.raises(RuntimeError, match="active Antigravity conversation"):
        write_antigravity_native_conversation(
            ag_root,
            conv_id="running-conv",
            title="Should Fail",
            workspace=str(ws),
            turns=[("user", "hi", "2026-12-03T10:00:00Z")],
            now_ms=1764756000000,
        )

    # 6. Verify parse_antigravity_brain_dir reads native .db even if brain/ is deleted, and skips mesh-poison!
    import shutil

    shutil.rmtree(ag_root / "brain")
    parsed_ag = parse_antigravity_brain_dir(ag_root)
    ids = {g.source_id for g in parsed_ag}
    assert cid in ids
    assert "mesh-poison" not in ids

    # 7. Verify rollback removes conversations/<cid>.db and restores summaries db cleanly
    rb = rollback_transaction(tx["journal_dir"])
    assert rb["ok"] is True
    assert rb["primary_restore"]["exact_match"] is True
    assert not conv_db.exists()


def test_claude_desktop_real_scope_remap_and_sidechain_false(tmp_path: Path) -> None:
    ws = tmp_path / "GammaRepo"
    ws.mkdir()
    g = _sample_graph(str(ws))

    # Build Claude Code sessions -> every turn line MUST explicitly carry isSidechain: False
    cc_sessions, _ = build_native_sessions(g, cwd=ws)
    assert len(cc_sessions) == 1
    turn_recs = [rec for rec in cc_sessions[0]["records"] if rec.get("type") in {"user", "assistant"}]
    assert len(turn_recs) == 2
    assert all(rec.get("isSidechain") is False for rec in turn_recs)

    # Parser must skip isSidechain: true, mesh-*, and /.t3/scratch/
    cc_proj = tmp_path / ".claude" / "projects" / "-tmp-gamma"
    cc_proj.mkdir(parents=True)
    (cc_proj / "mesh-bad.jsonl").write_text(json.dumps({"type": "user", "message": {"role": "user", "content": "bad"}}) + "\n")
    (cc_proj / "sidechain.jsonl").write_text(
        json.dumps({"type": "user", "isSidechain": True, "cwd": str(ws), "message": {"role": "user", "content": "sub"}}) + "\n"
    )
    (cc_proj / "scratch.jsonl").write_text(
        json.dumps({"type": "user", "isSidechain": False, "cwd": "/tmp/.t3/scratch/s1", "message": {"role": "user", "content": "tmp"}}) + "\n"
    )
    (cc_proj / "real-1.jsonl").write_text(
        json.dumps({"type": "user", "isSidechain": False, "cwd": str(ws), "message": {"role": "user", "content": "real"}}) + "\n"
    )
    parsed_cc = parse_claude_code_dir(cc_proj)
    assert [x.source_id for x in parsed_cc] == ["real-1"]

    # Claude Desktop real <org>/<user> directory remap (never writes ant-did-nexus-staged when real dir exists!)
    claude_app = tmp_path / "Claude"
    real_scope = claude_app / "claude-code-sessions" / "03977648-org" / "383695e3-user"
    real_scope.mkdir(parents=True)
    cc_root = tmp_path / ".claude"
    assert discover_claude_desktop_scope_dirs(claude_app) == [real_scope]

    b_dir = tmp_path / "bundle-cd"
    write_bundle([g], out=b_dir, cwd=ws, target="claude-desktop-3p-code")
    apply_bundle(b_dir, target_root=claude_app, claude_dir=cc_root, apply=True)

    assert not (claude_app / "claude-code-sessions" / DEFAULT_3P_DEVICE_ID).exists()
    written_idxs = list(real_scope.glob("local_*.json"))
    assert len(written_idxs) == 1
    doc = json.loads(written_idxs[0].read_text(encoding="utf-8"))
    assert isinstance(doc.get("folderPlace"), dict)
    assert doc["folderPlace"].get("cwd") == str(ws.resolve())
    assert doc.get("gitAnchorsFolderRealpath") == str(ws.resolve())
    parsed_cd = parse_claude_desktop_3p_root(claude_app, claude_dir=cc_root, lanes=("code",))
    assert len(parsed_cd["code"]) == 1


def test_t3code_provider_threads_and_subagent_scratch_filtering(tmp_path: Path) -> None:
    t3_root = tmp_path / ".t3"
    ud = t3_root / "userdata"
    ud.mkdir(parents=True)
    db = sqlite3.connect(ud / "statev2.sqlite")
    db.executescript(
        """
        CREATE TABLE projection_projects (project_id TEXT PRIMARY KEY, title TEXT, workspace_root TEXT, deleted_at TEXT);
        CREATE TABLE orchestration_v2_projection_threads (thread_id TEXT PRIMARY KEY, project_id TEXT, title TEXT, updated_at TEXT, payload_json TEXT, deleted_at TEXT);
        CREATE TABLE orchestration_v2_projection_thread_messages (message_id TEXT PRIMARY KEY, thread_id TEXT, turn_id TEXT, role TEXT, payload_json TEXT, created_at TEXT, updated_at TEXT);
        CREATE TABLE orchestration_v2_projection_provider_threads (thread_id TEXT, provider_thread_id TEXT, payload_json TEXT);
        """
    )
    db.execute("INSERT INTO projection_projects VALUES ('p1', 'Repo', '/work/repo', NULL)")
    db.execute("INSERT INTO projection_projects VALUES ('p2', 'Scratch', '/Users/x/.t3/scratch/tmp1', NULL)")
    # Real top-level thread
    db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('t-real', 'p1', 'Real Thread', '2026-12-03T10:00:00Z', '{}', NULL)")
    db.execute(
        "INSERT INTO orchestration_v2_projection_provider_threads VALUES ('t-real', 'pt-1', '{\"nativeThreadRef\":{\"driver\":\"codex\",\"nativeId\":\"codex-native-uuid\"}}')"
    )
    # Subagent child thread
    db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('t-sub', 'p1', 'Subagent', '2026-12-03T10:00:01Z', '{\"lineage\":{\"parentThreadId\":\"t-real\"}}', NULL)")
    # Synthetic mesh-* and scratch threads
    db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('mesh-bad', 'p1', 'Bad', '2026-12-03T10:00:02Z', '{}', NULL)")
    db.execute("INSERT INTO orchestration_v2_projection_threads VALUES ('t-scr', 'p2', 'Scratch', '2026-12-03T10:00:03Z', '{}', NULL)")
    for tid in ("t-real", "t-sub", "mesh-bad", "t-scr"):
        db.execute("INSERT INTO orchestration_v2_projection_thread_messages VALUES (?, ?, 'turn-1', 'user', '{\"text\":\"hello\"}', '2026-12-03T10:00:00Z', '2026-12-03T10:00:00Z')", (f"m-{tid}", tid))
    db.commit()
    db.close()

    # Default (include_subagents=False): ONLY t-real!
    default_graphs = parse_t3code_source(t3_root)
    assert [g.source_id for g in default_graphs] == ["t-real"]
    assert len(default_graphs[0].metadata["provider_threads"]) == 1
    assert default_graphs[0].metadata["provider_threads"][0]["native_id"] == "codex-native-uuid"

    # Opt-in include_subagents=True: includes t-sub, STILL excludes mesh-bad and scratch!
    with_subs = parse_t3code_source(t3_root, include_subagents=True)
    assert {g.source_id for g in with_subs} == {"t-real", "t-sub"}


def test_gemini_cli_slug_resolution_and_default_purge(tmp_path: Path) -> None:
    ws = tmp_path / "DeltaProject"
    ws.mkdir()
    gem_home = tmp_path / ".gemini"
    gem_home.mkdir()
    (gem_home / "projects.json").write_text(
        json.dumps({"projects": {str(ws.resolve()): "delta-custom", "/stale/path": "default"}}),
        encoding="utf-8",
    )
    assert resolve_gemini_project_slug(gem_home, str(ws)) == "delta-custom"
    assert resolve_gemini_project_slug(gem_home, str(tmp_path / "BrandNewRepo")) == "brandnewrepo"

    b_dir = tmp_path / "bundle-gem"
    write_bundle([_sample_graph(str(ws))], out=b_dir, cwd=ws, target="gemini-cli")
    apply_bundle(b_dir, target_root=gem_home, apply=True)

    # Applied under real slug `delta-custom`, NEVER `default`, and bogus `default` purged from projects.json!
    assert not (gem_home / "tmp" / "default").exists()
    assert len(list((gem_home / "tmp" / "delta-custom" / "chats").glob("session-*.json"))) == 1
    pjson = json.loads((gem_home / "projects.json").read_text(encoding="utf-8"))
    assert "default" not in pjson["projects"].values()

    parsed_g, _ = load_any_source(gem_home)
    assert len(parsed_g) == 1
    assert parsed_g[0].workspace == str(ws.resolve())


def test_magpie_hub_url_block_detection_and_symlink_refusal(tmp_path: Path) -> None:
    fake_home = tmp_path / "home"
    (fake_home / ".magpie").mkdir(parents=True)
    hub = detect_external_mcp_hub(fake_home)
    assert hub["detected"] is True and hub["hub"] == "magpie"

    # Stage MCP with Magpie Hub URL + relative cross-harness cmd + normal stdio server
    rb = ResourceBundle(
        mcp_servers=(
            McpServerRecord(
                name="magpie-hub",
                source_harness="claude-code",
                scope="user",
                transport="http",
                url="http://127.0.0.1:8787/mcp/magpie/hub/claude-code",
                source_path="x",
            ),
            McpServerRecord(
                name="rel-cmd",
                source_harness="claude-code",
                scope="user",
                transport="stdio",
                command="./bin/local-mcp",
                source_path="x",
            ),
            McpServerRecord(
                name="good-mcp",
                source_harness="claude-code",
                scope="user",
                transport="stdio",
                command="npx",
                args=("-y", "@modelcontextprotocol/server-memory"),
                source_path="x",
            ),
        )
    )
    out_res = tmp_path / "staged"
    stage_resources_to_bundle(rb, bundle_resources_dir=out_res, target_harness="codex")
    staged_mcp = json.loads((out_res / "mcp.sanitized.json").read_text(encoding="utf-8"))
    assert list(staged_mcp["mcpServers"].keys()) == ["good-mcp"]
    rm = json.loads((out_res / "resource_manifest.json").read_text(encoding="utf-8"))
    assert len(rm["skipped_hub_managed_mcp"]) == 2

    # Symlink refusal on MCP config apply (both external hub symlink & intra-root symlink)
    ws = tmp_path / "SymRepo"
    ws.mkdir()
    b_dir = tmp_path / "bundle-sym"
    write_bundle([_sample_graph(str(ws))], out=b_dir, cwd=ws, target="claude-code", resources=rb)
    t_cc = tmp_path / "target-cc"
    t_cc.mkdir()
    ext_cfg = tmp_path / "magpie-managed-settings.json"
    ext_cfg.write_text('{"mcpServers":{}}', encoding="utf-8")
    (t_cc / "settings.json").symlink_to(ext_cfg)
    with pytest.raises((ValueError, PermissionError)):
        apply_bundle(b_dir, target_root=t_cc, include_mcp=True, apply=True)

    (t_cc / "settings.json").unlink()
    inner_cfg = t_cc / ".hub-settings.json"
    inner_cfg.write_text('{"mcpServers":{}}', encoding="utf-8")
    (t_cc / "settings.json").symlink_to(inner_cfg)
    with pytest.raises(PermissionError, match="hub-managed symlink"):
        apply_bundle(b_dir, target_root=t_cc, include_mcp=True, apply=True)


def test_t3code_excludes_settled_archived_delegated_and_scheduled_by_default(tmp_path: Path) -> None:
    """Migrate parity: T3 Code settled, archived, delegated, and scheduled fresh_session threads
    are excluded by default, while active threads stay included and opt-in flags still work."""
    from nexus_memory.discovery import discover_harnesses
    from nexus_memory.harnesses_extended import parse_t3code_source

    t3_root = tmp_path / ".t3"
    db_path = t3_root / "userdata" / "statev2.sqlite"
    db_path.parent.mkdir(parents=True)
    ws = tmp_path / "RealRepo"
    ws.mkdir()

    conn = sqlite3.connect(db_path)
    conn.executescript(
        """
        CREATE TABLE projection_projects (
            project_id TEXT PRIMARY KEY,
            title TEXT,
            workspace_root TEXT
        );
        CREATE TABLE orchestration_v2_projection_threads (
            thread_id TEXT PRIMARY KEY,
            project_id TEXT,
            title TEXT,
            created_at TEXT,
            updated_at TEXT,
            archived_at TEXT,
            deleted_at TEXT,
            payload_json TEXT
        );
        CREATE TABLE orchestration_v2_projection_messages (
            message_id TEXT PRIMARY KEY,
            thread_id TEXT,
            role TEXT,
            created_at TEXT,
            payload_json TEXT
        );
        CREATE TABLE scheduled_tasks (
            task_id TEXT PRIMARY KEY,
            thread_id TEXT,
            session_mode TEXT
        );
        """
    )
    conn.execute("INSERT INTO projection_projects VALUES ('p1', 'RealRepo', ?)", (str(ws),))
    rows = [
        ("t-active", "Active Session", None, None, json.dumps({"settledAt": None})),
        ("t-settled", "Settled Temp", None, None, json.dumps({"settledAt": "2026-12-03T12:00:00Z", "settledOverride": "settled"})),
        ("t-archived", "Archived Temp", "2026-12-03T12:00:00Z", None, json.dumps({"archivedAt": "2026-12-03T12:00:00Z"})),
        ("thread:delegated-task:abc", "Delegated Sub", None, None, json.dumps({"lineage": {"parentThreadId": "t-active"}})),
        ("t-sched", "Scheduled Digest", None, None, json.dumps({})),
    ]
    for tid, title, arch, deleted, pj in rows:
        conn.execute(
            "INSERT INTO orchestration_v2_projection_threads VALUES (?, 'p1', ?, '2026-12-01T00:00:00Z', '2026-12-04T00:00:00Z', ?, ?, ?)",
            (tid, title, arch, deleted, pj),
        )
        conn.execute(
            "INSERT INTO orchestration_v2_projection_messages VALUES (?, ?, 'user', '2026-12-04T00:00:00Z', ?)",
            (f"m-{tid}", tid, json.dumps({"text": f"hello {tid}"})),
        )
    conn.execute("INSERT INTO scheduled_tasks VALUES ('st1', 't-sched', 'fresh_session')")
    conn.commit()
    conn.close()

    default_graphs = parse_t3code_source(db_path)
    assert [g.source_id for g in default_graphs] == ["t-active"]

    with_settled = parse_t3code_source(db_path, include_settled=True)
    assert {g.source_id for g in with_settled} == {"t-active", "t-settled", "t-sched"}

    with_all = parse_t3code_source(db_path, include_subagents=True, include_settled=True, include_archived=True)
    assert len(with_all) == 5

    disc = discover_harnesses(home=tmp_path)
    t3_entry = next(h for h in disc["harnesses"] if h["id"] == "t3code")
    assert t3_entry["session_file_count"] == 1
    assert t3_entry["subagent_count"] == 1

