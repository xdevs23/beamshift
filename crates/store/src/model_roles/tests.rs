// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::PathBuf;

use beamshift_core::HarnessId;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::model_roles::{
    ModelRole, ModelRoleValidationError, ModelRolesStore, RoleModelEntry,
};
use beamshift_core::store::{Database, SchemaVersion};
use rusqlite::{Connection, params};

use crate::{
    SqliteStore, StoreError, apply_migrations, configure_connection, migrations::MIGRATIONS,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let mut bytes = [0_u8; 8];
        getrandom::fill(&mut bytes)
            .map_err(|err| std::io::Error::other(format!("getrandom failed: {err}")))?;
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
            tracing::debug!(
                path = %self.path.display(),
                %err,
                "failed to clean up model roles test temp directory"
            );
        }
    }
}

#[test]
fn migration_v54_migrates_existing_title_generation_override_and_enforces_constraints()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-migration-v54")?;
    let db_path = dir.path.join("state.db");
    {
        let mut connection = Connection::open(&db_path)?;
        configure_connection(&connection)?;
        let pre_v54: Vec<_> = MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.version < SchemaVersion::new(54))
            .collect();
        apply_migrations(
            &mut connection,
            &pre_v54,
            &crate::build_permission_registry()?,
        )?;
        let inserted_model = connection.execute(
            "INSERT INTO manager_catalog_models (harness, model_id, name, provider, context, default_effort, sort_order, updated_at)
             VALUES ('harness-a', 'fast-model', 'Fast Model', NULL, NULL, 'medium', 0, 100);",
            [],
        )?;
        assert_eq!(inserted_model, 1);
        let inserted_efforts = connection.execute(
            "INSERT INTO manager_catalog_model_efforts (harness, model_id, effort, sort_order)
             VALUES ('harness-a', 'fast-model', 'high', 0), ('harness-a', 'fast-model', 'low', 1);",
            [],
        )?;
        assert_eq!(inserted_efforts, 2);
        let inserted_override = connection.execute(
            "INSERT INTO title_generation_settings (id, harness, model, updated_at)
             VALUES (1, ' harness-a ', ' fast-model ', 1234);",
            [],
        )?;
        assert_eq!(inserted_override, 1);
    }

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(63));

    let harness_a = HarnessId::parse("harness-a")?;
    let migrated = store.get_model_role_default(ModelRole::TitleGeneration)?;
    assert_eq!(
        migrated,
        Some(vec![
            RoleModelEntry::Specific {
                harness: harness_a,
                model_id: String::from("fast-model"),
                reasoning_effort: ReasoningEffort::Low,
            },
            RoleModelEntry::SameAsConversation,
        ])
    );
    drop(store);

    let db = Connection::open(&db_path)?;
    configure_connection(&db)?;
    for invalid_sql in [
        "INSERT INTO model_role_defaults VALUES ('unknown', 0, 'same_as_conversation', NULL, NULL, NULL, 100);",
        "INSERT INTO model_role_defaults VALUES ('session_orchestrator', 0, 'same_as_conversation', NULL, NULL, NULL, 100);",
        "INSERT INTO model_role_defaults VALUES ('implementer', 0, 'same_as_conversation', 'harness-a', 'm', 'high', 100);",
        "INSERT INTO model_role_defaults VALUES ('implementer', 0, 'specific', 'harness-a', NULL, 'high', 100);",
        "INSERT INTO model_role_defaults VALUES ('implementer', 0, 'specific', 'harness-a', 'm', 'invalid', 100);",
        "INSERT INTO model_role_defaults VALUES ('title_generation', 2, 'same_as_conversation', NULL, NULL, NULL, 100);",
        "INSERT INTO model_role_defaults VALUES ('title_generation', 2, 'specific', 'harness-a', 'fast-model', 'high', 100);",
    ] {
        assert!(
            db.execute(invalid_sql, []).is_err(),
            "expected constraint failure for {invalid_sql}"
        );
    }

    let legacy_row_preserved: i64 = db.query_row(
        "SELECT COUNT(*) FROM title_generation_settings WHERE id = 1 AND trim(harness) = ?1;",
        params!["harness-a"],
        |row| row.get(0),
    )?;
    assert_eq!(legacy_row_preserved, 1);
    Ok(())
}

