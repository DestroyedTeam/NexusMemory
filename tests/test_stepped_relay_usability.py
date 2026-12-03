"""Multi-hop stepped relay & real-world usability regression suite for Nexus Memory.

Verifies three core real-world questions across all supported Harnesses:
1. Can real installed Harnesses actually load, index, and use migrated data?
2. After 1-hop AND multi-hop stepped relays (A -> B -> C -> ... -> N), are sessions
   intact, unduplicated, unbloated, auto-detectable, and SQLite-valid?
3. Can migrated sessions be continued/renamed/exported/served cleanly afterwards?

All 29 relay hops (14-hop CLI chain + 10-hop Desktop/IDE/3P chain + 5-hop forked DAG chain)
run on every OS (macOS, Linux, Windows) for full pipeline + auto-detect + SQLite integrity.
Whenever a real vendor CLI binary is installed on the host, the corresponding hop ALSO runs
that real binary in an isolated disposable HOME/XDG/CODEX_HOME/CLAUDE_CONFIG_DIR sandbox
with zero API keys, zero network/LLM calls, and zero mutations to user data.
"""

from __future__ import annotations

import base64
import http.server
import json
import os
import re
import shutil
import socket
import sqlite3
import subprocess
import tempfile
import threading
import time
import unittest
import urllib.request
from pathlib import Path
from typing import Any, Callable

from nexus_memory.bundle import write_bundle
from nexus_memory.codex import build_codex_rollouts, parse_rollout
from nexus_memory.ecosystem import load_any_source, parse_aider_history, parse_dsh_directory
from nexus_memory.model import ConversationGraph, MessageNode
from nexus_memory.transaction import apply_bundle, verify_bundle

ANCHORS = (
    "SQLITE_BUSY_SNAPSHOT",
    "PRAGMA wal_checkpoint(TRUNCATE)",
    "并发写入竞争",
    "anchor_code_94721",
)

FORK_ANCHORS = (
    "ROOT_FORK_ANCHOR",
    "BRANCH_ALPHA_WAL",
    "BRANCH_ALPHA_DONE",
    "BRANCH_BETA_MMAP",
    "BRANCH_BETA_DONE",
)


def _make_git_workspace(root: Path) -> Path:
    ws = root / "RelayWorkspace"
    ws.mkdir(parents=True, exist_ok=True)
    subprocess.run(["git", "-C", str(ws), "init", "-q"], check=True)
    subprocess.run(
        [
            "git",
            "-C",
            str(ws),
            "-c",
            "user.name=Nexus",
            "-c",
            "user.email=nexus@example.com",
            "commit",
            "--allow-empty",
            "-qm",
            "init",
        ],
        check=True,
    )
    return ws


def _isolated_env(home_dir: Path) -> dict[str, str]:
    env = dict(os.environ)
    env.update(
        {
            "HOME": str(home_dir),
            "XDG_DATA_HOME": str(home_dir / ".local/share"),
            "XDG_CONFIG_HOME": str(home_dir / ".config"),
            "XDG_STATE_HOME": str(home_dir / ".local/state"),
            "CODEX_HOME": str(home_dir / ".codex"),
            "DSH_HOME": str(home_dir / ".dsh"),
            "CLAUDE_CONFIG_DIR": str(home_dir / ".claude"),
        }
    )
    for secret_k in ("OPENAI_API_KEY", "ANTHROPIC_API_KEY", "GEMINI_API_KEY", "DEEPSEEK_API_KEY", "KIRO_API_KEY"):
        env.pop(secret_k, None)
    return env


