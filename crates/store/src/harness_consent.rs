// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::harness_consent::{HarnessConsentStore, StoredHarnessConsent};
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use tracing::debug;

use crate::error::StoredValueError;
use crate::{SqliteStore, StoreError, unix_millis_now};

impl HarnessConsentStore for SqliteStore {
    type Error = StoreError;

    fn list_stored_harness_consents(&self) -> Result<Vec<StoredHarnessConsent>, Self::Error> {
        self.with_connection(|connection| query_stored_harness_consents(connection))
    }

    fn get_stored_harness_consent(
        &self,
        harness: &HarnessId,
    ) -> Result<Option<StoredHarnessConsent>, Self::Error> {
        let harness = harness.clone();
        self.with_connection(move |connection| query_stored_harness_consent(connection, &harness))
    }

    fn set_stored_harness_consent(
        &self,
        harness: &HarnessId,
        allowed: bool,
    ) -> Result<bool, Self::Error> {
        let harness = harness.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| set_stored_consent_tx(tx, &harness, allowed, now))
    }

    fn revoke_stored_harness_consents(&self, harnesses: &[HarnessId]) -> Result<(), Self::Error> {
        let harnesses = harnesses.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            for harness in &harnesses {
                if !is_stored_harness_allowed_tx(tx, harness)? {
                    continue;
                }
                write_stored_consent_tx(tx, harness, false, now)?;
            }
            Ok(())
        })
    }
}

pub(crate) fn is_stored_harness_allowed_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
) -> Result<bool, StoreError> {
    is_stored_harness_allowed_conn(tx, harness)
}

fn is_stored_harness_allowed_conn(
    connection: &Connection,
    harness: &HarnessId,
) -> Result<bool, StoreError> {
    let raw: Option<i64> = connection
        .query_row(
            "SELECT allowed FROM harness_consent WHERE harness = ?1;",
            params![harness.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "is_stored_harness_allowed",
            source,
        })?;
    Ok(raw == Some(1))
}

fn query_stored_harness_consent(
    connection: &Connection,
    harness: &HarnessId,
) -> Result<Option<StoredHarnessConsent>, StoreError> {
    let raw: Option<(i64, i64)> = connection
        .query_row(
            "SELECT allowed, updated_at FROM harness_consent WHERE harness = ?1;",
            params![harness.as_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_stored_harness_consent",
            source,
        })?;
    Ok(raw.map(|(allowed, updated_at)| StoredHarnessConsent {
        harness: harness.clone(),
        allowed: allowed == 1,
        updated_at,
    }))
}

fn query_stored_harness_consents(
    connection: &Connection,
) -> Result<Vec<StoredHarnessConsent>, StoreError> {
    let mut stmt = connection
        .prepare("SELECT harness, allowed, updated_at FROM harness_consent ORDER BY harness ASC;")
        .map_err(|source| StoreError::Query {
            operation: "prepare list_stored_harness_consents",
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
            operation: "list_stored_harness_consents",
            source,
        })?;

    let mut records = Vec::new();
    for row in rows {
        let (raw_harness, allowed, updated_at) = row.map_err(|source| StoreError::Query {
            operation: "read harness_consent row",
            source,
        })?;
        let harness = HarnessId::from_str(&raw_harness).map_err(StoredValueError::HarnessId)?;
        records.push(StoredHarnessConsent {
            harness,
            allowed: allowed == 1,
            updated_at,
        });
    }
    Ok(records)
}

fn set_stored_consent_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
    allowed: bool,
    now: i64,
) -> Result<bool, StoreError> {
    let previously_allowed = is_stored_harness_allowed_tx(tx, harness)?;
    if previously_allowed == allowed {
        return Ok(false);
    }
    write_stored_consent_tx(tx, harness, allowed, now)?;
    Ok(allowed)
}

