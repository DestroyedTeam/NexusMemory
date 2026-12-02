#!/usr/bin/env python3
"""Build a Debian/Ubuntu `.deb` package for Nexus Memory (Rust v2 Live Engine + Python v0.0.1 fallback).

Works on Debian 12/13, Ubuntu 22.04/24.04+, Linux Mint, etc. across `amd64`, `arm64`, or universal `all`.
When compiled Rust release binaries are present (or passed via `--rust-bin-dir`), bundles all 5 Rust
binaries into `/usr/bin/`, installs a `systemd --user` `nexusd.service` unit, and embeds the open
Adapter SDK schema. Uninstall/prerm NEVER deletes user conversation history or `~/.nexus-memory`.
Uses `dpkg-deb --root-owner-group` when available on Linux, or writes an exact Debian `ar` archive
(`debian-binary` + `control.tar.gz` + `data.tar.gz`) in pure Python stdlib so it builds cleanly on macOS too.
"""

from __future__ import annotations

import argparse
import gzip
import io
import os
import platform
import shutil
import subprocess
import sys
import tarfile
import tempfile
import time
from pathlib import Path

RUST_BINARIES = (
    "nexus",
    "nexusd",
    "nexus-hook",
    "nexus-acp-proxy",
    "nexus-mcp-broker",
)

ICON_SVG = """<svg xmlns="http://www.w3.org/2000/svg" width="256" height="256" viewBox="0 0 256 256">
  <defs>
    <linearGradient id="bg" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#0B1120"/>
      <stop offset="50%" stop-color="#111C36"/>
      <stop offset="100%" stop-color="#1A274A"/>
    </linearGradient>
    <linearGradient id="accent" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0%" stop-color="#38BDF8"/>
      <stop offset="100%" stop-color="#818CF8"/>
    </linearGradient>
  </defs>
  <rect x="16" y="16" width="224" height="224" rx="52" fill="url(#bg)" stroke="url(#accent)" stroke-width="5"/>
  <path d="M80 90 L176 90 L128 176 Z" fill="none" stroke="url(#accent)" stroke-width="10" stroke-linejoin="round"/>
  <circle cx="80" cy="90" r="18" fill="#38BDF8"/>
  <circle cx="80" cy="90" r="8" fill="#F8FAFC"/>
  <circle cx="176" cy="90" r="18" fill="#38BDF8"/>
  <circle cx="176" cy="90" r="8" fill="#F8FAFC"/>
  <circle cx="128" cy="176" r="18" fill="#818CF8"/>
  <circle cx="128" cy="176" r="8" fill="#F8FAFC"/>
</svg>
"""

DESKTOP_ENTRY = """[Desktop Entry]
Type=Application
Name=Nexus Memory
GenericName=AI Harness Live Memory & Migration Console
Comment=Local-first, zero-AI live sync & deterministic migration across 25 AI agent Harnesses
Exec=/usr/bin/nexus-memory-desktop
Icon=nexus-memory
Terminal=false
Categories=Development;Utility;
Keywords=AI;Agent;Migration;Sync;Codex;Claude;Antigravity;T3Code;Cursor;Windsurf;
StartupNotify=true
"""

SYSTEMD_USER_UNIT = """[Unit]
Description=Nexus Memory v2 Local Live Sync & Lock Coordinator Daemon
After=default.target

[Service]
Type=simple
ExecStart=/usr/bin/nexusd
Restart=on-failure
RestartSec=2

[Install]
WantedBy=default.target
"""

PRERM_SCRIPT = """#!/bin/sh
set -e
# Non-destructive removal: NEVER deletes ~/.nexus-memory or any user Harness conversation history!
exit 0
"""

CLI_WRAPPER = """#!/usr/bin/env sh
set -eu
export PYTHONDONTWRITEBYTECODE=1
export PYTHONPATH="/usr/lib/nexus-memory${PYTHONPATH:+:$PYTHONPATH}"
exec python3 -m nexus_memory "$@"
"""

DESKTOP_WRAPPER = """#!/usr/bin/env sh
set -eu
export PYTHONDONTWRITEBYTECODE=1
export PYTHONPATH="/usr/lib/nexus-memory${PYTHONPATH:+:$PYTHONPATH}"
exec python3 -m nexus_memory.desktop_ui "$@"
"""


