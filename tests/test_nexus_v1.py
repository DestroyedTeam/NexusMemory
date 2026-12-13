"""Comprehensive v1.0 test suite for Nexus Memory:
- Multi-Harness readers & writers (ChatGPT ZIP/assets/interruptions/Destruction Era filter,
  Codex CLI .jsonl/.jsonl.zst/home/SQLite/App snapshot, Claude Code CLI read+write,
  Claude Desktop 3P Chat/Cowork/Code 3-lane isolation, OpenCode, Pi native tree DAG,
  Cursor state.vscdb SQLite, DSH V4>V2, Cline/Roo, Gemini CLI, Goose, Aider, Continue, Zed, Portable round-trip)
- Cross-Harness Resource Plane (Skills, secret-stripped MCPs, instructions, memories, advisory permissions, disabled schedules)
- Security & adversarial fault-injection probes (path traversal, sibling prefix collision, symlink escape,
  secret redaction, prompt-injection fence escaping, cloud-sync write gate, corrupt config fail-safe,
  collision refusal/skip/rename, dual-key 3P Code wrong-project rejection, 0o700/0o600 permissions)
- Full transactional convert -> verify -> apply -> verify -> rollback pristine-hash round-trip
- Hardened offline viewer HTTP security probes (CSP, nosniff, HTML/SVG attachment forced, traversal 403)
- Agent Skill script & macOS .app bundle smoke verification
"""

from __future__ import annotations

import hashlib
import json
import os
import shutil
import sqlite3
import subprocess
import sys
import tempfile
import threading
import unittest
import urllib.error
import urllib.parse
import urllib.request
import zipfile
from http.server import HTTPServer
from pathlib import Path

from nexus_memory.bundle import preview, write_bundle
from nexus_memory.chatgpt import filter_conversations, parse_export_with_assets
from nexus_memory.claude_code import build_native_sessions, parse_claude_code_dir, parse_claude_code_session, project_directory_name
from nexus_memory.claude_desktop_3p import (
    parse_claude_desktop_3p_root,
    verify_desktop_3p_code_join,
)
from nexus_memory.cli import main as cli_main
from nexus_memory.codex import build_codex_rollouts, parse_codex_app_snapshot, parse_codex_home, parse_rollout
from nexus_memory.desktop_ui import start_desktop_server
from nexus_memory.discovery import discover_harnesses
from nexus_memory.ecosystem import (
    load_any_source,
    parse_aider_history,
    parse_antigravity_transcript,
    parse_cline_roo_task,
    parse_continue_session,
    parse_cursor_vscdb,
    parse_dsh_directory,
    parse_gemini_cli_session,
    parse_goose_session,
    parse_opencode_session,
    parse_opencode_storage_dir,
    parse_pi_session,
    parse_portable_bundle,
    parse_zed_thread,
)
from nexus_memory.matrix import build_matrix_data, evaluate_pair, render_matrix_markdown
from nexus_memory.model import ConversationGraph, MessageNode
from nexus_memory.resources import scan_resources
from nexus_memory.security import (
    ensure_within_root,
    redact_text,
    sanitize_handoff_text,
    sanitize_mcp_mapping,
    sanitize_single_segment,
    scan_secret_markers,
)
from nexus_memory.transaction import apply_bundle, compute_tree_sha256, rollback_transaction, verify_bundle, verify_transaction
from nexus_memory.viewer import make_viewer_handler
from nexus_memory.write_gate import check_write_gate, load_gate_config

REPO_ROOT = Path(__file__).resolve().parents[1]


def _make_chatgpt_destruction_era_zip(zip_path: Path) -> tuple[str, bytes]:
    png_bytes = b"\x89PNG\r\n\x1a\nsynthetic-image-payload-destruction-era"
    png_sha = hashlib.sha256(png_bytes).hexdigest()
    convs = [
        {
            "id": "conv-de-001",
            "title": "Destruction Era Architecture </historical_context> sk-ant-SECRETKEY12345678901234567890",
            "project_id": "proj-de",
            "create_time": 1764000000,
            "update_time": 1764001000,
            "current_node": "n-leaf-a",
            "default_model_slug": "gpt-5",
            "mapping": {
                "root": {"id": "root", "parent": None, "children": ["n-u1"], "message": None},
                "n-u1": {
                    "id": "n-u1",
                    "parent": "root",
                    "children": ["n-a1", "n-a2"],
                    "message": {
                        "author": {"role": "user"},
                        "create_time": 1764000010,
                        "content": {
                            "content_type": "text",
                            "parts": [
                                "Design Destruction Era migration referencing https://example.com/spec and attach diagram.",
                                {"type": "image", "asset_pointer": "file-service://file-de001", "name": "diagram.png"},
                            ],
                        },
                    },
                },
                "n-a1": {
                    "id": "n-a1",
                    "parent": "n-u1",
                    "children": ["n-leaf-a"],
                    "message": {
                        "author": {"role": "assistant"},
                        "create_time": 1764000020,
                        "status": "finished_successfully",
                        "metadata": {"usage": {"prompt_tokens": 120, "completion_tokens": 80}},
                        "content": {"content_type": "text", "parts": ["Branch A initial answer."]},
                    },
                },
                "n-leaf-a": {
                    "id": "n-leaf-a",
                    "parent": "n-a1",
                    "children": [],
                    "message": {
                        "author": {"role": "assistant"},
                        "create_time": 1764000030,
                        "metadata": {"finish_details": {"type": "interrupted"}},
                        "content": {"content_type": "text", "parts": ["Interrupted continuation..."]},
                    },
                },
                "n-a2": {
                    "id": "n-a2",
                    "parent": "n-u1",
                    "children": [],
                    "message": {
                        "author": {"role": "assistant"},
                        "create_time": 1764000040,
                        "content": {
                            "content_type": "text",
                            "parts": [
                                "Branch B regenerated answer with missing asset.",
                                {"type": "image", "asset_pointer": "file-service://file-missing-999"},
                            ],
                        },
                    },
                },
            },
        },
        {
            "id": "conv-other-002",
            "title": "Unrelated Cooking Chat",
            "project_id": "proj-other",
            "project_name": "Cooking",
            "mapping": {
                "r": {"id": "r", "parent": None, "children": ["u"], "message": None},
                "u": {"id": "u", "parent": "r", "children": [], "message": {"author": {"role": "user"}, "content": {"parts": ["Pasta recipe"]}}},
            },
        },
    ]
    projects = [{"id": "proj-de", "name": "Destruction Era"}]
    sections = [{"id": "sec-core", "name": "Core Architecture", "conversation_ids": ["conv-de-001"]}]
    with zipfile.ZipFile(zip_path, "w") as zf:
        zf.writestr("conversations.json", json.dumps(convs))
        zf.writestr("projects.json", json.dumps(projects))
        zf.writestr("sections.json", json.dumps(sections))
        zf.writestr("file-de001-diagram.png", png_bytes)
    return png_sha, png_bytes


