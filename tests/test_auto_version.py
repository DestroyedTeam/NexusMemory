from __future__ import annotations

import importlib.util
import subprocess
import tempfile
import unittest
from pathlib import Path

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / "scripts" / "auto_version.py"


def _load_auto_version():
    spec = importlib.util.spec_from_file_location("auto_version", SCRIPT_PATH)
    assert spec and spec.loader
    mod = importlib.util.module_from_spec(spec)
    import sys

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


def _init_sample_repo(root: Path, *, system_ver: str = "1.0.0", migrate_ver: str = "0.2.8") -> None:
    _git(root, "init", "-b", "main")
    _git(root, "config", "user.name", "Test Bot")
    _git(root, "config", "user.email", "test@example.com")

    (root / "crates/nexus-core/src").mkdir(parents=True)
    (root / "packaging/linux").mkdir(parents=True)
    (root / "packaging/windows").mkdir(parents=True)
    (root / "packaging/migrate").mkdir(parents=True)
    (root / "src/nexus_memory").mkdir(parents=True)
    (root / "docs").mkdir(parents=True)

    (root / "crates/nexus-core/Cargo.toml").write_text(
        f'[package]\nname = "nexus-core"\nversion = "{system_ver}"\nedition = "2021"\n',
        encoding="utf-8",
    )
    (root / "crates/nexus-core/Cargo.lock").write_text(
        'version = 4\n\n[[package]]\nname = "other"\nversion = "0.1.0"\n\n'
        f'[[package]]\nname = "nexus-core"\nversion = "{system_ver}"\ndependencies = []\n',
        encoding="utf-8",
    )
    (root / "crates/nexus-core/src/lib.rs").write_text("pub fn ping() {}\n", encoding="utf-8")
    (root / "packaging/linux/nexus-memory.spec").write_text(
        f"Name:           nexus-memory\nVersion:        {system_ver}\nRelease:        1%{{?dist}}\n",
        encoding="utf-8",
    )
    (root / "packaging/windows/nexus-memory.wxs").write_text(
        f'<?xml version="1.0"?>\n<Wix>\n  <Package Name="Nexus Memory" Version="{system_ver}.0" />\n</Wix>\n',
        encoding="utf-8",
    )
    (root / "packaging/windows/winget.manifest.yaml").write_text(
        f"PackageIdentifier: DestroyedTeam.NexusMemory\n"
        f"PackageVersion: {system_ver}\n"
        f"Installers:\n"
        f"  - InstallerUrl: https://github.com/DestroyedTeam/NexusMemory/releases/download/v{system_ver}/NexusMemory-Windows-x64.msi\n",
        encoding="utf-8",
    )
    (root / "pyproject.toml").write_text(
        f'[project]\nname = "nexus-memory-migrate"\nversion = "{migrate_ver}"\n',
        encoding="utf-8",
    )
    (root / "src/nexus_memory/__init__.py").write_text(
        f'__version__ = "{migrate_ver}"\n',
        encoding="utf-8",
    )
    (root / "src/nexus_memory/live_bridge.py").write_text("LIVE = True\n", encoding="utf-8")
    (root / "docs/README.md").write_text("# Docs\n", encoding="utf-8")

    _git(root, "add", ".")
    _git(root, "commit", "-m", "chore: initial seed")


