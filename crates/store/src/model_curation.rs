// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::model_curation::{
    CustomModelEntrySpec, DiscoveredModelOverrideSpec, ModelCurationConfig, ModelCurationEntry,
    ModelCurationSource, ModelCurationStore,
};
use rusqlite::{OptionalExtension, Transaction, params};

use crate::error::{CatalogStoreError, StoredValueError};
use crate::ledger::StoredSpelling;
use crate::{SqliteStore, StoreError, unix_millis_now};

impl ModelCurationStore for SqliteStore {
    type Error = StoreError;

    fn get_model_curation_config(&self) -> Result<ModelCurationConfig, Self::Error> {
        self.transact(query_model_curation_config)
    }

    fn set_model_curation_enforce_allowlist(
        &self,
        enforce_allowlist: bool,
    ) -> Result<ModelCurationConfig, Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let flag = i64::from(enforce_allowlist);
            let affected = tx
                .execute(
                    "INSERT INTO model_curation_settings (id, enforce_allowlist, updated_at)
                     VALUES (1, ?1, ?2)
                     ON CONFLICT(id) DO UPDATE SET
                         enforce_allowlist = excluded.enforce_allowlist,
                         updated_at = excluded.updated_at;",
                    params![flag, now],
                )
                .map_err(|source| StoreError::Query {
                    operation: "set_model_curation_enforce_allowlist",
                    source,
                })?;
            if affected != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "set_model_curation_enforce_allowlist",
                    expected: 1,
                    actual: affected,
                });
            }
            query_model_curation_config(tx)
        })
    }

    fn upsert_discovered_model_override(
        &self,
        spec: &DiscoveredModelOverrideSpec,
    ) -> Result<ModelCurationConfig, Self::Error> {
        let model_id = spec.model_id.trim();
        if model_id.is_empty() {
            return Err(CatalogStoreError::BlankModelId {
                harness: spec.harness.clone(),
            }
            .into());
        }
        let harness = spec.harness.clone();
        let model_id = model_id.to_owned();
        let enabled = spec.enabled;
        let display_name = trim_optional(spec.display_name.as_deref());
        let now = unix_millis_now()?;

        self.transact(move |tx| {
            if enabled.is_none() && display_name.is_none() {
                let deleted = tx
                    .execute(
                        "DELETE FROM model_curation_entries
                         WHERE harness = ?1 AND model_id = ?2 AND source = 'discovered_override';",
                        params![harness.as_str(), model_id.as_str()],
                    )
                    .map_err(|source| StoreError::Query {
                        operation: "clear_discovered_model_override",
                        source,
                    })?;
                tracing::debug!(
                    harness = harness.as_str(),
                    model_id = model_id.as_str(),
                    deleted,
                    "cleared empty discovered model override"
                );
                return query_model_curation_config(tx);
            }
            let affected = tx
                .execute(
                    "INSERT INTO model_curation_entries
                        (harness, model_id, source, enabled, display_name, provider, context, default_effort, updated_at)
                     VALUES (?1, ?2, 'discovered_override', ?3, ?4, NULL, NULL, NULL, ?5)
                     ON CONFLICT(harness, model_id) DO UPDATE SET
                         enabled = excluded.enabled,
                         display_name = excluded.display_name,
                         updated_at = excluded.updated_at;",
                    params![
                        harness.as_str(),
                        model_id.as_str(),
                        enabled.map(i64::from),
                        display_name.as_deref(),
                        now,
                    ],
                )
                .map_err(|source| StoreError::Query {
                    operation: "upsert_discovered_model_override",
                    source,
                })?;
            if affected != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "upsert_discovered_model_override",
                    expected: 1,
                    actual: affected,
                });
            }
            query_model_curation_config(tx)
        })
    }

    fn delete_discovered_model_override(
        &self,
        harness: &HarnessId,
        model_id: &str,
    ) -> Result<bool, Self::Error> {
        let trimmed = model_id.trim();
        if trimmed.is_empty() {
            return Err(CatalogStoreError::BlankModelId {
                harness: harness.clone(),
            }
            .into());
        }
        let harness = harness.clone();
        let model_id = trimmed.to_owned();
        self.transact(move |tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM model_curation_entries
                     WHERE harness = ?1 AND model_id = ?2 AND source = 'discovered_override';",
                    params![harness.as_str(), model_id.as_str()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "delete_discovered_model_override",
                    source,
                })?;
            Ok(deleted > 0)
        })
    }

    fn upsert_custom_model_entry(
        &self,
        spec: &CustomModelEntrySpec,
    ) -> Result<ModelCurationConfig, Self::Error> {
        let model_id = spec.model_id.trim();
        if model_id.is_empty() {
            return Err(CatalogStoreError::BlankModelId {
                harness: spec.harness.clone(),
            }
            .into());
        }
        let deduped_efforts = dedupe_efforts(&spec.supported_efforts);
        if deduped_efforts.is_empty() {
            return Err(CatalogStoreError::EmptySupportedEfforts {
                harness: spec.harness.clone(),
                model_id: model_id.to_owned(),
            }
            .into());
        }
        if !deduped_efforts.contains(&spec.default_effort) {
            return Err(CatalogStoreError::DefaultEffortNotSupported {
                harness: spec.harness.clone(),
                model_id: model_id.to_owned(),
            }
            .into());
        }

        let harness = spec.harness.clone();
        let model_id = model_id.to_owned();
        let enabled = spec.enabled;
        let display_name = trim_optional(spec.display_name.as_deref());
        let provider = trim_optional(spec.provider.as_deref());
        let context = trim_optional(spec.context.as_deref());
        let default_effort = spec.default_effort;
        let now = unix_millis_now()?;

        self.transact(move |tx| {
            upsert_custom_entry_row_tx(
                tx,
                &harness,
                &model_id,
                CustomEntryRowValues {
                    enabled,
                    display_name: display_name.as_deref(),
                    provider: provider.as_deref(),
                    context: context.as_deref(),
                    default_effort,
                    now,
                },
            )?;
            replace_custom_model_efforts_tx(tx, &harness, &model_id, &deduped_efforts)?;
            query_model_curation_config(tx)
        })
    }

    fn delete_custom_model_entry(
        &self,
        harness: &HarnessId,
        model_id: &str,
    ) -> Result<bool, Self::Error> {
        let trimmed = model_id.trim();
        if trimmed.is_empty() {
            return Err(CatalogStoreError::BlankModelId {
                harness: harness.clone(),
            }
            .into());
        }
        let harness = harness.clone();
        let model_id = trimmed.to_owned();
        self.transact(move |tx| {
            let deleted = tx
                .execute(
                    "DELETE FROM model_curation_entries
                     WHERE harness = ?1 AND model_id = ?2 AND source = 'custom';",
                    params![harness.as_str(), model_id.as_str()],
                )
                .map_err(|source| StoreError::Query {
                    operation: "delete_custom_model_entry",
                    source,
                })?;
            Ok(deleted > 0)
        })
    }
}

