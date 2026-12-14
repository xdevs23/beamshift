// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{Block, BlockPayload, Conversation, NewBlock, StatusKind};

use crate::agency::ledger_facts::is_call_resolved;
use crate::agency::ratchet::{self, CursorPosition};

const UNFINISHED_CALL_MESSAGE: &str =
    "This tool call did not run to completion because the turn ended with an error.";

/// Closes every unresolved tool call of `blocks` with a tool error, then records the turn error.
#[must_use]
pub fn turn_error_batch(blocks: &[Block], error_message: String) -> Vec<NewBlock> {
    blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolCall { call_id, .. } if !is_call_resolved(blocks, block.id) => {
                Some(NewBlock::visible(BlockPayload::ToolError {
                    call_id: call_id.clone(),
                    source_block_id: block.id.into(),
                    message: UNFINISHED_CALL_MESSAGE.to_owned(),
                }))
            }
            _ => None,
        })
        .chain([NewBlock::visible(BlockPayload::TurnError {
            message: error_message,
        })])
        .collect()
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
    let mut batch: Vec<NewBlock> = blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::ToolCall { call_id, .. } if !is_call_resolved(blocks, block.id) => {
                Some(NewBlock::visible(BlockPayload::ToolError {
                    call_id: call_id.clone(),
                    source_block_id: block.id.into(),
                    message: unresolved_tool_message.to_owned(),
                }))
            }
            _ => None,
        })
        .collect();
    if !batch.is_empty() || plan.fires_model_turn() {
        batch.push(NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted,
            detail: None,
        }));
    }
    batch
}
