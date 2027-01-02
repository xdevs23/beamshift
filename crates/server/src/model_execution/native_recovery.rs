// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashSet};
use std::error::Error;
use std::fmt;
use std::sync::Arc;

use beamshift_contracts::llm::{LearnedCapabilityLimits, ProviderInstanceId, ReasoningOrigin};
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, ConversationId, LedgerStore, ModelCapabilityBlock,
    NewBlock, ReasoningRefusalBlock,
};
use beamshift_ledger::projection::{ContentPart, NeutralMessage};
use beamshift_store::{SqliteStore, StoreError};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::bus::{ChangeHub, push_conversation_ledger};

use super::frontier::{find_unresolved_ledger_tool_calls, should_stamp_capability_block};
use super::native_loop::NativeTurnContext;
use super::native_stream::run_store;
use super::registry::NativeProviderBuildError;
use super::spend::{RecordedSpend, persist_recorded_spend_usage};
use super::target::{ResolvedNativeModelInfo, TargetResolutionError};
use super::types::NativeTurnError;

const PRIOR_UNRESOLVED_TOOL_ERROR: &str = "Previous turn ended before this tool call finished.";
pub(super) const MAX_RECOVERY_ATTEMPTS_PER_ROUND: u32 = 6;

pub(crate) struct LinkedCancelToken {
    effective: CancellationToken,
    stop: CancellationToken,
}

impl LinkedCancelToken {
    #[must_use]
    pub(crate) fn new(
        primary: &CancellationToken,
        detach: &CancellationToken,
        shutdown: &CancellationToken,
    ) -> Self {
        let effective = primary.child_token();
        let stop = CancellationToken::new();
        if detach.is_cancelled() || shutdown.is_cancelled() {
            effective.cancel();
            return Self { effective, stop };
        }
        let eff_clone = effective.clone();
        let stop_clone = stop.clone();
        let detach_clone = detach.clone();
        let shutdown_clone = shutdown.clone();
        drop(tokio::spawn(async move {
            tokio::select! {
                () = stop_clone.cancelled() => {}
                () = eff_clone.cancelled() => {}
                () = detach_clone.cancelled() => eff_clone.cancel(),
                () = shutdown_clone.cancelled() => eff_clone.cancel(),
            }
        }));
        Self { effective, stop }
    }

    #[must_use]
    pub(crate) fn token(&self) -> CancellationToken {
        self.effective.clone()
    }
}

impl Drop for LinkedCancelToken {
    fn drop(&mut self) {
        self.stop.cancel();
    }
}

#[derive(Debug)]
pub enum NativeLoopError {
    MissingProviderBackend {
        provider_instance_id: ProviderInstanceId,
    },
    ProviderBuild(NativeProviderBuildError),
    Target(TargetResolutionError),
    InvalidOrigin {
        provider_instance_id: ProviderInstanceId,
        model_id: String,
    },
    UnresolvedToolFrontier {
        call_ids: Vec<String>,
    },
    Store(StoreError),
    BlockingTask {
        operation: &'static str,
        source: task::JoinError,
    },
}

impl fmt::Display for NativeLoopError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingProviderBackend {
                provider_instance_id,
            } => write!(
                formatter,
                "no native provider backend registered for '{provider_instance_id}'"
            ),
            Self::ProviderBuild(err) => err.fmt(formatter),
            Self::Target(err) => err.fmt(formatter),
            Self::InvalidOrigin {
                provider_instance_id,
                model_id,
            } => write!(
                formatter,
                "invalid reasoning origin for provider '{provider_instance_id}' model '{model_id}'"
            ),
            Self::UnresolvedToolFrontier { call_ids } => write!(
                formatter,
                "forward frontier invariant violated: unresolved tool call(s): {}",
                call_ids.join(", ")
            ),
            Self::Store(err) => write!(formatter, "native turn ledger operation failed: {err}"),
            Self::BlockingTask { operation, source } => {
                write!(formatter, "native turn {operation} task failed: {source}")
            }
        }
    }
}

impl Error for NativeLoopError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ProviderBuild(err) => Some(err),
            Self::Target(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::BlockingTask { source, .. } => Some(source),
            Self::MissingProviderBackend { .. }
            | Self::InvalidOrigin { .. }
            | Self::UnresolvedToolFrontier { .. } => None,
        }
    }
}

pub(super) fn collect_sent_reasoning_origins(
    messages: &[NeutralMessage],
) -> HashSet<ReasoningOrigin> {
    let mut origins = HashSet::new();
    for message in messages {
        for part in &message.parts {
            if let ContentPart::ReasoningPart(reasoning) = part {
                origins.extend([reasoning.origin().clone()]);
            }
        }
    }
    origins
}

pub(super) async fn persist_recorded_spend_async(
    store: &Arc<SqliteStore>,
    recorded: &RecordedSpend,
) {
    if recorded.conversation_id.is_none() || recorded.block_id.is_none() {
        return;
    }
    let store = Arc::clone(store);
    let record = recorded.clone();
    if let Err(err) =
        task::spawn_blocking(move || persist_recorded_spend_usage(&store, &record)).await
    {
        warn!(%err, "failed to join block request usage persistence task");
    }
}

pub(super) async fn append_unresolved_tool_errors(
    store: &Arc<SqliteStore>,
    bus: &Arc<ChangeHub>,
    conv_id: ConversationId,
    unresolved: BTreeMap<BlockId, String>,
    message: &str,
) -> Result<(), NativeLoopError> {
    if unresolved.is_empty() {
        return Ok(());
    }
    let blocks: Vec<NewBlock> = unresolved
        .into_iter()
        .map(|(source_block_id, call_id)| {
            NewBlock::visible(BlockPayload::ToolError {
                call_id,
                source_block_id: BlockRef::Stored(source_block_id),
                message: message.to_owned(),
            })
        })
        .collect();
    let ids = run_store(store, "append unresolved tool errors", move |s| {
        s.append_blocks(conv_id, &blocks)
    })
    .await?;
    debug!(
        conversation_id = conv_id.as_i64(),
        count = ids.len(),
        "closed unresolved tool calls on forward frontier"
    );
    push_conversation_ledger(store, bus, conv_id).await;
    Ok(())
}

