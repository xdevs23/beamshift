#!/usr/bin/env python3
# SPDX-License-Identifier: AGPL-3.0-only
from __future__ import annotations

import argparse
from dataclasses import dataclass
from enum import Enum
import errno
import json
import os
from pathlib import Path, PurePosixPath
import stat
import sys
import tempfile

MAX_LINES = 500
CRATES_DIR_NAME = "crates"
RUST_SUFFIX = ".rs"
DEFAULT_EXEMPTIONS_REL = Path("scripts/rust_file_size_exemptions.json")


class ExemptionError(Exception):
    pass


class ScanError(Exception):
    pass


class ViolationKind(Enum):
    NEW_FILE_EXCEEDS_LIMIT = "new_file_exceeds_limit"
    EXEMPTED_FILE_GREW = "exempted_file_grew"
    STALE_EXEMPTION_UNDER_LIMIT = "stale_exemption_under_limit"
    STALE_EXEMPTION_DELETED = "stale_exemption_deleted"


@dataclass(frozen=True)
class RawJsonObject:
    pairs: tuple[tuple[str, object], ...]


@dataclass(frozen=True)
class ScannedFile:
    rel_path: str
    line_count: int


@dataclass(frozen=True)
class ExemptionEntry:
    rel_path: str
    ceiling: int


@dataclass(frozen=True)
class TightenableEntry:
    rel_path: str
    ceiling: int
    actual_lines: int


@dataclass(frozen=True)
class Violation:
    kind: ViolationKind
    rel_path: str
    actual_lines: int | None
    limit_lines: int
    detail: str


@dataclass(frozen=True)
class CheckResult:
    scanned_files: int
    violations: tuple[Violation, ...]
    tightenable: tuple[TightenableEntry, ...]


@dataclass(frozen=True)
class RatchetResult:
    entries: tuple[ExemptionEntry, ...]
    tightened: tuple[TightenableEntry, ...]
    removed_under_limit: tuple[str, ...]
    removed_deleted: tuple[str, ...]
    changed: bool


def count_lines(data: bytes) -> int:
    return len(data.splitlines())


def read_regular_bytes(path: Path, error_type: type[Exception]) -> bytes:
    flags = os.O_RDONLY | getattr(os, "O_NOFOLLOW", 0) | getattr(os, "O_NONBLOCK", 0)
    try:
        fd = os.open(path, flags)
    except OSError as err:
        if err.errno == errno.ELOOP:
            raise error_type(f"symlink not allowed: {path}") from err
        raise error_type(f"failed to open {path}: {err}") from err
    try:
        if not stat.S_ISREG(os.fstat(fd).st_mode):
            raise error_type(f"non-regular file not allowed: {path}")
    except Exception:
        os.close(fd)
        raise
    with os.fdopen(fd, "rb") as handle:
        return handle.read()


def validate_exemption_path(rel_path: object) -> str:
    if not isinstance(rel_path, str) or not rel_path:
        raise ExemptionError(f"exemption path must be a non-empty string, got {rel_path!r}")
    if "\x00" in rel_path or "\\" in rel_path or rel_path.startswith("/") or rel_path.endswith("/") or "//" in rel_path:
        raise ExemptionError(f"exemption path must be a normalized POSIX relative path: {rel_path!r}")
    parts = rel_path.split("/")
    if len(parts) < 2 or parts[0] != CRATES_DIR_NAME:
        raise ExemptionError(f"exemption path must reside under {CRATES_DIR_NAME}/: {rel_path!r}")
    if any(part in ("", ".", "..") for part in parts):
        raise ExemptionError(f"exemption path must not contain traversal segments: {rel_path!r}")
    if not parts[-1].endswith(RUST_SUFFIX) or parts[-1] == RUST_SUFFIX:
        raise ExemptionError(f"exemption path must end with {RUST_SUFFIX}: {rel_path!r}")
    if PurePosixPath(*parts).as_posix() != rel_path:
        raise ExemptionError(f"exemption path is not canonical POSIX: {rel_path!r}")
    return rel_path


def _parse_object_pairs(pairs: list[tuple[str, object]]) -> RawJsonObject:
    seen: set[str] = set()
    for key, _val in pairs:
        if key in seen:
            raise ExemptionError(f"duplicate exemption key: {key!r}")
        seen.add(key)
    return RawJsonObject(tuple(pairs))


