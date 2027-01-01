// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{Conversation, ConversationId, ConversationKind};
use beamshift_core::project::ProjectId;
use beamshift_core::worktree::WorktreeId;
use rusqlite::{Connection, Params, Row};

use crate::StoreError;
use crate::ledger::LedgerError;
use crate::ledger::spelling::StoredSpelling;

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

pub(super) struct RawConversationRow {
    pub(super) id: i64,
    pub(super) project_id: Option<String>,
    pub(super) conversation_kind: String,
    pub(super) worktree_id: Option<String>,
    pub(super) parent_id: Option<i64>,
    pub(super) inherited_block_count: i64,
    pub(super) last_processed_block_id: i64,
    pub(super) created_at: i64,
    pub(super) board_notifications_enabled: bool,
    pub(super) board_notifications_cursor: i64,
    pub(super) checkout_pruned: bool,
    pub(super) in_tree: bool,
}

pub(super) fn parse_raw_conversation(raw: RawConversationRow) -> Result<Conversation, StoreError> {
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