def _ar_entry(name: str, data: bytes, mtime: int) -> bytes:
    header = (
        f"{name:<16}"
        f"{mtime:<12}"
        f"{'0':<6}"
        f"{'0':<6}"
        f"{'100644':<8}"
        f"{len(data):<10}"
        "`\n"
    ).encode("ascii")
    assert len(header) == 60
    pad = b"\n" if len(data) % 2 == 1 else b""
    return header + data + pad


def _tar_gz_from_dir(root: Path, mtime: int) -> bytes:
    buf = io.BytesIO()
    with gzip.GzipFile(filename="", mode="wb", fileobj=buf, mtime=mtime) as gz:
        with tarfile.open(fileobj=gz, mode="w", format=tarfile.GNU_FORMAT) as tf:
            for item in sorted(root.rglob("*")):
                rel = "./" + item.relative_to(root).as_posix()
                info = tarfile.TarInfo(name=rel)
                info.uid = 0
                info.gid = 0
                info.uname = "root"
                info.gname = "root"
                info.mtime = mtime
                if item.is_dir():
                    info.type = tarfile.DIRTYPE
                    info.mode = 0o755
                    tf.addfile(info)
                elif item.is_file():
                    data = item.read_bytes()
                    info.type = tarfile.REGTYPE
                    info.size = len(data)
                    info.mode = 0o755 if os.access(item, os.X_OK) else 0o644
                    tf.addfile(info, io.BytesIO(data))
    return buf.getvalue()


def _detect_deb_arch() -> str:
    m = platform.machine().lower()
    if m in ("x86_64", "amd64"):
        return "amd64"
    if m in ("aarch64", "arm64"):
        return "arm64"
    return "all"


def _read_rust_version(repo_root: Path) -> str | None:
    cargo_toml = repo_root / "crates" / "nexus-core" / "Cargo.toml"
    if cargo_toml.is_file():
        for line in cargo_toml.read_text(encoding="utf-8").splitlines():
            s = line.strip()
            if s.startswith("version ="):
                return s.split("=", 1)[1].strip().strip('"')
    return None


