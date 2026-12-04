from __future__ import annotations

import importlib.util
import subprocess
import sys
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / "scripts" / "auto_version.py"


def _load_auto_version():
    spec = importlib.util.spec_from_file_location("auto_version", SCRIPT_PATH)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    sys.modules["auto_version"] = mod
    spec.loader.exec_module(mod)
    return mod


AV = _load_auto_version()


def _git(cwd: Path, *args: str) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(cwd),
        capture_output=True,
        text=True,
        check=True,
    )
    return proc.stdout.strip()


def _init_sample_repo(root: Path, *, version: str = "1.0.0") -> None:
    _git(root, "init", "-b", "main")
    _git(root, "config", "user.name", "Test Bot")
    _git(root, "config", "user.email", "test@example.com")

    (root / "crates/nexus-memory-system-core/src").mkdir(parents=True)
    (root / "packaging/linux").mkdir(parents=True)
    (root / "packaging/windows").mkdir(parents=True)
    (root / "packaging/migrate").mkdir(parents=True)
    (root / "src/nexus_memory").mkdir(parents=True)
    (root / "docs").mkdir(parents=True)

    (root / "crates/nexus-memory-system-core/Cargo.toml").write_text(
        f'[package]\nname = "nexus-memory-system-core"\nversion = "{version}"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (root / "crates/nexus-memory-system-core/Cargo.lock").write_text(
        'version = 4\n\n[[package]]\nname = "other"\nversion = "0.1.0"\n\n'
        f'[[package]]\nname = "nexus-memory-system-core"\nversion = "{version}"\ndependencies = []\n',
        encoding="utf-8",
    )
    (root / "crates/nexus-memory-system-core/src/lib.rs").write_text(
        "pub fn ping() {}\n", encoding="utf-8"
    )
    (root / "packaging/linux/nexus-memory-system.spec").write_text(
        f"Name:           nexus-memory-system\nVersion:        {version}\nRelease:        1%{{?dist}}\n",
        encoding="utf-8",
    )
    (root / "packaging/windows/nexus-memory-system.wxs").write_text(
        f'<?xml version="1.0"?>\n<Wix>\n  <Package Name="Nexus Memory System" Version="{version}.0" />\n</Wix>\n',
        encoding="utf-8",
    )
    (root / "packaging/windows/winget.manifest.yaml").write_text(
        f"PackageIdentifier: DestroyedTeam.NexusMemorySystem\n"
        f"PackageVersion: {version}\n"
        f"Installers:\n"
        f"  - InstallerUrl: https://github.com/DestroyedTeam/NexusMemory/releases/download/v{version}/NexusMemorySystem-Windows-x64.msi\n",
        encoding="utf-8",
    )
    (root / "pyproject.toml").write_text(
        f'[project]\nname = "nexus-memory-migrate"\nversion = "{version}"\n',
        encoding="utf-8",
    )
    (root / "src/nexus_memory/__init__.py").write_text(
        f'__version__ = "{version}"\n',
        encoding="utf-8",
    )
    (root / "docs/README.md").write_text("# Docs\n", encoding="utf-8")

    _git(root, "add", ".")
    _git(root, "commit", "-m", "chore: initial seed")


