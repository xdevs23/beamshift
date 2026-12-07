// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{ApprovalDecisionKind, Block, BlockId, BlockPayload, GateOutcome};

pub fn find_block(ledger: &[Block], id: BlockId) -> Option<&Block> {
    ledger
        .binary_search_by_key(&id, |block| block.id)
        .ok()
        .and_then(|index| ledger.get(index))
}

pub fn is_call_resolved(ledger: &[Block], call_block_id: BlockId) -> bool {
    ledger.iter().any(|block| match &block.payload {
        BlockPayload::ToolResult {
            source_block_id, ..
        }
        | BlockPayload::ToolError {
            source_block_id, ..
        } => *source_block_id == call_block_id,
        _ => false,
    })
}

pub fn gate_outcome(ledger: &[Block], call_block_id: BlockId) -> Option<GateOutcome> {
    ledger.iter().find_map(|block| match &block.payload {
        BlockPayload::GateResponse {
            call_block_id: gated,
            outcome,
            ..
        } if *gated == call_block_id => Some(*outcome),
        _ => None,
    })
}

pub fn approval_decision(
    ledger: &[Block],
    request_block_id: BlockId,
) -> Option<ApprovalDecisionKind> {
    ledger.iter().find_map(|block| match &block.payload {
        BlockPayload::ApprovalDecision {
            for_block_id,
            decision,
            ..
        } if *for_block_id == request_block_id => Some(*decision),
        _ => None,
    })
}

pub struct ToolCallFacts<'ledger> {
    pub block_id: BlockId,
    pub call_id: &'ledger str,
}

pub fn find_tool_call(ledger: &[Block], call_block_id: BlockId) -> Option<ToolCallFacts<'_>> {
    find_block(ledger, call_block_id).and_then(|block| match &block.payload {
        BlockPayload::ToolCall { call_id, .. } => Some(ToolCallFacts {
            block_id: block.id,
            call_id,
        }),
        _ => None,
    })
}
