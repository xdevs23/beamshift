#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
from pathlib import Path
import subprocess
import sys

from migration_parser import MigrationEntry, ParseError, parse_migrations_source

MIGRATIONS_REL_PATH = "crates/store/src/migrations.rs"
BASE_BRANCH_REFS = (
    "refs/heads/main",
    "refs/remotes/origin/main",
    "refs/heads/master",
    "refs/remotes/origin/master",
)
SETTLED_BRANCH_NAMES = frozenset({"main", "master"})


class ViolationKind(Enum):
    FILE_DELETED = "file_deleted"
    EMPTY_MIGRATIONS = "empty_migrations"
    DUPLICATE_VERSION = "duplicate_version"
    NON_SEQUENTIAL_VERSION = "non_sequential_version"
    EMPTY_NAME = "empty_name"
    DUPLICATE_NAME = "duplicate_name"
    EMPTY_SQL = "empty_sql"
    DELETED_VERSION = "deleted_version"
    REORDERED_VERSION = "reordered_version"
    MODIFIED_NAME = "modified_name"
    MODIFIED_FOREIGN_KEYS_FLAG = "modified_foreign_keys_flag"
    MODIFIED_SQL = "modified_sql"


@dataclass(frozen=True)
class Violation:
    kind: ViolationKind
    version: int | None
    detail: str


@dataclass(frozen=True)
class BaselineSnapshot:
    ref_label: str
    entries: tuple[MigrationEntry, ...]


@dataclass(frozen=True)
class GitOutput:
    returncode: int
    stdout: str
    stderr: str


def validate_structure(candidate: tuple[MigrationEntry, ...]) -> list[Violation]:
    violations: list[Violation] = []
    if not candidate:
        violations.append(
            Violation(ViolationKind.EMPTY_MIGRATIONS, None, "MIGRATIONS list must not be empty")
        )
        return violations
    seen_versions: set[int] = set()
    seen_names: dict[str, int] = {}
    for index, entry in enumerate(candidate):
        expected_version = index + 1
        if entry.version in seen_versions:
            violations.append(
                Violation(
                    ViolationKind.DUPLICATE_VERSION,
                    entry.version,
                    f"v{entry.version} ({entry.name}): duplicate migration version",
                )
            )
        else:
            seen_versions.add(entry.version)
            if entry.version != expected_version:
                violations.append(
                    Violation(
                        ViolationKind.NON_SEQUENTIAL_VERSION,
                        entry.version,
                        f"entry #{expected_version} has version v{entry.version} ({entry.name}), expected v{expected_version}",
                    )
                )
        if not entry.name.strip():
            violations.append(
                Violation(
                    ViolationKind.EMPTY_NAME,
                    entry.version,
                    f"v{entry.version}: migration name must not be empty",
                )
            )
        elif entry.name in seen_names:
            first_version = seen_names[entry.name]
            violations.append(
                Violation(
                    ViolationKind.DUPLICATE_NAME,
                    entry.version,
                    f"v{entry.version}: duplicate migration name {entry.name!r} (already used by v{first_version})",
                )
            )
        else:
            seen_names[entry.name] = entry.version
        if not entry.sql.strip():
            violations.append(
                Violation(
                    ViolationKind.EMPTY_SQL,
                    entry.version,
                    f"v{entry.version} ({entry.name}): migration SQL must not be empty",
                )
            )
    return violations


