// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::attachment::StoredAttachment;
use beamshift_core::ledger::{
    BlockId, BlockPayload, BlockRef, ConversationId, InjectedContextItem, NewBlock,
    SkillInjectionPhase,
};
use beamshift_core::schedule::ScheduleId;
use beamshift_core::subagent::SubagentId;
use rusqlite::{Connection, ErrorCode, ToSql, params};

use crate::StoreError;
use crate::ledger::LedgerError;
use crate::ledger::rows::execute;
use crate::ledger::spelling::{StoredSpelling, encode_status};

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
const INSERT_ATTACHMENT: &str = "INSERT INTO block_attachment
    (block_id, role, storage_name, display_name, media_type, size_bytes, queued_from_block_id)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7);";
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
const INSERT_QUEUED_ATTACHMENT: &str = "INSERT INTO block_queued_attachment
    (block_id, position, storage_name, display_name, media_type, size_bytes)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6);";
const INSERT_QUEUED_REMOVED: &str = "INSERT INTO block_queued_removed (block_id, queued_block_id)
    VALUES (?1, ?2);";
const INSERT_STATUS: &str = "INSERT INTO block_status (block_id, kind, detail)
    VALUES (?1, ?2, ?3);";
const INSERT_TURN_ERROR: &str = "INSERT INTO block_turn_error (block_id, message)
    VALUES (?1, ?2);";
const INSERT_TURN_RETRY: &str = "INSERT INTO block_turn_retry (block_id, for_error_block_id)
    VALUES (?1, ?2);";
const INSERT_CONVERSATION_CONFIG: &str = "INSERT INTO block_conversation_config
    (block_id, harness, model, reasoning_effort) VALUES (?1, ?2, ?3, ?4);";
const INSERT_SCHEDULED_WAKE: &str = "INSERT INTO block_scheduled_wake
    (block_id, schedule_id, label, prompt, fired_at) VALUES (?1, ?2, ?3, ?4, ?5);";
const INSERT_BOARD_NOTIFICATION: &str = "INSERT INTO block_board_notification
    (block_id, from_cursor, to_cursor, event_count, markdown, delivered_at)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6);";
const INSERT_SUBAGENT_NOTIFICATION: &str = "INSERT INTO block_subagent_notification
    (block_id, subagent_id, role, status, summary, notified_at)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6);";
const INSERT_TITLE: &str = "INSERT INTO block_title
    (block_id, title, source, source_block_id)
    VALUES (?1, ?2, ?3, ?4);";
const INSERT_SLASH_COMMAND: &str = "INSERT INTO block_slash_command
    (block_id, name, args, harness)
    VALUES (?1, ?2, ?3, ?4);";
const INSERT_COMMAND_OUTPUT: &str = "INSERT INTO block_command_output
    (block_id, content, is_error)
    VALUES (?1, ?2, ?3);";
const INSERT_SYSTEM_PROMPT: &str = "INSERT INTO block_system_prompt (block_id, content)
    VALUES (?1, ?2);";
const INSERT_SKILL_INJECTION: &str = "INSERT INTO block_skill_injection (block_id, phase)
    VALUES (?1, ?2);";
const INSERT_SKILL_INJECTION_ITEM: &str = "INSERT INTO block_skill_injection_items
    (block_id, item_order, item_id, title, kind, content)
    VALUES (?1, ?2, ?3, ?4, ?5, ?6);";

