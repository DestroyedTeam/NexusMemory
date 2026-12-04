#!/usr/bin/env python3
"""Deterministic unified SemVer auto-versioning & release planner for NexusMemory.

Both coexisting desktop/CLI suites in this repository — **Nexus Memory System** (Rust live sync
platform) and **Nexus Memory Migrate** (standalone offline migration tool) — ship side-by-side
in every unified `vX.Y.Z` Latest GitHub Release with lockstep SemVer across all 7 manifests:
  1. `crates/nexus-memory-system-core/Cargo.toml`
  2. `crates/nexus-memory-system-core/Cargo.lock`
  3. `packaging/linux/nexus-memory-system.spec`
  4. `packaging/windows/nexus-memory-system.wxs`
  5. `packaging/windows/winget.manifest.yaml`
  6. `pyproject.toml`
  7. `src/nexus_memory/__init__.py`

Typical CI usage (`.github/workflows/auto-release.yml`):
  python3 scripts/auto_version.py --apply --github-output "$GITHUB_OUTPUT"
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Iterable, Sequence

SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
RELEASE_TAG_RE = re.compile(r"^(?:system-)?v([1-9]\d*)\.(\d+)\.(\d+)$")

BREAKING_HEADER_RE = re.compile(r"^[a-zA-Z][a-zA-Z0-9_-]*(?:\([^)]*\))?!:")
BREAKING_FOOTER_RE = re.compile(r"(?m)^BREAKING[ -]CHANGE\s*:")
FEAT_HEADER_RE = re.compile(r"^feat(?:\([^)]*\))?:")


@dataclass(frozen=True, order=True)
class SemVer:
    major: int
    minor: int
    patch: int

    def __str__(self) -> str:
        return f"{self.major}.{self.minor}.{self.patch}"

    @classmethod
    def parse(cls, text: str) -> "SemVer":
        m = SEMVER_RE.match(text.strip())
        if not m:
            raise ValueError(f"Invalid SemVer string: {text!r}")
        return cls(int(m.group(1)), int(m.group(2)), int(m.group(3)))

    def bump(self, kind: str) -> "SemVer":
        if kind == "major":
            return SemVer(self.major + 1, 0, 0)
        if kind == "minor":
            return SemVer(self.major, self.minor + 1, 0)
        if kind == "patch":
            return SemVer(self.major, self.minor, self.patch + 1)
        raise ValueError(f"Unsupported bump kind: {kind!r}")


@dataclass(frozen=True)
class CommitInfo:
    sha: str
    subject: str
    body: str
    files: tuple[str, ...]


@dataclass(frozen=True)
class ReleasePlan:
    should_release: bool
    reason: str
    last_tag: str | None
    last_version: str | None
    manifest_version: str
    bump_kind: str
    next_version: str
    next_tag: str
    changed_files: tuple[str, ...]


def is_product_path(rel_path: str) -> bool:
    """Return True if changing `rel_path` affects Nexus Memory System or Nexus Memory Migrate deliverables."""
    p = rel_path.replace("\\", "/").lstrip("./")
    if p in {
        "crates/nexus-memory-system-core/Cargo.toml",
        "crates/nexus-memory-system-core/Cargo.lock",
        "pyproject.toml",
    }:
        return True
    prefixes = (
        "crates/nexus-memory-system-core/src/",
        "src/nexus_memory/",
        "packaging/",
        "skills/",
        "schemas/",
        "examples/adapters/",
    )
    return any(p.startswith(prefix) for prefix in prefixes)


def format_tag(version: SemVer) -> str:
    return f"v{version}"


def parse_release_tags(tags: Iterable[str]) -> list[tuple[SemVer, str]]:
    """Parse unified v1+ release tags (`v[1-9]*` / `system-v*`), sorted by SemVer ascending."""
    found: list[tuple[SemVer, str]] = []
    for raw in tags:
        tag = raw.strip()
        if not tag:
            continue
        m = RELEASE_TAG_RE.match(tag)
        if m:
            found.append((SemVer(int(m.group(1)), int(m.group(2)), int(m.group(3))), tag))
    found.sort(key=lambda item: (item[0], item[1]))
    return found


def classify_commits_bump(commits: Sequence[CommitInfo]) -> str:
    """Return 'major', 'minor', or 'patch' from Conventional Commit messages."""
    level = "patch"
    for commit in commits:
        subj = commit.subject.strip()
        if subj.startswith("chore(release):"):
            continue
        lines_to_check = [subj]
        for line in commit.body.splitlines():
            s = line.strip()
            if s:
                lines_to_check.append(s)
        if BREAKING_FOOTER_RE.search(commit.body):
            return "major"
        for line in lines_to_check:
            if BREAKING_HEADER_RE.match(line):
                return "major"
        for line in lines_to_check:
            if FEAT_HEADER_RE.match(line):
                level = "minor"
    return level


def _run_git(repo_root: Path, args: Sequence[str], *, check: bool = True) -> str:
    proc = subprocess.run(
        ["git", *args],
        cwd=str(repo_root),
        capture_output=True,
        text=True,
        check=False,
    )
    if check and proc.returncode != 0:
        raise RuntimeError(
            f"git {' '.join(args)} failed (rc={proc.returncode}): {proc.stderr.strip()}"
        )
    return proc.stdout


def list_git_tags(repo_root: Path) -> list[str]:
    out = _run_git(repo_root, ["tag", "--list"])
    return [line.strip() for line in out.splitlines() if line.strip()]


def git_rev_parse(repo_root: Path, ref: str) -> str | None:
    proc = subprocess.run(
        ["git", "rev-parse", "--verify", f"{ref}^{{commit}}"],
        cwd=str(repo_root),
        capture_output=True,
        text=True,
        check=False,
    )
    if proc.returncode != 0:
        return None
    return proc.stdout.strip()


def git_diff_files(repo_root: Path, rev_range: str) -> list[str]:
    out = _run_git(repo_root, ["diff", "--name-only", rev_range])
    return sorted({line.strip() for line in out.splitlines() if line.strip()})


def git_commits_in_range(repo_root: Path, rev_range: str) -> list[CommitInfo]:
    """Read commit metadata and changed files for every commit in rev_range."""
    record_sep = "\x1e"
    field_sep = "\x1f"
    fmt = f"{record_sep}%H{field_sep}%s{field_sep}%b{field_sep}"
    out = _run_git(repo_root, ["log", f"--format={fmt}", "--name-only", rev_range])
    commits: list[CommitInfo] = []
    for raw_rec in out.split(record_sep):
        if not raw_rec.strip():
            continue
        parts = raw_rec.split(field_sep, 3)
        if len(parts) < 4:
            continue
        sha = parts[0].strip()
        subject = parts[1].strip()
        body = parts[2].strip()
        files = tuple(sorted({line.strip() for line in parts[3].splitlines() if line.strip()}))
        commits.append(CommitInfo(sha=sha, subject=subject, body=body, files=files))
    return commits


def read_cargo_version(repo_root: Path) -> SemVer:
    cargo_toml = (repo_root / "crates/nexus-memory-system-core/Cargo.toml").read_text(
        encoding="utf-8"
    )
    in_pkg = False
    for line in cargo_toml.splitlines():
        s = line.strip()
        if s.startswith("["):
            in_pkg = s == "[package]"
            continue
        if in_pkg:
            m = re.match(r'^version\s*=\s*"([^"]+)"', s)
            if m:
                return SemVer.parse(m.group(1))
    raise RuntimeError(
        "Could not find [package] version in crates/nexus-memory-system-core/Cargo.toml"
    )


def read_pyproject_version(repo_root: Path) -> SemVer:
    pyproject = (repo_root / "pyproject.toml").read_text(encoding="utf-8")
    in_proj = False
    for line in pyproject.splitlines():
        s = line.strip()
        if s.startswith("["):
            in_proj = s == "[project]"
            continue
        if in_proj:
            m = re.match(r'^version\s*=\s*"([^"]+)"', s)
            if m:
                return SemVer.parse(m.group(1))
    raise RuntimeError("Could not find [project] version in pyproject.toml")


def read_current_manifest_version(repo_root: Path) -> SemVer:
    """Return the highest SemVer currently recorded across Cargo.toml and pyproject.toml."""
    return max(read_cargo_version(repo_root), read_pyproject_version(repo_root))


def _replace_once(text: str, pattern: str, replacement: str, label: str, *, flags: int = 0) -> str:
    new_text, count = re.subn(pattern, replacement, text, count=1, flags=flags)
    if count != 1:
        raise RuntimeError(f"Expected 1 match for {label}, got {count}")
    return new_text


def _write_if_changed(path: Path, new_content: str, repo_root: Path, changed: list[str]) -> None:
    old_content = path.read_text(encoding="utf-8")
    if new_content != old_content:
        path.write_text(new_content, encoding="utf-8")
        changed.append(path.relative_to(repo_root).as_posix())


def apply_unified_version(repo_root: Path, version: SemVer) -> list[str]:
    """Synchronize all 7 System + Migrate version manifests to `version`."""
    v = str(version)
    tag = format_tag(version)
    changed: list[str] = []

    cargo_toml = repo_root / "crates/nexus-memory-system-core/Cargo.toml"
    updated = _replace_once(
        cargo_toml.read_text(encoding="utf-8"),
        r'(\[package\][\s\S]*?^version\s*=\s*")([^"]+)(")',
        rf"\g<1>{v}\g<3>",
        "crates/nexus-memory-system-core/Cargo.toml [package].version",
        flags=re.MULTILINE,
    )
    _write_if_changed(cargo_toml, updated, repo_root, changed)

    cargo_lock = repo_root / "crates/nexus-memory-system-core/Cargo.lock"
    if cargo_lock.is_file():
        updated = _replace_once(
            cargo_lock.read_text(encoding="utf-8"),
            r'(\[\[package\]\]\nname = "nexus-memory-system-core"\nversion = ")([^"]+)(")',
            rf"\g<1>{v}\g<3>",
            "crates/nexus-memory-system-core/Cargo.lock nexus-memory-system-core.version",
        )
        _write_if_changed(cargo_lock, updated, repo_root, changed)

    spec = repo_root / "packaging/linux/nexus-memory-system.spec"
    if spec.is_file():
        updated = _replace_once(
            spec.read_text(encoding="utf-8"),
            r"(^Version:\s+)(\S+)",
            rf"\g<1>{v}",
            "packaging/linux/nexus-memory-system.spec Version",
            flags=re.MULTILINE,
        )
        _write_if_changed(spec, updated, repo_root, changed)

    wxs = repo_root / "packaging/windows/nexus-memory-system.wxs"
    if wxs.is_file():
        updated = _replace_once(
            wxs.read_text(encoding="utf-8"),
            r'(Version=")([^"]+)(")',
            rf"\g<1>{v}.0\g<3>",
            "packaging/windows/nexus-memory-system.wxs Package Version",
        )
        _write_if_changed(wxs, updated, repo_root, changed)

    winget = repo_root / "packaging/windows/winget.manifest.yaml"
    if winget.is_file():
        content = winget.read_text(encoding="utf-8")
        content = _replace_once(
            content,
            r"(^PackageVersion:\s+)(\S+)",
            rf"\g<1>{v}",
            "packaging/windows/winget.manifest.yaml PackageVersion",
            flags=re.MULTILINE,
        )
        content = _replace_once(
            content,
            r"(releases/download/)([^/]+)(/NexusMemorySystem-Windows-x64\.msi)",
            rf"\g<1>{tag}\g<3>",
            "packaging/windows/winget.manifest.yaml InstallerUrl",
        )
        _write_if_changed(winget, content, repo_root, changed)

    pyproject = repo_root / "pyproject.toml"
    updated = _replace_once(
        pyproject.read_text(encoding="utf-8"),
        r'(\[project\][\s\S]*?^version\s*=\s*")([^"]+)(")',
        rf"\g<1>{v}\g<3>",
        "pyproject.toml [project].version",
        flags=re.MULTILINE,
    )
    _write_if_changed(pyproject, updated, repo_root, changed)

    init_py = repo_root / "src/nexus_memory/__init__.py"
    updated = _replace_once(
        init_py.read_text(encoding="utf-8"),
        r'(^__version__\s*=\s*")([^"]+)(")',
        rf"\g<1>{v}\g<3>",
        "src/nexus_memory/__init__.py __version__",
        flags=re.MULTILINE,
    )
    _write_if_changed(init_py, updated, repo_root, changed)

    return changed


def plan_release(
    repo_root: Path,
    *,
    all_tags: Sequence[str],
    forced: bool,
    bump_override: str = "auto",
) -> ReleasePlan:
    manifest_ver = read_current_manifest_version(repo_root)
    release_tags = parse_release_tags(all_tags)
    existing_tag_set = set(all_tags)
    head_sha = git_rev_parse(repo_root, "HEAD")

    last_ver: SemVer | None = release_tags[-1][0] if release_tags else None
    last_tag: str | None = release_tags[-1][1] if release_tags else None

    if last_tag is not None:
        last_tag_sha = git_rev_parse(repo_root, last_tag)
        diff_files = git_diff_files(repo_root, f"{last_tag}..HEAD")
        owned_diff = tuple(f for f in diff_files if is_product_path(f))
        commits = git_commits_in_range(repo_root, f"{last_tag}..HEAD")
        relevant_commits = [c for c in commits if any(is_product_path(f) for f in c.files)] or commits
    else:
        last_tag_sha = None
        commits = git_commits_in_range(repo_root, "HEAD")
        owned_diff = tuple(sorted({f for c in commits for f in c.files if is_product_path(f)}))
        relevant_commits = [c for c in commits if any(is_product_path(f) for f in c.files)]

    if not forced:
        if last_tag is not None and last_tag_sha == head_sha:
            return ReleasePlan(
                should_release=False,
                reason=f"HEAD is already tagged with {last_tag}",
                last_tag=last_tag,
                last_version=str(last_ver),
                manifest_version=str(manifest_ver),
                bump_kind="none",
                next_version=str(manifest_ver),
                next_tag=last_tag,
                changed_files=(),
            )
        if not owned_diff:
            return ReleasePlan(
                should_release=False,
                reason=(
                    f"no product files changed since {last_tag}"
                    if last_tag
                    else "no product files found"
                ),
                last_tag=last_tag,
                last_version=str(last_ver) if last_ver else None,
                manifest_version=str(manifest_ver),
                bump_kind="none",
                next_version=str(manifest_ver),
                next_tag=last_tag or format_tag(manifest_ver),
                changed_files=(),
            )

    if last_ver is None:
        if bump_override == "auto":
            bump_kind = "initial"
            candidate = manifest_ver
            reason = f"initial unified release matching manifest version {manifest_ver}"
        else:
            bump_kind = bump_override
            candidate = manifest_ver.bump(bump_override)
            reason = f"explicit {bump_override} bump for initial unified release"
    else:
        if bump_override == "auto":
            auto_bump = classify_commits_bump(relevant_commits)
            bumped = last_ver.bump(auto_bump)
            if manifest_ver > bumped:
                candidate = manifest_ver
                bump_kind = "manual"
                reason = (
                    f"honored manual manifest version {manifest_ver} "
                    f"(above auto {auto_bump} {bumped} from {last_tag})"
                )
            else:
                candidate = bumped
                bump_kind = auto_bump
                reason = (
                    f"auto {auto_bump} bump from {last_tag} "
                    f"({len(owned_diff)} product files changed)"
                )
        else:
            bump_kind = bump_override
            bumped = last_ver.bump(bump_override)
            candidate = max(bumped, manifest_ver)
            reason = f"forced {bump_override} bump from {last_tag}"

    next_tag = format_tag(candidate)
    while next_tag in existing_tag_set:
        candidate = candidate.bump("patch")
        next_tag = format_tag(candidate)
        reason = f"{reason}; incremented past existing tag collision"

    return ReleasePlan(
        should_release=True,
        reason=reason,
        last_tag=last_tag,
        last_version=str(last_ver) if last_ver else None,
        manifest_version=str(manifest_ver),
        bump_kind=bump_kind,
        next_version=str(candidate),
        next_tag=next_tag,
        changed_files=owned_diff,
    )


def write_github_outputs(path: Path, outputs: dict[str, str]) -> None:
    with path.open("a", encoding="utf-8") as fh:
        for key, value in outputs.items():
            clean = str(value).replace("\r", " ").replace("\n", " ")
            fh.write(f"{key}={clean}\n")


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description="Unified SemVer auto-version & dual-product release planner for NexusMemory"
    )
    parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    parser.add_argument(
        "--force",
        action="store_true",
        help="Force a release even when no product paths changed since the last tag",
    )
    parser.add_argument(
        "--bump",
        choices=["auto", "patch", "minor", "major"],
        default="auto",
        help="SemVer bump kind (default: auto from Conventional Commits)",
    )
    parser.add_argument(
        "--apply",
        action="store_true",
        help="Write updated version across all 7 System + Migrate manifests",
    )
    parser.add_argument(
        "--github-output",
        type=Path,
        default=None,
        help="Optional path to GitHub Actions $GITHUB_OUTPUT file",
    )
    args = parser.parse_args(argv)

    repo_root = args.repo_root.resolve()
    all_tags = list_git_tags(repo_root)
    plan = plan_release(
        repo_root,
        all_tags=all_tags,
        forced=args.force,
        bump_override=args.bump,
    )

    modified_files: list[str] = []
    if args.apply and plan.should_release:
        modified_files = apply_unified_version(repo_root, SemVer.parse(plan.next_version))

    commit_message = (
        f"chore(release): bump Nexus Memory System & Migrate to {plan.next_tag} [skip ci]"
    )
    summary = {
        "release": asdict(plan),
        "applied": bool(args.apply),
        "modified_files": sorted(set(modified_files)),
        "commit_message": commit_message,
    }

    if args.github_output is not None:
        write_github_outputs(
            args.github_output,
            {
                "should_release": "true" if plan.should_release else "false",
                "version": plan.next_version,
                "tag": plan.next_tag,
                "reason": plan.reason,
                "files_changed": "true" if modified_files else "false",
                "commit_message": commit_message,
            },
        )

    print(json.dumps(summary, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
