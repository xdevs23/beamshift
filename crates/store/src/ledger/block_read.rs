// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_core::ledger::{
    ApprovalDecisionKind, Block, BlockId, BlockKind, BlockPayload, ConversationId, GateOutcome,
    ReasoningEffort, RenderVersion, Role, StatusKind,
};
use rusqlite::{Connection, params};

use crate::StoreError;
use crate::ledger::LedgerError;
use crate::ledger::rows::query_rows;
use crate::ledger::spelling::StoredSpelling;

type StoredContent = (i64, BlockPayload);
type ContentReader = fn(&Connection, ConversationId) -> Result<Vec<StoredContent>, StoreError>;

const CONTENT_READERS: [ContentReader; 14] = [
    read_text,
    read_thinking,
    read_tool_calls,
    read_tool_results,
    read_tool_errors,
    read_gate_responses,
    read_approval_requests,
    read_approval_decisions,
    read_queued_user_messages,
    read_queued_removals,
    read_statuses,
    read_turn_errors,
    read_turn_retries,
    read_conversation_configs,
];

pub fn read_blocks(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<Block>, StoreError> {
    let mut contents: HashMap<i64, BlockPayload> = HashMap::new();
    for read in CONTENT_READERS {
        contents.extend(read(connection, conversation_id)?);
    }
    let headers = query_rows(
        connection,
        "list blocks",
        "SELECT b.id, b.block_type, b.frontend_visible, b.created_at
         FROM conversation_blocks AS cb
         JOIN blocks AS b ON b.id = cb.block_id
         WHERE cb.conversation_id = ?1
         ORDER BY b.id ASC;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, bool>(2)?,
                row.get::<_, i64>(3)?,
            ))
        },
    )?;
    headers
        .into_iter()
        .map(|(id, block_type, frontend_visible, created_at)| {
            let payload = contents
                .remove(&id)
                .ok_or(LedgerError::MissingBlockContent { block_id: id })?;
            if BlockKind::parse_stored(&block_type)? != payload.kind() {
                return Err(LedgerError::InvalidStoredValue {
                    column: BlockKind::COLUMN,
                    raw: block_type,
                }
                .into());
            }
            Ok(Block {
                id: BlockId::new(id),
                created_at,
                frontend_visible,
                payload,
            })
        })
        .collect()
}

fn read_text(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read text blocks",
        "SELECT c.block_id, c.role, c.content, c.queued_from
         FROM block_text AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<i64>>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, role, content, queued_from)| {
        Ok((
            id,
            BlockPayload::Text {
                role: Role::parse_stored(&role)?,
                content,
                queued_from: queued_from.map(BlockId::new),
            },
        ))
    })
    .collect()
}

fn read_thinking(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read thinking blocks",
        "SELECT c.block_id, c.content
         FROM block_thinking AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::Thinking {
                    content: row.get(1)?,
                },
            ))
        },
    )
}

fn read_tool_calls(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read tool call blocks",
        "SELECT c.block_id, c.call_id, c.name, c.input, c.interactive
         FROM block_tool_call AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::ToolCall {
                    call_id: row.get(1)?,
                    name: row.get(2)?,
                    input: row.get(3)?,
                    interactive: row.get(4)?,
                },
            ))
        },
    )
}

fn read_tool_results(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read tool result blocks",
        "SELECT c.block_id, c.call_id, c.source_block_id, c.content, c.render_version
         FROM block_tool_result AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, i64>(2)?,
                row.get::<_, String>(3)?,
                row.get::<_, i64>(4)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, call_id, source_block_id, content, render_version)| {
        let render_version =
            u32::try_from(render_version).map_err(|_| LedgerError::InvalidRenderVersion {
                raw: render_version,
            })?;
        Ok((
            id,
            BlockPayload::ToolResult {
                call_id,
                source_block_id: BlockId::new(source_block_id),
                content,
                render_version: RenderVersion::new(render_version),
            },
        ))
    })
    .collect()
}

