// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::model_roles::{
    ModelRole, ModelRoleDefault, ModelRolesStore, RoleModelEntry, validate_role_entries,
};
use rusqlite::{Connection, Transaction, params};

use crate::error::StoredValueError;
use crate::ledger::StoredSpelling;
use crate::{SqliteStore, StoreError, unix_millis_now};

const ENTRY_KIND_SAME_AS_CONVERSATION: &str = "same_as_conversation";
const ENTRY_KIND_SPECIFIC: &str = "specific";

impl ModelRolesStore for SqliteStore {
    type Error = StoreError;

    fn list_model_role_defaults(&self) -> Result<Vec<ModelRoleDefault>, Self::Error> {
        self.with_connection(|connection| query_all_model_role_defaults(connection))
    }

    fn get_model_role_default(
        &self,
        role: ModelRole,
    ) -> Result<Option<Vec<RoleModelEntry>>, Self::Error> {
        self.with_connection(move |connection| query_single_model_role_default(connection, role))
    }

    fn set_model_role_default(
        &self,
        role: ModelRole,
        entries: &[RoleModelEntry],
    ) -> Result<(), Self::Error> {
        let normalized = validate_role_entries(role, entries)?;
        let now = unix_millis_now()?;
        self.transact(move |tx| replace_role_entries_tx(tx, role, &normalized, now))
    }
}

struct RawModelRoleRow {
    role: String,
    entry_kind: String,
    harness: Option<String>,
    model_id: Option<String>,
    reasoning_effort: Option<String>,
}

fn parse_raw_entry(raw: &RawModelRoleRow) -> Result<(ModelRole, RoleModelEntry), StoreError> {
    let role = ModelRole::from_str(&raw.role).map_err(StoredValueError::ModelRole)?;
    let entry = match raw.entry_kind.as_str() {
        ENTRY_KIND_SAME_AS_CONVERSATION => {
            if !role.allows_same_as_conversation()
                || raw.harness.is_some()
                || raw.model_id.is_some()
                || raw.reasoning_effort.is_some()
            {
                return Err(StoredValueError::ModelRoleEntryRow.into());
            }
            RoleModelEntry::SameAsConversation
        }
        ENTRY_KIND_SPECIFIC => {
            let (Some(raw_harness), Some(raw_model), Some(raw_effort)) = (
                raw.harness.as_deref(),
                raw.model_id.as_deref(),
                raw.reasoning_effort.as_deref(),
            ) else {
                return Err(StoredValueError::ModelRoleEntryRow.into());
            };
            let harness = HarnessId::from_str(raw_harness).map_err(StoredValueError::HarnessId)?;
            let model_id = raw_model.trim();
            if model_id.is_empty() {
                return Err(StoredValueError::ModelRoleEntryRow.into());
            }
            let reasoning_effort = ReasoningEffort::parse_stored(raw_effort)?;
            RoleModelEntry::Specific {
                harness,
                model_id: model_id.to_owned(),
                reasoning_effort,
            }
        }
        other => {
            return Err(StoredValueError::ModelRoleEntryKind {
                raw: other.to_owned(),
            }
            .into());
        }
    };
    Ok((role, entry))
}

fn query_all_model_role_defaults(
    connection: &Connection,
) -> Result<Vec<ModelRoleDefault>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT role, entry_kind, harness, model_id, reasoning_effort
             FROM model_role_defaults
             ORDER BY role ASC, sort_order ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare_list_model_role_defaults",
            source,
        })?;
    let rows = stmt
        .query_map([], |row| {
            Ok(RawModelRoleRow {
                role: row.get(0)?,
                entry_kind: row.get(1)?,
                harness: row.get(2)?,
                model_id: row.get(3)?,
                reasoning_effort: row.get(4)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "list_model_role_defaults",
            source,
        })?;

    let mut grouped: HashMap<ModelRole, Vec<RoleModelEntry>> = HashMap::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read_model_role_default_row",
            source,
        })?;
        let (role, entry) = parse_raw_entry(&raw)?;
        grouped.entry(role).or_default().push(entry);
    }

    let mut out = Vec::with_capacity(grouped.len());
    for role in ModelRole::ALL {
        if let Some(entries) = grouped.remove(&role) {
            out.push(ModelRoleDefault { role, entries });
        }
    }
    Ok(out)
}

fn query_single_model_role_default(
    connection: &Connection,
    role: ModelRole,
) -> Result<Option<Vec<RoleModelEntry>>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT role, entry_kind, harness, model_id, reasoning_effort
             FROM model_role_defaults
             WHERE role = ?1
             ORDER BY sort_order ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare_get_model_role_default",
            source,
        })?;
    let rows = stmt
        .query_map(params![role.as_str()], |row| {
            Ok(RawModelRoleRow {
                role: row.get(0)?,
                entry_kind: row.get(1)?,
                harness: row.get(2)?,
                model_id: row.get(3)?,
                reasoning_effort: row.get(4)?,
            })
        })
        .map_err(|source| StoreError::Query {
            operation: "get_model_role_default",
            source,
        })?;

    let mut entries = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read_single_model_role_default_row",
            source,
        })?;
        let (_, entry) = parse_raw_entry(&raw)?;
        entries.push(entry);
    }
    if entries.is_empty() {
        Ok(None)
    } else {
        Ok(Some(entries))
    }
}

fn replace_role_entries_tx(
    tx: &Transaction<'_>,
    role: ModelRole,
    entries: &[RoleModelEntry],
    now: i64,
) -> Result<(), StoreError> {
    let cleared = tx
        .execute(
            "DELETE FROM model_role_defaults WHERE role = ?1;",
            params![role.as_str()],
        )
        .map_err(|source| StoreError::Query {
            operation: "clear_model_role_default",
            source,
        })?;
    tracing::debug!(
        role = role.as_str(),
        cleared,
        "cleared prior model role default rows"
    );

    let mut insert = tx
        .prepare(
            "INSERT INTO model_role_defaults
                (role, sort_order, entry_kind, harness, model_id, reasoning_effort, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare_insert_model_role_default",
            source,
        })?;

    for (sort_order, entry) in (0_i64..).zip(entries.iter()) {
        let affected = match entry {
            RoleModelEntry::SameAsConversation => insert.execute(params![
                role.as_str(),
                sort_order,
                ENTRY_KIND_SAME_AS_CONVERSATION,
                Option::<&str>::None,
                Option::<&str>::None,
                Option::<&str>::None,
                now,
            ]),
            RoleModelEntry::Specific {
                harness,
                model_id,
                reasoning_effort,
            } => insert.execute(params![
                role.as_str(),
                sort_order,
                ENTRY_KIND_SPECIFIC,
                Some(harness.as_str()),
                Some(model_id.as_str()),
                Some(reasoning_effort.spelling()),
                now,
            ]),
        }
        .map_err(|source| StoreError::Query {
            operation: "insert_model_role_default",
            source,
        })?;
        if affected != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert_model_role_default",
                expected: 1,
                actual: affected,
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
