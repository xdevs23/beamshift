// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{BlockId, BlockRef, ConversationId, NewBlock};
use rusqlite::{Connection, ErrorCode, params};

use crate::StoreError;
use crate::ledger::LedgerError;
use crate::ledger::block_insert_payloads::insert_content;
use crate::ledger::rows::execute;
use crate::ledger::spelling::StoredSpelling;

pub fn insert_blocks(
    connection: &Connection,
    conversation_id: ConversationId,
    blocks: &[NewBlock],
    now: i64,
) -> Result<Vec<BlockId>, StoreError> {
    let mut placed = Vec::with_capacity(blocks.len());
    for block in blocks {
        let id = insert_block(connection, conversation_id, block, &placed, now)?;
        placed.push(id);
    }
    Ok(placed)
}

pub fn insert_block(
    connection: &Connection,
    conversation_id: ConversationId,
    block: &NewBlock,
    placed: &[BlockId],
    now: i64,
) -> Result<BlockId, StoreError> {
    let payload = block
        .payload
        .clone()
        .try_map_refs(|reference| resolve_ref(connection, conversation_id, placed, reference))?;
    let inserted = execute(
        connection,
        "insert block",
        "INSERT INTO blocks (block_type, frontend_visible, created_at) VALUES (?1, ?2, ?3);",
        params![payload.kind().spelling(), block.frontend_visible, now],
    )?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert block",
            expected: 1,
            actual: inserted,
        });
    }
    let id = BlockId::new(connection.last_insert_rowid());
    insert_content(connection, id, &payload)?;
    let joined = connection
        .execute(
            "INSERT INTO conversation_blocks (conversation_id, block_id) VALUES (?1, ?2);",
            params![conversation_id.as_i64(), id.as_i64()],
        )
        .map_err(|source| map_membership_error(conversation_id, source))?;
    if joined != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "add block to conversation",
            expected: 1,
            actual: joined,
        });
    }
    Ok(id)
}

fn resolve_ref(
    connection: &Connection,
    conversation_id: ConversationId,
    placed: &[BlockId],
    reference: BlockRef,
) -> Result<BlockId, StoreError> {
    match reference {
        BlockRef::InBatch(index) => placed
            .get(index)
            .copied()
            .ok_or_else(|| LedgerError::ForwardBatchReference { index }.into()),
        BlockRef::Stored(block_id) => {
            let member: bool = connection
                .query_row(
                    "SELECT EXISTS(
                        SELECT 1 FROM conversation_blocks
                        WHERE conversation_id = ?1 AND block_id = ?2
                    );",
                    params![conversation_id.as_i64(), block_id.as_i64()],
                    |row| row.get(0),
                )
                .map_err(|source| StoreError::Query {
                    operation: "check referenced block",
                    source,
                })?;
            if member {
                Ok(block_id)
            } else {
                Err(LedgerError::ReferenceOutsideConversation {
                    conversation_id: conversation_id.as_i64(),
                    block_id: block_id.as_i64(),
                }
                .into())
            }
        }
    }
}

fn map_membership_error(conversation_id: ConversationId, source: rusqlite::Error) -> StoreError {
    if let rusqlite::Error::SqliteFailure(failure, _) = &source
        && failure.code == ErrorCode::ConstraintViolation
        && failure.extended_code == rusqlite::ffi::SQLITE_CONSTRAINT_TRIGGER
    {
        return LedgerError::BlockAlreadyAnswered {
            conversation_id: conversation_id.as_i64(),
        }
        .into();
    }
    StoreError::Query {
        operation: "add block to conversation",
        source,
    }
}
