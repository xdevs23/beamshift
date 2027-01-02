// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_contracts::llm::{
    LearnedCapabilityLimits, ProviderInstanceId, ProviderKind, ReasoningOrigin, RequestKind,
    RequestUsage, WireFormat,
};
use beamshift_core::ledger::{BlockId, ConversationId};
use beamshift_ledger::compaction::{CompactionEnd, CompactionTrigger};
use beamshift_ledger::projection::InlineMedia;
use beamshift_store::SqliteStore;
use tokio::task;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;

use super::compaction::{maybe_run_threshold_compaction, run_native_compaction};
use super::frontier::{assert_forward_frontier_clean, history_character_count};
use super::media::{MediaFallbackCache, MediaTransportResolver};
use super::media_select::{MediaSelectionSummary, select_native_media};
use super::native_recovery::{
    RecoveryContext, clear_tails, collect_sent_reasoning_origins, load_blocks_with_clean_frontier,
    stamp_capability_if_changed, try_recover_error,
};
use super::native_stream::{StreamRoundState, consume_stream_round};
use super::native_tool_round::{
    CANCELLED_TOOL_ERROR, INTERRUPTED_TOOL_ERROR, close_committed_calls, execute_tool_round,
    finalize_and_persist_spend,
};
use super::projection::fold_native_history;
use super::registry::{NativeProviderBackend, ProviderRegistry, TurnMetadataStore};
use super::spend::RequestSpendGuard;
use super::target::{
    ResolvedNativeModelInfo, latest_learned_limits_from_blocks, resolve_native_model_info,
};
use super::tools::{NativeToolExecutor, NativeToolScope};
use super::types::{
    NativeFinishReason, NativeToolCall, NativeTurnError, NativeTurnOutcome, NativeTurnRequest,
};

pub use super::native_recovery::NativeLoopError;

const TOOL_ROUND_LIMIT_ERROR: &str = "Maximum native tool rounds exceeded.";
pub const MAX_NATIVE_TOOL_ROUNDS: u32 = 64;
const MAX_OVERFLOW_COMPACTIONS_PER_ROUND: u32 = 4;

pub struct NativeTurnContext {
    pub conversation_id: ConversationId,
    pub provider_instance_id: ProviderInstanceId,
    pub model_id: String,
    pub wire_format: WireFormat,
    pub effort: ReasoningEffortLevel,
    pub tool_scope: NativeToolScope,
    pub media_resolver: Arc<dyn MediaTransportResolver>,
    pub media_cache: Arc<MediaFallbackCache>,
    pub tool_executor: Arc<dyn NativeToolExecutor>,
    pub turn_metadata: Arc<TurnMetadataStore>,
    pub store: Arc<SqliteStore>,
    pub bus: Arc<ChangeHub>,
    pub providers: Arc<ProviderRegistry>,
}

struct LoopState {
    learned_limits: LearnedCapabilityLimits,
    refused_origins: HashSet<ReasoningOrigin>,
    tool_media_by_block: HashMap<BlockId, Vec<InlineMedia>>,
    total_usage: RequestUsage,
    tool_rounds: u32,
    recovery_attempts: u32,
    overflow_compactions: u32,
    threshold_checked_this_round: bool,
    emitted_assistant_text: bool,
    final_response_id: Option<String>,
    finish_reason: Option<NativeFinishReason>,
    last_folded_block_id: Option<BlockId>,
}

impl LoopState {
    fn snapshot_outcome(
        &self,
        completed: bool,
        cancelled: bool,
        failure: Option<NativeTurnError>,
    ) -> NativeTurnOutcome {
        NativeTurnOutcome {
            completed,
            cancelled,
            emitted_assistant_text: self.emitted_assistant_text,
            tool_rounds: self.tool_rounds,
            final_response_id: self.final_response_id.clone(),
            finish_reason: self.finish_reason.clone(),
            last_folded_block_id: self.last_folded_block_id,
            total_usage: self.total_usage.clone(),
            failure,
        }
    }
}

enum RoundControl {
    Retry,
    Finish(Box<NativeTurnOutcome>),
    ExecuteTools(Vec<(BlockId, NativeToolCall)>),
}

struct PreparedRound {
    request: NativeTurnRequest,
    model_info: ResolvedNativeModelInfo,
    media_summary: MediaSelectionSummary,
    sent_reasoning_origins: HashSet<ReasoningOrigin>,
    history_chars: u64,
    last_block_id: Option<BlockId>,
}

