#!/usr/bin/env python3
"""Deterministic SemVer auto-versioning & release planner for NexusMemory.

Supports both coexisting products in this monorepo with zero external dependencies:
  - Nexus Memory System  (`v1.x.y`, tags matching `v[1-9]*` / `system-v*`)
  - Nexus Memory Migrate (`v0.x.y`, tags matching `v0.*` / `migrate-v*`)

Typical CI usage (`.github/workflows/auto-release.yml`):
  python3 scripts/auto_version.py --apply --github-output "$GITHUB_OUTPUT"
"""

from __future__ import annotations

import argparse
import json
import re
import subprocess
import sys
from dataclasses import asdict, dataclass
from pathlib import Path
from typing import Iterable, Sequence

SEMVER_RE = re.compile(r"^(\d+)\.(\d+)\.(\d+)$")
SYSTEM_TAG_RE = re.compile(r"^(?:system-)?v([1-9]\d*)\.(\d+)\.(\d+)$")
MIGRATE_TAG_RE = re.compile(r"^(?:migrate-v(\d+)\.(\d+)\.(\d+)|v(0)\.(\d+)\.(\d+))$")

BREAKING_HEADER_RE = re.compile(r"^[a-zA-Z][a-zA-Z0-9_-]*(?:\([^)]*\))?!:")
BREAKING_FOOTER_RE = re.compile(r"(?m)^BREAKING[ -]CHANGE\s*:")
FEAT_HEADER_RE = re.compile(r"^feat(?:\([^)]*\))?:")

SYSTEM_ONLY_PY_FILES = {
    "src/nexus_memory/live_bridge.py",
    "src/nexus_memory/live_protocol.py",
}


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

    def bump(self, kind: str, *, pre_v1_breaking_is_minor: bool = False) -> "SemVer":
        if kind == "major":
            if self.major == 0 and pre_v1_breaking_is_minor:
                return SemVer(0, self.minor + 1, 0)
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
class ProductPlan:
    product: str
    should_release: bool
    reason: str
    last_tag: str | None
    last_version: str | None
    manifest_version: str
    bump_kind: str
    next_version: str
    next_tag: str
    changed_files: tuple[str, ...]


def is_system_path(rel_path: str) -> bool:
    p = rel_path.replace("\\", "/").lstrip("./")
    if p in {"crates/nexus-core/Cargo.toml", "crates/nexus-core/Cargo.lock"}:
        return True
    prefixes = (
        "crates/nexus-core/src/",
        "packaging/macos/",
        "packaging/linux/",
        "packaging/windows/",
        "schemas/",
        "examples/adapters/",
        "src/nexus_memory/",
        "skills/nexus-memory-migrate/",
    )
    return any(p.startswith(prefix) for prefix in prefixes)


def is_migrate_path(rel_path: str) -> bool:
    p = rel_path.replace("\\", "/").lstrip("./")
    if p in SYSTEM_ONLY_PY_FILES:
        return False
    if p == "pyproject.toml":
        return True
    prefixes = (
        "src/nexus_memory/",
        "packaging/migrate/",
        "skills/nexus-memory-migrate/",
    )
    return any(p.startswith(prefix) for prefix in prefixes)


def format_tag(product: str, version: SemVer) -> str:
    if product == "system":
        return f"v{version}"
    if product == "migrate":
        if version.major == 0:
            return f"v{version}"
        return f"migrate-v{version}"
    raise ValueError(f"Unknown product: {product!r}")


def parse_product_tags(product: str, tags: Iterable[str]) -> list[tuple[SemVer, str]]:
    found: list[tuple[SemVer, str]] = []
    for raw in tags:
        tag = raw.strip()
        if not tag:
            continue
        if product == "system":
            m = SYSTEM_TAG_RE.match(tag)
            if m:
                found.append((SemVer(int(m.group(1)), int(m.group(2)), int(m.group(3))), tag))
        elif product == "migrate":
            m = MIGRATE_TAG_RE.match(tag)
            if m:
                if m.group(1) is not None:
                    ver = SemVer(int(m.group(1)), int(m.group(2)), int(m.group(3)))
                else:
                    ver = SemVer(int(m.group(4)), int(m.group(5)), int(m.group(6)))
                found.append((ver, tag))
        else:
            raise ValueError(f"Unknown product: {product!r}")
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
        # GitHub merge commits place the PR title in the body; inspect non-empty body lines too.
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
        files = tuple(
            sorted({line.strip() for line in parts[3].splitlines() if line.strip()})
        )
        commits.append(CommitInfo(sha=sha, subject=subject, body=body, files=files))
    return commits


def read_system_version(repo_root: Path) -> SemVer:
    cargo_toml = (repo_root / "crates/nexus-core/Cargo.toml").read_text(encoding="utf-8")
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
    raise RuntimeError("Could not find [package] version in crates/nexus-core/Cargo.toml")


