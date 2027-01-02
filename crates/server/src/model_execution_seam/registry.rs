// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_contracts::llm::{ProviderInstanceId, ProviderKind, ReasoningOrigin};
use beamshift_core::ledger::BlockId;
use beamshift_core::llm::{ProviderInstanceRecord, ProviderInstanceStore, SecretString};
use beamshift_ledger::projection::ReasoningPart;
use beamshift_store::{ProviderInstanceStoreError, SqliteStore};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::spend::{InMemorySpendSink, SpendSink};
use super::types::{NativeStreamEvent, NativeTurnError, NativeTurnRequest};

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
    Store(ProviderInstanceStoreError),
    Backend {
        instance_id: ProviderInstanceId,
        source: Box<dyn Error + Send + Sync>,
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
            Self::Store(err) => write!(formatter, "failed to load provider instance: {err}"),
            Self::Backend {
                instance_id,
                source,
            } => write!(
                formatter,
                "failed to initialize provider backend '{instance_id}': {source}"
            ),
        }
    }
}

impl Error for NativeProviderBuildError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Backend { source, .. } => Some(source.as_ref()),
            Self::MissingSecret { .. } | Self::UnsupportedKind { .. } | Self::Disabled { .. } => {
                None
            }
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

#[derive(Default)]
pub struct TurnMetadataStore {
    by_block: StdMutex<HashMap<BlockId, BlockTurnMetadata>>,
}

impl TurnMetadataStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record(&self, block_id: BlockId, metadata: BlockTurnMetadata) {
        if lock_unpoison(&self.by_block)
            .insert(block_id, metadata)
            .is_some()
        {
            debug!(
                block_id = block_id.as_i64(),
                "replaced existing native turn metadata entry"
            );
        }
    }

    #[must_use]
    pub fn snapshot(&self, block_ids: &[BlockId]) -> HashMap<BlockId, BlockTurnMetadata> {
        let guard = lock_unpoison(&self.by_block);
        let mut out = HashMap::new();
        for &block_id in block_ids {
            if let Some(meta) = guard.get(&block_id)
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
                spend_sink: Arc::new(InMemorySpendSink::new()),
            }),
        }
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
        if self.has_registered_instance(id) {
            return true;
        }
        match store.get_provider_instance(id) {
            Ok(Some(record)) if record.enabled => self.has_factory(record.kind),
            Ok(_) | Err(_) => false,
        }
    }

    pub fn resolve_backend(
        &self,
        store: &SqliteStore,
        id: &ProviderInstanceId,
    ) -> Result<Option<Arc<dyn NativeProviderBackend>>, NativeProviderBuildError> {
        if let Some(existing) = self.get_registered_backend(id) {
            return Ok(Some(existing));
        }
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
