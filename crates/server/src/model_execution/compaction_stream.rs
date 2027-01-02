// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_contracts::llm::{
    CompactionSummary, ModelPricing, ProviderInstanceId, RequestKind, RequestUsage, WireFormat,
};
use beamshift_core::ledger::{
    BlockId, BlockPayload, BlockRef, BlockRequestUsageRecord, CompactionOutcome,
    ContextCompactionBlock, LedgerStore, NewBlock, ReasoningEffort, RequestUsageStore, Role,
    StatusKind,
};
use beamshift_ledger::accounting::SideRequestKind;
use beamshift_ledger::compaction::{
    CompactionEnd, CompactionTrigger, compaction_summary_to_structured_state,
};
use beamshift_ledger::projection::{ContentPart, FoldedHistory, NeutralMessage};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::bus::push_conversation_ledger;

use super::frontier::history_character_count;
use super::media_select::select_native_media;
use super::native_loop::{NativeLoopError, NativeTurnContext};
use super::native_stream::run_store;
use super::registry::{NativeProviderBackend, NativeStreamReceiver};
use super::spend::{ConversationSideRequestRecord, RequestSpendGuard};
use super::target::{ResolvedNativeModelInfo, TargetResolutionError};
use super::types::{
    NativeFinishReason, NativeStreamEvent, NativeStructuredOutput, NativeToolChoice,
    NativeToolSpec, NativeTurnError, NativeTurnRequest,
};

pub const MAX_COMPACTION_STREAM_BYTES: usize = 128 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionTargetSpec {
    pub provider_instance_id: ProviderInstanceId,
    pub model_id: String,
    pub wire_format: WireFormat,
    pub effort: ReasoningEffortLevel,
}

pub fn try_wire_effort_to_core(
    effort: ReasoningEffortLevel,
) -> Result<ReasoningEffort, TargetResolutionError> {
    match effort {
        ReasoningEffortLevel::None => Ok(ReasoningEffort::None),
        ReasoningEffortLevel::Minimal => Ok(ReasoningEffort::Minimal),
        ReasoningEffortLevel::Low => Ok(ReasoningEffort::Low),
        ReasoningEffortLevel::Medium => Ok(ReasoningEffort::Medium),
        ReasoningEffortLevel::High => Ok(ReasoningEffort::High),
        ReasoningEffortLevel::XHigh => Ok(ReasoningEffort::XHigh),
        ReasoningEffortLevel::Maximum => Ok(ReasoningEffort::Maximum),
        ReasoningEffortLevel::Unknown => Err(TargetResolutionError::InvalidEffort { effort }),
    }
}

pub(super) fn parse_compaction_summary(raw: &str) -> Result<CompactionSummary, String> {
    let trimmed = raw.trim();
    let candidate = if trimmed.starts_with('{') {
        trimmed
    } else if let Some(stripped) = trimmed
        .strip_prefix("```json")
        .or_else(|| trimmed.strip_prefix("```"))
        .and_then(|rest| rest.trim().strip_suffix("```"))
    {
        stripped.trim()
    } else {
        trimmed
    };
    serde_json::from_str::<CompactionSummary>(candidate)
        .map_err(|err| format!("compaction summarizer returned invalid JSON summary: {err}"))
}

pub(super) enum SummarizerAttempt {
    Summary {
        text: String,
        response_id: Option<String>,
        usage: Option<RequestUsage>,
    },
    Overflow {
        usage: Option<RequestUsage>,
        message: String,
    },
    Cancelled {
        usage: Option<RequestUsage>,
    },
    Failed {
        usage: Option<RequestUsage>,
        message: String,
    },
}

pub(super) fn record_unpersisted_compaction_spend(
    ctx: &NativeTurnContext,
    summarizer: &CompactionTargetSpec,
    pricing: Option<ModelPricing>,
    usage: &RequestUsage,
) {
    ctx.providers
        .record_side_request(ConversationSideRequestRecord {
            conversation_id: ctx.conversation_id,
            kind: SideRequestKind::CompactionSummary,
            provider_instance_id: summarizer.provider_instance_id.clone(),
            model_id: summarizer.model_id.clone(),
            block_id: None,
            pricing_snapshot: pricing,
            usage: usage.clone(),
        });
}

