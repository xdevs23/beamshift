// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;

use beamshift_core::store::Migration;
use sha2::{Digest, Sha256};

use crate::auth::encode_hex;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum MigrationViolation {
    EmptyMigrations,
    DuplicateVersion {
        version: u32,
        name: String,
    },
    NonSequentialVersion {
        expected: u32,
        actual: u32,
        name: String,
    },
    EmptyName {
        version: u32,
    },
    DuplicateName {
        version: u32,
        first_version: u32,
        name: String,
    },
    EmptySql {
        version: u32,
        name: String,
    },
    DeletedVersion {
        version: u32,
        name: String,
    },
    ReorderedVersion {
        version: u32,
        name: String,
        expected_position: usize,
        actual_position: usize,
    },
    ModifiedName {
        version: u32,
        expected: String,
        actual: String,
    },
    ModifiedForeignKeysFlag {
        version: u32,
        name: String,
        expected: bool,
        actual: bool,
    },
    ModifiedSql {
        version: u32,
        name: String,
    },
    PinnedDigestMismatch {
        version: u32,
        name: String,
        expected_digest: String,
        actual_digest: String,
    },
}

impl fmt::Display for MigrationViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyMigrations => formatter.write_str("MIGRATIONS list must not be empty"),
            Self::DuplicateVersion { version, name } => {
                write!(
                    formatter,
                    "v{version} ({name}): duplicate migration version"
                )
            }
            Self::NonSequentialVersion {
                expected,
                actual,
                name,
            } => write!(
                formatter,
                "entry #{expected} has version v{actual} ({name}), expected v{expected}"
            ),
            Self::EmptyName { version } => {
                write!(formatter, "v{version}: migration name must not be empty")
            }
            Self::DuplicateName {
                version,
                first_version,
                name,
            } => write!(
                formatter,
                "v{version}: duplicate migration name '{name}' (already used by v{first_version})"
            ),
            Self::EmptySql { version, name } => {
                write!(
                    formatter,
                    "v{version} ({name}): migration SQL must not be empty"
                )
            }
            Self::DeletedVersion { version, name } => {
                write!(
                    formatter,
                    "v{version} ({name}): settled migration was deleted"
                )
            }
            Self::ReorderedVersion {
                version,
                name,
                expected_position,
                actual_position,
            } => write!(
                formatter,
                "v{version} ({name}): settled migration moved from position {expected_position} to {actual_position}"
            ),
            Self::ModifiedName {
                version,
                expected,
                actual,
            } => write!(
                formatter,
                "v{version}: name changed from '{expected}' to '{actual}'"
            ),
            Self::ModifiedForeignKeysFlag {
                version,
                name,
                expected,
                actual,
            } => write!(
                formatter,
                "v{version} ({name}): disables_foreign_keys changed from {expected} to {actual}"
            ),
            Self::ModifiedSql { version, name } => {
                write!(formatter, "v{version} ({name}): SQL was modified")
            }
            Self::PinnedDigestMismatch {
                version,
                name,
                expected_digest,
                actual_digest,
            } => write!(
                formatter,
                "v{version} ({name}): settled migration digest changed (expected {expected_digest}, got {actual_digest}); revert edits and add a new forward migration instead"
            ),
        }
    }
}

pub(super) fn canonical_migration_digest(migration: &Migration) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"beamshift-migration-v1\0");
    hasher.update(migration.version.as_u32().to_string().as_bytes());
    hasher.update(b"\0");
    hasher.update(if migration.disables_foreign_keys {
        b"1"
    } else {
        b"0"
    });
    hasher.update(b"\0");
    hasher.update(migration.name.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(migration.name.as_bytes());
    hasher.update(b"\0");
    hasher.update(migration.sql.len().to_string().as_bytes());
    hasher.update(b":");
    hasher.update(migration.sql.as_bytes());
    encode_hex(&hasher.finalize())
}

