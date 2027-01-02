// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::Arc;

use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin, WireFormat};
use beamshift_core::ledger::{Block, BlockId, RequestUsageStore};
use beamshift_ledger::compaction::{
    CharactersPerToken, CompactionTrigger, compaction_summary_instructions, compaction_threshold,
    estimate_characters_per_token,
};

use super::accounting::load_conversational_usages_from_blocks;
use super::compaction_stream::{
    CompactionTargetSpec, compaction_structured_output, resolve_compaction_backend_and_info,
    resolve_target_window_and_boundary,
};
use super::frontier::history_character_count;
use super::native_loop::{NativeLoopError, NativeTurnContext};
use super::native_recovery::load_blocks_with_clean_frontier;
use super::native_stream::run_store;
use super::projection::fold_native_history;
use super::registry::{BlockTurnMetadata, NativeProviderBackend};
use super::target::ResolvedNativeModelInfo;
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
    let empty_media = HashMap::new();
    let full_folded = fold_native_history(&blocks, &metadata, &empty_media, &summarizer_origin);
    let current_history_chars = history_character_count(&full_folded);

    let sum_window = summarizer_info.capabilities.capabilities.context_window;
    let sum_boundary = summarizer_info
        .pricing
        .as_ref()
        .and_then(|p| p.long_context.map(|lc| lc.boundary_tokens));
    let covered_limit = window_char_limit(sum_window, sum_boundary, cpt);

    let (target_window, target_boundary) = if target_provider == &summarizer.provider_instance_id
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
    let remaining_limit = window_char_limit(target_window, target_boundary, cpt);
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
