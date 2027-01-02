// SPDX-License-Identifier: AGPL-3.0-only

pub mod accounting;
pub mod compaction;
mod compaction_prepare;
mod compaction_stream;
pub mod frontier;
pub mod llm_provider_adapter;
mod llm_provider_decisions;
mod llm_provider_stream;
pub mod media;
mod media_fs;
pub mod media_select;
pub mod native_loop;
mod native_recovery;
mod native_stream;
mod native_tool_round;
pub mod probe_gate;
pub mod projection;
pub mod request_path;
pub mod target;
pub mod tools;

pub use beamshift_server::model_execution_seam::{registry, spend, types};

#[cfg(test)]
mod tests;

use std::sync::Arc;

use beamshift_contracts::llm::RequestKind;
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_store::SqliteStore;
use tokio_util::sync::CancellationToken;

use crate::harness_policy::HarnessPolicy;

pub use accounting::compute_conversation_accounting_dtos;
pub use compaction::{
    CompactionTargetSpec, compact_for_model_switch, compact_for_model_switch_with_commit,
    history_exceeds_model_switch_threshold, run_manual_compaction, validate_compaction_effort,
};
pub use llm_provider_adapter::LlmProviderRuntime;
pub use media::{MediaFallbackCache, MediaTransportResolver, WorkspaceMediaTransportResolver};
pub use native_loop::{NativeLoopError, NativeTurnContext, run_native_turn};
pub(crate) use native_recovery::LinkedCancelToken;
pub use registry::{ProviderRegistry, TurnMetadataStore};
pub use request_path::{
    CliRequestFallback, ModelRequestError, ModelRequestInput, ModelRequestPath, ModelRequestSender,
};
pub use target::{
    ModelTarget, TargetResolutionError, allowed_harnesses_with_providers,
    is_native_model_allowed_by_curation, resolve_model_target, resolve_role_chain_with_providers,
};
pub use tools::{
    NativeToolExecutor, NativeToolScope, NoopNativeToolExecutor, wire_native_tool_executor,
};
pub use types::{NativeTurnError, NativeTurnOutcome};

pub struct TurnExecutor {
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    providers: Arc<ProviderRegistry>,
}

impl TurnExecutor {
    #[must_use]
    pub const fn new(
        store: Arc<SqliteStore>,
        harnesses: Arc<HarnessPolicy>,
        providers: Arc<ProviderRegistry>,
    ) -> Self {
        Self {
            store,
            harnesses,
            providers,
        }
    }

    pub fn resolve_target(
        &self,
        harness: &HarnessId,
        model_id: &str,
        effort: ReasoningEffortLevel,
        request_kind: RequestKind,
    ) -> Result<ModelTarget, TargetResolutionError> {
        resolve_model_target(
            &self.store,
            &self.harnesses,
            &self.providers,
            harness,
            model_id,
            effort,
            request_kind,
        )
    }

    pub async fn execute_native_turn(
        &self,
        context: &NativeTurnContext,
        cancel: CancellationToken,
    ) -> Result<NativeTurnOutcome, NativeLoopError> {
        run_native_turn(context, cancel).await
    }

    #[must_use]
    pub fn request_sender(
        &self,
        cli_fallback: Option<Arc<dyn CliRequestFallback>>,
    ) -> ModelRequestSender {
        ModelRequestSender::new(
            Arc::clone(&self.store),
            Arc::clone(&self.harnesses),
            Arc::clone(&self.providers),
            cli_fallback,
        )
    }
}