def _make_rich_seed(ws: Path) -> list[ConversationGraph]:
    return [
        ConversationGraph(
            source_format="chatgpt_export",
            source_id="seed-wal-debug-001",
            title="排查 SQLite WAL 并发锁与 checkpoint 卡死",
            workspace=str(ws),
            nodes=(
                MessageNode(
                    "u1",
                    None,
                    ("a1",),
                    "user",
                    "我在高并发写入时遇到 SQLITE_BUSY_SNAPSHOT 和并发写入竞争，应该怎么排查？标识 anchor_code_94721。",
                    "2026-11-28T01:00:00Z",
                    "我在高并发写入时遇到 SQLITE_BUSY_SNAPSHOT 和并发写入竞争，应该怎么排查？标识 anchor_code_94721。",
                    {},
                ),
                MessageNode(
                    "a1",
                    "u1",
                    ("t1",),
                    "assistant",
                    "先检查是否有长读事务阻塞 checkpoint，再执行：\n```sql\nPRAGMA busy_timeout = 5000;\nPRAGMA wal_checkpoint(TRUNCATE);\n```\n同时检查 Python 端是否漏了 `conn.commit()`。",
                    "2026-11-28T01:00:10Z",
                    [
                        {"type": "thinking", "thinking": "先分析 SQLite WAL 读锁与 writer 饥饿的关系。"},
                        {
                            "type": "text",
                            "text": "先检查是否有长读事务阻塞 checkpoint，再执行：\n```sql\nPRAGMA busy_timeout = 5000;\nPRAGMA wal_checkpoint(TRUNCATE);\n```\n同时检查 Python 端是否漏了 `conn.commit()`。",
                        },
                        {"type": "tool_use", "id": "tc_1", "name": "read_file", "input": {"path": "src/db.py"}},
                    ],
                    {},
                ),
                MessageNode(
                    "t1",
                    "a1",
                    ("a2",),
                    "tool",
                    '{"status":"ok","wal_frames":4096,"busy_timeout":0}',
                    "2026-11-28T01:00:15Z",
                    [{"type": "tool_result", "tool_use_id": "tc_1", "content": '{"status":"ok","wal_frames":4096,"busy_timeout":0}'}],
                    {},
                ),
                MessageNode(
                    "a2",
                    "t1",
                    ("u2",),
                    "assistant",
                    "果然，`busy_timeout` 为 0 且 WAL 积压了 4096 frames。开启 `BEGIN IMMEDIATE` 并调大 `busy_timeout` 即可解决。",
                    "2026-11-28T01:00:25Z",
                    "果然，`busy_timeout` 为 0 且 WAL 积压了 4096 frames。开启 `BEGIN IMMEDIATE` 并调大 `busy_timeout` 即可解决。",
                    {},
                ),
                MessageNode(
                    "u2",
                    "a2",
                    ("a3",),
                    "user",
                    "谢谢！请给我一段 Python 校验脚本。",
                    "2026-11-28T01:00:40Z",
                    "谢谢！请给我一段 Python 校验脚本。",
                    {},
                ),
                MessageNode(
                    "a3",
                    "u2",
                    (),
                    "assistant",
                    "```python\nimport sqlite3\ncon = sqlite3.connect('app.db', timeout=10)\nprint(con.execute('PRAGMA wal_checkpoint(TRUNCATE)').fetchall())\n```",
                    "2026-11-28T01:00:50Z",
                    "```python\nimport sqlite3\ncon = sqlite3.connect('app.db', timeout=10)\nprint(con.execute('PRAGMA wal_checkpoint(TRUNCATE)').fetchall())\n```",
                    {},
                ),
            ),
            root_ids=("u1",),
            active_node_id="a3",
            metadata={"project_name": "RelayWorkspace", "section_name": "SQLite Ops"},
            raw_source={},
        )
    ]


def _make_forked_seed(ws: Path) -> list[ConversationGraph]:
    return [
        ConversationGraph(
            source_format="chatgpt_export",
            source_id="seed-fork-001",
            title="多分支分叉会话测试",
            workspace=str(ws),
            nodes=(
                MessageNode("u1", None, ("a1",), "user", "请对比 WAL 和 mmap 方案 ROOT_FORK_ANCHOR", "2026-11-28T02:00:00Z", "请对比 WAL 和 mmap 方案 ROOT_FORK_ANCHOR", {}),
                MessageNode("a1", "u1", ("u2a", "u2b"), "assistant", "好的，可以从两条分支深入讨论。", "2026-11-28T02:00:05Z", "好的，可以从两条分支深入讨论。", {}),
                MessageNode("u2a", "a1", ("a2a",), "user", "分支 A：深入 WAL 模式 BRANCH_ALPHA_WAL", "2026-11-28T02:00:10Z", "分支 A：深入 WAL 模式 BRANCH_ALPHA_WAL", {}),
                MessageNode("a2a", "u2a", (), "assistant", "WAL 适合并发读写 BRANCH_ALPHA_DONE", "2026-11-28T02:00:15Z", "WAL 适合并发读写 BRANCH_ALPHA_DONE", {}),
                MessageNode("u2b", "a1", ("a2b",), "user", "分支 B：深入 mmap 方案 BRANCH_BETA_MMAP", "2026-11-28T02:00:20Z", "分支 B：深入 mmap 方案 BRANCH_BETA_MMAP", {}),
                MessageNode("a2b", "u2b", (), "assistant", "mmap 减少系统调用开销 BRANCH_BETA_DONE", "2026-11-28T02:00:25Z", "mmap 减少系统调用开销 BRANCH_BETA_DONE", {}),
            ),
            root_ids=("u1",),
            active_node_id="a2a",
            metadata={"project_name": "RelayWorkspace"},
            raw_source={},
        )
    ]


def _check_sqlite(db: Path) -> tuple[bool, str]:
    if not db.is_file():
        return False, f"missing {db.name}"
    con = sqlite3.connect(str(db))
    try:
        ic = con.execute("PRAGMA integrity_check").fetchone()[0]
        fk = len(con.execute("PRAGMA foreign_key_check").fetchall())
        return ic == "ok" and fk == 0, f"ic={ic}, fk={fk}"
    finally:
        con.close()


def _stats(graphs: list[ConversationGraph], anchors: tuple[str, ...]) -> dict[str, Any]:
    joined = "\n".join((n.text or "") for g in graphs for n in g.nodes)
    missing = [a for a in anchors if a not in joined]
    return {
        "sessions": len(graphs),
        "nodes": sum(len(g.nodes) for g in graphs),
        "chars": len(joined),
        "missing": missing,
    }