async fn prepare_round_request(
    ctx: &NativeTurnContext,
    expected_kind: ProviderKind,
    current_origin: &ReasoningOrigin,
    state: &LoopState,
) -> Result<PreparedRound, NativeLoopError> {
    let blocks = load_blocks_with_clean_frontier(&ctx.store, &ctx.bus, ctx.conversation_id).await?;
    let last_block_id = blocks.last().map(|block| block.id);
    let store = Arc::clone(&ctx.store);
    let provider_id = ctx.provider_instance_id.clone();
    let model_id = ctx.model_id.clone();
    let wire_format = ctx.wire_format;
    let learned = state.learned_limits.clone();
    let model_info = task::spawn_blocking(move || {
        resolve_native_model_info(
            &store,
            &provider_id,
            Some(expected_kind),
            &model_id,
            wire_format,
            Some(&learned),
        )
    })
    .await
    .map_err(|source| NativeLoopError::BlockingTask {
        operation: "resolve native model info",
        source,
    })?
    .map_err(NativeLoopError::Target)?;
    stamp_capability_if_changed(ctx, &blocks, &model_info).await?;

    let block_ids: Vec<BlockId> = blocks.iter().map(|block| block.id).collect();
    let metadata_snapshot = ctx.turn_metadata.snapshot(&block_ids);
    let mut folded = fold_native_history(
        &blocks,
        &metadata_snapshot,
        &state.tool_media_by_block,
        current_origin,
    );
    if let Err(call_ids) = assert_forward_frontier_clean(&folded.messages) {
        return Err(NativeLoopError::UnresolvedToolFrontier { call_ids });
    }

    let conv_id = ctx.conversation_id;
    let caps_for_media = model_info.capabilities.capabilities.clone();
    let resolver = Arc::clone(&ctx.media_resolver);
    let media_cache = Arc::clone(&ctx.media_cache);
    let mut messages = folded.messages;
    let (messages, media_summary) = task::spawn_blocking(move || {
        let summary = select_native_media(
            conv_id,
            &mut messages,
            &caps_for_media,
            resolver.as_ref(),
            &media_cache,
        );
        (messages, summary)
    })
    .await
    .map_err(|source| NativeLoopError::BlockingTask {
        operation: "select native media",
        source,
    })?;
    folded.messages = messages;

    let sent_reasoning_origins = collect_sent_reasoning_origins(&folded.messages);
    let history_chars = history_character_count(&folded);
    let tools = if model_info.capabilities.capabilities.supports_tool_calls() {
        ctx.tool_executor.list_tools(&ctx.tool_scope).await
    } else {
        Vec::new()
    };
    let request = NativeTurnRequest {
        provider_instance_id: ctx.provider_instance_id.clone(),
        model_id: ctx.model_id.clone(),
        wire_format: ctx.wire_format,
        request_kind: RequestKind::Chat,
        effort: ctx.effort,
        system_prefix: folded.system_prefix,
        messages: folded.messages,
        tools,
        tool_choice: None,
        structured_output: None,
        capabilities: model_info.capabilities.capabilities.clone(),
    };
    Ok(PreparedRound {
        request,
        model_info,
        media_summary,
        sent_reasoning_origins,
        history_chars,
        last_block_id,
    })
}

