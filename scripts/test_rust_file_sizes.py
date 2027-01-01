# SPDX-License-Identifier: AGPL-3.0-only
from __future__ import annotations

import importlib.util
import json
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parent
SCRIPT_PATH = SCRIPTS_DIR / "check_rust_file_sizes.py"


def load_checker_module():
    spec = importlib.util.spec_from_file_location("check_rust_file_sizes", SCRIPT_PATH)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["check_rust_file_sizes"] = module
    spec.loader.exec_module(module)
    return module


CHECKER = load_checker_module()


def write_lines(path: Path, count: int, trailing_newline: bool = True) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    if count == 0:
        path.write_bytes(b"")
        return
    body = "\n".join(f"fn f_{idx}() {{}}" for idx in range(count))
    if trailing_newline:
        body += "\n"
    path.write_text(body, encoding="utf-8")


def write_raw_exemptions(path: Path, content: str) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


def write_json_exemptions(path: Path, entries: dict[str, int]) -> None:
    write_raw_exemptions(path, json.dumps(entries, indent=2, sort_keys=True) + "\n")


def run_cli(root: Path, exemptions: Path, extra_args: list[str] | None = None) -> subprocess.CompletedProcess[str]:
    cmd = [
        sys.executable,
        "-BsE",
        str(SCRIPT_PATH),
        "--root",
        str(root),
        "--exemptions",
        str(exemptions),
    ]
    if extra_args is not None:
        cmd.extend(extra_args)
    return subprocess.run(cmd, capture_output=True, text=True, encoding="utf-8", check=False)


