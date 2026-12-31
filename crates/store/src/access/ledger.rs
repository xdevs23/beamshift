// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::access::{
    ALL_PERMISSION_LEDGERS, AccessLinkId, AppendPermissionEventSpec, EffectiveRolePermissions,
    LedgerEventType, Permission, PermissionId, PermissionLedgerEntry, PermissionLedgerKind,
    PermissionRegistry, PermissionScope, RoleId, fold_role_permissions,
};
use beamshift_core::project::ProjectId;
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::access_error::AccessStoreError;

use super::roles::query_role_by_id;
use super::{lookup_access_link_label_in_tx, parse_stored_optional_link_id};

pub(super) fn append_permission_event_in_tx(
    tx: &Transaction<'_>,
    spec: &AppendPermissionEventSpec,
    now: i64,
) -> Result<PermissionLedgerEntry, StoreError> {
    spec.scope
        .validate_for(spec.permission)
        .map_err(AccessStoreError::from)?;

    let role = query_role_by_id(tx, spec.role_id)?
        .ok_or(AccessStoreError::RoleNotFound { id: spec.role_id })?;
    if role.immutable {
        return Err(StoreError::from(AccessStoreError::RoleImmutable {
            id: spec.role_id,
        }));
    }

    let actor_link_label = match spec.actor_link_id {
        Some(actor_link_id) => lookup_access_link_label_in_tx(tx, actor_link_id)?,
        None => None,
    };

    let ledger = spec.scope.ledger_kind();
    let inserted_id = match &spec.scope {
        PermissionScope::Global => insert_role_ledger_row(tx, spec, now)?,
        PermissionScope::Project(project_id) => {
            insert_project_ledger_row(tx, spec, project_id, now)?
        }
    };

    Ok(PermissionLedgerEntry {
        ledger,
        id: inserted_id,
        role_id: spec.role_id,
        scope: spec.scope.clone(),
        permission: spec.permission,
        event_type: spec.event_type,
        actor_link_id: spec.actor_link_id,
        actor_link_label,
        created_at: now,
    })
}

fn insert_role_ledger_row(
    tx: &Transaction<'_>,
    spec: &AppendPermissionEventSpec,
    now: i64,
) -> Result<i64, StoreError> {
    let rows = tx
        .execute(
            "INSERT INTO role_permission_ledger (
                 role_id, permission_id, event_type, actor_link_id, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5);",
            params![
                spec.role_id.as_i64(),
                spec.permission.id().as_i64(),
                spec.event_type.as_str(),
                spec.actor_link_id.map(AccessLinkId::as_i64),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "append role_permission_ledger",
            source,
        })?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "append role_permission_ledger",
            expected: 1,
            actual: rows,
        });
    }
    Ok(tx.last_insert_rowid())
}

fn insert_project_ledger_row(
    tx: &Transaction<'_>,
    spec: &AppendPermissionEventSpec,
    project_id: &ProjectId,
    now: i64,
) -> Result<i64, StoreError> {
    let project_exists: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM projects WHERE id = ?1 AND is_implicit = 0;",
            params![project_id.as_str()],
            |row| row.get(0),
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "verify permission event project_id",
            source,
        })?;
    if project_exists.is_none() {
        return Err(StoreError::ProjectNotFound {
            id: project_id.as_str().to_owned(),
        });
    }

    let rows = tx
        .execute(
            "INSERT INTO project_permission_ledger (
                 role_id, project_id, permission_id, event_type, actor_link_id, created_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6);",
            params![
                spec.role_id.as_i64(),
                project_id.as_str(),
                spec.permission.id().as_i64(),
                spec.event_type.as_str(),
                spec.actor_link_id.map(AccessLinkId::as_i64),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "append project_permission_ledger",
            source,
        })?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "append project_permission_ledger",
            expected: 1,
            actual: rows,
        });
    }
    Ok(tx.last_insert_rowid())
}

pub(super) fn list_role_ledger_entries_in_conn(
    connection: &Connection,
    role_id: RoleId,
) -> Result<Vec<PermissionLedgerEntry>, StoreError> {
    if query_role_by_id(connection, role_id)?.is_none() {
        return Err(StoreError::from(AccessStoreError::RoleNotFound {
            id: role_id,
        }));
    }

    let mut entries = load_all_ledger_entries(connection, role_id)?;
    entries.sort_by_key(|entry| (entry.created_at, entry.ledger, entry.id));
    Ok(entries)
}

pub(crate) fn fold_role_permissions_in_conn(
    connection: &Connection,
    registry: &PermissionRegistry,
    role_id: RoleId,
) -> Result<Option<EffectiveRolePermissions>, StoreError> {
    fold_role_permissions_with_filter(
        connection,
        registry,
        role_id,
        "SELECT 1 FROM roles WHERE id = ?1 AND deleted_at IS NULL;",
    )
}

pub(crate) fn fold_role_permissions_including_archived_in_conn(
    connection: &Connection,
    registry: &PermissionRegistry,
    role_id: RoleId,
) -> Result<Option<EffectiveRolePermissions>, StoreError> {
    fold_role_permissions_with_filter(
        connection,
        registry,
        role_id,
        "SELECT 1 FROM roles WHERE id = ?1;",
    )
}

