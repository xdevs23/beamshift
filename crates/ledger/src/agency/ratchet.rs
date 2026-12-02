// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_core::ledger::{Awaiting, Block, BlockId, Conversation, ObservedState};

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

/// Plans the next moves of a conversation from its ledger, `blocks` in ledger order.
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
        frontier: frontier_awaiting(blocks),
    });
    RatchetPlan {
        observed,
        cursor_advanced_to,
        position,
        redispatch: redispatch_from_tail(blocks)
            .map(|call_block_id| WorkRequest::RunTool { call_block_id }),
    }
}

fn frontier_awaiting(blocks: &[Block]) -> Option<Awaiting> {
    let mut fulfilled = HashSet::new();
    for block in blocks.iter().rev() {
        let stepped_over = block.frontier_transparent() || fulfilled.contains(&block.id);
        if let Some(concluded) = block.fulfilled_block_id() {
            let _newly_concluded = fulfilled.insert(concluded);
        }
        if !stepped_over {
            return block.awaiting(blocks);
        }
    }
    None
}

fn redispatch_from_tail(blocks: &[Block]) -> Option<BlockId> {
    blocks
        .iter()
        .rev()
        .find(|block| !block.frontier_transparent())
        .and_then(|anchor| anchor.redispatch_target(blocks))
}
