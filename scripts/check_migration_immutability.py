#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
import os
from pathlib import Path
import stat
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
REGULAR_FILE_MODES = frozenset({"100644", "100755"})
MAX_MIGRATIONS_FILE_BYTES = 16 * 1024 * 1024


class GitCommandError(Exception):
    pass


class UnsafeFileError(Exception):
    pass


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


@dataclass(frozen=True)
class GitBytesOutput:
    returncode: int
    stdout: bytes
    stderr: str


def validate_structure(candidate: tuple[MigrationEntry, ...]) -> list[Violation]:
    violations: list[Violation] = []
    if not candidate:
        return [Violation(ViolationKind.EMPTY_MIGRATIONS, None, "MIGRATIONS list must not be empty")]
    seen_versions: set[int] = set()
    seen_names: dict[str, int] = {}
    for index, entry in enumerate(candidate):
        expected = index + 1
        ver, name = entry.version, entry.name
        if ver in seen_versions:
            violations.append(Violation(ViolationKind.DUPLICATE_VERSION, ver, f"v{ver} ({name}): duplicate migration version"))
        else:
            seen_versions.add(ver)
            if ver != expected:
                violations.append(
                    Violation(ViolationKind.NON_SEQUENTIAL_VERSION, ver, f"entry #{expected} has version v{ver} ({name}), expected v{expected}")
                )
        if not name.strip():
            violations.append(Violation(ViolationKind.EMPTY_NAME, ver, f"v{ver}: migration name must not be empty"))
        elif name in seen_names:
            first = seen_names[name]
            violations.append(Violation(ViolationKind.DUPLICATE_NAME, ver, f"v{ver}: duplicate migration name {name!r} (already used by v{first})"))
        else:
            seen_names[name] = ver
        if not entry.sql.strip():
            violations.append(Violation(ViolationKind.EMPTY_SQL, ver, f"v{ver} ({name}): migration SQL must not be empty"))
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
        for base_idx, base in enumerate(baseline):
            ver, name = base.version, base.name
            matches = by_version.get(ver)
            if not matches:
                violations.append(Violation(ViolationKind.DELETED_VERSION, ver, f"v{ver} ({name}): settled migration was deleted"))
                continue
            cand_idx, cand = matches[0]
            if cand_idx != base_idx:
                violations.append(
                    Violation(ViolationKind.REORDERED_VERSION, ver, f"v{ver} ({name}): settled migration moved from position {base_idx + 1} to {cand_idx + 1}")
                )
            if cand.name != name:
                violations.append(Violation(ViolationKind.MODIFIED_NAME, ver, f"v{ver}: name changed from {name!r} to {cand.name!r}"))
            if cand.disables_foreign_keys != base.disables_foreign_keys:
                old_fk = str(base.disables_foreign_keys).lower()
                new_fk = str(cand.disables_foreign_keys).lower()
                violations.append(
                    Violation(ViolationKind.MODIFIED_FOREIGN_KEYS_FLAG, ver, f"v{ver} ({name}): disables_foreign_keys changed from {old_fk} to {new_fk}")
                )
            if cand.sql != base.sql:
                violations.append(Violation(ViolationKind.MODIFIED_SQL, ver, f"v{ver} ({name}): SQL was modified"))
    violations.extend(validate_structure(candidate))
    return violations


def _check_size_limit(size: int, label: str) -> None:
    if size > MAX_MIGRATIONS_FILE_BYTES:
        raise UnsafeFileError(f"{label}: size {size} bytes exceeds limit of {MAX_MIGRATIONS_FILE_BYTES} bytes")


def read_regular_text_file(path: Path) -> str:
    st = os.lstat(path)
    if stat.S_ISLNK(st.st_mode):
        raise UnsafeFileError(f"{path}: symlinks are not allowed")
    if not stat.S_ISREG(st.st_mode):
        raise UnsafeFileError(f"{path}: must be a regular file")
    _check_size_limit(st.st_size, str(path))
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    fd = os.open(path, flags)
    with os.fdopen(fd, "rb") as handle:
        fst = os.fstat(handle.fileno())
        if not stat.S_ISREG(fst.st_mode):
            raise UnsafeFileError(f"{path}: must be a regular file")
        _check_size_limit(fst.st_size, str(path))
        raw = handle.read(MAX_MIGRATIONS_FILE_BYTES + 1)
    _check_size_limit(len(raw), str(path))
    return raw.decode("utf-8")


def run_git(args: list[str], cwd: Path | None = None) -> GitOutput:
    completed = subprocess.run(
        ["git", *args], cwd=cwd, capture_output=True, text=True, encoding="utf-8", check=False
    )
    return GitOutput(completed.returncode, completed.stdout, completed.stderr)


