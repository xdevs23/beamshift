// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::str::FromStr;

use beamshift_core::harness_consent::{HarnessConsentRecord, HarnessConsentStore};
use beamshift_core::manager_catalog::CatalogHarness;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use tracing::debug;

use crate::error::StoredValueError;
use crate::{SqliteStore, StoreError, unix_millis_now};

impl HarnessConsentStore for SqliteStore {
    type Error = StoreError;

    fn list_harness_consents(&self) -> Result<Vec<HarnessConsentRecord>, Self::Error> {
        self.with_connection(|connection| query_harness_consents(connection))
    }

    fn is_harness_allowed(&self, harness: CatalogHarness) -> Result<bool, Self::Error> {
        if !harness.is_nonfree() {
            return Ok(true);
        }
        self.with_connection(move |connection| is_harness_allowed_conn(connection, harness))
    }

    fn allowed_harnesses(&self) -> Result<Vec<CatalogHarness>, Self::Error> {
        let records = self.list_harness_consents()?;
        Ok(records
            .into_iter()
            .filter(|record| record.allowed)
            .map(|record| record.harness)
            .collect())
    }

    fn set_harness_consent(
        &self,
        harness: CatalogHarness,
        allowed: bool,
    ) -> Result<bool, Self::Error> {
        if !harness.is_nonfree() {
            if !allowed {
                return Err(StoreError::HarnessCannotBeDisabled { harness });
            }
            return Ok(false);
        }
        let now = unix_millis_now()?;
        self.transact(move |tx| set_nonfree_consent_tx(tx, harness, allowed, now))
    }

    fn revoke_all_nonfree_harnesses(&self) -> Result<(), Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            for harness in CatalogHarness::ALL {
                if !harness.is_nonfree() || !is_harness_allowed_tx(tx, harness)? {
                    continue;
                }
                write_nonfree_consent_tx(tx, harness, false, now)?;
            }
            Ok(())
        })
    }
}

pub(crate) fn is_harness_allowed_tx(
    tx: &Transaction<'_>,
    harness: CatalogHarness,
) -> Result<bool, StoreError> {
    if !harness.is_nonfree() {
        return Ok(true);
    }
    is_harness_allowed_conn(tx, harness)
}

fn is_harness_allowed_conn(
    connection: &Connection,
    harness: CatalogHarness,
) -> Result<bool, StoreError> {
    let raw: Option<i64> = connection
        .query_row(
            "SELECT allowed FROM harness_consent WHERE harness = ?1;",
            params![harness.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "is_harness_allowed",
            source,
        })?;
    Ok(raw == Some(1))
}

fn query_harness_consents(
    connection: &Connection,
) -> Result<Vec<HarnessConsentRecord>, StoreError> {
    let mut stmt = connection
        .prepare("SELECT harness, allowed, updated_at FROM harness_consent;")
        .map_err(|source| StoreError::Query {
            operation: "prepare list_harness_consents",
            source,
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, i64>(2)?,
            ))
        })
        .map_err(|source| StoreError::Query {
            operation: "list_harness_consents",
            source,
        })?;

    let stored: HashMap<CatalogHarness, (bool, i64)> = rows
        .map(|row| {
            let (raw_harness, allowed, updated_at) = row.map_err(|source| StoreError::Query {
                operation: "read harness_consent row",
                source,
            })?;
            let harness =
                CatalogHarness::from_str(&raw_harness).map_err(StoredValueError::CatalogHarness)?;
            Ok::<_, StoreError>((harness, (allowed == 1, updated_at)))
        })
        .collect::<Result<HashMap<_, _>, _>>()?;

    let mut records = Vec::with_capacity(CatalogHarness::ALL.len());
    for harness in CatalogHarness::ALL {
        if !harness.is_nonfree() {
            records.push(HarnessConsentRecord {
                harness,
                allowed: true,
                updated_at: None,
            });
            continue;
        }
        let (allowed, updated_at) = match stored.get(&harness) {
            Some(&(allowed, updated_at)) => (allowed, Some(updated_at)),
            None => (false, None),
        };
        records.push(HarnessConsentRecord {
            harness,
            allowed,
            updated_at,
        });
    }
    Ok(records)
}