pub(super) fn record_failed_compaction_attempt(
    ctx: &NativeTurnContext,
    summarizer: &CompactionTargetSpec,
    pricing: Option<ModelPricing>,
    at_history_chars: u64,
    usage: Option<RequestUsage>,
    message: String,
) -> CompactionEnd {
    if let Some(u) = usage.as_ref() {
        record_unpersisted_compaction_spend(ctx, summarizer, pricing, u);
    }
    ctx.providers
        .record_compaction_failure(ctx.conversation_id, at_history_chars);
    CompactionEnd::Failed {
        at_history_chars,
        summary_usage: usage,
        message,
    }
}

pub(super) struct CompactionDispatchInput<'a> {
    pub(super) summarizer: &'a CompactionTargetSpec,
    pub(super) prefix: FoldedHistory,
    pub(super) instructions_text: &'a str,
    pub(super) session_tools: &'a [NativeToolSpec],
    pub(super) structured_output: &'a Option<NativeStructuredOutput>,
}

pub(super) async fn dispatch_compaction_attempt(
    ctx: &NativeTurnContext,
    backend: &Arc<dyn NativeProviderBackend>,
    summarizer_info: &ResolvedNativeModelInfo,
    input: CompactionDispatchInput<'_>,
    cancel: &CancellationToken,
) -> Result<SummarizerAttempt, NativeLoopError> {
    let conv_id = ctx.conversation_id;
    let caps = summarizer_info.capabilities.capabilities.clone();
    let resolver = Arc::clone(&ctx.media_resolver);
    let media_cache = Arc::clone(&ctx.media_cache);
    let mut prefix = input.prefix;
    let mut messages = prefix.messages;
    messages = task::spawn_blocking(move || {
        let summary = select_native_media(
            conv_id,
            &mut messages,
            &caps,
            resolver.as_ref(),
            &media_cache,
        );
        debug!(
            conversation_id = conv_id.as_i64(),
            selected_images = summary.selected_images,
            "selected native media for compaction request"
        );
        messages
    })
    .await
    .map_err(|source| NativeLoopError::BlockingTask {
        operation: "select native media for compaction",
        source,
    })?;
    messages.push(NeutralMessage {
        role: Role::User,
        parts: vec![ContentPart::Text(input.instructions_text.to_owned())],
    });
    prefix.messages = messages;

    let request_chars = history_character_count(&prefix);
    let mut spend_guard = RequestSpendGuard::new(
        input.summarizer.provider_instance_id.clone(),
        input.summarizer.model_id.clone(),
        RequestKind::Chat,
        summarizer_info.pricing.clone(),
        request_chars,
        ctx.providers.spend_sink(),
    );
    spend_guard.set_conversation_id(conv_id);

    let request = NativeTurnRequest {
        provider_instance_id: input.summarizer.provider_instance_id.clone(),
        model_id: input.summarizer.model_id.clone(),
        wire_format: input.summarizer.wire_format,
        request_kind: RequestKind::Chat,
        effort: input.summarizer.effort,
        system_prefix: prefix.system_prefix,
        messages: prefix.messages,
        tools: input.session_tools.to_vec(),
        tool_choice: Some(NativeToolChoice::None),
        structured_output: input.structured_output.clone(),
        capabilities: summarizer_info.capabilities.capabilities.clone(),
    };

    Ok(match backend.stream_turn(request, cancel.clone()).await {
        Ok(rx) => collect_compaction_stream(rx, spend_guard, cancel).await,
        Err(NativeTurnError::ContextOverflow { message }) => {
            let usage = spend_guard.finalize(true).map(|rec| rec.usage);
            SummarizerAttempt::Overflow { usage, message }
        }
        Err(NativeTurnError::Cancelled) => {
            let usage = spend_guard.finalize(true).map(|rec| rec.usage);
            SummarizerAttempt::Cancelled { usage }
        }
        Err(err) => {
            let usage = spend_guard.finalize(true).map(|rec| rec.usage);
            SummarizerAttempt::Failed {
                usage,
                message: err.to_string(),
            }
        }
    })
}

#[derive(Default)]
struct CompactionStreamAcc {
    finalized_text: String,
    pending_deltas: String,
    response_id: Option<String>,
    finish_reason: Option<NativeFinishReason>,
    received_finish: bool,
}

