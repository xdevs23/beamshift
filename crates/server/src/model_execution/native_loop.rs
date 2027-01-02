// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_contracts::llm::{
    LearnedCapabilityLimits, ProviderInstanceId, ReasoningOrigin, RequestKind, RequestUsage,
    WireFormat,
};
use beamshift_core::ledger::{
    BlockId, BlockPayload, BlockRef, ConversationId, LedgerStore, NewBlock, RenderVersion,
};
use beamshift_ledger::projection::InlineMedia;
use beamshift_store::SqliteStore;
use futures_util::future::join_all;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::bus::{ChangeHub, push_conversation_ledger};

use super::frontier::{assert_forward_frontier_clean, history_character_count};
use super::media::{MediaFallbackCache, MediaTransportResolver};
use super::media_select::{MediaSelectionSummary, select_native_media};
use super::native_recovery::{
    append_unresolved_tool_errors, clear_tails, load_blocks_with_clean_frontier,
    stamp_capability_if_changed, try_recover_error,
};
use super::native_stream::{StreamRoundState, consume_stream_round, run_store};
use super::projection::fold_native_history;
use super::registry::{NativeProviderBackend, ProviderRegistry, TurnMetadataStore};
use super::spend::RequestSpendGuard;
use super::target::{
    ResolvedNativeModelInfo, latest_learned_limits_from_blocks, resolve_native_model_info,
};
use super::tools::{NativeToolExecutionResult, NativeToolExecutor, NativeToolScope};
use super::types::{NativeToolCall, NativeTurnError, NativeTurnOutcome, NativeTurnRequest};

pub use super::native_recovery::NativeLoopError;

const INTERRUPTED_TOOL_ERROR: &str = "Interrupted before tool execution completed.";
const CANCELLED_TOOL_ERROR: &str = "Cancelled.";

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
    emitted_assistant_text: bool,
    final_response_id: Option<String>,
}

impl LoopState {
    fn into_outcome(
        self,
        completed: bool,
        cancelled: bool,
        failure: Option<NativeTurnError>,
    ) -> NativeTurnOutcome {
        NativeTurnOutcome {
            completed,
            cancelled,
            emitted_assistant_text: self.emitted_assistant_text,
            tool_rounds: self.tool_rounds,
            final_response_id: self.final_response_id,
            total_usage: self.total_usage,
            failure,
        }
    }
}

enum RoundControl {
    Retry,
    Finish(Box<NativeTurnOutcome>),
    ExecuteTools(Vec<(BlockId, NativeToolCall)>),
}

fn add_usage(total: &mut RequestUsage, delta: &RequestUsage) {
    total.input_tokens = total.input_tokens.saturating_add(delta.input_tokens);
    total.output_tokens = total.output_tokens.saturating_add(delta.output_tokens);
    if let Some(reasoning) = delta.reasoning_tokens {
        total.reasoning_tokens = Some(
            total
                .reasoning_tokens
                .unwrap_or(0)
                .saturating_add(reasoning),
        );
    }
    if let Some(cached) = delta.cached_input {
        total.cached_input = Some(total.cached_input.unwrap_or(0).saturating_add(cached));
    }
    if let Some(write) = delta.cache_write {
        total.cache_write = Some(total.cache_write.unwrap_or(0).saturating_add(write));
    }
}

