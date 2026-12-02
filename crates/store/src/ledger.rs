// SPDX-License-Identifier: AGPL-3.0-only

mod block_insert;
mod block_read;
mod error;
mod rows;
mod spelling;
mod streaming;

use beamshift_core::ledger::{
    Block, BlockId, CasOutcome, Conversation, ConversationId, CursorAdvance, LedgerStore, NewBlock,
    ObservedState, StandingGrant, StandingMode, StreamId, StreamingDelta, StreamingTail,
};
use beamshift_core::project::ProjectId;
use rusqlite::{Connection, OptionalExtension, Row, params};

pub use error::LedgerError;

use crate::goals::ensure_project_exists;
use crate::ledger::rows::{execute, query_rows};
use crate::ledger::spelling::StoredSpelling;
use crate::{SqliteStore, StoreError, unix_millis_now};

impl LedgerStore for SqliteStore {
    type Error = StoreError;

    fn create_conversation(&self, project_id: &ProjectId) -> Result<Conversation, Self::Error> {
        let project_id = project_id.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            ensure_project_exists(tx, &project_id)?;
            let _inserted = execute(
                tx,
                "insert conversation",
                "INSERT INTO conversations
                    (project_id, parent_id, inherited_block_count, last_processed_block_id, created_at)
                 VALUES (?1, NULL, 0, 0, ?2);",
                params![project_id.as_str(), now],
            )?;
            Ok(Conversation {
                id: ConversationId::new(tx.last_insert_rowid()),
                project_id,
                parent_id: None,
                inherited_block_count: 0,
                last_processed_block_id: 0,
                created_at: now,
            })
        })
    }

    fn get_conversation(&self, id: ConversationId) -> Result<Option<Conversation>, Self::Error> {
        self.with_connection(move |connection| query_conversation(connection, id))
    }

    fn list_conversations(&self, project_id: &ProjectId) -> Result<Vec<Conversation>, Self::Error> {
        let project_id = project_id.clone();
        self.with_connection(move |connection| {
            query_rows(
                connection,
                "list conversations",
                "SELECT id, project_id, parent_id, inherited_block_count, last_processed_block_id,
                        created_at
                 FROM conversations
                 WHERE project_id = ?1
                 ORDER BY id ASC;",
                params![project_id.as_str()],
                map_conversation_row,
            )
        })
    }

    fn fork_conversation(&self, parent_id: ConversationId) -> Result<Conversation, Self::Error> {
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let parent = query_conversation(tx, parent_id)?.ok_or(
                LedgerError::ConversationNotFound {
                    id: parent_id.as_i64(),
                },
            )?;
            let inherited_block_count = conversation_tail(tx, parent_id)?;
            let _inserted = execute(
                tx,
                "insert forked conversation",
                "INSERT INTO conversations
                    (project_id, parent_id, inherited_block_count, last_processed_block_id, created_at)
                 VALUES (?1, ?2, ?3, ?4, ?5);",
                params![
                    parent.project_id.as_str(),
                    parent_id.as_i64(),
                    inherited_block_count,
                    parent.last_processed_block_id,
                    now
                ],
            )?;
            let child_id = ConversationId::new(tx.last_insert_rowid());
            let _shared = execute(
                tx,
                "share parent blocks with fork",
                "INSERT INTO conversation_blocks (conversation_id, block_id)
                 SELECT ?1, block_id FROM conversation_blocks
                 WHERE conversation_id = ?2
                 ORDER BY block_id ASC;",
                params![child_id.as_i64(), parent_id.as_i64()],
            )?;
            Ok(Conversation {
                id: child_id,
                project_id: parent.project_id,
                parent_id: Some(parent_id),
                inherited_block_count,
                last_processed_block_id: parent.last_processed_block_id,
                created_at: now,
            })
        })
    }

    fn list_blocks(&self, id: ConversationId) -> Result<Vec<Block>, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            block_read::read_blocks(connection, id)
        })
    }

    fn list_streaming_tails(&self, id: ConversationId) -> Result<Vec<StreamingTail>, Self::Error> {
        self.with_connection(move |connection| {
            ensure_conversation_exists(connection, id)?;
            streaming::list_tails(connection, id)
        })
    }

    fn advance_cursor(
        &self,
        id: ConversationId,
        to: BlockId,
    ) -> Result<CursorAdvance, Self::Error> {
        self.transact(move |tx| {
            let advanced = execute(
                tx,
                "advance cursor",
                "UPDATE conversations SET last_processed_block_id = ?2
                 WHERE id = ?1 AND last_processed_block_id < ?2;",
                params![id.as_i64(), to.as_i64()],
            )?;
            if advanced > 0 {
                return Ok(CursorAdvance::Advanced);
            }
            ensure_conversation_exists(tx, id)?;
            Ok(CursorAdvance::AlreadyAtOrPast)
        })
    }

    fn append_blocks(
        &self,
        id: ConversationId,
        blocks: &[NewBlock],
    ) -> Result<Vec<BlockId>, Self::Error> {
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            ensure_conversation_exists(tx, id)?;
            block_insert::insert_blocks(tx, id, &blocks, now)
        })
    }

    fn append_blocks_if_unchanged(
        &self,
        id: ConversationId,
        observed: ObservedState,
        blocks: &[NewBlock],
    ) -> Result<CasOutcome, Self::Error> {
        let blocks = blocks.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            let current = ObservedState {
                tail_block_id: conversation_tail(tx, id)?,
                cursor_block_id: query_conversation(tx, id)?
                    .ok_or(LedgerError::ConversationNotFound { id: id.as_i64() })?
                    .last_processed_block_id,
            };
            if current != observed {
                return Ok(CasOutcome::Stale {
                    current_tail: current.tail_block_id,
                    current_cursor: current.cursor_block_id,
                });
            }
            block_insert::insert_blocks(tx, id, &blocks, now).map(CasOutcome::Appended)
        })
    }

    fn upsert_streaming_tail(
        &self,
        id: ConversationId,
        delta: &StreamingDelta,
    ) -> Result<StreamingTail, Self::Error> {
        let delta = delta.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            ensure_conversation_exists(tx, id)?;
            streaming::upsert_tail(tx, id, &delta, now)
        })
    }

    fn finalize_streaming_block(
        &self,
        id: ConversationId,
        stream_id: &StreamId,
        block: &NewBlock,
    ) -> Result<BlockId, Self::Error> {
        let stream_id = stream_id.clone();
        let block = block.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            ensure_conversation_exists(tx, id)?;
            streaming::delete_tail(tx, id, &stream_id, block.payload.kind())?;
            block_insert::insert_block(tx, id, &block, &[], now)
        })
    }

    fn set_standing_grant(
        &self,
        project_id: &ProjectId,
        scope_key: &str,
        mode: StandingMode,
    ) -> Result<StandingGrant, Self::Error> {
        let project_id = project_id.clone();
        let scope_key = scope_key.to_owned();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            ensure_project_exists(tx, &project_id)?;
            let _upserted = execute(
                tx,
                "set standing grant",
                "INSERT INTO standing_grants (project_id, scope_key, mode, updated_at)
                 VALUES (?1, ?2, ?3, ?4)
                 ON CONFLICT(project_id, scope_key) DO UPDATE
                 SET mode = excluded.mode, updated_at = excluded.updated_at;",
                params![project_id.as_str(), scope_key, mode.spelling(), now],
            )?;
            Ok(StandingGrant {
                project_id,
                scope_key,
                mode,
                updated_at: now,
            })
        })
    }

    fn get_standing_grant(
        &self,
        project_id: &ProjectId,
        scope_key: &str,
    ) -> Result<Option<StandingGrant>, Self::Error> {
        let project_id = project_id.clone();
        let scope_key = scope_key.to_owned();
        self.with_connection(move |connection| {
            let stored: Option<(String, i64)> = connection
                .query_row(
                    "SELECT mode, updated_at FROM standing_grants
                     WHERE project_id = ?1 AND scope_key = ?2;",
                    params![project_id.as_str(), scope_key],
                    |row| Ok((row.get(0)?, row.get(1)?)),
                )
                .optional()
                .map_err(|source| StoreError::Query {
                    operation: "get standing grant",
                    source,
                })?;
            stored
                .map(|(mode, updated_at)| {
                    Ok(StandingGrant {
                        mode: StandingMode::parse_stored(&mode)?,
                        project_id,
                        scope_key,
                        updated_at,
                    })
                })
                .transpose()
        })
    }
}

