// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex as StdMutex;

use beamshift_actor::lock_unpoison;
use beamshift_contracts::llm::{ModelPricing, ProviderInstanceId, RequestUsage};
use beamshift_core::ledger::{BlockId, ConversationId};
use beamshift_ledger::accounting::SideRequestKind;
use beamshift_ledger::compaction::CompactionFailureBackoff;

use super::request_types::ModelRequestPath;

const MAX_SIDE_REQUEST_RECORDS_PER_CONVERSATION: usize = 256;
const MAX_BLOCK_ATTRIBUTIONS_PER_CONVERSATION: usize = 512;
const MAX_TRACKED_CONVERSATIONS: usize = 2048;
const MAX_CACHED_PRICING_SNAPSHOTS: usize = 512;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConversationSideRequestRecord {
    pub conversation_id: ConversationId,
    pub kind: SideRequestKind,
    pub provider_instance_id: ProviderInstanceId,
    pub model_id: String,
    pub block_id: Option<BlockId>,
    pub pricing_snapshot: Option<ModelPricing>,
    pub usage: RequestUsage,
}

impl ConversationSideRequestRecord {
    #[must_use]
    pub const fn side_kind_for_path(path: ModelRequestPath) -> SideRequestKind {
        match path {
            ModelRequestPath::TitleGeneration => SideRequestKind::TitleGeneration,
            ModelRequestPath::CompactionSummary => SideRequestKind::CompactionSummary,
            ModelRequestPath::SkillLensClassification => SideRequestKind::SkillLensClassification,
            ModelRequestPath::SystemOneDecision => SideRequestKind::SystemOneDecision,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ConversationSideRequestsSnapshot {
    pub records: Vec<ConversationSideRequestRecord>,
    pub truncated: bool,
}

#[derive(Default)]
struct ConversationSideRequestBucket {
    records: VecDeque<ConversationSideRequestRecord>,
    truncated: bool,
}

struct BoundedMap<K, V> {
    entries: HashMap<K, V>,
    order: VecDeque<K>,
}

impl<K, V> Default for BoundedMap<K, V> {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            order: VecDeque::new(),
        }
    }
}

impl<K, V> BoundedMap<K, V>
where
    K: Eq + std::hash::Hash + Clone,
{
    fn get(&self, key: &K) -> Option<&V> {
        self.entries.get(key)
    }

    fn get_or_insert_default(&mut self, key: K, max_keys: usize) -> &mut V
    where
        V: Default,
    {
        if !self.entries.contains_key(&key) {
            self.evict_to_fit(max_keys);
            self.order.push_back(key.clone());
            drop(self.entries.insert(key.clone(), V::default()));
        }
        self.entries.entry(key).or_default()
    }

    fn insert(&mut self, key: K, value: V, max_keys: usize) {
        if let Some(existing) = self.entries.get_mut(&key) {
            *existing = value;
            return;
        }
        self.evict_to_fit(max_keys);
        self.order.push_back(key.clone());
        drop(self.entries.insert(key, value));
    }

    fn remove(&mut self, key: &K) {
        if self.entries.remove(key).is_some() {
            self.order.retain(|existing| existing != key);
        }
    }

    fn evict_to_fit(&mut self, max_keys: usize) {
        if max_keys == 0 {
            self.entries.clear();
            self.order.clear();
            return;
        }
        while self.entries.len() >= max_keys {
            let Some(oldest) = self.order.pop_front() else {
                break;
            };
            drop(self.entries.remove(&oldest));
        }
    }
}

type PricingCacheKey = (ProviderInstanceId, String, String);
type AttributionMap = BoundedMap<BlockId, (ProviderInstanceId, String)>;

#[derive(Default)]
pub struct ConversationAccountingState {
    side_requests: StdMutex<BoundedMap<ConversationId, ConversationSideRequestBucket>>,
    compaction_backoffs: StdMutex<BoundedMap<ConversationId, CompactionFailureBackoff>>,
    block_attributions: StdMutex<BoundedMap<ConversationId, AttributionMap>>,
    pricing_snapshots: StdMutex<BoundedMap<PricingCacheKey, ModelPricing>>,
}

impl ConversationAccountingState {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cache_pricing_snapshot(
        &self,
        provider_instance_id: ProviderInstanceId,
        model_id: String,
        pricing: ModelPricing,
    ) {
        let key = (
            provider_instance_id,
            model_id,
            pricing.price_version.clone(),
        );
        lock_unpoison(&self.pricing_snapshots).insert(key, pricing, MAX_CACHED_PRICING_SNAPSHOTS);
    }

