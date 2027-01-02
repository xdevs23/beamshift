// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::Mutex as StdMutex;
use std::time::{Duration, Instant};

use beamshift_actor::lock_unpoison;
use beamshift_core::ledger::{BlockId, ConversationId};
use tracing::debug;

const FULFILLMENT_BACKOFF_BASE: Duration = Duration::from_secs(1);
const FULFILLMENT_BACKOFF_CAP: Duration = Duration::from_secs(60);
const MAX_CONSECUTIVE_FAILURES: u32 = 5;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RetryDisposition {
    RetryAt(Instant),
    ExhaustedUntilNewBlocks,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ThrottleStatus {
    Ready,
    BackoffUntil(Instant),
    Exhausted,
}

#[derive(Default)]
struct ThrottleEntry {
    consecutive_failures: u32,
    not_before: Option<Instant>,
    stalled_tail_block_id: Option<BlockId>,
}

#[derive(Default)]
pub(crate) struct FulfillmentThrottle {
    entries: StdMutex<HashMap<ConversationId, ThrottleEntry>>,
}

impl FulfillmentThrottle {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(crate) fn delay_after(failures: u32) -> Duration {
        FULFILLMENT_BACKOFF_BASE
            .saturating_mul(1_u32 << failures.saturating_sub(1).min(6))
            .min(FULFILLMENT_BACKOFF_CAP)
    }

    pub(crate) fn record_failure_at(
        &self,
        conv_id: ConversationId,
        tail_block_id: BlockId,
        now: Instant,
    ) -> (u32, RetryDisposition) {
        let mut guard = lock_unpoison(&self.entries);
        let entry = guard.entry(conv_id).or_default();
        entry.consecutive_failures = entry.consecutive_failures.saturating_add(1);
        if entry.consecutive_failures >= MAX_CONSECUTIVE_FAILURES {
            entry.not_before = None;
            entry.stalled_tail_block_id = Some(tail_block_id);
            return (
                entry.consecutive_failures,
                RetryDisposition::ExhaustedUntilNewBlocks,
            );
        }
        let delay = Self::delay_after(entry.consecutive_failures);
        let deadline = now + delay;
        entry.not_before = Some(deadline);
        entry.stalled_tail_block_id = None;
        (
            entry.consecutive_failures,
            RetryDisposition::RetryAt(deadline),
        )
    }

    pub(crate) fn record_success(&self, conv_id: ConversationId) {
        if lock_unpoison(&self.entries).remove(&conv_id).is_some() {
            debug!(
                conversation_id = conv_id.as_i64(),
                "cleared title derivation backoff after success"
            );
        }
    }

    #[must_use]
    pub(crate) fn check(
        &self,
        conv_id: ConversationId,
        current_tail_block_id: BlockId,
        now: Instant,
    ) -> ThrottleStatus {
        let mut guard = lock_unpoison(&self.entries);
        let Some(entry) = guard.get(&conv_id) else {
            return ThrottleStatus::Ready;
        };
        if let Some(stalled_tail) = entry.stalled_tail_block_id {
            if current_tail_block_id > stalled_tail {
                let removed = guard.remove(&conv_id);
                debug_assert!(removed.is_some());
                return ThrottleStatus::Ready;
            }
            return ThrottleStatus::Exhausted;
        }
        if let Some(not_before) = entry.not_before
            && now < not_before
        {
            return ThrottleStatus::BackoffUntil(not_before);
        }
        ThrottleStatus::Ready
    }
}
