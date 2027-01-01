# SPDX-License-Identifier: AGPL-3.0-only
from __future__ import annotations

from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent
if str(SCRIPTS_DIR) not in sys.path:
    sys.path.insert(0, str(SCRIPTS_DIR))

from check_migration_immutability import (
    MIGRATIONS_REL_PATH,
    ViolationKind,
    validate_structure,
    verify_immutability,
)
from migration_parser import MigrationEntry, ParseError, parse_migrations_source


def render_migrations_rs(entries: list[MigrationEntry], raw_sql: bool = False) -> str:
    blocks: list[str] = []
    for entry in entries:
        fk = "true" if entry.disables_foreign_keys else "false"
        if raw_sql:
            sql_lit = f'r#"{entry.sql}"#'
        else:
            escaped = entry.sql.replace("\\", "\\\\").replace('"', '\\"')
            sql_lit = f'"{escaped}"'
        blocks.append(
            "    Migration {\n"
            f"        version: SchemaVersion::new({entry.version}),\n"
            f'        name: "{entry.name}",\n'
            f"        sql: {sql_lit},\n"
            f"        disables_foreign_keys: {fk},\n"
            "    },"
        )
    body = "\n".join(blocks)
    return (
        "// SPDX-License-Identifier: AGPL-3.0-only\n\n"
        "use beamshift_core::store::{Migration, SchemaVersion};\n\n"
        f"pub const MIGRATIONS: &[Migration] = &[\n{body}\n];\n"
    )