def parse_exemptions_text(text: str) -> tuple[ExemptionEntry, ...]:
    try:
        parsed: object = json.loads(text, object_pairs_hook=_parse_object_pairs)
    except json.JSONDecodeError as err:
        raise ExemptionError(f"invalid exemptions JSON: {err}") from err
    if not isinstance(parsed, RawJsonObject):
        raise ExemptionError("exemptions JSON must be a top-level JSON object")

    entries: list[ExemptionEntry] = []
    previous_key: str | None = None
    for raw_key, raw_value in parsed.pairs:
        rel_path = validate_exemption_path(raw_key)
        if previous_key is not None and rel_path < previous_key:
            raise ExemptionError(f"exemption keys must be sorted lexicographically ({rel_path!r} after {previous_key!r})")
        previous_key = rel_path
        if isinstance(raw_value, bool) or not isinstance(raw_value, int):
            raise ExemptionError(f"exemption ceiling for {rel_path!r} must be an integer, got {raw_value!r}")
        if raw_value <= MAX_LINES:
            raise ExemptionError(f"exemption ceiling for {rel_path!r} must be > {MAX_LINES}, got {raw_value}")
        entries.append(ExemptionEntry(rel_path, raw_value))
    return tuple(entries)


def load_exemptions(path: Path) -> tuple[ExemptionEntry, ...]:
    raw_bytes = read_regular_bytes(path, ExemptionError)
    try:
        text = raw_bytes.decode("utf-8")
    except UnicodeDecodeError as err:
        raise ExemptionError(f"exemptions file is not valid UTF-8: {err}") from err
    return parse_exemptions_text(text)


def format_exemptions_json(entries: tuple[ExemptionEntry, ...]) -> str:
    ordered = {entry.rel_path: entry.ceiling for entry in sorted(entries, key=lambda item: item.rel_path)}
    return json.dumps(ordered, indent=2) + "\n"


def write_exemptions(path: Path, entries: tuple[ExemptionEntry, ...]) -> None:
    try:
        st = os.lstat(path)
    except FileNotFoundError:
        st = None
    except OSError as err:
        raise ExemptionError(f"failed to stat {path}: {err}") from err
    if st is not None and not stat.S_ISREG(st.st_mode):
        kind = "symlink" if stat.S_ISLNK(st.st_mode) else "non-regular file"
        raise ExemptionError(f"refusing to write {kind}: {path}")
    rendered = format_exemptions_json(entries)
    tmp_name: str | None = None
    try:
        with tempfile.NamedTemporaryFile(
            mode="w", encoding="utf-8", dir=path.parent, prefix=f".{path.name}.", suffix=".tmp", delete=False
        ) as handle:
            tmp_name = handle.name
            handle.write(rendered)
        os.chmod(tmp_name, stat.S_IMODE(st.st_mode) if st is not None else 0o644)
        os.replace(tmp_name, path)
        tmp_name = None
    except OSError as err:
        raise ExemptionError(f"failed to write {path}: {err}") from err
    finally:
        if tmp_name is not None:
            Path(tmp_name).unlink(missing_ok=True)


def _scan_dir(current_dir: Path, rel_prefix: str, results: list[ScannedFile]) -> None:
    try:
        with os.scandir(current_dir) as iterator:
            dir_entries = sorted(iterator, key=lambda item: item.name)
    except OSError as err:
        raise ScanError(f"failed to scan directory {rel_prefix}: {err}") from err
    for entry in dir_entries:
        rel_path = f"{rel_prefix}/{entry.name}"
        try:
            st = entry.stat(follow_symlinks=False)
        except OSError as err:
            raise ScanError(f"failed to stat {rel_path}: {err}") from err
        if stat.S_ISLNK(st.st_mode):
            raise ScanError(f"symlink not allowed under {CRATES_DIR_NAME}/: {rel_path}")
        if stat.S_ISDIR(st.st_mode):
            _scan_dir(Path(entry.path), rel_path, results)
        elif stat.S_ISREG(st.st_mode):
            if entry.name.endswith(RUST_SUFFIX):
                results.append(ScannedFile(rel_path, count_lines(read_regular_bytes(Path(entry.path), ScanError))))
        else:
            raise ScanError(f"non-regular file not allowed under {CRATES_DIR_NAME}/: {rel_path}")


def scan_rust_files(root: Path) -> tuple[ScannedFile, ...]:
    crates_dir = root / CRATES_DIR_NAME
    try:
        st = os.lstat(crates_dir)
    except OSError as err:
        raise ScanError(f"failed to access {crates_dir}: {err}") from err
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISDIR(st.st_mode):
        raise ScanError(f"{crates_dir} must be a non-symlink directory")
    results: list[ScannedFile] = []
    _scan_dir(crates_dir, CRATES_DIR_NAME, results)
    results.sort(key=lambda item: item.rel_path)
    return tuple(results)


