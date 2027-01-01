// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::store::SchemaVersion;
use rusqlite::Connection;

use crate::StoreError;

pub(crate) fn query_journal_mode(connection: &Connection) -> Result<String, StoreError> {
    connection
        .query_row("PRAGMA journal_mode;", [], |row| row.get(0))
        .map_err(|source| StoreError::Query {
            operation: "journal_mode",
            source,
        })
}

pub(crate) fn query_foreign_keys(connection: &Connection) -> Result<i64, StoreError> {
    connection
        .query_row("PRAGMA foreign_keys;", [], |row| row.get(0))
        .map_err(|source| StoreError::Query {
            operation: "foreign_keys",
            source,
        })
}

pub(crate) fn query_data_version(connection: &Connection) -> Result<i64, StoreError> {
    connection
        .query_row("PRAGMA data_version;", [], |row| row.get(0))
        .map_err(|source| StoreError::Query {
            operation: "data_version",
            source,
        })
}

pub(crate) fn query_schema_version(connection: &Connection) -> Result<SchemaVersion, StoreError> {
    let raw: i64 = connection
        .query_row(
            "SELECT COALESCE(MAX(version), 0) FROM schema_migrations;",
            [],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "schema_version",
            source,
        })?;
    let version = u32::try_from(raw).map_err(|_| StoreError::InvalidSchemaVersion { raw })?;
    Ok(SchemaVersion::new(version))
}