async fn finish_round_stream(
    ctx: &NativeTurnContext,
    round: StreamRoundState,
    mut spend_guard: RequestSpendGuard,
    recovery_ctx: &RecoveryContext<'_>,
    state: &mut LoopState,
    cancel: &CancellationToken,
) -> Result<RoundControl, NativeLoopError> {
    clear_tails(ctx).await;
    if round.emitted_assistant_text {
        state.emitted_assistant_text = true;
    }
    if let Some(block_id) = round.last_assistant_block_id {
        spend_guard.set_target_block(ctx.conversation_id, block_id);
    }
    spend_guard.set_response_id(round.response_id.clone());
    state.finish_reason.clone_from(&round.finish_reason);

    let finish_cancelled = matches!(round.finish_reason, Some(NativeFinishReason::Cancelled));
    if round.cancelled || cancel.is_cancelled() || finish_cancelled {
        close_committed_calls(ctx, round.committed_tool_calls, CANCELLED_TOOL_ERROR).await?;
        finalize_and_persist_spend(&ctx.store, spend_guard, true, &mut state.total_usage).await;
        state.final_response_id = Some(round.response_id);
        return Ok(RoundControl::Finish(Box::new(
            state.snapshot_outcome(false, true, None),
        )));
    }

    let stream_error = round.stream_error.or_else(|| {
        matches!(round.finish_reason, Some(NativeFinishReason::ContentFilter)).then(|| {
            NativeTurnError::ContentFiltered {
                message: String::from("Response terminated by provider content filter."),
            }
        })
    });

    if let Some(err) = stream_error {
        let can_recover = !spend_guard.has_begun() && round.committed_tool_calls.is_empty();
        if can_recover
            && matches!(err, NativeTurnError::ContextOverflow { .. })
            && state.overflow_compactions < MAX_OVERFLOW_COMPACTIONS_PER_ROUND
        {
            drop(spend_guard.finalize(true));
            state.overflow_compactions = state.overflow_compactions.saturating_add(1);
            match run_native_compaction(ctx, CompactionTrigger::Overflow, cancel.clone()).await? {
                CompactionEnd::Compacted { .. } => return Ok(RoundControl::Retry),
                CompactionEnd::Cancelled { .. } => {
                    return Ok(RoundControl::Finish(Box::new(
                        state.snapshot_outcome(false, true, None),
                    )));
                }
                CompactionEnd::NoCut { .. } | CompactionEnd::Failed { .. } => {
                    return Ok(RoundControl::Finish(Box::new(state.snapshot_outcome(
                        false,
                        false,
                        Some(err),
                    ))));
                }
            }
        }
        if can_recover
            && try_recover_error(
                ctx,
                &err,
                recovery_ctx,
                &mut state.recovery_attempts,
                &mut state.refused_origins,
                &mut state.learned_limits,
            )
            .await?
        {
            drop(spend_guard.finalize(true));
            return Ok(RoundControl::Retry);
        }
        close_committed_calls(ctx, round.committed_tool_calls, INTERRUPTED_TOOL_ERROR).await?;
        finalize_and_persist_spend(&ctx.store, spend_guard, true, &mut state.total_usage).await;
        state.final_response_id = Some(round.response_id);
        let cancelled = matches!(err, NativeTurnError::Cancelled);
        return Ok(RoundControl::Finish(Box::new(state.snapshot_outcome(
            false,
            cancelled,
            Some(err),
        ))));
    }

    state.final_response_id = Some(round.response_id);
    finalize_and_persist_spend(&ctx.store, spend_guard, false, &mut state.total_usage).await;
    if round.committed_tool_calls.is_empty() {
        return Ok(RoundControl::Finish(Box::new(
            state.snapshot_outcome(true, false, None),
        )));
    }
    if state.tool_rounds >= MAX_NATIVE_TOOL_ROUNDS {
        close_committed_calls(ctx, round.committed_tool_calls, TOOL_ROUND_LIMIT_ERROR).await?;
        return Ok(RoundControl::Finish(Box::new(state.snapshot_outcome(
            false,
            false,
            Some(NativeTurnError::ToolRoundLimitExceeded {
                max_rounds: MAX_NATIVE_TOOL_ROUNDS,
            }),
        ))));
    }
    Ok(RoundControl::ExecuteTools(round.committed_tool_calls))
}