class AutoVersionTests(unittest.TestCase):
    def test_release_tag_parsing_ignores_pre_v1_tags(self) -> None:
        tags = ["v0.0.1", "v0.2.8", "migrate-v0.2.9", "v1.0.0", "v1.0.10", "v1.0.2", "system-v1.1.0"]
        parsed = AV.parse_release_tags(tags)
        self.assertEqual([t for _, t in parsed], ["v1.0.0", "v1.0.2", "v1.0.10", "system-v1.1.0"])
        self.assertEqual(AV.format_tag(AV.SemVer(1, 2, 3)), "v1.2.3")

    def test_product_paths_cover_both_system_and_migrate_but_skip_docs(self) -> None:
        self.assertTrue(AV.is_product_path("crates/nexus-memory-system-core/src/ipc.rs"))
        self.assertTrue(AV.is_product_path("src/nexus_memory/adapters.py"))
        self.assertTrue(AV.is_product_path("packaging/migrate/macos/build_macos_app.py"))
        self.assertTrue(AV.is_product_path("packaging/macos/build_macos_app.py"))
        self.assertTrue(AV.is_product_path("skills/nexus-memory-migrate/SKILL.md"))
        self.assertTrue(AV.is_product_path("pyproject.toml"))

        self.assertFalse(AV.is_product_path("docs/README.md"))
        self.assertFalse(AV.is_product_path(".github/workflows/auto-release.yml"))
        self.assertFalse(AV.is_product_path("tests/test_auto_version.py"))

    def test_conventional_commit_classification(self) -> None:
        c = AV.CommitInfo
        self.assertEqual(AV.classify_commits_bump([c("1", "fix(ipc): handle eof", "", ())]), "patch")
        self.assertEqual(AV.classify_commits_bump([c("1", "feat(ui): add panel", "", ())]), "minor")
        self.assertEqual(AV.classify_commits_bump([c("1", "feat!: drop v0 ipc", "", ())]), "major")
        self.assertEqual(
            AV.classify_commits_bump(
                [c("1", "Merge pull request #5", "feat(sync): streaming tail", ())]
            ),
            "minor",
        )
        self.assertEqual(
            AV.classify_commits_bump(
                [c("1", "refactor: schema", "BREAKING CHANGE: new layout", ())]
            ),
            "major",
        )
        self.assertEqual(
            AV.classify_commits_bump(
                [c("1", "chore(release): bump Nexus Memory & Migrate to v1.0.1 [skip ci]", "", ())]
            ),
            "patch",
        )

    def test_unified_release_bumps_all_7_manifests_in_lockstep(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            _init_sample_repo(repo, version="1.0.0")
            _git(repo, "tag", "-a", "v0.2.8", "-m", "Legacy Migrate v0.2.8")
            _git(repo, "tag", "-a", "v1.0.0", "-m", "Unified v1.0.0")

            # Docs-only commit -> skip release!
            (repo / "docs/README.md").write_text("# Updated\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "docs: clarify install")
            self.assertFalse(
                AV.plan_release(repo, all_tags=AV.list_git_tags(repo), forced=False).should_release
            )

            # Bugfix in Rust -> bumps ALL 7 System + Migrate manifests to 1.0.1!
            (repo / "crates/nexus-memory-system-core/src/lib.rs").write_text(
                "pub fn ping() -> u8 { 2 }\n", encoding="utf-8"
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "fix(watcher): dedup event")

            gh_out = repo / "github_output.txt"
            rc = AV.main(["--repo-root", str(repo), "--apply", "--github-output", str(gh_out)])
            self.assertEqual(rc, 0)
            kv = dict(line.split("=", 1) for line in gh_out.read_text(encoding="utf-8").splitlines())
            self.assertEqual(kv["should_release"], "true")
            self.assertEqual(kv["version"], "1.0.1")
            self.assertEqual(kv["tag"], "v1.0.1")
            self.assertEqual(kv["files_changed"], "true")

            self.assertIn(
                'version = "1.0.1"',
                (repo / "crates/nexus-memory-system-core/Cargo.toml").read_text(encoding="utf-8"),
            )
            self.assertIn(
                'name = "nexus-memory-system-core"\nversion = "1.0.1"',
                (repo / "crates/nexus-memory-system-core/Cargo.lock").read_text(encoding="utf-8"),
            )
            self.assertIn(
                'name = "other"\nversion = "0.1.0"',
                (repo / "crates/nexus-memory-system-core/Cargo.lock").read_text(encoding="utf-8"),
            )
            self.assertIn(
                "Version:        1.0.1",
                (repo / "packaging/linux/nexus-memory-system.spec").read_text(encoding="utf-8"),
            )
            self.assertIn(
                'Version="1.0.1.0"',
                (repo / "packaging/windows/nexus-memory-system.wxs").read_text(encoding="utf-8"),
            )
            self.assertIn(
                "PackageVersion: 1.0.1",
                (repo / "packaging/windows/winget.manifest.yaml").read_text(encoding="utf-8"),
            )
            self.assertIn(
                "/download/v1.0.1/NexusMemorySystem-Windows-x64.msi",
                (repo / "packaging/windows/winget.manifest.yaml").read_text(encoding="utf-8"),
            )
            self.assertIn('version = "1.0.1"', (repo / "pyproject.toml").read_text(encoding="utf-8"))
            self.assertIn('__version__ = "1.0.1"', (repo / "src/nexus_memory/__init__.py").read_text(encoding="utf-8"))

            _git(repo, "add", ".")
            _git(repo, "commit", "-m", kv["commit_message"])
            _git(repo, "tag", "-a", "v1.0.1", "-m", "Unified v1.0.1")

            # Feature in Migrate packaging -> bumps unified release to 1.1.0!
            (repo / "packaging/migrate/tool.py").write_text("X = 1\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat(migrate): add exporter option")

            plan = AV.plan_release(repo, all_tags=AV.list_git_tags(repo), forced=False)
            self.assertTrue(plan.should_release)
            self.assertEqual(plan.next_version, "1.1.0")
            self.assertEqual(plan.next_tag, "v1.1.0")

    def test_manual_higher_manifest_version_is_honored_without_double_bump(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            _init_sample_repo(repo, version="1.0.0")
            _git(repo, "tag", "-a", "v1.0.0", "-m", "Unified v1.0.0")

            (repo / "crates/nexus-memory-system-core/Cargo.toml").write_text(
                '[package]\nname = "nexus-memory-system-core"\nversion = "2.0.0"\nedition = "2021"\n',
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat: launch v2 architecture")

            plan = AV.plan_release(repo, all_tags=AV.list_git_tags(repo), forced=False)
            self.assertTrue(plan.should_release)
            self.assertEqual(plan.next_version, "2.0.0")
            self.assertEqual(plan.next_tag, "v2.0.0")


if __name__ == "__main__":
    unittest.main()