def evaluate_file_sizes(
    scanned: tuple[ScannedFile, ...],
    exemptions: tuple[ExemptionEntry, ...],
) -> CheckResult:
    actual_by_path = {item.rel_path: item.line_count for item in scanned}
    ceiling_by_path = {entry.rel_path: entry.ceiling for entry in exemptions}
    violations: list[Violation] = []
    tightenable: list[TightenableEntry] = []

    for item in scanned:
        ceiling = ceiling_by_path.get(item.rel_path)
        if ceiling is None:
            if item.line_count > MAX_LINES:
                detail = f"{item.rel_path}: {item.line_count} lines exceeds {MAX_LINES}-line limit"
                violations.append(Violation(ViolationKind.NEW_FILE_EXCEEDS_LIMIT, item.rel_path, item.line_count, MAX_LINES, detail))
        elif item.line_count > ceiling:
            detail = f"{item.rel_path}: {item.line_count} lines exceeds exempted ceiling of {ceiling}"
            violations.append(Violation(ViolationKind.EXEMPTED_FILE_GREW, item.rel_path, item.line_count, ceiling, detail))
        elif item.line_count <= MAX_LINES:
            detail = (
                f"{item.rel_path}: {item.line_count} lines is now <= {MAX_LINES}; "
                f"remove stale entry from {DEFAULT_EXEMPTIONS_REL.as_posix()} (ceiling {ceiling})"
            )
            violations.append(Violation(ViolationKind.STALE_EXEMPTION_UNDER_LIMIT, item.rel_path, item.line_count, ceiling, detail))
        elif item.line_count < ceiling:
            tightenable.append(TightenableEntry(item.rel_path, ceiling, item.line_count))

    for entry in exemptions:
        if entry.rel_path not in actual_by_path:
            detail = (
                f"{entry.rel_path}: exempted file no longer exists; "
                f"remove stale entry from {DEFAULT_EXEMPTIONS_REL.as_posix()} (ceiling {entry.ceiling})"
            )
            violations.append(Violation(ViolationKind.STALE_EXEMPTION_DELETED, entry.rel_path, None, entry.ceiling, detail))

    return CheckResult(len(scanned), tuple(violations), tuple(tightenable))


def compute_ratchet(
    scanned: tuple[ScannedFile, ...],
    exemptions: tuple[ExemptionEntry, ...],
) -> RatchetResult:
    actual_by_path = {item.rel_path: item.line_count for item in scanned}
    updated: list[ExemptionEntry] = []
    tightened: list[TightenableEntry] = []
    removed_under_limit: list[str] = []
    removed_deleted: list[str] = []

    for entry in exemptions:
        actual = actual_by_path.get(entry.rel_path)
        if actual is None:
            removed_deleted.append(entry.rel_path)
        elif actual <= MAX_LINES:
            removed_under_limit.append(entry.rel_path)
        else:
            new_ceiling = min(entry.ceiling, actual)
            if new_ceiling < entry.ceiling:
                tightened.append(TightenableEntry(entry.rel_path, entry.ceiling, new_ceiling))
            updated.append(ExemptionEntry(entry.rel_path, new_ceiling))

    updated_tuple = tuple(updated)
    return RatchetResult(updated_tuple, tuple(tightened), tuple(removed_under_limit), tuple(removed_deleted), updated_tuple != exemptions)


def parse_args(argv: list[str]) -> argparse.Namespace:
    parser = argparse.ArgumentParser(prog="check_rust_file_sizes.py")
    parser.add_argument("--root", type=Path, default=Path("."))
    parser.add_argument("--exemptions", type=Path, default=None)
    parser.add_argument("--ratchet", action="store_true")
    return parser.parse_args(argv)


def main(argv: list[str]) -> int:
    args = parse_args(argv[1:])
    root: Path = args.root
    exemptions_path: Path = args.exemptions if args.exemptions is not None else root / DEFAULT_EXEMPTIONS_REL
    try:
        exemptions = load_exemptions(exemptions_path)
        scanned = scan_rust_files(root)
        active_exemptions = exemptions
        if args.ratchet:
            ratchet = compute_ratchet(scanned, exemptions)
            if ratchet.changed:
                write_exemptions(exemptions_path, ratchet.entries)
                sys.stdout.write(
                    f"Ratcheted {exemptions_path}: tightened={len(ratchet.tightened)}, "
                    f"removed_under_limit={len(ratchet.removed_under_limit)}, "
                    f"removed_deleted={len(ratchet.removed_deleted)}, remaining={len(ratchet.entries)}\n"
                )
            else:
                sys.stdout.write(f"No exemptions to ratchet in {exemptions_path} ({len(ratchet.entries)} entries)\n")
            active_exemptions = ratchet.entries
    except (ExemptionError, ScanError) as err:
        sys.stderr.write(f"error: {err}\n")
        return 1

    result = evaluate_file_sizes(scanned, active_exemptions)
    if result.tightenable:
        sys.stdout.write(
            f"note: {len(result.tightenable)} exempted file(s) shrunk below their ceiling; "
            f"run with --ratchet to tighten {exemptions_path}\n"
        )
    if result.violations:
        lines = [f"Rust file-size check failed with {len(result.violations)} violation(s):"]
        lines.extend(f"  - {item.detail}" for item in result.violations)
        sys.stderr.write("\n".join(lines) + "\n")
        return 1
    return 0


if __name__ == "__main__":
    raise SystemExit(main(sys.argv))
