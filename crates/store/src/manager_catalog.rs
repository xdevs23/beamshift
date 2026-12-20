// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap, HashSet};

use beamshift_core::HarnessId;
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::{
    CatalogCommand, CatalogModel, CatalogWriteGate, ManagerCatalogStore, SlashCommandDescriptor,
};
use rusqlite::{Transaction, params};
use tracing::debug;

use crate::error::{CatalogStoreError, StoredValueError};
use crate::ledger::StoredSpelling;
use crate::{SqliteStore, StoreError, unix_millis_now};

impl ManagerCatalogStore for SqliteStore {
    type Error = StoreError;

    fn list_catalog_models(&self) -> Result<Vec<CatalogModel>, Self::Error> {
        self.transact(query_catalog_models)
    }

    fn replace_harness_models_if_allowed(
        &self,
        harness: &HarnessId,
        gate: CatalogWriteGate,
        models: &[CatalogModel],
    ) -> Result<bool, Self::Error> {
        let harness = harness.clone();
        let models = models.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            if gate == CatalogWriteGate::RequireStoredConsent
                && !crate::harness_consent::is_stored_harness_allowed_tx(tx, &harness)?
            {
                return Ok(false);
            }
            replace_harness_models_tx(tx, &harness, &models, now)?;
            Ok(true)
        })
    }

    fn list_catalog_commands(&self) -> Result<Vec<CatalogCommand>, Self::Error> {
        self.transact(query_catalog_commands)
    }

    fn list_harness_catalog_commands(
        &self,
        harness: &HarnessId,
    ) -> Result<Vec<SlashCommandDescriptor>, Self::Error> {
        let harness = harness.clone();
        self.transact(move |tx| query_harness_catalog_commands(tx, &harness))
    }

    fn replace_harness_commands_if_allowed(
        &self,
        harness: &HarnessId,
        gate: CatalogWriteGate,
        commands: &[SlashCommandDescriptor],
    ) -> Result<bool, Self::Error> {
        let harness = harness.clone();
        let commands = commands.to_vec();
        self.transact(move |tx| {
            if gate == CatalogWriteGate::RequireStoredConsent
                && !crate::harness_consent::is_stored_harness_allowed_tx(tx, &harness)?
            {
                return Ok(false);
            }
            replace_harness_commands_tx(tx, &harness, &commands)?;
            Ok(true)
        })
    }
}

struct RawCatalogModelRow {
    harness: String,
    id: String,
    name: String,
    context: Option<String>,
    default_effort: String,
}