async fn execute_tool_round(
    ctx: &NativeTurnContext,
    committed_calls: &[(BlockId, NativeToolCall)],
    tool_media_by_block: &mut HashMap<BlockId, Vec<InlineMedia>>,
    cancel: &CancellationToken,
) -> Result<(), NativeLoopError> {
    let futures = committed_calls.iter().map(|(block_id, call)| {
        let cancel_clone = cancel.clone();
        async move {
            let result = ctx
                .tool_executor
                .execute_tool(&ctx.tool_scope, call, cancel_clone)
                .await;
            (*block_id, call, result)
        }
    });
    let results: Vec<(BlockId, &NativeToolCall, NativeToolExecutionResult)> =
        join_all(futures).await;

    let mut new_blocks: Vec<NewBlock> = Vec::with_capacity(results.len());
    let mut media_slots: Vec<Vec<InlineMedia>> = Vec::with_capacity(results.len());
    for (call_block_id, call, outcome) in results {
        let payload = if outcome.is_error {
            BlockPayload::ToolError {
                call_id: call.call_id.clone(),
                source_block_id: BlockRef::Stored(call_block_id),
                message: outcome.content,
            }
        } else {
            BlockPayload::ToolResult {
                call_id: call.call_id.clone(),
                source_block_id: BlockRef::Stored(call_block_id),
                content: outcome.content,
                render_version: RenderVersion::new(1),
            }
        };
        new_blocks.push(NewBlock::visible(payload));
        media_slots.push(outcome.inline_media);
    }

    let conv_id = ctx.conversation_id;
    let appended_ids = run_store(&ctx.store, "append native tool results", move |s| {
        s.append_blocks(conv_id, &new_blocks)
    })
    .await?;

    for (block_id, media) in appended_ids.into_iter().zip(media_slots) {
        if !media.is_empty() && tool_media_by_block.insert(block_id, media).is_some() {
            debug!(
                block_id = block_id.as_i64(),
                "replaced tool media cache entry"
            );
        }
    }
    push_conversation_ledger(&ctx.store, &ctx.bus, conv_id).await;
    Ok(())
}

async fn prepare_round_request(
    ctx: &NativeTurnContext,
    current_origin: &ReasoningOrigin,
    state: &LoopState,
) -> Result<
    (
        NativeTurnRequest,
        ResolvedNativeModelInfo,
        MediaSelectionSummary,
        u64,
    ),
    NativeLoopError,
> {
    let blocks = load_blocks_with_clean_frontier(&ctx.store, &ctx.bus, ctx.conversation_id).await?;
    let model_info = resolve_native_model_info(
        &ctx.store,
        &ctx.provider_instance_id,
        &ctx.model_id,
        ctx.wire_format,
        Some(&state.learned_limits),
    )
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

    let media_summary = select_native_media(
        &mut folded.messages,
        &model_info.capabilities.capabilities,
        ctx.media_resolver.as_ref(),
        &ctx.media_cache,
    );
    let history_chars = history_character_count(&folded);
    let tools = if model_info.capabilities.capabilities.supports_tool_calls() {
        ctx.tool_executor.list_tools(&ctx.tool_scope)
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
        capabilities: model_info.capabilities.capabilities.clone(),
    };
    Ok((request, model_info, media_summary, history_chars))
}