def read_migrate_version(repo_root: Path) -> SemVer:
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


def apply_system_version(repo_root: Path, version: SemVer) -> list[str]:
    v = str(version)
    tag = format_tag("system", version)
    changed: list[str] = []

    cargo_toml = repo_root / "crates/nexus-core/Cargo.toml"
    updated = _replace_once(
        cargo_toml.read_text(encoding="utf-8"),
        r'(\[package\][\s\S]*?^version\s*=\s*")([^"]+)(")',
        rf"\g<1>{v}\g<3>",
        "crates/nexus-core/Cargo.toml [package].version",
        flags=re.MULTILINE,
    )
    _write_if_changed(cargo_toml, updated, repo_root, changed)

    cargo_lock = repo_root / "crates/nexus-core/Cargo.lock"
    if cargo_lock.is_file():
        updated = _replace_once(
            cargo_lock.read_text(encoding="utf-8"),
            r'(\[\[package\]\]\nname = "nexus-core"\nversion = ")([^"]+)(")',
            rf"\g<1>{v}\g<3>",
            "crates/nexus-core/Cargo.lock nexus-core.version",
        )
        _write_if_changed(cargo_lock, updated, repo_root, changed)

    spec = repo_root / "packaging/linux/nexus-memory.spec"
    if spec.is_file():
        updated = _replace_once(
            spec.read_text(encoding="utf-8"),
            r"(^Version:\s+)(\S+)",
            rf"\g<1>{v}",
            "packaging/linux/nexus-memory.spec Version",
            flags=re.MULTILINE,
        )
        _write_if_changed(spec, updated, repo_root, changed)

    wxs = repo_root / "packaging/windows/nexus-memory.wxs"
    if wxs.is_file():
        updated = _replace_once(
            wxs.read_text(encoding="utf-8"),
            r'(Version=")([^"]+)(")',
            rf"\g<1>{v}.0\g<3>",
            "packaging/windows/nexus-memory.wxs Package Version",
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
            r"(releases/download/)([^/]+)(/NexusMemory-Windows-x64\.msi)",
            rf"\g<1>{tag}\g<3>",
            "packaging/windows/winget.manifest.yaml InstallerUrl",
        )
        _write_if_changed(winget, content, repo_root, changed)

    return changed


def apply_migrate_version(repo_root: Path, version: SemVer) -> list[str]:
    v = str(version)
    changed: list[str] = []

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


