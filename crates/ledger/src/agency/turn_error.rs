// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{Block, BlockPayload, NewBlock};

use crate::agency::ledger_facts::is_call_resolved;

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