def run_git_bytes(args: list[str], cwd: Path | None = None) -> GitBytesOutput:
    completed = subprocess.run(["git", *args], cwd=cwd, capture_output=True, check=False)
    return GitBytesOutput(
        completed.returncode, completed.stdout, completed.stderr.decode("utf-8", errors="replace")
    )


def run_git_optional(args: list[str], cwd: Path | None = None) -> str | None:
    res = run_git(args, cwd=cwd)
    if res.returncode == 0:
        return res.stdout.strip()
    if res.returncode == 1:
        return None
    raise GitCommandError(f"git {' '.join(args)} failed (rc={res.returncode}): {res.stderr.strip()}")


def resolve_repo_root(cwd: Path | None = None) -> Path | None:
    res = run_git(["rev-parse", "--show-toplevel"], cwd=cwd)
    raw = res.stdout.strip() if res.returncode == 0 else ""
    return Path(raw) if raw else None


def resolve_commit_oid(rev: str, cwd: Path | None = None) -> str | None:
    oid = run_git_optional(["rev-parse", "--verify", "--quiet", f"{rev}^{{commit}}"], cwd=cwd)
    if oid == "":
        raise GitCommandError(f"git rev-parse {rev}^{{commit}} returned empty output")
    return oid


def read_git_blob(oid: str, label: str, cwd: Path | None = None) -> str:
    size_res = run_git(["cat-file", "-s", oid], cwd=cwd)
    if size_res.returncode != 0:
        raise GitCommandError(f"git cat-file -s {oid} ({label}) failed: {size_res.stderr.strip()}")
    try:
        blob_size = int(size_res.stdout.strip())
    except ValueError as err:
        raise GitCommandError(f"git cat-file -s {oid} ({label}) returned invalid size {size_res.stdout!r}") from err
    _check_size_limit(blob_size, label)
    blob_res = run_git_bytes(["cat-file", "blob", oid], cwd=cwd)
    if blob_res.returncode != 0:
        raise GitCommandError(f"git cat-file blob {oid} ({label}) failed: {blob_res.stderr.strip()}")
    _check_size_limit(len(blob_res.stdout), label)
    return blob_res.stdout.decode("utf-8")


def parse_single_nul_record(stdout: str, rel_path: str, label: str) -> tuple[str, str, str] | None:
    if not stdout:
        return None
    records = [record for record in stdout.split("\0") if record]
    if len(records) != 1:
        raise UnsafeFileError(f"{label}: expected single Git entry, got {len(records)}")
    meta, _, entry_path = records[0].partition("\t")
    if entry_path != rel_path:
        raise UnsafeFileError(f"{label}: unexpected Git path {entry_path!r}")
    parts = meta.split(" ")
    if len(parts) != 3:
        raise GitCommandError(f"{label}: malformed Git metadata {meta!r}")
    return parts[0], parts[1], parts[2]


def git_show_file(rev: str, rel_path: str, cwd: Path | None = None) -> str | None:
    tree_res = run_git(["ls-tree", "-z", rev, "--", rel_path], cwd=cwd)
    if tree_res.returncode != 0:
        raise GitCommandError(f"git ls-tree {rev} -- {rel_path} failed: {tree_res.stderr.strip()}")
    parsed = parse_single_nul_record(tree_res.stdout, rel_path, f"{rev}:{rel_path}")
    if parsed is None:
        return None
    mode, obj_type, oid = parsed
    if obj_type != "blob" or mode not in REGULAR_FILE_MODES:
        raise UnsafeFileError(
            f"{rev}:{rel_path}: expected regular file blob (100644/100755), got {obj_type} mode {mode}"
        )
    return read_git_blob(oid, f"{rev}:{rel_path}", cwd=cwd)


def read_staged_file(rel_path: str, cwd: Path) -> str | None:
    index_res = run_git(["ls-files", "-s", "-z", "--", rel_path], cwd=cwd)
    if index_res.returncode != 0:
        raise GitCommandError(f"git ls-files -s -- {rel_path} failed: {index_res.stderr.strip()}")
    parsed = parse_single_nul_record(index_res.stdout, rel_path, f"staged {rel_path}")
    if parsed is None:
        return None
    mode, oid, stage = parsed
    if stage != "0":
        raise UnsafeFileError(f"staged {rel_path}: unmerged index stage {stage}")
    if mode not in REGULAR_FILE_MODES:
        raise UnsafeFileError(
            f"staged {rel_path}: unsupported Git mode {mode}; only regular files (100644/100755) are allowed"
        )
    return read_git_blob(oid, f":{rel_path}", cwd=cwd)


