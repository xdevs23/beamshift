// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, Conversation, NewBlock, ParkingReason, Role, StatusKind,
};

use crate::agency::Agency;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedRecord {
    pub block_id: BlockId,
    pub content: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QueuedState {
    Deliverable(Vec<QueuedRecord>),
    Parked {
        reason: ParkingReason,
        records: Vec<QueuedRecord>,
    },
}

impl QueuedState {
    /// Blocks that deliver every deliverable record as a user message, in queue order.
    #[must_use]
    pub fn materialization_batch(&self) -> Vec<NewBlock> {
        match self {
            Self::Deliverable(records) => records
                .iter()
                .map(|record| {
                    NewBlock::visible(BlockPayload::Text {
                        role: Role::User,
                        content: record.content.clone(),
                        queued_from: Some(BlockRef::Stored(record.block_id)),
                    })
                })
                .collect(),
            Self::Parked { .. } => Vec::new(),
        }
    }
}

/// Folds the steering queue of the blocks a conversation added after the ones it inherited.
#[must_use]
pub fn queued_state(conversation: &Conversation, blocks: &[Block]) -> QueuedState {
    let own: Vec<&Block> = blocks
        .iter()
        .filter(|block| block.id.as_i64() > conversation.inherited_block_count)
        .collect();
    let resolved: HashSet<BlockId> = own
        .iter()
        .filter_map(|block| block.resolves_queued_record())
        .collect();
    let active: Vec<QueuedRecord> = own
        .iter()
        .filter(|block| !resolved.contains(&block.id))
        .filter_map(|block| match &block.payload {
            BlockPayload::QueuedUserMessage { content } => Some(QueuedRecord {
                block_id: block.id,
                content: content.clone(),
            }),
            _ => None,
        })
        .collect();
    let stop_holds = own
        .iter()
        .rev()
        .find(|block| {
            matches!(
                block.payload,
                BlockPayload::Status {
                    kind: StatusKind::Interrupted,
                    ..
                }
            )
        })
        .is_some_and(|interrupt| {
            let resumed = own.iter().any(|block| {
                block.id > interrupt.id
                    && matches!(
                        block.payload,
                        BlockPayload::Text {
                            role: Role::User,
                            ..
                        }
                    )
            });
            let queued_after = active.iter().any(|record| record.block_id > interrupt.id);
            !resumed && !queued_after
        });
    if stop_holds {
        QueuedState::Parked {
            reason: ParkingReason::Stop,
            records: active,
        }
    } else {
        QueuedState::Deliverable(active)
    }
}
