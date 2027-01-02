// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::llm::{ProviderInstanceId, WireFormat};
use beamshift_core::ledger::{BlockId, BlockPayload, LedgerStore, NewBlock, RequestUsageStore};
use beamshift_ledger::compaction::{
    CompactionCutLimits, CompactionCutOutcome, CompactionEnd, CompactionTrigger, HEADROOM_TOKENS,
    NoCutReason, compaction_threshold, estimate_characters_per_token, render_compaction_summary,
};
use tokio_util::sync::CancellationToken;
use tracing::debug;

use crate::bus::push_conversation_ledger;

use super::accounting::load_conversational_usages_from_blocks;
use super::compaction_prepare::{PreparedCompaction, prepare_compaction};
use super::compaction_stream::{
    CompactionDispatchInput, SummarizerAttempt, dispatch_compaction_attempt,
    parse_compaction_summary, persist_compaction_blocks, record_unpersisted_compaction_spend,
    wire_effort_to_core,
};
use super::native_loop::{NativeLoopError, NativeTurnContext};
use super::native_stream::run_store;
use super::projection::{compute_native_compaction_cut, fold_native_history_through};
use super::target::ResolvedNativeModelInfo;

pub use super::compaction_stream::CompactionTargetSpec;

const MAX_COMPACTION_HALVING_ATTEMPTS: u32 = 16;

struct AttemptSlice {
    cut_block_id: BlockId,
    leaving_chars: u64,
    covered_limit: Option<u64>,
}

enum AttemptOutcome {
    Done(Box<CompactionEnd>),
    RetryWithLimit(u64),
}

fn select_cut_for_attempt(
    prep: &PreparedCompaction,
    covered_limit: Option<u64>,
    halved: bool,
) -> CompactionCutOutcome {
    let empty_media = HashMap::new();
    let limits = CompactionCutLimits {
        covered_limit,
        remaining_limit: if halved { None } else { prep.remaining_limit },
    };
    match compute_native_compaction_cut(
        &prep.blocks,
        &prep.metadata,
        &empty_media,
        &prep.summarizer_origin,
        limits,
    ) {
        CompactionCutOutcome::NoCut {
            reason: NoCutReason::ExceedsRemainingLimit,
        } => compute_native_compaction_cut(
            &prep.blocks,
            &prep.metadata,
            &empty_media,
            &prep.summarizer_origin,
            CompactionCutLimits {
                covered_limit,
                remaining_limit: None,
            },
        ),
        other => other,
    }
}

