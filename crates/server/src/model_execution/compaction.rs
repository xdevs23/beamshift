// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use beamshift_contracts::llm::{ProviderInstanceId, WireFormat};
use beamshift_core::ledger::BlockId;
use beamshift_ledger::compaction::{
    CompactionCutLimits, CompactionCutOutcome, CompactionEnd, CompactionTrigger, NoCutReason,
    render_compaction_summary,
};
use beamshift_ledger::projection::InlineMedia;
use tokio_util::sync::CancellationToken;
use tracing::debug;

use super::compaction_prepare::{
    PreparedCompaction, prepare_compaction, should_run_threshold_compaction,
};
use super::compaction_stream::{
    CompactionDispatchInput, PersistCompactionInput, SummarizerAttempt, commit_model_switch_config,
    dispatch_compaction_attempt, parse_compaction_summary, persist_compaction_blocks,
    record_failed_compaction_attempt, record_unpersisted_compaction_spend, try_wire_effort_to_core,
};
use super::native_loop::{NativeLoopError, NativeTurnContext};
use super::projection::{compute_native_compaction_cut, fold_native_history_through};
use super::target::ResolvedNativeModelInfo;

pub use super::compaction_prepare::history_exceeds_model_switch_threshold;
pub use super::compaction_stream::{
    CompactionTargetSpec, try_wire_effort_to_core as validate_compaction_effort,
};

const MAX_COMPACTION_HALVING_ATTEMPTS: u32 = 16;
const MAX_COMPACTION_SUMMARY_BYTES: usize = 64 * 1024;
const MIN_COMPACTION_LEAVING_CHARS: u64 = 512;

struct AttemptSlice {
    cut_block_id: BlockId,
    leaving_chars: u64,
    covered_limit: Option<u64>,
}

enum AttemptOutcome {
    Done(Box<CompactionEnd>),
    RetryWithLimit(u64),
}

struct CompactionExecutionReport {
    outcome: CompactionEnd,
    current_history_chars: u64,
    remaining_limit: Option<u64>,
}

fn select_cut_for_attempt(
    prep: &PreparedCompaction,
    covered_limit: Option<u64>,
    tool_media_by_block: &HashMap<BlockId, Vec<InlineMedia>>,
) -> CompactionCutOutcome {
    let limits = CompactionCutLimits {
        covered_limit,
        remaining_limit: prep.remaining_limit,
    };
    compute_native_compaction_cut(
        &prep.blocks,
        &prep.metadata,
        tool_media_by_block,
        &prep.summarizer_origin,
        limits,
    )
}

fn fail_compaction_attempt(
    ctx: &NativeTurnContext,
    summarizer: &CompactionTargetSpec,
    prep: &PreparedCompaction,
    usage: Option<beamshift_contracts::llm::RequestUsage>,
    message: String,
) -> AttemptOutcome {
    AttemptOutcome::Done(Box::new(record_failed_compaction_attempt(
        ctx,
        summarizer,
        prep.summarizer_info.pricing.clone(),
        prep.current_history_chars,
        usage,
        message,
    )))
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
                let rendered_chars = u64::try_from(rendered.chars().count()).unwrap_or(u64::MAX);
                let exceeds_covered = prep
                    .covered_limit
                    .is_some_and(|limit| rendered_chars >= limit)
                    || slice
                        .covered_limit
                        .is_some_and(|limit| rendered_chars >= limit);
                if rendered.len() > MAX_COMPACTION_SUMMARY_BYTES || exceeds_covered {
                    let message = if rendered.len() > MAX_COMPACTION_SUMMARY_BYTES {
                        format!(
                            "rendered compaction summary exceeded {MAX_COMPACTION_SUMMARY_BYTES} bytes"
                        )
                    } else {
                        String::from("rendered compaction summary exceeded covered limit")
                    };
                    return Ok(fail_compaction_attempt(
                        ctx, summarizer, prep, usage, message,
                    ));
                }
                let compaction_block_id = persist_compaction_blocks(
                    ctx,
                    PersistCompactionInput {
                        summarizer,
                        pricing,
                        cut_block_id: slice.cut_block_id,
                        rendered_summary: rendered,
                        parsed: &parsed,
                        trigger,
                        response_id,
                        summary_usage: usage.as_ref(),
                    },
                )
                .await?;
                Ok(AttemptOutcome::Done(Box::new(CompactionEnd::Compacted {
                    cut_block_id: slice.cut_block_id,
                    compaction_block_id,
                    summary_usage: usage,
                })))
            }
            Err(message) => Ok(fail_compaction_attempt(
                ctx, summarizer, prep, usage, message,
            )),
        },
        SummarizerAttempt::Overflow { usage, message } => {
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
            if next_limit < MIN_COMPACTION_LEAVING_CHARS {
                Ok(fail_compaction_attempt(
                    ctx, summarizer, prep, usage, message,
                ))
            } else {
                if let Some(u) = usage.as_ref() {
                    record_unpersisted_compaction_spend(ctx, summarizer, pricing, u);
                }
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
        SummarizerAttempt::Failed { usage, message } => Ok(fail_compaction_attempt(
            ctx, summarizer, prep, usage, message,
        )),
    }
}

