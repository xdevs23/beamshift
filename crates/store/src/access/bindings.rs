// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use beamshift_core::access::{AccessLinkId, McpSubjectBinding, McpSubjectKind, RoleId};
use rusqlite::{Connection, OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::access_error::AccessStoreError;

pub(super) fn set_mcp_subject_binding_in_tx(
    tx: &Transaction<'_>,
    subject_kind: McpSubjectKind,
    subject_id: &str,
    role_id: RoleId,
    link_id: Option<AccessLinkId>,
    now: i64,
) -> Result<(), StoreError> {
    let trimmed = subject_id.trim();
    if trimmed.is_empty() {
        return Err(StoreError::Query {
            operation: "set_mcp_subject_binding",
            source: rusqlite::Error::InvalidParameterName(String::from("empty subject_id")),
        });
    }
    let rows = tx
        .execute(
            "INSERT INTO mcp_subject_bindings (subject_kind, subject_id, role_id, link_id, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(subject_kind, subject_id) DO UPDATE SET
                 role_id = excluded.role_id,
                 link_id = excluded.link_id,
                 updated_at = excluded.updated_at;",
            params![
                subject_kind.as_str(),
                trimmed,
                role_id.as_i64(),
                link_id.map(AccessLinkId::as_i64),
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "set_mcp_subject_binding",
            source,
        })?;
    if rows != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "set_mcp_subject_binding",
            expected: 1,
            actual: rows,
        });
    }
    Ok(())
}

pub(super) fn get_mcp_subject_binding_in_conn(
    connection: &Connection,
    subject_kind: McpSubjectKind,
    subject_id: &str,
) -> Result<Option<McpSubjectBinding>, StoreError> {
    let trimmed = subject_id.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let row = connection
        .query_row(
            "SELECT subject_kind, subject_id, role_id, link_id, updated_at
             FROM mcp_subject_bindings
             WHERE subject_kind = ?1 AND subject_id = ?2;",
            params![subject_kind.as_str(), trimmed],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, i64>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, i64>(4)?,
                ))
            },
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get_mcp_subject_binding",
            source,
        })?;

    let Some((raw_kind, stored_id, raw_role_id, raw_link_id, updated_at)) = row else {
        return Ok(None);
    };
    let parsed_kind = McpSubjectKind::from_str(&raw_kind).map_err(|_| StoreError::Query {
        operation: "parse mcp_subject_bindings.subject_kind",
        source: rusqlite::Error::InvalidColumnType(
            0,
            String::from("subject_kind"),
            rusqlite::types::Type::Text,
        ),
    })?;
    let role_id =
        RoleId::new(raw_role_id).map_err(|source| AccessStoreError::InvalidStoredId { source })?;
    let link_id = raw_link_id
        .map(|id| {
            AccessLinkId::new(id)
                .map_err(|source| StoreError::from(AccessStoreError::InvalidStoredId { source }))
        })
        .transpose()?;
    Ok(Some(McpSubjectBinding {
        subject_kind: parsed_kind,
        subject_id: stored_id,
        role_id,
        link_id,
        updated_at,
    }))
}

pub(super) fn delete_mcp_subject_binding_in_tx(
    tx: &Transaction<'_>,
    subject_kind: McpSubjectKind,
    subject_id: &str,
) -> Result<(), StoreError> {
    let trimmed = subject_id.trim();
    if trimmed.is_empty() {
        return Ok(());
    }
    let deleted = tx
        .execute(
            "DELETE FROM mcp_subject_bindings
             WHERE subject_kind = ?1 AND subject_id = ?2;",
            params![subject_kind.as_str(), trimmed],
        )
        .map_err(|source| StoreError::Query {
            operation: "delete_mcp_subject_binding",
            source,
        })?;
    tracing::debug!(
        subject_kind = subject_kind.as_str(),
        subject_id = trimmed,
        deleted,
        "deleted MCP subject binding"
    );
    Ok(())
}