async fn run_single_round(
    ctx: &NativeTurnContext,
    backend: &Arc<dyn NativeProviderBackend>,
    current_origin: &ReasoningOrigin,
    state: &mut LoopState,
    cancel: &CancellationToken,
) -> Result<RoundControl, NativeLoopError> {
    let prepared =
        prepare_round_request(ctx, backend.provider_kind(), current_origin, state).await?;
    state.last_folded_block_id = prepared.last_block_id;
    if !state.threshold_checked_this_round {
        state.threshold_checked_this_round = true;
        if let Some(outcome) = maybe_run_threshold_compaction(
            ctx,
            &prepared.model_info,
            prepared.history_chars,
            cancel.clone(),
        )
        .await?
        {
            match outcome {
                CompactionEnd::Compacted { .. } => return Ok(RoundControl::Retry),
                CompactionEnd::Cancelled { .. } => {
                    return Ok(RoundControl::Finish(Box::new(
                        state.snapshot_outcome(false, true, None),
                    )));
                }
                CompactionEnd::NoCut { .. } | CompactionEnd::Failed { .. } => {}
            }
        }
    }
    let recovery_ctx = RecoveryContext {
        sent_images: prepared.media_summary.selected_images,
        current_max_images: prepared
            .model_info
            .capabilities
            .capabilities
            .max_images_per_request,
        sent_reasoning_origins: &prepared.sent_reasoning_origins,
    };
    let mut spend_guard = RequestSpendGuard::new(
        ctx.provider_instance_id.clone(),
        ctx.model_id.clone(),
        RequestKind::Chat,
        prepared.model_info.pricing,
        prepared.history_chars,
        ctx.providers.spend_sink(),
    );
    let stream_rx = match backend.stream_turn(prepared.request, cancel.clone()).await {
        Ok(rx) => rx,
        Err(err) => {
            drop(spend_guard.finalize(true));
            if matches!(err, NativeTurnError::ContextOverflow { .. })
                && state.overflow_compactions < MAX_OVERFLOW_COMPACTIONS_PER_ROUND
            {
                state.overflow_compactions = state.overflow_compactions.saturating_add(1);
                match run_native_compaction(ctx, CompactionTrigger::Overflow, cancel.clone())
                    .await?
                {
                    CompactionEnd::Compacted { .. } => return Ok(RoundControl::Retry),
                    CompactionEnd::Cancelled { .. } => {
                        clear_tails(ctx).await;
                        return Ok(RoundControl::Finish(Box::new(
                            state.snapshot_outcome(false, true, None),
                        )));
                    }
                    CompactionEnd::NoCut { .. } | CompactionEnd::Failed { .. } => {
                        clear_tails(ctx).await;
                        return Ok(RoundControl::Finish(Box::new(state.snapshot_outcome(
                            false,
                            false,
                            Some(err),
                        ))));
                    }
                }
            }
            let recovered = try_recover_error(
                ctx,
                &err,
                &recovery_ctx,
                &mut state.recovery_attempts,
                &mut state.refused_origins,
                &mut state.learned_limits,
            )
            .await?;
            if recovered {
                return Ok(RoundControl::Retry);
            }
            clear_tails(ctx).await;
            let cancelled = matches!(err, NativeTurnError::Cancelled) || cancel.is_cancelled();
            return Ok(RoundControl::Finish(Box::new(state.snapshot_outcome(
                false,
                cancelled,
                (!cancelled).then_some(err),
            ))));
        }
    };
    let round =
        consume_stream_round(ctx, current_origin, stream_rx, &mut spend_guard, cancel).await?;
    finish_round_stream(ctx, round, spend_guard, &recovery_ctx, state, cancel).await
}

pub async fn run_native_turn(
    ctx: &NativeTurnContext,
    cancel: CancellationToken,
) -> Result<NativeTurnOutcome, NativeLoopError> {
    let providers = Arc::clone(&ctx.providers);
    let store = Arc::clone(&ctx.store);
    let provider_id = ctx.provider_instance_id.clone();
    let backend = task::spawn_blocking(move || providers.resolve_backend(&store, &provider_id))
        .await
        .map_err(|source| NativeLoopError::BlockingTask {
            operation: "resolve native provider backend",
            source,
        })?
        .map_err(NativeLoopError::ProviderBuild)?
        .ok_or_else(|| NativeLoopError::MissingProviderBackend {
            provider_instance_id: ctx.provider_instance_id.clone(),
        })?;
    let current_origin = ReasoningOrigin::try_new(ctx.provider_instance_id.as_str(), &ctx.model_id)
        .map_err(|_| NativeLoopError::InvalidOrigin {
            provider_instance_id: ctx.provider_instance_id.clone(),
            model_id: ctx.model_id.clone(),
        })?;

    let initial_blocks =
        load_blocks_with_clean_frontier(&ctx.store, &ctx.bus, ctx.conversation_id).await?;
    let mut state = LoopState {
        learned_limits: latest_learned_limits_from_blocks(
            &initial_blocks,
            &ctx.provider_instance_id,
            &ctx.model_id,
        ),
        refused_origins: HashSet::new(),
        tool_media_by_block: HashMap::new(),
        total_usage: RequestUsage::default(),
        tool_rounds: 0,
        recovery_attempts: 0,
        overflow_compactions: 0,
        threshold_checked_this_round: false,
        emitted_assistant_text: false,
        final_response_id: None,
        finish_reason: None,
        last_folded_block_id: initial_blocks.last().map(|block| block.id),
    };

    loop {
        if cancel.is_cancelled() {
            clear_tails(ctx).await;
            return Ok(state.snapshot_outcome(false, true, None));
        }
        match run_single_round(ctx, &backend, &current_origin, &mut state, &cancel).await? {
            RoundControl::Retry => {}
            RoundControl::Finish(outcome) => return Ok(*outcome),
            RoundControl::ExecuteTools(calls) => {
                state.recovery_attempts = 0;
                state.overflow_compactions = 0;
                state.threshold_checked_this_round = false;
                state.tool_rounds = state.tool_rounds.saturating_add(1);
                execute_tool_round(ctx, &calls, &mut state.tool_media_by_block, &cancel).await?;
            }
        }
    }
}