fn trim_optional(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|trimmed| !trimmed.is_empty())
        .map(str::to_owned)
}

#[derive(Clone, Copy)]
struct CustomEntryRowValues<'a> {
    enabled: bool,
    display_name: Option<&'a str>,
    provider: Option<&'a str>,
    context: Option<&'a str>,
    default_effort: ReasoningEffort,
    now: i64,
}

fn upsert_custom_entry_row_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
    model_id: &str,
    values: CustomEntryRowValues<'_>,
) -> Result<(), StoreError> {
    let affected = tx
        .execute(
            "INSERT INTO model_curation_entries
                (harness, model_id, source, enabled, display_name, provider, context, default_effort, updated_at)
             VALUES (?1, ?2, 'custom', ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(harness, model_id) DO UPDATE SET
                 source = 'custom',
                 enabled = excluded.enabled,
                 display_name = excluded.display_name,
                 provider = excluded.provider,
                 context = excluded.context,
                 default_effort = excluded.default_effort,
                 updated_at = excluded.updated_at;",
            params![
                harness.as_str(),
                model_id,
                i64::from(values.enabled),
                values.display_name,
                values.provider,
                values.context,
                values.default_effort.spelling(),
                values.now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "upsert_custom_model_entry",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "upsert_custom_model_entry",
            expected: 1,
            actual: affected,
        });
    }
    Ok(())
}

