// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{BlockId, BlockPayload, BlockRef, ConversationId, NewBlock};
use rusqlite::{Connection, ErrorCode, ToSql, params};

use crate::StoreError;
use crate::ledger::LedgerError;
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
    let _inserted = execute(
        connection,
        "insert block",
        "INSERT INTO blocks (block_type, frontend_visible, created_at) VALUES (?1, ?2, ?3);",
        params![payload.kind().spelling(), block.frontend_visible, now],
    )?;
    let id = BlockId::new(connection.last_insert_rowid());
    insert_content(connection, id, &payload)?;
    let _joined = connection
        .execute(
            "INSERT INTO conversation_blocks (conversation_id, block_id) VALUES (?1, ?2);",
            params![conversation_id.as_i64(), id.as_i64()],
        )
        .map_err(|source| map_membership_error(conversation_id, source))?;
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

const INSERT_TEXT: &str = "INSERT INTO block_text (block_id, role, content, queued_from)
    VALUES (?1, ?2, ?3, ?4);";
const INSERT_THINKING: &str = "INSERT INTO block_thinking (block_id, content) VALUES (?1, ?2);";
const INSERT_TOOL_CALL: &str = "INSERT INTO block_tool_call
    (block_id, call_id, name, input, interactive) VALUES (?1, ?2, ?3, ?4, ?5);";
const INSERT_TOOL_RESULT: &str = "INSERT INTO block_tool_result
    (block_id, call_id, source_block_id, content, render_version) VALUES (?1, ?2, ?3, ?4, ?5);";
const INSERT_TOOL_ERROR: &str = "INSERT INTO block_tool_error
    (block_id, call_id, source_block_id, message) VALUES (?1, ?2, ?3, ?4);";
const INSERT_GATE_RESPONSE: &str = "INSERT INTO block_gate_response
    (block_id, call_block_id, outcome, reason) VALUES (?1, ?2, ?3, ?4);";
const INSERT_APPROVAL_REQUEST: &str = "INSERT INTO block_approval_request
    (block_id, call_block_id, target, reason) VALUES (?1, ?2, ?3, ?4);";
const INSERT_APPROVAL_DECISION: &str = "INSERT INTO block_approval_decision
    (block_id, for_block_id, decision, user_reason, system_reason, auto)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6);";
const INSERT_QUEUED_USER: &str = "INSERT INTO block_queued_user (block_id, content)
    VALUES (?1, ?2);";
const INSERT_QUEUED_REMOVED: &str = "INSERT INTO block_queued_removed (block_id, queued_block_id)
    VALUES (?1, ?2);";
const INSERT_STATUS: &str = "INSERT INTO block_status (block_id, kind, detail)
    VALUES (?1, ?2, ?3);";
const INSERT_TURN_ERROR: &str = "INSERT INTO block_turn_error (block_id, message)
    VALUES (?1, ?2);";
const INSERT_TURN_RETRY: &str = "INSERT INTO block_turn_retry (block_id, for_error_block_id)
    VALUES (?1, ?2);";

fn insert_content(
    connection: &Connection,
    id: BlockId,
    payload: &BlockPayload,
) -> Result<(), StoreError> {
    let id = id.as_i64();
    let insert =
        |sql: &str, values: &[&dyn ToSql]| execute(connection, "insert block content", sql, values);
    let _inserted = match payload {
        BlockPayload::Text {
            role,
            content,
            queued_from,
        } => insert(
            INSERT_TEXT,
            &[
                &id,
                &role.spelling(),
                content,
                &queued_from.map(BlockId::as_i64),
            ],
        ),
        BlockPayload::Thinking { content } => insert(INSERT_THINKING, &[&id, content]),
        BlockPayload::ToolCall {
            call_id,
            name,
            input,
            interactive,
        } => insert(INSERT_TOOL_CALL, &[&id, call_id, name, input, interactive]),
        BlockPayload::ToolResult {
            call_id,
            source_block_id,
            content,
            render_version,
        } => insert(
            INSERT_TOOL_RESULT,
            &[
                &id,
                call_id,
                &source_block_id.as_i64(),
                content,
                &i64::from(render_version.as_u32()),
            ],
        ),
        BlockPayload::ToolError {
            call_id,
            source_block_id,
            message,
        } => insert(
            INSERT_TOOL_ERROR,
            &[&id, call_id, &source_block_id.as_i64(), message],
        ),
        BlockPayload::GateResponse {
            call_block_id,
            outcome,
            reason,
        } => insert(
            INSERT_GATE_RESPONSE,
            &[&id, &call_block_id.as_i64(), &outcome.spelling(), reason],
        ),
        BlockPayload::ApprovalRequest {
            call_block_id,
            target,
            reason,
        } => insert(
            INSERT_APPROVAL_REQUEST,
            &[&id, &call_block_id.as_i64(), target, reason],
        ),
        BlockPayload::ApprovalDecision {
            for_block_id,
            decision,
            user_reason,
            system_reason,
            auto,
        } => insert(
            INSERT_APPROVAL_DECISION,
            &[
                &id,
                &for_block_id.as_i64(),
                &decision.spelling(),
                user_reason,
                system_reason,
                auto,
            ],
        ),
        BlockPayload::QueuedUserMessage { content } => insert(INSERT_QUEUED_USER, &[&id, content]),
        BlockPayload::QueuedRemoved { queued_block_id } => {
            insert(INSERT_QUEUED_REMOVED, &[&id, &queued_block_id.as_i64()])
        }
        BlockPayload::Status { kind, detail } => {
            insert(INSERT_STATUS, &[&id, &kind.spelling(), detail])
        }
        BlockPayload::TurnError { message } => insert(INSERT_TURN_ERROR, &[&id, message]),
        BlockPayload::TurnRetry { for_error_block_id } => {
            insert(INSERT_TURN_RETRY, &[&id, &for_error_block_id.as_i64()])
        }
    }?;
    Ok(())
}
