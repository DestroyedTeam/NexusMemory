#!/usr/bin/env python3
"""Build a portable Linux/Unix `.tar.gz` release archive for Nexus Memory System (Rust + SDK + systemd unit)."""

from __future__ import annotations

import argparse
import hashlib
import platform
import shutil
import tarfile
import tempfile
from pathlib import Path

RUST_BINARIES = (
    "nexus-memory-system",
    "nms",
    "nexus-memory-systemd",
    "nmsd",
    "nms-hook",
    "nms-acp-proxy",
    "nms-mcp-broker",
)

INSTALL_SH = """#!/usr/bin/env sh
set -eu
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
SHARE_DIR="$PREFIX/share/nexus-memory-system"
DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)

mkdir -p "$BIN_DIR" "$SHARE_DIR/sdk"
for b in nexus-memory-system nms nexus-memory-systemd nmsd nms-hook nms-acp-proxy nms-mcp-broker; do
  if [ -f "$DIR/bin/$b" ]; then
    install -m 0755 "$DIR/bin/$b" "$BIN_DIR/$b"
  fi
done
cp -R "$DIR/sdk/." "$SHARE_DIR/sdk/"
if [ -f "$DIR/systemd/nexus-memory-systemd.service" ] && [ -d "$HOME/.config/systemd" -o "$(uname -s)" = "Linux" ]; then
  mkdir -p "$HOME/.config/systemd/user"
  sed "s|/usr/bin/nexus-memory-systemd|$BIN_DIR/nexus-memory-systemd|g" "$DIR/systemd/nexus-memory-systemd.service" > "$HOME/.config/systemd/user/nexus-memory-systemd.service"
fi
echo "Installed Nexus Memory System binaries into $BIN_DIR (user history untouched)."
"""

UNINSTALL_SH = """#!/usr/bin/env sh
set -eu
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
for b in nexus-memory-system nms nexus-memory-systemd nmsd nms-hook nms-acp-proxy nms-mcp-broker; do
  rm -f "$BIN_DIR/$b"
done
rm -f "$HOME/.config/systemd/user/nexus-memory-systemd.service"
echo "Uninstalled Nexus Memory System binaries cleanly. ~/.nexus-memory-system and ALL user session history were preserved!"
"""


def _read_rust_version(repo_root: Path) -> str:
    cargo_toml = repo_root / "crates" / "nexus-memory-system-core" / "Cargo.toml"
    for line in cargo_toml.read_text(encoding="utf-8").splitlines():
        s = line.strip()
        if s.startswith("version ="):
            return s.split("=", 1)[1].strip().strip('"')
    return "1.0.0"


def build_tarball(repo_root: Path, out_dir: Path, rust_bin_dir: Path | None = None) -> Path:
    version = _read_rust_version(repo_root)
    os_tag = platform.system().lower()
    arch_tag = platform.machine().lower()
    bin_src = rust_bin_dir or (
        repo_root / "crates" / "nexus-memory-system-core" / "target" / "release"
    )
    for b in RUST_BINARIES:
        if not (bin_src / b).is_file():
            raise FileNotFoundError(f"Missing release binary: {bin_src / b}")

    out_dir.mkdir(parents=True, exist_ok=True)
    bundle_name = f"nexus-memory-system-{version}-{os_tag}-{arch_tag}"
    tar_path = out_dir / f"{bundle_name}.tar.gz"

    with tempfile.TemporaryDirectory(prefix="nms_tar_") as td:
        root = Path(td) / bundle_name
        (root / "bin").mkdir(parents=True)
        (root / "sdk").mkdir(parents=True)
        (root / "systemd").mkdir(parents=True)

        for b in RUST_BINARIES:
            dst = root / "bin" / b
            shutil.copy2(bin_src / b, dst)
            dst.chmod(0o755)

        schema = repo_root / "schemas" / "nexus.adapter.v1.schema.json"
        if schema.is_file():
            shutil.copy2(schema, root / "sdk" / schema.name)
        ex_dir = repo_root / "examples" / "adapters"
        if ex_dir.is_dir():
            shutil.copytree(ex_dir, root / "sdk" / "examples")

        (root / "systemd" / "nexus-memory-systemd.service").write_text(
            "[Unit]\nDescription=Nexus Memory System Local Live Sync Daemon\nAfter=default.target\n\n"
            "[Service]\nType=simple\nExecStart=/usr/bin/nexus-memory-systemd\nRestart=on-failure\nRestartSec=2\n\n"
            "[Install]\nWantedBy=default.target\n",
            encoding="utf-8",
        )
        inst = root / "install.sh"
        inst.write_text(INSTALL_SH, encoding="utf-8")
        inst.chmod(0o755)
        uninst = root / "uninstall.sh"
        uninst.write_text(UNINSTALL_SH, encoding="utf-8")
        uninst.chmod(0o755)
        readme = repo_root / "crates" / "nexus-memory-system-core" / "README.md"
        if readme.is_file():
            shutil.copy2(readme, root / "README.md")

        with tarfile.open(tar_path, "w:gz") as tf:
            tf.add(root, arcname=bundle_name)

    digest = hashlib.sha256(tar_path.read_bytes()).hexdigest()
    (out_dir / f"SHA256SUMS-{os_tag}-{arch_tag}.txt").write_text(
        f"{digest}  {tar_path.name}\n", encoding="utf-8"
    )
    return tar_path


def main() -> int:
    parser = argparse.ArgumentParser(
        description="Build portable tar.gz bundle for Nexus Memory System"
    )
    parser.add_argument("--out-dir", type=Path, default=Path(__file__).resolve().parents[2] / "dist")
    parser.add_argument("--rust-bin-dir", type=Path, default=None)
    args = parser.parse_args()
    repo_root = Path(__file__).resolve().parents[2]
    tar = build_tarball(repo_root, args.out_dir.expanduser().resolve(), args.rust_bin_dir)
    print(f"Built portable tarball: {tar} ({tar.stat().st_size} bytes)")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