struct CompactionRunSpec<'a> {
    summarizer: &'a CompactionTargetSpec,
    target_provider: &'a ProviderInstanceId,
    target_model: &'a str,
    target_wire_format: WireFormat,
    trigger: CompactionTrigger,
    tool_media_by_block: &'a HashMap<BlockId, Vec<InlineMedia>>,
}

impl CompactionExecutionReport {
    const fn from_prep(prep: &PreparedCompaction, outcome: CompactionEnd) -> Self {
        Self {
            outcome,
            current_history_chars: prep.current_history_chars,
            remaining_limit: prep.remaining_limit,
        }
    }
}

fn pick_attempt_cut(
    ctx: &NativeTurnContext,
    prep: &PreparedCompaction,
    covered_limit: Option<u64>,
    tool_media_by_block: &HashMap<BlockId, Vec<InlineMedia>>,
    saw_overflow: bool,
) -> Result<(BlockId, u64), NoCutReason> {
    match select_cut_for_attempt(prep, covered_limit, tool_media_by_block) {
        CompactionCutOutcome::Cut {
            cut_block_id,
            leaving_chars,
            ..
        } if leaving_chars >= MIN_COMPACTION_LEAVING_CHARS => Ok((cut_block_id, leaving_chars)),
        outcome => {
            let reason = match outcome {
                CompactionCutOutcome::NoCut { reason } => reason,
                CompactionCutOutcome::Cut { .. } => NoCutReason::NoSafeBoundary,
            };
            if saw_overflow {
                ctx.providers
                    .record_compaction_failure(ctx.conversation_id, prep.current_history_chars);
            }
            Err(reason)
        }
    }
}

async fn execute_compaction_attempt(
    ctx: &NativeTurnContext,
    spec: &CompactionRunSpec<'_>,
    prep: &PreparedCompaction,
    slice: AttemptSlice,
    cancel: &CancellationToken,
) -> Result<AttemptOutcome, NativeLoopError> {
    let prefix = fold_native_history_through(
        &prep.blocks,
        slice.cut_block_id,
        &prep.metadata,
        spec.tool_media_by_block,
        &prep.summarizer_origin,
    );
    let attempt_result = dispatch_compaction_attempt(
        ctx,
        &prep.backend,
        &prep.summarizer_info,
        CompactionDispatchInput {
            summarizer: spec.summarizer,
            prefix,
            instructions_text: &prep.instructions_text,
            session_tools: &prep.session_tools,
            structured_output: &prep.structured_output,
        },
        cancel,
    )
    .await?;
    conclude_attempt(
        ctx,
        spec.summarizer,
        prep,
        &spec.trigger,
        slice,
        attempt_result,
    )
    .await
}