def prune_dominated_baselines(snapshots: list[BaselineSnapshot]) -> list[BaselineSnapshot]:
    result: list[BaselineSnapshot] = []
    for idx, snap in enumerate(snapshots):
        dominated = any(
            idx != other_idx
            and (
                (len(other.entries) > len(snap.entries) and other.entries[: len(snap.entries)] == snap.entries)
                or (other.entries == snap.entries and other_idx < idx)
            )
            for other_idx, other in enumerate(snapshots)
        )
        if not dominated:
            result.append(snap)
    return result


def resolve_baselines(rel_path: str, cwd: Path | None = None) -> list[BaselineSnapshot]:
    head_oid = resolve_commit_oid("HEAD", cwd=cwd)
    merge_head_oid = resolve_commit_oid("MERGE_HEAD", cwd=cwd)
    existing_base_refs = [
        ref for ref in BASE_BRANCH_REFS if run_git_optional(["show-ref", "--verify", "--quiet", ref], cwd=cwd) is not None
    ]

    candidate_revs: list[tuple[str, str]] = []
    seen_oids: set[str] = set()

    def add_candidate(label: str, oid: str | None) -> None:
        if oid is None or oid in seen_oids:
            return
        seen_oids.add(oid)
        candidate_revs.append((label, oid))

    def add_merge_bases(prefix: str, tip_oid: str) -> bool:
        found = False
        for ref in existing_base_refs:
            mb = run_git_optional(["merge-base", tip_oid, ref], cwd=cwd)
            if mb is not None:
                found = True
                add_candidate(f"merge-base({prefix}, {ref})", mb)
        return found

    if head_oid is None:
        for ref in existing_base_refs:
            add_candidate(ref, resolve_commit_oid(ref, cwd=cwd))
        if merge_head_oid is not None:
            add_merge_bases("MERGE_HEAD", merge_head_oid)
            add_candidate("MERGE_HEAD", merge_head_oid)
    else:
        current_branch = run_git_optional(["symbolic-ref", "--quiet", "--short", "HEAD"], cwd=cwd) or None
        if current_branch is not None and current_branch in SETTLED_BRANCH_NAMES:
            add_candidate("HEAD", head_oid)
            add_merge_bases("HEAD", head_oid)
            if merge_head_oid is not None:
                add_merge_bases("MERGE_HEAD", merge_head_oid)
        else:
            found_head_mb = add_merge_bases("HEAD", head_oid)
            if merge_head_oid is not None:
                add_merge_bases("MERGE_HEAD", merge_head_oid)
                add_candidate("MERGE_HEAD", merge_head_oid)
            if not existing_base_refs and merge_head_oid is None:
                add_candidate("HEAD", head_oid)
            elif existing_base_refs and not found_head_mb:
                for ref in existing_base_refs:
                    add_candidate(ref, resolve_commit_oid(ref, cwd=cwd))
                add_candidate("HEAD", head_oid)

    snapshots: list[BaselineSnapshot] = []
    for label, oid in candidate_revs:
        source = git_show_file(oid, rel_path, cwd=cwd)
        if source is not None:
            snapshots.append(BaselineSnapshot(label, parse_migrations_source(source)))
    return prune_dominated_baselines(snapshots)


def format_violations(violations: list[Violation], baseline: BaselineSnapshot | None) -> str:
    lines = ["SQLite migration immutability check failed:"]
    lines.extend(f"  - {violation.detail}" for violation in violations)
    next_version = max((entry.version for entry in baseline.entries), default=0) + 1 if baseline is not None else 1
    if baseline is not None:
        lines.append(f"Baseline compared against: {baseline.ref_label} (v1..v{next_version - 1}).")
    lines.append(
        f"Settled SQLite migrations are immutable. Revert changes to existing migrations and add a new forward migration (SchemaVersion::new({next_version})) instead."
    )
    return "\n".join(lines) + "\n"


def check_against_baselines(
    baselines: list[BaselineSnapshot],
    candidate_entries: tuple[MigrationEntry, ...],
) -> int:
    targets: list[BaselineSnapshot | None] = list(baselines) if baselines else [None]
    failed = False
    for baseline in targets:
        violations = verify_immutability(baseline.entries if baseline is not None else None, candidate_entries)
        if violations:
            sys.stderr.write(format_violations(violations, baseline))
            failed = True
    return 1 if failed else 0