def run_git_checked(repo: Path, args: list[str]) -> subprocess.CompletedProcess[str]:
    result = subprocess.run(
        ["git", *args],
        cwd=repo,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )
    if result.returncode != 0:
        raise AssertionError(
            f"git {' '.join(args)} failed (rc={result.returncode}):\nstdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        )
    return result


def run_git_raw(repo: Path, args: list[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args],
        cwd=repo,
        capture_output=True,
        text=True,
        encoding="utf-8",
        check=False,
    )


def init_temp_repo(base_dir: Path, initial_entries: list[MigrationEntry]) -> Path:
    repo = base_dir / "repo"
    repo.mkdir()
    run_git_checked(repo, ["init", "-b", "main"])
    run_git_checked(repo, ["config", "user.name", "Test User"])
    run_git_checked(repo, ["config", "user.email", "test@example.com"])
    run_git_checked(repo, ["config", "commit.gpgsign", "false"])
    run_git_checked(repo, ["config", "core.hooksPath", ".githooks"])

    hooks_dir = repo / ".githooks"
    hooks_dir.mkdir()
    hook_dst = hooks_dir / "pre-commit"
    shutil.copy2(REPO_ROOT / ".githooks" / "pre-commit", hook_dst)
    hook_dst.chmod(0o755)

    scripts_dst = repo / "scripts"
    scripts_dst.mkdir()
    for name in ("migration_parser.py", "check_migration_immutability.py"):
        dst = scripts_dst / name
        shutil.copy2(SCRIPTS_DIR / name, dst)
        dst.chmod(0o755)

    migrations_path = repo / MIGRATIONS_REL_PATH
    migrations_path.parent.mkdir(parents=True)
    migrations_path.write_text(render_migrations_rs(initial_entries), encoding="utf-8")
    (repo / "README.txt").write_text("seed\n", encoding="utf-8")

    run_git_checked(repo, ["add", "."])
    run_git_checked(repo, ["commit", "-m", "Initial seed"])
    return repo


class MigrationParserTests(unittest.TestCase):
    def test_parses_real_migrations_file(self) -> None:
        real_path = REPO_ROOT / MIGRATIONS_REL_PATH
        entries = parse_migrations_source(real_path.read_text(encoding="utf-8"))
        self.assertGreaterEqual(len(entries), 65)
        self.assertEqual(validate_structure(entries), [])
        self.assertEqual(entries[0].version, 1)
        self.assertEqual(entries[0].name, "init_schema_migrations")
        self.assertEqual(entries[64].version, 65)
        self.assertEqual(entries[64].name, "add_board_task_creator")

    def test_parses_raw_strings_escapes_concat_comments_and_reordered_fields(self) -> None:
        source = r'''
// SPDX-License-Identifier: AGPL-3.0-only
use beamshift_core::store::{Migration, SchemaVersion};
/* outer /* nested */ comment */
pub const MIGRATIONS: &[Migration] = &[
    beamshift_core::store::Migration {
        disables_foreign_keys: true,
        sql: concat!(r##"CREATE TABLE "x" (a TEXT);"##, "\n\x41\u{0042}"),
        name: "first",
        version: beamshift_core::store::SchemaVersion::new(1_u32),
    },
    Migration {
        version: SchemaVersion::new(2),
        name: "second",
        sql: "SELECT \
              1;",
        disables_foreign_keys: false,
    },
];
'''
        entries = parse_migrations_source(source)
        self.assertEqual(len(entries), 2)
        self.assertEqual(entries[0].version, 1)
        self.assertTrue(entries[0].disables_foreign_keys)
        self.assertEqual(entries[0].sql, 'CREATE TABLE "x" (a TEXT);\nAB')
        self.assertEqual(entries[1].sql, "SELECT 1;")

    def test_fails_closed_on_malformed_migrations_const(self) -> None:
        with self.assertRaises(ParseError):
            parse_migrations_source("pub const OTHER: &[u8] = &[];")
        with self.assertRaises(ParseError):
            parse_migrations_source(
                'pub const MIGRATIONS: &[Migration] = &[Migration { version: SchemaVersion::new(1), name: "a" }];'
            )
        with self.assertRaises(ParseError):
            parse_migrations_source(
                'pub const MIGRATIONS: &[Migration] = &[Migration { version: SchemaVersion::new(1), name: "a", sql: "SELECT 1;", disables_foreign_keys: false, extra: 1 }];'
            )


class PreCommitHookIntegrationTests(unittest.TestCase):
    def setUp(self) -> None:
        self._tmp = tempfile.TemporaryDirectory(prefix="beamshift-mig-hook-")
        self.base_dir = Path(self._tmp.name)
        self.seed = [
            MigrationEntry(1, "init", "CREATE TABLE t1 (id INTEGER PRIMARY KEY) STRICT;", False),
            MigrationEntry(2, "add_t2", "CREATE TABLE t2 (id INTEGER PRIMARY KEY) STRICT;", True),
            MigrationEntry(3, "add_t3", "CREATE TABLE t3 (id INTEGER PRIMARY KEY) STRICT;", False),
        ]
        self.repo = init_temp_repo(self.base_dir, self.seed)
        self.migrations_file = self.repo / MIGRATIONS_REL_PATH

    def tearDown(self) -> None:
        self._tmp.cleanup()

    def _stage_migrations(self, entries: list[MigrationEntry], raw_sql: bool = False) -> None:
        self.migrations_file.write_text(
            render_migrations_rs(entries, raw_sql=raw_sql),
            encoding="utf-8",
        )
        run_git_checked(self.repo, ["add", MIGRATIONS_REL_PATH])

    def test_unrelated_file_commit_succeeds(self) -> None:
        (self.repo / "README.txt").write_text("updated\n", encoding="utf-8")
        run_git_checked(self.repo, ["add", "README.txt"])
        res = run_git_raw(self.repo, ["commit", "-m", "Update readme"])
        self.assertEqual(res.returncode, 0, msg=res.stderr)

    def test_appending_next_migration_succeeds_and_locks_it_on_main(self) -> None:
        v4 = MigrationEntry(4, "add_t4", "CREATE TABLE t4 (id INTEGER PRIMARY KEY) STRICT;", False)
        self._stage_migrations([*self.seed, v4], raw_sql=True)
        res = run_git_raw(self.repo, ["commit", "-m", "Add migration v4"])
        self.assertEqual(res.returncode, 0, msg=res.stderr)

        mutated_v4 = MigrationEntry(4, "add_t4", "CREATE TABLE t4 (id INTEGER PRIMARY KEY, x TEXT) STRICT;", False)
        self._stage_migrations([*self.seed, mutated_v4])
        res2 = run_git_raw(self.repo, ["commit", "-m", "Mutate settled v4 on main"])
        self.assertNotEqual(res2.returncode, 0)
        self.assertIn("v4 (add_t4)", res2.stderr)
        self.assertIn("SchemaVersion::new(5)", res2.stderr)

    def test_mutated_sql_fails_naming_version(self) -> None:
        mutated = list(self.seed)
        mutated[1] = MigrationEntry(2, "add_t2", "CREATE TABLE t2 (id INTEGER PRIMARY KEY, col TEXT) STRICT;", True)
        self._stage_migrations(mutated)
        res = run_git_raw(self.repo, ["commit", "-m", "Mutate v2 SQL"])
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("v2 (add_t2): SQL was modified", res.stderr)
        self.assertIn("SchemaVersion::new(4)", res.stderr)

    def test_mutated_name_fails_naming_version(self) -> None:
        mutated = list(self.seed)
        mutated[0] = MigrationEntry(1, "init_renamed", mutated[0].sql, False)
        self._stage_migrations(mutated)
        res = run_git_raw(self.repo, ["commit", "-m", "Rename v1"])
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("v1: name changed from 'init' to 'init_renamed'", res.stderr)

    def test_toggled_foreign_keys_fails_naming_version(self) -> None:
        mutated = list(self.seed)
        mutated[1] = MigrationEntry(2, "add_t2", mutated[1].sql, False)
        self._stage_migrations(mutated)
        res = run_git_raw(self.repo, ["commit", "-m", "Toggle fk on v2"])
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("v2 (add_t2): disables_foreign_keys changed from true to false", res.stderr)

    def test_deleted_or_reordered_or_skipped_version_fails(self) -> None:
        self._stage_migrations(self.seed[:-1])
        res_del = run_git_raw(self.repo, ["commit", "-m", "Delete v3"])
        self.assertNotEqual(res_del.returncode, 0)
        self.assertIn("v3 (add_t3): settled migration was deleted", res_del.stderr)

        self._stage_migrations([self.seed[0], self.seed[2], self.seed[1]])
        res_reorder = run_git_raw(self.repo, ["commit", "-m", "Reorder v2 and v3"])
        self.assertNotEqual(res_reorder.returncode, 0)
        self.assertIn("v2 (add_t2): settled migration moved", res_reorder.stderr)

        skipped = [*self.seed, MigrationEntry(5, "skip_v4", "SELECT 1;", False)]
        self._stage_migrations(skipped)
        res_skip = run_git_raw(self.repo, ["commit", "-m", "Skip v4"])
        self.assertNotEqual(res_skip.returncode, 0)
        self.assertIn("expected v4", res_skip.stderr)

    def test_deleting_migrations_file_fails(self) -> None:
        run_git_checked(self.repo, ["rm", MIGRATIONS_REL_PATH])
        res = run_git_raw(self.repo, ["commit", "-m", "Delete migrations.rs"])
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("deleted from the staged index", res.stderr)

    def test_feature_branch_allows_iterating_new_migration_but_protects_base(self) -> None:
        run_git_checked(self.repo, ["checkout", "-b", "feat/new-migration"])
        v4_draft = MigrationEntry(4, "add_t4", "CREATE TABLE t4 (id INTEGER PRIMARY KEY) STRICT;", False)
        self._stage_migrations([*self.seed, v4_draft])
        res1 = run_git_raw(self.repo, ["commit", "-m", "Draft v4"])
        self.assertEqual(res1.returncode, 0, msg=res1.stderr)

        v4_revised = MigrationEntry(4, "add_t4_v2", "CREATE TABLE t4 (id INTEGER PRIMARY KEY, note TEXT) STRICT;", True)
        self._stage_migrations([*self.seed, v4_revised])
        res2 = run_git_raw(self.repo, ["commit", "-m", "Iterate on unmerged v4"])
        self.assertEqual(res2.returncode, 0, msg=res2.stderr)

        mutated_v2 = list(self.seed)
        mutated_v2[1] = MigrationEntry(2, "add_t2", "SELECT 99;", True)
        self._stage_migrations([*mutated_v2, v4_revised])
        res3 = run_git_raw(self.repo, ["commit", "-m", "Mutate base v2 from feature branch"])
        self.assertNotEqual(res3.returncode, 0)
        self.assertIn("v2 (add_t2): SQL was modified", res3.stderr)

    def test_feature_branch_uses_higher_origin_main_baseline_when_local_main_lags(self) -> None:
        v4 = MigrationEntry(4, "add_t4", "CREATE TABLE t4 (id INTEGER PRIMARY KEY) STRICT;", False)
        run_git_checked(self.repo, ["checkout", "-b", "feat/after-origin"])
        self._stage_migrations([*self.seed, v4])
        run_git_checked(self.repo, ["commit", "-m", "Land v4"])
        v4_commit = run_git_checked(self.repo, ["rev-parse", "HEAD"]).stdout.strip()
        run_git_checked(self.repo, ["update-ref", "refs/remotes/origin/main", v4_commit])

        mutated_v4 = MigrationEntry(4, "add_t4", "SELECT 42;", False)
        self._stage_migrations([*self.seed, mutated_v4])
        res = run_git_raw(self.repo, ["commit", "-m", "Mutate v4 present on origin/main"])
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("v4 (add_t4): SQL was modified", res.stderr)


class DirectValidatorUnitTests(unittest.TestCase):
    def test_duplicate_name_and_empty_sql_detected(self) -> None:
        entries = (
            MigrationEntry(1, "dup", "SELECT 1;", False),
            MigrationEntry(2, "dup", "   ", False),
        )
        violations = verify_immutability(None, entries)
        kinds = {v.kind for v in violations}
        self.assertIn(ViolationKind.DUPLICATE_NAME, kinds)
        self.assertIn(ViolationKind.EMPTY_SQL, kinds)


if __name__ == "__main__":
    unittest.main()
