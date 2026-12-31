// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
#[path = "ledger_delivery_tests.rs"]
mod tests;

use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, CasOutcome, ConversationId, InjectedContextItem, LedgerStore,
    NewBlock, Role, SkillInjectionPhase,
};
use beamshift_core::subagent::{SubagentId, SubagentStatus};
use beamshift_store::{SqliteStore, StoreError};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::ledger_projection::{
    announced_injection_keys, build_model_guidance_items, filter_unannounced_model_guidance,
    project_skill_injection_block,
};
use crate::manager_conversation::observed_state;

use super::prompt::project_subagent_steering_blocks;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum ParentLedgerNotificationOutcome {
    Committed(Vec<BlockId>),
    ParentConversationMissing,
    ShuttingDown,
}

pub(super) struct ChildNotificationPersist {
    pub(super) parent_ledger_conv_id: ConversationId,
    pub(super) child_id: SubagentId,
    pub(super) child_role: String,
    pub(super) child_status: SubagentStatus,
    pub(super) summary: String,
    pub(super) notified_at: i64,
    pub(super) canonical_model: String,
}

pub(super) struct DeliveryStopSignals {
    pub(super) cancel: CancellationToken,
    pub(super) detach: CancellationToken,
    pub(super) shutdown: CancellationToken,
}

impl DeliveryStopSignals {
    pub(super) fn is_stopped(&self) -> bool {
        self.cancel.is_cancelled() || self.detach.is_cancelled() || self.shutdown.is_cancelled()
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum PendingSubagentTurnOutcome {
    Prepared {
        prompt: String,
        through_block_id: Option<BlockId>,
        ledger_mutated: bool,
    },
    NonePending,
    ConversationMissing,
    Stopped,
}

pub(super) fn persist_child_notification_to_parent_ledger(
    store: &SqliteStore,
    input: &ChildNotificationPersist,
    shutdown: &CancellationToken,
) -> Result<ParentLedgerNotificationOutcome, StoreError> {
    let resolved_guidance = beamshift_skills::resolve_model_guidance(&input.canonical_model);
    loop {
        if shutdown.is_cancelled() {
            return Ok(ParentLedgerNotificationOutcome::ShuttingDown);
        }
        let Some(conversation) = store.get_conversation(input.parent_ledger_conv_id)? else {
            return Ok(ParentLedgerNotificationOutcome::ParentConversationMissing);
        };
        let blocks = store.list_blocks(input.parent_ledger_conv_id)?;
        let announced = announced_injection_keys(&blocks);
        let unannounced =
            filter_unannounced_model_guidance(resolved_guidance.iter().copied(), &announced);
        let guidance_items = build_model_guidance_items(&unannounced);

        let mut batch = Vec::with_capacity(2);
        batch.push(NewBlock::visible(BlockPayload::SubagentNotification {
            subagent_id: Some(input.child_id),
            role: input.child_role.clone(),
            status: input.child_status,
            summary: input.summary.clone(),
            notified_at: input.notified_at,
        }));
        if !guidance_items.is_empty() {
            batch.push(NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::ModelGuidance,
                items: guidance_items,
            }));
        }

        let observed = observed_state(&conversation, &blocks);
        match store.append_blocks_if_unchanged(input.parent_ledger_conv_id, observed, &batch)? {
            CasOutcome::Appended(appended_ids) => {
                return Ok(ParentLedgerNotificationOutcome::Committed(appended_ids));
            }
            CasOutcome::Stale { .. } => {
                std::thread::yield_now();
            }
        }
    }
}

pub(super) fn prepare_pending_subagent_turn(
    store: &SqliteStore,
    ledger_conv_id: ConversationId,
    extra_user_message: Option<&str>,
    stop: &DeliveryStopSignals,
) -> Result<PendingSubagentTurnOutcome, StoreError> {
    loop {
        if stop.is_stopped() {
            return Ok(PendingSubagentTurnOutcome::Stopped);
        }
        let Some(conversation) = store.get_conversation(ledger_conv_id)? else {
            return Ok(PendingSubagentTurnOutcome::ConversationMissing);
        };
        let blocks = store.list_blocks(ledger_conv_id)?;
        let undelivered: Vec<Block> =
            undelivered_steering_blocks(conversation.last_processed_block_id, &blocks)
                .cloned()
                .collect();
        if undelivered.is_empty() && extra_user_message.is_none() {
            return Ok(PendingSubagentTurnOutcome::NonePending);
        }

        let missing_start = missing_subagent_start_items(&blocks);
        let mut to_append = Vec::with_capacity(
            usize::from(extra_user_message.is_some())
                .saturating_add(usize::from(!missing_start.is_empty())),
        );
        if !missing_start.is_empty() {
            to_append.push(NewBlock::visible(BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items: missing_start.clone(),
            }));
        }
        if let Some(message) = extra_user_message {
            to_append.push(NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: message.to_owned(),
                queued_from: None,
            }));
        }

        if to_append.is_empty() {
            let through_block_id = undelivered.last().map(|block| block.id);
            let prompt = combine_prompt_parts(&missing_start, &undelivered, extra_user_message);
            return Ok(PendingSubagentTurnOutcome::Prepared {
                prompt,
                through_block_id,
                ledger_mutated: false,
            });
        }

        let observed = observed_state(&conversation, &blocks);
        match store.append_blocks_if_unchanged(ledger_conv_id, observed, &to_append)? {
            CasOutcome::Appended(appended_ids) => {
                let through_block_id = appended_ids
                    .last()
                    .copied()
                    .or_else(|| undelivered.last().map(|block| block.id));
                let prompt = combine_prompt_parts(&missing_start, &undelivered, extra_user_message);
                return Ok(PendingSubagentTurnOutcome::Prepared {
                    prompt,
                    through_block_id,
                    ledger_mutated: true,
                });
            }
            CasOutcome::Stale { .. } => {
                std::thread::yield_now();
            }
        }
    }
}

