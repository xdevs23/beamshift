// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_contracts::llm::{ModelPricing, ProviderInstanceId, ProviderKind, ReasoningOrigin};
use beamshift_core::ledger::{BlockId, ConversationId};
use beamshift_core::llm::{ProviderInstanceRecord, ProviderInstanceStore, SecretString};
use beamshift_ledger::projection::ReasoningPart;
use beamshift_store::{ProviderInstanceStoreError, SqliteStore};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::spend::{
    ConversationAccountingState, ConversationSideRequestRecord, ConversationSideRequestsSnapshot,
    NoopSpendSink, SpendSink,
};
use super::types::{NativeStreamEvent, NativeTurnError, NativeTurnRequest};

const DEFAULT_TURN_METADATA_CAPACITY: usize = 2048;

pub type NativeStreamReceiver = mpsc::Receiver<Result<NativeStreamEvent, NativeTurnError>>;

pub type NativeStreamFuture<'a> =
    Pin<Box<dyn Future<Output = Result<NativeStreamReceiver, NativeTurnError>> + Send + 'a>>;

pub trait NativeProviderBackend: Send + Sync {
    fn provider_instance_id(&self) -> &ProviderInstanceId;

    fn provider_kind(&self) -> ProviderKind;

    fn stream_turn(
        &self,
        request: NativeTurnRequest,
        cancel: CancellationToken,
    ) -> NativeStreamFuture<'_>;
}

#[derive(Debug)]
pub enum NativeProviderBuildError {
    MissingSecret {
        instance_id: ProviderInstanceId,
    },
    UnsupportedKind {
        kind: ProviderKind,
    },
    Disabled {
        instance_id: ProviderInstanceId,
    },
    KindMismatch {
        instance_id: ProviderInstanceId,
        expected: ProviderKind,
        actual: ProviderKind,
    },
    Store(ProviderInstanceStoreError),
    Backend {
        instance_id: ProviderInstanceId,
        detail: String,
    },
}

impl fmt::Display for NativeProviderBuildError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSecret { instance_id } => {
                write!(
                    formatter,
                    "provider instance '{instance_id}' is missing an API key"
                )
            }
            Self::UnsupportedKind { kind } => {
                write!(
                    formatter,
                    "no provider factory registered for kind '{kind}'"
                )
            }
            Self::Disabled { instance_id } => {
                write!(formatter, "provider instance '{instance_id}' is disabled")
            }
            Self::KindMismatch {
                instance_id,
                expected,
                actual,
            } => write!(
                formatter,
                "provider instance '{instance_id}' kind mismatch: expected '{expected}', got '{actual}'"
            ),
            Self::Store(err) => write!(formatter, "failed to load provider instance: {err}"),
            Self::Backend {
                instance_id,
                detail,
            } => write!(
                formatter,
                "failed to initialize provider backend '{instance_id}': {detail}"
            ),
        }
    }
}

impl Error for NativeProviderBuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::MissingSecret { .. }
            | Self::UnsupportedKind { .. }
            | Self::Disabled { .. }
            | Self::KindMismatch { .. }
            | Self::Backend { .. } => None,
        }
    }
}

pub trait NativeProviderFactory: Send + Sync {
    fn kind(&self) -> ProviderKind;