    #[must_use]
    pub fn cached_pricing_snapshot(
        &self,
        provider_instance_id: &ProviderInstanceId,
        model_id: &str,
        price_version: &str,
    ) -> Option<ModelPricing> {
        let key = (
            provider_instance_id.clone(),
            model_id.to_owned(),
            price_version.to_owned(),
        );
        lock_unpoison(&self.pricing_snapshots).get(&key).cloned()
    }

    pub fn record_block_attribution(
        &self,
        conv_id: ConversationId,
        block_id: BlockId,
        provider_instance_id: ProviderInstanceId,
        model_id: String,
    ) {
        let mut guard = lock_unpoison(&self.block_attributions);
        let bucket = guard.get_or_insert_default(conv_id, MAX_TRACKED_CONVERSATIONS);
        bucket.insert(
            block_id,
            (provider_instance_id, model_id),
            MAX_BLOCK_ATTRIBUTIONS_PER_CONVERSATION,
        );
    }

    #[must_use]
    pub fn block_attribution(
        &self,
        conv_id: ConversationId,
        block_id: BlockId,
    ) -> Option<(ProviderInstanceId, String)> {
        lock_unpoison(&self.block_attributions)
            .get(&conv_id)
            .and_then(|bucket| bucket.get(&block_id))
            .cloned()
    }

    pub fn record_side_request(&self, record: ConversationSideRequestRecord) {
        if let Some(pricing) = record.pricing_snapshot.clone() {
            self.cache_pricing_snapshot(
                record.provider_instance_id.clone(),
                record.model_id.clone(),
                pricing,
            );
        }
        let mut guard = lock_unpoison(&self.side_requests);
        let bucket = guard.get_or_insert_default(record.conversation_id, MAX_TRACKED_CONVERSATIONS);
        while bucket.records.len() >= MAX_SIDE_REQUEST_RECORDS_PER_CONVERSATION {
            if bucket.records.pop_front().is_some() {
                bucket.truncated = true;
            } else {
                break;
            }
        }
        bucket.records.push_back(record);
    }

    #[must_use]
    pub fn side_requests_snapshot(
        &self,
        conv_id: ConversationId,
    ) -> ConversationSideRequestsSnapshot {
        lock_unpoison(&self.side_requests)
            .get(&conv_id)
            .map(|bucket| ConversationSideRequestsSnapshot {
                records: bucket.records.iter().cloned().collect(),
                truncated: bucket.truncated,
            })
            .unwrap_or_default()
    }

    #[must_use]
    pub fn side_requests(&self, conv_id: ConversationId) -> Vec<ConversationSideRequestRecord> {
        self.side_requests_snapshot(conv_id).records
    }

    pub fn record_compaction_failure(&self, conv_id: ConversationId, failed_at_history_chars: u64) {
        lock_unpoison(&self.compaction_backoffs).insert(
            conv_id,
            CompactionFailureBackoff {
                failed_at_history_chars,
            },
            MAX_TRACKED_CONVERSATIONS,
        );
    }

    pub fn clear_compaction_failure(&self, conv_id: ConversationId) {
        lock_unpoison(&self.compaction_backoffs).remove(&conv_id);
    }

    #[must_use]
    pub fn compaction_failure_backoff(
        &self,
        conv_id: ConversationId,
    ) -> Option<CompactionFailureBackoff> {
        lock_unpoison(&self.compaction_backoffs)
            .get(&conv_id)
            .copied()
    }

    pub fn forget_conversation(&self, conv_id: ConversationId) {
        lock_unpoison(&self.side_requests).remove(&conv_id);
        lock_unpoison(&self.compaction_backoffs).remove(&conv_id);
        lock_unpoison(&self.block_attributions).remove(&conv_id);
    }
}