def plan_product_release(
    repo_root: Path,
    product: str,
    *,
    all_tags: Sequence[str],
    forced: bool,
    bump_override: str = "auto",
) -> ProductPlan:
    path_matcher = is_system_path if product == "system" else is_migrate_path
    manifest_ver = read_system_version(repo_root) if product == "system" else read_migrate_version(repo_root)
    product_tags = parse_product_tags(product, all_tags)
    existing_tag_set = set(all_tags)
    head_sha = git_rev_parse(repo_root, "HEAD")

    last_ver: SemVer | None = product_tags[-1][0] if product_tags else None
    last_tag: str | None = product_tags[-1][1] if product_tags else None

    if last_tag is not None:
        last_tag_sha = git_rev_parse(repo_root, last_tag)
        diff_files = git_diff_files(repo_root, f"{last_tag}..HEAD")
        owned_diff = tuple(f for f in diff_files if path_matcher(f))
        commits = git_commits_in_range(repo_root, f"{last_tag}..HEAD")
        relevant_commits = [
            c for c in commits if any(path_matcher(f) for f in c.files)
        ] or commits
    else:
        last_tag_sha = None
        # First-ever release for this product: inspect all commits currently in HEAD.
        commits = git_commits_in_range(repo_root, "HEAD")
        owned_diff = tuple(
            sorted({f for c in commits for f in c.files if path_matcher(f)})
        )
        relevant_commits = [c for c in commits if any(path_matcher(f) for f in c.files)]

    # Decide whether this product needs a release.
    if not forced:
        if last_tag is not None and last_tag_sha == head_sha:
            return ProductPlan(
                product=product,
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
            return ProductPlan(
                product=product,
                should_release=False,
                reason=(
                    f"no {product} product files changed since {last_tag}"
                    if last_tag
                    else f"no {product} product files found"
                ),
                last_tag=last_tag,
                last_version=str(last_ver) if last_ver else None,
                manifest_version=str(manifest_ver),
                bump_kind="none",
                next_version=str(manifest_ver),
                next_tag=last_tag or format_tag(product, manifest_ver),
                changed_files=(),
            )

    # Compute next SemVer.
    if last_ver is None:
        if bump_override == "auto":
            bump_kind = "initial"
            candidate = manifest_ver
            reason = f"initial {product} release matching manifest version {manifest_ver}"
        else:
            bump_kind = bump_override
            candidate = manifest_ver.bump(bump_override, pre_v1_breaking_is_minor=False)
            reason = f"explicit {bump_override} bump for initial {product} release"
    else:
        if bump_override == "auto":
            auto_bump = classify_commits_bump(relevant_commits)
            bumped = last_ver.bump(
                auto_bump,
                pre_v1_breaking_is_minor=(product == "migrate"),
            )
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
                reason = f"auto {auto_bump} bump from {last_tag} ({len(owned_diff)} product files changed)"
        else:
            bump_kind = bump_override
            bumped = last_ver.bump(bump_override, pre_v1_breaking_is_minor=False)
            candidate = max(bumped, manifest_ver)
            reason = f"forced {bump_override} bump from {last_tag}"

    # Guarantee the generated tag never collides with any pre-existing git tag.
    next_tag = format_tag(product, candidate)
    while next_tag in existing_tag_set:
        candidate = candidate.bump("patch")
        next_tag = format_tag(product, candidate)
        reason = f"{reason}; incremented past existing tag collision"

    return ProductPlan(
        product=product,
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


def build_commit_message(system_plan: ProductPlan, migrate_plan: ProductPlan) -> str:
    parts: list[str] = []
    if system_plan.should_release:
        parts.append(f"system to {system_plan.next_tag}")
    if migrate_plan.should_release:
        parts.append(f"migrate to {migrate_plan.next_tag}")
    joined = " and ".join(parts) if parts else "manifests"
    return f"chore(release): bump {joined} [skip ci]"


def write_github_outputs(path: Path, outputs: dict[str, str]) -> None:
    with path.open("a", encoding="utf-8") as fh:
        for key, value in outputs.items():
            clean = str(value).replace("\r", " ").replace("\n", " ")
            fh.write(f"{key}={clean}\n")


def main(argv: Sequence[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description="Auto-version & release planner for NexusMemory")
    parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    parser.add_argument(
        "--target",
        choices=["auto", "system", "migrate", "both"],
        default="auto",
        help="Which product(s) to evaluate/release (default: auto detect from changed paths)",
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
        help="Write updated versions into all repository manifests",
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

    eval_system = args.target in {"auto", "system", "both"}
    eval_migrate = args.target in {"auto", "migrate", "both"}

    if eval_system:
        system_plan = plan_product_release(
            repo_root,
            "system",
            all_tags=all_tags,
            forced=args.target in {"system", "both"},
            bump_override=args.bump,
        )
    else:
        sv = read_system_version(repo_root)
        system_plan = ProductPlan(
            product="system",
            should_release=False,
            reason="excluded by --target",
            last_tag=None,
            last_version=None,
            manifest_version=str(sv),
            bump_kind="none",
            next_version=str(sv),
            next_tag=format_tag("system", sv),
            changed_files=(),
        )

    if eval_migrate:
        migrate_plan = plan_product_release(
            repo_root,
            "migrate",
            all_tags=all_tags,
            forced=args.target in {"migrate", "both"},
            bump_override=args.bump,
        )
    else:
        mv = read_migrate_version(repo_root)
        migrate_plan = ProductPlan(
            product="migrate",
            should_release=False,
            reason="excluded by --target",
            last_tag=None,
            last_version=None,
            manifest_version=str(mv),
            bump_kind="none",
            next_version=str(mv),
            next_tag=format_tag("migrate", mv),
            changed_files=(),
        )

    modified_files: list[str] = []
    if args.apply:
        if system_plan.should_release:
            modified_files.extend(
                apply_system_version(repo_root, SemVer.parse(system_plan.next_version))
            )
        if migrate_plan.should_release:
            modified_files.extend(
                apply_migrate_version(repo_root, SemVer.parse(migrate_plan.next_version))
            )

    commit_message = build_commit_message(system_plan, migrate_plan)
    summary = {
        "system": asdict(system_plan),
        "migrate": asdict(migrate_plan),
        "applied": bool(args.apply),
        "modified_files": sorted(set(modified_files)),
        "commit_message": commit_message,
    }

    if args.github_output is not None:
        write_github_outputs(
            args.github_output,
            {
                "release_system": "true" if system_plan.should_release else "false",
                "system_version": system_plan.next_version,
                "system_tag": system_plan.next_tag,
                "system_reason": system_plan.reason,
                "release_migrate": "true" if migrate_plan.should_release else "false",
                "migrate_version": migrate_plan.next_version,
                "migrate_tag": migrate_plan.next_tag,
                "migrate_reason": migrate_plan.reason,
                "files_changed": "true" if modified_files else "false",
                "commit_message": commit_message,
            },
        )

    print(json.dumps(summary, indent=2, ensure_ascii=False))
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