fn read_tool_errors(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read tool error blocks",
        "SELECT c.block_id, c.call_id, c.source_block_id, c.message
         FROM block_tool_error AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::ToolError {
                    call_id: row.get(1)?,
                    source_block_id: BlockId::new(row.get(2)?),
                    message: row.get(3)?,
                },
            ))
        },
    )
}

fn read_gate_responses(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read gate response blocks",
        "SELECT c.block_id, c.call_block_id, c.outcome, c.reason
         FROM block_gate_response AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, call_block_id, outcome, reason)| {
        Ok((
            id,
            BlockPayload::GateResponse {
                call_block_id: BlockId::new(call_block_id),
                outcome: GateOutcome::parse_stored(&outcome)?,
                reason,
            },
        ))
    })
    .collect()
}

fn read_approval_requests(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read approval request blocks",
        "SELECT c.block_id, c.call_block_id, c.target, c.reason
         FROM block_approval_request AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::ApprovalRequest {
                    call_block_id: BlockId::new(row.get(1)?),
                    target: row.get(2)?,
                    reason: row.get(3)?,
                },
            ))
        },
    )
}

fn read_approval_decisions(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read approval decision blocks",
        "SELECT c.block_id, c.for_block_id, c.decision, c.user_reason, c.system_reason, c.auto
         FROM block_approval_decision AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, i64>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, Option<String>>(3)?,
                row.get::<_, Option<String>>(4)?,
                row.get::<_, bool>(5)?,
            ))
        },
    )?
    .into_iter()
    .map(
        |(id, for_block_id, decision, user_reason, system_reason, auto)| {
            Ok((
                id,
                BlockPayload::ApprovalDecision {
                    for_block_id: BlockId::new(for_block_id),
                    decision: ApprovalDecisionKind::parse_stored(&decision)?,
                    user_reason,
                    system_reason,
                    auto,
                },
            ))
        },
    )
    .collect()
}

fn read_queued_user_messages(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read queued user message blocks",
        "SELECT c.block_id, c.content
         FROM block_queued_user AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::QueuedUserMessage {
                    content: row.get(1)?,
                },
            ))
        },
    )
}

fn read_queued_removals(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read queued removal blocks",
        "SELECT c.block_id, c.queued_block_id
         FROM block_queued_removed AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::QueuedRemoved {
                    queued_block_id: BlockId::new(row.get(1)?),
                },
            ))
        },
    )
}

fn read_statuses(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read status blocks",
        "SELECT c.block_id, c.kind, c.detail
         FROM block_status AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, Option<String>>(2)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, kind, detail)| {
        Ok((
            id,
            BlockPayload::Status {
                kind: StatusKind::parse_stored(&kind)?,
                detail,
            },
        ))
    })
    .collect()
}

fn read_turn_errors(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read turn error blocks",
        "SELECT c.block_id, c.message
         FROM block_turn_error AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::TurnError {
                    message: row.get(1)?,
                },
            ))
        },
    )
}

fn read_turn_retries(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read turn retry blocks",
        "SELECT c.block_id, c.for_error_block_id
         FROM block_turn_retry AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get(0)?,
                BlockPayload::TurnRetry {
                    for_error_block_id: BlockId::new(row.get(1)?),
                },
            ))
        },
    )
}

fn read_conversation_configs(
    connection: &Connection,
    conversation_id: ConversationId,
) -> Result<Vec<StoredContent>, StoreError> {
    query_rows(
        connection,
        "read conversation config blocks",
        "SELECT c.block_id, c.harness, c.model, c.reasoning_effort
         FROM block_conversation_config AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1;",
        params![conversation_id.as_i64()],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, String>(3)?,
            ))
        },
    )?
    .into_iter()
    .map(|(id, harness, model, reasoning_effort)| {
        Ok((
            id,
            BlockPayload::ConversationConfig {
                harness,
                model,
                reasoning_effort: ReasoningEffort::parse_stored(&reasoning_effort)?,
            },
        ))
    })
    .collect()
}
