// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::title_settings::{TitleGenerationOverride, TitleGenerationSettingsStore};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::error::StoredValueError;
use crate::{SqliteStore, StoreError, unix_millis_now};

impl TitleGenerationSettingsStore for SqliteStore {
    type Error = StoreError;

    fn get_title_generation_override(
        &self,
    ) -> Result<Option<TitleGenerationOverride>, Self::Error> {
        self.with_connection(|connection| query_title_generation_override(connection))
    }

    fn set_title_generation_override(
        &self,
        target: Option<&TitleGenerationOverride>,
    ) -> Result<(), Self::Error> {
        let normalized = match target {
            Some(value) => {
                let model = value.model.trim();
                if model.is_empty() {
                    return Err(StoreError::BlankTitleGenerationModel);
                }
                Some(TitleGenerationOverride {
                    harness: value.harness.clone(),
                    model: model.to_owned(),
                })
            }
            None => None,
        };
        let now = unix_millis_now()?;
        self.transact(move |tx| write_title_generation_override_tx(tx, normalized.as_ref(), now))
    }
}

fn query_title_generation_override(
    connection: &Connection,
) -> Result<Option<TitleGenerationOverride>, StoreError> {
    let raw: Option<(Option<String>, Option<String>)> = connection
        .query_row(
            "SELECT harness, model FROM title_generation_settings WHERE id = 1;",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_title_generation_override",
            source,
        })?;
    match raw {
        None | Some((None, None)) => Ok(None),
        Some((Some(raw_harness), Some(raw_model))) => {
            let harness = HarnessId::from_str(&raw_harness).map_err(StoredValueError::HarnessId)?;
            let model = raw_model.trim();
            if model.is_empty() {
                return Err(StoreError::from(StoredValueError::TitleGenerationSettings));
            }
            Ok(Some(TitleGenerationOverride {
                harness,
                model: model.to_owned(),
            }))
        }
        Some((Some(_), None) | (None, Some(_))) => {
            Err(StoreError::from(StoredValueError::TitleGenerationSettings))
        }
    }
}