async fn conclude_attempt(
    ctx: &NativeTurnContext,
    summarizer: &CompactionTargetSpec,
    prep: &PreparedCompaction,
    trigger: &CompactionTrigger,
    slice: AttemptSlice,
    attempt_result: SummarizerAttempt,
) -> Result<AttemptOutcome, NativeLoopError> {
    let conv_id = ctx.conversation_id;
    let pricing = prep.summarizer_info.pricing.clone();
    match attempt_result {
        SummarizerAttempt::Summary {
            text,
            response_id,
            usage,
        } => match parse_compaction_summary(&text) {
            Ok(parsed) => {
                let rendered = render_compaction_summary(&parsed);
                let compaction_block_id = persist_compaction_blocks(
                    ctx,
                    slice.cut_block_id,
                    rendered,
                    &parsed,
                    trigger,
                    response_id,
                    usage.as_ref(),
                )
                .await?;
                Ok(AttemptOutcome::Done(Box::new(CompactionEnd::Compacted {
                    cut_block_id: slice.cut_block_id,
                    compaction_block_id,
                    summary_usage: usage,
                })))
            }
            Err(message) => {
                if let Some(u) = usage.as_ref() {
                    record_unpersisted_compaction_spend(ctx, summarizer, pricing, u);
                }
                ctx.providers
                    .record_compaction_failure(conv_id, prep.current_history_chars);
                Ok(AttemptOutcome::Done(Box::new(CompactionEnd::Failed {
                    at_history_chars: prep.current_history_chars,
                    summary_usage: usage,
                    message,
                })))
            }
        },
        SummarizerAttempt::Overflow { usage, message } => {
            if let Some(u) = usage.as_ref() {
                record_unpersisted_compaction_spend(ctx, summarizer, pricing, u);
            }
            let next_limit = slice
                .covered_limit
                .unwrap_or(slice.leaving_chars)
                .min(slice.leaving_chars)
                / 2;
            debug!(
                conversation_id = conv_id.as_i64(),
                leaving_chars = slice.leaving_chars,
                next_limit,
                "compaction summarizer overflowed; halving covered_limit"
            );
            if next_limit == 0 {
                ctx.providers
                    .record_compaction_failure(conv_id, prep.current_history_chars);
                Ok(AttemptOutcome::Done(Box::new(CompactionEnd::Failed {
                    at_history_chars: prep.current_history_chars,
                    summary_usage: usage,
                    message,
                })))
            } else {
                Ok(AttemptOutcome::RetryWithLimit(next_limit))
            }
        }
        SummarizerAttempt::Cancelled { usage } => {
            if let Some(u) = usage.as_ref() {
                record_unpersisted_compaction_spend(ctx, summarizer, pricing, u);
            }
            Ok(AttemptOutcome::Done(Box::new(CompactionEnd::Cancelled {
                summary_usage: usage,
            })))
        }
        SummarizerAttempt::Failed { usage, message } => {
            if let Some(u) = usage.as_ref() {
                record_unpersisted_compaction_spend(ctx, summarizer, pricing, u);
            }
            ctx.providers
                .record_compaction_failure(conv_id, prep.current_history_chars);
            Ok(AttemptOutcome::Done(Box::new(CompactionEnd::Failed {
                at_history_chars: prep.current_history_chars,
                summary_usage: usage,
                message,
            })))
        }
    }
}

async fn run_compaction_with_specs(
    ctx: &NativeTurnContext,
    summarizer: &CompactionTargetSpec,
    target_provider: &ProviderInstanceId,
    target_model: &str,
    target_wire_format: WireFormat,
    trigger: CompactionTrigger,
    cancel: CancellationToken,
) -> Result<CompactionEnd, NativeLoopError> {
    if cancel.is_cancelled() {
        return Ok(CompactionEnd::Cancelled {
            summary_usage: None,
        });
    }
    let prep = prepare_compaction(
        ctx,
        summarizer,
        target_provider,
        target_model,
        target_wire_format,
        &trigger,
    )
    .await?;
    let empty_media = HashMap::new();
    let mut covered_limit = prep.covered_limit;
    let mut halved = false;

    for _attempt in 0..MAX_COMPACTION_HALVING_ATTEMPTS {
        if cancel.is_cancelled() {
            return Ok(CompactionEnd::Cancelled {
                summary_usage: None,
            });
        }
        let (cut_block_id, leaving_chars) =
            match select_cut_for_attempt(&prep, covered_limit, halved) {
                CompactionCutOutcome::Cut {
                    cut_block_id,
                    leaving_chars,
                    ..
                } => (cut_block_id, leaving_chars),
                CompactionCutOutcome::NoCut { reason } => {
                    return Ok(CompactionEnd::NoCut { reason });
                }
            };

        let prefix = fold_native_history_through(
            &prep.blocks,
            cut_block_id,
            &prep.metadata,
            &empty_media,
            &prep.summarizer_origin,
        );
        let attempt_result = dispatch_compaction_attempt(
            ctx,
            &prep.backend,
            &prep.summarizer_info,
            CompactionDispatchInput {
                summarizer,
                prefix,
                instructions_text: &prep.instructions_text,
                session_tools: &prep.session_tools,
                structured_output: &prep.structured_output,
            },
            &cancel,
        )
        .await?;

        let slice = AttemptSlice {
            cut_block_id,
            leaving_chars,
            covered_limit,
        };
        match conclude_attempt(ctx, summarizer, &prep, &trigger, slice, attempt_result).await? {
            AttemptOutcome::Done(end) => return Ok(*end),
            AttemptOutcome::RetryWithLimit(next_limit) => {
                covered_limit = Some(next_limit);
                halved = true;
            }
        }
    }

    ctx.providers
        .record_compaction_failure(ctx.conversation_id, prep.current_history_chars);
    Ok(CompactionEnd::Failed {
        at_history_chars: prep.current_history_chars,
        summary_usage: None,
        message: String::from("compaction exceeded maximum overflow halving attempts"),
    })
}