fn apply_compaction_event(
    acc: &mut CompactionStreamAcc,
    spend_guard: &mut RequestSpendGuard,
    event: NativeStreamEvent,
) -> Result<bool, String> {
    spend_guard.mark_begun();
    match event {
        NativeStreamEvent::ResponseStarted { response_id: id } => {
            if let Some(clean) = id.filter(|s| !s.trim().is_empty()) {
                spend_guard.set_response_id(clean.clone());
                acc.response_id = Some(clean);
            }
        }
        NativeStreamEvent::TextDelta { delta, .. } => {
            let next_len = acc
                .finalized_text
                .len()
                .saturating_add(acc.pending_deltas.len())
                .saturating_add(delta.len());
            if next_len > MAX_COMPACTION_STREAM_BYTES {
                return Err(format!(
                    "compaction summarizer output exceeded {MAX_COMPACTION_STREAM_BYTES} bytes"
                ));
            }
            acc.pending_deltas.push_str(&delta);
        }
        NativeStreamEvent::TextEnd { content, .. } => {
            if content.is_empty() {
                acc.finalized_text.push_str(&acc.pending_deltas);
                acc.pending_deltas.clear();
            } else {
                acc.pending_deltas.clear();
                let next_len = acc.finalized_text.len().saturating_add(content.len());
                if next_len > MAX_COMPACTION_STREAM_BYTES {
                    return Err(format!(
                        "compaction summarizer output exceeded {MAX_COMPACTION_STREAM_BYTES} bytes"
                    ));
                }
                acc.finalized_text.push_str(&content);
            }
        }
        NativeStreamEvent::ToolCallStart { name, .. } => {
            return Err(format!(
                "compaction summarizer attempted tool call '{name}'"
            ));
        }
        NativeStreamEvent::ToolCallDelta { .. } | NativeStreamEvent::ToolCallEnd { .. } => {
            return Err(String::from("compaction summarizer attempted tool use"));
        }
        NativeStreamEvent::Usage(usage) => spend_guard.record_usage(usage),
        NativeStreamEvent::Finish {
            response_id: id,
            finish_reason: reason,
        } => {
            if let Some(clean) = id.filter(|s| !s.trim().is_empty()) {
                spend_guard.set_response_id(clean.clone());
                acc.response_id = Some(clean);
            }
            acc.finish_reason = Some(reason);
            acc.received_finish = true;
            return Ok(true);
        }
        NativeStreamEvent::ThinkingStart { .. }
        | NativeStreamEvent::ThinkingDelta { .. }
        | NativeStreamEvent::ThinkingEnd { .. }
        | NativeStreamEvent::TextStart { .. } => {}
    }
    Ok(false)
}

pub(super) async fn collect_compaction_stream(
    mut rx: NativeStreamReceiver,
    mut spend_guard: RequestSpendGuard,
    cancel: &CancellationToken,
) -> SummarizerAttempt {
    let mut acc = CompactionStreamAcc::default();

    loop {
        let next = tokio::select! {
            biased;
            () = cancel.cancelled() => {
                let usage = spend_guard.finalize(true).map(|rec| rec.usage);
                return SummarizerAttempt::Cancelled { usage };
            }
            item = rx.recv() => item,
        };
        let Some(item) = next else {
            break;
        };
        match item {
            Ok(event) => match apply_compaction_event(&mut acc, &mut spend_guard, event) {
                Ok(true) => break,
                Ok(false) => {}
                Err(message) => {
                    let usage = spend_guard.finalize(true).map(|rec| rec.usage);
                    return SummarizerAttempt::Failed { usage, message };
                }
            },
            Err(NativeTurnError::ContextOverflow { message }) => {
                let usage = spend_guard.finalize(true).map(|rec| rec.usage);
                return SummarizerAttempt::Overflow { usage, message };
            }
            Err(NativeTurnError::Cancelled) => {
                let usage = spend_guard.finalize(true).map(|rec| rec.usage);
                return SummarizerAttempt::Cancelled { usage };
            }
            Err(err) => {
                let usage = spend_guard.finalize(true).map(|rec| rec.usage);
                return SummarizerAttempt::Failed {
                    usage,
                    message: err.to_string(),
                };
            }
        }
    }

    if !acc.received_finish {
        let usage = spend_guard.finalize(true).map(|rec| rec.usage);
        return SummarizerAttempt::Failed {
            usage,
            message: String::from("compaction stream closed without finish"),
        };
    }
    if matches!(acc.finish_reason, Some(NativeFinishReason::Cancelled)) {
        let usage = spend_guard.finalize(true).map(|rec| rec.usage);
        return SummarizerAttempt::Cancelled { usage };
    }
    let usage = spend_guard.finalize(false).map(|rec| rec.usage);
    if !acc.pending_deltas.is_empty() {
        acc.finalized_text.push_str(&acc.pending_deltas);
        acc.pending_deltas.clear();
    }
    let text = acc.finalized_text;
    if text.trim().is_empty() {
        return SummarizerAttempt::Failed {
            usage,
            message: String::from("compaction summarizer returned empty output"),
        };
    }
    SummarizerAttempt::Summary {
        text,
        response_id: acc.response_id,
        usage,
    }
}

