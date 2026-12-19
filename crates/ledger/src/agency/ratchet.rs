// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_core::ledger::{Awaiting, Block, BlockId, BlockPayload, Conversation, ObservedState};

use crate::agency::ledger_facts::{approval_decision, is_call_resolved};
use crate::agency::queue::unresumed_interrupt;
use crate::agency::{Agency, CursorStep, WorkRequest};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RatchetPlan {
    pub observed: ObservedState,
    pub cursor_advanced_to: Option<BlockId>,
    pub position: CursorPosition,
    pub redispatch: Option<WorkRequest>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CursorPosition {
    NeedsWork {
        block_id: BlockId,
        work: WorkRequest,
    },
    Parked {
        block_id: BlockId,
    },
    AtTail {
        frontier: Option<Awaiting>,
    },
}

impl RatchetPlan {
    #[must_use]
    pub fn fires_model_turn(&self) -> bool {
        self.position
            == (CursorPosition::AtTail {
                frontier: Some(Awaiting::Model),
            })
    }

    #[must_use]
    pub fn observed_after_advance(&self) -> ObservedState {
        ObservedState {
            tail_block_id: self.observed.tail_block_id,
            cursor_block_id: self
                .cursor_advanced_to
                .map_or(self.observed.cursor_block_id, BlockId::as_i64),
        }
    }
}

#[must_use]
pub fn evaluate(conversation: &Conversation, blocks: &[Block]) -> RatchetPlan {
    let observed = ObservedState {
        tail_block_id: blocks.last().map_or(0, |block| block.id.as_i64()),
        cursor_block_id: conversation.last_processed_block_id,
    };
    let mut cursor_advanced_to = None;
    let mut halted_at = None;
    for block in blocks
        .iter()
        .filter(|block| block.id.as_i64() > observed.cursor_block_id)
    {
        match block.step(blocks) {
            CursorStep::Done => cursor_advanced_to = Some(block.id),
            CursorStep::NeedsWork(work) => {
                halted_at = Some(CursorPosition::NeedsWork {
                    block_id: block.id,
                    work,
                });
                break;
            }
            CursorStep::Parked => {
                halted_at = Some(CursorPosition::Parked { block_id: block.id });
                break;
            }
        }
    }
    let position = halted_at.unwrap_or_else(|| CursorPosition::AtTail {
        frontier: frontier_awaiting(conversation, blocks),
    });
    RatchetPlan {
        observed,
        cursor_advanced_to,
        position,
        redispatch: redispatch_from_tail(blocks)
            .map(|call_block_id| WorkRequest::RunTool { call_block_id }),
    }
}

struct FrontierReading {
    settled: bool,
    awaiting: Option<Awaiting>,
}

fn read_frontier(conversation: &Conversation, blocks: &[Block]) -> FrontierReading {
    let pending_after_cursor = blocks.iter().any(|block| {
        block.id.as_i64() > conversation.last_processed_block_id
            && (!block.frontier_transparent()
                || matches!(block.payload, BlockPayload::QueuedUserMessage { .. }))
    });
    let pending_system = redispatch_from_tail(blocks).is_some();
    FrontierReading {
        settled: !pending_after_cursor && !pending_system,
        awaiting: frontier_awaiting(conversation, blocks),
    }
}

#[must_use]
pub fn drain_admissible(conversation: &Conversation, blocks: &[Block]) -> bool {
    let reading = read_frontier(conversation, blocks);
    reading.settled && blocks.iter().all(|block| block.admits_user_message(blocks))
}

#[must_use]
pub fn send_admissible(conversation: &Conversation, blocks: &[Block]) -> bool {
    let reading = read_frontier(conversation, blocks);
    reading.settled
        && reading.awaiting != Some(Awaiting::Model)
        && blocks.iter().all(|block| block.admits_user_message(blocks))
        && unresumed_interrupt(conversation, blocks).is_none()
}

#[must_use]
pub fn is_prefix_settled(blocks: &[Block]) -> Option<BlockId> {
    blocks.iter().find_map(|block| {
        let unsettled = match block.payload {
            BlockPayload::ToolCall { .. } => !is_call_resolved(blocks, block.id),
            BlockPayload::ApprovalRequest { .. } => approval_decision(blocks, block.id).is_none(),
            _ => false,
        };
        unsettled.then_some(block.id)
    })
}

pub(crate) fn frontier_block(blocks: &[Block]) -> Option<&Block> {
    let fulfilled: HashSet<BlockId> = blocks
        .iter()
        .filter_map(Agency::fulfilled_block_id)
        .collect();
    blocks
        .iter()
        .rev()
        .find(|block| !block.frontier_transparent() && !fulfilled.contains(&block.id))
}

fn frontier_awaiting(conversation: &Conversation, blocks: &[Block]) -> Option<Awaiting> {
    let block = frontier_block(blocks)?;
    if matches!(
        block.payload,
        BlockPayload::ScheduledWake { .. }
            | BlockPayload::BoardNotification { .. }
            | BlockPayload::SubagentNotification { .. }
    ) && unresumed_interrupt(conversation, blocks).is_some()
    {
        return Some(Awaiting::User);
    }
    block.awaiting(blocks)
}

fn redispatch_from_tail(blocks: &[Block]) -> Option<BlockId> {
    blocks
        .iter()
        .rev()
        .find(|block| !block.frontier_transparent())
        .and_then(|anchor| anchor.redispatch_target(blocks))
}