def verify_immutability(
    baseline: tuple[MigrationEntry, ...] | None,
    candidate: tuple[MigrationEntry, ...],
) -> list[Violation]:
    violations: list[Violation] = []
    if baseline is not None:
        by_version: dict[int, list[tuple[int, MigrationEntry]]] = {}
        for idx, entry in enumerate(candidate):
            by_version.setdefault(entry.version, []).append((idx, entry))
        for base_idx, base_entry in enumerate(baseline):
            matches = by_version.get(base_entry.version)
            if not matches:
                violations.append(
                    Violation(
                        ViolationKind.DELETED_VERSION,
                        base_entry.version,
                        f"v{base_entry.version} ({base_entry.name}): settled migration was deleted",
                    )
                )
                continue
            cand_idx, cand_entry = matches[0]
            if cand_idx != base_idx:
                violations.append(
                    Violation(
                        ViolationKind.REORDERED_VERSION,
                        base_entry.version,
                        f"v{base_entry.version} ({base_entry.name}): settled migration moved from position {base_idx + 1} to {cand_idx + 1}",
                    )
                )
            if cand_entry.name != base_entry.name:
                violations.append(
                    Violation(
                        ViolationKind.MODIFIED_NAME,
                        base_entry.version,
                        f"v{base_entry.version}: name changed from {base_entry.name!r} to {cand_entry.name!r}",
                    )
                )
            if cand_entry.disables_foreign_keys != base_entry.disables_foreign_keys:
                violations.append(
                    Violation(
                        ViolationKind.MODIFIED_FOREIGN_KEYS_FLAG,
                        base_entry.version,
                        f"v{base_entry.version} ({base_entry.name}): disables_foreign_keys changed from {str(base_entry.disables_foreign_keys).lower()} to {str(cand_entry.disables_foreign_keys).lower()}",
                    )
                )
            if cand_entry.sql != base_entry.sql:
                violations.append(
                    Violation(
                        ViolationKind.MODIFIED_SQL,
                        base_entry.version,
                        f"v{base_entry.version} ({base_entry.name}): SQL was modified",
                    )
                )
    violations.extend(validate_structure(candidate))
    return violations