pub(super) fn verify_migrations_structure(
    candidate: &[Migration],
) -> Result<(), Vec<MigrationViolation>> {
    let mut violations = Vec::new();
    if candidate.is_empty() {
        violations.push(MigrationViolation::EmptyMigrations);
        return Err(violations);
    }
    let mut seen_versions = BTreeSet::new();
    let mut seen_names: BTreeMap<&str, u32> = BTreeMap::new();
    for (index, entry) in candidate.iter().enumerate() {
        let Ok(expected_version) = u32::try_from(index + 1) else {
            violations.push(MigrationViolation::NonSequentialVersion {
                expected: u32::MAX,
                actual: entry.version.as_u32(),
                name: entry.name.to_owned(),
            });
            continue;
        };
        let version = entry.version.as_u32();
        if !seen_versions.insert(version) {
            violations.push(MigrationViolation::DuplicateVersion {
                version,
                name: entry.name.to_owned(),
            });
        } else if version != expected_version {
            violations.push(MigrationViolation::NonSequentialVersion {
                expected: expected_version,
                actual: version,
                name: entry.name.to_owned(),
            });
        }
        if entry.name.trim().is_empty() {
            violations.push(MigrationViolation::EmptyName { version });
        } else if let Some(&first_version) = seen_names.get(entry.name) {
            violations.push(MigrationViolation::DuplicateName {
                version,
                first_version,
                name: entry.name.to_owned(),
            });
        } else {
            let _previous = seen_names.insert(entry.name, version);
        }
        if entry.sql.trim().is_empty() {
            violations.push(MigrationViolation::EmptySql {
                version,
                name: entry.name.to_owned(),
            });
        }
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

pub(super) fn verify_migration_immutability(
    baseline: &[Migration],
    candidate: &[Migration],
) -> Result<(), Vec<MigrationViolation>> {
    let mut violations = Vec::new();
    let mut by_version: BTreeMap<u32, Vec<(usize, &Migration)>> = BTreeMap::new();
    for (idx, entry) in candidate.iter().enumerate() {
        by_version
            .entry(entry.version.as_u32())
            .or_default()
            .push((idx, entry));
    }
    for (base_idx, base) in baseline.iter().enumerate() {
        let version = base.version.as_u32();
        let Some(matches) = by_version.get(&version) else {
            violations.push(MigrationViolation::DeletedVersion {
                version,
                name: base.name.to_owned(),
            });
            continue;
        };
        let Some(&(cand_idx, cand)) = matches.first() else {
            violations.push(MigrationViolation::DeletedVersion {
                version,
                name: base.name.to_owned(),
            });
            continue;
        };
        if cand_idx != base_idx {
            violations.push(MigrationViolation::ReorderedVersion {
                version,
                name: base.name.to_owned(),
                expected_position: base_idx + 1,
                actual_position: cand_idx + 1,
            });
        }
        if cand.name != base.name {
            violations.push(MigrationViolation::ModifiedName {
                version,
                expected: base.name.to_owned(),
                actual: cand.name.to_owned(),
            });
        }
        if cand.disables_foreign_keys != base.disables_foreign_keys {
            violations.push(MigrationViolation::ModifiedForeignKeysFlag {
                version,
                name: base.name.to_owned(),
                expected: base.disables_foreign_keys,
                actual: cand.disables_foreign_keys,
            });
        }
        if cand.sql != base.sql {
            violations.push(MigrationViolation::ModifiedSql {
                version,
                name: base.name.to_owned(),
            });
        }
    }
    if let Err(structure_violations) = verify_migrations_structure(candidate) {
        violations.extend(structure_violations);
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}

pub(super) fn verify_pinned_digests(
    pinned: &[(u32, &str, &str)],
    candidate: &[Migration],
) -> Result<(), Vec<MigrationViolation>> {
    let mut violations = Vec::new();
    let mut by_version: BTreeMap<u32, Vec<(usize, &Migration)>> = BTreeMap::new();
    for (idx, entry) in candidate.iter().enumerate() {
        by_version
            .entry(entry.version.as_u32())
            .or_default()
            .push((idx, entry));
    }
    for (expected_idx, &(version, pinned_name, pinned_digest)) in pinned.iter().enumerate() {
        let Some(matches) = by_version.get(&version) else {
            violations.push(MigrationViolation::DeletedVersion {
                version,
                name: pinned_name.to_owned(),
            });
            continue;
        };
        let Some(&(actual_idx, cand)) = matches.first() else {
            violations.push(MigrationViolation::DeletedVersion {
                version,
                name: pinned_name.to_owned(),
            });
            continue;
        };
        if actual_idx != expected_idx {
            violations.push(MigrationViolation::ReorderedVersion {
                version,
                name: pinned_name.to_owned(),
                expected_position: expected_idx + 1,
                actual_position: actual_idx + 1,
            });
        }
        if cand.name != pinned_name {
            violations.push(MigrationViolation::ModifiedName {
                version,
                expected: pinned_name.to_owned(),
                actual: cand.name.to_owned(),
            });
        }
        let actual_digest = canonical_migration_digest(cand);
        if actual_digest != pinned_digest {
            violations.push(MigrationViolation::PinnedDigestMismatch {
                version,
                name: pinned_name.to_owned(),
                expected_digest: pinned_digest.to_owned(),
                actual_digest,
            });
        }
    }
    if let Err(structure_violations) = verify_migrations_structure(candidate) {
        violations.extend(structure_violations);
    }
    if violations.is_empty() {
        Ok(())
    } else {
        Err(violations)
    }
}