pub(super) async fn load_blocks_with_clean_frontier(
    store: &Arc<SqliteStore>,
    bus: &Arc<ChangeHub>,
    conv_id: ConversationId,
) -> Result<Vec<Block>, NativeLoopError> {
    let blocks = run_store(store, "list conversation blocks", move |s| {
        s.list_blocks(conv_id)
    })
    .await?;
    let unresolved = find_unresolved_ledger_tool_calls(&blocks);
    if unresolved.is_empty() {
        return Ok(blocks);
    }
    append_unresolved_tool_errors(store, bus, conv_id, unresolved, PRIOR_UNRESOLVED_TOOL_ERROR)
        .await?;
    run_store(store, "reload blocks after frontier cleanup", move |s| {
        s.list_blocks(conv_id)
    })
    .await
}

pub(super) async fn stamp_capability_if_changed(
    ctx: &NativeTurnContext,
    blocks: &[Block],
    info: &ResolvedNativeModelInfo,
) -> Result<(), NativeLoopError> {
    let candidate = ModelCapabilityBlock {
        provider_instance_id: Some(ctx.provider_instance_id.clone()),
        model_id: ctx.model_id.clone(),
        wire_format: ctx.wire_format,
        capabilities: info.capabilities.capabilities.clone(),
        learned_limits: info.learned_limits.clone(),
        sources: info.capabilities.sources.clone(),
    };
    if !should_stamp_capability_block(blocks, &candidate) {
        return Ok(());
    }
    let conv_id = ctx.conversation_id;
    let block = NewBlock::hidden(BlockPayload::ModelCapability(Box::new(candidate)));
    let ids = run_store(&ctx.store, "stamp model capability block", move |s| {
        s.append_blocks(conv_id, &[block])
    })
    .await?;
    debug!(
        conversation_id = conv_id.as_i64(),
        count = ids.len(),
        "stamped model capability delta block"
    );
    Ok(())
}

pub(super) async fn clear_tails(ctx: &NativeTurnContext) {
    let conv_id = ctx.conversation_id;
    if let Err(err) = run_store(&ctx.store, "clear streaming tails", move |s| {
        s.clear_streaming_tails(conv_id)
    })
    .await
    {
        warn!(
            conversation_id = conv_id.as_i64(),
            error = &err as &dyn Error,
            "failed to clear streaming tails after native round"
        );
    }
}

pub(super) struct RecoveryContext<'a> {
    pub(super) sent_images: u32,
    pub(super) current_max_images: Option<u32>,
    pub(super) sent_reasoning_origins: &'a HashSet<ReasoningOrigin>,
}

pub(super) async fn try_recover_error(
    ctx: &NativeTurnContext,
    err: &NativeTurnError,
    recovery_ctx: &RecoveryContext<'_>,
    recovery_attempts: &mut u32,
    refused_origins: &mut HashSet<ReasoningOrigin>,
    learned_limits: &mut LearnedCapabilityLimits,
) -> Result<bool, NativeLoopError> {
    if *recovery_attempts >= MAX_RECOVERY_ATTEMPTS_PER_ROUND {
        return Ok(false);
    }
    match err {
        NativeTurnError::ReasoningRefused { origin, message } => {
            if !recovery_ctx.sent_reasoning_origins.contains(origin) {
                return Ok(false);
            }
            if !refused_origins.insert(origin.clone()) {
                return Ok(false);
            }
            *recovery_attempts = recovery_attempts.saturating_add(1);
            let refusal = ReasoningRefusalBlock {
                origin: origin.clone(),
                reason: (!message.trim().is_empty()).then(|| message.clone()),
            };
            let conv_id = ctx.conversation_id;
            let block = NewBlock::hidden(BlockPayload::ReasoningRefusal(refusal));
            let ids = run_store(&ctx.store, "append reasoning refusal block", move |s| {
                s.append_blocks(conv_id, &[block])
            })
            .await?;
            debug!(
                conversation_id = conv_id.as_i64(),
                count = ids.len(),
                "recorded reasoning refusal block for bounded retry"
            );
            Ok(true)
        }
        NativeTurnError::TooManyImages { limit, .. } => {
            let sent_images = recovery_ctx.sent_images;
            if sent_images == 0 {
                return Ok(false);
            }
            let candidate_limit = match *limit {
                Some(reported) => reported,
                None => sent_images / 2,
            };
            if candidate_limit >= sent_images {
                return Ok(false);
            }
            if let Some(current) = recovery_ctx.current_max_images
                && candidate_limit >= current
            {
                return Ok(false);
            }
            *recovery_attempts = recovery_attempts.saturating_add(1);
            learned_limits.max_images_per_request = Some(candidate_limit);
            Ok(true)
        }
        NativeTurnError::ContextOverflow { .. }
        | NativeTurnError::Throttle { .. }
        | NativeTurnError::Auth { .. }
        | NativeTurnError::Quota { .. }
        | NativeTurnError::Connectivity { .. }
        | NativeTurnError::StreamClosedUnexpectedly { .. }
        | NativeTurnError::ContentFiltered { .. }
        | NativeTurnError::ToolRoundLimitExceeded { .. }
        | NativeTurnError::TooManyToolCalls { .. }
        | NativeTurnError::ClientError { .. }
        | NativeTurnError::Cancelled => Ok(false),
    }
}