def check_missing_file(baselines: list[BaselineSnapshot], rel_path: str, location: str) -> int:
    non_empty = [baseline for baseline in baselines if baseline.entries]
    if not non_empty:
        return 0
    baseline = non_empty[0]
    detail = f"{rel_path} was deleted from {location} while {len(baseline.entries)} settled migration(s) exist"
    sys.stderr.write(format_violations([Violation(ViolationKind.FILE_DELETED, None, detail)], baseline))
    return 1


def parse_source_or_report(source: str, label: str) -> tuple[MigrationEntry, ...] | None:
    try:
        return parse_migrations_source(source)
    except ParseError as err:
        sys.stderr.write(f"error: failed to parse {label}: {err}\n")
        return None


def parse_file_or_report(path: Path, label: str) -> tuple[MigrationEntry, ...] | None:
    try:
        return parse_migrations_source(read_regular_text_file(path))
    except (OSError, UnsafeFileError, UnicodeDecodeError, ParseError) as err:
        sys.stderr.write(f"error: failed to parse {label}: {err}\n")
        return None


def resolve_repo_and_baselines(rel_path: str, cwd: Path | None) -> tuple[Path, list[BaselineSnapshot]] | None:
    repo_root = cwd if cwd is not None else resolve_repo_root()
    if repo_root is None:
        sys.stderr.write("error: not inside a Git repository\n")
        return None
    try:
        baselines = resolve_baselines(rel_path, cwd=repo_root)
    except (GitCommandError, UnsafeFileError, UnicodeDecodeError, ParseError) as err:
        sys.stderr.write(f"error: failed to resolve baseline {rel_path}: {err}\n")
        return None
    return repo_root, baselines


def check_staged(rel_path: str = MIGRATIONS_REL_PATH, cwd: Path | None = None) -> int:
    resolved = resolve_repo_and_baselines(rel_path, cwd)
    if resolved is None:
        return 1
    repo_root, baselines = resolved
    try:
        staged_source = read_staged_file(rel_path, cwd=repo_root)
    except (GitCommandError, UnsafeFileError, UnicodeDecodeError) as err:
        sys.stderr.write(f"error: failed to read staged {rel_path}: {err}\n")
        return 1
    if staged_source is None:
        return check_missing_file(baselines, rel_path, "the staged index")
    staged_entries = parse_source_or_report(staged_source, f"staged {rel_path}")
    return 1 if staged_entries is None else check_against_baselines(baselines, staged_entries)


def check_working_tree(rel_path: str = MIGRATIONS_REL_PATH, cwd: Path | None = None) -> int:
    resolved = resolve_repo_and_baselines(rel_path, cwd)
    if resolved is None:
        return 1
    repo_root, baselines = resolved
    target_path = repo_root / rel_path
    try:
        source = read_regular_text_file(target_path)
    except FileNotFoundError:
        return check_missing_file(baselines, rel_path, "the working tree")
    except (OSError, UnsafeFileError, UnicodeDecodeError) as err:
        sys.stderr.write(f"error: failed to read {target_path}: {err}\n")
        return 1
    candidate_entries = parse_source_or_report(source, str(target_path))
    return 1 if candidate_entries is None else check_against_baselines(baselines, candidate_entries)


def check_file(candidate_path: Path, baseline_path: Path | None) -> int:
    candidate_entries = parse_file_or_report(candidate_path, str(candidate_path))
    if candidate_entries is None:
        return 1
    baselines: list[BaselineSnapshot] = []
    if baseline_path is not None:
        baseline_entries = parse_file_or_report(baseline_path, f"baseline {baseline_path}")
        if baseline_entries is None:
            return 1
        baselines.append(BaselineSnapshot(str(baseline_path), baseline_entries))
    return check_against_baselines(baselines, candidate_entries)


def print_digests(path: Path) -> int:
    entries = parse_file_or_report(path, str(path))
    if entries is None:
        return 1
    for entry in entries:
        sys.stdout.write(f"{entry.version} {entry.name} {entry.canonical_digest()}\n")
    return 0


def main(argv: list[str]) -> int:
    if len(argv) == 2 and argv[1] == "--staged":
        return check_staged()
    if len(argv) == 2 and argv[1] == "--working-tree":
        return check_working_tree()
    if len(argv) == 3 and argv[1] == "--file":
        return check_file(Path(argv[2]), None)
    if len(argv) == 5 and argv[1] == "--file" and argv[3] == "--baseline-file":
        return check_file(Path(argv[2]), Path(argv[4]))
    if len(argv) == 3 and argv[1] == "--print-digests":
        return print_digests(Path(argv[2]))
    sys.stderr.write(
        "usage: check_migration_immutability.py (--staged | --working-tree | --file <path> [--baseline-file <path>] | --print-digests <path>)\n"
    )
    return 2


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