def build_deb(
    repo_root: Path,
    out_dir: Path,
    *,
    rust_bin_dir: Path | None = None,
    arch_override: str | None = None,
    include_rust: bool = True,
) -> Path:
    sys.path.insert(0, str(repo_root / "src"))
    from nexus_memory import __version__ as py_version

    resolved_rust: Path | None = None
    if include_rust:
        cand = rust_bin_dir or (repo_root / "crates" / "nexus-core" / "target" / "release")
        # Only embed ELF Linux binaries on Linux or when explicitly requested via `--rust-bin-dir`
        if cand.is_dir() and all((cand / b).is_file() for b in RUST_BINARIES):
            if rust_bin_dir is not None or sys.platform.startswith("linux"):
                resolved_rust = cand

    version = (_read_rust_version(repo_root) if resolved_rust else None) or py_version
    arch = arch_override or (_detect_deb_arch() if resolved_rust else "all")

    out_dir.mkdir(parents=True, exist_ok=True)
    deb_path = out_dir / f"nexus-memory_{version}_{arch}.deb"

    with tempfile.TemporaryDirectory(prefix="nexus_deb_") as td:
        stage = Path(td) / "pkg"
        debian_dir = stage / "DEBIAN"
        lib_dir = stage / "usr" / "lib" / "nexus-memory" / "nexus_memory"
        bin_dir = stage / "usr" / "bin"
        systemd_dir = stage / "usr" / "lib" / "systemd" / "user"
        sdk_dir = stage / "usr" / "share" / "nexus-memory" / "sdk"
        apps_dir = stage / "usr" / "share" / "applications"
        icons_dir = stage / "usr" / "share" / "icons" / "hicolor" / "scalable" / "apps"
        doc_dir = stage / "usr" / "share" / "doc" / "nexus-memory"

        for d in (debian_dir, bin_dir, systemd_dir, sdk_dir, apps_dir, icons_dir, doc_dir):
            d.mkdir(parents=True, exist_ok=True)

        shutil.copytree(
            repo_root / "src" / "nexus_memory",
            lib_dir,
            ignore=shutil.ignore_patterns("__pycache__", "*.pyc"),
        )

        cli_bin = bin_dir / "nexus-memory"
        cli_bin.write_text(CLI_WRAPPER, encoding="utf-8")
        cli_bin.chmod(0o755)

        gui_bin = bin_dir / "nexus-memory-desktop"
        gui_bin.write_text(DESKTOP_WRAPPER, encoding="utf-8")
        gui_bin.chmod(0o755)

        if resolved_rust is not None:
            for bname in RUST_BINARIES:
                dst = bin_dir / bname
                shutil.copy2(resolved_rust / bname, dst)
                dst.chmod(0o755)
            (systemd_dir / "nexusd.service").write_text(SYSTEMD_USER_UNIT, encoding="utf-8")

        schema_src = repo_root / "schemas" / "nexus.adapter.v1.schema.json"
        if schema_src.is_file():
            shutil.copy2(schema_src, sdk_dir / schema_src.name)
        examples_src = repo_root / "examples" / "adapters"
        if examples_src.is_dir():
            shutil.copytree(examples_src, sdk_dir / "examples")

        (apps_dir / "nexus-memory.desktop").write_text(DESKTOP_ENTRY, encoding="utf-8")
        (icons_dir / "nexus-memory.svg").write_text(ICON_SVG, encoding="utf-8")
        if (repo_root / "README.md").is_file():
            shutil.copy2(repo_root / "README.md", doc_dir / "README.md")

        prerm = debian_dir / "prerm"
        prerm.write_text(PRERM_SCRIPT, encoding="utf-8")
        prerm.chmod(0o755)

        total_bytes = sum(p.stat().st_size for p in (stage / "usr").rglob("*") if p.is_file())
        installed_kb = max(1, (total_bytes + 1023) // 1024)

        control = (
            f"Package: nexus-memory\n"
            f"Version: {version}\n"
            f"Section: devel\n"
            f"Priority: optional\n"
            f"Architecture: {arch}\n"
            f"Installed-Size: {installed_kb}\n"
            f"Depends: python3 (>= 3.11)\n"
            f"Recommends: xdg-utils\n"
            f"Maintainer: DestroyedTeam <https://github.com/DestroyedTeam/NexusMemory>\n"
            f"Homepage: https://github.com/DestroyedTeam/NexusMemory\n"
            f"Description: Local-first zero-AI live sync & deterministic migration engine\n"
            f" Syncs and migrates Projects, Section Groups, Session DAGs, Skills,\n"
            f" secret-stripped MCP configs, Rules, Plugins, and Scheduled Tasks across\n"
            f" 25 AI agent Harnesses (Claude Code, Codex, Antigravity, T3 Code, Cursor,\n"
            f" Gemini CLI, OpenCode, Pi, WorkBuddy, Zed, Kiro, Goose, etc.).\n"
        )
        (debian_dir / "control").write_text(control, encoding="utf-8")

        dpkg_deb = shutil.which("dpkg-deb")
        if dpkg_deb:
            subprocess.run(
                [dpkg_deb, "--build", "--root-owner-group", str(stage), str(deb_path)],
                check=True,
            )
        else:
            mtime = int(time.time())
            data_root = Path(td) / "data_root"
            data_root.mkdir()
            shutil.copytree(stage / "usr", data_root / "usr")
            control_tar_gz = _tar_gz_from_dir(debian_dir, mtime)
            data_tar_gz = _tar_gz_from_dir(data_root, mtime)
            deb_bytes = (
                b"!<arch>\n"
                + _ar_entry("debian-binary", b"2.0\n", mtime)
                + _ar_entry("control.tar.gz", control_tar_gz, mtime)
                + _ar_entry("data.tar.gz", data_tar_gz, mtime)
            )
            deb_path.write_bytes(deb_bytes)

    return deb_path


def main() -> int:
    parser = argparse.ArgumentParser(description="Build Debian/Ubuntu .deb package for Nexus Memory")
    parser.add_argument("--out-dir", type=Path, default=Path(__file__).resolve().parents[2] / "dist")
    parser.add_argument("--rust-bin-dir", type=Path, default=None)
    parser.add_argument("--arch", type=str, default=None)
    parser.add_argument("--python-only", action="store_true")
    args = parser.parse_args()
    repo_root = Path(__file__).resolve().parents[2]
    deb = build_deb(
        repo_root,
        args.out_dir.expanduser().resolve(),
        rust_bin_dir=args.rust_bin_dir,
        arch_override=args.arch,
        include_rust=not args.python_only,
    )
    print(f"Built Debian package: {deb} ({deb.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