async fn run_compaction_with_specs(
    ctx: &NativeTurnContext,
    spec: CompactionRunSpec<'_>,
    cancel: CancellationToken,
) -> Result<CompactionExecutionReport, NativeLoopError> {
    if cancel.is_cancelled() {
        return Ok(CompactionExecutionReport {
            outcome: CompactionEnd::Cancelled {
                summary_usage: None,
            },
            current_history_chars: 0,
            remaining_limit: None,
        });
    }
    let prep = prepare_compaction(
        ctx,
        spec.summarizer,
        spec.target_provider,
        spec.target_model,
        spec.target_wire_format,
        &spec.trigger,
        spec.tool_media_by_block,
    )
    .await?;
    let mut covered_limit = prep.covered_limit;
    let mut saw_overflow = false;

    for _ in 0..MAX_COMPACTION_HALVING_ATTEMPTS {
        if cancel.is_cancelled() {
            return Ok(CompactionExecutionReport::from_prep(
                &prep,
                CompactionEnd::Cancelled {
                    summary_usage: None,
                },
            ));
        }
        let (cut_block_id, leaving_chars) = match pick_attempt_cut(
            ctx,
            &prep,
            covered_limit,
            spec.tool_media_by_block,
            saw_overflow,
        ) {
            Ok(cut) => cut,
            Err(reason) => {
                return Ok(CompactionExecutionReport::from_prep(
                    &prep,
                    CompactionEnd::NoCut { reason },
                ));
            }
        };
        let slice = AttemptSlice {
            cut_block_id,
            leaving_chars,
            covered_limit,
        };
        match execute_compaction_attempt(ctx, &spec, &prep, slice, &cancel).await? {
            AttemptOutcome::Done(end) => {
                return Ok(CompactionExecutionReport::from_prep(&prep, *end));
            }
            AttemptOutcome::RetryWithLimit(next_limit) => {
                covered_limit = Some(next_limit);
                saw_overflow = true;
            }
        }
    }

    ctx.providers
        .record_compaction_failure(ctx.conversation_id, prep.current_history_chars);
    Ok(CompactionExecutionReport::from_prep(
        &prep,
        CompactionEnd::Failed {
            at_history_chars: prep.current_history_chars,
            summary_usage: None,
            message: String::from("compaction exceeded maximum overflow halving attempts"),
        },
    ))
}

pub async fn run_native_compaction_with_media(
    ctx: &NativeTurnContext,
    trigger: CompactionTrigger,
    tool_media_by_block: &HashMap<BlockId, Vec<InlineMedia>>,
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
    let report = run_compaction_with_specs(
        ctx,
        CompactionRunSpec {
            summarizer: &summarizer,
            target_provider: &target_provider,
            target_model: &target_model,
            target_wire_format: ctx.wire_format,
            trigger,
            tool_media_by_block,
        },
        cancel,
    )
    .await?;
    Ok(report.outcome)
}

pub async fn run_native_compaction(
    ctx: &NativeTurnContext,
    trigger: CompactionTrigger,
    cancel: CancellationToken,
) -> Result<CompactionEnd, NativeLoopError> {
    let empty_media = HashMap::new();
    run_native_compaction_with_media(ctx, trigger, &empty_media, cancel).await
}

pub async fn compact_for_model_switch_with_commit(
    ctx: &NativeTurnContext,
    next: &CompactionTargetSpec,
    commit_config: bool,
    cancel: CancellationToken,
) -> Result<CompactionEnd, NativeLoopError> {
    let core_effort = try_wire_effort_to_core(next.effort).map_err(NativeLoopError::Target)?;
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
    let empty_media = HashMap::new();
    let report = run_compaction_with_specs(
        ctx,
        CompactionRunSpec {
            summarizer: &summarizer,
            target_provider: &next.provider_instance_id,
            target_model: &next.model_id,
            target_wire_format: next.wire_format,
            trigger,
            tool_media_by_block: &empty_media,
        },
        cancel,
    )
    .await?;

    let fits_remaining_without_cut = report
        .remaining_limit
        .is_none_or(|limit| report.current_history_chars <= limit);
    let can_switch = match &report.outcome {
        CompactionEnd::Compacted { .. } => true,
        CompactionEnd::NoCut {
            reason: NoCutReason::NoAssistantTurn | NoCutReason::NoSafeBoundary,
        } => fits_remaining_without_cut,
        CompactionEnd::NoCut {
            reason: NoCutReason::ExceedsRemainingLimit | NoCutReason::ExceedsCoveredLimit,
        }
        | CompactionEnd::Cancelled { .. }
        | CompactionEnd::Failed { .. } => false,
    };

    if commit_config && can_switch {
        commit_model_switch_config(ctx, next, core_effort).await?;
    }

    Ok(report.outcome)
}

pub async fn compact_for_model_switch(
    ctx: &NativeTurnContext,
    next: &CompactionTargetSpec,
    cancel: CancellationToken,
) -> Result<CompactionEnd, NativeLoopError> {
    compact_for_model_switch_with_commit(ctx, next, true, cancel).await
}

pub async fn maybe_run_threshold_compaction(
    ctx: &NativeTurnContext,
    model_info: &ResolvedNativeModelInfo,
    history_chars: u64,
    tool_media_by_block: &HashMap<BlockId, Vec<InlineMedia>>,
    cancel: CancellationToken,
) -> Result<Option<CompactionEnd>, NativeLoopError> {
    if !should_run_threshold_compaction(ctx, model_info, history_chars).await? {
        return Ok(None);
    }
    run_native_compaction_with_media(
        ctx,
        CompactionTrigger::Threshold,
        tool_media_by_block,
        cancel,
    )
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
