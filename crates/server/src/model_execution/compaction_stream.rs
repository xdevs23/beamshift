// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_contracts::llm::{
    COMPACTION_SUMMARY_JSON_SCHEMA, COMPACTION_SUMMARY_SCHEMA_NAME, CompactionSummary,
    ModelPricing, ProviderInstanceId, RequestKind, RequestUsage, WireFormat,
};
use beamshift_core::ledger::{
    Block, BlockId, BlockPayload, BlockRef, BlockRequestUsageRecord, CompactionOutcome,
    ContextCompactionBlock, LedgerStore, NewBlock, ReasoningEffort, RequestUsageStore, Role,
    StatusKind,
};
use beamshift_ledger::accounting::SideRequestKind;
use beamshift_ledger::compaction::{CompactionTrigger, compaction_summary_to_structured_state};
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
use super::target::{
    ResolvedNativeModelInfo, latest_learned_limits_from_blocks, resolve_native_model_info,
};
use super::types::{
    NativeFinishReason, NativeStreamEvent, NativeStructuredOutput, NativeToolChoice,
    NativeToolSpec, NativeTurnError, NativeTurnRequest,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactionTargetSpec {
    pub provider_instance_id: ProviderInstanceId,
    pub model_id: String,
    pub wire_format: WireFormat,
    pub effort: ReasoningEffortLevel,
}

pub(super) const fn wire_effort_to_core(effort: ReasoningEffortLevel) -> ReasoningEffort {
    match effort {
        ReasoningEffortLevel::None => ReasoningEffort::None,
        ReasoningEffortLevel::Minimal => ReasoningEffort::Minimal,
        ReasoningEffortLevel::Low => ReasoningEffort::Low,
        ReasoningEffortLevel::Medium | ReasoningEffortLevel::Unknown => ReasoningEffort::Medium,
        ReasoningEffortLevel::High => ReasoningEffort::High,
        ReasoningEffortLevel::XHigh => ReasoningEffort::XHigh,
        ReasoningEffortLevel::Maximum => ReasoningEffort::Maximum,
    }
}

pub(super) fn compaction_structured_output() -> Option<NativeStructuredOutput> {
    let schema = serde_json::from_str(COMPACTION_SUMMARY_JSON_SCHEMA).ok()?;
    Some(NativeStructuredOutput {
        name: COMPACTION_SUMMARY_SCHEMA_NAME.to_owned(),
        schema,
        strict: true,
    })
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

pub(super) async fn resolve_compaction_backend_and_info(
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

pub(super) async fn resolve_target_window_and_boundary(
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
        resolve_native_model_info(&store, &pid, None, &mid, wire_format, Some(&learned))
    })
    .await;
    match result {
        Ok(Ok(info)) => {
            let window = info.capabilities.capabilities.context_window;
            let boundary = info
                .pricing
                .and_then(|pricing| pricing.long_context.map(|lc| lc.boundary_tokens));
            (window, boundary)
        }
        Ok(Err(_)) | Err(_) => (None, None),
    }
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
    delta_text: String,
    segments: Vec<String>,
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
        NativeStreamEvent::TextDelta { delta, .. } => acc.delta_text.push_str(&delta),
        NativeStreamEvent::TextEnd { content, .. } => {
            if !content.is_empty() {
                acc.segments.push(content);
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
    let text = if acc.segments.is_empty() {
        acc.delta_text
    } else {
        acc.segments.concat()
    };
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

pub(super) async fn persist_compaction_blocks(
    ctx: &NativeTurnContext,
    cut_block_id: BlockId,
    rendered_summary: String,
    parsed: &CompactionSummary,
    trigger: &CompactionTrigger,
    response_id: Option<String>,
    summary_usage: Option<&RequestUsage>,
) -> Result<BlockId, NativeLoopError> {
    let cause = trigger.to_compaction_cause();
    let structured = compaction_summary_to_structured_state(parsed);
    let compaction_block = ContextCompactionBlock {
        cut_block_id: BlockRef::Stored(cut_block_id),
        summary: rendered_summary,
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
    if let Some(usage) = summary_usage.cloned() {
        let record = BlockRequestUsageRecord {
            block_id: compaction_block_id,
            response_id,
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
