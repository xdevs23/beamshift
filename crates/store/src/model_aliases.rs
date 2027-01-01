// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::manager_catalog::HarnessModelAliasRecord;
use beamshift_core::{HarnessId, is_placeholder_model_id};
use rusqlite::{Transaction, params};

use crate::StoreError;
use crate::error::{CatalogStoreError, StoredValueError};

pub(crate) fn query_harness_model_aliases(
    tx: &Transaction<'_>,
) -> Result<Vec<HarnessModelAliasRecord>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT harness, wire_alias, resolved_model_id
             FROM harness_model_aliases
             ORDER BY harness ASC, wire_alias ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_harness_model_aliases",
            source,
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        })
        .map_err(|source| StoreError::Query {
            operation: "list_harness_model_aliases",
            source,
        })?;

    let mut aliases = Vec::new();
    for row in rows {
        let (raw_harness, wire_alias, resolved_model_id) =
            row.map_err(|source| StoreError::Query {
                operation: "read harness model alias row",
                source,
            })?;
        let harness: HarnessId = raw_harness.parse().map_err(StoredValueError::HarnessId)?;
        if is_placeholder_model_id(&wire_alias) || is_placeholder_model_id(&resolved_model_id) {
            continue;
        }
        aliases.push(HarnessModelAliasRecord {
            harness,
            wire_alias,
            resolved_model_id,
        });
    }
    Ok(aliases)
}

pub(crate) fn upsert_harness_model_aliases_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
    aliases: &[HarnessModelAliasRecord],
    now: i64,
) -> Result<(), StoreError> {
    let harness_str = harness.as_str();
    let mut upsert = tx
        .prepare(
            "INSERT INTO harness_model_aliases
                (harness, wire_alias, resolved_model_id, updated_at)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(harness, wire_alias) DO UPDATE SET
                resolved_model_id = excluded.resolved_model_id,
                updated_at = excluded.updated_at;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare upsert harness model alias",
            source,
        })?;

    for entry in aliases {
        let wire_alias = entry.wire_alias.trim().to_ascii_lowercase();
        let resolved_model_id = entry.resolved_model_id.trim();
        if entry.harness != *harness {
            return Err(CatalogStoreError::HarnessMismatch {
                expected: harness.clone(),
                actual: entry.harness.clone(),
                model_id: wire_alias,
            }
            .into());
        }
        if wire_alias.is_empty() || resolved_model_id.is_empty() {
            return Err(CatalogStoreError::BlankModelId {
                harness: harness.clone(),
            }
            .into());
        }
        if wire_alias == resolved_model_id.to_ascii_lowercase()
            || is_placeholder_model_id(&wire_alias)
            || is_placeholder_model_id(resolved_model_id)
        {
            continue;
        }
        let affected = upsert
            .execute(params![harness_str, wire_alias, resolved_model_id, now])
            .map_err(|source| StoreError::Query {
                operation: "upsert harness model alias",
                source,
            })?;
        if affected != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "upsert harness model alias",
                expected: 1,
                actual: affected,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt::Write as _;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::HarnessId;
    use beamshift_core::harness_consent::HarnessConsentStore;
    use beamshift_core::manager_catalog::{
        CatalogWriteGate, HarnessModelAliasRecord, ManagerCatalogStore,
    };
    use beamshift_core::store::{Database, SchemaVersion};

    use crate::SqliteStore;

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let mut random = [0_u8; 8];
            getrandom::fill(&mut random)
                .map_err(|err| std::io::Error::other(format!("getrandom failed: {err}")))?;
            let mut suffix = String::with_capacity(random.len() * 2);
            for byte in random {
                write!(&mut suffix, "{byte:02x}").map_err(std::io::Error::other)?;
            }
            let path = std::env::temp_dir().join(format!("{prefix}-{suffix}"));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::debug!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up model aliases test temp directory"
                );
            }
        }
    }

    #[test]
    fn model_aliases_round_trip_upsert_and_prune_on_consent_revocation()
    -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-model-aliases")?;
        let store = SqliteStore::open(&dir.path)?;
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(64));

        let harness_a = HarnessId::parse("harness-a")?;
        let blocked = store.upsert_harness_model_aliases_if_allowed(
            &harness_a,
            CatalogWriteGate::RequireStoredConsent,
            &[HarnessModelAliasRecord {
                harness: harness_a.clone(),
                wire_alias: String::from("default"),
                resolved_model_id: String::from("model-v1"),
            }],
        )?;
        assert!(!blocked);
        assert!(store.list_harness_model_aliases()?.is_empty());

        let granted = store.set_stored_harness_consent(&harness_a, true)?;
        assert!(granted);

        let wrote = store.upsert_harness_model_aliases_if_allowed(
            &harness_a,
            CatalogWriteGate::RequireStoredConsent,
            &[
                HarnessModelAliasRecord {
                    harness: harness_a.clone(),
                    wire_alias: String::from("  Default "),
                    resolved_model_id: String::from("model-v1"),
                },
                HarnessModelAliasRecord {
                    harness: harness_a.clone(),
                    wire_alias: String::from("runtime-legacy"),
                    resolved_model_id: String::from("model-v0"),
                },
                HarnessModelAliasRecord {
                    harness: harness_a.clone(),
                    wire_alias: String::from("model-v1"),
                    resolved_model_id: String::from("MODEL-V1"),
                },
            ],
        )?;
        assert!(wrote);

        let updated = store.upsert_harness_model_aliases_if_allowed(
            &harness_a,
            CatalogWriteGate::RequireStoredConsent,
            &[
                HarnessModelAliasRecord {
                    harness: harness_a.clone(),
                    wire_alias: String::from("default"),
                    resolved_model_id: String::from("model-v2"),
                },
                HarnessModelAliasRecord {
                    harness: harness_a.clone(),
                    wire_alias: String::from("runtime-legacy"),
                    resolved_model_id: String::from("<synthetic>"),
                },
            ],
        )?;
        assert!(updated);

        let listed = store.list_harness_model_aliases()?;
        assert_eq!(
            listed,
            vec![
                HarnessModelAliasRecord {
                    harness: harness_a.clone(),
                    wire_alias: String::from("default"),
                    resolved_model_id: String::from("model-v2"),
                },
                HarnessModelAliasRecord {
                    harness: harness_a.clone(),
                    wire_alias: String::from("runtime-legacy"),
                    resolved_model_id: String::from("model-v0"),
                },
            ]
        );

        let revoked = store.set_stored_harness_consent(&harness_a, false)?;
        assert!(!revoked);
        assert!(store.list_harness_model_aliases()?.is_empty());
        Ok(())
    }
}