fn insert_content(
    conn: &Connection,
    id: BlockId,
    payload: &BlockPayload,
) -> Result<(), StoreError> {
    let id = id.as_i64();
    let inserted = match payload {
        BlockPayload::Text { .. } => insert_text(conn, id, payload),
        BlockPayload::Attachment { .. } => insert_attachment(conn, id, payload),
        BlockPayload::Thinking { content } => insert_row(conn, INSERT_THINKING, &[&id, content]),
        BlockPayload::ToolCall { .. }
        | BlockPayload::ToolResult { .. }
        | BlockPayload::ToolError { .. } => insert_tool(conn, id, payload),
        BlockPayload::GateResponse { .. }
        | BlockPayload::ApprovalRequest { .. }
        | BlockPayload::ApprovalDecision { .. } => insert_approval(conn, id, payload),
        BlockPayload::QueuedUserMessage {
            content,
            attachments,
        } => insert_queued_user(conn, id, content, attachments),
        BlockPayload::QueuedRemoved { queued_block_id } => insert_row(
            conn,
            INSERT_QUEUED_REMOVED,
            &[&id, &queued_block_id.as_i64()],
        ),
        BlockPayload::Status { kind } => {
            let (kind_spelling, detail) = encode_status(kind);
            insert_row(conn, INSERT_STATUS, &[&id, &kind_spelling, &detail])
        }
        BlockPayload::TurnError { message } => insert_row(conn, INSERT_TURN_ERROR, &[&id, message]),
        BlockPayload::TurnRetry { for_error_block_id } => insert_row(
            conn,
            INSERT_TURN_RETRY,
            &[&id, &for_error_block_id.as_i64()],
        ),
        BlockPayload::SystemPrompt { content } => {
            insert_row(conn, INSERT_SYSTEM_PROMPT, &[&id, content])
        }
        BlockPayload::SkillInjection { phase, items } => {
            insert_skill_injection(conn, id, *phase, items)
        }
        BlockPayload::ConversationConfig { .. }
        | BlockPayload::ScheduledWake { .. }
        | BlockPayload::BoardNotification { .. }
        | BlockPayload::SubagentNotification { .. }
        | BlockPayload::Title { .. }
        | BlockPayload::SlashCommand { .. }
        | BlockPayload::CommandOutput { .. } => insert_metadata(conn, id, payload),
    }?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert block content",
            expected: 1,
            actual: inserted,
        });
    }
    Ok(())
}

fn insert_metadata(
    conn: &Connection,
    id: i64,
    payload: &BlockPayload,
) -> Result<usize, StoreError> {
    match payload {
        BlockPayload::ConversationConfig {
            harness,
            model,
            reasoning_effort,
        } => insert_row(
            conn,
            INSERT_CONVERSATION_CONFIG,
            &[&id, harness, model, &reasoning_effort.spelling()],
        ),
        BlockPayload::ScheduledWake {
            schedule_id,
            label,
            prompt,
            fired_at,
        } => insert_row(
            conn,
            INSERT_SCHEDULED_WAKE,
            &[
                &id,
                &schedule_id.map(ScheduleId::as_i64),
                label,
                prompt,
                fired_at,
            ],
        ),
        BlockPayload::BoardNotification {
            from_cursor,
            to_cursor,
            event_count,
            markdown,
            delivered_at,
        } => insert_row(
            conn,
            INSERT_BOARD_NOTIFICATION,
            &[
                &id,
                from_cursor,
                to_cursor,
                &i64::from(*event_count),
                markdown,
                delivered_at,
            ],
        ),
        BlockPayload::SubagentNotification {
            subagent_id,
            role,
            status,
            summary,
            notified_at,
        } => insert_row(
            conn,
            INSERT_SUBAGENT_NOTIFICATION,
            &[
                &id,
                &subagent_id.map(SubagentId::as_i64),
                role,
                &status.as_str(),
                summary,
                notified_at,
            ],
        ),
        BlockPayload::Title {
            title,
            source,
            source_block_id,
        } => insert_row(
            conn,
            INSERT_TITLE,
            &[
                &id,
                title,
                &source.spelling(),
                &source_block_id.map(BlockId::as_i64),
            ],
        ),
        BlockPayload::SlashCommand {
            name,
            args,
            harness,
        } => insert_row(conn, INSERT_SLASH_COMMAND, &[&id, name, args, harness]),
        BlockPayload::CommandOutput { content, is_error } => {
            insert_row(conn, INSERT_COMMAND_OUTPUT, &[&id, content, is_error])
        }
        _ => Ok(0),
    }
}

fn insert_text(conn: &Connection, id: i64, payload: &BlockPayload) -> Result<usize, StoreError> {
    if let BlockPayload::Text {
        role,
        content,
        queued_from,
    } = payload
    {
        return insert_row(
            conn,
            INSERT_TEXT,
            &[
                &id,
                &role.spelling(),
                content,
                &queued_from.map(BlockId::as_i64),
            ],
        );
    }
    Ok(0)
}

