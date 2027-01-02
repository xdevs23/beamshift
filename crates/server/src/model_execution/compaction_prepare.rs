// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::Arc;

use beamshift_contracts::HarnessId;
use beamshift_contracts::llm::{
    COMPACTION_SUMMARY_JSON_SCHEMA, COMPACTION_SUMMARY_SCHEMA_NAME, ProviderInstanceId,
    ReasoningOrigin, WireFormat,
};
use beamshift_core::ledger::{Block, BlockId, LedgerStore, RequestUsageStore};
use beamshift_core::manager_catalog::CatalogModelMetadataStore;
use beamshift_ledger::compaction::{
    CharactersPerToken, CompactionTrigger, HEADROOM_TOKENS, compaction_summary_instructions,
    compaction_threshold, estimate_characters_per_token,
};
use beamshift_ledger::projection::InlineMedia;
use tokio::task;
use tracing::debug;

use super::accounting::load_conversational_usages_from_blocks;
use super::compaction_stream::CompactionTargetSpec;
use super::frontier::history_character_count;
use super::native_loop::{NativeLoopError, NativeTurnContext};
use super::native_recovery::load_blocks_with_clean_frontier;
use super::native_stream::run_store;
use super::projection::fold_native_history;
use super::registry::{BlockTurnMetadata, NativeProviderBackend};
use super::target::{
    ResolvedNativeModelInfo, latest_learned_limits_from_blocks, resolve_native_model_info,
};
use super::types::{NativeStructuredOutput, NativeToolSpec};

pub(super) struct PreparedCompaction {
    pub(super) blocks: Vec<Block>,
    pub(super) backend: Arc<dyn NativeProviderBackend>,
    pub(super) summarizer_info: ResolvedNativeModelInfo,
    pub(super) summarizer_origin: ReasoningOrigin,
    pub(super) metadata: HashMap<BlockId, BlockTurnMetadata>,
    pub(super) current_history_chars: u64,
    pub(super) covered_limit: Option<u64>,
    pub(super) remaining_limit: Option<u64>,
    pub(super) session_tools: Vec<NativeToolSpec>,
    pub(super) instructions_text: String,
    pub(super) structured_output: Option<NativeStructuredOutput>,
}

fn compaction_structured_output() -> Option<NativeStructuredOutput> {
    let schema = serde_json::from_str(COMPACTION_SUMMARY_JSON_SCHEMA).ok()?;
    Some(NativeStructuredOutput {
        name: COMPACTION_SUMMARY_SCHEMA_NAME.to_owned(),
        schema,
        strict: true,
    })
}

async fn resolve_compaction_backend_and_info(
    ctx: &NativeTurnContext,
    blocks: &[Block],
    spec: &CompactionTargetSpec,
) -> Result<(Arc<dyn NativeProviderBackend>, ResolvedNativeModelInfo), NativeLoopError> {
    let providers = Arc::clone(&ctx.providers);
    let store = Arc::clone(&ctx.store);
    let provider_id = spec.provider_instance_id.clone();
    let model_id = spec.model_id.clone();
    let wire_format = spec.wire_format;
    let learned = latest_learned_limits_from_blocks(blocks, &provider_id, &model_id);
    task::spawn_blocking(move || {
        let backend = providers
            .resolve_backend(&store, &provider_id)
            .map_err(NativeLoopError::ProviderBuild)?
            .ok_or_else(|| NativeLoopError::MissingProviderBackend {
                provider_instance_id: provider_id.clone(),
            })?;
        let info = resolve_native_model_info(
            &store,
            &provider_id,
            Some(backend.provider_kind()),
            &model_id,
            wire_format,
            Some(&learned),
        )
        .map_err(NativeLoopError::Target)?;
        Ok::<_, NativeLoopError>((backend, info))
    })
    .await
    .map_err(|source| NativeLoopError::BlockingTask {
        operation: "resolve compaction summarizer backend",
        source,
    })?
}

