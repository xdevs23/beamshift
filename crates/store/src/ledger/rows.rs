// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{Conversation, ConversationId, ConversationKind};
use beamshift_core::project::ProjectId;
use beamshift_core::worktree::WorktreeId;
use rusqlite::{Connection, Params, Row};

use super::error::LedgerError;
use super::spelling::StoredSpelling;
use crate::StoreError;

pub struct RawConversationRow {
    id: i64,
    project_id: Option<String>,
    parent_id: Option<i64>,
    inherited_block_count: i64,
    last_processed_block_id: i64,
    created_at: i64,
    board_notifications_enabled: bool,
    board_notifications_cursor: i64,
    conversation_kind: String,
    worktree_id: Option<String>,
    checkout_pruned: bool,
    in_tree: bool,
}

pub fn read_raw_conversation_row(row: &Row<'_>) -> rusqlite::Result<RawConversationRow> {
    Ok(RawConversationRow {
        id: row.get(0)?,
        project_id: row.get(1)?,
        parent_id: row.get(2)?,
        inherited_block_count: row.get(3)?,
        last_processed_block_id: row.get(4)?,
        created_at: row.get(5)?,
        board_notifications_enabled: row.get(6)?,
        board_notifications_cursor: row.get(7)?,
        conversation_kind: row.get(8)?,
        worktree_id: row.get(9)?,
        checkout_pruned: row.get(10)?,
        in_tree: row.get(11)?,
    })
}

pub fn parse_raw_conversation(raw: RawConversationRow) -> Result<Conversation, StoreError> {
    let kind = ConversationKind::parse_stored(&raw.conversation_kind)?;
    let project_id = match (kind, raw.project_id) {
        (ConversationKind::Scratch, None) => None,
        (
            ConversationKind::Manager | ConversationKind::Coding | ConversationKind::Subagent,
            Some(pid),
        ) => Some(ProjectId::new(pid)),
        (_, unexpected) => {
            return Err(LedgerError::InvalidStoredValue {
                column: "conversations.project_id",
                raw: unexpected.unwrap_or_else(|| String::from("NULL")),
            }
            .into());
        }
    };
    Ok(Conversation {
        id: ConversationId::new(raw.id),
        project_id,
        kind,
        worktree_id: raw.worktree_id.map(WorktreeId::new),
        checkout_pruned: raw.checkout_pruned,
        in_tree: raw.in_tree,
        parent_id: raw.parent_id.map(ConversationId::new),
        inherited_block_count: raw.inherited_block_count,
        last_processed_block_id: raw.last_processed_block_id,
        created_at: raw.created_at,
        board_notifications_enabled: raw.board_notifications_enabled,
        board_notifications_cursor: raw.board_notifications_cursor,
    })
}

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