fn insert_attachment(
    conn: &Connection,
    id: i64,
    payload: &BlockPayload,
) -> Result<usize, StoreError> {
    if let BlockPayload::Attachment {
        role,
        attachment,
        queued_from,
    } = payload
    {
        let size_bytes = encode_size_bytes(attachment.size_bytes)?;
        return insert_row(
            conn,
            INSERT_ATTACHMENT,
            &[
                &id,
                &role.spelling(),
                &attachment.storage_name,
                &attachment.display_name,
                &attachment.media_type,
                &size_bytes,
                &queued_from.map(BlockId::as_i64),
            ],
        );
    }
    Ok(0)
}

fn insert_queued_user(
    conn: &Connection,
    id: i64,
    content: &str,
    attachments: &[StoredAttachment],
) -> Result<usize, StoreError> {
    let inserted = insert_row(conn, INSERT_QUEUED_USER, &[&id, &content])?;
    for (position, attachment) in attachments.iter().enumerate() {
        let pos = i64::try_from(position)
            .map_err(|_| LedgerError::AttachmentPositionOverflow { raw: position })?;
        let size_bytes = encode_size_bytes(attachment.size_bytes)?;
        let att_inserted = insert_row(
            conn,
            INSERT_QUEUED_ATTACHMENT,
            &[
                &id,
                &pos,
                &attachment.storage_name,
                &attachment.display_name,
                &attachment.media_type,
                &size_bytes,
            ],
        )?;
        if att_inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert queued attachment",
                expected: 1,
                actual: att_inserted,
            });
        }
    }
    Ok(inserted)
}

fn insert_skill_injection(
    conn: &Connection,
    id: i64,
    phase: SkillInjectionPhase,
    items: &[InjectedContextItem],
) -> Result<usize, StoreError> {
    let inserted = insert_row(conn, INSERT_SKILL_INJECTION, &[&id, &phase.spelling()])?;
    for (item_order, item) in items.iter().enumerate() {
        let order = i64::try_from(item_order)
            .map_err(|_| LedgerError::SkillInjectionItemOrderOverflow { raw: item_order })?;
        let item_inserted = insert_row(
            conn,
            INSERT_SKILL_INJECTION_ITEM,
            &[
                &id,
                &order,
                &item.id,
                &item.title,
                &item.kind.spelling(),
                &item.content,
            ],
        )?;
        if item_inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert skill injection item",
                expected: 1,
                actual: item_inserted,
            });
        }
    }
    Ok(inserted)
}

fn encode_size_bytes(raw: u64) -> Result<i64, StoreError> {
    i64::try_from(raw).map_err(|_| LedgerError::SizeBytesOverflow { raw }.into())
}

fn insert_tool(conn: &Connection, id: i64, payload: &BlockPayload) -> Result<usize, StoreError> {
    match payload {
        BlockPayload::ToolCall {
            call_id,
            name,
            input,
            interactive,
        } => insert_row(
            conn,
            INSERT_TOOL_CALL,
            &[&id, call_id, name, input, interactive],
        ),
        BlockPayload::ToolResult {
            call_id,
            source_block_id,
            content,
            render_version,
        } => insert_row(
            conn,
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
        } => insert_row(
            conn,
            INSERT_TOOL_ERROR,
            &[&id, call_id, &source_block_id.as_i64(), message],
        ),
        _ => Ok(0),
    }
}

fn insert_approval(
    conn: &Connection,
    id: i64,
    payload: &BlockPayload,
) -> Result<usize, StoreError> {
    match payload {
        BlockPayload::GateResponse {
            call_block_id,
            outcome,
            reason,
        } => insert_row(
            conn,
            INSERT_GATE_RESPONSE,
            &[&id, &call_block_id.as_i64(), &outcome.spelling(), reason],
        ),
        BlockPayload::ApprovalRequest {
            call_block_id,
            target,
            reason,
        } => insert_row(
            conn,
            INSERT_APPROVAL_REQUEST,
            &[&id, &call_block_id.as_i64(), target, reason],
        ),
        BlockPayload::ApprovalDecision {
            for_block_id,
            decision,
            user_reason,
            system_reason,
            auto,
        } => insert_row(
            conn,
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
        _ => Ok(0),
    }
}

fn insert_row(
    connection: &Connection,
    sql: &str,
    values: &[&dyn ToSql],
) -> Result<usize, StoreError> {
    execute(connection, "insert block content", sql, values)
}