def run_git(args: list[str], cwd: Path | None = None) -> GitOutput:
    completed = subprocess.run(
        ["git", *args],
        cwd=cwd,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    return GitOutput(completed.returncode, completed.stdout, completed.stderr)


def resolve_repo_root(cwd: Path | None = None) -> Path | None:
    result = run_git(["rev-parse", "--show-toplevel"], cwd=cwd)
    if result.returncode != 0:
        return None
    raw = result.stdout.strip()
    return Path(raw) if raw else None


def git_show_file(spec: str, cwd: Path | None = None) -> str | None:
    result = run_git(["show", spec], cwd=cwd)
    if result.returncode == 0:
        return result.stdout
    return None


def resolve_baseline(rel_path: str, cwd: Path | None = None) -> BaselineSnapshot | None:
    head_check = run_git(["rev-parse", "--verify", "--quiet", "HEAD"], cwd=cwd)
    if head_check.returncode != 0:
        return None
    branch_res = run_git(["symbolic-ref", "--quiet", "--short", "HEAD"], cwd=cwd)
    current_branch = branch_res.stdout.strip() if branch_res.returncode == 0 else None
    if current_branch is None or current_branch in SETTLED_BRANCH_NAMES:
        head_source = git_show_file(f"HEAD:{rel_path}", cwd=cwd)
        if head_source is None:
            return None
        return BaselineSnapshot("HEAD", parse_migrations_source(head_source))

    best_snapshot: BaselineSnapshot | None = None
    best_max_version = -1
    found_any_merge_base = False
    for ref in BASE_BRANCH_REFS:
        if run_git(["rev-parse", "--verify", "--quiet", ref], cwd=cwd).returncode != 0:
            continue
        merge_base_res = run_git(["merge-base", "HEAD", ref], cwd=cwd)
        if merge_base_res.returncode != 0:
            continue
        found_any_merge_base = True
        merge_base = merge_base_res.stdout.strip()
        base_source = git_show_file(f"{merge_base}:{rel_path}", cwd=cwd)
        if base_source is None:
            continue
        entries = parse_migrations_source(base_source)
        max_version = max((entry.version for entry in entries), default=0)
        if max_version > best_max_version:
            best_max_version = max_version
            best_snapshot = BaselineSnapshot(f"merge-base(HEAD, {ref})", entries)

    if found_any_merge_base:
        return best_snapshot

    head_source = git_show_file(f"HEAD:{rel_path}", cwd=cwd)
    if head_source is None:
        return None
    return BaselineSnapshot("HEAD", parse_migrations_source(head_source))


def format_violations(
    violations: list[Violation],
    baseline: BaselineSnapshot | None,
) -> str:
    lines = ["SQLite migration immutability check failed:"]
    for violation in violations:
        lines.append(f"  - {violation.detail}")
    next_version = (
        max((entry.version for entry in baseline.entries), default=0) + 1
        if baseline is not None
        else 1
    )
    if baseline is not None:
        lines.append(f"Baseline compared against: {baseline.ref_label} (v1..v{next_version - 1}).")
    lines.append(
        f"Settled SQLite migrations are immutable. Revert changes to existing migrations and add a new forward migration (SchemaVersion::new({next_version})) instead."
    )
    return "\n".join(lines) + "\n"


def check_staged(rel_path: str = MIGRATIONS_REL_PATH, cwd: Path | None = None) -> int:
    repo_root = cwd if cwd is not None else resolve_repo_root()
    if repo_root is None:
        sys.stderr.write("error: not inside a Git repository\n")
        return 1

    try:
        baseline = resolve_baseline(rel_path, cwd=repo_root)
    except ParseError as err:
        sys.stderr.write(f"error: failed to parse baseline {rel_path}: {err}\n")
        return 1

    staged_source = git_show_file(f":{rel_path}", cwd=repo_root)
    if staged_source is None:
        if baseline is not None and baseline.entries:
            violations = [
                Violation(
                    ViolationKind.FILE_DELETED,
                    None,
                    f"{rel_path} was deleted from the staged index while {len(baseline.entries)} settled migration(s) exist",
                )
            ]
            sys.stderr.write(format_violations(violations, baseline))
            return 1
        return 0

    try:
        staged_entries = parse_migrations_source(staged_source)
    except ParseError as err:
        sys.stderr.write(f"error: failed to parse staged {rel_path}: {err}\n")
        return 1

    violations = verify_immutability(
        baseline.entries if baseline is not None else None,
        staged_entries,
    )
    if violations:
        sys.stderr.write(format_violations(violations, baseline))
        return 1
    return 0


def check_file(candidate_path: Path, baseline_path: Path | None) -> int:
    try:
        candidate_entries = parse_migrations_source(candidate_path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, ParseError) as err:
        sys.stderr.write(f"error: failed to parse {candidate_path}: {err}\n")
        return 1

    baseline_snapshot: BaselineSnapshot | None = None
    if baseline_path is not None:
        try:
            baseline_entries = parse_migrations_source(baseline_path.read_text(encoding="utf-8"))
        except (OSError, UnicodeDecodeError, ParseError) as err:
            sys.stderr.write(f"error: failed to parse baseline {baseline_path}: {err}\n")
            return 1
        baseline_snapshot = BaselineSnapshot(str(baseline_path), baseline_entries)

    violations = verify_immutability(
        baseline_snapshot.entries if baseline_snapshot is not None else None,
        candidate_entries,
    )
    if violations:
        sys.stderr.write(format_violations(violations, baseline_snapshot))
        return 1
    return 0


def print_digests(path: Path) -> int:
    try:
        entries = parse_migrations_source(path.read_text(encoding="utf-8"))
    except (OSError, UnicodeDecodeError, ParseError) as err:
        sys.stderr.write(f"error: failed to parse {path}: {err}\n")
        return 1
    for entry in entries:
        sys.stdout.write(f"{entry.version} {entry.name} {entry.canonical_digest()}\n")
    return 0


def main(argv: list[str]) -> int:
    if len(argv) == 2 and argv[1] == "--staged":
        return check_staged()
    if len(argv) == 3 and argv[1] == "--file":
        return check_file(Path(argv[2]), None)
    if len(argv) == 5 and argv[1] == "--file" and argv[3] == "--baseline-file":
        return check_file(Path(argv[2]), Path(argv[4]))
    if len(argv) == 3 and argv[1] == "--print-digests":
        return print_digests(Path(argv[2]))
    sys.stderr.write(
        "usage: check_migration_immutability.py (--staged | --file <path> [--baseline-file <path>] | --print-digests <path>)\n"
    )
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