class AutoVersionTests(unittest.TestCase):
    def test_semver_and_tag_parsing(self) -> None:
        tags = ["v0.0.1", "v0.2.8", "migrate-v0.2.9", "v1.0.0", "v1.0.10", "v1.0.2", "system-v1.1.0"]
        sys_tags = AV.parse_product_tags("system", tags)
        mig_tags = AV.parse_product_tags("migrate", tags)
        self.assertEqual([t for _, t in sys_tags], ["v1.0.0", "v1.0.2", "v1.0.10", "system-v1.1.0"])
        self.assertEqual([t for _, t in mig_tags], ["v0.0.1", "v0.2.8", "migrate-v0.2.9"])

        self.assertEqual(AV.format_tag("system", AV.SemVer(1, 2, 3)), "v1.2.3")
        self.assertEqual(AV.format_tag("migrate", AV.SemVer(0, 2, 9)), "v0.2.9")
        self.assertEqual(AV.format_tag("migrate", AV.SemVer(1, 0, 0)), "migrate-v1.0.0")

    def test_path_ownership_splits_system_migrate_shared_and_docs(self) -> None:
        self.assertTrue(AV.is_system_path("crates/nexus-core/src/ipc.rs"))
        self.assertFalse(AV.is_migrate_path("crates/nexus-core/src/ipc.rs"))

        self.assertTrue(AV.is_system_path("src/nexus_memory/live_bridge.py"))
        self.assertFalse(AV.is_migrate_path("src/nexus_memory/live_bridge.py"))

        self.assertTrue(AV.is_system_path("src/nexus_memory/adapters.py"))
        self.assertTrue(AV.is_migrate_path("src/nexus_memory/adapters.py"))

        self.assertFalse(AV.is_system_path("packaging/migrate/macos/build_macos_app.py"))
        self.assertTrue(AV.is_migrate_path("packaging/migrate/macos/build_macos_app.py"))

        self.assertFalse(AV.is_system_path("docs/README.md"))
        self.assertFalse(AV.is_migrate_path("docs/README.md"))
        self.assertFalse(AV.is_system_path(".github/workflows/auto-release.yml"))
        self.assertFalse(AV.is_migrate_path(".github/workflows/release-migrate.yml"))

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
            AV.classify_commits_bump([c("1", "chore(release): bump system to v1.0.1 [skip ci]", "", ())]),
            "patch",
        )

    def test_initial_v1_release_then_patch_minor_major_and_manifest_sync(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            _init_sample_repo(repo)
            _git(repo, "tag", "-a", "v0.2.8", "-m", "Migrate v0.2.8")

            # Change ONLY System code -> should plan initial v1.0.0 for System and skip Migrate.
            (repo / "crates/nexus-core/src/lib.rs").write_text("pub fn ping() -> u8 { 1 }\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "fix(ipc): windows cold start")

            tags = AV.list_git_tags(repo)
            sys_plan = AV.plan_product_release(repo, "system", all_tags=tags, forced=False)
            mig_plan = AV.plan_product_release(repo, "migrate", all_tags=tags, forced=False)
            self.assertTrue(sys_plan.should_release)
            self.assertEqual(sys_plan.next_version, "1.0.0")
            self.assertEqual(sys_plan.next_tag, "v1.0.0")
            self.assertFalse(mig_plan.should_release)

            # Applying 1.0.0 when already 1.0.0 produces zero file diffs!
            self.assertEqual(AV.apply_system_version(repo, AV.SemVer(1, 0, 0)), [])
            _git(repo, "tag", "-a", "v1.0.0", "-m", "System v1.0.0")

            # Docs-only commit -> neither product releases!
            (repo / "docs/README.md").write_text("# Updated docs\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "docs: clarify install")
            tags = AV.list_git_tags(repo)
            self.assertFalse(AV.plan_product_release(repo, "system", all_tags=tags, forced=False).should_release)
            self.assertFalse(AV.plan_product_release(repo, "migrate", all_tags=tags, forced=False).should_release)

            # Bugfix in Rust -> System auto-bumps to 1.0.1 and updates all 5 System manifests!
            (repo / "crates/nexus-core/src/lib.rs").write_text("pub fn ping() -> u8 { 2 }\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "fix(watcher): dedup event")
            tags = AV.list_git_tags(repo)
            sys_plan = AV.plan_product_release(repo, "system", all_tags=tags, forced=False)
            self.assertTrue(sys_plan.should_release)
            self.assertEqual(sys_plan.next_version, "1.0.1")
            self.assertEqual(sys_plan.next_tag, "v1.0.1")
            changed = AV.apply_system_version(repo, AV.SemVer.parse(sys_plan.next_version))
            self.assertEqual(
                sorted(changed),
                [
                    "crates/nexus-core/Cargo.lock",
                    "crates/nexus-core/Cargo.toml",
                    "packaging/linux/nexus-memory.spec",
                    "packaging/windows/nexus-memory.wxs",
                    "packaging/windows/winget.manifest.yaml",
                ],
            )
            self.assertIn('version = "1.0.1"', (repo / "crates/nexus-core/Cargo.toml").read_text(encoding="utf-8"))
            self.assertIn('name = "nexus-core"\nversion = "1.0.1"', (repo / "crates/nexus-core/Cargo.lock").read_text(encoding="utf-8"))
            self.assertIn('name = "other"\nversion = "0.1.0"', (repo / "crates/nexus-core/Cargo.lock").read_text(encoding="utf-8"))
            self.assertIn("Version:        1.0.1", (repo / "packaging/linux/nexus-memory.spec").read_text(encoding="utf-8"))
            self.assertIn('Version="1.0.1.0"', (repo / "packaging/windows/nexus-memory.wxs").read_text(encoding="utf-8"))
            self.assertIn("PackageVersion: 1.0.1", (repo / "packaging/windows/winget.manifest.yaml").read_text(encoding="utf-8"))
            self.assertIn("/download/v1.0.1/NexusMemory-Windows-x64.msi", (repo / "packaging/windows/winget.manifest.yaml").read_text(encoding="utf-8"))
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "chore(release): bump system to v1.0.1 [skip ci]")
            _git(repo, "tag", "-a", "v1.0.1", "-m", "System v1.0.1")

            # Shared Python `src/nexus_memory/` feature commit -> bumps BOTH System (1.1.0) and Migrate (0.3.0)!
            (repo / "src/nexus_memory/adapters.py").write_text("ADAPTERS = ['new']\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat(adapters): support new harness")

            gh_out = repo / "github_output.txt"
            rc = AV.main(["--repo-root", str(repo), "--apply", "--github-output", str(gh_out)])
            self.assertEqual(rc, 0)
            kv = dict(line.split("=", 1) for line in gh_out.read_text(encoding="utf-8").splitlines())
            self.assertEqual(kv["release_system"], "true")
            self.assertEqual(kv["system_tag"], "v1.1.0")
            self.assertEqual(kv["release_migrate"], "true")
            self.assertEqual(kv["migrate_tag"], "v0.3.0")
            self.assertEqual(kv["files_changed"], "true")
            self.assertIn('version = "0.3.0"', (repo / "pyproject.toml").read_text(encoding="utf-8"))
            self.assertIn('__version__ = "0.3.0"', (repo / "src/nexus_memory/__init__.py").read_text(encoding="utf-8"))

    def test_manual_higher_manifest_version_is_honored_without_double_bump(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            _init_sample_repo(repo, system_ver="1.0.0", migrate_ver="0.2.8")
            _git(repo, "tag", "-a", "v1.0.0", "-m", "System v1.0.0")
            _git(repo, "tag", "-a", "v0.2.8", "-m", "Migrate v0.2.8")

            # Developer manually sets Cargo.toml to 2.0.0 in a feat PR
            (repo / "crates/nexus-core/Cargo.toml").write_text(
                '[package]\nname = "nexus-core"\nversion = "2.0.0"\nedition = "2021"\n',
                encoding="utf-8",
            )
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat: launch v2 architecture")

            plan = AV.plan_product_release(repo, "system", all_tags=AV.list_git_tags(repo), forced=False)
            self.assertTrue(plan.should_release)
            self.assertEqual(plan.next_version, "2.0.0")
            self.assertEqual(plan.next_tag, "v2.0.0")

    def test_pre_v1_migrate_breaking_change_stays_0_x_minor_bump(self) -> None:
        with tempfile.TemporaryDirectory() as td:
            repo = Path(td)
            _init_sample_repo(repo, system_ver="1.0.0", migrate_ver="0.2.8")
            _git(repo, "tag", "-a", "v1.0.0", "-m", "System v1.0.0")
            _git(repo, "tag", "-a", "v0.2.8", "-m", "Migrate v0.2.8")

            (repo / "packaging/migrate/tool.py").write_text("X = 1\n", encoding="utf-8")
            _git(repo, "add", ".")
            _git(repo, "commit", "-m", "feat(migrate)!: new CLI flags")

            plan = AV.plan_product_release(repo, "migrate", all_tags=AV.list_git_tags(repo), forced=False)
            self.assertTrue(plan.should_release)
            self.assertEqual(plan.next_version, "0.3.0")
            self.assertEqual(plan.next_tag, "v0.3.0")


if __name__ == "__main__":
    unittest.main()