fn replace_custom_model_efforts_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
    model_id: &str,
    efforts: &[ReasoningEffort],
) -> Result<(), StoreError> {
    let cleared = tx
        .execute(
            "DELETE FROM model_curation_efforts WHERE harness = ?1 AND model_id = ?2;",
            params![harness.as_str(), model_id],
        )
        .map_err(|source| StoreError::Query {
            operation: "clear_custom_model_efforts",
            source,
        })?;
    tracing::debug!(
        harness = harness.as_str(),
        model_id,
        cleared,
        "cleared prior custom model curation efforts"
    );
    let mut insert_effort = tx
        .prepare(
            "INSERT INTO model_curation_efforts (harness, model_id, effort, sort_order)
             VALUES (?1, ?2, ?3, ?4);",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare_insert_custom_model_effort",
            source,
        })?;
    for (sort_order, effort) in (0_i64..).zip(efforts.iter().copied()) {
        let inserted = insert_effort
            .execute(params![
                harness.as_str(),
                model_id,
                effort.spelling(),
                sort_order,
            ])
            .map_err(|source| StoreError::Query {
                operation: "insert_custom_model_effort",
                source,
            })?;
        if inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert_custom_model_effort",
                expected: 1,
                actual: inserted,
            });
        }
    }
    Ok(())
}

fn dedupe_efforts(efforts: &[ReasoningEffort]) -> Vec<ReasoningEffort> {
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(efforts.len());
    for &effort in efforts {
        if seen.insert(effort) {
            out.push(effort);
        }
    }
    out
}

fn parse_bool_flag(raw: i64) -> Result<bool, StoreError> {
    match raw {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(StoredValueError::ModelCurationFlag { raw: other }.into()),
    }
}

struct RawCurationEntryRow {
    harness: String,
    model_id: String,
    source: String,
    enabled: Option<i64>,
    display_name: Option<String>,
    provider: Option<String>,
    context: Option<String>,
    default_effort: Option<String>,
    updated_at: i64,
}

fn query_model_curation_config(tx: &Transaction<'_>) -> Result<ModelCurationConfig, StoreError> {
    let enforce_allowlist_raw: Option<i64> = tx
        .query_row(
            "SELECT enforce_allowlist FROM model_curation_settings WHERE id = 1;",
            [],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_model_curation_settings",
            source,
        })?;
    let enforce_allowlist = match enforce_allowlist_raw {
        Some(raw) => parse_bool_flag(raw)?,
        None => false,
    };

    let mut efforts_by_key = query_curation_efforts(tx)?;
    let mut stmt = tx
        .prepare(
            "SELECT harness, model_id, source, enabled, display_name, provider, context, default_effort, updated_at
             FROM model_curation_entries
             ORDER BY harness ASC, model_id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare_list_model_curation_entries",
            source,
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok(RawCurationEntryRow {
                harness: row.get(0)?,
                model_id: row.get(1)?,
                source: row.get(2)?,
                enabled: row.get(3)?,
                display_name: row.get(4)?,
                provider: row.get(5)?,
                context: row.get(6)?,
                default_effort: row.get(7)?,
                updated_at: row.get(8)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "list_model_curation_entries",
            source,
        })?;

    let mut entries = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read_model_curation_entry_row",
            source,
        })?;
        let harness = HarnessId::from_str(&raw.harness).map_err(StoredValueError::HarnessId)?;
        let source = ModelCurationSource::from_str(&raw.source)
            .map_err(StoredValueError::ModelCurationSource)?;
        let enabled = raw.enabled.map(parse_bool_flag).transpose()?;
        if source == ModelCurationSource::Custom && enabled.is_none() {
            return Err(StoredValueError::ModelCurationFlag { raw: -1 }.into());
        }
        let default_effort = raw
            .default_effort
            .as_deref()
            .map(ReasoningEffort::parse_stored)
            .transpose()?;
        let supported_efforts = efforts_by_key
            .remove(&(harness.clone(), raw.model_id.clone()))
            .unwrap_or_default();
        entries.push(ModelCurationEntry {
            harness,
            model_id: raw.model_id,
            source,
            enabled,
            display_name: raw.display_name,
            provider: raw.provider,
            context: raw.context,
            default_effort,
            supported_efforts,
            updated_at: raw.updated_at,
        });
    }

    Ok(ModelCurationConfig {
        enforce_allowlist,
        entries,
    })
}

