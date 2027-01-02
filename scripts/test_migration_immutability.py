# SPDX-License-Identifier: AGPL-3.0-only
from __future__ import annotations

import importlib.util
import os
from pathlib import Path
import shutil
import subprocess
import sys
import tempfile
import unittest

SCRIPTS_DIR = Path(__file__).resolve().parent
REPO_ROOT = SCRIPTS_DIR.parent


def load_script_module(name: str):
    path = SCRIPTS_DIR / f"{name}.py"
    spec = importlib.util.spec_from_file_location(name, path)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[name] = module
    spec.loader.exec_module(module)
    return module


PARSER_MOD = load_script_module("migration_parser")
CHECKER_MOD = load_script_module("check_migration_immutability")

MigrationEntry = PARSER_MOD.MigrationEntry
ParseError = PARSER_MOD.ParseError
parse_migrations_source = PARSER_MOD.parse_migrations_source
parse_forward_migration_source = PARSER_MOD.parse_forward_migration_source

MIGRATIONS_REL_PATH = CHECKER_MOD.MIGRATIONS_REL_PATH
FORWARD_DIR_REL = CHECKER_MOD.forward_dir_rel_for(MIGRATIONS_REL_PATH)
GitCommandError = CHECKER_MOD.GitCommandError
UnsafeFileError = CHECKER_MOD.UnsafeFileError
ViolationKind = CHECKER_MOD.ViolationKind
validate_structure = CHECKER_MOD.validate_structure
verify_immutability = CHECKER_MOD.verify_immutability
git_show_file = CHECKER_MOD.git_show_file
read_regular_text_file = CHECKER_MOD.read_regular_text_file
read_working_tree_forward_migrations = CHECKER_MOD.read_working_tree_forward_migrations


def render_forward_migration_rs(const_name: str, entry: MigrationEntry) -> str:
    fk = "true" if entry.disables_foreign_keys else "false"
    escaped = entry.sql.replace("\\", "\\\\").replace('"', '\\"')
    return (
        "// SPDX-License-Identifier: AGPL-3.0-only\n\n"
        "use beamshift_core::store::{Migration, SchemaVersion};\n\n"
        f"pub const {const_name}: Migration = Migration {{\n"
        f"    version: SchemaVersion::new({entry.version}),\n"
        f'    name: "{entry.name}",\n'
        f'    sql: "{escaped}",\n'
        f"    disables_foreign_keys: {fk},\n"
        "};\n"
    )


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
        ["git", *args], cwd=repo, capture_output=True, text=True, encoding="utf-8", check=False
    )
    if result.returncode != 0:
        raise AssertionError(
            f"git {' '.join(args)} failed (rc={result.returncode}):\nstdout:\n{result.stdout}\nstderr:\n{result.stderr}"
        )
    return result


def run_git_raw(repo: Path, args: list[str]) -> subprocess.CompletedProcess[str]:
    return subprocess.run(
        ["git", *args], cwd=repo, capture_output=True, text=True, encoding="utf-8", check=False
    )