fn set_nonfree_consent_tx(
    tx: &Transaction<'_>,
    harness: CatalogHarness,
    allowed: bool,
    now: i64,
) -> Result<bool, StoreError> {
    let previously_allowed = is_harness_allowed_tx(tx, harness)?;
    if previously_allowed == allowed {
        return Ok(false);
    }
    write_nonfree_consent_tx(tx, harness, allowed, now)?;
    Ok(allowed)
}

fn write_nonfree_consent_tx(
    tx: &Transaction<'_>,
    harness: CatalogHarness,
    allowed: bool,
    now: i64,
) -> Result<(), StoreError> {
    let allowed_flag: i64 = i64::from(allowed);
    let affected = tx
        .execute(
            "INSERT INTO harness_consent (harness, allowed, updated_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(harness) DO UPDATE SET
                 allowed = excluded.allowed,
                 updated_at = excluded.updated_at;",
            params![harness.as_str(), allowed_flag, now],
        )
        .map_err(|source| StoreError::Query {
            operation: "set_harness_consent",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "set_harness_consent",
            expected: 1,
            actual: affected,
        });
    }
    if !allowed {
        let deleted = tx
            .execute(
                "DELETE FROM manager_catalog_models WHERE harness = ?1;",
                params![harness.as_str()],
            )
            .map_err(|source| StoreError::Query {
                operation: "prune revoked harness catalog models",
                source,
            })?;
        debug!(
            harness = harness.as_str(),
            deleted, "pruned cached catalog models for revoked harness"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::harness_consent::HarnessConsentStore;
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::manager_catalog::{CatalogHarness, CatalogModel, ManagerCatalogStore};

    use crate::{SqliteStore, StoreError};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
            let mut bytes = [0_u8; 8];
            getrandom::fill(&mut bytes).map_err(|err| format!("getrandom failed: {err}"))?;
            let mut suffix = String::with_capacity(16);
            for byte in bytes {
                use std::fmt::Write;
                write!(&mut suffix, "{byte:02x}")?;
            }
            let path = std::env::temp_dir().join(format!("{prefix}-{suffix}"));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                tracing::warn!(
                    path = %self.path.display(),
                    %err,
                    "failed to clean up store test temp directory"
                );
            }
        }
    }

    fn sample_model(harness: CatalogHarness, id: &str) -> CatalogModel {
        CatalogModel {
            harness,
            id: id.to_owned(),
            name: id.to_owned(),
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }
    }

    #[test]
    fn default_consents_allow_only_pi_and_deny_nonfree() -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-consent-default")?;
        let store = SqliteStore::open(&dir.path)?;

        let records = store.list_harness_consents()?;
        assert_eq!(records.len(), 3);
        assert_eq!(records[0].harness, CatalogHarness::Pi);
        assert!(records[0].allowed);
        assert_eq!(records[0].updated_at, None);
        assert_eq!(records[1].harness, CatalogHarness::Cc);
        assert!(!records[1].allowed);
        assert_eq!(records[1].updated_at, None);
        assert_eq!(records[2].harness, CatalogHarness::Agy);
        assert!(!records[2].allowed);
        assert_eq!(records[2].updated_at, None);

        assert!(store.is_harness_allowed(CatalogHarness::Pi)?);
        assert!(!store.is_harness_allowed(CatalogHarness::Cc)?);
        assert!(!store.is_harness_allowed(CatalogHarness::Agy)?);
        assert_eq!(store.allowed_harnesses()?, vec![CatalogHarness::Pi]);
        assert!(matches!(
            store.set_harness_consent(CatalogHarness::Pi, false),
            Err(StoreError::HarnessCannotBeDisabled {
                harness: CatalogHarness::Pi
            })
        ));
        Ok(())
    }

    #[test]
    fn consent_round_trip_persists_and_prunes_revoked_models() -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-consent-roundtrip")?;
        {
            let store = SqliteStore::open(&dir.path)?;
            assert!(store.set_harness_consent(CatalogHarness::Cc, true)?);
            assert!(!store.set_harness_consent(CatalogHarness::Cc, true)?);
            assert!(store.is_harness_allowed(CatalogHarness::Cc)?);
            assert_eq!(
                store.allowed_harnesses()?,
                vec![CatalogHarness::Pi, CatalogHarness::Cc]
            );
            assert!(store.replace_harness_models_if_allowed(
                CatalogHarness::Pi,
                &[sample_model(CatalogHarness::Pi, "pi-model")],
            )?);
            assert!(store.replace_harness_models_if_allowed(
                CatalogHarness::Cc,
                &[sample_model(CatalogHarness::Cc, "cc-model")],
            )?);
            assert!(!store.replace_harness_models_if_allowed(
                CatalogHarness::Agy,
                &[sample_model(CatalogHarness::Agy, "agy-model")],
            )?);
        }

        let reopened = SqliteStore::open(&dir.path)?;
        assert!(reopened.is_harness_allowed(CatalogHarness::Cc)?);
        assert!(!reopened.is_harness_allowed(CatalogHarness::Agy)?);
        let models = reopened.list_catalog_models()?;
        assert_eq!(models.len(), 2);

        assert!(!reopened.set_harness_consent(CatalogHarness::Cc, false)?);
        assert!(!reopened.is_harness_allowed(CatalogHarness::Cc)?);
        let after_revoke_ts = reopened
            .list_harness_consents()?
            .into_iter()
            .find(|r| r.harness == CatalogHarness::Cc)
            .and_then(|r| r.updated_at);
        assert!(after_revoke_ts.is_some());
        assert!(!reopened.set_harness_consent(CatalogHarness::Cc, false)?);
        assert!(!reopened.set_harness_consent(CatalogHarness::Agy, false)?);
        let agy_ts = reopened
            .list_harness_consents()?
            .into_iter()
            .find(|r| r.harness == CatalogHarness::Agy)
            .and_then(|r| r.updated_at);
        assert_eq!(agy_ts, None);
        assert!(!reopened.set_harness_consent(CatalogHarness::Pi, true)?);
        let remaining = reopened.list_catalog_models()?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].harness, CatalogHarness::Pi);
        Ok(())
    }

    #[test]
    fn revoke_all_nonfree_harnesses_blocks_cc_and_agy_and_keeps_pi() -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-consent-revoke-all")?;
        let store = SqliteStore::open(&dir.path)?;

        assert!(store.set_harness_consent(CatalogHarness::Cc, true)?);
        assert!(store.set_harness_consent(CatalogHarness::Agy, true)?);
        assert!(store.replace_harness_models_if_allowed(
            CatalogHarness::Pi,
            &[sample_model(CatalogHarness::Pi, "pi-model")],
        )?);
        assert!(store.replace_harness_models_if_allowed(
            CatalogHarness::Cc,
            &[sample_model(CatalogHarness::Cc, "cc-model")],
        )?);
        assert!(store.replace_harness_models_if_allowed(
            CatalogHarness::Agy,
            &[sample_model(CatalogHarness::Agy, "agy-model")],
        )?);

        store.revoke_all_nonfree_harnesses()?;

        assert!(store.is_harness_allowed(CatalogHarness::Pi)?);
        assert!(!store.is_harness_allowed(CatalogHarness::Cc)?);
        assert!(!store.is_harness_allowed(CatalogHarness::Agy)?);
        assert_eq!(store.allowed_harnesses()?, vec![CatalogHarness::Pi]);

        let remaining = store.list_catalog_models()?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].harness, CatalogHarness::Pi);
        Ok(())
    }
}
