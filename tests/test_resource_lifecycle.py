"""Regression tests for backup auto-pruning, post-verify cleanup, streaming I/O, and memory reclamation."""

from __future__ import annotations

import hashlib
import io
import json
import os
import tempfile
import threading
import time
import urllib.error
import urllib.request
from pathlib import Path

import pytest

from nexus_memory.bundle import write_bundle
from nexus_memory.cli import main as cli_main
from nexus_memory.desktop_ui import start_desktop_server
from nexus_memory.lifecycle import (
    cleanup_transaction_backup,
    delete_bundle_dir,
    get_process_memory_mb,
    prune_reclaimable_storage,
    reclaim_memory,
    scan_reclaimable_storage,
)
from nexus_memory.model import ConversationGraph, MessageNode
from nexus_memory.security import atomic_copy_file, atomic_write_json, atomic_write_stream, sha256_file
from nexus_memory.transaction import apply_bundle, rollback_transaction


def _sample_graph(idx: int = 1) -> ConversationGraph:
    u_id = f"u-{idx}"
    a_id = f"a-{idx}"
    return ConversationGraph(
        source_format="portable",
        source_id=f"lifecycle-conv-{idx}",
        title=f"Lifecycle Test Conversation {idx}",
        workspace="/tmp/lifecycle-ws",
        nodes=(
            MessageNode(
                node_id=u_id,
                parent_id=None,
                child_ids=(a_id,),
                role="user",
                text=f"Please migrate lifecycle test #{idx}.",
                timestamp="2026-11-28T00:00:00Z",
                content=f"Please migrate lifecycle test #{idx}.",
                raw_record={},
            ),
            MessageNode(
                node_id=a_id,
                parent_id=u_id,
                child_ids=(),
                role="assistant",
                text=f"Completed lifecycle migration #{idx} cleanly.",
                timestamp="2026-11-28T00:00:01Z",
                content=f"Completed lifecycle migration #{idx} cleanly.",
                raw_record={},
            ),
        ),
        root_ids=(u_id,),
        active_node_id=a_id,
        metadata={},
        raw_source={},
    )


def test_streaming_io_and_compact_json_primitives(tmp_path: Path) -> None:
    src = tmp_path / "big.bin"
    payload = os.urandom(3 * 1024 * 1024 + 77)  # > 3 MiB
    src.write_bytes(payload)
    expected_sha = hashlib.sha256(payload).hexdigest()
    assert sha256_file(src) == expected_sha

    dst = tmp_path / "copied.bin"
    written = atomic_copy_file(src, dst, mode=0o600)
    assert written == len(payload)
    assert sha256_file(dst) == expected_sha

    stream_dst = tmp_path / "streamed.bin"
    written_s = atomic_write_stream(stream_dst, io.BytesIO(payload), mode=0o600)
    assert written_s == len(payload)
    assert sha256_file(stream_dst) == expected_sha

    # Streaming JSON writer (pretty and compact)
    obj = {"items": [{"k": i, "text": "中文-测试-" + str(i)} for i in range(400)]}
    pretty_p = tmp_path / "pretty.json"
    compact_p = tmp_path / "compact.json"
    atomic_write_json(pretty_p, obj, compact=False)
    atomic_write_json(compact_p, obj, compact=True)
    assert json.loads(pretty_p.read_text(encoding="utf-8")) == obj
    assert json.loads(compact_p.read_text(encoding="utf-8")) == obj
    assert compact_p.stat().st_size < pretty_p.stat().st_size