pub async fn run_native_compaction(
    ctx: &NativeTurnContext,
    trigger: CompactionTrigger,
    cancel: CancellationToken,
) -> Result<CompactionEnd, NativeLoopError> {
    let summarizer = CompactionTargetSpec {
        provider_instance_id: ctx.provider_instance_id.clone(),
        model_id: ctx.model_id.clone(),
        wire_format: ctx.wire_format,
        effort: ctx.effort,
    };
    let (target_provider, target_model) = match &trigger {
        CompactionTrigger::ModelSwitch {
            next_provider,
            next_model,
            ..
        } => (next_provider.clone(), next_model.clone()),
        CompactionTrigger::Threshold
        | CompactionTrigger::Overflow
        | CompactionTrigger::Manual { .. } => {
            (ctx.provider_instance_id.clone(), ctx.model_id.clone())
        }
    };
    run_compaction_with_specs(
        ctx,
        &summarizer,
        &target_provider,
        &target_model,
        ctx.wire_format,
        trigger,
        cancel,
    )
    .await
}

pub async fn compact_for_model_switch(
    ctx: &NativeTurnContext,
    next: &CompactionTargetSpec,
    cancel: CancellationToken,
) -> Result<CompactionEnd, NativeLoopError> {
    let trigger = CompactionTrigger::ModelSwitch {
        previous_provider: ctx.provider_instance_id.clone(),
        previous_model: ctx.model_id.clone(),
        next_provider: next.provider_instance_id.clone(),
        next_model: next.model_id.clone(),
    };
    let summarizer = CompactionTargetSpec {
        provider_instance_id: ctx.provider_instance_id.clone(),
        model_id: ctx.model_id.clone(),
        wire_format: ctx.wire_format,
        effort: ctx.effort,
    };
    let outcome = run_compaction_with_specs(
        ctx,
        &summarizer,
        &next.provider_instance_id,
        &next.model_id,
        next.wire_format,
        trigger,
        cancel,
    )
    .await?;

    if matches!(
        outcome,
        CompactionEnd::Compacted { .. } | CompactionEnd::NoCut { .. }
    ) {
        let conv_id = ctx.conversation_id;
        let switch_block = NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: next.provider_instance_id.as_str().to_owned(),
            model: next.model_id.clone(),
            reasoning_effort: wire_effort_to_core(next.effort),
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
    }

    Ok(outcome)
}

pub async fn maybe_run_threshold_compaction(
    ctx: &NativeTurnContext,
    model_info: &ResolvedNativeModelInfo,
    history_chars: u64,
    cancel: CancellationToken,
) -> Result<Option<CompactionEnd>, NativeLoopError> {
    let window = model_info.capabilities.capabilities.context_window;
    let boundary = model_info
        .pricing
        .as_ref()
        .and_then(|pricing| pricing.long_context.map(|lc| lc.boundary_tokens));
    let Some(threshold) = compaction_threshold(window, boundary) else {
        return Ok(None);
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
        return Ok(None);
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
        return Ok(None);
    }
    let estimated_tokens = cpt.estimate_tokens_for_chars(history_chars);
    if estimated_tokens < threshold {
        return Ok(None);
    }
    run_native_compaction(ctx, CompactionTrigger::Threshold, cancel)
        .await
        .map(Some)
}

pub async fn run_manual_compaction(
    ctx: &NativeTurnContext,
    instructions: Option<String>,
    cancel: CancellationToken,
) -> Result<CompactionEnd, NativeLoopError> {
    run_native_compaction(ctx, CompactionTrigger::Manual { instructions }, cancel).await
}