def init_temp_repo(base_dir: Path, initial_entries: list[MigrationEntry], hooks_dir_override: Path | None = None) -> Path:
    repo = base_dir / "repo"
    repo.mkdir(parents=True)
    run_git_checked(repo, ["init", "-b", "main"])
    run_git_checked(repo, ["config", "user.name", "Test User"])
    run_git_checked(repo, ["config", "user.email", "test@example.com"])
    run_git_checked(repo, ["config", "commit.gpgsign", "false"])

    hooks_dir = repo / ".githooks"
    hooks_dir.mkdir()
    hook_dst = hooks_dir / "pre-commit"
    shutil.copy2(REPO_ROOT / ".githooks" / "pre-commit", hook_dst)
    hook_dst.chmod(0o755)
    run_git_checked(
        repo,
        ["config", "core.hooksPath", str(hooks_dir_override) if hooks_dir_override is not None else ".githooks"],
    )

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
    def test_parses_real_migrations_and_forward_migrations_files(self) -> None:
        real_path = REPO_ROOT / MIGRATIONS_REL_PATH
        base_entries = parse_migrations_source(real_path.read_text(encoding="utf-8"))
        forward_entries = read_working_tree_forward_migrations(REPO_ROOT / FORWARD_DIR_REL)
        entries = (*base_entries, *forward_entries)
        self.assertGreaterEqual(len(entries), 67)
        self.assertEqual(validate_structure(entries), [])
        self.assertEqual(entries[0].version, 1)
        self.assertEqual(entries[0].name, "init_schema_migrations")
        self.assertEqual(entries[64].version, 65)
        self.assertEqual(entries[64].name, "add_board_task_creator")
        self.assertEqual(entries[65].version, 66)
        self.assertEqual(entries[65].name, "create_llm_foundations_tables")
        self.assertEqual(entries[66].version, 67)
        self.assertEqual(entries[66].name, "harden_llm_foundations_tables")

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

    def test_fails_closed_on_malformed_or_decoy_migrations_structures(self) -> None:
        valid_entry = (
            'Migration { version: SchemaVersion::new(1), name: "a", '
            'sql: "SELECT 1;", disables_foreign_keys: false }'
        )
        rejected_sources = [
            "pub const OTHER: &[u8] = &[];",
            'pub const MIGRATIONS: &[Migration] = &[Migration { version: SchemaVersion::new(1), name: "a" }];',
            'pub const MIGRATIONS: &[Migration] = &[Migration { version: SchemaVersion::new(1), name: "a", sql: "SELECT 1;", disables_foreign_keys: false, extra: 1 }];',
            f"#[cfg(any())]\npub const MIGRATIONS: &[Migration] = &[{valid_entry}];\npub static MIGRATIONS: &[Migration] = &[];",
            f"pub const MIGRATIONS: &[Migration] = &[{valid_entry}];\npub static MIGRATIONS: &[Migration] = &[];",
            f"mod _unused {{\n    pub const MIGRATIONS: &[Migration] = &[{valid_entry}];\n}}",
            f"const MIGRATIONS: &[Migration] = &[{valid_entry}];",
            f"#![allow(dead_code)]\npub const MIGRATIONS: &[Migration] = &[{valid_entry}];",
        ]
        for bad_source in rejected_sources:
            with self.subTest(bad_source=bad_source[:60]):
                with self.assertRaises(ParseError):
                    parse_migrations_source(bad_source)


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
        self.migrations_file.write_text(render_migrations_rs(entries, raw_sql=raw_sql), encoding="utf-8")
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

    def test_mutated_sql_name_fk_deleted_reordered_or_skipped_fails(self) -> None:
        mutated_sql = list(self.seed)
        mutated_sql[1] = MigrationEntry(2, "add_t2", "CREATE TABLE t2 (id INTEGER PRIMARY KEY, col TEXT) STRICT;", True)
        self._stage_migrations(mutated_sql)
        res_sql = run_git_raw(self.repo, ["commit", "-m", "Mutate v2 SQL"])
        self.assertNotEqual(res_sql.returncode, 0)
        self.assertIn("v2 (add_t2): SQL was modified", res_sql.stderr)

        mutated_name = list(self.seed)
        mutated_name[0] = MigrationEntry(1, "init_renamed", mutated_name[0].sql, False)
        self._stage_migrations(mutated_name)
        res_name = run_git_raw(self.repo, ["commit", "-m", "Rename v1"])
        self.assertNotEqual(res_name.returncode, 0)
        self.assertIn("v1: name changed from 'init' to 'init_renamed'", res_name.stderr)

        toggled_fk = list(self.seed)
        toggled_fk[1] = MigrationEntry(2, "add_t2", toggled_fk[1].sql, False)
        self._stage_migrations(toggled_fk)
        res_fk = run_git_raw(self.repo, ["commit", "-m", "Toggle fk on v2"])
        self.assertNotEqual(res_fk.returncode, 0)
        self.assertIn("v2 (add_t2): disables_foreign_keys changed from true to false", res_fk.stderr)

        self._stage_migrations(self.seed[:-1])
        res_del = run_git_raw(self.repo, ["commit", "-m", "Delete v3"])
        self.assertNotEqual(res_del.returncode, 0)
        self.assertIn("v3 (add_t3): settled migration was deleted", res_del.stderr)

        self._stage_migrations([self.seed[0], self.seed[2], self.seed[1]])
        res_reorder = run_git_raw(self.repo, ["commit", "-m", "Reorder v2 and v3"])
        self.assertNotEqual(res_reorder.returncode, 0)
        self.assertIn("v2 (add_t2): settled migration moved", res_reorder.stderr)

        self._stage_migrations([*self.seed, MigrationEntry(5, "skip_v4", "SELECT 1;", False)])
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

    def test_merge_head_rejects_rewriting_or_renumbering_settled_main_migration(self) -> None:
        run_git_checked(self.repo, ["checkout", "-b", "feat/conflict"])
        v4_feat = MigrationEntry(4, "add_feat", "CREATE TABLE feat (id INTEGER PRIMARY KEY) STRICT;", False)
        self._stage_migrations([*self.seed, v4_feat])
        run_git_checked(self.repo, ["commit", "-m", "Add feature v4"])

        run_git_checked(self.repo, ["checkout", "main"])
        v4_main = MigrationEntry(4, "add_main", "CREATE TABLE main_t (id INTEGER PRIMARY KEY) STRICT;", False)
        self._stage_migrations([*self.seed, v4_main])
        run_git_checked(self.repo, ["commit", "-m", "Land main v4"])

        run_git_checked(self.repo, ["checkout", "feat/conflict"])
        merge_res = run_git_raw(self.repo, ["merge", "main"])
        self.assertNotEqual(merge_res.returncode, 0)

        v5_main_renumbered = MigrationEntry(5, v4_main.name, v4_main.sql, v4_main.disables_foreign_keys)
        self._stage_migrations([*self.seed, v4_feat, v5_main_renumbered])
        bad_renumber = run_git_raw(self.repo, ["commit", "-m", "Wrongly renumber main v4 to v5"])
        self.assertNotEqual(bad_renumber.returncode, 0)
        self.assertIn("v4", bad_renumber.stderr)

        rewritten_main = MigrationEntry(4, v4_main.name, "SELECT 999;", v4_main.disables_foreign_keys)
        v5_feat = MigrationEntry(5, v4_feat.name, v4_feat.sql, v4_feat.disables_foreign_keys)
        self._stage_migrations([*self.seed, rewritten_main, v5_feat])
        bad_rewrite = run_git_raw(self.repo, ["commit", "-m", "Wrongly rewrite main v4"])
        self.assertNotEqual(bad_rewrite.returncode, 0)
        self.assertIn("v4 (add_main): SQL was modified", bad_rewrite.stderr)

        self._stage_migrations([*self.seed, v4_main, v5_feat])
        good_merge = run_git_raw(self.repo, ["commit", "-m", "Keep main v4 and renumber feature to v5"])
        self.assertEqual(good_merge.returncode, 0, msg=good_merge.stderr)

    def test_orphan_branch_unborn_head_still_enforces_main_baseline(self) -> None:
        run_git_checked(self.repo, ["checkout", "--orphan", "orphan/rewrite"])
        mutated = list(self.seed)
        mutated[1] = MigrationEntry(2, "add_t2", "SELECT 777;", True)
        self._stage_migrations(mutated)
        res = run_git_raw(self.repo, ["commit", "-m", "Orphan rewrite of v2"])
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("v2 (add_t2): SQL was modified", res.stderr)
        self.assertIn("refs/heads/main", res.stderr)

    def test_staged_symlink_mode_120000_is_rejected(self) -> None:
        decoy = self.repo / "decoy_migrations.rs"
        decoy.write_text(render_migrations_rs(self.seed), encoding="utf-8")
        self.migrations_file.unlink()
        self.migrations_file.symlink_to(Path("../../../decoy_migrations.rs"))
        run_git_checked(self.repo, ["add", MIGRATIONS_REL_PATH])
        res = run_git_raw(self.repo, ["commit", "-m", "Replace migrations.rs with symlink"])
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("120000", res.stderr)

    def test_detached_head_revises_unmerged_migration_but_protects_settled(self) -> None:
        run_git_checked(self.repo, ["checkout", "-b", "feat/detached"])
        v4_draft = MigrationEntry(4, "add_t4", "CREATE TABLE t4 (id INTEGER PRIMARY KEY) STRICT;", False)
        self._stage_migrations([*self.seed, v4_draft])
        run_git_checked(self.repo, ["commit", "-m", "Draft v4"])
        run_git_checked(self.repo, ["checkout", "--detach", "HEAD"])

        v4_revised = MigrationEntry(4, "add_t4_v2", "CREATE TABLE t4 (id INTEGER PRIMARY KEY, x TEXT) STRICT;", False)
        self._stage_migrations([*self.seed, v4_revised])
        res_ok = run_git_raw(self.repo, ["commit", "-m", "Revise unmerged v4 on detached HEAD"])
        self.assertEqual(res_ok.returncode, 0, msg=res_ok.stderr)

        mutated_v2 = list(self.seed)
        mutated_v2[1] = MigrationEntry(2, "add_t2", "SELECT 123;", True)
        self._stage_migrations([*mutated_v2, v4_revised])
        res_fail = run_git_raw(self.repo, ["commit", "-m", "Mutate settled v2 on detached HEAD"])
        self.assertNotEqual(res_fail.returncode, 0)
        self.assertIn("v2 (add_t2): SQL was modified", res_fail.stderr)

    def test_working_tree_check_catches_no_verify_bypass_on_feature_and_main(self) -> None:
        v4 = MigrationEntry(4, "add_t4", "CREATE TABLE t4 (id INTEGER PRIMARY KEY) STRICT;", False)
        self._stage_migrations([*self.seed, v4])
        run_git_checked(self.repo, ["commit", "-m", "Land v4 on main"])
        v4_commit = run_git_checked(self.repo, ["rev-parse", "HEAD"]).stdout.strip()
        run_git_checked(self.repo, ["update-ref", "refs/remotes/origin/main", v4_commit])

        mutated_v4 = MigrationEntry(4, "add_t4", "SELECT 999;", False)
        self._stage_migrations([*self.seed, mutated_v4])
        run_git_checked(self.repo, ["commit", "--no-verify", "-m", "Bypass hook on main"])
        res_main = subprocess.run(
            [sys.executable, "-BsE", str(SCRIPTS_DIR / "check_migration_immutability.py"), "--working-tree"],
            cwd=self.repo,
            capture_output=True,
            text=True,
            encoding="utf-8",
            check=False,
        )
        self.assertNotEqual(res_main.returncode, 0)
        self.assertIn("v4 (add_t4): SQL was modified", res_main.stderr)

    def test_forward_migration_files_are_locked_on_main_and_editable_when_unmerged(self) -> None:
        fwd_dir = self.repo / FORWARD_DIR_REL
        fwd_dir.mkdir(parents=True, exist_ok=True)
        v4 = MigrationEntry(4, "add_t4", "CREATE TABLE t4 (id INTEGER PRIMARY KEY) STRICT;", False)
        v4_rel = f"{FORWARD_DIR_REL}/v004_add_t4.rs"
        (self.repo / v4_rel).write_text(render_forward_migration_rs("V004_ADD_T4", v4), encoding="utf-8")
        run_git_checked(self.repo, ["add", v4_rel])
        self.assertEqual(run_git_raw(self.repo, ["commit", "-m", "Add forward v4"]).returncode, 0)

        mutated_v4 = MigrationEntry(4, "add_t4", "CREATE TABLE t4 (id INTEGER PRIMARY KEY, x TEXT) STRICT;", False)
        (self.repo / v4_rel).write_text(render_forward_migration_rs("V004_ADD_T4", mutated_v4), encoding="utf-8")
        run_git_checked(self.repo, ["add", v4_rel])
        res_mut = run_git_raw(self.repo, ["commit", "-m", "Mutate settled forward v4"])
        self.assertNotEqual(res_mut.returncode, 0)
        self.assertIn("v4 (add_t4): SQL was modified", res_mut.stderr)

        run_git_checked(self.repo, ["reset", "--hard", "HEAD"])
        run_git_checked(self.repo, ["rm", v4_rel])
        res_del = run_git_raw(self.repo, ["commit", "-m", "Delete settled forward v4"])
        self.assertNotEqual(res_del.returncode, 0)
        self.assertIn("v4 (add_t4): settled migration was deleted", res_del.stderr)
        run_git_checked(self.repo, ["reset", "--hard", "HEAD"])

        run_git_checked(self.repo, ["checkout", "-b", "feat/fwd-v5"])
        v5_rel = f"{FORWARD_DIR_REL}/v005_add_t5.rs"
        v5_a = MigrationEntry(5, "add_t5", "CREATE TABLE t5 (id INTEGER PRIMARY KEY) STRICT;", False)
        (self.repo / v5_rel).write_text(render_forward_migration_rs("V005_ADD_T5", v5_a), encoding="utf-8")
        run_git_checked(self.repo, ["add", v5_rel])
        self.assertEqual(run_git_raw(self.repo, ["commit", "-m", "Draft forward v5"]).returncode, 0)

        v5_b = MigrationEntry(5, "add_t5", "CREATE TABLE t5 (id INTEGER PRIMARY KEY, y TEXT) STRICT;", False)
        (self.repo / v5_rel).write_text(render_forward_migration_rs("V005_ADD_T5", v5_b), encoding="utf-8")
        run_git_checked(self.repo, ["add", v5_rel])
        self.assertEqual(run_git_raw(self.repo, ["commit", "-m", "Revise unmerged forward v5"]).returncode, 0)

        (self.repo / v4_rel).write_text(render_forward_migration_rs("V004_ADD_T4", mutated_v4), encoding="utf-8")
        run_git_checked(self.repo, ["add", v4_rel])
        res_branch_mut = run_git_raw(self.repo, ["commit", "-m", "Mutate settled forward v4 from feature"])
        self.assertNotEqual(res_branch_mut.returncode, 0)
        self.assertIn("v4 (add_t4): SQL was modified", res_branch_mut.stderr)

    def test_nix_store_hook_executes_when_provided(self) -> None:
        nix_hooks_env = os.environ.get("BEAMSHIFT_NIX_GITHOOKS_DIR")
        if not nix_hooks_env:
            self.skipTest("BEAMSHIFT_NIX_GITHOOKS_DIR not set")
        nix_repo = init_temp_repo(self.base_dir / "nix-hook", self.seed, hooks_dir_override=Path(nix_hooks_env))
        mutated = list(self.seed)
        mutated[0] = MigrationEntry(1, "init", "SELECT 0;", False)
        (nix_repo / MIGRATIONS_REL_PATH).write_text(render_migrations_rs(mutated), encoding="utf-8")
        run_git_checked(nix_repo, ["add", MIGRATIONS_REL_PATH])
        res = run_git_raw(nix_repo, ["commit", "-m", "Mutate v1 under Nix store hook"])
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("v1 (init): SQL was modified", res.stderr)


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

    def test_read_regular_text_file_rejects_symlinks_and_directories(self) -> None:
        with tempfile.TemporaryDirectory(prefix="beamshift-mig-fs-") as td:
            root = Path(td)
            real = root / "real.rs"
            real.write_text("content", encoding="utf-8")
            link = root / "link.rs"
            link.symlink_to(real)
            with self.assertRaises(UnsafeFileError):
                read_regular_text_file(link)
            with self.assertRaises(UnsafeFileError):
                read_regular_text_file(root)

    def test_git_show_file_fails_closed_on_invalid_revision(self) -> None:
        with tempfile.TemporaryDirectory(prefix="beamshift-mig-git-") as td:
            repo = Path(td)
            run_git_checked(repo, ["init", "-b", "main"])
            with self.assertRaises(GitCommandError):
                git_show_file("nonexistent-rev-deadbeef", MIGRATIONS_REL_PATH, cwd=repo)


if __name__ == "__main__":
    unittest.main()
