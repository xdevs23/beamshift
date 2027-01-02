// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_core::code_review::ReviewGroupId;
use beamshift_core::ledger::ConversationId;
use beamshift_core::subagent::SubagentId;
use tracing::debug;

use super::{ActiveSubagentHandle, SubagentRuntimeState};

pub(super) struct PendingFlushTargets {
    pub(super) flush_all: bool,
    pub(super) conversations: HashSet<ConversationId>,
}

impl PendingFlushTargets {
    pub(super) fn initial() -> Self {
        Self {
            flush_all: true,
            conversations: HashSet::new(),
        }
    }

    pub(super) fn take(&mut self) -> (bool, Vec<ConversationId>) {
        let flush_all = std::mem::replace(&mut self.flush_all, false);
        let mut conversations: Vec<ConversationId> = self.conversations.drain().collect();
        conversations.sort_unstable();
        (flush_all, conversations)
    }
}

pub(super) struct SpawningSubagentGuard {
    pub(super) state: Arc<StdMutex<SubagentRuntimeState>>,
    pub(super) subagent_id: SubagentId,
    pub(super) armed: bool,
}

impl SpawningSubagentGuard {
    pub(super) fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for SpawningSubagentGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if lock_unpoison(&self.state)
            .spawning_subagents
            .remove(&self.subagent_id)
        {
            debug!(
                subagent_id = self.subagent_id.as_i64(),
                "cleared spawning subagent guard on drop"
            );
        }
    }
}

pub(super) struct StoppingConversationGuard<'a> {
    state: &'a StdMutex<SubagentRuntimeState>,
    conversation_id: ConversationId,
    released: bool,
}

impl<'a> StoppingConversationGuard<'a> {
    pub(super) fn acquire(
        state: &'a StdMutex<SubagentRuntimeState>,
        conversation_id: ConversationId,
    ) -> (Self, Vec<(SubagentId, ActiveSubagentHandle)>) {
        let removed = {
            let mut guard = lock_unpoison(state);
            *guard
                .stopping_conversations
                .entry(conversation_id)
                .or_insert(0) += 1;
            let active_ids: Vec<SubagentId> = guard
                .active
                .iter()
                .filter_map(|(&id, handle)| {
                    (handle.parent_conversation_id == conversation_id).then_some(id)
                })
                .collect();
            let mut extracted = Vec::with_capacity(active_ids.len());
            for id in active_ids {
                if let Some(handle) = guard.active.remove(&id) {
                    extracted.push((id, handle));
                }
            }
            extracted
        };
        (
            Self {
                state,
                conversation_id,
                released: false,
            },
            removed,
        )
    }

    pub(super) fn finish(mut self) {
        self.release();
        self.released = true;
    }

    fn release(&self) {
        let mut guard = lock_unpoison(self.state);
        if let Some(count) = guard.stopping_conversations.get_mut(&self.conversation_id) {
            if *count <= 1 {
                if guard
                    .stopping_conversations
                    .remove(&self.conversation_id)
                    .is_none()
                {
                    debug!(
                        conversation_id = self.conversation_id.as_i64(),
                        "stopping conversation guard entry already removed"
                    );
                }
            } else {
                *count -= 1;
            }
        }
    }
}

impl Drop for StoppingConversationGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.release();
        }
    }
}

pub(super) struct StoppingReviewGroupGuard<'a> {
    state: &'a StdMutex<SubagentRuntimeState>,
    review_group_id: ReviewGroupId,
    released: bool,
}

impl<'a> StoppingReviewGroupGuard<'a> {
    pub(super) fn acquire(
        state: &'a StdMutex<SubagentRuntimeState>,
        review_group_id: ReviewGroupId,
    ) -> Self {
        {
            let mut guard = lock_unpoison(state);
            *guard
                .stopping_review_groups
                .entry(review_group_id)
                .or_insert(0) += 1;
        }
        Self {
            state,
            review_group_id,
            released: false,
        }
    }

    pub(super) fn finish(mut self) {
        self.release();
        self.released = true;
    }

    fn release(&self) {
        let mut guard = lock_unpoison(self.state);
        if let Some(count) = guard.stopping_review_groups.get_mut(&self.review_group_id) {
            if *count <= 1 {
                if guard
                    .stopping_review_groups
                    .remove(&self.review_group_id)
                    .is_none()
                {
                    debug!(
                        review_group_id = self.review_group_id.as_i64(),
                        "stopping review group guard entry already removed"
                    );
                }
            } else {
                *count -= 1;
            }
        }
    }
}

impl Drop for StoppingReviewGroupGuard<'_> {
    fn drop(&mut self) {
        if !self.released {
            self.release();
        }
    }
}