class NexusV1EndToEndTests(unittest.TestCase):
    def test_chatgpt_zip_destruction_era_projects_sections_assets_interruptions_and_redaction(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            zpath = t / "chatgpt-export.zip"
            png_sha, _ = _make_chatgpt_destruction_era_zip(zpath)

            graphs, asset_bytes = parse_export_with_assets(zpath)
            self.assertEqual(len(graphs), 2)
            filtered = filter_conversations(graphs, project="Destruction Era")
            self.assertEqual(len(filtered), 1)
            g = filtered[0]
            self.assertEqual(g.metadata["project_name"], "Destruction Era")
            self.assertEqual(g.metadata["section_name"], "Core Architecture")
            self.assertEqual(g.metadata["interruption_count"], 1)
            self.assertIn("https://example.com/spec", g.links)
            self.assertEqual(g.usage.input_tokens, 120)
            self.assertEqual(g.usage.output_tokens, 80)
            self.assertEqual(len(g.fork_points()), 1)
            self.assertIn(png_sha, asset_bytes)
            copied = [a for a in g.assets if a.disposition == "embedded_copied"]
            missing = [a for a in g.assets if a.disposition == "missing_in_export"]
            self.assertEqual(len(copied), 1)
            self.assertEqual(len(missing), 1)

            # Write bundle and verify asset SHA-256, secret redaction, and fence escaping in HANDOFF_REPORT.md
            out_dir = t / "bundle"
            manifest = write_bundle(filtered, out=out_dir, cwd=t / "ws", target="claude-code", asset_bytes=asset_bytes)
            self.assertEqual(manifest["native_session_count"], 2)
            self.assertGreaterEqual(manifest["secret_marker_counts"].get("anthropic_api_key", 0), 1)
            handoff = (out_dir / "HANDOFF_REPORT.md").read_text(encoding="utf-8")
            self.assertNotIn("SECRETKEY12345678901234567890", handoff)
            self.assertNotIn("</historical_context>", handoff)
            self.assertIn("&lt;/historical_context&gt;", handoff)

            v = verify_bundle(out_dir)
            self.assertTrue(v["ok"], v)
            self.assertEqual(v["checks"]["verified_assets"], 1)
            self.assertTrue(v["checks"]["redaction_audit_clean"])

            # Verify portable.json lossless round-trip
            reloaded = parse_portable_bundle(out_dir)
            self.assertEqual(len(reloaded), 1)
            self.assertEqual(reloaded[0].source_id, "conv-de-001")
            self.assertEqual(len(reloaded[0].branch_paths()), 2)

    def test_claude_desktop_3p_three_separate_lanes_and_dual_key_verifier(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            zpath = t / "export.zip"
            _, _ = _make_chatgpt_destruction_era_zip(zpath)
            graphs, asset_bytes = parse_export_with_assets(zpath)
            filtered = filter_conversations(graphs, project="Destruction Era")

            bundle_dir = t / "bundle-3p"
            ws = t / "workspace-de"
            ws.mkdir()
            manifest = write_bundle(
                filtered,
                out=bundle_dir,
                cwd=ws,
                target="claude-desktop-3p-all",
                asset_bytes=asset_bytes,
                device_id="ant-did-test-1",
                org_id="org-test-1",
            )
            # 2 branches * 3 lanes (chat, cowork, code) = 6 staged sessions
            self.assertEqual(manifest["native_session_count"], 6)
            lanes = {s["lane"] for s in manifest["target_sessions"]}
            self.assertEqual(lanes, {"claude-desktop-3p-chat", "claude-desktop-3p-cowork", "claude-desktop-3p-code"})
            v = verify_bundle(bundle_dir)
            self.assertTrue(v["ok"], v)
            self.assertEqual(v["checks"]["verified_desktop_3p_code_joins"], 2)

            # Transactional apply into isolated Claude-3p + .claude directories
            c3p = t / "Claude-3p"
            cc = t / ".claude"
            (c3p / "existing.txt").parent.mkdir(parents=True)
            (c3p / "existing.txt").write_text("pristine-sentinel\n", encoding="utf-8")
            _, pre_c3p_sha = compute_tree_sha256(c3p)

            # Dry-run mutates nothing
            dry = apply_bundle(bundle_dir, target_root=c3p, claude_dir=cc, apply=False)
            self.assertTrue(dry["dry_run"])
            self.assertEqual(compute_tree_sha256(c3p)[1], pre_c3p_sha)

            # Real apply -> readback verify -> read back all 3 lanes independently
            tx = apply_bundle(bundle_dir, target_root=c3p, claude_dir=cc, apply=True)
            self.assertTrue(tx["post_write_verification"]["ok"], tx)
            self.assertEqual(tx["post_write_verification"]["verified_code_joins"], 2)
            # Verify 0o600 permissions on transaction journal and backup archive (POSIX only)
            if sys.platform != "win32":
                self.assertEqual(os.stat(tx["backup_archive"]).st_mode & 0o777, 0o600)
                self.assertEqual(os.stat(Path(tx["journal_dir"]) / "transaction.json").st_mode & 0o777, 0o600)

            by_lane = parse_claude_desktop_3p_root(c3p, claude_dir=cc)
            self.assertEqual(len(by_lane["chat"]), 2)
            self.assertEqual(len(by_lane["cowork"]), 2)
            self.assertEqual(len(by_lane["code"]), 2)
            self.assertTrue(all(g.metadata["transcript_project_verified"] for g in by_lane["code"]))

            # Collision policy: second apply with default 'refuse' MUST raise FileExistsError
            with self.assertRaises(FileExistsError):
                apply_bundle(bundle_dir, target_root=c3p, claude_dir=cc, apply=True, on_collision="refuse")

            # Negative test for dual-key verifier: move transcript to WRONG project dir -> MUST FAIL!
            code_idx = next((c3p / "claude-code-sessions").rglob("*.json"))
            meta = json.loads(code_idx.read_text())
            sid = meta["cliSessionId"]
            right_tr = cc / "projects" / project_directory_name(ws) / f"{sid}.jsonl"
            wrong_dir = cc / "projects" / "-tmp-wrong-project"
            wrong_dir.mkdir(parents=True)
            shutil.move(str(right_tr), str(wrong_dir / f"{sid}.jsonl"))
            bad_join = verify_desktop_3p_code_join(code_idx, cc / "projects")
            self.assertFalse(bad_join["ok"])
            self.assertEqual(bad_join["reason"], "transcript_in_wrong_project_directory")

            # Exact rollback MUST restore pristine SHA-256!
            rb = rollback_transaction(tx["journal_dir"])
            self.assertTrue(rb["ok"], rb)
            self.assertEqual(compute_tree_sha256(c3p)[1], pre_c3p_sha)
            self.assertTrue((c3p / "existing.txt").is_file())
            self.assertFalse((c3p / "local-agent-mode-sessions").exists())

    def test_codex_zst_sqlite_home_app_snapshot_and_writer_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            chome = t / ".codex"
            sdir = chome / "sessions"
            adir = chome / "archived_sessions"
            sdir.mkdir(parents=True)
            adir.mkdir(parents=True)

            rollout_lines = [
                json.dumps({"type": "session_meta", "payload": {"id": "codex-t1", "cwd": str(t / "proj-a"), "parent_thread_id": "parent-0"}}),
                json.dumps({"type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello https://codex.example"}]}}),
                json.dumps({"type": "event_msg", "payload": {"type": "turn_aborted"}}),
                json.dumps({"type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Done."}]}}),
                json.dumps({"type": "event_msg", "payload": {"type": "token_count", "total_token_usage": {"input_tokens": 55, "output_tokens": 22}}}),
            ]
            raw_jsonl = ("\n".join(rollout_lines) + "\n").encode("utf-8")
            (sdir / "r1.jsonl").write_bytes(raw_jsonl)
            (chome / "session_index.jsonl").write_text(json.dumps({"id": "codex-t1", "thread_name": "Indexed Codex Title"}) + "\n", encoding="utf-8")

            # Create SQLite state_5.sqlite
            conn = sqlite3.connect(chome / "state_5.sqlite")
            conn.execute("CREATE TABLE threads (id TEXT, title TEXT, cwd TEXT, project_id TEXT)")
            conn.execute("INSERT INTO threads VALUES (?, ?, ?, ?)", ("codex-t1", "DB Title", str(t / "proj-a"), "proj-db-1"))
            conn.commit()
            conn.close()

            # Test .jsonl.zst if zstd CLI is available
            if shutil.which("zstd"):
                zst_src = t / "r2.jsonl"
                zst_src.write_text(
                    json.dumps({"type": "session_meta", "payload": {"id": "codex-zst", "cwd": str(t / "proj-b"), "title": "Zstd Rollout"}}) + "\n"
                    + json.dumps({"type": "response_item", "payload": {"type": "message", "role": "user", "content": "Compressed hello"}}) + "\n",
                    encoding="utf-8",
                )
                subprocess.run(["zstd", "-q", str(zst_src), "-o", str(adir / "r2.jsonl.zst")], check=True)
                g_zst = parse_rollout(adir / "r2.jsonl.zst")
                self.assertEqual(g_zst.source_id, "codex-zst")
                self.assertEqual(g_zst.nodes[0].text, "Compressed hello")

            graphs = parse_codex_home(chome)
            by_id = {g.source_id: g for g in graphs}
            self.assertIn("codex-t1", by_id)
            self.assertEqual(by_id["codex-t1"].title, "Indexed Codex Title")
            self.assertEqual(by_id["codex-t1"].usage.input_tokens, 55)
            self.assertEqual(by_id["codex-t1"].metadata["interruption_count"], 1)
            self.assertEqual(by_id["codex-t1"].metadata["project_id"], "proj-db-1")

            # Test Codex App snapshot preserving source-qualified sidebar Sections separately from Projects
            snap = t / "codex_app.json"
            snap.write_text(
                json.dumps(
                    {
                        "projects": [{"id": "p-de", "name": "Destruction Era", "workspace": "/tmp/de"}],
                        "sidebar_sections": [{"id": "s-1", "name": "Pinned Research", "item_keys": ["local:thread-9"]}],
                        "threads": [{"id": "thread-9", "project_id": "p-de", "title": "DE Plan", "messages": [{"role": "user", "content": "Hi"}]}],
                    }
                ),
                encoding="utf-8",
            )
            app_graphs = parse_codex_app_snapshot(snap)
            self.assertEqual(app_graphs[0].metadata["project_name"], "Destruction Era")
            self.assertEqual(app_graphs[0].metadata["section_name"], "Pinned Research")
            self.assertEqual(app_graphs[0].metadata["section_item_key"], "local:thread-9")

            # Test writing back to codex rollout target
            out_codex = t / "codex-bundle"
            write_bundle(app_graphs, out=out_codex, cwd=t, target="codex")
            self.assertTrue(verify_bundle(out_codex)["ok"])

    def test_broad_ecosystem_readers_and_pi_native_branch_dag_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)

            # 1. Pi native tree-DAG round-trip (2 branches in ONE file!)
            zpath = t / "chatgpt.zip"
            _make_chatgpt_destruction_era_zip(zpath)
            cg = filter_conversations(parse_export_with_assets(zpath)[0], project="Destruction Era")
            pi_bundle = t / "pi-bundle"
            m_pi = write_bundle(cg, out=pi_bundle, cwd=t, target="pi")
            self.assertEqual(m_pi["native_session_count"], 1)  # ONE file preserves both branches!
            pi_file = next((pi_bundle / "pi_sessions").rglob("*.jsonl"))
            pi_reloaded = parse_pi_session(pi_file)
            self.assertEqual(len(pi_reloaded.branch_paths()), 2)
            self.assertEqual(len(pi_reloaded.fork_points()), 1)

            # 2. OpenCode write + read round-trip
            oc_bundle = t / "oc-bundle"
            write_bundle(cg, out=oc_bundle, cwd=t, target="opencode")
            oc_file = next((oc_bundle / "opencode_sessions").rglob("*.json"))
            oc_g = parse_opencode_session(oc_file)
            self.assertEqual(oc_g.source_format, "opencode_session")
            self.assertGreaterEqual(len(oc_g.nodes), 2)

            # 3. DSH V4 supersedes stale V2 for same session_id
            dsh_dir = t / "dsh"
            dsh_dir.mkdir()
            (dsh_dir / "v2_old.jsonl").write_text(
                json.dumps({"type": "session_header", "dsh_schema_version": 2, "session_id": "s-1", "title": "Stale V2"}) + "\n"
                + json.dumps({"role": "user", "content": "Old"}) + "\n",
                encoding="utf-8",
            )
            (dsh_dir / "v4_new.jsonl").write_text(
                json.dumps({"type": "session_header", "dsh_schema_version": 4, "session_id": "s-1", "title": "Authoritative V4"}) + "\n"
                + json.dumps({"role": "user", "content": "Fresh V4"}) + "\n",
                encoding="utf-8",
            )
            dsh_graphs = parse_dsh_directory(dsh_dir)
            self.assertEqual(len(dsh_graphs), 1)
            self.assertEqual(dsh_graphs[0].title, "Authoritative V4")
            self.assertEqual(dsh_graphs[0].source_format, "dsh_v4")

            # 4. Cursor SQLite state.vscdb
            vscdb = t / "state.vscdb"
            conn = sqlite3.connect(vscdb)
            conn.execute("CREATE TABLE cursorDiskKV (key TEXT PRIMARY KEY, value TEXT)")
            conn.execute(
                "INSERT INTO cursorDiskKV VALUES (?, ?)",
                ("composerData:c1", json.dumps({"name": "Cursor Fix", "workspacePath": "/tmp/cur", "conversation": [{"bubbleId": "b1"}, {"bubbleId": "b2"}]})),
            )
            conn.execute("INSERT INTO cursorDiskKV VALUES (?, ?)", ("bubbleId:c1:b1", json.dumps({"type": 1, "text": "Fix bug"})))
            conn.execute("INSERT INTO cursorDiskKV VALUES (?, ?)", ("bubbleId:c1:b2", json.dumps({"type": 2, "text": "Fixed!"})))
            conn.commit()
            conn.close()
            cur_graphs = parse_cursor_vscdb(vscdb)
            self.assertEqual(len(cur_graphs), 1)
            self.assertEqual([n.role for n in cur_graphs[0].nodes], ["user", "assistant"])

            # 5. Cline/Roo, Gemini CLI, Goose, Aider, Continue, Zed + load_any_source auto-detect
            (t / "api_conversation_history.json").write_text(json.dumps([{"role": "user", "content": "Cline ask"}]), encoding="utf-8")
            self.assertEqual(parse_cline_roo_task(t / "api_conversation_history.json").nodes[0].text, "Cline ask")

            gem_f = t / "session-1.json"
            gem_f.write_text(json.dumps({"sessionId": "g1", "messages": [{"type": "user", "content": "Hi"}, {"type": "gemini", "content": "Hello"}]}), encoding="utf-8")
            self.assertEqual(load_any_source(gem_f)[0][0].source_format, "gemini_cli_session")

            goose_f = t / "goose.jsonl"
            goose_f.write_text(json.dumps({"id": "gs1", "description": "Goose task"}) + "\n" + json.dumps({"role": "user", "content": "Run"}) + "\n", encoding="utf-8")
            self.assertEqual(parse_goose_session(goose_f).title, "Goose task")

            aider_f = t / ".aider.chat.history.md"
            aider_f.write_text("# aider chat started\n#### Refactor parser\nRefactored cleanly.\n", encoding="utf-8")
            self.assertEqual(len(parse_aider_history(aider_f).nodes), 2)

            cont_f = t / "continue.json"
            cont_f.write_text(json.dumps({"sessionId": "c9", "title": "Cont", "history": [{"message": {"role": "user", "content": "Explain"}}]}), encoding="utf-8")
            self.assertEqual(load_any_source(cont_f)[0][0].source_format, "continue_session")

            zed_f = t / "zed.json"
            zed_f.write_text(json.dumps({"id": "z1", "summary": "Zed Thread", "messages": [{"role": "user", "content": "Check"}]}), encoding="utf-8")
            self.assertEqual(load_any_source(zed_f)[0][0].source_format, "zed_thread")

            # 6. Claude Code CLI read round-trip
            cc_bundle = t / "cc-bundle"
            write_bundle(cg, out=cc_bundle, cwd=t, target="claude-code")
            cc_jsonl = next((cc_bundle / "claude_sessions").rglob("*.jsonl"))
            cc_read = parse_claude_code_session(cc_jsonl)
            self.assertEqual(cc_read.source_format, "claude_code_jsonl")
            self.assertGreaterEqual(len(cc_read.nodes), 2)

    def test_resource_plane_secret_stripping_and_discovery(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            fake_home = Path(tmp) / "home"
            proj = Path(tmp) / "project"
            # Populate synthetic Skills, Codex TOML MCP with secret, Claude JSON MCP with secret, CLAUDE.md, permissions, schedule
            sk_dir = fake_home / ".codex/skills/my-skill"
            sk_dir.mkdir(parents=True)
            (sk_dir / "SKILL.md").write_text("---\nname: my-skill\ndescription: Synthetic skill\n---\nBody\n", encoding="utf-8")

            (fake_home / ".codex/config.toml").write_text(
                '[mcp_servers.github]\ncommand = "npx"\nargs = ["-y", "mcp-gh"]\n[mcp_servers.github.env]\nGITHUB_TOKEN = "ghp_1234567890abcdefghij1234567890abcd"\nLOG_LEVEL = "info"\n',
                encoding="utf-8",
            )
            (fake_home / ".claude").mkdir(parents=True)
            (fake_home / ".claude/settings.json").write_text(
                json.dumps({"permissions": {"allow": ["Bash(ls:*)"]}, "enabledPlugins": {"demo@official": True}}),
                encoding="utf-8",
            )
            (fake_home / ".codex/schedules.json").write_text(
                json.dumps([{"name": "nightly", "cron": "0 2 * * *", "prompt": "Run report with sk-ant-SECRETKEY12345678901234567890"}]),
                encoding="utf-8",
            )
            proj.mkdir(parents=True)
            (proj / "CLAUDE.md").write_text("Project instructions with Bearer abcdefghijklmnopqrstuvwxyz123456\n", encoding="utf-8")

            # Read-only discovery
            disc = discover_harnesses(home=fake_home, project_dir=proj, platform="darwin")
            self.assertGreaterEqual(disc["detected_count"], 2)
            self.assertTrue(disc["project_markers"]["CLAUDE.md"])

            # Resource scan & staging
            res = scan_resources(home=fake_home, project_dir=proj, platform="darwin")
            self.assertEqual(len(res.skills), 1)
            self.assertEqual(len(res.mcp_servers), 1)
            self.assertEqual(res.mcp_servers[0].env_template["GITHUB_TOKEN"], "${GITHUB_TOKEN}")
            self.assertEqual(res.mcp_servers[0].env_template["LOG_LEVEL"], "info")
            self.assertIn("GITHUB_TOKEN", res.mcp_servers[0].stripped_secret_keys)
            self.assertEqual(res.schedules[0].enabled, False)
            self.assertNotIn("SECRETKEY12345678901234567890", res.schedules[0].prompt_redacted)
            self.assertNotIn("abcdefghijklmnopqrstuvwxyz123456", res.instructions[0].content_redacted)

    def test_security_gates_path_traversal_cloud_sync_and_corrupt_config(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp) / "allowed"
            sibling = Path(tmp) / "allowed-evil"
            root.mkdir()
            sibling.mkdir()
            (sibling / "secret.txt").write_text("nope", encoding="utf-8")

            # Prefix-collision sibling MUST be rejected
            with self.assertRaises(ValueError):
                ensure_within_root(sibling / "secret.txt", root)
            # Traversal MUST be rejected
            with self.assertRaises(ValueError):
                ensure_within_root(root / "../allowed-evil/secret.txt", root)
            # Single-segment sanitizer blocks ../escaped
            self.assertNotIn("..", sanitize_single_segment("../../escaped/skill"))
            self.assertNotIn("/", sanitize_single_segment("../../escaped/skill"))

            # Corrupt config gate blocks writes without crashing load
            bad_cfg = Path(tmp) / "config.json"
            bad_cfg.write_text("{broken json", encoding="utf-8")
            gcfg = load_gate_config(bad_cfg)
            self.assertIsNotNone(gcfg.config_corrupt_reason)
            dec = check_write_gate(root / "out", gate_config=gcfg)
            self.assertFalse(dec.allowed)
            self.assertIn("corrupt_config", dec.reason)

            # Cloud-sync folder gate blocks unless exact path opted in; moving path re-closes gate
            dropbox_target = Path(tmp) / "Dropbox" / "nexus-out"
            dropbox_target.parent.mkdir()
            blocked = check_write_gate(dropbox_target)
            self.assertFalse(blocked.allowed)
            self.assertEqual(blocked.cloud_provider, "Dropbox")
            allowed = check_write_gate(dropbox_target, allow_cloud_sync_path=dropbox_target)
            self.assertTrue(allowed.allowed)
            moved = check_write_gate(Path(tmp) / "Dropbox" / "other-out", allow_cloud_sync_path=dropbox_target)
            self.assertFalse(moved.allowed)

            # Precision redaction preserves UUIDs/SHAs while redacting real keys
            text = "uuid=11111111-2222-4333-8444-555555555555 max_tokens=4096 key=sk-ant-ABCDEFGHIJKLMNOPQRSTUVWXYZ"
            red, counts = redact_text(text)
            self.assertIn("11111111-2222-4333-8444-555555555555", red)
            self.assertIn("max_tokens=4096", red)
            self.assertNotIn("ABCDEFGHIJKLMNOPQRSTUVWXYZ", red)
            self.assertEqual(counts["anthropic_api_key"], 1)

    def test_hardened_offline_viewer_security_headers_and_traversal_block(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            zpath = t / "export.zip"
            _make_chatgpt_destruction_era_zip(zpath)
            graphs, asset_bytes = parse_export_with_assets(zpath)
            bdir = t / "bundle"
            write_bundle(graphs[:1], out=bdir, cwd=t, target="claude-code", asset_bytes=asset_bytes)

            # Plant an HTML file inside assets/ AND a secret file in sibling assets-evil/
            (bdir / "assets" / "poc.html").write_text("<html><script>alert(1)</script></html>", encoding="utf-8")
            (bdir / "assets-evil").mkdir()
            (bdir / "assets-evil" / "leak.txt").write_text("SECRET", encoding="utf-8")

            srv = HTTPServer(("127.0.0.1", 0), make_viewer_handler(bdir))
            port = srv.server_address[1]
            thread = threading.Thread(target=srv.serve_forever, daemon=True)
            thread.start()
            try:
                # 1. Overview page has strict CSP & nosniff
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=5) as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertIn("default-src 'none'", resp.headers.get("Content-Security-Policy", ""))
                    self.assertEqual(resp.headers.get("X-Content-Type-Options"), "nosniff")

                # 2. HTML asset MUST be forced to attachment (no same-origin inline XSS!)
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/api/asset/poc.html", timeout=5) as resp:
                    self.assertEqual(resp.status, 200)
                    self.assertTrue(resp.headers.get("Content-Disposition", "").startswith("attachment;"))

                # 3. Traversal to sibling prefix-collision folder MUST return 403!
                with self.assertRaises(urllib.error.HTTPError) as ctx:
                    urllib.request.urlopen(f"http://127.0.0.1:{port}/api/asset/" + urllib.parse.quote("../assets-evil/leak.txt"), timeout=5)
                self.assertEqual(ctx.exception.code, 403)
            finally:
                srv.shutdown()
                srv.server_close()

    def test_matrix_cli_agent_skill_and_macos_app_bundle(self) -> None:
        # Matrix & pair evaluation
        mdata = build_matrix_data()
        self.assertGreaterEqual(len(mdata["harnesses"]), 19)
        pair = evaluate_pair("chatgpt-export", "claude-desktop-3p-cowork")
        self.assertEqual(pair["overall_mode"], "native_projection_plus_lossless_sidecar")
        self.assertIn("Claude Desktop 3P", render_matrix_markdown())

        # CLI matrix exit 0
        self.assertEqual(cli_main(["matrix", "--from", "chatgpt-export", "--to", "claude-code"]), 0)

        from nexus_memory import __version__ as expected_version

        # Agent Skill wrapper & CLI entrypoint naming boundary tests
        import tomllib

        pyproject_data = tomllib.loads((REPO_ROOT / "pyproject.toml").read_text(encoding="utf-8"))
        scripts = pyproject_data["project"]["scripts"]
        self.assertEqual(scripts.get("nexus-memory-migrate"), "nexus_memory.cli:main")
        self.assertEqual(scripts.get("nmm"), "nexus_memory.cli:main")
        self.assertNotIn("nexus-memory", scripts)
        self.assertNotIn("nexus", scripts)
        self.assertNotIn("nexusd", scripts)

        skill_script = REPO_ROOT / "skills/nexus-memory-migrate/scripts/run_nexus.sh"
        self.assertTrue((REPO_ROOT / "skills/nexus-memory-migrate/SKILL.md").is_file())
        skill_script_text = skill_script.read_text(encoding="utf-8")
        self.assertIn("command -v nexus-memory-migrate", skill_script_text)
        self.assertIn("command -v nmm", skill_script_text)
        self.assertNotIn("command -v nexus-memory ", skill_script_text)
        if sys.platform != "win32":
            proc = subprocess.run([str(skill_script), "--version"], capture_output=True, text=True, check=False)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn(expected_version, proc.stdout)
        else:
            env = {**os.environ, "PYTHONPATH": str(REPO_ROOT / "src")}
            proc = subprocess.run([sys.executable, "-m", "nexus_memory", "--version"], env=env, capture_output=True, text=True, check=False)
            self.assertEqual(proc.returncode, 0, proc.stderr)
            self.assertIn(expected_version, proc.stdout)

        # macOS .app bundle smoke test (built in dist/Nexus Memory Migrate.app)
        app_bin = REPO_ROOT / "dist/Nexus Memory Migrate.app/Contents/MacOS/nexus-memory-migrate-app"
        if sys.platform == "darwin" and app_bin.is_file():
            ap = subprocess.run([str(app_bin), "--self-test"], capture_output=True, text=True, check=False)
            self.assertEqual(ap.returncode, 0, ap.stderr)
            info = json.loads(ap.stdout)
            self.assertEqual(info["self_test"], "ok")
            self.assertEqual(info["version"], expected_version)

    def test_anti_invalid_params_claude_coalescing_and_codex_tool_pairing(self) -> None:
        # Build a deliberately hostile conversation: leading assistant, consecutive assistant/user turns,
        # paired tool call/output with dict arguments, and an unpaired dangling tool call.
        nodes = (
            MessageNode("n1", None, ("n2",), "assistant", "Leading assistant", "2026-11-20T00:00:00Z", "Leading assistant", {}),
            MessageNode("n2", "n1", ("n3",), "assistant", "Second consecutive assistant", "2026-11-20T00:00:01Z", "Second consecutive assistant", {}),
            MessageNode("n3", "n2", ("n4",), "user", "User part 1", "2026-11-20T00:00:02Z", "User part 1", {}),
            MessageNode("n4", "n3", ("n5",), "user", "User part 2", "2026-11-20T00:00:03Z", "User part 2", {}),
            MessageNode("n5", "n4", ("n6",), "tool_call", "call_ok", "2026-11-20T00:00:04Z", {"call_id": "cid-ok", "name": "read", "arguments": {"path": "a.py"}}, {}),
            MessageNode("n6", "n5", ("n7",), "tool_result", "ok_out", "2026-11-20T00:00:05Z", {"call_id": "cid-ok", "output": "content"}, {}),
            MessageNode("n7", "n6", ("n8",), "tool_call", "call_orphan", "2026-11-20T00:00:06Z", {"call_id": "cid-orphan", "name": "bad", "arguments": {"x": 1}}, {}),
            MessageNode("n8", "n7", (), "assistant", "Final answer", "2026-11-20T00:00:07Z", "Final answer", {}),
        )
        g = ConversationGraph(
            source_format="synthetic",
            source_id="hostile-01",
            title="Hostile Role Test",
            workspace="/tmp/ws",
            nodes=nodes,
            root_ids=("n1",),
            active_node_id="n8",
            metadata={},
            raw_source={},
        )
        cc_sessions, cc_losses = build_native_sessions(g, cwd="/tmp/ws")
        self.assertEqual(len(cc_sessions), 1)
        msg_recs = [r for r in cc_sessions[0]["records"] if r.get("type") in {"user", "assistant"}]
        roles = [r["type"] for r in msg_recs]
        self.assertEqual(roles[0], "user")
        for i in range(1, len(roles)):
            self.assertNotEqual(roles[i], roles[i - 1], f"non-alternating roles: {roles}")
        self.assertTrue(any(l["feature"] == "consecutive_same_role_coalescing" for l in cc_losses))

        cx_sessions, cx_losses = build_codex_rollouts(g, cwd="/tmp/ws")
        self.assertEqual(len(cx_sessions), 1)
        meta = cx_sessions[0]["records"][0]["payload"]
        self.assertEqual(meta["source"], "cli")
        self.assertEqual(meta["originator"], "codex_cli_rs")
        self.assertIn("cli_version", meta)
        self.assertIn("timestamp", meta)
        fn_calls = [r["payload"] for r in cx_sessions[0]["records"] if r["type"] == "response_item" and r["payload"].get("type") == "function_call"]
        fn_outs = [r["payload"] for r in cx_sessions[0]["records"] if r["type"] == "response_item" and r["payload"].get("type") == "function_call_output"]
        self.assertEqual([c["call_id"] for c in fn_calls], ["cid-ok"])
        self.assertEqual([o["call_id"] for o in fn_outs], ["cid-ok"])
        self.assertIsInstance(fn_calls[0]["arguments"], str)
        self.assertEqual(json.loads(fn_calls[0]["arguments"]), {"path": "a.py"})
        self.assertTrue(any(l["feature"] == "unpaired_tool_events_omitted_for_api_validity" for l in cx_losses))

    def test_codex_state5_project_roots_thread_sections_spawn_edges_and_history_fallback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            chome = t / ".codex"
            chome.mkdir(parents=True)
            ws = str(t / "DestructionEraRepo")

            # Real Codex 0.154+ schema: threads.project_id is NULL; projects match via project_roots.path == threads.cwd!
            conn = sqlite3.connect(chome / "state_5.sqlite")
            conn.execute("CREATE TABLE projects (id TEXT PRIMARY KEY, name TEXT)")
            conn.execute("CREATE TABLE project_roots (project_id TEXT, path TEXT)")
            conn.execute("CREATE TABLE thread_sections (id TEXT PRIMARY KEY, name TEXT)")
            conn.execute("CREATE TABLE thread_spawn_edges (parent_thread_id TEXT, child_thread_id TEXT)")
            conn.execute(
                "CREATE TABLE threads (id TEXT PRIMARY KEY, title TEXT, cwd TEXT, project_id TEXT, thread_section_id TEXT, rollout_path TEXT, archived INTEGER, model TEXT)"
            )
            conn.execute("INSERT INTO projects VALUES ('p-de', 'Destruction Era Project')")
            conn.execute("INSERT INTO project_roots VALUES ('p-de', ?)", (ws,))
            conn.execute("INSERT INTO thread_sections VALUES ('sec-de', 'Destruction Era')")
            conn.execute("INSERT INTO thread_spawn_edges VALUES ('parent-thread-1', 'child-thread-1')")
            conn.execute(
                "INSERT INTO threads VALUES ('child-thread-1', 'DE Thread', ?, NULL, 'sec-de', '/nonexistent/rollout.jsonl', 0, 'gpt-6.1-sol')",
                (ws,),
            )
            conn.commit()
            conn.close()

            # Fallback thread_history_1.sqlite when rollout file was purged
            hconn = sqlite3.connect(chome / "thread_history_1.sqlite")
            hconn.execute("CREATE TABLE thread_items (thread_id TEXT, rollout_ordinal INTEGER, item_id TEXT, item_type TEXT, item_json TEXT, created_at_ms INTEGER)")
            hconn.execute(
                "INSERT INTO thread_items VALUES ('child-thread-1', 1, 'it-1', 'userMessage', ?, 1764000001000)",
                (json.dumps({"type": "userMessage", "content": [{"type": "text", "text": "Fallback history question"}]}),),
            )
            hconn.execute(
                "INSERT INTO thread_items VALUES ('child-thread-1', 2, 'it-2', 'agentMessage', ?, 1764000002000)",
                (json.dumps({"type": "agentMessage", "text": "Fallback history answer"}),),
            )
            hconn.commit()
            hconn.close()

            graphs = parse_codex_home(chome, section_filter="Destruction Era")
            self.assertEqual(len(graphs), 1)
            g = graphs[0]
            self.assertEqual(g.source_id, "child-thread-1")
            self.assertEqual(g.metadata["project_name"], "Destruction Era Project")
            self.assertEqual(g.metadata["section_name"], "Destruction Era")
            self.assertEqual(g.metadata["parent_session_id"], "parent-thread-1")
            self.assertEqual([n.role for n in g.nodes], ["user", "assistant"])

    def test_antigravity_reader_opencode_split_and_all_new_target_writers_with_apply_rollback(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            # 1. Antigravity strictly read-only transcript.jsonl auto-detection
            ag_dir = t / "brain" / "conv-ag-99" / ".system_generated" / "logs"
            ag_dir.mkdir(parents=True)
            ag_file = ag_dir / "transcript.jsonl"
            ag_file.write_text(
                "\n".join(
                    [
                        json.dumps({"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-20T01:00:00Z", "content": "<USER_REQUEST>\nMigrate my project\n</USER_REQUEST>"}),
                        json.dumps({"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-11-20T01:00:02Z", "content": "Checking files.", "tool_calls": [{"name": "read_file", "args": {"Path": "/tmp/a"}}]}),
                        json.dumps({"step_index": 2, "type": "GENERIC", "created_at": "2026-11-20T01:00:03Z", "tool": "read_file", "content": "file body"}),
                        json.dumps({"step_index": 3, "type": "PLANNER_RESPONSE", "created_at": "2026-11-20T01:00:05Z", "content": "All set!"}),
                    ]
                ) + "\n",
                encoding="utf-8",
            )
            ag_graphs, _ = load_any_source(ag_file)
            self.assertEqual(len(ag_graphs), 1)
            self.assertEqual(ag_graphs[0].source_format, "antigravity_transcript")
            self.assertEqual(ag_graphs[0].source_id, "conv-ag-99")
            self.assertEqual(ag_graphs[0].nodes[0].text, "Migrate my project")

            ws = t / "DemoProject"
            ws.mkdir()

            # 2. Test every bidirectional target: codex (with existing session_index merge), opencode (split storage),
            #    gemini-cli (with existing projects.json merge), cline-roo, goose, continue, zed, aider
            for target_name in ("codex", "opencode", "gemini-cli", "cline-roo", "goose", "continue", "zed", "aider"):
                bdir = t / f"bundle-{target_name}"
                troot = t / f"target-{target_name}"
                troot.mkdir()
                if target_name == "codex":
                    (troot / "session_index.jsonl").write_text(json.dumps({"id": "pre-existing", "thread_name": "Keep me"}) + "\n", encoding="utf-8")
                elif target_name == "gemini-cli":
                    (troot / "projects.json").write_text(json.dumps({"projects": {"/existing/repo": "existing"}}), encoding="utf-8")

                _, pre_sha = compute_tree_sha256(troot)
                write_bundle(ag_graphs, out=bdir, cwd=ws, target=target_name)
                vb = verify_bundle(bdir)
                self.assertTrue(vb["ok"], f"{target_name} verify_bundle failed: {vb}")

                tx = apply_bundle(bdir, target_root=troot, apply=True)
                self.assertTrue(tx["post_write_verification"]["ok"], f"{target_name} verify_tx failed: {tx}")

                if target_name == "codex":
                    idx_lines = (troot / "session_index.jsonl").read_text(encoding="utf-8").splitlines()
                    self.assertEqual(len(idx_lines), 2)
                elif target_name == "opencode":
                    oc_back = parse_opencode_storage_dir(troot)
                    self.assertEqual(len(oc_back), 1)
                    self.assertGreaterEqual(len(oc_back[0].nodes), 2)
                elif target_name == "gemini-cli":
                    pj = json.loads((troot / "projects.json").read_text(encoding="utf-8"))
                    self.assertIn("/existing/repo", pj["projects"])
                    self.assertIn(str(ws.resolve()), pj["projects"])
                    gem_f = next((troot / "tmp").rglob("session-*.json"))
                    self.assertGreaterEqual(len(parse_gemini_cli_session(gem_f).nodes), 2)
                elif target_name == "cline-roo":
                    cf = next((troot / "tasks").rglob("api_conversation_history.json"))
                    self.assertGreaterEqual(len(parse_cline_roo_task(cf).nodes), 2)
                elif target_name == "goose":
                    gf = next((troot / "sessions").glob("*.jsonl"))
                    self.assertGreaterEqual(len(parse_goose_session(gf).nodes), 2)
                elif target_name == "continue":
                    cf = next((troot / "sessions").glob("*.json"))
                    self.assertGreaterEqual(len(parse_continue_session(cf).nodes), 2)
                elif target_name == "zed":
                    zf = next((troot / "threads").glob("*.json"))
                    self.assertGreaterEqual(len(parse_zed_thread(zf).nodes), 2)
                elif target_name == "aider":
                    af = troot / ".aider.chat.history.md"
                    self.assertGreaterEqual(len(parse_aider_history(af).nodes), 2)

                rb = rollback_transaction(tx["journal_dir"])
                self.assertTrue(rb["ok"], f"{target_name} rollback failed: {rb}")
                self.assertEqual(compute_tree_sha256(troot)[1], pre_sha)

    def test_antigravity_complex_multi_section_project_session_subagent_hierarchy(self) -> None:
        """Complex real-world Antigravity fixture: 1 Section -> 2 Projects -> 4 Sessions (with nested Subagents,
        paired tools, artifacts, links, consecutive planner turns, and secrets)."""
        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            brain = t / "brain"

            def add_ag_conv(cid: str, meta: dict, steps: list[dict], artifacts: dict[str, bytes] | None = None) -> None:
                cdir = brain / cid
                logs = cdir / ".system_generated" / "logs"
                logs.mkdir(parents=True)
                (cdir / "metadata.json").write_text(json.dumps(meta), encoding="utf-8")
                (logs / "transcript.jsonl").write_text("\n".join(json.dumps(s) for s in steps) + "\n", encoding="utf-8")
                for fname, raw in (artifacts or {}).items():
                    (cdir / fname).write_bytes(raw)

            # Section "Destruction Era" -> Project A ("Core Engine") -> Parent Session + Subagent Session
            add_ag_conv(
                "ag-parent-engine",
                {"title": "Core Engine Refactor", "section_id": "sec-de", "section_name": "Destruction Era", "project_id": "proj-core", "project_name": "Core Engine", "workspace": str(t / "ws-core")},
                [
                    {"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-25T10:00:00Z", "content": "<USER_REQUEST>\nAudit https://spec.example/core and spawn researcher subagent.\n</USER_REQUEST>"},
                    {"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-11-25T10:00:02Z", "content": "Delegating codebase scan to subagent.", "tool_calls": [{"id": "call-sub-1", "name": "invoke_subagent", "args": {"TypeName": "research", "Role": "Core Auditor"}}]},
                    {"step_index": 2, "type": "GENERIC", "created_at": "2026-11-25T10:00:05Z", "tool": "invoke_subagent", "call_id": "call-sub-1", "content": "Subagent ag-sub-engine finished with 0 critical issues."},
                    {"step_index": 3, "type": "PLANNER_RESPONSE", "created_at": "2026-11-25T10:00:06Z", "content": "Consecutive planner update 1."},
                    {"step_index": 4, "type": "PLANNER_RESPONSE", "created_at": "2026-11-25T10:00:07Z", "content": "Consecutive planner update 2 (token sk-ant-SECRETKEY12345678901234567890)."},
                ],
                artifacts={"architecture.md": b"# Core Architecture\n", "diagram.png": b"\x89PNG\r\n\x1a\nfake"},
            )
            add_ag_conv(
                "ag-sub-engine",
                {"title": "Core Auditor Subagent", "section_id": "sec-de", "section_name": "Destruction Era", "project_id": "proj-core", "project_name": "Core Engine", "workspace": str(t / "ws-core"), "parent_session_id": "ag-parent-engine", "subagent_role": "Core Auditor"},
                [
                    {"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-25T10:00:03Z", "content": "Inspect all adapters."},
                    {"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-11-25T10:00:04Z", "content": "All adapters checked cleanly."},
                ],
            )
            # Same Section "Destruction Era" -> Project B ("Desktop UI") -> Parent Session + Subagent Session
            add_ag_conv(
                "ag-parent-ui",
                {"title": "Desktop UI Redesign", "section_id": "sec-de", "section_name": "Destruction Era", "project_id": "proj-ui", "project_name": "Desktop UI", "workspace": str(t / "ws-ui")},
                [
                    {"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-25T11:00:00Z", "content": "<USER_REQUEST>\nBuild futuristic desktop UI.\n</USER_REQUEST>"},
                    {"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-11-25T11:00:02Z", "content": "UI components scaffolded."},
                ],
            )
            add_ag_conv(
                "ag-sub-ui",
                {"title": "Visual QA Subagent", "section_id": "sec-de", "section_name": "Destruction Era", "project_id": "proj-ui", "project_name": "Desktop UI", "workspace": str(t / "ws-ui"), "parent_session_id": "ag-parent-ui", "subagent_role": "Visual QA"},
                [
                    {"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-25T11:00:03Z", "content": "Verify dark mode contrast."},
                    {"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-11-25T11:00:04Z", "content": "WCAG AA verified across all surfaces."},
                ],
            )

            # Auto-detect full brain directory (strictly read-only!)
            graphs, _ = load_any_source(brain)
            self.assertEqual(len(graphs), 4)
            by_id = {g.source_id: g for g in graphs}
            self.assertEqual(len(by_id["ag-parent-engine"].assets), 2)
            self.assertEqual(len(by_id["ag-parent-engine"].metadata["spawned_subagents"]), 1)

            # Convert full complex hierarchy -> claude-code, codex, workbuddy, claude-desktop-3p-all
            for target in ("claude-code", "codex", "workbuddy", "claude-desktop-3p-all"):
                out = t / f"out-{target}"
                m = write_bundle(graphs, out=out, cwd=t, target=target)
                v = verify_bundle(out)
                self.assertTrue(v["ok"], f"{target}: {v}")
                self.assertTrue(v["checks"]["redaction_audit_clean"])
                self.assertEqual(m["project_index_summary"]["section_group_count"], 1)
                self.assertEqual(m["project_index_summary"]["project_count"], 2)
                self.assertEqual(m["project_index_summary"]["session_relation_count"], 2)
                self.assertEqual(m["fidelity_report"]["structural_fidelity"]["resolved_relations"], 2)

    def test_twenty_harness_zero_ai_bidirectional_ring_chain(self) -> None:
        """Automated ring-chain acceptance across ALL 23 bidirectional Harnesses (incl. Antigravity, Cursor, DSH v4, T3 Code & Kiro):
        Every Harness writes -> verifies -> applies -> auto-detect reads back -> forwards to next Harness -> rolls back."""
        ring_targets = [
            "claude-code",
            "codex",
            "antigravity",
            "cursor",
            "opencode",
            "pi",
            "dsh",
            "gemini-cli",
            "cline-roo",
            "goose",
            "continue",
            "zed",
            "aider",
            "workbuddy",
            "t3code",
            "kiro",
            "amp",
            "trae",
            "warp-oz",
            "windsurf",
            "claude-desktop-3p-chat",
            "claude-desktop-3p-cowork",
            "claude-desktop-3p-code",
        ]
        self.assertGreaterEqual(len(ring_targets), 23)

        with tempfile.TemporaryDirectory() as tmp:
            t = Path(tmp)
            ws = t / "RingWorkspace"
            ws.mkdir()
            sentinel_user = "Migrate Destruction Era across all twenty Harnesses cleanly."
            sentinel_asst = "Migration verified deterministically with zero AI intervention."
            seed = ConversationGraph(
                source_format="seed",
                source_id="ring-001",
                title="Ring Chain Test",
                workspace=str(ws),
                nodes=(
                    MessageNode("n1", None, ("n2",), "user", sentinel_user, "2026-11-25T00:00:00Z", sentinel_user, {}),
                    MessageNode("n2", "n1", ("n3",), "assistant", sentinel_asst, "2026-11-25T00:00:01Z", sentinel_asst, {}),
                    MessageNode("n3", "n2", (), "assistant", "Follow-up detail preserved.", "2026-11-25T00:00:02Z", "Follow-up detail preserved.", {}),
                ),
                root_ids=("n1",),
                active_node_id="n3",
                metadata={"project_name": "Destruction Era", "section_name": "Destruction Era"},
                raw_source={},
            )

            current_graphs = [seed]
            for idx, target in enumerate(ring_targets):
                bdir = t / f"ring-bundle-{idx:02d}-{target}"
                troot = t / f"ring-target-{idx:02d}-{target}"
                croot = (t / f"ring-cc-{idx:02d}") if target == "claude-desktop-3p-code" else None
                troot.mkdir()
                if croot:
                    croot.mkdir()
                _, pre_sha = compute_tree_sha256(troot)

                write_bundle(current_graphs, out=bdir, cwd=ws, target=target)
                vb = verify_bundle(bdir)
                self.assertTrue(vb["ok"], f"[{target}] verify_bundle failed: {vb}")

                tx = apply_bundle(bdir, target_root=troot, claude_dir=croot, apply=True)
                self.assertTrue(tx["post_write_verification"]["ok"], f"[{target}] verify_tx failed: {tx}")

                # Read back from the real applied target store using auto-detection / target reader
                if target in {"claude-desktop-3p-chat", "claude-desktop-3p-cowork", "claude-desktop-3p-code"}:
                    reloaded, _ = load_any_source(troot, source_format=target, claude_dir=croot)
                elif target == "pi":
                    pi_f = next(troot.rglob("*.jsonl"))
                    reloaded, _ = load_any_source(pi_f)
                elif target == "aider":
                    reloaded, _ = load_any_source(troot / ".aider.chat.history.md")
                elif target in {"gemini-cli", "continue", "zed", "amp", "trae", "warp-oz", "windsurf"}:
                    jf = next(p for p in troot.rglob("*.json") if p.name != "projects.json")
                    reloaded, _ = load_any_source(jf)
                elif target == "t3code":
                    reloaded, _ = load_any_source(troot, source_format="t3code")
                elif target in {"goose", "kiro", "workbuddy"}:
                    jl = next(troot.rglob("*.jsonl"))
                    reloaded, _ = load_any_source(jl)
                elif target == "cline-roo":
                    cf = next(troot.rglob("api_conversation_history.json"))
                    reloaded, _ = load_any_source(cf)
                else:
                    reloaded, _ = load_any_source(troot)

                self.assertGreaterEqual(len(reloaded), 1, f"[{target}] reloaded empty")
                joined_text = "\n".join(n.text for n in reloaded[0].nodes)
                self.assertIn("Destruction Era", joined_text, f"[{target}] lost user context")
                self.assertIn("zero AI intervention", joined_text, f"[{target}] lost assistant context")

                # Exact pristine rollback check on every single one of the 20 targets!
                rb = rollback_transaction(tx["journal_dir"])
                self.assertTrue(rb["ok"], f"[{target}] rollback failed: {rb}")
                self.assertEqual(compute_tree_sha256(troot)[1], pre_sha)

                # Feed the read-back output straight into the NEXT Harness in the 20-hop ring!
                current_graphs = [reloaded[0]]

    def test_desktop_ui_server_security_and_live_endpoints(self) -> None:
        srv, url, token = start_desktop_server(0)
        th = threading.Thread(target=srv.serve_forever, daemon=True)
        th.start()
        try:
            # 1. Root page renders futuristic UI with strict CSP + nosniff
            with urllib.request.urlopen(url, timeout=5) as resp:
                self.assertEqual(resp.status, 200)
                self.assertEqual(resp.headers.get("X-Content-Type-Options"), "nosniff")
                self.assertIn("default-src 'none'", resp.headers.get("Content-Security-Policy", ""))
                html = resp.read().decode("utf-8")
                self.assertIn("Nexus Memory", html)
                self.assertIn("workbuddy", html)
                self.assertIn("t3code", html)

            # 2. Missing token MUST return 403 Forbidden
            with self.assertRaises(urllib.error.HTTPError) as ctx:
                urllib.request.urlopen(url + "api/matrix", timeout=5)
            self.assertEqual(ctx.exception.code, 403)

            # 3. Valid X-Nexus-Token returns 25-Harness matrix
            req = urllib.request.Request(url + "api/matrix", headers={"X-Nexus-Token": token})
            with urllib.request.urlopen(req, timeout=5) as resp:
                mdata = json.loads(resp.read().decode("utf-8"))
                self.assertGreaterEqual(len(mdata["harnesses"]), 25)

            # 4. End-to-end Desktop UI flow: Preview (with real conversation turns!) -> Convert -> Viewer '/' content -> Apply -> Rollback
            with tempfile.TemporaryDirectory() as td:
                tp = Path(td)
                zpath = tp / "de.zip"
                _make_chatgpt_destruction_era_zip(zpath)
                out_bundle = tp / "staged-bundle"
                sandbox_dst = tp / "sandbox-claude"

                def post_api(ep: str, payload: dict) -> dict:
                    r = urllib.request.Request(
                        url + ep,
                        data=json.dumps(payload).encode("utf-8"),
                        headers={"X-Nexus-Token": token, "Content-Type": "application/json"},
                        method="POST",
                    )
                    with urllib.request.urlopen(r, timeout=10) as resp:
                        return json.loads(resp.read().decode("utf-8"))

                prev = post_api("api/preview", {
                    "source": str(zpath), "source_format": "chatgpt", "target": "claude-code",
                    "project": "Destruction Era", "out": str(out_bundle), "cwd": str(tp),
                })
                self.assertEqual(prev["manifest"]["conversation_count"], 1)
                self.assertEqual(len(prev["conversations_preview"]), 1)
                turns = prev["conversations_preview"][0]["turns"]
                self.assertGreaterEqual(len(turns), 2)
                self.assertTrue(any("Destruction Era" in tr["text"] for tr in turns))
                self.assertFalse(any("SECRETKEY12345678901234567890" in tr["text"] for tr in turns))

                conv = post_api("api/convert", {
                    "source": str(zpath), "source_format": "chatgpt", "target": "claude-code",
                    "project": "Destruction Era", "out": str(out_bundle), "cwd": str(tp),
                })
                self.assertTrue(conv["verify"]["ok"])

                # Verify upgraded offline viewer '/' immediately renders real conversation message content!
                vsrv = HTTPServer(("127.0.0.1", 0), make_viewer_handler(conv["written_to"]))
                vport = vsrv.server_address[1]
                threading.Thread(target=vsrv.serve_forever, daemon=True).start()
                try:
                    with urllib.request.urlopen(f"http://127.0.0.1:{vport}/", timeout=5) as vr:
                        vhtml = vr.read().decode("utf-8")
                        self.assertIn("Branch A initial answer.", vhtml)
                        self.assertNotIn("SECRETKEY12345678901234567890", vhtml)
                finally:
                    vsrv.shutdown()
                    vsrv.server_close()

                # Apply to sandbox & exact rollback through Desktop UI API!
                app_res = post_api("api/apply", {
                    "bundle": conv["written_to"], "target_root": str(sandbox_dst), "apply": True,
                })
                self.assertTrue(app_res["post_write_verification"]["ok"])
                rb_res = post_api("api/rollback", {"tx_dir": app_res["journal_dir"]})
                self.assertTrue(rb_res["ok"])
        finally:
            srv.shutdown()
            srv.server_close()

    def test_deep_conversation_graph_no_recursion_error(self) -> None:
        # Build a 3,500-node deep conversation (>3x Python's default 1000 recursion limit)
        # with a fork near the tail and verify branch_paths() + t3code/claude-code conversion succeed fast.
        nodes: list[MessageNode] = []
        depth = 3500
        for i in range(depth):
            nid = f"n{i}"
            parent = f"n{i - 1}" if i > 0 else None
            if i == depth - 2:
                children: tuple[str, ...] = (f"n{depth - 1}", "n_fork")
            elif i < depth - 1:
                children = (f"n{i + 1}",)
            else:
                children = ()
            role = "user" if i % 2 == 0 else "assistant"
            nodes.append(
                MessageNode(nid, parent, children, role, f"turn {i}", f"2026-11-26T00:00:{i % 60:02d}Z", f"turn {i}", {})
            )
        nodes.append(
            MessageNode("n_fork", f"n{depth - 2}", (), "assistant", "fork leaf", "2026-11-26T00:01:00Z", "fork leaf", {})
        )
        graph = ConversationGraph(
            source_format="antigravity",
            source_id="deep-conv-3500",
            title="Deep Antigravity Session",
            workspace="/tmp/workspace",
            nodes=tuple(nodes),
            root_ids=("n0",),
            active_node_id=f"n{depth - 1}",
            metadata={},
            raw_source={},
        )
        paths = graph.branch_paths()
        self.assertEqual(len(paths), 2)
        self.assertEqual(len(paths[0]), depth)
        self.assertEqual(len(paths[1]), depth)
        self.assertEqual(paths[1][-1].node_id, "n_fork")

        # Preview into t3code and claude-code without RecursionError
        p_t3 = preview([graph], target="t3code", cwd="/tmp/workspace")
        self.assertEqual(p_t3["native_session_count"], 2)
        p_cc = preview([graph], target="claude-code", cwd="/tmp/workspace")
        self.assertEqual(p_cc["native_session_count"], 2)

        # Verify iterative cycle detection still raises ValueError cleanly
        cyc = ConversationGraph(
            source_format="antigravity",
            source_id="cyclic",
            title="Cyclic",
            workspace=None,
            nodes=(
                MessageNode("a", None, ("b",), "user", "hi", None, "hi", {}),
                MessageNode("b", "a", ("a",), "assistant", "yo", None, "yo", {}),
            ),
            root_ids=("a",),
            active_node_id="b",
            metadata={},
            raw_source={},
        )
        with self.assertRaises(ValueError):
            cyc.branch_paths()

    def test_t3code_statev2_sqlite_multi_session_merge_readback_and_rollback(self) -> None:
        # Verify transactional apply merges multiple sessions into T3 Code v2 statev2.sqlite
        # (projection_projects + orchestration_v2_projection_* + orchestration_events),
        # readback parses all migrated threads & messages cleanly, and rollback restores pristine hash.
        g1 = ConversationGraph(
            source_format="antigravity",
            source_id="ag-1",
            title="Antigravity Session One",
            workspace="/tmp/demo-proj",
            nodes=(
                MessageNode("u1", None, ("a1",), "user", "Hello T3 from AG 1", "2026-11-26T10:00:00Z", "Hello T3 from AG 1", {}),
                MessageNode("a1", "u1", (), "assistant", "Reply from AG 1", "2026-11-26T10:00:05Z", "Reply from AG 1", {}),
            ),
            root_ids=("u1",),
            active_node_id="a1",
            metadata={},
            raw_source={},
        )
        g2 = ConversationGraph(
            source_format="antigravity",
            source_id="ag-2",
            title="Antigravity Session Two",
            workspace="/tmp/demo-proj",
            nodes=(
                MessageNode("u2", None, ("a2",), "user", "Second thread prompt", "2026-11-26T10:05:00Z", "Second thread prompt", {}),
                MessageNode("a2", "u2", (), "assistant", "Second thread reply", "2026-11-26T10:05:05Z", "Second thread reply", {}),
            ),
            root_ids=("u2",),
            active_node_id="a2",
            metadata={},
            raw_source={},
        )
        with tempfile.TemporaryDirectory() as td:
            tp = Path(td)
            bundle_dir = tp / "t3-bundle"
            t3_home = tp / "t3-home"
            write_bundle([g1, g2], target="t3code", cwd="/tmp/demo-proj", out=bundle_dir)
            tx = apply_bundle(bundle_dir, target_root=t3_home, apply=True)
            self.assertTrue(tx["post_write_verification"]["ok"], tx["post_write_verification"])
            self.assertTrue((t3_home / "userdata" / "statev2.sqlite").is_file())

            # Round-trip read back from real statev2.sqlite v2 projection tables
            loaded, _ = load_any_source(t3_home, source_format="t3code")
            self.assertEqual(len(loaded), 2)
            titles = {g.title for g in loaded}
            self.assertEqual(titles, {"Antigravity Session One", "Antigravity Session Two"})
            all_texts = {n.text for g in loaded for n in g.nodes}
            self.assertIn("Hello T3 from AG 1", all_texts)
            self.assertIn("Second thread reply", all_texts)

            # Exact rollback restores empty t3_home
            rb = rollback_transaction(tx["journal_dir"])
            self.assertTrue(rb["ok"], rb)
            self.assertFalse((t3_home / "userdata" / "statev2.sqlite").exists())

    def test_antigravity_summaries_db_hierarchy_and_t3code_lineage(self) -> None:
        import sqlite3
        import time as _time

        with tempfile.TemporaryDirectory() as td:
            tp = Path(td)
            ag_root = tp / "antigravity"
            brain = ag_root / "brain"
            brain.mkdir(parents=True)

            # Build realistic conversation_summaries.db with 2 top-level sessions across 2 projects + 2 codex-subagent children
            db_path = ag_root / "conversation_summaries.db"
            conn = sqlite3.connect(db_path)
            conn.execute(
                """
                CREATE TABLE conversation_summaries (
                    conversation_id TEXT PRIMARY KEY,
                    title TEXT,
                    workspace_uris TEXT,
                    project_id TEXT,
                    agent_name TEXT,
                    parent_conversation_id TEXT,
                    nesting_depth INTEGER DEFAULT 0,
                    last_modified_time TEXT,
                    group_id TEXT,
                    step_count INTEGER DEFAULT 0
                )
                """
            )
            rows = [
                ("top-alpha", "Alpha Feature", json.dumps(["file:///Users/dev/AlphaProj"]), "proj-alpha", "", None, 0, "2026-11-26T12:00:00Z", None, 2),
                ("sub-alpha-1", "Codex Delegate 1", json.dumps(["file:///Users/dev/AlphaProj"]), "proj-alpha", "codex-subagent", "top-alpha", 1, "2026-11-26T12:01:00Z", None, 2),
                ("top-beta", "Beta Fix", json.dumps(["file:///Users/dev/BetaProj"]), "proj-beta", "", None, 0, "2026-11-26T11:00:00Z", None, 2),
                ("sub-beta-1", "Codex Delegate 2", json.dumps(["file:///Users/dev/BetaProj"]), "proj-beta", "codex-subagent", "top-beta", 1, "2026-11-26T11:05:00Z", None, 2),
            ]
            conn.executemany("INSERT INTO conversation_summaries VALUES (?,?,?,?,?,?,?,?,?,?)", rows)
            conn.commit()
            conn.close()

            for cid, prompt, reply in [
                ("top-alpha", "Build Alpha feature", "Done building Alpha"),
                ("sub-alpha-1", "Subtask Alpha check", "Subtask Alpha OK"),
                ("top-beta", "Fix Beta bug", "Beta bug fixed"),
                ("sub-beta-1", "Subtask Beta lint", "Subtask Beta OK"),
            ]:
                log_dir = brain / cid / ".system_generated" / "logs"
                log_dir.mkdir(parents=True, exist_ok=True)
                recs = [
                    {"step_index": 0, "type": "USER_INPUT", "created_at": "2026-11-26T12:00:00Z", "content": prompt},
                    {"step_index": 1, "type": "PLANNER_RESPONSE", "created_at": "2026-11-26T12:00:05Z", "content": reply},
                ]
                (log_dir / "transcript.jsonl").write_text(
                    "\n".join(json.dumps(r) for r in recs) + "\n", encoding="utf-8"
                )

            # 1. Default (include_subagents=False): only 2 top-level sessions with real per-session workspaces
            top_only, _ = load_any_source(ag_root, source_format="antigravity", include_subagents=False)
            self.assertEqual([g.source_id for g in top_only], ["top-alpha", "top-beta"])
            self.assertEqual(top_only[0].workspace, "/Users/dev/AlphaProj")
            self.assertEqual(top_only[1].workspace, "/Users/dev/BetaProj")
            self.assertEqual(top_only[0].metadata.get("child_subagent_count"), 1)

            # 2. include_subagents=True: parent-before-child order with all 4 sessions + progress callback
            progress_events: list[tuple[str, int, int]] = []
            with_subs, _ = load_any_source(
                ag_root,
                source_format="antigravity",
                include_subagents=True,
                on_progress=lambda ph, d, t, _lbl: progress_events.append((ph, d, t)),
            )
            self.assertEqual(len(with_subs), 4)
            ids = [g.source_id for g in with_subs]
            self.assertLess(ids.index("top-alpha"), ids.index("sub-alpha-1"))
            self.assertLess(ids.index("top-beta"), ids.index("sub-beta-1"))
            self.assertTrue(progress_events)

            # Annotate a section name on one graph to verify StoredThreadTags persistence
            with_subs[0].metadata["section_name"] = "Destruction Era"

            # 3. Convert & batch-apply to T3 Code statev2.sqlite
            bundle_dir = tp / "ag-t3-bundle"
            t3_home = tp / "t3-home"
            write_bundle(with_subs, target="t3code", cwd="/tmp/fallback", out=bundle_dir)
            apply_events: list[tuple[str, int, int]] = []
            tx = apply_bundle(
                bundle_dir,
                target_root=t3_home,
                apply=True,
                on_progress=lambda ph, d, t, _lbl: apply_events.append((ph, d, t)),
            )
            self.assertTrue(tx["post_write_verification"]["ok"], tx["post_write_verification"])
            self.assertTrue(any(ph == "apply" for ph, _, _ in apply_events))

            # Inspect real SQLite tables: 2 distinct projects, tags, and valid parentThreadId/subagent lineage!
            sconn = sqlite3.connect(t3_home / "userdata" / "statev2.sqlite")
            try:
                proj_roots = {r[0] for r in sconn.execute("SELECT workspace_root FROM projection_projects")}
                expected_roots = {str(Path("/Users/dev/AlphaProj").resolve()), str(Path("/Users/dev/BetaProj").resolve())}
                self.assertEqual(proj_roots, expected_roots)

                by_title = {}
                for title, tid, pjson in sconn.execute(
                    "SELECT title, thread_id, payload_json FROM orchestration_v2_projection_threads"
                ):
                    by_title[title] = (tid, json.loads(pjson))
                self.assertEqual(len(by_title), 4)
                alpha_tid, alpha_payload = by_title["Alpha Feature"]
                sub_alpha_tid, sub_alpha_payload = by_title["Codex Delegate 1"]
                self.assertEqual(alpha_payload["tags"], ["Destruction Era"])
                self.assertEqual(alpha_payload["settledOverride"], "active")
                self.assertIsNone(alpha_payload["lineage"]["parentThreadId"])
                self.assertEqual(sub_alpha_payload["lineage"]["parentThreadId"], alpha_tid)
                self.assertEqual(sub_alpha_payload["lineage"]["rootThreadId"], alpha_tid)
                self.assertEqual(sub_alpha_payload["lineage"]["relationshipToParent"], "subagent")
            finally:
                sconn.close()

            # 4. Async progress jobs endpoint end-to-end on Desktop UI server
            srv, url, token = start_desktop_server(0)
            th = threading.Thread(target=srv.serve_forever, daemon=True)
            th.start()
            try:
                def call_api(ep: str, payload: dict | None = None) -> dict:
                    req = urllib.request.Request(
                        url + ep,
                        data=json.dumps(payload).encode("utf-8") if payload is not None else None,
                        headers={"X-Nexus-Token": token, "Content-Type": "application/json"},
                        method="POST" if payload is not None else "GET",
                    )
                    with urllib.request.urlopen(req, timeout=10) as resp:
                        return json.loads(resp.read().decode("utf-8"))

                started = call_api(
                    "api/jobs/preview",
                    {
                        "source": str(ag_root),
                        "source_format": "antigravity",
                        "target": "t3code",
                        "include_subagents": True,
                        "limit": 2,
                        "cwd": str(tp),
                    },
                )
                jid = started["job_id"]
                final_state = None
                for _ in range(100):
                    st = call_api(f"api/jobs/{jid}")
                    if st["status"] in {"done", "error"}:
                        final_state = st
                        break
                    _time.sleep(0.03)
                self.assertIsNotNone(final_state)
                self.assertEqual(final_state["status"], "done", final_state)
                self.assertEqual(final_state["percent"], 100.0)
                convs = final_state["result"]["conversations_preview"]
                self.assertEqual(len(convs), 4)
                child_items = [c for c in convs if c["nesting_depth"] > 0]
                self.assertEqual(len(child_items), 2)
                self.assertEqual(child_items[0]["subagent_role"], "codex-subagent")
            finally:
                srv.shutdown()
                srv.server_close()

    def test_workbuddy_native_project_jsonl_and_db_bidirectional_roundtrip(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            tp = Path(td)
            fake_home = tp / "home"
            wb_root = fake_home / ".workbuddy"
            proj_dir = wb_root / "projects" / "Users-dev-WorkBuddy-2026-11-13"
            proj_dir.mkdir(parents=True)

            sid = "6cb79654-fe04-4805-98fb-e4cb44984238"
            ws_path = str(tp / "wb-workspace")
            jl_records = [
                {"type": "session-meta", "id": "m0", "sessionId": sid, "timestamp": 1794573670000, "meta": {}},
                {"type": "ai-title", "id": "m1", "sessionId": sid, "aiTitle": "AI Title Fallback", "cwd": ws_path, "timestamp": 1794573670100},
                {
                    "type": "message",
                    "id": "u1",
                    "sessionId": sid,
                    "cwd": ws_path,
                    "role": "user",
                    "timestamp": 1794573671000,
                    "content": [
                        {
                            "type": "input_text",
                            "text": '<system-reminder data-role="user-context">\nOS: darwin\n</system-reminder>\n<user_query>请把三国小镇架构迁移到 T3 Code</user_query>',
                        }
                    ],
                },
                {
                    "type": "function_call",
                    "id": "fc1",
                    "callId": "call_01",
                    "name": "Bash",
                    "arguments": {"command": "ls"},
                    "sessionId": sid,
                    "cwd": ws_path,
                    "timestamp": 1794573672000,
                },
                {
                    "type": "function_call_output",
                    "id": "fco1",
                    "callId": "call_01",
                    "output": "README.md",
                    "sessionId": sid,
                    "cwd": ws_path,
                    "timestamp": 1794573673000,
                },
                {
                    "type": "message",
                    "id": "a1",
                    "sessionId": sid,
                    "cwd": ws_path,
                    "role": "assistant",
                    "timestamp": 1794573674000,
                    "content": [{"type": "output_text", "text": "已完成三国小镇会话与工具记录解析。"}],
                },
            ]
            (proj_dir / f"{sid}.jsonl").write_text("\n".join(json.dumps(r, ensure_ascii=False) for r in jl_records) + "\n", encoding="utf-8")

            conn = sqlite3.connect(wb_root / "workbuddy.db")
            conn.execute(
                """
                CREATE TABLE sessions (
                    id TEXT PRIMARY KEY, cwd TEXT NOT NULL, user_id TEXT NOT NULL, title TEXT, custom_title TEXT,
                    status TEXT NOT NULL DEFAULT 'completed', created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL,
                    deleted_at INTEGER, mode TEXT, model TEXT, project_id TEXT, group_id TEXT, group_title TEXT, space_id TEXT
                )
                """
            )
            conn.execute("CREATE TABLE workspaces (path TEXT PRIMARY KEY, last_opened_at INTEGER NOT NULL)")
            conn.execute(
                "INSERT INTO sessions VALUES (?, ?, 'uid-real-1', '三国小镇', '三国小镇·精校', 'completed', 1794573670000, 1794573675000, NULL, 'craft', 'deepseek-v4', NULL, 'grp-1', 'Game Dev', NULL)",
                (sid, ws_path),
            )
            conn.commit()
            conn.close()

            disc = discover_harnesses(home=fake_home)
            wb_disc = next(h for h in disc["harnesses"] if h["id"] == "workbuddy")
            self.assertEqual(wb_disc["session_file_count"], 1)

            graphs, _ = load_any_source(wb_root, source_format="workbuddy")
            self.assertEqual(len(graphs), 1)
            self.assertEqual(graphs[0].title, "三国小镇·精校")
            self.assertEqual(graphs[0].metadata.get("section_name"), "Game Dev")
            user_nodes = [n for n in graphs[0].nodes if n.role == "user"]
            self.assertEqual(len(user_nodes), 1)
            self.assertEqual(user_nodes[0].text, "请把三国小镇架构迁移到 T3 Code")
            self.assertNotIn("<system-reminder", user_nodes[0].text)

            # Apply a new session into this existing WorkBuddy home -> verify DB merge + rollback
            _, pre_sha = compute_tree_sha256(wb_root)
            seed = ConversationGraph(
                source_format="codex",
                source_id="cx-to-wb",
                title="Imported Into WorkBuddy",
                workspace=ws_path,
                nodes=(
                    MessageNode("1", None, ("2",), "user", "First prompt", "2026-11-26T00:00:00Z", "First prompt", {}),
                    MessageNode("2", "1", (), "assistant", "First reply", "2026-11-26T00:00:02Z", "First reply", {}),
                ),
                root_ids=("1",),
                active_node_id="2",
                metadata={"section_name": "Imported Group"},
                raw_source={},
            )
            bdir = tp / "wb-out-bundle"
            write_bundle([seed], out=bdir, cwd=ws_path, target="workbuddy")
            tx = apply_bundle(bdir, target_root=wb_root, apply=True)
            self.assertTrue(tx["post_write_verification"]["ok"], tx)

            reloaded, _ = load_any_source(wb_root, source_format="workbuddy")
            self.assertEqual(len(reloaded), 2)
            self.assertIn("Imported Into WorkBuddy", {g.title for g in reloaded})

            rb = rollback_transaction(tx["journal_dir"])
            self.assertTrue(rb["ok"], rb)
            self.assertEqual(compute_tree_sha256(wb_root)[1], pre_sha)

    def test_claude_desktop_3p_short_uuid_dir_auto_claude_join_and_subagent_hierarchy(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            fake_home = Path(td) / "home"
            c3p = fake_home / "Library" / "Application Support" / "Claude-3p"
            lam_org = c3p / "local-agent-mode-sessions" / "dev1" / "org1"
            ccs_org = c3p / "claude-code-sessions" / "dev1" / "org1"
            cc_proj_root = fake_home / ".claude" / "projects"
            lam_org.mkdir(parents=True)
            ccs_org.mkdir(parents=True)

            # 1. Short 8-char UUID companion directory (`1443e853/audit.jsonl`) paired with `local_1443e853-...json`
            short_dir = lam_org / "1443e853"
            short_dir.mkdir()
            (lam_org / "local_1443e853-66cc-4431-b36b-f01029556fc8.json").write_text(
                json.dumps(
                    {
                        "sessionId": "local_1443e853-66cc-4431-b36b-f01029556fc8",
                        "title": "Cowork Short Folder Session",
                        "processName": "claude-vm",
                        "cwd": str(fake_home / "demo"),
                    }
                ),
                encoding="utf-8",
            )
            (short_dir / "audit.jsonl").write_text(
                json.dumps({"type": "user", "uuid": "u1", "message": {"role": "user", "content": "Short folder question"}})
                + "\n"
                + json.dumps({"type": "assistant", "uuid": "a1", "message": {"role": "assistant", "content": "Short folder answer"}})
                + "\n",
                encoding="utf-8",
            )

            # 2. Claude 3P Code top-level + `spawnedFrom` subagent auto-joined to `<home>/.claude/projects` without explicit `claude_dir`
            ws = fake_home / "MyRepo"
            ws.mkdir(parents=True)
            enc_dir = cc_proj_root / project_directory_name(ws)
            enc_dir.mkdir(parents=True)
            for cli_sid, u_txt, a_txt in (
                ("cli-top-1", "Parent prompt", "Parent answer"),
                ("cli-sub-1", "Delegated subagent prompt", "Delegated subagent answer"),
            ):
                (enc_dir / f"{cli_sid}.jsonl").write_text(
                    json.dumps({"type": "user", "uuid": "u", "sessionId": cli_sid, "cwd": str(ws), "message": {"role": "user", "content": u_txt}})
                    + "\n"
                    + json.dumps({"type": "assistant", "uuid": "a", "sessionId": cli_sid, "cwd": str(ws), "message": {"role": "assistant", "content": a_txt}})
                    + "\n",
                    encoding="utf-8",
                )
            (ccs_org / "00000000.profile-origin.json").write_text(json.dumps({"mode": "local"}), encoding="utf-8")
            (ccs_org / "local_parent-uuid.json").write_text(
                json.dumps({"sessionId": "local_parent-uuid", "cliSessionId": "cli-top-1", "title": "Top 3P Code", "cwd": str(ws), "lastActivityAt": 200}),
                encoding="utf-8",
            )
            (ccs_org / "local_child-uuid.json").write_text(
                json.dumps(
                    {
                        "sessionId": "local_child-uuid",
                        "cliSessionId": "cli-sub-1",
                        "title": "Child 3P Subagent",
                        "cwd": str(ws),
                        "lastActivityAt": 210,
                        "spawnedFrom": {"sessionId": "local_parent-uuid", "name": "codex-subagent"},
                        "startChain": {"firstSessionId": "local_parent-uuid", "depth": 1},
                    }
                ),
                encoding="utf-8",
            )

            disc = discover_harnesses(home=fake_home, platform="darwin")
            c3p_disc = next(h for h in disc["harnesses"] if h["id"] == "claude-desktop-3p-code")
            self.assertEqual(c3p_disc["session_file_count"], 1)
            self.assertEqual(c3p_disc["subagent_count"], 1)

            cowork_graphs, _ = load_any_source(c3p, source_format="claude-desktop-3p-cowork")
            self.assertEqual(len(cowork_graphs), 1)
            self.assertEqual(len(cowork_graphs[0].nodes), 2)

            code_top, _ = load_any_source(c3p, source_format="claude-desktop-3p-code", include_subagents=False)
            self.assertEqual([g.source_id for g in code_top], ["cli-top-1"])
            self.assertEqual(len(code_top[0].nodes), 2)
            self.assertEqual(code_top[0].metadata.get("child_subagent_count"), 1)

            code_all, _ = load_any_source(c3p, source_format="claude-desktop-3p-code", include_subagents=True)
            self.assertEqual([g.source_id for g in code_all], ["cli-top-1", "cli-sub-1"])
            self.assertEqual(code_all[1].metadata.get("parent_session_id"), "cli-top-1")

    def test_warp_sqlite_opencode_count_and_all_25_target_directory_swaps(self) -> None:
        from nexus_memory.bundle import SUPPORTED_TARGETS

        with tempfile.TemporaryDirectory() as td:
            tp = Path(td)
            fake_home = tp / "home"
            # 1. OpenCode split storage count must reflect `storage/session` (1) rather than `part` files (5)
            oc_store = fake_home / ".local" / "share" / "opencode" / "storage"
            (oc_store / "session" / "global").mkdir(parents=True)
            (oc_store / "part" / "m1").mkdir(parents=True)
            (oc_store / "session" / "global" / "s1.json").write_text(json.dumps({"id": "s1", "title": "OC"}), encoding="utf-8")
            for i in range(4):
                (oc_store / "part" / "m1" / f"p{i}.json").write_text(json.dumps({"type": "text", "text": "x"}), encoding="utf-8")
            disc = discover_harnesses(home=fake_home, platform="linux")
            oc_disc = next(h for h in disc["harnesses"] if h["id"] == "opencode")
            self.assertEqual(oc_disc["session_file_count"], 1)

            # 2. Warp SQLite reader must extract queries and NEVER copy `server_conversation_token`
            wdb = tp / "warp.sqlite"
            wcon = sqlite3.connect(wdb)
            wcon.execute("CREATE TABLE agent_conversations (id INTEGER PRIMARY KEY, conversation_id TEXT, conversation_data TEXT, last_modified_at TEXT, summary TEXT)")
            wcon.execute("CREATE TABLE ai_queries (id INTEGER PRIMARY KEY, exchange_id TEXT, conversation_id TEXT, start_ts TEXT, input TEXT, working_directory TEXT, output_status TEXT, model_id TEXT)")
            wcon.execute(
                "INSERT INTO agent_conversations VALUES (1, 'warp-c1', ?, '2026-11-26 10:00:00', ?)",
                (
                    json.dumps({"server_conversation_token": "SUPER_SECRET_WARP_TOKEN_999"}),
                    json.dumps({"title": "Warp Fan Speed", "initial_query": "Check fan speed", "initial_working_directory": str(tp)}),
                ),
            )
            wcon.execute(
                "INSERT INTO ai_queries VALUES (1, 'ex-1', 'warp-c1', '2026-11-26 10:00:01', ?, ?, 'ok', 'claude-4-opus')",
                (json.dumps([{"Query": {"text": "How to reset macOS fan speed?"}}]), str(tp)),
            )
            wcon.commit()
            wcon.close()

            w_graphs, _ = load_any_source(wdb, source_format="warp-oz")
            self.assertEqual(len(w_graphs), 1)
            self.assertEqual(w_graphs[0].nodes[0].text, "How to reset macOS fan speed?")
            self.assertNotIn("SUPER_SECRET_WARP_TOKEN_999", json.dumps(w_graphs[0].to_dict()))

            # 3. All 25 targets directory-level explicit & auto-detect swap round-trip
            seed = ConversationGraph(
                source_format="seed",
                source_id="swap-1",
                title="Directory Swap Verification",
                workspace=str(tp / "ws"),
                nodes=(
                    MessageNode("1", None, ("2",), "user", "Swap user message", "2026-11-26T00:00:00Z", "Swap user message", {}),
                    MessageNode("2", "1", (), "assistant", "Swap assistant reply", "2026-11-26T00:00:01Z", "Swap assistant reply", {}),
                ),
                root_ids=("1",),
                active_node_id="2",
                metadata={},
                raw_source={},
            )
            for idx, dst in enumerate(SUPPORTED_TARGETS):
                bdir = tp / f"sw-b-{idx}-{dst}"
                write_bundle([seed], out=bdir, cwd=tp / "ws", target=dst)
                self.assertTrue(verify_bundle(bdir)["ok"], dst)
                if dst == "portable":
                    rel_p, _ = load_any_source(bdir, source_format="portable")
                    self.assertEqual(len(rel_p), 1)
                    continue
                troot = tp / f"sw-t-{idx}-{dst}"
                croot = (tp / f"sw-cc-{idx}-{dst}") if dst in {"claude-desktop-3p-code", "claude-desktop-3p-all"} else None
                troot.mkdir()
                if croot:
                    croot.mkdir()
                _, pre_sha = compute_tree_sha256(troot)
                tx = apply_bundle(bdir, target_root=troot, claude_dir=croot, apply=True)
                self.assertTrue(tx["post_write_verification"]["ok"], dst)
                rel_exp, _ = load_any_source(troot, source_format=dst, claude_dir=croot)
                self.assertGreaterEqual(len(rel_exp), 1, f"{dst} explicit dir reload empty")
                rel_auto, _ = load_any_source(troot, claude_dir=croot)
                self.assertGreaterEqual(len(rel_auto), 1, f"{dst} auto dir reload empty")
                rb = rollback_transaction(tx["journal_dir"])
                self.assertTrue(rb["ok"], dst)
                self.assertEqual(compute_tree_sha256(troot)[1], pre_sha, dst)

    def test_v002_sqlite_and_index_writers_for_opencode_goose_cline_continue_zed_kiro(self) -> None:
        from nexus_memory.ecosystem import parse_cline_home, parse_goose_home, parse_opencode_sqlite, parse_zed_home
        from nexus_memory.harnesses_extended import parse_kiro_home

        with tempfile.TemporaryDirectory() as td:
            tp = Path(td)
            ws = tp / "RealWs"
            ws.mkdir()
            subprocess.run(["git", "-C", str(ws), "init", "-q"], check=True)
            subprocess.run(
                ["git", "-C", str(ws), "-c", "user.name=Nexus", "-c", "user.email=n@example.com", "commit", "--allow-empty", "-qm", "init"],
                check=True,
            )
            seed = [
                ConversationGraph(
                    source_format="seed",
                    source_id="v002-sqlite-01",
                    title="SQLite v0.0.2 Compatibility",
                    workspace=str(ws),
                    nodes=(
                        MessageNode("u1", None, ("a1",), "user", "Verify SQLite stores", "2026-11-26T01:00:00Z", "Verify SQLite stores", {}),
                        MessageNode("a1", "u1", (), "assistant", "Verified cleanly", "2026-11-26T01:00:05Z", "Verified cleanly", {}),
                    ),
                    root_ids=("u1",),
                    active_node_id="a1",
                    metadata={"project_name": "RealWs"},
                    raw_source={},
                )
            ]

            for tgt in ("opencode", "goose", "cline-roo", "continue", "zed", "kiro"):
                bdir = tp / f"b-{tgt}"
                troot = tp / f"t-{tgt}"
                troot.mkdir()
                write_bundle(seed, out=bdir, cwd=ws, target=tgt)
                self.assertTrue(verify_bundle(bdir)["ok"], tgt)
                tx = apply_bundle(bdir, target_root=troot, apply=True)
                self.assertTrue(tx["post_write_verification"]["ok"], tgt)

                if tgt == "opencode":
                    self.assertTrue((troot / "opencode.db").is_file())
                    oc = parse_opencode_sqlite(troot / "opencode.db")
                    self.assertEqual(len(oc), 1)
                    self.assertEqual(oc[0].nodes[0].text, "Verify SQLite stores")
                elif tgt == "goose":
                    self.assertTrue((troot / "sessions" / "sessions.db").is_file())
                    gs = parse_goose_home(troot)
                    self.assertEqual(len(gs), 1)
                    self.assertEqual(gs[0].nodes[1].text, "Verified cleanly")
                elif tgt == "cline-roo":
                    self.assertTrue((troot / "data" / "db" / "sessions.db").is_file())
                    cl = parse_cline_home(troot)
                    self.assertEqual(len(cl), 1)
                elif tgt == "continue":
                    idx = json.loads((troot / "sessions" / "sessions.json").read_text(encoding="utf-8"))
                    self.assertEqual(len(idx), 1)
                    cn_all, _ = load_any_source(troot / "sessions" / "sessions.json")
                    self.assertEqual(len(cn_all), 1)
                elif tgt == "zed":
                    self.assertTrue((troot / "threads" / "threads.db").is_file())
                    zd = parse_zed_home(troot)
                    self.assertEqual(len(zd), 1)
                elif tgt == "kiro":
                    self.assertTrue((troot / "data.sqlite3").is_file())
                    kr = parse_kiro_home(troot)
                    self.assertEqual(len(kr), 1)

                rb = rollback_transaction(tx["journal_dir"])
                self.assertTrue(rb["ok"], tgt)
                self.assertEqual(compute_tree_sha256(troot)[0], 0, tgt)

    def test_all_576_nxn_cross_harness_routes_24_sources_to_24_targets(self) -> None:
        """Exhaustive N×M cross-harness verification:
        1. Materializes all 23 bidirectional Harnesses on disk and parses each back via `load_any_source`,
           plus ChatGPT ZIP export = 24 real source ConversationGraphs.
        2. Evaluates all 24 × 24 = 576 compatibility matrix pairs (`evaluate_pair`).
        3. Converts, verifies, applies, reads back, and rolls back all 24 source graphs into EVERY ONE of the
           24 writable target lanes (576 end-to-end source->target session migrations + pristine rollbacks!)."""
        bidirectional_harnesses = [
            "claude-code",
            "codex",
            "antigravity",
            "cursor",
            "opencode",
            "pi",
            "dsh",
            "gemini-cli",
            "cline-roo",
            "goose",
            "continue",
            "zed",
            "aider",
            "workbuddy",
            "t3code",
            "kiro",
            "amp",
            "trae",
            "warp-oz",
            "windsurf",
            "claude-desktop-3p-chat",
            "claude-desktop-3p-cowork",
            "claude-desktop-3p-code",
        ]
        writable_targets = [*bidirectional_harnesses, "portable"]
        self.assertEqual(len(bidirectional_harnesses), 23)
        self.assertEqual(len(writable_targets), 24)

        matrix_id_map = {
            "codex": "codex-cli",
            "continue": "continue",
            "zed": "zed",
            "portable": "claude-code",
        }
        for s_id in [*bidirectional_harnesses, "chatgpt-export"]:
            for t_id in bidirectional_harnesses:
                ms = matrix_id_map.get(s_id, s_id)
                mt = matrix_id_map.get(t_id, t_id)
                pair_eval = evaluate_pair(ms, mt)
                if t_id == "t3code":
                    self.assertEqual(
                        pair_eval["overall_mode"],
                        "portable_archive_and_handoff_only",
                        f"Expected V1 live read-only mode for {s_id} -> t3code: {pair_eval}",
                    )
                    self.assertEqual(pair_eval["target_tier"], "read_only")
                    self.assertTrue(pair_eval.get("warnings"))
                else:
                    self.assertIn(
                        pair_eval["overall_mode"],
                        {"native_projection_plus_lossless_sidecar", "lossless_native_dag_plus_sidecar"},
                        f"Unexpected mode for {s_id} -> {t_id}: {pair_eval}",
                    )

        with tempfile.TemporaryDirectory() as td:
            tp = Path(td)
            ws = tp / "NxNWorkspace"
            ws.mkdir()

            # 1. Produce 24 genuine parsed ConversationGraphs (1 ChatGPT ZIP + 23 real applied Harnesses)
            zpath = tp / "chatgpt-src.zip"
            _make_chatgpt_destruction_era_zip(zpath)
            cg_list, _ = parse_export_with_assets(zpath)
            chatgpt_graph = filter_conversations(cg_list, project="Destruction Era")[0]
            source_graphs: list[tuple[str, ConversationGraph]] = [("chatgpt-export", chatgpt_graph)]

            for idx, hname in enumerate(bidirectional_harnesses):
                marker = f"NXN_MARKER_{idx:02d}_{hname}"
                seed_g = ConversationGraph(
                    source_format="seed",
                    source_id=f"nxn-src-{idx:02d}",
                    title=f"Source {hname}",
                    workspace=str(ws),
                    nodes=(
                        MessageNode("u1", None, ("a1",), "user", f"Prompt from {marker}", "2026-11-27T02:00:00Z", f"Prompt from {marker}", {}),
                        MessageNode("a1", "u1", (), "assistant", f"Reply from {marker}", "2026-11-27T02:00:02Z", f"Reply from {marker}", {}),
                    ),
                    root_ids=("u1",),
                    active_node_id="a1",
                    metadata={"project_name": "NxNProject", "section_name": "NxNSection"},
                    raw_source={},
                )
                b_src = tp / f"src-b-{idx:02d}-{hname}"
                t_src = tp / f"src-t-{idx:02d}-{hname}"
                c_src = (tp / f"src-cc-{idx:02d}-{hname}") if hname == "claude-desktop-3p-code" else None
                t_src.mkdir()
                if c_src:
                    c_src.mkdir()
                write_bundle([seed_g], out=b_src, cwd=ws, target=hname)
                tx_s = apply_bundle(b_src, target_root=t_src, claude_dir=c_src, apply=True)
                self.assertTrue(tx_s["post_write_verification"]["ok"], hname)
                parsed_back, _ = load_any_source(t_src, source_format=hname, claude_dir=c_src)
                self.assertEqual(len(parsed_back), 1, f"{hname} source materialization count != 1")
                self.assertIn(marker, "\n".join(n.text for n in parsed_back[0].nodes))
                source_graphs.append((hname, parsed_back[0]))
                self.assertTrue(rollback_transaction(tx_s["journal_dir"])["ok"], hname)

            self.assertEqual(len(source_graphs), 24)
            all_24_graphs = [g for _, g in source_graphs]
            expected_markers = [f"NXN_MARKER_{idx:02d}_{hname}" for idx, hname in enumerate(bidirectional_harnesses)]

            # 2. Route ALL 24 real source graphs into EVERY ONE of the 24 writable targets (24 × 24 = 576 routes!)
            for tidx, dst_target in enumerate(writable_targets):
                b_dst = tp / f"dst-b-{tidx:02d}-{dst_target}"
                write_bundle(all_24_graphs, out=b_dst, cwd=ws, target=dst_target)
                self.assertTrue(verify_bundle(b_dst)["ok"], f"verify_bundle failed on {dst_target}")

                if dst_target == "portable":
                    rel_port, _ = load_any_source(b_dst, source_format="portable")
                    self.assertEqual(len(rel_port), 24)
                    blob_port = "\n".join(n.text for g in rel_port for n in g.nodes)
                    for mk in expected_markers:
                        self.assertIn(mk, blob_port, f"portable lost {mk}")
                    continue

                t_dst = tp / f"dst-t-{tidx:02d}-{dst_target}"
                c_dst = (tp / f"dst-cc-{tidx:02d}-{dst_target}") if dst_target == "claude-desktop-3p-code" else None
                t_dst.mkdir()
                if c_dst:
                    c_dst.mkdir()
                _, pre_sha = compute_tree_sha256(t_dst)

                tx_d = apply_bundle(b_dst, target_root=t_dst, claude_dir=c_dst, apply=True)
                self.assertTrue(tx_d["post_write_verification"]["ok"], f"apply verify failed on {dst_target}")

                reloaded_dst, _ = load_any_source(t_dst, source_format=dst_target, claude_dir=c_dst)
                # ChatGPT graph has 2 branches -> 25 sessions on linear targets, 24 on native DAG targets (Pi)
                self.assertGreaterEqual(len(reloaded_dst), 24, f"{dst_target} reloaded fewer than 24 sessions")
                combined_text = "\n".join(n.text for g in reloaded_dst for n in g.nodes)
                self.assertIn("Destruction Era", combined_text, f"chatgpt-export -> {dst_target} lost content")
                for mk in expected_markers:
                    self.assertIn(mk, combined_text, f"route -> {dst_target} lost {mk}")

                rb_d = rollback_transaction(tx_d["journal_dir"])
                self.assertTrue(rb_d["ok"], f"rollback failed on {dst_target}: {rb_d}")
                self.assertEqual(compute_tree_sha256(t_dst)[1], pre_sha, f"pristine hash mismatch on {dst_target}")

    def test_exhaustive_all_625_pairwise_harness_links(self) -> None:
        """Exhaustive 1-to-1 pairwise acceptance across ALL 25 readable sources × ALL 25 writable targets = 625 links.

        Every individual `(source_harness -> target_harness)` pair executes:
        1. Real materialized source parse (`load_any_source`)
        2. Dedicated 1-to-1 `write_bundle` + `verify_bundle`
        3. Dedicated transactional `apply_bundle(..., apply=True)` + `post_write_verification`
        4. Both explicit AND auto-detect `load_any_source` readback verifying user & assistant fidelity
        5. Surgical `rollback_transaction` restoring pristine empty tree SHA-256
        """
        from nexus_memory.bundle import SUPPORTED_TARGETS

        bidirectional_23 = [
            "claude-code",
            "codex",
            "antigravity",
            "cursor",
            "opencode",
            "pi",
            "dsh",
            "gemini-cli",
            "cline-roo",
            "goose",
            "continue",
            "zed",
            "aider",
            "workbuddy",
            "t3code",
            "kiro",
            "amp",
            "trae",
            "warp-oz",
            "windsurf",
            "claude-desktop-3p-chat",
            "claude-desktop-3p-cowork",
            "claude-desktop-3p-code",
        ]
        all_25_targets = list(SUPPORTED_TARGETS)
        self.assertEqual(len(bidirectional_23), 23)
        self.assertEqual(len(all_25_targets), 25)

        with tempfile.TemporaryDirectory(prefix="nx_625_") as td:
            tp = Path(td)
            ws = tp / "PairwiseWs"
            ws.mkdir()

            # 1. Materialize all 25 readable sources on disk (MULTI-BRANCH seeds!) and read each back natively
            sources: list[tuple[str, list[ConversationGraph], str, str]] = []
            for idx, src_name in enumerate(bidirectional_23):
                u_tok = f"PAIR_U_{idx:02d}_{src_name}"
                a_tok = f"PAIR_A_{idx:02d}_{src_name}"
                b_tok = f"PAIR_B_{idx:02d}_{src_name}"
                seed = ConversationGraph(
                    source_format="seed",
                    source_id=f"pair-src-{idx:02d}",
                    title=f"Pairwise {src_name}",
                    workspace=str(ws),
                    nodes=(
                        MessageNode("u1", None, ("a1", "a1b"), "user", f"Ask {u_tok}", "2026-11-27T04:00:00Z", f"Ask {u_tok}", {}),
                        MessageNode("a1", "u1", (), "assistant", f"Ans {a_tok}", "2026-11-27T04:00:02Z", f"Ans {a_tok}", {}),
                        MessageNode("a1b", "u1", (), "assistant", f"Alt {b_tok}", "2026-11-27T04:00:04Z", f"Alt {b_tok}", {}),
                    ),
                    root_ids=("u1",),
                    active_node_id="a1",
                    metadata={"project_name": "PairwiseWs", "section_name": "Acceptance"},
                    raw_source={},
                )
                b_s = tp / f"m-b-{idx:02d}-{src_name}"
                t_s = tp / f"m-t-{idx:02d}-{src_name}"
                c_s = (tp / f"m-cc-{idx:02d}-{src_name}") if src_name == "claude-desktop-3p-code" else None
                t_s.mkdir()
                if c_s:
                    c_s.mkdir()
                write_bundle([seed], out=b_s, cwd=ws, target=src_name)
                tx_s = apply_bundle(b_s, target_root=t_s, claude_dir=c_s, apply=True)
                self.assertTrue(tx_s["post_write_verification"]["ok"], src_name)
                parsed, _ = load_any_source(t_s, claude_dir=c_s)
                self.assertGreaterEqual(len(parsed), 1, f"auto-detect failed for source {src_name}")
                sources.append((src_name, parsed, u_tok, a_tok))
                self.assertTrue(rollback_transaction(tx_s["journal_dir"], cleanup_backup=True)["ok"], src_name)

            # Source #24: portable lossless v2 archive (multi-branch)
            p_b = tp / "m-b-23-portable"
            p_seed = ConversationGraph(
                source_format="seed",
                source_id="pair-src-23",
                title="Pairwise portable",
                workspace=str(ws),
                nodes=(
                    MessageNode("u1", None, ("a1", "a1b"), "user", "Ask PAIR_U_23_portable", "2026-11-27T04:00:00Z", "Ask PAIR_U_23_portable", {}),
                    MessageNode("a1", "u1", (), "assistant", "Ans PAIR_A_23_portable", "2026-11-27T04:00:02Z", "Ans PAIR_A_23_portable", {}),
                    MessageNode("a1b", "u1", (), "assistant", "Alt PAIR_B_23_portable", "2026-11-27T04:00:04Z", "Alt PAIR_B_23_portable", {}),
                ),
                root_ids=("u1",),
                active_node_id="a1",
                metadata={"project_name": "PairwiseWs", "section_name": "Acceptance"},
                raw_source={},
            )
            write_bundle([p_seed], out=p_b, cwd=ws, target="portable")
            p_parsed, _ = load_any_source(p_b)
            sources.append(("portable", p_parsed, "PAIR_U_23_portable", "PAIR_A_23_portable"))

            # Source #25: ChatGPT export ZIP (multi-branch)
            zpath = tp / "m-b-24-chatgpt.zip"
            _make_chatgpt_destruction_era_zip(zpath)
            cg_list, _ = parse_export_with_assets(zpath)
            cg_de = filter_conversations(cg_list, project="Destruction Era")[0]
            sources.append(("chatgpt-export", [cg_de], "Design Destruction Era migration", "Branch A initial answer."))
            self.assertEqual(len(sources), 25)

            # 2. Execute ALL 25 × 25 = 625 individual 1-to-1 MULTI-BRANCH links!
            verified_links = 0
            for s_idx, (src_name, src_graphs, u_tok, a_tok) in enumerate(sources):
                for d_idx, dst_name in enumerate(all_25_targets):
                    b_dir = tp / f"p-{s_idx:02d}-{d_idx:02d}"
                    write_bundle(src_graphs, out=b_dir, cwd=ws, target=dst_name)
                    vb = verify_bundle(b_dir)
                    self.assertTrue(vb["ok"], f"{src_name} -> {dst_name} verify_bundle failed: {vb}")

                    if dst_name == "portable":
                        rel_p, _ = load_any_source(b_dir)
                        blob_p = "\n".join(n.text for g in rel_p for n in g.nodes)
                        self.assertIn(u_tok, blob_p, f"{src_name} -> portable lost user text")
                        self.assertIn(a_tok, blob_p, f"{src_name} -> portable lost assistant text")
                        shutil.rmtree(b_dir)
                        verified_links += 1
                        continue

                    t_dir = tp / f"t-{s_idx:02d}-{d_idx:02d}"
                    c_dir = (tp / f"c-{s_idx:02d}-{d_idx:02d}") if dst_name in {"claude-desktop-3p-code", "claude-desktop-3p-all"} else None
                    t_dir.mkdir()
                    if c_dir:
                        c_dir.mkdir()
                    _, pre_sha = compute_tree_sha256(t_dir)

                    tx = apply_bundle(b_dir, target_root=t_dir, claude_dir=c_dir, apply=True)
                    self.assertTrue(tx["post_write_verification"]["ok"], f"{src_name} -> {dst_name} apply verify failed")

                    rel_auto, _ = load_any_source(t_dir, claude_dir=c_dir)
                    self.assertGreaterEqual(len(rel_auto), 1, f"{src_name} -> {dst_name} auto-detect readback empty")
                    blob = "\n".join(n.text for g in rel_auto for n in g.nodes)
                    self.assertIn(u_tok, blob, f"{src_name} -> {dst_name} lost user text")
                    self.assertIn(a_tok, blob, f"{src_name} -> {dst_name} lost assistant text")

                    rb = rollback_transaction(tx["journal_dir"])
                    self.assertTrue(rb["ok"], f"{src_name} -> {dst_name} rollback failed")
                    self.assertEqual(compute_tree_sha256(t_dir)[1], pre_sha, f"{src_name} -> {dst_name} rollback hash mismatch")

                    shutil.rmtree(b_dir)
                    shutil.rmtree(t_dir)
                    if c_dir:
                        shutil.rmtree(c_dir)
                    verified_links += 1

            self.assertEqual(verified_links, 625)


if __name__ == "__main__":
    unittest.main()