fn query_conversation(
    connection: &Connection,
    id: ConversationId,
) -> Result<Option<Conversation>, StoreError> {
    connection
        .query_row(
            "SELECT id, project_id, parent_id, inherited_block_count, last_processed_block_id,
                    created_at
             FROM conversations
             WHERE id = ?1;",
            params![id.as_i64()],
            map_conversation_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get conversation",
            source,
        })
}

fn ensure_conversation_exists(
    connection: &Connection,
    id: ConversationId,
) -> Result<(), StoreError> {
    let exists: bool = connection
        .query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1);",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "check conversation exists",
            source,
        })?;
    if exists {
        Ok(())
    } else {
        Err(LedgerError::ConversationNotFound { id: id.as_i64() }.into())
    }
}

fn conversation_tail(connection: &Connection, id: ConversationId) -> Result<i64, StoreError> {
    connection
        .query_row(
            "SELECT COALESCE(MAX(block_id), 0) FROM conversation_blocks WHERE conversation_id = ?1;",
            params![id.as_i64()],
            |row| row.get(0),
        )
        .map_err(|source| StoreError::Query {
            operation: "read conversation tail",
            source,
        })
}

fn map_conversation_row(row: &Row<'_>) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        id: ConversationId::new(row.get(0)?),
        project_id: ProjectId::new(row.get::<_, String>(1)?),
        parent_id: row.get::<_, Option<i64>>(2)?.map(ConversationId::new),
        inherited_block_count: row.get(3)?,
        last_processed_block_id: row.get(4)?,
        created_at: row.get(5)?,
    })
}