    fn build(
        &self,
        record: &ProviderInstanceRecord,
        api_key: Option<SecretString>,
    ) -> Result<Arc<dyn NativeProviderBackend>, NativeProviderBuildError>;
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlockTurnMetadata {
    pub response_id: String,
    pub origin: ReasoningOrigin,
    pub output_position: Option<u32>,
    pub reasoning: Option<ReasoningPart>,
}

struct TurnMetadataInner {
    max_entries: usize,
    by_block: HashMap<BlockId, (ConversationId, BlockTurnMetadata)>,
    order: VecDeque<BlockId>,
}

pub struct TurnMetadataStore {
    inner: StdMutex<TurnMetadataInner>,
}

impl Default for TurnMetadataStore {
    fn default() -> Self {
        Self::with_capacity(DEFAULT_TURN_METADATA_CAPACITY)
    }
}

impl TurnMetadataStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn with_capacity(max_entries: usize) -> Self {
        Self {
            inner: StdMutex::new(TurnMetadataInner {
                max_entries,
                by_block: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    pub fn record(
        &self,
        conversation_id: ConversationId,
        block_id: BlockId,
        metadata: BlockTurnMetadata,
    ) {
        let mut guard = lock_unpoison(&self.inner);
        if guard.max_entries == 0 {
            return;
        }
        if let Some(existing) = guard.by_block.get_mut(&block_id) {
            *existing = (conversation_id, metadata);
            debug!(
                block_id = block_id.as_i64(),
                "replaced existing native turn metadata entry"
            );
            return;
        }
        while guard.by_block.len() >= guard.max_entries {
            let Some(evicted_id) = guard.order.pop_front() else {
                break;
            };
            if guard.by_block.remove(&evicted_id).is_none() {
                debug!(
                    block_id = evicted_id.as_i64(),
                    "evicted turn metadata block was already absent"
                );
            }
        }
        guard.order.push_back(block_id);
        if guard
            .by_block
            .insert(block_id, (conversation_id, metadata))
            .is_some()
        {
            debug!(
                block_id = block_id.as_i64(),
                "replaced existing native turn metadata entry"
            );
        }
    }

    pub fn forget_conversation(&self, conversation_id: ConversationId) {
        let mut guard = lock_unpoison(&self.inner);
        let before = guard.by_block.len();
        guard
            .by_block
            .retain(|_, (conv_id, _)| *conv_id != conversation_id);
        let removed = before.saturating_sub(guard.by_block.len());
        if removed > 0 {
            let remaining = &guard.by_block;
            let mut new_order = VecDeque::with_capacity(remaining.len());
            for id in guard.order.iter().copied() {
                if remaining.contains_key(&id) {
                    new_order.push_back(id);
                }
            }
            guard.order = new_order;
            debug!(
                conversation_id = conversation_id.as_i64(),
                removed, "evicted native turn metadata for forgotten conversation"
            );
        }
    }

    #[must_use]
    pub fn len(&self) -> usize {
        lock_unpoison(&self.inner).by_block.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        lock_unpoison(&self.inner).by_block.is_empty()
    }

    #[must_use]
    pub fn snapshot(&self, block_ids: &[BlockId]) -> HashMap<BlockId, BlockTurnMetadata> {
        let guard = lock_unpoison(&self.inner);
        let mut out = HashMap::new();
        for &block_id in block_ids {
            if let Some((_, meta)) = guard.by_block.get(&block_id)
                && out.insert(block_id, meta.clone()).is_some()
            {
                debug!(
                    block_id = block_id.as_i64(),
                    "duplicate block id in metadata snapshot"
                );
            }
        }
        out
    }
}

struct RegistryInner {
    instances: HashMap<ProviderInstanceId, Arc<dyn NativeProviderBackend>>,
    factories: HashMap<ProviderKind, Arc<dyn NativeProviderFactory>>,
    spend_sink: Arc<dyn SpendSink>,
}

pub struct ProviderRegistry {
    inner: StdMutex<RegistryInner>,
    accounting: ConversationAccountingState,
}

impl Default for ProviderRegistry {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: StdMutex::new(RegistryInner {
                instances: HashMap::new(),
                factories: HashMap::new(),
                spend_sink: Arc::new(NoopSpendSink),
            }),
            accounting: ConversationAccountingState::new(),
        }
    }

    pub fn record_side_request(&self, record: ConversationSideRequestRecord) {
        self.accounting.record_side_request(record);
    }

    #[must_use]
    pub fn side_requests_snapshot(
        &self,
        conv_id: ConversationId,
    ) -> ConversationSideRequestsSnapshot {
        self.accounting.side_requests_snapshot(conv_id)
    }

    #[must_use]
    pub fn side_request_records(
        &self,
        conv_id: ConversationId,
    ) -> Vec<ConversationSideRequestRecord> {
        self.accounting.side_requests(conv_id)
    }

    pub fn cache_pricing_snapshot(
        &self,
        provider_instance_id: ProviderInstanceId,
        model_id: String,
        pricing: ModelPricing,
    ) {
        self.accounting
            .cache_pricing_snapshot(provider_instance_id, model_id, pricing);
    }

    #[must_use]
    pub fn cached_pricing_snapshot(
        &self,
        provider_instance_id: &ProviderInstanceId,
        model_id: &str,
        price_version: &str,
    ) -> Option<ModelPricing> {
        self.accounting
            .cached_pricing_snapshot(provider_instance_id, model_id, price_version)
    }

    pub fn record_block_attribution(
        &self,
        conv_id: ConversationId,
        block_id: BlockId,
        provider_instance_id: ProviderInstanceId,
        model_id: String,
    ) {
        self.accounting
            .record_block_attribution(conv_id, block_id, provider_instance_id, model_id);
    }

    #[must_use]
    pub fn block_attribution(
        &self,
        conv_id: ConversationId,
        block_id: BlockId,
    ) -> Option<(ProviderInstanceId, String)> {
        self.accounting.block_attribution(conv_id, block_id)
    }

    pub fn record_compaction_failure(&self, conv_id: ConversationId, failed_at_history_chars: u64) {
        self.accounting
            .record_compaction_failure(conv_id, failed_at_history_chars);
    }

    pub fn clear_compaction_failure(&self, conv_id: ConversationId) {
        self.accounting.clear_compaction_failure(conv_id);
    }

    #[must_use]
    pub fn compaction_failure_backoff(
        &self,
        conv_id: ConversationId,
    ) -> Option<beamshift_ledger::compaction::CompactionFailureBackoff> {
        self.accounting.compaction_failure_backoff(conv_id)
    }

    pub fn forget_conversation_accounting(&self, conv_id: ConversationId) {
        self.accounting.forget_conversation(conv_id);
    }

    pub fn register_backend(&self, backend: Arc<dyn NativeProviderBackend>) {
        let id = backend.provider_instance_id().clone();
        if lock_unpoison(&self.inner)
            .instances
            .insert(id.clone(), backend)
            .is_some()
        {
            debug!(provider_instance_id = %id, "replaced registered native provider backend");
        }
    }

    pub fn unregister_backend(&self, id: &ProviderInstanceId) -> bool {
        lock_unpoison(&self.inner).instances.remove(id).is_some()
    }

    pub fn register_factory(&self, factory: Arc<dyn NativeProviderFactory>) {
        let kind = factory.kind();
        if lock_unpoison(&self.inner)
            .factories
            .insert(kind, factory)
            .is_some()
        {
            debug!(%kind, "replaced registered native provider factory");
        }
    }

    pub fn set_spend_sink(&self, sink: Arc<dyn SpendSink>) {
        lock_unpoison(&self.inner).spend_sink = sink;
    }

    #[must_use]
    pub fn spend_sink(&self) -> Arc<dyn SpendSink> {
        Arc::clone(&lock_unpoison(&self.inner).spend_sink)
    }

    #[must_use]
    pub fn get_registered_backend(
        &self,
        id: &ProviderInstanceId,
    ) -> Option<Arc<dyn NativeProviderBackend>> {
        lock_unpoison(&self.inner).instances.get(id).cloned()
    }

    #[must_use]
    pub fn has_registered_instance(&self, id: &ProviderInstanceId) -> bool {
        lock_unpoison(&self.inner).instances.contains_key(id)
    }

    #[must_use]
    pub fn has_factory(&self, kind: ProviderKind) -> bool {
        lock_unpoison(&self.inner).factories.contains_key(&kind)
    }

    #[must_use]
    pub fn is_instance_available(&self, store: &SqliteStore, id: &ProviderInstanceId) -> bool {
        let Ok(Some(record)) = store.get_provider_instance(id) else {
            return false;
        };
        if !record.enabled {
            return false;
        }
        if let Some(existing) = self.get_registered_backend(id) {
            return existing.provider_kind() == record.kind;
        }
        self.has_factory(record.kind)
    }

    pub fn resolve_backend(
        &self,
        store: &SqliteStore,
        id: &ProviderInstanceId,
    ) -> Result<Option<Arc<dyn NativeProviderBackend>>, NativeProviderBuildError> {
        let Some(record) = store
            .get_provider_instance(id)
            .map_err(NativeProviderBuildError::Store)?
        else {
            return Ok(None);
        };
        if !record.enabled {
            return Err(NativeProviderBuildError::Disabled {
                instance_id: id.clone(),
            });
        }
        if let Some(existing) = self.get_registered_backend(id) {
            if existing.provider_kind() != record.kind {
                return Err(NativeProviderBuildError::KindMismatch {
                    instance_id: id.clone(),
                    expected: record.kind,
                    actual: existing.provider_kind(),
                });
            }
            return Ok(Some(existing));
        }
        let factory = {
            let guard = lock_unpoison(&self.inner);
            guard.factories.get(&record.kind).cloned()
        };
        let Some(factory) = factory else {
            return Err(NativeProviderBuildError::UnsupportedKind { kind: record.kind });
        };
        let secret = store
            .get_provider_instance_secret(id)
            .map_err(NativeProviderBuildError::Store)?;
        let backend = factory.build(&record, secret)?;
        Ok(Some(backend))
    }
}