def _verify_codex(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    if not shutil.which("codex"):
        return True, "binary_not_installed(schema_ok)"
    r = subprocess.run(["codex", "migrate-rollouts", "--apply", "--json"], env=env, cwd=str(ws), capture_output=True, text=True, timeout=25)
    db = troot / "state_5.sqlite"
    hdb = troot / "thread_history_1.sqlite"
    if r.returncode != 0 or not db.is_file():
        return False, f"rc={r.returncode} db={db.is_file()} hdb={hdb.is_file()} err={r.stderr[:120]}"
    if hdb.is_file():
        con = sqlite3.connect(str(db))
        try:
            rows = con.execute("SELECT title, first_user_message FROM threads").fetchall()
        finally:
            con.close()
        hcon = sqlite3.connect(str(hdb))
        try:
            turns = hcon.execute("SELECT count(*) FROM thread_turns").fetchone()[0]
            items = hcon.execute("SELECT count(*) FROM thread_items").fetchone()[0]
        finally:
            hcon.close()
        title = rows[0][0] if rows else ""
        fum = rows[0][1] if rows else ""
        ok = bool(rows) and bool((title or "").strip()) and bool((fum or "").strip()) and turns >= 2 and items >= 4
        return ok, f"codex-live threads={len(rows)} title={title[:20]!r} turns={turns} items={items}"
    # Native Codex 0.173+ paginated rollout: `migrate-rollouts` reports `already_paginated`, so verify via real `codex app-server`!
    outcomes = json.loads(r.stdout).get("outcomes") or []
    if not outcomes or outcomes[0].get("status") != "already_paginated":
        return False, f"unexpected outcomes without hdb: {outcomes}"
    tid = str(manifest["target_sessions"][0]["session_id"])
    proc = subprocess.Popen(
        ["codex", "app-server"],
        env=env,
        cwd=str(ws),
        stdin=subprocess.PIPE,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    try:
        assert proc.stdin is not None and proc.stdout is not None
        def _rpc(mid: int, method: str, params: dict[str, Any]) -> dict[str, Any]:
            proc.stdin.write(json.dumps({"jsonrpc": "2.0", "id": mid, "method": method, "params": params}) + "\n")
            proc.stdin.flush()
            while True:
                line = proc.stdout.readline()
                if not line:
                    raise RuntimeError("EOF from codex app-server")
                obj = json.loads(line)
                if obj.get("id") == mid:
                    return obj
        _rpc(1, "initialize", {"clientInfo": {"name": "nexus-relay-verify", "version": "1.0"}})
        rr = _rpc(2, "thread/read", {"threadId": tid, "includeTurns": True})
        th = (rr.get("result") or {}).get("thread") or {}
        turns_list = th.get("turns") or []
        item_cnt = sum(len(t.get("items") or []) for t in turns_list)
        ok = len(turns_list) >= 2 and item_cnt >= 4
        return ok, f"codex-app-server historyMode={th.get('historyMode')} turns={len(turns_list)} items={item_cnt}"
    finally:
        proc.terminate()
        try:
            proc.wait(timeout=5)
        except subprocess.TimeoutExpired:
            proc.kill()


def _verify_claude(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    jls = sorted(troot.rglob("*.jsonl"))
    roles: list[str] = []
    if jls:
        for ln in jls[0].read_text(encoding="utf-8").splitlines():
            if ln.strip():
                obj = json.loads(ln)
                if obj.get("type") in ("user", "assistant"):
                    roles.append(obj["type"])
    consec_dups = sum(1 for a, b in zip(roles, roles[1:]) if a == b)
    if consec_dups != 0 or len(roles) < 2:
        return False, f"roles={len(roles)} consec_dups={consec_dups}"
    if not shutil.which("claude"):
        return True, f"binary_not_installed(roles={len(roles)}, consec_dups=0)"
    sid = manifest["target_sessions"][0]["session_id"]
    captured: list[str] = []

    class _Loopback400(http.server.BaseHTTPRequestHandler):
        protocol_version = "HTTP/1.1"

        def _reply(self) -> None:
            ln = int(self.headers.get("Content-Length", "0"))
            if ln > 0:
                captured.append(self.rfile.read(ln).decode("utf-8", errors="replace"))
            resp = json.dumps({"type": "error", "error": {"type": "invalid_request_error", "message": "offline loopback stop"}}).encode("utf-8")
            self.send_response(400)
            self.send_header("Content-Type", "application/json")
            self.send_header("Content-Length", str(len(resp)))
            self.send_header("Connection", "close")
            self.end_headers()
            self.wfile.write(resp)

        do_POST = _reply
        do_GET = _reply

        def log_message(self, *args: object) -> None:
            pass

    srv = http.server.ThreadingHTTPServer(("127.0.0.1", 0), _Loopback400)
    port = srv.server_address[1]
    threading.Thread(target=srv.serve_forever, daemon=True).start()
    try:
        cc_env = {
            **env,
            "ANTHROPIC_API_KEY": "sk-ant-offline-loopback",
            "ANTHROPIC_BASE_URL": f"http://127.0.0.1:{port}",
            "CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC": "1",
            "DISABLE_TELEMETRY": "1",
        }
        r = subprocess.run(
            ["claude", "--bare", "-p", "--resume", sid, "hi"],
            env=cc_env,
            cwd=str(ws),
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=20,
        )
    finally:
        srv.shutdown()
        srv.server_close()
    comb = (r.stdout or "") + "\n" + (r.stderr or "")
    found = ("No conversation found" not in comb) and bool(captured) and ("SQLITE_BUSY_SNAPSHOT" in captured[0])
    return found, f"claude-live found={found} wire_reqs={len(captured)} roles={len(roles)} consec_dups=0 sessions_dir={(troot / 'sessions').is_dir()}"


def _verify_opencode(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any], *, anchors: tuple[str, ...] = ANCHORS) -> tuple[bool, str]:
    sq_ok, sq_msg = _check_sqlite(troot / "opencode.db")
    if not sq_ok:
        return False, sq_msg
    if not shutil.which("opencode"):
        return True, f"binary_not_installed({sq_msg})"
    r1 = subprocess.run(["opencode", "--standalone", "session", "list"], env=env, cwd=str(ws), capture_output=True, text=True, timeout=30)
    sids = [wf["opencode_session_id"] for wf in tx["written_files"] if wf.get("opencode_session_id")]
    exps: list[str] = []
    for sid in sids:
        r2 = subprocess.run(["opencode", "--standalone", "session", "export", sid], env=env, cwd=str(ws), capture_output=True, text=True, timeout=30)
        if r2.returncode == 0:
            exps.append(r2.stdout)
    joined = "\n".join(exps)
    ok = r1.returncode == 0 and len(exps) == len(sids) and all(a in joined for a in anchors)
    return ok, f"opencode-live {sq_msg} sessions={len(sids)} exported={len(exps)}"


def _verify_goose(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    sq_ok, sq_msg = _check_sqlite(troot / "sessions/sessions.db")
    if not sq_ok:
        return False, sq_msg
    if not shutil.which("goose"):
        return True, f"binary_not_installed({sq_msg})"
    r1 = subprocess.run(["goose", "session", "list"], env=env, capture_output=True, text=True, timeout=25)
    gsid = next((wf["goose_session_id"] for wf in tx["written_files"] if wf.get("goose_session_id")), "")
    r2 = subprocess.run(["goose", "session", "export", "--session-id", gsid], env=env, capture_output=True, text=True, timeout=25)
    r3 = subprocess.run(["goose", "session", "rename", "--session-id", gsid, "--new-name", "SQLite WAL Relay"], env=env, capture_output=True, text=True, timeout=25)
    ok = r1.returncode == 0 and r2.returncode == 0 and ("SQLITE_BUSY_SNAPSHOT" in r2.stdout) and r3.returncode == 0
    return ok, f"goose-live {sq_msg} ls={r1.returncode} exp={r2.returncode} rename={r3.returncode}"


def _verify_cline(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    sq_ok, sq_msg = _check_sqlite(troot / "data/db/sessions.db")
    if not sq_ok:
        return False, sq_msg
    if not shutil.which("cline"):
        return True, f"binary_not_installed({sq_msg})"
    r = subprocess.run(
        ["cline", "--config", str(troot), "--data-dir", str(troot / "data"), "history", "--json"],
        env=env,
        capture_output=True,
        text=True,
        timeout=25,
    )
    items = json.loads(r.stdout) if (r.returncode == 0 and r.stdout.strip().startswith("[")) else []
    ok = r.returncode == 0 and len(items) >= 1 and bool(items[0].get("prompt"))
    return ok, f"cline-live {sq_msg} count={len(items)} prompt={items[0].get('prompt', '')[:24]!r}" if items else f"rc={r.returncode}"


def _verify_continue(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    if not shutil.which("cn"):
        return True, "binary_not_installed(schema_ok)"
    r = subprocess.run(["cn", "ls", "--json"], env=env, capture_output=True, text=True, timeout=25)
    ok = r.returncode == 0 and len(r.stdout.strip()) > 10
    return ok, f"cn-live rc={r.returncode} bytes={len(r.stdout)}"


def _verify_pi(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    if not shutil.which("pi"):
        return True, "binary_not_installed(schema_ok)"
    jl = next((troot / "agent/sessions").rglob("*.jsonl"))
    out_h = root / "pi.html"
    r = subprocess.run(["pi", "--export", str(jl), str(out_h)], env=env, capture_output=True, text=True, timeout=25)
    m = re.search(r'id="session-data"[^>]*>([^<]+)<', out_h.read_text(encoding="utf-8", errors="ignore")) if out_h.exists() else None
    dec = base64.b64decode(m.group(1).strip()).decode("utf-8", errors="replace") if m else ""
    ok = r.returncode == 0 and "SQLITE_BUSY_SNAPSHOT" in dec
    return ok, f"pi-live rc={r.returncode} decoded_bytes={len(dec)}"


def _verify_gemini(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    if not shutil.which("gemini"):
        return True, "binary_not_installed(schema_ok)"
    r = subprocess.run(
        ["gemini", "--list-sessions"],
        env={**env, "GEMINI_API_KEY": "offline-list-sessions-placeholder"},
        cwd=str(ws),
        capture_output=True,
        text=True,
        timeout=30,
    )
    ok = r.returncode == 0 and ("SQLITE_BUSY_SNAPSHOT" in r.stdout or "并发" in r.stdout)
    return ok, f"gemini-live rc={r.returncode}"


def _verify_dsh(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    dsh_bin_str = shutil.which("dsh")
    if not (dsh_bin_str and shutil.which("node")):
        return True, "binary_not_installed(schema_ok)"
    cat_js = Path(dsh_bin_str).resolve().parent.parent / "node_modules/@deepseek-ai/dsh-session-format-catalog/lib/index.js"
    if not cat_js.is_file():
        return True, "catalog_not_found(schema_ok)"
    decoded_rows = parse_dsh_directory(troot / "sessions")[0].raw_source["records"]
    r = subprocess.run(
        [
            "node",
            "-e",
            r"""const fs=require('node:fs');(async()=>{const m=await import(process.argv[1]);const c=m.sessionFormatCatalog;const rows=JSON.parse(fs.readFileSync(0,'utf8'));const res=c.createRestore(rows[0],{validation:'current',recovery:'strict'});for(const x of rows.slice(1))res.decodeRow(x);const f=res.finish();console.log(JSON.stringify({ok:true,events:f.events.length}));})();""",
            str(cat_js),
        ],
        input=json.dumps(decoded_rows),
        capture_output=True,
        text=True,
        timeout=15,
    )
    ok = r.returncode == 0 and '"ok":true' in r.stdout
    return ok, f"dsh-live rc={r.returncode} {r.stdout.strip()}"


def _verify_aider(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    hist = troot / ".aider.chat.history.md"
    if not hist.is_file():
        return False, "missing .aider.chat.history.md"
    if not shutil.which("aider"):
        return True, f"binary_not_installed(bytes={hist.stat().st_size})"
    r = subprocess.run(
        [
            "aider",
            "--model",
            "openai/gpt-4o-mini",
            "--api-key",
            "openai=sk-dummy-000000000000000000000000",
            "--restore-chat-history",
            "--no-gitignore",
            "--no-check-update",
            "--no-show-release-notes",
            "--no-analytics",
            "--no-pretty",
            "--yes-always",
            "--exit",
            "--dry-run",
            "--chat-history-file",
            str(hist),
        ],
        env=env,
        cwd=str(troot),
        stdin=subprocess.DEVNULL,
        capture_output=True,
        text=True,
        timeout=25,
    )
    return r.returncode == 0, f"aider-live rc={r.returncode} file_bytes={hist.stat().st_size}"


def _verify_amp(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    tfs = sorted(troot.rglob("T-*.json"))
    if not tfs:
        return False, "missing amp T-*.json"
    if not shutil.which("amp"):
        return True, f"binary_not_installed(files={len(tfs)})"
    r = subprocess.run(["amp", "--version"], env=env, capture_output=True, text=True, timeout=10)
    ok = r.returncode == 0 and "SQLITE_BUSY_SNAPSHOT" in tfs[0].read_text(encoding="utf-8")
    return ok, f"amp-live rc={r.returncode} files={len(tfs)}"


def _verify_t3code(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    db = troot / "userdata/statev2.sqlite"
    sq_ok, sq_msg = _check_sqlite(db)
    if not sq_ok:
        return False, sq_msg
    con = sqlite3.connect(str(db))
    try:
        t_cnt = con.execute("SELECT count(*) FROM orchestration_v2_projection_threads").fetchone()[0]
        m_cnt = con.execute("SELECT count(*) FROM orchestration_v2_projection_messages").fetchone()[0]
        migs = con.execute("SELECT count(*) FROM effect_sql_migrations").fetchone()[0]
    finally:
        con.close()
    if t_cnt < 1 or m_cnt < 2:
        return False, f"t={t_cnt} m={m_cnt}"
    t3_bin = shutil.which("t3") or str(Path.home() / ".local/bin/t3")
    if not Path(t3_bin).is_file():
        return True, f"binary_not_installed({sq_msg} t={t_cnt} m={m_cnt} migs={migs})"
    t3_copy = root / ".t3-serve"
    shutil.copytree(troot, t3_copy)
    with socket.socket() as s:
        s.bind(("127.0.0.1", 0))
        port = s.getsockname()[1]
    proc = subprocess.Popen(
        [t3_bin, "serve", "--base-dir", str(t3_copy), "--host", "127.0.0.1", "--port", str(port)],
        env=env,
        stdout=subprocess.PIPE,
        stderr=subprocess.PIPE,
        text=True,
    )
    http_ok = False
    try:
        for _ in range(40):
            try:
                with urllib.request.urlopen(f"http://127.0.0.1:{port}/", timeout=1) as resp:
                    if resp.status == 200:
                        http_ok = True
                        break
            except Exception:
                time.sleep(0.2)
    finally:
        proc.terminate()
        proc.wait(timeout=5)
    return http_ok, f"t3-live {sq_msg} t={t_cnt} m={m_cnt} migs={migs} http200={http_ok}"


def _verify_kiro(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    sq_ok, sq_msg = _check_sqlite(troot / "data.sqlite3")
    if not sq_ok:
        return False, sq_msg
    if not shutil.which("kiro-cli"):
        return True, f"binary_not_installed({sq_msg})"
    sid = manifest["target_sessions"][0]["session_id"]
    r = subprocess.run(
        ["kiro-cli", "chat", "--no-interactive", "--resume-id", sid],
        env=env,
        cwd=str(ws),
        capture_output=True,
        text=True,
        timeout=15,
    )
    comb = (r.stdout or "") + "\n" + (r.stderr or "")
    ok = ("Failed to open database" not in comb) and ("already exists" not in comb)
    return ok, f"kiro-live {sq_msg} db_open_ok={ok}"


def _verify_workbuddy(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    db = troot / "workbuddy.db"
    sq_ok, sq_msg = _check_sqlite(db)
    if not sq_ok:
        return False, sq_msg
    con = sqlite3.connect(str(db))
    try:
        cols = [r[1] for r in con.execute("PRAGMA table_info(sessions)").fetchall()]
        cnt = con.execute("SELECT count(*) FROM sessions").fetchone()[0]
    finally:
        con.close()
    ok = cnt >= 1 and len(cols) >= 42
    return ok, f"workbuddy {sq_msg} sessions={cnt} cols={len(cols)}"


def _verify_cursor(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    return _check_sqlite(troot / "User/globalStorage/state.vscdb")


def _verify_zed(root: Path, troot: Path, ws: Path, env: dict[str, str], manifest: dict[str, Any], tx: dict[str, Any]) -> tuple[bool, str]:
    db = troot / "threads/threads.db"
    if not db.is_file():
        db = troot / "threads.db"
    sq_ok, sq_msg = _check_sqlite(db)
    if not sq_ok:
        return False, sq_msg
    con = sqlite3.connect(str(db))
    try:
        cnt = con.execute("SELECT count(*) FROM threads").fetchone()[0]
    finally:
        con.close()
    return cnt >= 1, f"zed {sq_msg} threads={cnt}"


class SteppedRelayAndRealUsabilityTests(unittest.TestCase):
    def _run_hop(
        self,
        *,
        name: str,
        target: str,
        load_fmt: str,
        target_rel: str,
        graphs: list[ConversationGraph],
        ws: Path,
        verify_fn: Callable[..., tuple[bool, str]] | None,
        anchors: tuple[str, ...],
        max_char_bloat: int = 1200,
    ) -> list[ConversationGraph]:
        with tempfile.TemporaryDirectory(prefix=f"nm_rel_{name}_") as td:
            root = Path(td)
            env = _isolated_env(root)
            bdir = root / "bundle"
            troot = root / target_rel
            manifest = write_bundle(graphs, out=bdir, cwd=ws, target=target)
            self.assertTrue(verify_bundle(bdir)["ok"], f"[{name}] bundle verify failed")
            tx = apply_bundle(bdir, target_root=troot, apply=True)
            self.assertTrue(tx["post_write_verification"]["ok"], f"[{name}] post_write_verification failed")

            if verify_fn is not None:
                v_ok, v_detail = verify_fn(root, troot, ws, env, manifest, tx)
                self.assertTrue(v_ok, f"[{name}] real verifier failed: {v_detail}")

            auto_gs, _ = load_any_source(troot)
            exp_gs, _ = load_any_source(troot, source_format=load_fmt)
            ast = _stats(auto_gs, anchors)
            est = _stats(exp_gs, anchors)

            self.assertEqual(ast["sessions"], est["sessions"], f"[{name}] auto-detect session count mismatch: auto={ast} exp={est}")
            self.assertEqual(ast["nodes"], est["nodes"], f"[{name}] auto-detect node count mismatch: auto={ast} exp={est}")
            self.assertEqual(ast["missing"], [], f"[{name}] missing anchors after auto-detect readback: {ast['missing']}")
            self.assertLessEqual(ast["chars"], max_char_bloat, f"[{name}] unexpected text bloat: chars={ast['chars']} > {max_char_bloat}")
            return auto_gs

    def test_chain1_14_hop_real_cli_stepped_relay(self) -> None:
        """14-hop continuous stepped relay across all real CLI Harnesses and back to Codex."""
        with tempfile.TemporaryDirectory(prefix="nm_c1_ws_") as td:
            ws = _make_git_workspace(Path(td))
            cur = _make_rich_seed(ws)
            hops: list[tuple[str, str, str, str, Callable[..., tuple[bool, str]] | None]] = [
                ("01-codex", "codex", "codex", ".codex", _verify_codex),
                ("02-claude-code", "claude-code", "claude-code", ".claude", _verify_claude),
                ("03-opencode", "opencode", "opencode", ".local/share/opencode", _verify_opencode),
                ("04-goose", "goose", "goose", ".local/share/goose", _verify_goose),
                ("05-cline", "cline-roo", "cline", ".cline", _verify_cline),
                ("06-continue", "continue", "continue", ".continue", _verify_continue),
                ("07-pi", "pi", "pi", ".pi", _verify_pi),
                ("08-gemini-cli", "gemini-cli", "gemini-cli", ".gemini", _verify_gemini),
                ("09-dsh", "dsh", "dsh", ".dsh", _verify_dsh),
                ("10-aider", "aider", "aider", "aider_ws", _verify_aider),
                ("11-amp", "amp", "amp", ".local/share/amp", _verify_amp),
                ("12-t3code", "t3code", "t3code", ".t3", _verify_t3code),
                ("13-kiro", "kiro", "kiro", "Library/Application Support/kiro-cli", _verify_kiro),
                ("14-codex-return", "codex", "codex", ".codex", _verify_codex),
            ]
            for name, tgt, lfmt, rel, vfn in hops:
                cur = self._run_hop(
                    name=name,
                    target=tgt,
                    load_fmt=lfmt,
                    target_rel=rel,
                    graphs=cur,
                    ws=ws,
                    verify_fn=vfn,
                    anchors=ANCHORS,
                    max_char_bloat=900,
                )
            # Confirm zero secret/CLI banner leakage survived past aider hop into final codex return!
            final_text = "\n".join(n.text for g in cur for n in g.nodes)
            self.assertNotIn("--api-key", final_text)
            self.assertNotIn("Detected dumb terminal", final_text)
            self.assertNotIn("Restored previous conversation history", final_text)

    def test_chain2_10_hop_desktop_ide_3p_stepped_relay(self) -> None:
        """10-hop continuous stepped relay across Desktop, IDE & 3P Harnesses ending in real OpenCode CLI."""
        with tempfile.TemporaryDirectory(prefix="nm_c2_ws_") as td:
            ws = _make_git_workspace(Path(td))
            cur = _make_rich_seed(ws)
            hops: list[tuple[str, str, str, str, Callable[..., tuple[bool, str]] | None]] = [
                ("01-antigravity", "antigravity", "antigravity", ".gemini/antigravity", None),
                ("02-workbuddy", "workbuddy", "workbuddy", ".workbuddy", _verify_workbuddy),
                ("03-claude3p-cowork", "claude-desktop-3p-cowork", "claude-desktop-3p", "Library/Application Support/Claude", None),
                ("04-claude3p-code", "claude-desktop-3p-code", "claude-desktop-3p", "Library/Application Support/Claude", None),
                ("05-cursor", "cursor", "cursor", "Library/Application Support/Cursor", _verify_cursor),
                ("06-zed", "zed", "zed", "Library/Application Support/Zed", _verify_zed),
                ("07-trae", "trae", "trae", "Library/Application Support/Trae", None),
                ("08-warp-oz", "warp-oz", "warp-oz", ".warp", None),
                ("09-t3code", "t3code", "t3code", ".t3", _verify_t3code),
                ("10-opencode-final", "opencode", "opencode", ".local/share/opencode", _verify_opencode),
            ]
            for name, tgt, lfmt, rel, vfn in hops:
                cur = self._run_hop(
                    name=name,
                    target=tgt,
                    load_fmt=lfmt,
                    target_rel=rel,
                    graphs=cur,
                    ws=ws,
                    verify_fn=vfn,
                    anchors=ANCHORS,
                    max_char_bloat=900,
                )

    def test_chain3_5_hop_multibranch_forked_dag_relay(self) -> None:
        """5-hop multi-branch forked DAG relay proving both branches survive without collisions."""
        with tempfile.TemporaryDirectory(prefix="nm_c3_ws_") as td:
            ws = _make_git_workspace(Path(td))
            cur = _make_forked_seed(ws)
            hops: list[tuple[str, str, str, str, Callable[..., tuple[bool, str]] | None]] = [
                ("01-claude-code", "claude-code", "claude-code", ".claude", None),
                ("02-pi", "pi", "pi", ".pi", None),
                ("03-aider", "aider", "aider", "aider_ws", None),
                ("04-t3code", "t3code", "t3code", ".t3", _verify_t3code),
                ("05-opencode", "opencode", "opencode", ".local/share/opencode", lambda r, tr, w, e, m, t: _verify_opencode(r, tr, w, e, m, t, anchors=FORK_ANCHORS)),
            ]
            for name, tgt, lfmt, rel, vfn in hops:
                cur = self._run_hop(
                    name=name,
                    target=tgt,
                    load_fmt=lfmt,
                    target_rel=rel,
                    graphs=cur,
                    ws=ws,
                    verify_fn=vfn,
                    anchors=FORK_ANCHORS,
                    max_char_bloat=600,
                )
            self.assertEqual(len(cur), 2, "both fork branches must remain distinct sessions")

    # ---- Targeted unit regressions for every real defect caught in v0.2.5 ----

    def test_claude_code_auto_detect_with_sessions_coexistence(self) -> None:
        """Modern Claude Code 2.1.x creates ~/.claude/sessions/ alongside projects/."""
        with tempfile.TemporaryDirectory(prefix="nm_cc_coexist_") as td:
            root = Path(td)
            ws = _make_git_workspace(root)
            bdir = root / "b"
            troot = root / ".claude"
            write_bundle(_make_rich_seed(ws), out=bdir, cwd=ws, target="claude-code")
            apply_bundle(bdir, target_root=troot, apply=True)
            # Simulate Claude Code 2.1.x creating empty sessions/ + active PID json
            (troot / "sessions").mkdir(exist_ok=True)
            (troot / "sessions" / "99999.json").write_text(json.dumps({"pid": 99999, "cwd": str(ws)}), encoding="utf-8")
            auto_gs, _ = load_any_source(troot)
            self.assertEqual(len(auto_gs), 1)
            self.assertEqual(auto_gs[0].source_format, "claude_code_jsonl")
            self.assertIn("SQLITE_BUSY_SNAPSHOT", "\n".join(n.text for n in auto_gs[0].nodes))

    def test_cursor_explicit_format_missing_vscdb_returns_empty_not_io_error(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nm_cur_empty_") as td:
            d = Path(td) / "Cursor"
            (d / "User").mkdir(parents=True)
            gs, _ = load_any_source(d, source_format="cursor")
            self.assertEqual(gs, [])

    def test_aider_strips_restart_banner_api_key_and_preserves_multiline_user_prompt(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nm_aider_clean_") as td:
            root = Path(td)
            ws = _make_git_workspace(root)
            g = ConversationGraph(
                source_format="chatgpt_export",
                source_id="ml-1",
                title="Multiline User Prompt",
                workspace=str(ws),
                nodes=(
                    MessageNode("u1", None, ("a1",), "user", "Line one question\nLine two detail", "2026-11-28T01:00:00Z", "Line one question\nLine two detail", {}),
                    MessageNode("a1", "u1", (), "assistant", "Answer paragraph\n\n> Legit markdown quote", "2026-11-28T01:00:05Z", "Answer paragraph\n\n> Legit markdown quote", {}),
                ),
                root_ids=("u1",),
                active_node_id="a1",
                metadata={},
                raw_source={},
            )
            bdir = root / "b"
            write_bundle([g], out=bdir, cwd=ws, target="aider")
            apply_bundle(bdir, target_root=ws, apply=True)
            hist = ws / ".aider.chat.history.md"
            # Append realistic aider v0.86.2 restart banner with CLI --api-key echo
            hist.write_text(
                hist.read_text(encoding="utf-8")
                + "\n# aider chat started at 2026-12-01 21:26:56\n\n"
                + "> Detected dumb terminal\n"
                + "> /usr/local/bin/aider --api-key openai=sk-secret-must-not-leak --restore-chat-history\n"
                + "> Aider v0.86.2\n"
                + "> Restored previous conversation history.\n",
                encoding="utf-8",
            )
            parsed = parse_aider_history(hist)
            self.assertEqual(len(parsed.nodes), 2)
            self.assertEqual(parsed.nodes[0].role, "user")
            self.assertEqual(parsed.nodes[0].text, "Line one question\nLine two detail")
            self.assertEqual(parsed.nodes[1].role, "assistant")
            self.assertIn("> Legit markdown quote", parsed.nodes[1].text)
            self.assertNotIn("sk-secret-must-not-leak", parsed.nodes[1].text)
            self.assertNotIn("Restored previous conversation history", parsed.nodes[1].text)

    def test_codex_rollout_emits_native_turn_lifecycle_and_dedups_legacy_mirrors(self) -> None:
        with tempfile.TemporaryDirectory(prefix="nm_cx_unit_") as td:
            ws = Path(td)
            g = _make_rich_seed(ws)[0]
            sessions, _ = build_codex_rollouts(g, cwd=ws)
            self.assertEqual(len(sessions), 1)
            recs = sessions[0]["records"]
            ev_types = [(r["type"], (r.get("payload") or {}).get("type")) for r in recs]
            self.assertIn(("event_msg", "task_started"), ev_types)
            self.assertIn(("event_msg", "item_completed"), ev_types)
            self.assertIn(("event_msg", "task_complete"), ev_types)
            self.assertIn(("response_item", "function_call"), ev_types)
            self.assertIn(("response_item", "function_call_output"), ev_types)

            # Verify parse_rollout produces zero duplicates on modern rollout
            jl = ws / "modern.jsonl"
            jl.write_text("\n".join(json.dumps(r, ensure_ascii=False) for r in recs) + "\n", encoding="utf-8")
            parsed = parse_rollout(jl)
            user_nodes = [n for n in parsed.nodes if n.role == "user"]
            self.assertEqual(len(user_nodes), 2)

            # Verify legacy mirrored event_msg:user_message + response_item:message is deduplicated
            legacy_recs = [
                recs[0],
                {"timestamp": "2026-11-28T01:00:00Z", "type": "event_msg", "payload": {"type": "user_message", "message": "Hello dedup"}},
                {"timestamp": "2026-11-28T01:00:00Z", "type": "response_item", "payload": {"type": "message", "role": "user", "content": [{"type": "input_text", "text": "Hello dedup"}]}},
                {"timestamp": "2026-11-28T01:00:02Z", "type": "response_item", "payload": {"type": "message", "role": "assistant", "content": [{"type": "output_text", "text": "Hi back"}]}},
                {"timestamp": "2026-11-28T01:00:02Z", "type": "event_msg", "payload": {"type": "agent_message", "message": "Hi back"}},
            ]
            ljl = ws / "legacy.jsonl"
            ljl.write_text("\n".join(json.dumps(r, ensure_ascii=False) for r in legacy_recs) + "\n", encoding="utf-8")
            lparsed = parse_rollout(ljl)
            self.assertEqual([(n.role, n.text) for n in lparsed.nodes], [("user", "Hello dedup"), ("assistant", "Hi back")])


if __name__ == "__main__":
    unittest.main()
