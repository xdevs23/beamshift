// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_core::HarnessId;
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::CatalogModel;
use rusqlite::{Transaction, params};
use tracing::debug;

use crate::StoreError;
use crate::error::CatalogStoreError;
use crate::ledger::StoredSpelling;

fn prune_removed_models_tx(
    tx: &Transaction<'_>,
    harness_str: &str,
    seen_models: &HashSet<String>,
) -> Result<(), StoreError> {
    let existing_ids: Vec<String> = {
        let mut stmt = tx
            .prepare("SELECT model_id FROM manager_catalog_models WHERE harness = ?1;")
            .map_err(|source| StoreError::Query {
                operation: "prepare list existing harness catalog models",
                source,
            })?;
        stmt.query_map(params![harness_str], |row| row.get::<_, String>(0))
            .map_err(|source| StoreError::Query {
                operation: "list existing harness catalog models",
                source,
            })?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|source| StoreError::Query {
                operation: "read existing harness catalog model id",
                source,
            })?
    };
    let mut deleted: usize = 0;
    for existing_id in existing_ids {
        if !seen_models.contains(&existing_id) {
            deleted += tx
                .execute(
                    "DELETE FROM manager_catalog_models WHERE harness = ?1 AND model_id = ?2;",
                    params![harness_str, existing_id],
                )
                .map_err(|source| StoreError::Query {
                    operation: "delete removed harness catalog model",
                    source,
                })?;
        }
    }
    debug!(
        harness = harness_str,
        deleted, "pruned removed harness catalog models"
    );
    Ok(())
}

pub(crate) fn replace_harness_models_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
    models: &[CatalogModel],
    now: i64,
) -> Result<(), StoreError> {
    let harness_str = harness.as_str();
    let mut seen_models = HashSet::with_capacity(models.len());
    let mut validated = Vec::with_capacity(models.len());
    for model in models {
        let (model_id, name) = validate_catalog_model(harness, model, &mut seen_models)?;
        validated.push((model_id, name, model));
    }
    prune_removed_models_tx(tx, harness_str, &seen_models)?;

    let mut upsert_model = tx
        .prepare(
            "INSERT INTO manager_catalog_models
                (harness, model_id, name, provider, context, default_effort, sort_order, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)
             ON CONFLICT(harness, model_id) DO UPDATE SET
                name = excluded.name,
                provider = excluded.provider,
                context = excluded.context,
                default_effort = excluded.default_effort,
                sort_order = excluded.sort_order,
                updated_at = excluded.updated_at;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare upsert catalog model",
            source,
        })?;
    let mut clear_efforts = tx
        .prepare("DELETE FROM manager_catalog_model_efforts WHERE harness = ?1 AND model_id = ?2;")
        .map_err(|source| StoreError::Query {
            operation: "prepare clear catalog model efforts",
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

    for (sort_order, (model_id, name, model)) in (0_i64..).zip(validated) {
        let provider = model
            .provider
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let context = model
            .context
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let affected = upsert_model
            .execute(params![
                harness_str,
                model_id,
                name,
                provider,
                context,
                model.default_effort.spelling(),
                sort_order,
                now,
            ])
            .map_err(|source| StoreError::Query {
                operation: "upsert catalog model",
                source,
            })?;
        if affected != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "upsert catalog model",
                expected: 1,
                actual: affected,
            });
        }
        let cleared_efforts = clear_efforts
            .execute(params![harness_str, model_id])
            .map_err(|source| StoreError::Query {
                operation: "clear catalog model efforts",
                source,
            })?;
        debug!(
            harness = harness_str,
            model_id, cleared_efforts, "cleared prior catalog model efforts"
        );
        insert_model_efforts(
            &mut insert_effort,
            harness_str,
            model_id,
            &model.supported_efforts,
        )?;
    }
    Ok(())
}

fn validate_catalog_model<'a>(
    harness: &HarnessId,
    model: &'a CatalogModel,
    seen_models: &mut HashSet<String>,
) -> Result<(&'a str, &'a str), StoreError> {
    let model_id = model.id.trim();
    let name = model.name.trim();
    if model.harness != *harness {
        return Err(CatalogStoreError::HarnessMismatch {
            expected: harness.clone(),
            actual: model.harness.clone(),
            model_id: model_id.to_owned(),
        }
        .into());
    }
    if model_id.is_empty() {
        return Err(CatalogStoreError::BlankModelId {
            harness: harness.clone(),
        }
        .into());
    }
    if name.is_empty() {
        return Err(CatalogStoreError::BlankModelName {
            harness: harness.clone(),
            model_id: model_id.to_owned(),
        }
        .into());
    }
    if !seen_models.insert(model_id.to_owned()) {
        return Err(CatalogStoreError::DuplicateModelId {
            harness: harness.clone(),
            model_id: model_id.to_owned(),
        }
        .into());
    }
    if model.supported_efforts.is_empty() {
        return Err(CatalogStoreError::EmptySupportedEfforts {
            harness: harness.clone(),
            model_id: model_id.to_owned(),
        }
        .into());
    }
    Ok((model_id, name))
}

fn insert_model_efforts(
    insert_effort: &mut rusqlite::Statement<'_>,
    harness_str: &str,
    model_id: &str,
    supported_efforts: &[ReasoningEffort],
) -> Result<(), StoreError> {
    let mut seen_efforts = HashSet::new();
    let mut effort_order: i64 = 0;
    for &effort in supported_efforts {
        if !seen_efforts.insert(effort) {
            continue;
        }
        let effort_inserted = insert_effort
            .execute(params![
                harness_str,
                model_id,
                effort.spelling(),
                effort_order
            ])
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
    Ok(())
}