fn query_curation_efforts(
    tx: &Transaction<'_>,
) -> Result<HashMap<(HarnessId, String), Vec<ReasoningEffort>>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT harness, model_id, effort
             FROM model_curation_efforts
             ORDER BY harness ASC, model_id ASC, sort_order ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare_list_model_curation_efforts",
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
            operation: "list_model_curation_efforts",
            source,
        })?;

    let mut grouped: HashMap<(HarnessId, String), Vec<ReasoningEffort>> = HashMap::new();
    for row in rows {
        let (raw_harness, model_id, raw_effort) = row.map_err(|source| StoreError::Query {
            operation: "read_model_curation_effort_row",
            source,
        })?;
        let harness = HarnessId::from_str(&raw_harness).map_err(StoredValueError::HarnessId)?;
        let effort = ReasoningEffort::parse_stored(&raw_effort)?;
        grouped.entry((harness, model_id)).or_default().push(effort);
    }
    Ok(grouped)
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt::Write as _;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::HarnessId;
    use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::model_curation::{
        CustomModelEntrySpec, DiscoveredModelOverrideSpec, ModelCurationSource, ModelCurationStore,
    };
    use beamshift_core::store::{Database, SchemaVersion};
    use rusqlite::Connection;

    use crate::{
        CatalogStoreError, SqliteStore, StoreError, apply_migrations, configure_connection,
        migrations::MIGRATIONS,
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
                    "failed to clean up model curation test temp directory"
                );
            }
        }
    }

    #[test]
    fn migration_v49_upgrades_v48_database_and_creates_strict_tables() -> Result<(), Box<dyn Error>>
    {
        let dir = TempDirGuard::new("beamshift-migration-v49")?;
        let db_path = dir.path.join("state.db");
        {
            let mut connection = Connection::open(&db_path)?;
            configure_connection(&connection)?;
            let pre_v49: Vec<_> = MIGRATIONS
                .iter()
                .copied()
                .filter(|migration| migration.version < SchemaVersion::new(49))
                .collect();
            apply_migrations(
                &mut connection,
                &pre_v49,
                &crate::build_permission_registry()?,
            )?;
        }

        let store = SqliteStore::open(&dir.path)?;
        assert_eq!(store.status()?.schema_version, SchemaVersion::new(53));
        let config = store.get_model_curation_config()?;
        assert!(!config.enforce_allowlist);
        assert_eq!(
            config.entries,
            [] as [beamshift_core::model_curation::ModelCurationEntry; 0]
        );
        drop(store);

        let db = Connection::open(&db_path)?;
        configure_connection(&db)?;
        for invalid_sql in [
            "INSERT INTO model_curation_settings (id, enforce_allowlist, updated_at) VALUES (2, 1, 100);",
            "INSERT INTO model_curation_settings (id, enforce_allowlist, updated_at) VALUES (1, 2, 100);",
            "INSERT INTO model_curation_entries (harness, model_id, source, enabled, updated_at) VALUES ('   ', 'm', 'custom', 1, 100);",
            "INSERT INTO model_curation_entries (harness, model_id, source, enabled, updated_at) VALUES ('pi', 'm', 'invalid', 1, 100);",
            "INSERT INTO model_curation_entries (harness, model_id, source, enabled, default_effort, updated_at) VALUES ('pi', 'm', 'custom', 1, 'ultra', 100);",
            "INSERT INTO model_curation_entries (harness, model_id, source, enabled, updated_at) VALUES ('pi', 'm', 'custom', NULL, 100);",
            "INSERT INTO model_curation_entries (harness, model_id, source, enabled, updated_at) VALUES ('pi', 'm', 'discovered_override', 2, 100);",
        ] {
            assert!(
                db.execute(invalid_sql, []).is_err(),
                "expected constraint failure for {invalid_sql}"
            );
        }
        Ok(())
    }

    #[test]
    fn crud_round_trip_preserves_effort_order_and_cascades_delete() -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-model-curation-crud")?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;

        {
            let store = SqliteStore::open(&dir.path)?;
            let updated_policy = store.set_model_curation_enforce_allowlist(true)?;
            assert!(updated_policy.enforce_allowlist);

            let after_override =
                store.upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
                    harness: cc.clone(),
                    model_id: String::from("  claude-opus-4-6  "),
                    enabled: Some(false),
                    display_name: Some(String::from("  Opus 4.6  ")),
                })?;
            assert_eq!(after_override.entries.len(), 1);
            assert_eq!(after_override.entries[0].model_id, "claude-opus-4-6");
            assert_eq!(
                after_override.entries[0].source,
                ModelCurationSource::DiscoveredOverride
            );
            assert_eq!(after_override.entries[0].enabled, Some(false));
            assert_eq!(
                after_override.entries[0].display_name.as_deref(),
                Some("Opus 4.6")
            );

            let after_custom = store.upsert_custom_model_entry(&CustomModelEntrySpec {
                harness: pi.clone(),
                model_id: String::from("  openrouter/deepseek/r2  "),
                enabled: true,
                display_name: Some(String::from("  DeepSeek R2  ")),
                provider: Some(String::from(" openrouter ")),
                context: Some(String::from(" 1M ")),
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![
                    ReasoningEffort::XHigh,
                    ReasoningEffort::Low,
                    ReasoningEffort::High,
                    ReasoningEffort::Low,
                ],
            })?;
            assert_eq!(after_custom.entries.len(), 2);
            let custom = after_custom
                .find_entry(&pi, "openrouter/deepseek/r2")
                .ok_or("missing custom model entry")?;
            assert_eq!(custom.source, ModelCurationSource::Custom);
            assert_eq!(custom.enabled, Some(true));
            assert_eq!(custom.display_name.as_deref(), Some("DeepSeek R2"));
            assert_eq!(custom.provider.as_deref(), Some("openrouter"));
            assert_eq!(custom.context.as_deref(), Some("1M"));
            assert_eq!(custom.default_effort, Some(ReasoningEffort::High));
            assert_eq!(
                custom.supported_efforts,
                vec![
                    ReasoningEffort::XHigh,
                    ReasoningEffort::Low,
                    ReasoningEffort::High
                ]
            );

            let invalid_default = store.upsert_custom_model_entry(&CustomModelEntrySpec {
                harness: pi.clone(),
                model_id: String::from("bad/default"),
                enabled: true,
                display_name: None,
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Maximum,
                supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
            });
            assert!(matches!(
                invalid_default,
                Err(StoreError::Catalog(
                    CatalogStoreError::DefaultEffortNotSupported { .. }
                ))
            ));
        }

        let reopened = SqliteStore::open(&dir.path)?;
        let config = reopened.get_model_curation_config()?;
        assert!(config.enforce_allowlist);
        assert_eq!(config.entries.len(), 2);

        assert!(!reopened.delete_custom_model_entry(&cc, "claude-opus-4-6")?);
        assert!(!reopened.delete_discovered_model_override(&pi, "openrouter/deepseek/r2")?);
        assert!(reopened.delete_custom_model_entry(&pi, "openrouter/deepseek/r2")?);
        assert!(!reopened.delete_custom_model_entry(&pi, "openrouter/deepseek/r2")?);

        let after_delete = reopened.get_model_curation_config()?;
        assert_eq!(after_delete.entries.len(), 1);
        assert!(after_delete.find_entry(&cc, "claude-opus-4-6").is_some());
        assert!(reopened.delete_discovered_model_override(&cc, "claude-opus-4-6")?);
        assert!(!reopened.delete_discovered_model_override(&cc, "claude-opus-4-6")?);
        assert_eq!(
            reopened.get_model_curation_config()?.entries,
            [] as [beamshift_core::model_curation::ModelCurationEntry; 0]
        );
        drop(reopened);

        let db = Connection::open(dir.path.join("state.db"))?;
        let orphan_efforts: i64 =
            db.query_row("SELECT COUNT(*) FROM model_curation_efforts;", [], |row| {
                row.get(0)
            })?;
        assert_eq!(orphan_efforts, 0);
        Ok(())
    }

    #[test]
    fn discovered_override_rename_only_and_auto_clear() -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-model-curation-rename-only")?;
        let cc = HarnessId::parse("cc")?;
        let store = SqliteStore::open(&dir.path)?;

        let rename_only = store.upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
            harness: cc.clone(),
            model_id: String::from("claude-sonnet-4-6"),
            enabled: None,
            display_name: Some(String::from("Sonnet Alias")),
        })?;
        let sonnet = rename_only
            .find_entry(&cc, "claude-sonnet-4-6")
            .ok_or("missing rename-only override")?;
        assert_eq!(sonnet.enabled, None);
        assert_eq!(sonnet.display_name.as_deref(), Some("Sonnet Alias"));

        let after_auto_clear =
            store.upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
                harness: cc.clone(),
                model_id: String::from("claude-sonnet-4-6"),
                enabled: None,
                display_name: None,
            })?;
        assert!(
            after_auto_clear
                .find_entry(&cc, "claude-sonnet-4-6")
                .is_none()
        );
        Ok(())
    }

    #[test]
    fn model_curation_writes_emit_catalog_change_topic() -> Result<(), Box<dyn Error>> {
        let dir = TempDirGuard::new("beamshift-model-curation-topic")?;
        let store = SqliteStore::open(&dir.path)?;
        let consumer = store.change_log().consumer();
        let pi = HarnessId::parse("pi")?;

        let updated_policy = store.set_model_curation_enforce_allowlist(true)?;
        assert!(updated_policy.enforce_allowlist);
        let policy_changes = consumer.drain();
        assert_eq!(
            store.resolve_table_change_signals(policy_changes)?,
            vec![ChangeSignal::scoped(
                ChangeTopic::Catalog,
                ChangeScope::Catalog
            )]
        );

        let updated_custom = store.upsert_custom_model_entry(&CustomModelEntrySpec {
            harness: pi.clone(),
            model_id: String::from("openai/gpt-5"),
            enabled: true,
            display_name: Some(String::from("GPT-5")),
            provider: Some(String::from("openai")),
            context: Some(String::from("400K")),
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
        })?;
        assert!(updated_custom.find_entry(&pi, "openai/gpt-5").is_some());
        let custom_changes = consumer.drain();
        assert_ne!(custom_changes, [] as [crate::change_feed::TableChange; 0]);
        assert!(
            custom_changes
                .iter()
                .all(|change| change.topic() == Some(ChangeTopic::Catalog))
        );
        assert_eq!(
            store.resolve_table_change_signals(custom_changes)?,
            vec![ChangeSignal::scoped(
                ChangeTopic::Catalog,
                ChangeScope::Catalog
            )]
        );

        assert!(store.delete_custom_model_entry(&pi, "openai/gpt-5")?);
        let delete_changes = consumer.drain();
        assert_eq!(
            store.resolve_table_change_signals(delete_changes)?,
            vec![ChangeSignal::scoped(
                ChangeTopic::Catalog,
                ChangeScope::Catalog
            )]
        );
        Ok(())
    }
}