async fn resolve_target_window_and_boundary(
    ctx: &NativeTurnContext,
    blocks: &[Block],
    provider_id: &ProviderInstanceId,
    model_id: &str,
    wire_format: WireFormat,
) -> (Option<u64>, Option<u64>) {
    let store = Arc::clone(&ctx.store);
    let pid = provider_id.clone();
    let mid = model_id.to_owned();
    let learned = latest_learned_limits_from_blocks(blocks, &pid, &mid);
    let result = task::spawn_blocking(move || {
        if let Ok(info) =
            resolve_native_model_info(&store, &pid, None, &mid, wire_format, Some(&learned))
        {
            let window = info.capabilities.capabilities.context_window;
            let boundary = info
                .pricing
                .and_then(|pricing| pricing.long_context.map(|lc| lc.boundary_tokens));
            (window, boundary)
        } else {
            let Ok(harness) = HarnessId::parse(pid.as_str()) else {
                return (None, None);
            };
            match store.get_catalog_model_metadata(&harness, &mid) {
                Ok(Some(meta)) => (
                    meta.capabilities.context_window,
                    meta.pricing
                        .and_then(|pricing| pricing.long_context.map(|lc| lc.boundary_tokens)),
                ),
                Ok(None) | Err(_) => (None, None),
            }
        }
    })
    .await;
    result.unwrap_or((None, None))
}

fn window_char_limit(
    window: Option<u64>,
    long_context_boundary: Option<u64>,
    cpt: Option<CharactersPerToken>,
) -> Option<u64> {
    let rate = cpt?;
    let window = window?;
    let token_budget = compaction_threshold(Some(window), long_context_boundary)
        .or_else(|| (window > 1).then_some(window / 2))?;
    let chars = rate.chars_for_tokens_floor(token_budget);
    (chars > 0).then_some(chars)
}

pub(super) async fn prepare_compaction(
    ctx: &NativeTurnContext,
    summarizer: &CompactionTargetSpec,
    target_provider: &ProviderInstanceId,
    target_model: &str,
    target_wire_format: WireFormat,
    trigger: &CompactionTrigger,
    tool_media_by_block: &HashMap<BlockId, Vec<InlineMedia>>,
) -> Result<PreparedCompaction, NativeLoopError> {
    let blocks = load_blocks_with_clean_frontier(&ctx.store, &ctx.bus, ctx.conversation_id).await?;
    let (backend, summarizer_info) =
        resolve_compaction_backend_and_info(ctx, &blocks, summarizer).await?;
    let summarizer_origin = ReasoningOrigin::try_new(
        summarizer.provider_instance_id.as_str(),
        &summarizer.model_id,
    )
    .map_err(|_| NativeLoopError::InvalidOrigin {
        provider_instance_id: summarizer.provider_instance_id.clone(),
        model_id: summarizer.model_id.clone(),
    })?;

    let conv_id = ctx.conversation_id;
    let usage_rows = run_store(&ctx.store, "list usages for compaction", move |s| {
        s.list_conversation_request_usage(conv_id)
    })
    .await?;
    let conv_usages = load_conversational_usages_from_blocks(&blocks, &usage_rows);
    let cpt = estimate_characters_per_token(conv_usages.iter().map(|entry| &entry.usage));

    let block_ids: Vec<BlockId> = blocks.iter().map(|block| block.id).collect();
    let metadata = ctx.turn_metadata.snapshot(&block_ids);
    let full_folded =
        fold_native_history(&blocks, &metadata, tool_media_by_block, &summarizer_origin);
    let current_history_chars = history_character_count(&full_folded);

    let sum_window = summarizer_info.capabilities.capabilities.context_window;
    let sum_boundary = summarizer_info
        .pricing
        .as_ref()
        .and_then(|p| p.long_context.map(|lc| lc.boundary_tokens));
    let covered_limit = window_char_limit(sum_window, sum_boundary, cpt);

    let remaining_limit = if matches!(trigger, CompactionTrigger::ModelSwitch { .. }) {
        let (target_window, target_boundary) = if target_provider
            == &summarizer.provider_instance_id
            && target_model == summarizer.model_id
        {
            (sum_window, sum_boundary)
        } else {
            resolve_target_window_and_boundary(
                ctx,
                &blocks,
                target_provider,
                target_model,
                target_wire_format,
            )
            .await
        };
        window_char_limit(target_window, target_boundary, cpt)
    } else {
        None
    };
    let session_tools = if summarizer_info
        .capabilities
        .capabilities
        .supports_tool_calls()
    {
        ctx.tool_executor.list_tools(&ctx.tool_scope).await
    } else {
        Vec::new()
    };

    Ok(PreparedCompaction {
        blocks,
        backend,
        summarizer_info,
        summarizer_origin,
        metadata,
        current_history_chars,
        covered_limit,
        remaining_limit,
        session_tools,
        instructions_text: compaction_summary_instructions(trigger.custom_instructions()),
        structured_output: compaction_structured_output(),
    })
}

