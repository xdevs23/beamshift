// SPDX-License-Identifier: AGPL-3.0-only

mod settled_digests;
mod verifier;

use std::io;
use std::path::{Path, PathBuf};
use std::process::Command;

use beamshift_core::store::{Migration, SchemaVersion};

use crate::forward_migrations::all_migrations;
use settled_digests::SETTLED_MIGRATION_DIGESTS;
use verifier::{
    MigrationViolation, canonical_migration_digest, verify_migration_immutability,
    verify_migrations_structure, verify_pinned_digests,
};

fn sample_migration(version: u32, name: &'static str, sql: &'static str, fk: bool) -> Migration {
    Migration {
        version: SchemaVersion::new(version),
        name,
        sql,
        disables_foreign_keys: fk,
    }
}

fn sample_baseline() -> Vec<Migration> {
    vec![
        sample_migration(
            1,
            "init",
            "CREATE TABLE a (id INTEGER PRIMARY KEY) STRICT;",
            false,
        ),
        sample_migration(
            2,
            "add_b",
            "CREATE TABLE b (id INTEGER PRIMARY KEY) STRICT;",
            true,
        ),
    ]
}

#[test]
fn production_migrations_satisfy_structure_and_pinned_immutability() {
    let all = all_migrations();
    let structure = verify_migrations_structure(&all);
    assert!(
        structure.is_ok(),
        "production MIGRATIONS failed structure check: {structure:?}"
    );
    let pinned = verify_pinned_digests(SETTLED_MIGRATION_DIGESTS, &all);
    assert!(
        pinned.is_ok(),
        "production MIGRATIONS failed pinned digest check: {pinned:?}"
    );
}

#[test]
fn production_migrations_match_settled_git_baseline_when_in_git_checkout()
-> Result<(), Box<dyn std::error::Error>> {
    let manifest_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let inside_work_tree = match Command::new("git")
        .args(["rev-parse", "--is-inside-work-tree"])
        .current_dir(manifest_dir)
        .output()
    {
        Ok(output) if output.status.success() => {
            String::from_utf8_lossy(&output.stdout).trim() == "true"
        }
        Ok(_) => false,
        Err(err) if err.kind() == io::ErrorKind::NotFound => false,
        Err(err) => return Err(err.into()),
    };
    if !inside_work_tree {
        return Ok(());
    }

    let top_level_output = Command::new("git")
        .args(["rev-parse", "--show-toplevel"])
        .current_dir(manifest_dir)
        .output()?;
    if !top_level_output.status.success() {
        return Err(format!(
            "git rev-parse --show-toplevel failed: {}",
            String::from_utf8_lossy(&top_level_output.stderr)
        )
        .into());
    }
    let repo_root = PathBuf::from(String::from_utf8(top_level_output.stdout)?.trim());
    let checker_script = repo_root.join("scripts/check_migration_immutability.py");
    let check_output = Command::new("python3")
        .args(["-BsE"])
        .arg(&checker_script)
        .arg("--working-tree")
        .current_dir(&repo_root)
        .env("PYTHONDONTWRITEBYTECODE", "1")
        .output()?;
    assert!(
        check_output.status.success(),
        "working-tree SQLite migration immutability check against settled Git baseline failed:\nstdout:\n{}\nstderr:\n{}",
        String::from_utf8_lossy(&check_output.stdout),
        String::from_utf8_lossy(&check_output.stderr),
    );
    Ok(())
}

#[test]
fn unchanged_and_appended_forward_migration_pass_immutability_checks() {
    let base = sample_baseline();
    assert_eq!(verify_migration_immutability(&base, &base), Ok(()));

    let mut appended = base.clone();
    appended.push(sample_migration(
        3,
        "add_c",
        "CREATE TABLE c (id INTEGER PRIMARY KEY) STRICT;",
        false,
    ));
    assert_eq!(verify_migration_immutability(&base, &appended), Ok(()));

    let d1 = canonical_migration_digest(&base[0]);
    let d2 = canonical_migration_digest(&base[1]);
    let pinned = [
        (1, base[0].name, d1.as_str()),
        (2, base[1].name, d2.as_str()),
    ];
    assert_eq!(verify_pinned_digests(&pinned, &appended), Ok(()));
}

