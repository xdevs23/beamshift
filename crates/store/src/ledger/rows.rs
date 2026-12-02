// SPDX-License-Identifier: AGPL-3.0-only

use rusqlite::{Connection, Params, Row};

use crate::StoreError;

pub fn execute(
    connection: &Connection,
    operation: &'static str,
    sql: &str,
    params: impl Params,
) -> Result<usize, StoreError> {
    connection
        .execute(sql, params)
        .map_err(|source| StoreError::Query { operation, source })
}

pub fn query_rows<T>(
    connection: &Connection,
    operation: &'static str,
    sql: &str,
    params: impl Params,
    map_row: impl FnMut(&Row<'_>) -> rusqlite::Result<T>,
) -> Result<Vec<T>, StoreError> {
    let mut statement = connection
        .prepare(sql)
        .map_err(|source| StoreError::Query { operation, source })?;
    statement
        .query_map(params, map_row)
        .and_then(Iterator::collect)
        .map_err(|source| StoreError::Query { operation, source })
}
