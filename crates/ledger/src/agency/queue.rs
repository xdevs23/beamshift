// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_core::attachment::StoredAttachment;
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, Conversation, DemotedQueuedMessage, NewBlock,
    ParkingReason, Role, StatusKind,
};

use crate::agency::Agency;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuedRecord {
    pub block_id: BlockId,
    pub content: String,
    pub attachments: Vec<StoredAttachment>,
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
    #[must_use]
    pub fn records(&self) -> &[QueuedRecord] {
        match self {
            Self::Deliverable(records) | Self::Parked { records, .. } => records,
        }
    }

    #[must_use]
    pub const fn is_parked_by_stop(&self) -> bool {
        matches!(
            self,
            Self::Parked {
                reason: ParkingReason::Stop,
                ..
            }
        )
    }

    #[must_use]
    pub fn materialization_batch(&self) -> Vec<NewBlock> {
        match self {
            Self::Deliverable(records) => {
                let mut batch = Vec::new();
                for record in records {
                    let queued_from = Some(BlockRef::Stored(record.block_id));
                    for attachment in &record.attachments {
                        batch.push(NewBlock::visible(BlockPayload::Attachment {
                            role: Role::User,
                            attachment: attachment.clone(),
                            queued_from,
                        }));
                    }
                    if !record.content.trim().is_empty() || record.attachments.is_empty() {
                        batch.push(NewBlock::visible(BlockPayload::Text {
                            role: Role::User,
                            content: record.content.clone(),
                            queued_from,
                        }));
                    }
                }
                batch
            }
            Self::Parked { .. } => Vec::new(),
        }
    }

    #[must_use]
    pub fn stop_batch(&self) -> (Vec<NewBlock>, Vec<DemotedQueuedMessage>) {
        let records = self.records();
        let mut batch = Vec::with_capacity(records.len() + 1);
        let mut demoted_messages = Vec::with_capacity(records.len());
        for record in records {
            batch.push(NewBlock::hidden(BlockPayload::QueuedRemoved {
                queued_block_id: BlockRef::Stored(record.block_id),
            }));
            if !record.content.trim().is_empty() || !record.attachments.is_empty() {
                demoted_messages.push(DemotedQueuedMessage {
                    content: record.content.clone(),
                    attachments: record.attachments.clone(),
                });
            }
        }
        batch.push(NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        }));
        (batch, demoted_messages)
    }
}

#[must_use]
pub fn unresumed_interrupt(conversation: &Conversation, blocks: &[Block]) -> Option<BlockId> {
    let own = own_blocks(conversation, blocks);
    let active = active_queued_records(&own);
    unresumed_interrupt_in_own(&own, &active)
}

#[must_use]
pub fn active_queued_count(conversation: &Conversation, blocks: &[Block]) -> usize {
    queued_state(conversation, blocks).records().len()
}

#[must_use]
pub fn queued_state(conversation: &Conversation, blocks: &[Block]) -> QueuedState {
    let own = own_blocks(conversation, blocks);
    let active = active_queued_records(&own);
    if unresumed_interrupt_in_own(&own, &active).is_some() {
        QueuedState::Parked {
            reason: ParkingReason::Stop,
            records: active,
        }
    } else {
        QueuedState::Deliverable(active)
    }
}

fn own_blocks<'a>(conversation: &Conversation, blocks: &'a [Block]) -> Vec<&'a Block> {
    blocks
        .iter()
        .filter(|block| block.id.as_i64() > conversation.inherited_block_count)
        .collect()
}

fn active_queued_records(own: &[&Block]) -> Vec<QueuedRecord> {
    let resolved: HashSet<BlockId> = own
        .iter()
        .filter_map(|block| block.resolves_queued_record())
        .collect();
    own.iter()
        .filter(|block| !resolved.contains(&block.id))
        .filter_map(|block| match &block.payload {
            BlockPayload::QueuedUserMessage {
                content,
                attachments,
            } => Some(QueuedRecord {
                block_id: block.id,
                content: content.clone(),
                attachments: attachments.clone(),
            }),
            _ => None,
        })
        .collect()
}

fn unresumed_interrupt_in_own(own: &[&Block], active: &[QueuedRecord]) -> Option<BlockId> {
    let interrupt = own.iter().rev().find(|block| {
        matches!(
            block.payload,
            BlockPayload::Status {
                kind: StatusKind::Interrupted { .. },
            }
        )
    })?;
    let resumed = own.iter().any(|block| {
        block.id > interrupt.id
            && matches!(
                block.payload,
                BlockPayload::Text {
                    role: Role::User,
                    ..
                } | BlockPayload::Attachment {
                    role: Role::User,
                    ..
                } | BlockPayload::SlashCommand { .. }
                    | BlockPayload::TurnRetry { .. }
            )
    });
    let queued_after = active.iter().any(|record| record.block_id > interrupt.id);
    (!resumed && !queued_after).then_some(interrupt.id)
}