fn fold_role_permissions_with_filter(
    connection: &Connection,
    registry: &PermissionRegistry,
    role_id: RoleId,
    role_exists_sql: &str,
) -> Result<Option<EffectiveRolePermissions>, StoreError> {
    let exists: Option<i64> = connection
        .query_row(role_exists_sql, params![role_id.as_i64()], |row| row.get(0))
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "check role existence for fold",
            source,
        })?;
    if exists.is_none() {
        return Ok(None);
    }

    let entries = load_all_ledger_entries(connection, role_id)?;
    let effective = fold_role_permissions(
        registry,
        entries.into_iter().map(PermissionLedgerEntry::into_event),
    )
    .map_err(AccessStoreError::from)?;
    Ok(Some(effective))
}

pub(crate) fn list_roles_referencing_project_in_tx(
    tx: &Transaction<'_>,
    project_id: &ProjectId,
) -> Result<Vec<RoleId>, StoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT DISTINCT role_id
             FROM project_permission_ledger
             WHERE project_id = ?1
             ORDER BY role_id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare roles referencing project",
            source,
        })?;
    let rows = stmt
        .query_map(params![project_id.as_str()], |row| row.get::<_, i64>(0))
        .map_err(|source| StoreError::Query {
            operation: "list roles referencing project",
            source,
        })?;
    let mut role_ids = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read project role_id",
            source,
        })?;
        let id = RoleId::new(raw).map_err(|source| AccessStoreError::InvalidStoredId { source })?;
        role_ids.push(id);
    }
    Ok(role_ids)
}

fn load_all_ledger_entries(
    connection: &Connection,
    role_id: RoleId,
) -> Result<Vec<PermissionLedgerEntry>, StoreError> {
    let mut entries = Vec::new();
    for &ledger in ALL_PERMISSION_LEDGERS {
        load_ledger_entries_for_kind(connection, role_id, ledger, &mut entries)?;
    }
    Ok(entries)
}

fn load_ledger_entries_for_kind(
    connection: &Connection,
    role_id: RoleId,
    ledger: PermissionLedgerKind,
    out: &mut Vec<PermissionLedgerEntry>,
) -> Result<(), StoreError> {
    match ledger {
        PermissionLedgerKind::Role => load_role_ledger_entries(connection, role_id, out),
        PermissionLedgerKind::Project => load_project_ledger_entries(connection, role_id, out),
    }
}

fn load_role_ledger_entries(
    connection: &Connection,
    role_id: RoleId,
    out: &mut Vec<PermissionLedgerEntry>,
) -> Result<(), StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT l.id, l.permission_id, l.event_type, l.actor_link_id, al.label, l.created_at
             FROM role_permission_ledger AS l
             LEFT JOIN access_links AS al ON al.id = l.actor_link_id
             WHERE l.role_id = ?1
             ORDER BY l.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list role_permission_ledger",
            source,
        })?;
    let rows = stmt
        .query_map(params![role_id.as_i64()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, i64>(5)?,
            ))
        })
        .map_err(|source| StoreError::Query {
            operation: "list role_permission_ledger",
            source,
        })?;
    for row in rows {
        let (id, raw_perm_id, raw_event_type, raw_actor_id, actor_link_label, created_at) = row
            .map_err(|source| StoreError::Query {
                operation: "read role_permission_ledger row",
                source,
            })?;
        out.push(PermissionLedgerEntry {
            ledger: PermissionLedgerKind::Role,
            id,
            role_id,
            scope: PermissionScope::Global,
            permission: parse_stored_permission_id(raw_perm_id)?,
            event_type: parse_stored_event_type(&raw_event_type)?,
            actor_link_id: parse_stored_optional_link_id(raw_actor_id)?,
            actor_link_label,
            created_at,
        });
    }
    Ok(())
}

fn load_project_ledger_entries(
    connection: &Connection,
    role_id: RoleId,
    out: &mut Vec<PermissionLedgerEntry>,
) -> Result<(), StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT l.id, l.project_id, l.permission_id, l.event_type, l.actor_link_id, al.label, l.created_at
             FROM project_permission_ledger AS l
             LEFT JOIN access_links AS al ON al.id = l.actor_link_id
             WHERE l.role_id = ?1
             ORDER BY l.project_id ASC, l.id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list project_permission_ledger",
            source,
        })?;
    let rows = stmt
        .query_map(params![role_id.as_i64()], |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, Option<i64>>(4)?,
                row.get::<_, Option<String>>(5)?,
                row.get::<_, i64>(6)?,
            ))
        })
        .map_err(|source| StoreError::Query {
            operation: "list project_permission_ledger",
            source,
        })?;
    for row in rows {
        let (
            id,
            project_id,
            raw_perm_id,
            raw_event_type,
            raw_actor_id,
            actor_link_label,
            created_at,
        ) = row.map_err(|source| StoreError::Query {
            operation: "read project_permission_ledger row",
            source,
        })?;
        out.push(PermissionLedgerEntry {
            ledger: PermissionLedgerKind::Project,
            id,
            role_id,
            scope: PermissionScope::Project(ProjectId::new(project_id)),
            permission: parse_stored_permission_id(raw_perm_id)?,
            event_type: parse_stored_event_type(&raw_event_type)?,
            actor_link_id: parse_stored_optional_link_id(raw_actor_id)?,
            actor_link_label,
            created_at,
        });
    }
    Ok(())
}

fn parse_stored_permission_id(raw: i64) -> Result<Permission, StoreError> {
    let id =
        PermissionId::new(raw).map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    Permission::from_id(id)
        .ok_or_else(|| StoreError::from(AccessStoreError::UnknownStoredPermissionId { id }))
}

fn parse_stored_event_type(raw: &str) -> Result<LedgerEventType, StoreError> {
    LedgerEventType::from_str(raw).map_err(|source| {
        StoreError::from(AccessStoreError::InvalidStoredLedgerEventType { source })
    })
}