fn write_stored_consent_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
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
            operation: "set_stored_harness_consent",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "set_stored_harness_consent",
            expected: 1,
            actual: affected,
        });
    }
    if !allowed {
        let deleted_models = tx
            .execute(
                "DELETE FROM manager_catalog_models WHERE harness = ?1;",
                params![harness.as_str()],
            )
            .map_err(|source| StoreError::Query {
                operation: "prune revoked harness catalog models",
                source,
            })?;
        let deleted_commands = tx
            .execute(
                "DELETE FROM manager_catalog_commands WHERE harness = ?1;",
                params![harness.as_str()],
            )
            .map_err(|source| StoreError::Query {
                operation: "prune revoked harness catalog commands",
                source,
            })?;
        let deleted_aliases = tx
            .execute(
                "DELETE FROM harness_model_aliases WHERE harness = ?1;",
                params![harness.as_str()],
            )
            .map_err(|source| StoreError::Query {
                operation: "prune revoked harness model aliases",
                source,
            })?;
        debug!(
            harness = harness.as_str(),
            deleted_models,
            deleted_commands,
            deleted_aliases,
            "pruned cached catalog models, commands, and aliases for revoked harness"
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt::{self, Write as _};
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::harness_consent::HarnessConsentStore;
    use beamshift_core::ledger::{LedgerStore, ReasoningEffort};
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::store::{Database, SchemaVersion};
    use beamshift_core::{HarnessId, InvalidHarnessId};
    use rusqlite::{Connection, params};

    use crate::{
        SqliteStore, StoreError, apply_migrations, configure_connection, migrations::MIGRATIONS,
    };

    #[derive(Debug)]
    enum ConsentTestError {
        Io(std::io::Error),
        Fmt(fmt::Error),
        Sqlite(rusqlite::Error),
        Store(StoreError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for ConsentTestError {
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

    impl Error for ConsentTestError {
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

    impl From<std::io::Error> for ConsentTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<fmt::Error> for ConsentTestError {
        fn from(err: fmt::Error) -> Self {
            Self::Fmt(err)
        }
    }

    impl From<rusqlite::Error> for ConsentTestError {
        fn from(err: rusqlite::Error) -> Self {
            Self::Sqlite(err)
        }
    }

    impl From<StoreError> for ConsentTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<InvalidHarnessId> for ConsentTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, ConsentTestError> {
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
                    "failed to clean up store test temp directory"
                );
            }
        }
    }

    fn sample_model(harness: &HarnessId, id: &str) -> CatalogModel {
        CatalogModel {
            harness: harness.clone(),
            id: id.to_owned(),
            name: id.to_owned(),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium],
        }
    }

    #[test]
    fn stored_consent_round_trip_persists_and_prunes_revoked_models() -> Result<(), ConsentTestError>
    {
        let dir = TempDirGuard::new("beamshift-consent-roundtrip")?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let codex = HarnessId::parse("codex")?;

        {
            let store = SqliteStore::open(&dir.path)?;
            assert!(store.list_stored_harness_consents()?.is_empty());
            assert_eq!(store.get_stored_harness_consent(&cc)?, None);

            assert!(store.set_stored_harness_consent(&cc, true)?);
            assert!(!store.set_stored_harness_consent(&cc, true)?);
            assert!(store.set_stored_harness_consent(&codex, true)?);

            assert!(store.replace_harness_models_if_allowed(
                &pi,
                CatalogWriteGate::Unconditional,
                &[sample_model(&pi, "pi-model")],
            )?);
            assert!(store.replace_harness_models_if_allowed(
                &cc,
                CatalogWriteGate::RequireStoredConsent,
                &[sample_model(&cc, "cc-model")],
            )?);
            assert!(!store.replace_harness_models_if_allowed(
                &agy,
                CatalogWriteGate::RequireStoredConsent,
                &[sample_model(&agy, "agy-model")],
            )?);
            assert!(store.replace_harness_models_if_allowed(
                &codex,
                CatalogWriteGate::RequireStoredConsent,
                &[sample_model(&codex, "codex-model")],
            )?);
        }

        let reopened = SqliteStore::open(&dir.path)?;
        assert!(
            reopened
                .get_stored_harness_consent(&cc)?
                .is_some_and(|row| row.allowed)
        );
        assert!(
            reopened
                .get_stored_harness_consent(&codex)?
                .is_some_and(|row| row.allowed)
        );
        assert_eq!(reopened.get_stored_harness_consent(&agy)?, None);
        assert_eq!(reopened.list_catalog_models()?.len(), 3);

        assert!(!reopened.set_stored_harness_consent(&cc, false)?);
        let cc_after = reopened.get_stored_harness_consent(&cc)?;
        assert!(cc_after.is_some_and(|row| !row.allowed));
        assert!(!reopened.set_stored_harness_consent(&cc, false)?);
        assert!(!reopened.set_stored_harness_consent(&agy, false)?);
        assert_eq!(reopened.get_stored_harness_consent(&agy)?, None);

        reopened.revoke_stored_harness_consents(&[cc.clone(), agy.clone(), codex.clone()])?;
        assert!(
            reopened
                .get_stored_harness_consent(&codex)?
                .is_some_and(|row| !row.allowed)
        );
        let remaining = reopened.list_catalog_models()?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].harness, pi);
        Ok(())
    }

    fn seed_v23_database(db_path: &std::path::Path) -> Result<(), ConsentTestError> {
        let mut connection = Connection::open(db_path)?;
        configure_connection(&connection)?;
        let pre_v24: Vec<_> = MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.version < SchemaVersion::new(24))
            .collect();
        apply_migrations(
            &mut connection,
            &pre_v24,
            &crate::build_permission_registry()?,
        )?;

        assert_eq!(
            connection.execute(
                "INSERT INTO projects (id, name, root_path, source_kind, created_at, updated_at)
                 VALUES ('proj-1', 'Demo', '/tmp/demo', 'local', 100, 100);",
                [],
            )?,
            1
        );
        assert_eq!(
            connection.execute(
                "INSERT INTO conversations (id, project_id, inherited_block_count, last_processed_block_id, created_at)
                 VALUES (1, 'proj-1', 0, 0, 100);",
                [],
            )?,
            1
        );
        assert_eq!(
            connection.execute(
                "INSERT INTO manager_catalog_models
                    (harness, model_id, name, context, default_effort, sort_order, updated_at)
                 VALUES ('cc', 'claude-sonnet', 'Sonnet', '200K', 'high', 0, 100);",
                [],
            )?,
            1
        );
        assert_eq!(
            connection.execute(
                "INSERT INTO manager_catalog_model_efforts (harness, model_id, effort, sort_order)
                 VALUES ('cc', 'claude-sonnet', 'high', 0);",
                [],
            )?,
            1
        );
        assert_eq!(
            connection.execute(
                "INSERT INTO manager_sessions (conversation_id, harness, harness_session_id, vm_id, updated_at)
                 VALUES (1, 'cc', 'sess-cc', 'vm-1', 100);",
                [],
            )?,
            1
        );
        assert_eq!(
            connection.execute(
                "INSERT INTO harness_consent (harness, allowed, updated_at)
                 VALUES ('cc', 1, 100);",
                [],
            )?,
            1
        );
        assert!(
            connection
                .execute(
                    "INSERT INTO harness_consent (harness, allowed, updated_at)
                     VALUES ('codex', 1, 100);",
                    params![],
                )
                .is_err()
        );
        Ok(())
    }

    #[test]
    fn migration_v24_preserves_existing_rows_and_accepts_open_harness_ids()
    -> Result<(), ConsentTestError> {
        let dir = TempDirGuard::new("beamshift-migration-v24")?;
        seed_v23_database(&dir.path.join("state.db"))?;

        let store = SqliteStore::open(&dir.path)?;
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(65));

        let cc = HarnessId::parse("cc")?;
        let codex = HarnessId::parse("codex")?;

        let existing_models = store.list_catalog_models()?;
        assert_eq!(existing_models.len(), 1);
        assert_eq!(existing_models[0].harness, cc);
        assert_eq!(existing_models[0].id, "claude-sonnet");
        assert_eq!(
            existing_models[0].supported_efforts,
            vec![ReasoningEffort::High]
        );
        let existing_session =
            store.get_manager_session(beamshift_core::ledger::ConversationId::new(1))?;
        assert!(existing_session.is_some_and(|session| {
            session.harness == cc
                && session
                    .harness_session_id
                    .as_ref()
                    .is_some_and(|id| id.as_str() == "sess-cc")
        }));
        assert!(
            store
                .get_stored_harness_consent(&cc)?
                .is_some_and(|row| row.allowed && row.updated_at == 100)
        );

        assert!(store.set_stored_harness_consent(&codex, true)?);
        assert!(store.replace_harness_models_if_allowed(
            &codex,
            CatalogWriteGate::RequireStoredConsent,
            &[sample_model(&codex, "codex-1")],
        )?);
        let project = store.create_project(&NewProject {
            id: ProjectId::new("proj-2"),
            name: String::from("Codex Project"),
            root_path: String::from("/tmp/codex-project"),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        let (conv, _) = store.create_conversation_with_blocks(&project.id, &[])?;
        let codex_session = store.upsert_manager_session(
            conv.id,
            &codex,
            Some(&HarnessSessionId::new("codex-sess-1")),
            None,
        )?;
        assert_eq!(codex_session.harness, codex);

        let all_models = store.list_catalog_models()?;
        assert_eq!(all_models.len(), 2);
        assert!(all_models.iter().any(|model| model.harness == codex));
        Ok(())
    }

    #[test]
    fn consent_revocation_prunes_catalog_commands_and_cascade_cleans_slash_command_tables()
    -> Result<(), ConsentTestError> {
        use beamshift_core::ledger::{BlockPayload, NewBlock};
        use beamshift_core::manager_catalog::SlashCommandDescriptor;

        let dir = TempDirGuard::new("beamshift-consent-commands-cascade")?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let codex = HarnessId::parse("codex")?;

        let store = SqliteStore::open(&dir.path)?;
        assert!(store.set_stored_harness_consent(&cc, true)?);
        assert!(store.set_stored_harness_consent(&codex, true)?);

        let sample_cmd = |name: &str| SlashCommandDescriptor {
            name: name.to_owned(),
            description: format!("Run {name}"),
            argument_hint: None,
        };
        assert!(store.replace_harness_commands_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[sample_cmd("pi-cmd")],
        )?);
        assert!(store.replace_harness_commands_if_allowed(
            &cc,
            CatalogWriteGate::RequireStoredConsent,
            &[sample_cmd("cc-cmd")],
        )?);
        assert!(store.replace_harness_commands_if_allowed(
            &codex,
            CatalogWriteGate::RequireStoredConsent,
            &[sample_cmd("codex-cmd")],
        )?);
        assert_eq!(store.list_catalog_commands()?.len(), 3);

        assert!(!store.set_stored_harness_consent(&cc, false)?);
        assert!(store.list_harness_catalog_commands(&cc)?.is_empty());
        assert_eq!(store.list_catalog_commands()?.len(), 2);

        store.revoke_stored_harness_consents(std::slice::from_ref(&codex))?;
        assert!(store.list_harness_catalog_commands(&codex)?.is_empty());
        let remaining = store.list_catalog_commands()?;
        assert_eq!(remaining.len(), 1);
        assert_eq!(remaining[0].harness, pi);
        assert_eq!(remaining[0].name, "pi-cmd");

        let project = store.create_project(&NewProject {
            id: ProjectId::new("proj-cascade"),
            name: String::from("Cascade Test"),
            root_path: String::from("/tmp/cascade"),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        let (conv, ids) = store.create_conversation_with_blocks(
            &project.id,
            &[
                NewBlock::visible(BlockPayload::SlashCommand {
                    name: String::from("review"),
                    args: String::from("src/lib.rs"),
                    harness: String::from("pi"),
                }),
                NewBlock::visible(BlockPayload::CommandOutput {
                    content: String::from("All clear"),
                    is_error: false,
                }),
            ],
        )?;
        assert_eq!(ids.len(), 2);

        assert!(store.delete_conversation(&project.id, conv.id)?);

        let db = Connection::open(dir.path.join("state.db"))?;
        configure_connection(&db)?;
        let slash_count: i64 =
            db.query_row("SELECT COUNT(*) FROM block_slash_command;", [], |row| {
                row.get(0)
            })?;
        let output_count: i64 =
            db.query_row("SELECT COUNT(*) FROM block_command_output;", [], |row| {
                row.get(0)
            })?;
        assert_eq!(slash_count, 0);
        assert_eq!(output_count, 0);

        assert!(
            db.execute(
                "INSERT INTO manager_catalog_commands (harness, name, description, argument_hint, updated_at)
                 VALUES ('   ', 'review', 'desc', NULL, 100);",
                [],
            )
            .is_err()
        );
        assert!(
            db.execute(
                "INSERT INTO manager_catalog_commands (harness, name, description, argument_hint, updated_at)
                 VALUES ('pi', '   ', 'desc', NULL, 100);",
                [],
            )
            .is_err()
        );
        Ok(())
    }
}
