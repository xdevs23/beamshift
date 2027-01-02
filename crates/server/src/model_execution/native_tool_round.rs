// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use beamshift_contracts::llm::RequestUsage;
use beamshift_core::ledger::{
    BlockId, BlockPayload, BlockRef, LedgerStore, NewBlock, RenderVersion,
};
use beamshift_ledger::accounting::SideRequestKind;
use beamshift_ledger::projection::InlineMedia;
use futures_util::future::join_all;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::bus::push_conversation_ledger;

use super::native_loop::NativeTurnContext;
use super::native_recovery::{
    NativeLoopError, append_unresolved_tool_errors, persist_recorded_spend_async,
};
use super::native_stream::run_store;
use super::spend::{ConversationSideRequestRecord, RequestSpendGuard};
use super::tools::NativeToolExecutionResult;
use super::types::NativeToolCall;

pub(super) const INTERRUPTED_TOOL_ERROR: &str = "Interrupted before tool execution completed.";
pub(super) const CANCELLED_TOOL_ERROR: &str = "Cancelled.";
const MAX_CONCURRENT_TOOL_CALLS: usize = 8;

pub(super) fn add_usage(total: &mut RequestUsage, delta: &RequestUsage) {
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

pub(super) async fn finalize_and_persist_spend(
    ctx: &NativeTurnContext,
    spend_guard: RequestSpendGuard,
    interrupted: bool,
    total_usage: &mut RequestUsage,
) {
    let pricing_snapshot = spend_guard.pricing_snapshot().cloned();
    if let Some(recorded) = spend_guard.finalize(interrupted) {
        if let Some(pricing) = pricing_snapshot.clone() {
            ctx.providers.cache_pricing_snapshot(
                recorded.provider_instance_id.clone(),
                recorded.model_id.clone(),
                pricing,
            );
        }
        if let Some(block_id) = recorded.block_id {
            ctx.providers.record_block_attribution(
                ctx.conversation_id,
                block_id,
                recorded.provider_instance_id.clone(),
                recorded.model_id.clone(),
            );
            persist_recorded_spend_async(&ctx.store, &recorded).await;
        } else {
            ctx.providers
                .record_side_request(ConversationSideRequestRecord {
                    conversation_id: ctx.conversation_id,
                    kind: SideRequestKind::UnattachedTurn,
                    provider_instance_id: recorded.provider_instance_id.clone(),
                    model_id: recorded.model_id.clone(),
                    block_id: None,
                    pricing_snapshot,
                    usage: recorded.usage.clone(),
                });
        }
        add_usage(total_usage, &recorded.usage);
    }
}

pub(super) async fn close_committed_calls(
    ctx: &NativeTurnContext,
    calls: Vec<(BlockId, NativeToolCall)>,
    message: &str,
) -> Result<(), NativeLoopError> {
    let unresolved: BTreeMap<BlockId, String> = calls
        .into_iter()
        .map(|(id, call)| (id, call.call_id))
        .collect();
    append_unresolved_tool_errors(
        &ctx.store,
        &ctx.bus,
        ctx.conversation_id,
        unresolved,
        message,
    )
    .await
}

pub(super) async fn execute_tool_round(
    ctx: &NativeTurnContext,
    committed_calls: &[(BlockId, NativeToolCall)],
    tool_media_by_block: &mut HashMap<BlockId, Vec<InlineMedia>>,
    cancel: &CancellationToken,
) -> Result<(), NativeLoopError> {
    let semaphore = Arc::new(Semaphore::new(MAX_CONCURRENT_TOOL_CALLS));
    let futures = committed_calls.iter().map(|(block_id, call)| {
        let cancel_clone = cancel.clone();
        let sem = Arc::clone(&semaphore);
        async move {
            let permit = tokio::select! {
                biased;
                () = cancel_clone.cancelled() => {
                    return (*block_id, call, NativeToolExecutionResult {
                        content: String::from(CANCELLED_TOOL_ERROR),
                        inline_media: Vec::new(),
                        is_error: true,
                    });
                }
                acquired = sem.acquire_owned() => match acquired {
                    Ok(permit) => permit,
                    Err(_) => {
                        return (*block_id, call, NativeToolExecutionResult {
                            content: String::from(INTERRUPTED_TOOL_ERROR),
                            inline_media: Vec::new(),
                            is_error: true,
                        });
                    }
                }
            };
            let result = ctx
                .tool_executor
                .execute_tool(&ctx.tool_scope, call, cancel_clone)
                .await;
            drop(permit);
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