class RustFileSizeCheckTests(unittest.TestCase):
    def test_line_counting_with_and_without_trailing_newline(self) -> None:
        self.assertEqual(CHECKER.count_lines(b""), 0)
        self.assertEqual(CHECKER.count_lines(b"fn a() {}"), 1)
        self.assertEqual(CHECKER.count_lines(b"fn a() {}\n"), 1)
        self.assertEqual(CHECKER.count_lines(b"a\nb"), 2)
        self.assertEqual(CHECKER.count_lines(b"a\nb\n"), 2)
        self.assertEqual(CHECKER.count_lines(b"a\r\nb\r\n"), 2)

    def test_new_file_at_limit_passes_and_over_limit_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            exemptions = root / "exemptions.json"
            write_json_exemptions(exemptions, {})
            write_lines(root / "crates/demo/src/ok.rs", 500, trailing_newline=False)
            ok_proc = run_cli(root, exemptions)
            self.assertEqual(ok_proc.returncode, 0, msg=ok_proc.stderr)

            write_lines(root / "crates/demo/src/too_big.rs", 501, trailing_newline=False)
            fail_proc = run_cli(root, exemptions)
            self.assertEqual(fail_proc.returncode, 1)
            self.assertIn("crates/demo/src/too_big.rs", fail_proc.stderr)
            self.assertIn("501", fail_proc.stderr)
            self.assertIn("500", fail_proc.stderr)

    def test_exempted_file_at_ceiling_passes_and_above_ceiling_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            exemptions = root / "exemptions.json"
            rel = "crates/demo/src/legacy.rs"
            write_json_exemptions(exemptions, {rel: 700})

            write_lines(root / rel, 700)
            ok_proc = run_cli(root, exemptions)
            self.assertEqual(ok_proc.returncode, 0, msg=ok_proc.stderr)

            write_lines(root / rel, 701)
            fail_proc = run_cli(root, exemptions)
            self.assertEqual(fail_proc.returncode, 1)
            self.assertIn(rel, fail_proc.stderr)
            self.assertIn("701", fail_proc.stderr)
            self.assertIn("700", fail_proc.stderr)

    def test_exempted_file_shrunk_partway_passes_and_at_500_fails(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            exemptions = root / "exemptions.json"
            rel = "crates/demo/src/legacy.rs"
            write_json_exemptions(exemptions, {rel: 700})

            write_lines(root / rel, 600)
            partway = run_cli(root, exemptions)
            self.assertEqual(partway.returncode, 0, msg=partway.stderr)
            self.assertIn("--ratchet", partway.stdout)

            write_lines(root / rel, 500)
            under = run_cli(root, exemptions)
            self.assertEqual(under.returncode, 1)
            self.assertIn(rel, under.stderr)
            self.assertIn("remove stale entry", under.stderr)

    def test_deleted_exempted_file_fails_demanding_removal(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            (root / "crates/demo/src").mkdir(parents=True)
            exemptions = root / "exemptions.json"
            rel = "crates/demo/src/gone.rs"
            write_json_exemptions(exemptions, {rel: 620})

            proc = run_cli(root, exemptions)
            self.assertEqual(proc.returncode, 1)
            self.assertIn(rel, proc.stderr)
            self.assertIn("no longer exists", proc.stderr)
            self.assertIn("remove stale entry", proc.stderr)

    def test_symlink_and_non_regular_files_inside_crates_fail_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            exemptions = root / "exemptions.json"
            write_json_exemptions(exemptions, {})
            outside = root / "outside.rs"
            write_lines(outside, 10)
            src_dir = root / "crates/demo/src"
            src_dir.mkdir(parents=True)
            link_path = src_dir / "linked.rs"
            os.symlink(outside, link_path)

            sym_proc = run_cli(root, exemptions)
            self.assertEqual(sym_proc.returncode, 1)
            self.assertIn("symlink", sym_proc.stderr)

            link_path.unlink()
            outside_dir = root / "outside_dir"
            outside_dir.mkdir()
            write_lines(outside_dir / "hidden.rs", 10)
            dir_link = src_dir / "linked_dir"
            os.symlink(outside_dir, dir_link)
            dir_sym_proc = run_cli(root, exemptions)
            self.assertEqual(dir_sym_proc.returncode, 1)
            self.assertIn("symlink", dir_sym_proc.stderr)

            dir_link.unlink()
            fifo_path = src_dir / "pipe.rs"
            os.mkfifo(fifo_path)
            fifo_proc = run_cli(root, exemptions)
            self.assertEqual(fifo_proc.returncode, 1)
            self.assertIn("non-regular file", fifo_proc.stderr)

    def test_malformed_exemptions_fail_closed(self) -> None:
        invalid_payloads = [
            ("not json", "{"),
            ("top-level array", "[]"),
            ("ceiling equals 500", '{"crates/a/src/lib.rs": 500}'),
            ("ceiling below 500", '{"crates/a/src/lib.rs": 499}'),
            ("boolean ceiling", '{"crates/a/src/lib.rs": true}'),
            ("float ceiling", '{"crates/a/src/lib.rs": 501.5}'),
            ("string ceiling", '{"crates/a/src/lib.rs": "600"}'),
            ("unsorted keys", '{"crates/b/src/lib.rs": 600, "crates/a/src/lib.rs": 600}'),
            ("duplicate keys", '{"crates/a/src/lib.rs": 600, "crates/a/src/lib.rs": 700}'),
            ("parent traversal", '{"../foo.rs": 600}'),
            ("nested traversal", '{"crates/a/../foo.rs": 600}'),
            ("dot segment", '{"crates/./foo.rs": 600}'),
            ("absolute path", '{"/crates/a/src/lib.rs": 600}'),
            ("outside crates", '{"src/lib.rs": 600}'),
            ("non-rs suffix", '{"crates/a/src/lib.txt": 600}'),
            ("bare .rs filename", '{"crates/a/.rs": 600}'),
            ("backslash path", '{"crates\\\\a\\\\lib.rs": 600}'),
        ]
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_lines(root / "crates/a/src/lib.rs", 10)
            exemptions = root / "exemptions.json"
            for label, payload in invalid_payloads:
                with self.subTest(case=label):
                    write_raw_exemptions(exemptions, payload)
                    proc = run_cli(root, exemptions)
                    self.assertEqual(proc.returncode, 1, msg=f"{label} unexpectedly passed")
                    self.assertIn("error:", proc.stderr)

    def test_symlinked_exemptions_file_fails_closed(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            write_lines(root / "crates/a/src/lib.rs", 10)
            real_exemptions = root / "real.json"
            write_json_exemptions(real_exemptions, {})
            link_exemptions = root / "link.json"
            os.symlink(real_exemptions, link_exemptions)

            proc = run_cli(root, link_exemptions)
            self.assertEqual(proc.returncode, 1)
            self.assertIn("symlink", proc.stderr)

            fifo_exemptions = root / "fifo.json"
            os.mkfifo(fifo_exemptions)
            fifo_proc = run_cli(root, fifo_exemptions)
            self.assertEqual(fifo_proc.returncode, 1)
            self.assertIn("non-regular file", fifo_proc.stderr)

    def test_ratchet_tightens_and_removes_stale_entries_cleanly(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            exemptions = root / "exemptions.json"
            shrunk = "crates/demo/src/shrunk.rs"
            now_ok = "crates/demo/src/now_ok.rs"
            deleted = "crates/demo/src/deleted.rs"
            unchanged = "crates/demo/src/unchanged.rs"

            write_lines(root / shrunk, 600)
            write_lines(root / now_ok, 500)
            write_lines(root / unchanged, 550)
            write_json_exemptions(
                exemptions,
                {
                    deleted: 610,
                    now_ok: 620,
                    shrunk: 700,
                    unchanged: 550,
                },
            )

            proc = run_cli(root, exemptions, ["--ratchet"])
            self.assertEqual(proc.returncode, 0, msg=proc.stderr)
            updated = json.loads(exemptions.read_text(encoding="utf-8"))
            self.assertEqual(updated, {shrunk: 600, unchanged: 550})

            recheck = run_cli(root, exemptions)
            self.assertEqual(recheck.returncode, 0, msg=recheck.stderr)

    def test_ratchet_never_raises_ceiling_or_adds_new_file(self) -> None:
        with tempfile.TemporaryDirectory() as tmp:
            root = Path(tmp)
            exemptions = root / "exemptions.json"
            grown = "crates/demo/src/grown.rs"
            shrunk = "crates/demo/src/shrunk.rs"
            new_big = "crates/demo/src/new_big.rs"

            write_lines(root / grown, 650)
            write_lines(root / shrunk, 580)
            write_lines(root / new_big, 501)
            write_json_exemptions(exemptions, {grown: 600, shrunk: 700})

            proc = run_cli(root, exemptions, ["--ratchet"])
            self.assertEqual(proc.returncode, 1)
            self.assertIn(grown, proc.stderr)
            self.assertIn(new_big, proc.stderr)

            updated = json.loads(exemptions.read_text(encoding="utf-8"))
            self.assertEqual(updated, {grown: 600, shrunk: 580})
            self.assertNotIn(new_big, updated)


if __name__ == "__main__":
    unittest.main()
