// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};

use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::{CatalogModel, ManagerCatalogStore};
use rusqlite::{Connection, Transaction, params};
use tracing::debug;

use crate::ledger::StoredSpelling;
use crate::{SqliteStore, StoreError, unix_millis_now};

impl ManagerCatalogStore for SqliteStore {
    type Error = StoreError;

    fn list_catalog_models(&self) -> Result<Vec<CatalogModel>, Self::Error> {
        self.with_connection(|connection| query_catalog_models(connection))
    }

    fn replace_harness_models(
        &self,
        harness: &str,
        models: &[CatalogModel],
    ) -> Result<(), Self::Error> {
        let harness = harness.to_owned();
        let models = models.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| replace_harness_models_tx(tx, &harness, &models, now))
    }
}

struct RawCatalogModelRow {
    harness: String,
    id: String,
    name: String,
    context: Option<String>,
    default_effort: String,
}

fn query_catalog_models(connection: &Connection) -> Result<Vec<CatalogModel>, StoreError> {
    let mut efforts = query_model_efforts(connection)?;
    let mut stmt = connection
        .prepare(
            "SELECT harness, model_id, name, context, default_effort
             FROM manager_catalog_models
             ORDER BY harness ASC, sort_order ASC, model_id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_catalog_models",
            source,
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok(RawCatalogModelRow {
                harness: row.get(0)?,
                id: row.get(1)?,
                name: row.get(2)?,
                context: row.get(3)?,
                default_effort: row.get(4)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "list_catalog_models",
            source,
        })?;

    let mut models = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read catalog model row",
            source,
        })?;
        let default_effort = ReasoningEffort::parse_stored(&raw.default_effort)?;
        let supported_efforts = efforts
            .remove(&(raw.harness.clone(), raw.id.clone()))
            .unwrap_or_default();
        models.push(CatalogModel {
            harness: raw.harness,
            id: raw.id,
            name: raw.name,
            context: raw.context,
            default_effort,
            supported_efforts,
        });
    }
    Ok(models)
}

fn query_model_efforts(
    connection: &Connection,
) -> Result<HashMap<(String, String), Vec<ReasoningEffort>>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT harness, model_id, effort
             FROM manager_catalog_model_efforts
             ORDER BY harness ASC, model_id ASC, sort_order ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_catalog_model_efforts",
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
            operation: "list_catalog_model_efforts",
            source,
        })?;

    let mut grouped: HashMap<(String, String), Vec<ReasoningEffort>> = HashMap::new();
    for row in rows {
        let (harness, model_id, raw_effort) = row.map_err(|source| StoreError::Query {
            operation: "read catalog model effort row",
            source,
        })?;
        let effort = ReasoningEffort::parse_stored(&raw_effort)?;
        grouped.entry((harness, model_id)).or_default().push(effort);
    }
    Ok(grouped)
}

fn replace_harness_models_tx(
    tx: &Transaction<'_>,
    harness: &str,
    models: &[CatalogModel],
    now: i64,
) -> Result<(), StoreError> {
    let deleted = tx
        .execute(
            "DELETE FROM manager_catalog_models WHERE harness = ?1;",
            params![harness],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete harness catalog models",
            source,
        })?;
    debug!(harness, deleted, "cleared prior harness catalog models");

    let mut insert_model = tx
        .prepare(
            "INSERT INTO manager_catalog_models
                (harness, model_id, name, context, default_effort, sort_order, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare insert catalog model",
            source,
        })?;
    let mut insert_effort = tx
        .prepare(
            "INSERT INTO manager_catalog_model_efforts
                (harness, model_id, effort, sort_order)
             VALUES (?1, ?2, ?3, ?4);",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare insert catalog model effort",
            source,
        })?;

    let mut seen_models = HashSet::new();
    let mut sort_order: i64 = 0;
    for model in models {
        let model_id = model.id.trim();
        let name = model.name.trim();
        if model_id.is_empty() || name.is_empty() || !seen_models.insert(model_id.to_owned()) {
            continue;
        }
        let context = model
            .context
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let inserted = insert_model
            .execute(params![
                harness,
                model_id,
                name,
                context,
                model.default_effort.spelling(),
                sort_order,
                now,
            ])
            .map_err(|source| StoreError::Query {
                operation: "insert catalog model",
                source,
            })?;
        if inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert catalog model",
                expected: 1,
                actual: inserted,
            });
        }
        sort_order += 1;

        let mut seen_efforts = HashSet::new();
        let mut effort_order: i64 = 0;
        for &effort in &model.supported_efforts {
            if !seen_efforts.insert(effort) {
                continue;
            }
            let effort_inserted = insert_effort
                .execute(params![harness, model_id, effort.spelling(), effort_order])
                .map_err(|source| StoreError::Query {
                    operation: "insert catalog model effort",
                    source,
                })?;
            if effort_inserted != 1 {
                return Err(StoreError::UnexpectedRowCount {
                    operation: "insert catalog model effort",
                    expected: 1,
                    actual: effort_inserted,
                });
            }
            effort_order += 1;
        }
    }
    Ok(())
}
