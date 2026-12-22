// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_core::access::{RoleId, RoleRecord};
use rusqlite::{Connection, ErrorCode, OptionalExtension, Row, Transaction, params};

use crate::StoreError;
use crate::access_error::AccessStoreError;

use super::parse_sqlite_bool;

struct RawRoleRow {
    id: i64,
    name: String,
    immutable: i64,
    created_at: i64,
    updated_at: i64,
}

fn read_raw_role_row(row: &Row<'_>) -> rusqlite::Result<RawRoleRow> {
    Ok(RawRoleRow {
        id: row.get(0)?,
        name: row.get(1)?,
        immutable: row.get(2)?,
        created_at: row.get(3)?,
        updated_at: row.get(4)?,
    })
}

fn parse_raw_role(raw: RawRoleRow) -> Result<RoleRecord, StoreError> {
    let id = RoleId::new(raw.id).map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    let immutable = parse_sqlite_bool("roles.immutable", raw.immutable)?;
    Ok(RoleRecord {
        id,
        name: raw.name,
        immutable,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}

fn validate_role_name(name: &str) -> Result<&str, StoreError> {
    if name.is_empty() || name != name.trim() {
        return Err(StoreError::from(AccessStoreError::InvalidRoleName));
    }
    Ok(name)
}

fn map_role_write_error(
    operation: &'static str,
    name: &str,
    source: rusqlite::Error,
) -> StoreError {
    if let rusqlite::Error::SqliteFailure(err, _) = &source
        && err.code == ErrorCode::ConstraintViolation
        && err.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_UNIQUE
    {
        return StoreError::from(AccessStoreError::DuplicateRoleName {
            name: name.to_owned(),
        });
    }
    StoreError::Query { operation, source }
}

pub(super) fn query_all_roles(connection: &Connection) -> Result<Vec<RoleRecord>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT id, name, immutable, created_at, updated_at
             FROM roles
             WHERE deleted_at IS NULL
             ORDER BY id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list_roles",
            source,
        })?;
    let rows = stmt
        .query_map([], read_raw_role_row)
        .map_err(|source| StoreError::Query {
            operation: "list_roles",
            source,
        })?;
    let mut roles = Vec::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read roles row",
            source,
        })?;
        roles.push(parse_raw_role(raw)?);
    }
    Ok(roles)
}

pub(super) fn query_role_by_id(
    connection: &Connection,
    id: RoleId,
) -> Result<Option<RoleRecord>, StoreError> {
    let raw = connection
        .query_row(
            "SELECT id, name, immutable, created_at, updated_at
             FROM roles
             WHERE id = ?1 AND deleted_at IS NULL;",
            params![id.as_i64()],
            read_raw_role_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_role",
            source,
        })?;
    raw.map(parse_raw_role).transpose()
}

pub(super) fn query_role_by_name(
    connection: &Connection,
    name: &str,
) -> Result<Option<RoleRecord>, StoreError> {
    let raw = connection
        .query_row(
            "SELECT id, name, immutable, created_at, updated_at
             FROM roles
             WHERE name = ?1 AND deleted_at IS NULL;",
            params![name],
            read_raw_role_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_role_by_name",
            source,
        })?;
    raw.map(parse_raw_role).transpose()
}

pub(super) fn create_role_in_tx(
    tx: &Transaction<'_>,
    name: &str,
    now: i64,
) -> Result<RoleRecord, StoreError> {
    let valid_name = validate_role_name(name)?;
    let rows = tx
        .execute(
            "INSERT INTO roles (name, immutable, created_at, updated_at)
             VALUES (?1, 0, ?2, ?2);",
            params![valid_name, now],
        )
        .map_err(|source| map_role_write_error("create_role", valid_name, source))?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "create_role",
            expected: 1,
            actual: rows,
        });
    }
    let id = RoleId::new(tx.last_insert_rowid())
        .map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    Ok(RoleRecord {
        id,
        name: valid_name.to_owned(),
        immutable: false,
        created_at: now,
        updated_at: now,
    })
}

pub(super) fn rename_role_in_tx(
    tx: &Transaction<'_>,
    id: RoleId,
    new_name: &str,
    now: i64,
) -> Result<RoleRecord, StoreError> {
    let valid_name = validate_role_name(new_name)?;
    let role = query_role_by_id(tx, id)?.ok_or(AccessStoreError::RoleNotFound { id })?;
    if role.immutable {
        return Err(StoreError::from(AccessStoreError::RoleImmutable { id }));
    }

    let rows = tx
        .execute(
            "UPDATE roles SET name = ?2, updated_at = ?3 WHERE id = ?1 AND deleted_at IS NULL;",
            params![id.as_i64(), valid_name, now],
        )
        .map_err(|source| map_role_write_error("rename_role", valid_name, source))?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "rename_role",
            expected: 1,
            actual: rows,
        });
    }
    Ok(RoleRecord {
        name: valid_name.to_owned(),
        updated_at: now,
        ..role
    })
}