def test_auto_prune_and_post_verify_backup_cleanup(tmp_path: Path) -> None:
    bundle_dir = tmp_path / "bundle-1"
    target_dir = tmp_path / "target-claude"
    write_bundle([_sample_graph(1)], out=bundle_dir, cwd="/tmp/lifecycle-ws", target="claude-code")

    # 1. Frequent applies (5x with rename + auto_prune_keep=2) must keep at most 2 active .tar.gz backups!
    tx_dirs: list[Path] = []
    for i in range(5):
        res = apply_bundle(
            bundle_dir,
            target_root=target_dir,
            apply=True,
            on_collision="rename",
            auto_prune_keep=2,
        )
        assert res["post_write_verification"]["ok"] is True
        tx_dirs.append(Path(res["journal_dir"]))
        time.sleep(0.02)

    inv = scan_reclaimable_storage(extra_roots=[bundle_dir], include_temp=False, include_desktop=False)
    assert inv["summary"]["total_transaction_count"] == 5
    assert inv["summary"]["active_backup_count"] == 2
    # Target files must still be completely intact
    assert len(list((target_dir / "projects").rglob("*.jsonl"))) == 5

    # 2. cleanup_backup_after_verify=True cleans backup archive immediately after readback verify passes
    bundle_2 = tmp_path / "bundle-2"
    target_2 = tmp_path / "target-claude-2"
    write_bundle([_sample_graph(2)], out=bundle_2, cwd="/tmp/lifecycle-ws", target="claude-code")
    res2 = apply_bundle(
        bundle_2,
        target_root=target_2,
        apply=True,
        cleanup_backup_after_verify=True,
    )
    assert res2["post_write_verification"]["ok"] is True
    assert res2["backup_cleaned"] is True
    assert not Path(res2["backup_archive"]).exists()
    assert (Path(res2["journal_dir"]) / "transaction.json").is_file()
    assert len(list((target_2 / "projects").rglob("*.jsonl"))) == 1

    # 3. Manual confirm & remove entire verified bundle (and safety refusal on arbitrary directory)
    cln = cleanup_transaction_backup(res2["journal_dir"], remove_bundle=True)
    assert cln["ok"] is True
    assert cln["removed_bundle"] is True
    assert not bundle_2.exists()
    assert len(list((target_2 / "projects").rglob("*.jsonl"))) == 1

    unsafe_dir = tmp_path / "not-a-nexus-bundle"
    unsafe_dir.mkdir()
    (unsafe_dir / "important.txt").write_text("do not delete", encoding="utf-8")
    with pytest.raises(ValueError):
        delete_bundle_dir(unsafe_dir)
    assert (unsafe_dir / "important.txt").is_file()