pub async fn history_exceeds_model_switch_threshold(
    ctx: &NativeTurnContext,
    next_harness: &HarnessId,
    next_model: &str,
    next_wire_format: Option<WireFormat>,
) -> Result<bool, NativeLoopError> {
    let conv_id = ctx.conversation_id;
    let (blocks, usage_rows) =
        run_store(&ctx.store, "load history for switch threshold", move |s| {
            let blocks = s.list_blocks(conv_id)?;
            let usages = s.list_conversation_request_usage(conv_id)?;
            Ok((blocks, usages))
        })
        .await?;
    let conv_usages = load_conversational_usages_from_blocks(&blocks, &usage_rows);
    let Some(cpt) = estimate_characters_per_token(conv_usages.iter().map(|entry| &entry.usage))
    else {
        return Ok(false);
    };

    let (target_window, target_boundary) = if let (Some(wire_format), Ok(provider_id)) = (
        next_wire_format,
        ProviderInstanceId::parse(next_harness.as_str()),
    ) {
        resolve_target_window_and_boundary(ctx, &blocks, &provider_id, next_model, wire_format)
            .await
    } else {
        let store = Arc::clone(&ctx.store);
        let harness_owned = next_harness.clone();
        let model_owned = next_model.to_owned();
        let meta = task::spawn_blocking(move || {
            store.get_catalog_model_metadata(&harness_owned, &model_owned)
        })
        .await
        .map_err(|source| NativeLoopError::BlockingTask {
            operation: "lookup target model metadata for switch",
            source,
        })?
        .map_err(NativeLoopError::Store)?;
        match meta {
            Some(record) => (
                record.capabilities.context_window,
                record
                    .pricing
                    .and_then(|pricing| pricing.long_context.map(|lc| lc.boundary_tokens)),
            ),
            None => (None, None),
        }
    };

    let Some(target_limit) = window_char_limit(target_window, target_boundary, Some(cpt)) else {
        return Ok(false);
    };
    let origin = ReasoningOrigin::try_new(ctx.provider_instance_id.as_str(), &ctx.model_id)
        .map_err(|_| NativeLoopError::InvalidOrigin {
            provider_instance_id: ctx.provider_instance_id.clone(),
            model_id: ctx.model_id.clone(),
        })?;
    let block_ids: Vec<BlockId> = blocks.iter().map(|block| block.id).collect();
    let metadata = ctx.turn_metadata.snapshot(&block_ids);
    let empty_media = HashMap::new();
    let folded = fold_native_history(&blocks, &metadata, &empty_media, &origin);
    Ok(history_character_count(&folded) > target_limit)
}

pub(super) async fn should_run_threshold_compaction(
    ctx: &NativeTurnContext,
    model_info: &ResolvedNativeModelInfo,
    history_chars: u64,
) -> Result<bool, NativeLoopError> {
    let window = model_info.capabilities.capabilities.context_window;
    let boundary = model_info
        .pricing
        .as_ref()
        .and_then(|pricing| pricing.long_context.map(|lc| lc.boundary_tokens));
    let Some(threshold) = compaction_threshold(window, boundary) else {
        return Ok(false);
    };
    let conv_id = ctx.conversation_id;
    let (blocks, usage_rows) = run_store(&ctx.store, "load usages for threshold check", move |s| {
        let blocks = s.list_blocks(conv_id)?;
        let usages = s.list_conversation_request_usage(conv_id)?;
        Ok((blocks, usages))
    })
    .await?;
    let conv_usages = load_conversational_usages_from_blocks(&blocks, &usage_rows);
    let Some(cpt) = estimate_characters_per_token(conv_usages.iter().map(|entry| &entry.usage))
    else {
        return Ok(false);
    };
    if let Some(backoff) = ctx.providers.compaction_failure_backoff(conv_id)
        && backoff.suppresses_threshold(history_chars, cpt)
    {
        debug!(
            conversation_id = conv_id.as_i64(),
            history_chars,
            failed_at = backoff.failed_at_history_chars,
            headroom = HEADROOM_TOKENS,
            "suppressing automatic threshold compaction during failure backoff"
        );
        return Ok(false);
    }
    Ok(cpt.estimate_tokens_for_chars(history_chars) >= threshold)
}