pub(super) fn has_undelivered_steering(
    store: &SqliteStore,
    ledger_conv_id: ConversationId,
) -> Result<bool, StoreError> {
    let Some(conversation) = store.get_conversation(ledger_conv_id)? else {
        return Ok(false);
    };
    let blocks = store.list_blocks(ledger_conv_id)?;
    Ok(
        undelivered_steering_blocks(conversation.last_processed_block_id, &blocks)
            .next()
            .is_some(),
    )
}

pub(super) fn advance_subagent_watermark(
    store: &SqliteStore,
    ledger_conv_id: ConversationId,
    through_block_id: BlockId,
) -> Result<(), StoreError> {
    let advance = store.advance_cursor(ledger_conv_id, through_block_id)?;
    debug!(
        conversation_id = ledger_conv_id.as_i64(),
        watermark = through_block_id.as_i64(),
        ?advance,
        "advanced subagent ledger cursor after turn dispatch"
    );
    Ok(())
}

fn undelivered_steering_blocks(
    last_processed_block_id: i64,
    blocks: &[Block],
) -> impl Iterator<Item = &Block> {
    let watermark = effective_watermark(last_processed_block_id, blocks);
    blocks.iter().filter(move |block| {
        block.id.as_i64() > watermark && is_deliverable_steering_payload(&block.payload)
    })
}

#[must_use]
fn effective_watermark(last_processed_block_id: i64, blocks: &[Block]) -> i64 {
    if last_processed_block_id > 0 {
        return last_processed_block_id;
    }
    blocks
        .iter()
        .rev()
        .find(|block| {
            matches!(
                block.payload,
                BlockPayload::Text {
                    role: Role::User,
                    ..
                }
            )
        })
        .map_or(0, |block| block.id.as_i64())
}

#[must_use]
fn is_deliverable_steering_payload(payload: &BlockPayload) -> bool {
    match payload {
        BlockPayload::SubagentNotification { .. } => true,
        BlockPayload::SkillInjection { items, .. } => !items.is_empty(),
        BlockPayload::Text {
            role: Role::User,
            content,
            ..
        } => !content.trim().is_empty(),
        _ => false,
    }
}

#[must_use]
pub(super) fn missing_subagent_start_items(blocks: &[Block]) -> Vec<InjectedContextItem> {
    let Some(original_items) = blocks.iter().find_map(|block| match &block.payload {
        BlockPayload::SkillInjection {
            phase: SkillInjectionPhase::SubagentStart,
            items,
        } => Some(items.as_slice()),
        _ => None,
    }) else {
        return Vec::new();
    };
    let announced = announced_injection_keys(blocks);
    original_items
        .iter()
        .filter(|item| !announced.contains(&(item.kind, item.id.clone())))
        .cloned()
        .collect()
}

#[must_use]
fn combine_prompt_parts(
    start_reinjection_items: &[InjectedContextItem],
    undelivered_blocks: &[Block],
    extra_user_message: Option<&str>,
) -> String {
    let mut parts = Vec::new();
    if !start_reinjection_items.is_empty()
        && let Some(projected) = project_skill_injection_block(
            SkillInjectionPhase::SubagentStart,
            start_reinjection_items,
        )
    {
        parts.push(projected);
    }
    let projected_undelivered = project_subagent_steering_blocks(undelivered_blocks);
    let trimmed_undelivered = projected_undelivered.trim();
    if !trimmed_undelivered.is_empty() {
        parts.push(trimmed_undelivered.to_owned());
    }
    if let Some(message) = extra_user_message {
        let trimmed = message.trim();
        if !trimmed.is_empty() {
            parts.push(trimmed.to_owned());
        }
    }
    parts.join("\n\n")
}