pub(super) struct PersistCompactionInput<'a> {
    pub(super) summarizer: &'a CompactionTargetSpec,
    pub(super) pricing: Option<ModelPricing>,
    pub(super) cut_block_id: BlockId,
    pub(super) rendered_summary: String,
    pub(super) parsed: &'a CompactionSummary,
    pub(super) trigger: &'a CompactionTrigger,
    pub(super) response_id: Option<String>,
    pub(super) summary_usage: Option<&'a RequestUsage>,
}

pub(super) async fn persist_compaction_blocks(
    ctx: &NativeTurnContext,
    input: PersistCompactionInput<'_>,
) -> Result<BlockId, NativeLoopError> {
    let cause = input.trigger.to_compaction_cause();
    let structured = compaction_summary_to_structured_state(input.parsed);
    let compaction_block = ContextCompactionBlock {
        cut_block_id: BlockRef::Stored(input.cut_block_id),
        summary: input.rendered_summary,
        trigger: cause.clone(),
        outcome: CompactionOutcome::Succeeded,
        structured_state: (!structured.is_empty()).then_some(structured),
    };
    let blocks = vec![
        NewBlock::hidden(BlockPayload::ContextCompaction(compaction_block)),
        NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Compacted { cause },
        }),
    ];
    let conv_id = ctx.conversation_id;
    let ids = run_store(&ctx.store, "append context compaction blocks", move |s| {
        s.append_blocks(conv_id, &blocks)
    })
    .await?;
    let compaction_block_id = ids[0];
    if let Some(pricing) = input.pricing {
        ctx.providers.cache_pricing_snapshot(
            input.summarizer.provider_instance_id.clone(),
            input.summarizer.model_id.clone(),
            pricing,
        );
    }
    ctx.providers.record_block_attribution(
        conv_id,
        compaction_block_id,
        input.summarizer.provider_instance_id.clone(),
        input.summarizer.model_id.clone(),
    );
    if let Some(usage) = input.summary_usage.cloned() {
        let record = BlockRequestUsageRecord {
            block_id: compaction_block_id,
            response_id: input.response_id,
            usage,
        };
        if let Err(err) = run_store(&ctx.store, "attach compaction summary usage", move |s| {
            s.attach_block_request_usage(conv_id, &record)
        })
        .await
        {
            warn!(
                conversation_id = conv_id.as_i64(),
                block_id = compaction_block_id.as_i64(),
                %err,
                "failed to persist compaction block request usage"
            );
        }
    }
    ctx.providers.clear_compaction_failure(conv_id);
    push_conversation_ledger(&ctx.store, &ctx.bus, conv_id).await;
    Ok(compaction_block_id)
}

pub(super) async fn commit_model_switch_config(
    ctx: &NativeTurnContext,
    next: &CompactionTargetSpec,
    core_effort: ReasoningEffort,
) -> Result<(), NativeLoopError> {
    let conv_id = ctx.conversation_id;
    let switch_block = NewBlock::hidden(BlockPayload::ConversationConfig {
        harness: next.provider_instance_id.as_str().to_owned(),
        model: next.model_id.clone(),
        reasoning_effort: core_effort,
    });
    let ids = run_store(&ctx.store, "commit model switch config", move |s| {
        s.append_blocks(conv_id, &[switch_block])
    })
    .await?;
    debug!(
        conversation_id = conv_id.as_i64(),
        count = ids.len(),
        "committed native model switch configuration after compaction"
    );
    push_conversation_ledger(&ctx.store, &ctx.bus, conv_id).await;
    Ok(())
}