#[test]
fn crud_round_trip_preserves_order_validates_and_emits_catalog_topic() -> Result<(), Box<dyn Error>>
{
    let dir = TempDirGuard::new("beamshift-model-roles-crud")?;
    let harness_a = HarnessId::parse("harness-a")?;
    let harness_b = HarnessId::parse("harness-b")?;
    let harness_c = HarnessId::parse("harness-c")?;

    {
        let store = SqliteStore::open(&dir.path)?;
        assert!(store.list_model_role_defaults()?.is_empty());

        let empty_err = store.set_model_role_default(ModelRole::CodeReviewer, &[]);
        assert!(matches!(
            empty_err,
            Err(StoreError::ModelRoleValidation(
                ModelRoleValidationError::EmptyEntries {
                    role: ModelRole::CodeReviewer
                }
            ))
        ));

        let orch_same = store.set_model_role_default(
            ModelRole::SessionOrchestrator,
            &[RoleModelEntry::SameAsConversation],
        );
        assert!(matches!(
            orch_same,
            Err(StoreError::ModelRoleValidation(
                ModelRoleValidationError::SameAsConversationDisallowed {
                    role: ModelRole::SessionOrchestrator
                }
            ))
        ));

        let consumer = store.change_log().consumer();
        let reviewer_chain = vec![
            RoleModelEntry::Specific {
                harness: harness_a.clone(),
                model_id: String::from("model-alpha"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::Specific {
                harness: harness_b.clone(),
                model_id: String::from("model-beta"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::SameAsConversation,
        ];
        store.set_model_role_default(ModelRole::CodeReviewer, &reviewer_chain)?;

        let changes = consumer.drain();
        assert!(!changes.is_empty());
        assert!(
            changes
                .iter()
                .all(|change| change.topic() == Some(ChangeTopic::Catalog))
        );
        assert_eq!(
            store.resolve_table_change_signals(changes)?,
            vec![ChangeSignal::scoped(
                ChangeTopic::Catalog,
                ChangeScope::Catalog
            )]
        );

        let copywriter_chain = vec![
            RoleModelEntry::Specific {
                harness: harness_b.clone(),
                model_id: String::from("model-beta"),
                reasoning_effort: ReasoningEffort::Medium,
            },
            RoleModelEntry::Specific {
                harness: harness_c,
                model_id: String::from("model-gamma"),
                reasoning_effort: ReasoningEffort::Medium,
            },
        ];
        store.set_model_role_default(ModelRole::Copywriter, &copywriter_chain)?;
    }

    let reopened = SqliteStore::open(&dir.path)?;
    let listed = reopened.list_model_role_defaults()?;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].role, ModelRole::CodeReviewer);
    assert_eq!(listed[1].role, ModelRole::Copywriter);
    assert_eq!(
        reopened.get_model_role_default(ModelRole::CodeReviewer)?,
        Some(vec![
            RoleModelEntry::Specific {
                harness: harness_a,
                model_id: String::from("model-alpha"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::Specific {
                harness: harness_b,
                model_id: String::from("model-beta"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::SameAsConversation,
        ])
    );
    Ok(())
}

#[test]
fn migration_v58_preserves_existing_roles_and_supports_security_role_constraints()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-migration-v58")?;
    let db_path = dir.path.join("state.db");
    {
        let mut connection = Connection::open(&db_path)?;
        configure_connection(&connection)?;
        let pre_v58: Vec<_> = MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.version < SchemaVersion::new(58))
            .collect();
        apply_migrations(
            &mut connection,
            &pre_v58,
            &crate::build_permission_registry()?,
        )?;
        let inserted = connection.execute(
            "INSERT INTO model_role_defaults (role, sort_order, entry_kind, harness, model_id, reasoning_effort, updated_at)
             VALUES ('code_reviewer', 0, 'specific', 'harness-a', 'review-model', 'high', 100);",
            [],
        )?;
        assert_eq!(inserted, 1);
    }

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(63));

    let harness_a = HarnessId::parse("harness-a")?;
    let harness_b = HarnessId::parse("harness-b")?;
    assert_eq!(
        store.get_model_role_default(ModelRole::CodeReviewer)?,
        Some(vec![RoleModelEntry::Specific {
            harness: harness_a.clone(),
            model_id: String::from("review-model"),
            reasoning_effort: ReasoningEffort::High,
        }])
    );

    let security_chain = vec![
        RoleModelEntry::Specific {
            harness: harness_a.clone(),
            model_id: String::from("sec-primary"),
            reasoning_effort: ReasoningEffort::High,
        },
        RoleModelEntry::Specific {
            harness: harness_b.clone(),
            model_id: String::from("sec-backup"),
            reasoning_effort: ReasoningEffort::Medium,
        },
        RoleModelEntry::SameAsConversation,
    ];
    store.set_model_role_default(ModelRole::Security, &security_chain)?;
    assert_eq!(
        store.get_model_role_default(ModelRole::Security)?,
        Some(security_chain)
    );

    let listed = store.list_model_role_defaults()?;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].role, ModelRole::CodeReviewer);
    assert_eq!(listed[1].role, ModelRole::Security);
    drop(store);

    let db = Connection::open(&db_path)?;
    configure_connection(&db)?;
    for invalid_sql in [
        "INSERT INTO model_role_defaults VALUES ('security', 3, 'same_as_conversation', NULL, NULL, NULL, 200);",
        "INSERT INTO model_role_defaults VALUES ('security', 3, 'specific', 'harness-a', 'sec-primary', 'low', 200);",
        "INSERT INTO model_role_defaults VALUES ('security', 3, 'same_as_conversation', 'harness-a', 'm', 'high', 200);",
    ] {
        assert!(
            db.execute(invalid_sql, []).is_err(),
            "expected constraint failure for {invalid_sql}"
        );
    }
    Ok(())
}

#[test]
fn migration_v63_upgrades_from_v62_and_supports_low_level_engineering_role_and_invocations()
-> Result<(), Box<dyn Error>> {
    let dir = TempDirGuard::new("beamshift-migration-v63")?;
    let db_path = dir.path.join("state.db");
    {
        let mut connection = Connection::open(&db_path)?;
        configure_connection(&connection)?;
        let pre_v63: Vec<_> = MIGRATIONS
            .iter()
            .copied()
            .filter(|migration| migration.version < SchemaVersion::new(63))
            .collect();
        apply_migrations(
            &mut connection,
            &pre_v63,
            &crate::build_permission_registry()?,
        )?;
        let inserted = connection.execute(
            "INSERT INTO model_role_defaults (role, sort_order, entry_kind, harness, model_id, reasoning_effort, updated_at)
             VALUES ('security', 0, 'specific', 'harness-a', 'sec-model', 'high', 100);",
            [],
        )?;
        assert_eq!(inserted, 1);
    }

    let store = SqliteStore::open(&dir.path)?;
    assert_eq!(store.status()?.schema_version, SchemaVersion::new(63));
    assert_eq!(
        store.get_model_role_default(ModelRole::LowLevelEngineering)?,
        None
    );

    let harness_a = HarnessId::parse("harness-a")?;
    let harness_b = HarnessId::parse("harness-b")?;
    assert_eq!(
        store.get_model_role_default(ModelRole::Security)?,
        Some(vec![RoleModelEntry::Specific {
            harness: harness_a.clone(),
            model_id: String::from("sec-model"),
            reasoning_effort: ReasoningEffort::High,
        }])
    );

    store.set_model_role_default(
        ModelRole::LowLevelEngineering,
        &[RoleModelEntry::SameAsConversation],
    )?;
    assert_eq!(
        store.get_model_role_default(ModelRole::LowLevelEngineering)?,
        Some(vec![RoleModelEntry::SameAsConversation])
    );

    let low_level_chain = vec![
        RoleModelEntry::Specific {
            harness: harness_a,
            model_id: String::from("systems-primary"),
            reasoning_effort: ReasoningEffort::High,
        },
        RoleModelEntry::Specific {
            harness: harness_b,
            model_id: String::from("systems-backup"),
            reasoning_effort: ReasoningEffort::Medium,
        },
        RoleModelEntry::SameAsConversation,
    ];
    store.set_model_role_default(ModelRole::LowLevelEngineering, &low_level_chain)?;
    assert_eq!(
        store.get_model_role_default(ModelRole::LowLevelEngineering)?,
        Some(low_level_chain)
    );

    let listed = store.list_model_role_defaults()?;
    assert_eq!(listed.len(), 2);
    assert_eq!(listed[0].role, ModelRole::LowLevelEngineering);
    assert_eq!(listed[1].role, ModelRole::Security);
    drop(store);

    let db = Connection::open(&db_path)?;
    configure_connection(&db)?;
    for invalid_sql in [
        "INSERT INTO model_role_defaults VALUES ('low_level_engineering', 3, 'same_as_conversation', NULL, NULL, NULL, 200);",
        "INSERT INTO model_role_defaults VALUES ('low_level_engineering', 3, 'specific', 'harness-a', 'systems-primary', 'low', 200);",
        "INSERT INTO model_role_defaults VALUES ('low_level_engineering', 3, 'same_as_conversation', 'harness-a', 'm', 'high', 200);",
    ] {
        assert!(
            db.execute(invalid_sql, []).is_err(),
            "expected constraint failure for {invalid_sql}"
        );
    }
    Ok(())
}