#[test]
fn edited_sql_name_or_foreign_keys_flag_fails_naming_mutated_version()
-> Result<(), Box<dyn std::error::Error>> {
    let base = sample_baseline();

    let mut edited_sql = base.clone();
    edited_sql[1].sql = "CREATE TABLE b (id INTEGER PRIMARY KEY, extra TEXT) STRICT;";
    let Err(sql_violations) = verify_migration_immutability(&base, &edited_sql) else {
        return Err("expected SQL mutation to fail".into());
    };
    assert!(sql_violations.contains(&MigrationViolation::ModifiedSql {
        version: 2,
        name: String::from("add_b"),
    }));

    let mut edited_name = base.clone();
    edited_name[0].name = "init_renamed";
    let Err(name_violations) = verify_migration_immutability(&base, &edited_name) else {
        return Err("expected name mutation to fail".into());
    };
    assert!(name_violations.contains(&MigrationViolation::ModifiedName {
        version: 1,
        expected: String::from("init"),
        actual: String::from("init_renamed"),
    }));

    let mut toggled_fk = base.clone();
    toggled_fk[1].disables_foreign_keys = false;
    let Err(fk_violations) = verify_migration_immutability(&base, &toggled_fk) else {
        return Err("expected foreign key flag mutation to fail".into());
    };
    assert!(
        fk_violations.contains(&MigrationViolation::ModifiedForeignKeysFlag {
            version: 2,
            name: String::from("add_b"),
            expected: true,
            actual: false,
        })
    );

    let d1 = canonical_migration_digest(&base[0]);
    let d2 = canonical_migration_digest(&base[1]);
    let pinned = [
        (1, base[0].name, d1.as_str()),
        (2, base[1].name, d2.as_str()),
    ];
    let Err(pinned_violations) = verify_pinned_digests(&pinned, &edited_sql) else {
        return Err("expected pinned digest check to fail on SQL edit".into());
    };
    assert!(pinned_violations.iter().any(|violation| matches!(
        violation,
        MigrationViolation::PinnedDigestMismatch { version: 2, .. }
    )));
    Ok(())
}

#[test]
fn deleted_reordered_or_non_sequential_migrations_fail() -> Result<(), Box<dyn std::error::Error>> {
    let base = sample_baseline();

    let deleted = vec![base[0]];
    let Err(deleted_violations) = verify_migration_immutability(&base, &deleted) else {
        return Err("expected deleted migration to fail".into());
    };
    assert!(
        deleted_violations.contains(&MigrationViolation::DeletedVersion {
            version: 2,
            name: String::from("add_b"),
        })
    );

    let reordered = vec![base[1], base[0]];
    let Err(reordered_violations) = verify_migration_immutability(&base, &reordered) else {
        return Err("expected reordered migrations to fail".into());
    };
    assert!(
        reordered_violations.contains(&MigrationViolation::ReorderedVersion {
            version: 1,
            name: String::from("init"),
            expected_position: 1,
            actual_position: 2,
        })
    );

    let mut skipped = base.clone();
    skipped.push(sample_migration(
        4,
        "skip_three",
        "CREATE TABLE d (id INTEGER PRIMARY KEY) STRICT;",
        false,
    ));
    let Err(skipped_violations) = verify_migration_immutability(&base, &skipped) else {
        return Err("expected skipped version to fail".into());
    };
    assert!(
        skipped_violations.contains(&MigrationViolation::NonSequentialVersion {
            expected: 3,
            actual: 4,
            name: String::from("skip_three"),
        })
    );
    Ok(())
}

#[test]
fn structural_invariants_reject_empty_duplicate_or_blank_entries()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(
        verify_migrations_structure(&[]),
        Err(vec![MigrationViolation::EmptyMigrations])
    );

    let duplicate_version = vec![
        sample_migration(1, "init", "SELECT 1;", false),
        sample_migration(1, "second", "SELECT 2;", false),
    ];
    let Err(dup_ver) = verify_migrations_structure(&duplicate_version) else {
        return Err("expected duplicate version to fail".into());
    };
    assert!(dup_ver.contains(&MigrationViolation::DuplicateVersion {
        version: 1,
        name: String::from("second"),
    }));

    let duplicate_name = vec![
        sample_migration(1, "same", "SELECT 1;", false),
        sample_migration(2, "same", "SELECT 2;", false),
    ];
    let Err(dup_name) = verify_migrations_structure(&duplicate_name) else {
        return Err("expected duplicate name to fail".into());
    };
    assert!(dup_name.contains(&MigrationViolation::DuplicateName {
        version: 2,
        first_version: 1,
        name: String::from("same"),
    }));

    let blank_fields = vec![sample_migration(1, "   ", "  \n ", false)];
    let Err(blank_err) = verify_migrations_structure(&blank_fields) else {
        return Err("expected blank name/sql to fail".into());
    };
    assert!(blank_err.contains(&MigrationViolation::EmptyName { version: 1 }));
    assert!(blank_err.contains(&MigrationViolation::EmptySql {
        version: 1,
        name: String::from("   "),
    }));
    Ok(())
}