fn query_catalog_models(tx: &Transaction<'_>) -> Result<Vec<CatalogModel>, StoreError> {
    let mut efforts = query_model_efforts(tx)?;
    let mut stmt = tx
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
        let harness: HarnessId = raw.harness.parse().map_err(StoredValueError::HarnessId)?;
        let default_effort = ReasoningEffort::parse_stored(&raw.default_effort)?;
        let supported_efforts = efforts
            .remove(&(harness.clone(), raw.id.clone()))
            .unwrap_or_default();
        models.push(CatalogModel {
            harness,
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
    tx: &Transaction<'_>,
) -> Result<HashMap<(HarnessId, String), Vec<ReasoningEffort>>, StoreError> {
    let mut stmt = tx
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

    let mut grouped: HashMap<(HarnessId, String), Vec<ReasoningEffort>> = HashMap::new();
    for row in rows {
        let (raw_harness, model_id, raw_effort) = row.map_err(|source| StoreError::Query {
            operation: "read catalog model effort row",
            source,
        })?;
        let harness: HarnessId = raw_harness.parse().map_err(StoredValueError::HarnessId)?;
        let effort = ReasoningEffort::parse_stored(&raw_effort)?;
        grouped.entry((harness, model_id)).or_default().push(effort);
    }
    Ok(grouped)
}

fn replace_harness_models_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
    models: &[CatalogModel],
    now: i64,
) -> Result<(), StoreError> {
    let harness_str = harness.as_str();
    let deleted = tx
        .execute(
            "DELETE FROM manager_catalog_models WHERE harness = ?1;",
            params![harness_str],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete harness catalog models",
            source,
        })?;
    debug!(
        harness = harness_str,
        deleted, "cleared prior harness catalog models"
    );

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
    for (sort_order, model) in (0_i64..).zip(models.iter()) {
        let (model_id, name) = validate_catalog_model(harness, model, &mut seen_models)?;
        let context = model
            .context
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty());
        let inserted = insert_model
            .execute(params![
                harness_str,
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

fn query_catalog_commands(tx: &Transaction<'_>) -> Result<Vec<CatalogCommand>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT harness, name, description, argument_hint
             FROM manager_catalog_commands
             ORDER BY harness ASC, name ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_catalog_commands",
            source,
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        })
        .map_err(|source| StoreError::Query {
            operation: "list_catalog_commands",
            source,
        })?;

    let mut commands = Vec::new();
    for row in rows {
        let (raw_harness, name, description, argument_hint) =
            row.map_err(|source| StoreError::Query {
                operation: "read catalog command row",
                source,
            })?;
        let harness: HarnessId = raw_harness.parse().map_err(StoredValueError::HarnessId)?;
        commands.push(CatalogCommand {
            harness,
            name,
            description,
            argument_hint,
        });
    }
    Ok(commands)
}

fn query_harness_catalog_commands(
    tx: &Transaction<'_>,
    harness: &HarnessId,
) -> Result<Vec<SlashCommandDescriptor>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT name, description, argument_hint
             FROM manager_catalog_commands
             WHERE harness = ?1
             ORDER BY name ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_harness_catalog_commands",
            source,
        })?;
    let rows = stmt
        .query_map(params![harness.as_str()], |row| {
            Ok(SlashCommandDescriptor {
                name: row.get(0)?,
                description: row.get(1)?,
                argument_hint: row.get(2)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "list_harness_catalog_commands",
            source,
        })?;

    let mut commands = Vec::new();
    for row in rows {
        commands.push(row.map_err(|source| StoreError::Query {
            operation: "read harness catalog command row",
            source,
        })?);
    }
    Ok(commands)
}

fn replace_harness_commands_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
    commands: &[SlashCommandDescriptor],
) -> Result<(), StoreError> {
    let harness_str = harness.as_str();
    let deleted = tx
        .execute(
            "DELETE FROM manager_catalog_commands WHERE harness = ?1;",
            params![harness_str],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete harness catalog commands",
            source,
        })?;
    debug!(
        harness = harness_str,
        deleted, "cleared prior harness catalog commands"
    );

    let mut normalized: BTreeMap<&str, (&str, Option<&str>)> = BTreeMap::new();
    for cmd in commands {
        let Some(name) = beamshift_core::manager_catalog::normalize_slash_command_name(&cmd.name)
        else {
            continue;
        };
        let description = cmd.description.trim();
        let argument_hint = cmd
            .argument_hint
            .as_deref()
            .map(str::trim)
            .filter(|hint| !hint.is_empty());
        let (existing_desc, existing_hint) = normalized
            .entry(name)
            .or_insert((description, argument_hint));
        if existing_desc.is_empty() && !description.is_empty() {
            *existing_desc = description;
        }
        if existing_hint.is_none() && argument_hint.is_some() {
            *existing_hint = argument_hint;
        }
    }

    let mut insert = tx
        .prepare(
            "INSERT INTO manager_catalog_commands (harness, name, description, argument_hint)
             VALUES (?1, ?2, ?3, ?4);",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare insert catalog command",
            source,
        })?;
    for (name, (description, argument_hint)) in normalized {
        let inserted = insert
            .execute(params![harness_str, name, description, argument_hint])
            .map_err(|source| StoreError::Query {
                operation: "insert catalog command",
                source,
            })?;
        if inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert catalog command",
                expected: 1,
                actual: inserted,
            });
        }
    }
    Ok(())
}
