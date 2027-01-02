// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_contracts::llm::{
    ModelPricing, ProviderInstanceId, RequestKind, RequestUsage, SpendTotals,
    calculate_request_spend,
};
use beamshift_core::ledger::{BlockId, BlockRequestUsageRecord, ConversationId, RequestUsageStore};
use beamshift_store::SqliteStore;
use tracing::warn;

pub use super::accounting_state::{
    ConversationAccountingState, ConversationSideRequestRecord, ConversationSideRequestsSnapshot,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedSpend {
    pub provider_instance_id: ProviderInstanceId,
    pub model_id: String,
    pub request_kind: RequestKind,
    pub conversation_id: Option<ConversationId>,
    pub block_id: Option<BlockId>,
    pub response_id: Option<String>,
    pub usage: RequestUsage,
    pub spend: SpendTotals,
    pub interrupted: bool,
}

pub trait SpendSink: Send + Sync {
    fn record_spend(&self, record: RecordedSpend);
}

#[derive(Default)]
pub struct NoopSpendSink;

impl SpendSink for NoopSpendSink {
    fn record_spend(&self, _record: RecordedSpend) {}
}

#[derive(Default)]
pub struct InMemorySpendSink {
    records: StdMutex<Vec<RecordedSpend>>,
}

impl InMemorySpendSink {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn records(&self) -> Vec<RecordedSpend> {
        lock_unpoison(&self.records).clone()
    }
}

impl SpendSink for InMemorySpendSink {
    fn record_spend(&self, record: RecordedSpend) {
        lock_unpoison(&self.records).push(record);
    }
}

pub struct RequestSpendGuard {
    provider_instance_id: ProviderInstanceId,
    model_id: String,
    request_kind: RequestKind,
    pricing_snapshot: Option<ModelPricing>,
    history_characters: u64,
    begun: bool,
    usage: Option<RequestUsage>,
    response_id: Option<String>,
    conversation_id: Option<ConversationId>,
    target_block_id: Option<BlockId>,
    sink: Arc<dyn SpendSink>,
    finalized: bool,
}

impl RequestSpendGuard {
    #[must_use]
    pub fn new(
        provider_instance_id: ProviderInstanceId,
        model_id: String,
        request_kind: RequestKind,
        pricing_snapshot: Option<ModelPricing>,
        history_characters: u64,
        sink: Arc<dyn SpendSink>,
    ) -> Self {
        Self {
            provider_instance_id,
            model_id,
            request_kind,
            pricing_snapshot,
            history_characters,
            begun: false,
            usage: None,
            response_id: None,
            conversation_id: None,
            target_block_id: None,
            sink,
            finalized: false,
        }
    }

    #[must_use]
    pub const fn has_begun(&self) -> bool {
        self.begun
    }

    #[must_use]
    pub const fn pricing_snapshot(&self) -> Option<&ModelPricing> {
        self.pricing_snapshot.as_ref()
    }

    pub fn mark_begun(&mut self) {
        self.begun = true;
    }

    pub fn set_response_id(&mut self, response_id: String) {
        if !response_id.trim().is_empty() {
            self.response_id = Some(response_id);
        }
    }

    pub fn set_conversation_id(&mut self, conversation_id: ConversationId) {
        self.conversation_id = Some(conversation_id);
    }

    pub fn set_target_block(&mut self, conversation_id: ConversationId, block_id: BlockId) {
        self.conversation_id = Some(conversation_id);
        self.target_block_id = Some(block_id);
    }

    pub fn record_usage(&mut self, usage: RequestUsage) {
        self.begun = true;
        self.usage = Some(usage);
    }

    #[must_use]
    pub fn finalize(mut self, interrupted: bool) -> Option<RecordedSpend> {
        self.finalize_inner(interrupted)
    }

    fn finalize_inner(&mut self, interrupted: bool) -> Option<RecordedSpend> {
        if self.finalized {
            return None;
        }
        self.finalized = true;
        if !self.begun {
            return None;
        }

        let received_usage = self.usage.is_some();
        let mut usage = self.usage.take().unwrap_or_else(|| RequestUsage {
            input_modality_incomplete: true,
            ..RequestUsage::default()
        });
        if usage.history_characters.is_none() {
            usage.history_characters = Some(self.history_characters);
        }
        if usage.price_version.is_none()
            && let Some(pricing) = self.pricing_snapshot.as_ref()
        {
            usage.price_version = Some(pricing.price_version.clone());
        }

        let mut spend = match calculate_request_spend(&usage, self.pricing_snapshot.as_ref()) {
            Ok(totals) => totals,
            Err(err) => {
                warn!(
                    provider_instance_id = %self.provider_instance_id,
                    model_id = self.model_id.as_str(),
                    %err,
                    "failed to calculate request spend; recording incomplete spend totals"
                );
                SpendTotals {
                    incomplete: true,
                    ..SpendTotals::default()
                }
            }
        };
        if !received_usage {
            spend.incomplete = true;
        }

        let recorded = RecordedSpend {
            provider_instance_id: self.provider_instance_id.clone(),
            model_id: self.model_id.clone(),
            request_kind: self.request_kind,
            conversation_id: self.conversation_id,
            block_id: self.target_block_id,
            response_id: self.response_id.clone(),
            usage,
            spend,
            interrupted,
        };
        self.sink.record_spend(recorded.clone());
        Some(recorded)
    }
}

pub fn persist_recorded_spend_usage(store: &SqliteStore, recorded: &RecordedSpend) {
    let (Some(conv_id), Some(block_id)) = (recorded.conversation_id, recorded.block_id) else {
        return;
    };
    let usage_record = BlockRequestUsageRecord {
        block_id,
        response_id: recorded.response_id.clone(),
        usage: recorded.usage.clone(),
    };
    if let Err(err) = store.attach_block_request_usage(conv_id, &usage_record) {
        warn!(
            conversation_id = conv_id.as_i64(),
            block_id = block_id.as_i64(),
            %err,
            "failed to persist block request usage record"
        );
    }
}

impl Drop for RequestSpendGuard {
    fn drop(&mut self) {
        if !self.finalized && self.begun {
            let recorded = self.finalize_inner(true);
            debug_assert!(recorded.is_some());
        }
    }
}