async fn finish_round_stream(
    ctx: &NativeTurnContext,
    round: StreamRoundState,
    mut spend_guard: RequestSpendGuard,
    media_summary: &MediaSelectionSummary,
    max_images: Option<u32>,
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

    if round.cancelled || cancel.is_cancelled() {
        let unresolved: BTreeMap<BlockId, String> = round
            .committed_tool_calls
            .into_iter()
            .map(|(id, call)| (id, call.call_id))
            .collect();
        append_unresolved_tool_errors(
            &ctx.store,
            &ctx.bus,
            ctx.conversation_id,
            unresolved,
            CANCELLED_TOOL_ERROR,
        )
        .await?;
        if let Some(recorded) = spend_guard.finalize(true) {
            add_usage(&mut state.total_usage, &recorded.usage);
        }
        state.final_response_id = Some(round.response_id);
        return Ok(RoundControl::Finish(Box::new(NativeTurnOutcome {
            completed: false,
            cancelled: true,
            emitted_assistant_text: state.emitted_assistant_text,
            tool_rounds: state.tool_rounds,
            final_response_id: state.final_response_id.clone(),
            total_usage: state.total_usage.clone(),
            failure: None,
        })));
    }

    if let Some(err) = round.stream_error {
        let can_recover = !spend_guard.has_begun() && round.committed_tool_calls.is_empty();
        if can_recover
            && try_recover_error(
                ctx,
                &err,
                media_summary.selected_images,
                max_images,
                &mut state.refused_origins,
                &mut state.learned_limits,
            )
            .await?
        {
            drop(spend_guard.finalize(true));
            return Ok(RoundControl::Retry);
        }
        let unresolved: BTreeMap<BlockId, String> = round
            .committed_tool_calls
            .into_iter()
            .map(|(id, call)| (id, call.call_id))
            .collect();
        append_unresolved_tool_errors(
            &ctx.store,
            &ctx.bus,
            ctx.conversation_id,
            unresolved,
            INTERRUPTED_TOOL_ERROR,
        )
        .await?;
        if let Some(recorded) = spend_guard.finalize(true) {
            add_usage(&mut state.total_usage, &recorded.usage);
        }
        state.final_response_id = Some(round.response_id);
        return Ok(RoundControl::Finish(Box::new(NativeTurnOutcome {
            completed: false,
            cancelled: matches!(err, NativeTurnError::Cancelled),
            emitted_assistant_text: state.emitted_assistant_text,
            tool_rounds: state.tool_rounds,
            final_response_id: state.final_response_id.clone(),
            total_usage: state.total_usage.clone(),
            failure: Some(err),
        })));
    }

    state.final_response_id = Some(round.response_id);
    if let Some(recorded) = spend_guard.finalize(false) {
        add_usage(&mut state.total_usage, &recorded.usage);
    }
    if round.committed_tool_calls.is_empty() {
        return Ok(RoundControl::Finish(Box::new(NativeTurnOutcome {
            completed: true,
            cancelled: false,
            emitted_assistant_text: state.emitted_assistant_text,
            tool_rounds: state.tool_rounds,
            final_response_id: state.final_response_id.clone(),
            total_usage: state.total_usage.clone(),
            failure: None,
        })));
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
    let (request, model_info, media_summary, history_chars) =
        prepare_round_request(ctx, current_origin, state).await?;
    let max_images = model_info.capabilities.capabilities.max_images_per_request;
    let mut spend_guard = RequestSpendGuard::new(
        ctx.provider_instance_id.clone(),
        ctx.model_id.clone(),
        RequestKind::Chat,
        model_info.pricing,
        history_chars,
        Some(Arc::clone(&ctx.store)),
        ctx.providers.spend_sink(),
    );
    let stream_rx = match backend.stream_turn(request, cancel.clone()).await {
        Ok(rx) => rx,
        Err(err) => {
            let recovered = try_recover_error(
                ctx,
                &err,
                media_summary.selected_images,
                max_images,
                &mut state.refused_origins,
                &mut state.learned_limits,
            )
            .await?;
            drop(spend_guard.finalize(true));
            if recovered {
                return Ok(RoundControl::Retry);
            }
            clear_tails(ctx).await;
            let cancelled = matches!(err, NativeTurnError::Cancelled) || cancel.is_cancelled();
            return Ok(RoundControl::Finish(Box::new(NativeTurnOutcome {
                completed: false,
                cancelled,
                emitted_assistant_text: state.emitted_assistant_text,
                tool_rounds: state.tool_rounds,
                final_response_id: state.final_response_id.clone(),
                total_usage: state.total_usage.clone(),
                failure: (!cancelled).then_some(err),
            })));
        }
    };
    let round =
        consume_stream_round(ctx, current_origin, stream_rx, &mut spend_guard, cancel).await?;
    finish_round_stream(
        ctx,
        round,
        spend_guard,
        &media_summary,
        max_images,
        state,
        cancel,
    )
    .await
}

pub async fn run_native_turn(
    ctx: &NativeTurnContext,
    cancel: CancellationToken,
) -> Result<NativeTurnOutcome, NativeLoopError> {
    let backend = ctx
        .providers
        .resolve_backend(&ctx.store, &ctx.provider_instance_id)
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
        emitted_assistant_text: false,
        final_response_id: None,
    };

    loop {
        if cancel.is_cancelled() {
            clear_tails(ctx).await;
            return Ok(state.into_outcome(false, true, None));
        }
        match run_single_round(ctx, &backend, &current_origin, &mut state, &cancel).await? {
            RoundControl::Retry => {}
            RoundControl::Finish(outcome) => return Ok(*outcome),
            RoundControl::ExecuteTools(calls) => {
                state.tool_rounds = state.tool_rounds.saturating_add(1);
                execute_tool_round(ctx, &calls, &mut state.tool_media_by_block, &cancel).await?;
            }
        }
    }
}