def test_rollback_with_cleanup_backup_and_cli_cleanup(tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    bundle_dir = tmp_path / "bundle-rb"
    target_dir = tmp_path / "target-rb"
    write_bundle([_sample_graph(3)], out=bundle_dir, cwd="/tmp/lifecycle-ws", target="claude-code")

    res = apply_bundle(bundle_dir, target_root=target_dir, apply=True)
    tx_dir = Path(res["journal_dir"])
    assert Path(res["backup_archive"]).is_file()

    # Rollback with cleanup_backup=True restores exact pre-apply state AND deletes spent backup tar.gz
    rb = rollback_transaction(tx_dir, cleanup_backup=True)
    assert rb["ok"] is True
    assert rb["backup_cleanup"]["ok"] is True
    assert not Path(res["backup_archive"]).exists()
    assert not list(target_dir.rglob("*.jsonl"))

    # CLI `cleanup` dry-run & apply on another bundle
    bundle_cli = tmp_path / "bundle-cli"
    target_cli = tmp_path / "target-cli"
    write_bundle([_sample_graph(4)], out=bundle_cli, cwd="/tmp/lifecycle-ws", target="claude-code")
    res_cli = apply_bundle(bundle_cli, target_root=target_cli, apply=True)
    tx_cli = Path(res_cli["journal_dir"])

    rc_dry = cli_main(["cleanup", "--tx-dir", str(tx_cli)])
    assert rc_dry == 0
    dry_out = json.loads(capsys.readouterr().out)
    assert dry_out["dry_run"] is True
    assert Path(res_cli["backup_archive"]).is_file()

    rc_real = cli_main(["cleanup", "--tx-dir", str(tx_cli), "--apply"])
    assert rc_real == 0
    real_out = json.loads(capsys.readouterr().out)
    assert real_out["dry_run"] is False
    assert not Path(res_cli["backup_archive"]).exists()


def test_repeated_migrations_bounded_memory_and_desktop_api(tmp_path: Path, monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setenv("NEXUS_NO_BROWSER", "1")
    monkeypatch.setenv("NEXUS_SKIP_STARTUP_PRUNE", "1")

    # 1. Verify memory reclamation & bounded RSS across 12 repeated migrations
    reclaim_memory()
    rss_start = get_process_memory_mb()
    assert rss_start > 0
    for i in range(12):
        b = tmp_path / f"mem-bundle-{i}"
        t = tmp_path / f"mem-target-{i}"
        write_bundle([_sample_graph(100 + i)], out=b, cwd="/tmp/lifecycle-ws", target="claude-code")
        res = apply_bundle(b, target_root=t, apply=True, cleanup_backup_after_verify=True)
        assert res["post_write_verification"]["ok"] is True
        delete_bundle_dir(b)
    mem_info = reclaim_memory()
    assert mem_info["after_rss_mb"] > 0
    # Repeated small migrations must not leak more than 80 MB
    assert (mem_info["after_rss_mb"] - rss_start) < 80.0

    # 2. Verify Desktop API `/api/storage`, `/api/cleanup`, single-instance viewer, and job result eviction
    srv, base_url, token = start_desktop_server(port=0)
    th = threading.Thread(target=srv.serve_forever, daemon=True)
    th.start()
    try:
        def _req(path: str, body: dict | None = None) -> dict:
            data = json.dumps(body).encode("utf-8") if body is not None else None
            req = urllib.request.Request(
                base_url.rstrip("/") + path,
                data=data,
                headers={"X-Nexus-Token": token, "Content-Type": "application/json"},
                method="POST" if body is not None else "GET",
            )
            with urllib.request.urlopen(req, timeout=10) as resp:
                return json.loads(resp.read().decode("utf-8"))

        st_inv = _req("/api/storage")
        assert st_inv["schema"] == "nexus-memory.storage-inventory.v1"
        assert st_inv["summary"]["process_rss_mb"] > 0

        mem_res = _req("/api/cleanup", {"mode": "reclaim_memory"})
        assert "after_rss_mb" in mem_res

        # Open viewer twice: first viewer server must be shut down cleanly (zero leaked viewer servers!)
        vb1 = tmp_path / "viewer-b1"
        vb2 = tmp_path / "viewer-b2"
        write_bundle([_sample_graph(201)], out=vb1, cwd="/tmp/lifecycle-ws", target="claude-code")
        write_bundle([_sample_graph(202)], out=vb2, cwd="/tmp/lifecycle-ws", target="claude-code")

        v1 = _req("/api/open-viewer", {"bundle": str(vb1)})
        with urllib.request.urlopen(v1["url"], timeout=5) as r1:
            assert r1.status == 200

        v2 = _req("/api/open-viewer", {"bundle": str(vb2)})
        with urllib.request.urlopen(v2["url"], timeout=5) as r2:
            assert r2.status == 200

        # First viewer server should now be closed (connection refused)
        with pytest.raises((urllib.error.URLError, OSError)):
            urllib.request.urlopen(v1["url"], timeout=2)

        # Async job result eviction after delivery
        started = _req("/api/jobs/preview", {"source": str(vb1), "source_format": "portable", "target": "codex"})
        jid = started["job_id"]
        first_done = None
        for _ in range(100):
            snap = _req(f"/api/jobs/{jid}")
            if snap["status"] == "done":
                first_done = snap
                break
            time.sleep(0.05)
        assert first_done is not None
        assert first_done["result"] is not None
        second_poll = _req(f"/api/jobs/{jid}")
        assert second_poll["result"] is None
        assert second_poll.get("result_delivered") is True
    finally:
        close_fn = getattr(srv.RequestHandlerClass, "_close_active_viewer", None)
        if callable(close_fn):
            close_fn()
        srv.shutdown()
        srv.server_close()


def test_prune_temp_sandbox_dir(tmp_path: Path) -> None:
    # Create a real Nexus-prefixed sandbox dir in OS temp dir and ensure prune removes it safely
    sb = Path(tempfile.gettempdir()) / f"nexus-memory-sandbox-test-{os.getpid()}"
    sb.mkdir(parents=True, exist_ok=True)
    (sb / "dummy.txt").write_text("sandbox test data", encoding="utf-8")
    try:
        res = prune_reclaimable_storage(
            clean_sandboxes=True,
            sandbox_max_age_hours=0,
            clean_bundles=False,
            include_desktop=False,
            include_temp=True,
            dry_run=False,
        )
        assert res["ok"] is True
        assert not sb.exists()
    finally:
        if sb.exists():
            import shutil

            shutil.rmtree(sb, ignore_errors=True)


def test_large_payload_streaming_bounded_rss_and_sqlite_lock_resilience(tmp_path: Path) -> None:
    """Verify 48 MiB binary streaming stays constant-RAM and SQLite transient/exclusive locks never corrupt DBs."""
    import sqlite3

    # 1. 48 MiB binary file streaming SHA-256 + atomic copy + tar.gz rollback stays tightly bounded in RAM
    reclaim_memory()
    rss_start = get_process_memory_mb()
    big_file = tmp_path / "large-48mb.bin"
    chunk = os.urandom(1024 * 1024)  # 1 MiB reusable block
    h_exp = hashlib.sha256()
    with big_file.open("wb") as fh:
        for _ in range(48):
            fh.write(chunk)
            h_exp.update(chunk)
    expected_sha = h_exp.hexdigest()

    assert sha256_file(big_file) == expected_sha
    copied = tmp_path / "large-48mb-copy.bin"
    assert atomic_copy_file(big_file, copied) == 48 * 1024 * 1024
    assert sha256_file(copied) == expected_sha
    mem_after = reclaim_memory()
    # Constant-RAM streaming must NOT spike RSS by 48 MiB+
    assert (mem_after["after_rss_mb"] - rss_start) < 35.0
    big_file.unlink()
    copied.unlink()

    # 2. SQLite transient lock resilience (simulating live T3 Code app briefly holding a write lock)
    b1 = tmp_path / "b-t3-lock-1"
    b2 = tmp_path / "b-t3-lock-2"
    t3_root = tmp_path / "t3-live-lock"
    write_bundle([_sample_graph(501)], out=b1, cwd="/tmp/lifecycle-ws", target="t3code")
    tx1 = apply_bundle(b1, target_root=t3_root, apply=True)
    assert tx1["post_write_verification"]["ok"] is True

    db_path = t3_root / "userdata" / "statev2.sqlite"
    assert db_path.is_file()
    write_bundle([_sample_graph(502)], out=b2, cwd="/tmp/lifecycle-ws", target="t3code")

    lock_ready = threading.Event()

    def _hold_brief_lock() -> None:
        conn = sqlite3.connect(str(db_path), isolation_level=None)
        try:
            conn.execute("BEGIN EXCLUSIVE")
            lock_ready.set()
            time.sleep(0.4)
            conn.execute("ROLLBACK")
        finally:
            conn.close()

    locker = threading.Thread(target=_hold_brief_lock, daemon=True)
    locker.start()
    assert lock_ready.wait(timeout=5)
    # apply_bundle's SQLite busy timeout must wait cleanly for the brief lock to release and succeed without corruption
    tx2 = apply_bundle(b2, target_root=t3_root, apply=True, cleanup_backup_after_verify=True)
    locker.join(timeout=5)
    assert tx2["post_write_verification"]["ok"] is True
    # Confirm integrity_check passes on the target SQLite DB
    chk = sqlite3.connect(f"file:{db_path}?mode=ro", uri=True)
    try:
        assert chk.execute("PRAGMA integrity_check").fetchone()[0] == "ok"
    finally:
        chk.close()


def test_resource_plane_mcp_instructions_and_per_harness_skills_deploy_and_rollback(tmp_path: Path) -> None:
    """Verify transactional deployment + collision protection + exact rollback for Skills, sanitized MCP & Instructions."""
    from nexus_memory.resources import scan_resources

    ws = tmp_path / "ws"
    sk_dir = ws / ".claude" / "skills" / "demo-deploy-skill"
    sk_dir.mkdir(parents=True)
    (sk_dir / "SKILL.md").write_text("---\nname: demo-deploy-skill\ndescription: deploy test\n---\nBody\n", encoding="utf-8")
    (ws / ".mcp.json").write_text(
        json.dumps(
            {
                "mcpServers": {
                    "shared-srv": {"command": "npx", "args": ["-y", "shared-mcp"], "env": {"API_KEY": "sk-secret-value-123456"}},
                    "new-srv": {"url": "https://example.invalid/mcp", "headers": {"Authorization": "Bearer tok-secret-999"}},
                }
            }
        ),
        encoding="utf-8",
    )
    (ws / "CLAUDE.md").write_text("# Team Guide\nDo not leak sk-ant-SECRETKEY12345678901234567890.\n", encoding="utf-8")
    res = scan_resources(home=tmp_path / "empty-home", project_dir=ws)

    # 1. Claude Code target with pre-existing settings.json containing an overlapping MCP server (`shared-srv`) + unrelated user settings
    b_cc = tmp_path / "b-cc-res"
    write_bundle([_sample_graph(601)], out=b_cc, cwd=ws, target="claude-code", resources=res)
    t_cc = tmp_path / "t-cc"
    t_cc.mkdir()
    orig_settings = {
        "theme": "dark",
        "mcpServers": {"shared-srv": {"command": "my-custom-cmd", "env": {"MY_REAL_KEY": "keep-untouched"}}},
    }
    orig_bytes = json.dumps(orig_settings, indent=2).encode("utf-8")
    (t_cc / "settings.json").write_bytes(orig_bytes)

    # 1a. Collision `refuse` must fail BEFORE mutating settings.json
    with pytest.raises(FileExistsError):
        apply_bundle(b_cc, target_root=t_cc, include_skills=True, include_mcp=True, include_instructions=True, on_collision="refuse", apply=True)
    assert (t_cc / "settings.json").read_bytes() == orig_bytes

    # 1b. Collision `rename` preserves user's `shared-srv` & `theme`, adds `shared-srv-nexus` + `new-srv` (secret-stripped!), deploys skills & instructions
    tx_cc = apply_bundle(b_cc, target_root=t_cc, include_skills=True, include_mcp=True, include_instructions=True, on_collision="rename", apply=True)
    assert tx_cc["post_write_verification"]["ok"] is True
    merged = json.loads((t_cc / "settings.json").read_text(encoding="utf-8"))
    assert merged["theme"] == "dark"
    assert merged["mcpServers"]["shared-srv"]["env"]["MY_REAL_KEY"] == "keep-untouched"
    assert "shared-srv-nexus" in merged["mcpServers"]
    assert "new-srv" in merged["mcpServers"]
    assert "sk-secret-value-123456" not in json.dumps(merged)
    assert "tok-secret-999" not in json.dumps(merged)
    assert (t_cc / "skills" / "demo-deploy-skill" / "SKILL.md").is_file()
    inst_files = list((t_cc / "instructions").glob("*CLAUDE.md"))
    assert len(inst_files) == 1
    assert "SECRETKEY12345678901234567890" not in inst_files[0].read_text(encoding="utf-8")

    # 1c. Exact pristine rollback restores original settings.json byte-for-byte & deletes deployed skills/instructions
    rb = rollback_transaction(tx_cc["journal_dir"], cleanup_backup=True)
    assert rb["ok"] is True
    assert (t_cc / "settings.json").read_bytes() == orig_bytes
    assert not (t_cc / "skills" / "demo-deploy-skill" / "SKILL.md").exists()
    assert not list(t_cc.glob("instructions/*"))

    # 2. Pi target installs skills into `agent/skills/` (per-harness path!) and Codex installs `config.nexus-mcp.toml`
    b_pi = tmp_path / "b-pi-res"
    write_bundle([_sample_graph(602)], out=b_pi, cwd=ws, target="pi", resources=res)
    t_pi = tmp_path / "t-pi"
    tx_pi = apply_bundle(b_pi, target_root=t_pi, include_skills=True, apply=True)
    assert tx_pi["post_write_verification"]["ok"] is True
    assert (t_pi / "agent" / "skills" / "demo-deploy-skill" / "SKILL.md").is_file()
    assert rollback_transaction(tx_pi["journal_dir"], cleanup_backup=True)["ok"] is True

    b_cx = tmp_path / "b-cx-res"
    write_bundle([_sample_graph(603)], out=b_cx, cwd=ws, target="codex", resources=res)
    t_cx = tmp_path / "t-cx"
    tx_cx = apply_bundle(b_cx, target_root=t_cx, include_mcp=True, apply=True)
    assert tx_cx["post_write_verification"]["ok"] is True
    toml_txt = (t_cx / "config.nexus-mcp.toml").read_text(encoding="utf-8")
    assert "[mcp_servers.shared-srv]" in toml_txt
    assert "sk-secret-value-123456" not in toml_txt
    assert rollback_transaction(tx_cx["journal_dir"], cleanup_backup=True)["ok"] is True


def test_cli_query_and_repeatable_session_id_not_truncated_before_filter_and_matrix_split(tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    """Ensure `--query` / repeatable `--session-id` filter BEFORE `--limit`, and verify Continue/Zed split in matrix."""
    from nexus_memory.cli import main as cli_main
    from nexus_memory.matrix import build_matrix_data, evaluate_pair

    # 1. Matrix split verification + backwards-compatible alias
    mdata = build_matrix_data()
    ids = [h["id"] for h in mdata["harnesses"]]
    assert "continue" in ids and "zed" in ids and "continue-zed-kiro" not in ids
    assert evaluate_pair("continue", "zed")["overall_mode"] == "native_projection_plus_lossless_sidecar"
    assert evaluate_pair("continue-zed-kiro", "claude-code")["source"] == "continue"

    # 2. Create 3 sessions in a Claude Code store where target keyword is in the 3rd session
    g1 = _sample_graph(701)
    g2 = _sample_graph(702)
    g3 = ConversationGraph(
        source_format="chatgpt_export",
        source_id="needle-target-703",
        title="Target SQLite Needle Session",
        workspace=str(tmp_path),
        nodes=(
            MessageNode("u1", None, ("a1",), "user", "UNIQUE_NEEDLE_QUERY_703", "2026-11-28T01:00:00Z", "UNIQUE_NEEDLE_QUERY_703", {}),
            MessageNode("a1", "u1", (), "assistant", "Found needle 703", "2026-11-28T01:00:02Z", "Found needle 703", {}),
        ),
        root_ids=("u1",),
        active_node_id="a1",
        metadata={},
        raw_source={},
    )
    b_src = tmp_path / "b-src"
    t_src = tmp_path / "t-src"
    write_bundle([g1, g2, g3], out=b_src, cwd=tmp_path, target="codex")
    apply_bundle(b_src, target_root=t_src, apply=True)

    # Inspect with --query + --limit 1 MUST find g3 even though it is 3rd in the store!
    rc = cli_main(["inspect", str(t_src), "--from", "codex", "--query", "UNIQUE_NEEDLE_QUERY_703", "--limit", "1"])
    assert rc == 0
    out_q = json.loads(capsys.readouterr().out)
    assert out_q["conversation_count"] == 1
    assert "Target SQLite Needle" in (out_q["conversations"][0]["title"] or "")

    # Inspect with repeatable --session-id selecting 2 specific sessions out of 3
    rc_all = cli_main(["inspect", str(t_src), "--from", "codex"])
    assert rc_all == 0
    all_ids = [c["source_id"] for c in json.loads(capsys.readouterr().out)["conversations"]]
    assert len(all_ids) == 3
    rc_two = cli_main(["inspect", str(t_src), "--from", "codex", "--session-id", all_ids[0], "--session-id", all_ids[2]])
    assert rc_two == 0
    picked = json.loads(capsys.readouterr().out)
    assert picked["conversation_count"] == 2
    assert {c["source_id"] for c in picked["conversations"]} == {all_ids[0], all_ids[2]}
