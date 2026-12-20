// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{
    Awaiting, Block, BlockId, BlockPayload, BlockRef, Conversation, NewBlock, Role, StatusKind,
};

use crate::agency::Agency;

use crate::agency::ledger_facts::is_call_resolved;
use crate::agency::queue::unresumed_interrupt;
use crate::agency::ratchet::{self, CursorPosition, frontier_block};

const UNFINISHED_CALL_MESSAGE: &str =
    "This tool call did not run to completion because the turn ended with an error.";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RecoverableTail {
    TurnError { block_id: BlockId },
    Interrupted { block_id: BlockId },
    UnansweredTrigger { block_id: BlockId },
}

impl RecoverableTail {
    #[must_use]
    pub const fn block_id(self) -> BlockId {
        match self {
            Self::TurnError { block_id }
            | Self::Interrupted { block_id }
            | Self::UnansweredTrigger { block_id } => block_id,
        }
    }
}

#[must_use]
pub fn unresolved_tool_error_batch(blocks: &[Block], message: &str) -> Vec<NewBlock> {
    blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolCall { call_id, .. } if !is_call_resolved(blocks, block.id) => {
                Some(NewBlock::visible(BlockPayload::ToolError {
                    call_id: call_id.clone(),
                    source_block_id: block.id.into(),
                    message: message.to_owned(),
                }))
            }
            _ => None,
        })
        .collect()
}

#[must_use]
pub fn turn_error_batch(blocks: &[Block], error_message: String) -> Vec<NewBlock> {
    let mut batch = unresolved_tool_error_batch(blocks, UNFINISHED_CALL_MESSAGE);
    batch.push(NewBlock::visible(BlockPayload::TurnError {
        message: error_message,
    }));
    batch
}

#[must_use]
pub fn turn_retry_block(target_block_id: BlockId) -> NewBlock {
    NewBlock::hidden(BlockPayload::TurnRetry {
        for_error_block_id: BlockRef::Stored(target_block_id),
    })
}

fn is_turn_trigger(block: &Block) -> bool {
    matches!(
        block.payload,
        BlockPayload::Text {
            role: Role::User,
            ..
        } | BlockPayload::Attachment {
            role: Role::User,
            ..
        } | BlockPayload::SlashCommand { .. }
            | BlockPayload::ScheduledWake { .. }
            | BlockPayload::BoardNotification { .. }
            | BlockPayload::SubagentNotification { .. }
    )
}

fn has_preceding_trigger(blocks: &[Block], before_id: BlockId) -> bool {
    blocks
        .iter()
        .any(|candidate| candidate.id < before_id && is_turn_trigger(candidate))
}

#[must_use]
pub fn recoverable_tail(conversation: &Conversation, blocks: &[Block]) -> Option<RecoverableTail> {
    let plan = ratchet::evaluate(conversation, blocks);
    if !matches!(plan.position, CursorPosition::AtTail { .. }) {
        return None;
    }
    let frontier = frontier_block(blocks)?;
    match &frontier.payload {
        BlockPayload::TurnError { .. } => {
            has_preceding_trigger(blocks, frontier.id).then_some(RecoverableTail::TurnError {
                block_id: frontier.id,
            })
        }
        BlockPayload::Status {
            kind: StatusKind::Interrupted { .. },
        } => has_preceding_trigger(blocks, frontier.id).then_some(RecoverableTail::Interrupted {
            block_id: frontier.id,
        }),
        BlockPayload::TurnRetry { .. } => has_preceding_trigger(blocks, frontier.id).then_some(
            RecoverableTail::UnansweredTrigger {
                block_id: frontier.id,
            },
        ),
        BlockPayload::ScheduledWake { .. }
        | BlockPayload::BoardNotification { .. }
        | BlockPayload::SubagentNotification { .. } => {
            if let Some(interrupt_id) = unresumed_interrupt(conversation, blocks) {
                has_preceding_trigger(blocks, interrupt_id).then_some(
                    RecoverableTail::Interrupted {
                        block_id: interrupt_id,
                    },
                )
            } else {
                Some(RecoverableTail::UnansweredTrigger {
                    block_id: frontier.id,
                })
            }
        }
        BlockPayload::SlashCommand { .. } => (frontier.awaiting(blocks) == Some(Awaiting::Model))
            .then_some(RecoverableTail::UnansweredTrigger {
                block_id: frontier.id,
            }),
        BlockPayload::Text {
            role: Role::User | Role::Tool,
            ..
        }
        | BlockPayload::Attachment {
            role: Role::User | Role::Tool,
            ..
        }
        | BlockPayload::ToolResult { .. }
        | BlockPayload::ToolError { .. } => Some(RecoverableTail::UnansweredTrigger {
            block_id: frontier.id,
        }),
        _ => None,
    }
}

#[must_use]
pub fn interrupted_recovery_batch(
    conversation: &Conversation,
    blocks: &[Block],
    unresolved_tool_message: &str,
) -> Vec<NewBlock> {
    let plan = ratchet::evaluate(conversation, blocks);
    if matches!(plan.position, CursorPosition::Parked { .. }) {
        return Vec::new();
    }
    let mut batch = unresolved_tool_error_batch(blocks, unresolved_tool_message);
    if !batch.is_empty() || plan.fires_model_turn() {
        batch.push(NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        }));
    }
    batch
}