pub(super) fn delete_role_in_tx(
    tx: &Transaction<'_>,
    id: RoleId,
    now: i64,
) -> Result<(), StoreError> {
    let role = query_role_by_id(tx, id)?.ok_or(AccessStoreError::RoleNotFound { id })?;
    if role.immutable {
        return Err(StoreError::from(AccessStoreError::RoleImmutable { id }));
    }

    let active_link_count = query_active_link_count_for_role(tx, id, now)?;
    let active_session_count = query_active_session_count_for_role(tx, id, now)?;
    if active_link_count > 0 || active_session_count > 0 {
        return Err(StoreError::from(AccessStoreError::RoleInUse {
            id,
            active_link_count,
            active_session_count,
        }));
    }

    let raw_total_link_count: i64 = tx
        .query_row(
            "SELECT COUNT(*) FROM access_links WHERE role_id = ?1;",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "count role access_links",
            source,
        })?;
    let total_link_count =
        u64::try_from(raw_total_link_count).map_err(|_| AccessStoreError::InvalidStoredCount {
            operation: "count role access_links",
            raw: raw_total_link_count,
        })?;

    if total_link_count == 0 {
        let rows = tx
            .execute(
                "DELETE FROM roles WHERE id = ?1 AND deleted_at IS NULL;",
                params![id.as_i64()],
            )
            .map_err(|source| StoreError::Query {
                operation: "delete_role",
                source,
            })?;
        if rows != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "delete_role",
                expected: 1,
                actual: rows,
            });
        }
        return Ok(());
    }

    let deleted_bindings = tx
        .execute(
            "DELETE FROM mcp_subject_bindings WHERE role_id = ?1;",
            params![id.as_i64()],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete mcp_subject_bindings for archived role",
            source,
        })?;
    tracing::debug!(
        role_id = id.as_i64(),
        deleted_bindings,
        "cleared MCP subject bindings for archived role"
    );

    let rows = tx
        .execute(
            "UPDATE roles SET deleted_at = ?2, updated_at = ?2 WHERE id = ?1 AND deleted_at IS NULL;",
            params![id.as_i64(), now],
        )
        .map_err(|source| StoreError::Query {
            operation: "archive_role",
            source,
        })?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "archive_role",
            expected: 1,
            actual: rows,
        });
    }
    Ok(())
}

fn query_active_session_count_for_role(
    connection: &Connection,
    role_id: RoleId,
    now: i64,
) -> Result<u64, StoreError> {
    let raw_count: i64 = connection
        .query_row(
            "SELECT COUNT(*)
             FROM auth_sessions AS s
             JOIN access_links AS l ON l.id = s.link_id
             WHERE l.role_id = ?1
               AND s.expires_at > ?2
               AND l.revoked_at IS NULL
               AND (l.single_use = 1 OR l.expires_at IS NULL OR l.expires_at > ?2);",
            params![role_id.as_i64(), now],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "count active role auth_sessions",
            source,
        })?;
    u64::try_from(raw_count).map_err(|_| {
        StoreError::from(AccessStoreError::InvalidStoredCount {
            operation: "count active role auth_sessions",
            raw: raw_count,
        })
    })
}

pub(super) fn query_active_link_counts_by_role(
    connection: &Connection,
    now: i64,
) -> Result<HashMap<RoleId, u64>, StoreError> {
    query_active_link_counts(connection, None, now)
}

pub(super) fn query_active_link_count_for_role(
    connection: &Connection,
    role_id: RoleId,
    now: i64,
) -> Result<u64, StoreError> {
    let counts = query_active_link_counts(connection, Some(role_id), now)?;
    Ok(counts.get(&role_id).copied().unwrap_or(0))
}

fn query_active_link_counts(
    connection: &Connection,
    role_filter: Option<RoleId>,
    now: i64,
) -> Result<HashMap<RoleId, u64>, StoreError> {
    let mut stmt = connection
        .prepare(
            "SELECT l.role_id, COUNT(*)
             FROM access_links AS l
             WHERE (?2 IS NULL OR l.role_id = ?2)
               AND l.revoked_at IS NULL
               AND (
                   (
                       (l.single_use = 0 OR l.used_at IS NULL)
                       AND (l.expires_at IS NULL OR l.expires_at > ?1)
                   )
                   OR EXISTS (
                       SELECT 1
                       FROM auth_sessions AS s
                       WHERE s.link_id = l.id
                         AND s.expires_at > ?1
                         AND (l.single_use = 1 OR l.expires_at IS NULL OR l.expires_at > ?1)
                   )
               )
             GROUP BY l.role_id;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare active_link_counts",
            source,
        })?;
    let rows = stmt
        .query_map(params![now, role_filter.map(RoleId::as_i64)], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, i64>(1)?))
        })
        .map_err(|source| StoreError::Query {
            operation: "active_link_counts",
            source,
        })?;
    let mut counts = HashMap::new();
    for row in rows {
        let (raw_role_id, raw_count) = row.map_err(|source| StoreError::Query {
            operation: "read active_link_counts row",
            source,
        })?;
        let role_id = RoleId::new(raw_role_id)
            .map_err(|source| AccessStoreError::InvalidStoredId { source })?;
        let count = u64::try_from(raw_count).map_err(|_| AccessStoreError::InvalidStoredCount {
            operation: "active_link_counts",
            raw: raw_count,
        })?;
        counts.extend([(role_id, count)]);
    }
    Ok(counts)
}