fn write_title_generation_override_tx(
    tx: &Transaction<'_>,
    target: Option<&TitleGenerationOverride>,
    now: i64,
) -> Result<(), StoreError> {
    let (harness, model) = match target {
        Some(value) => (Some(value.harness.as_str()), Some(value.model.as_str())),
        None => (None, None),
    };
    let affected = tx
        .execute(
            "INSERT INTO title_generation_settings (id, harness, model, updated_at)
             VALUES (1, ?1, ?2, ?3)
             ON CONFLICT(id) DO UPDATE SET
                 harness = excluded.harness,
                 model = excluded.model,
                 updated_at = excluded.updated_at;",
            params![harness, model, now],
        )
        .map_err(|source| StoreError::Query {
            operation: "set_title_generation_override",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "set_title_generation_override",
            expected: 1,
            actual: affected,
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt::{self, Write as _};
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::change::{ChangeSignal, ChangeTopic};
    use beamshift_core::store::{Database, SchemaVersion};
    use beamshift_core::title_settings::{TitleGenerationOverride, TitleGenerationSettingsStore};
    use beamshift_core::{HarnessId, InvalidHarnessId};
    use rusqlite::Connection;

    use crate::{
        SqliteStore, StoreError, apply_migrations, configure_connection, migrations::MIGRATIONS,
    };

    #[derive(Debug)]
    enum TitleSettingsTestError {
        Io(std::io::Error),
        Fmt(fmt::Error),
        Sqlite(rusqlite::Error),
        Store(StoreError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for TitleSettingsTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Fmt(err) => err.fmt(formatter),
                Self::Sqlite(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for TitleSettingsTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Fmt(err) => Some(err),
                Self::Sqlite(err) => Some(err),
                Self::Store(err) => Some(err),
                Self::InvalidId(err) => Some(err),
            }
        }
    }

    impl From<std::io::Error> for TitleSettingsTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<fmt::Error> for TitleSettingsTestError {
        fn from(err: fmt::Error) -> Self {
            Self::Fmt(err)
        }
    }

    impl From<rusqlite::Error> for TitleSettingsTestError {
        fn from(err: rusqlite::Error) -> Self {
            Self::Sqlite(err)
        }
    }

    impl From<StoreError> for TitleSettingsTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<InvalidHarnessId> for TitleSettingsTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, TitleSettingsTestError> {
            let mut bytes = [0_u8; 8];
            getrandom::fill(&mut bytes).map_err(|err| StoreError::RandomSource {
                code: err.raw_os_error().unwrap_or(0).cast_unsigned(),
            })?;
            let mut suffix = String::with_capacity(16);
            for byte in bytes {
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
                    "failed to clean up title settings test temp directory"
                );
            }
        }
    }

    #[test]
    fn title_generation_override_defaults_none_round_trips_and_clears()
    -> Result<(), TitleSettingsTestError> {
        let dir = TempDirGuard::new("beamshift-title-settings-roundtrip")?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;

        {
            let store = SqliteStore::open(&dir.path)?;
            assert_eq!(store.get_title_generation_override()?, None);

            let first = TitleGenerationOverride {
                harness: pi.clone(),
                model: String::from("pi-compact"),
            };
            store.set_title_generation_override(Some(&first))?;
            assert_eq!(store.get_title_generation_override()?, Some(first));

            let updated = TitleGenerationOverride {
                harness: cc.clone(),
                model: String::from("  claude-haiku-4-5  "),
            };
            store.set_title_generation_override(Some(&updated))?;
        }

        {
            let reopened = SqliteStore::open(&dir.path)?;
            assert_eq!(
                reopened.get_title_generation_override()?,
                Some(TitleGenerationOverride {
                    harness: cc,
                    model: String::from("claude-haiku-4-5"),
                })
            );
            reopened.set_title_generation_override(None)?;
            assert_eq!(reopened.get_title_generation_override()?, None);
        }

        let after_clear = SqliteStore::open(&dir.path)?;
        assert_eq!(after_clear.get_title_generation_override()?, None);
        Ok(())
    }

    #[test]
    fn title_generation_override_rejects_blank_model_and_enforces_table_constraints()
    -> Result<(), TitleSettingsTestError> {
        let dir = TempDirGuard::new("beamshift-title-settings-constraints")?;
        let store = SqliteStore::open(&dir.path)?;
        let pi = HarnessId::parse("pi")?;

        for blank in ["", "   ", "\t\n"] {
            let err = store.set_title_generation_override(Some(&TitleGenerationOverride {
                harness: pi.clone(),
                model: blank.to_owned(),
            }));
            assert!(matches!(err, Err(StoreError::BlankTitleGenerationModel)));
        }
        assert_eq!(store.get_title_generation_override()?, None);
        drop(store);

        let db = Connection::open(dir.path.join("state.db"))?;
        configure_connection(&db)?;
        for invalid_sql in [
            "INSERT INTO title_generation_settings (id, harness, model, updated_at) VALUES (2, 'pi', 'm', 100);",
            "INSERT INTO title_generation_settings (id, harness, model, updated_at) VALUES (1, 'pi', NULL, 100);",
            "INSERT INTO title_generation_settings (id, harness, model, updated_at) VALUES (1, NULL, 'm', 100);",
            "INSERT INTO title_generation_settings (id, harness, model, updated_at) VALUES (1, '   ', 'm', 100);",
            "INSERT INTO title_generation_settings (id, harness, model, updated_at) VALUES (1, 'pi', '   ', 100);",
        ] {
            assert!(
                db.execute(invalid_sql, []).is_err(),
                "expected failure for {invalid_sql}"
            );
        }
        Ok(())
    }

    #[test]
    fn migration_v43_upgrades_v42_database_and_creates_title_generation_settings()
    -> Result<(), TitleSettingsTestError> {
        let dir = TempDirGuard::new("beamshift-migration-v43")?;
        let db_path = dir.path.join("state.db");
        {
            let mut connection = Connection::open(&db_path)?;
            configure_connection(&connection)?;
            let pre_v43: Vec<_> = MIGRATIONS
                .iter()
                .copied()
                .filter(|migration| migration.version < SchemaVersion::new(43))
                .collect();
            apply_migrations(
                &mut connection,
                &pre_v43,
                &crate::build_permission_registry()?,
            )?;
        }

        let store = SqliteStore::open(&dir.path)?;
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(43));
        assert_eq!(store.get_title_generation_override()?, None);

        let override_target = TitleGenerationOverride {
            harness: HarnessId::parse("pi")?,
            model: String::from("pi-fast"),
        };
        store.set_title_generation_override(Some(&override_target))?;
        assert_eq!(
            store.get_title_generation_override()?,
            Some(override_target)
        );
        Ok(())
    }

    #[test]
    fn title_generation_settings_writes_emit_dedicated_title_settings_topic()
    -> Result<(), TitleSettingsTestError> {
        let dir = TempDirGuard::new("beamshift-title-settings-topic")?;
        let store = SqliteStore::open(&dir.path)?;
        let consumer = store.change_log().consumer();
        let pi = HarnessId::parse("pi")?;
        store.set_title_generation_override(Some(&TitleGenerationOverride {
            harness: pi,
            model: String::from("pi-fast"),
        }))?;
        let changes = consumer.drain();
        let topics: Vec<_> = changes
            .iter()
            .filter_map(crate::TableChange::topic)
            .collect();
        assert_eq!(topics, vec![ChangeTopic::TitleSettings]);
        let signals = store.resolve_table_change_signals(changes)?;
        assert_eq!(signals, vec![ChangeSignal::new(ChangeTopic::TitleSettings)]);
        Ok(())
    }
}
