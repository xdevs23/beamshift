// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    ManagerApprovalDecisionKind, ManagerInjectedContextItemDto, ManagerSkillInjectionPhase,
    ManagerSystemNoticeCategory, ManagerToolKind, first_non_empty_line,
};
use leptos::prelude::*;

use crate::icons::{IconBrain, IconChevronRight};
use crate::manager::chain_summary::{CollapsibleTool, CollapsibleToolKind, plural};
use crate::manager::time_format::format_measured_duration_ms;
use crate::manager::tool_view::{
    AbsorbedWorkingMemos, ChainStableId, ExpandKey, InlineWorkingStatus, ThinkingStableId,
    ToolExecution, ToolRunStatus, ToolStableId, aria_expanded_str, is_expanded,
    render_absorbed_working_sr_status, rotating_chevron_class, spine_item_class, spine_status_node,
    toggle_expand, toggle_standalone_expand,
};
use crate::shimmer::{ShimmerLine, ShimmerMode, ShimmerSegment};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ThinkingStep {
    pub id: ThinkingStableId,
    pub content: String,
    pub streaming: bool,
    pub measured_duration_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum QuietStep {
    Thinking(ThinkingStep),
    Tool(CollapsibleTool),
}

impl QuietStep {
    fn chain_stable_id(&self) -> ChainStableId {
        match self {
            Self::Thinking(step) => ChainStableId::Thinking(step.id.clone()),
            Self::Tool(tool) => ChainStableId::Tool(tool.stable_id()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ApprovalOutcome {
    pub kind: ManagerApprovalDecisionKind,
    pub auto: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Clone)]
pub(super) enum RawTraceEntry {
    Thinking(ThinkingStep),
    Tool {
        tool: ToolExecution,
        started_at_ms: i64,
        ended_at_ms: Option<i64>,
    },
    Approval {
        target: String,
        reason: String,
        decision: Option<ApprovalOutcome>,
    },
    Stopped {
        block_id: i64,
        detail: Option<String>,
    },
    TurnError {
        block_id: i64,
        message: String,
    },
    SkillInjection {
        block_id: i64,
        phase: ManagerSkillInjectionPhase,
        items: Vec<ManagerInjectedContextItemDto>,
    },
    SystemNotice {
        block_id: i64,
        category: ManagerSystemNoticeCategory,
        source: String,
        content: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum SpineNode {
    Thinking(ThinkingStep),
    ThinkingChain {
        id: ThinkingStableId,
        steps: Vec<ThinkingStep>,
    },
    Tool(CollapsibleTool),
    ToolChain {
        id: ToolStableId,
        tools: Vec<CollapsibleTool>,
    },
    ActivityChain {
        id: ChainStableId,
        items: Vec<QuietStep>,
    },
    ErrorGroup {
        id: ToolStableId,
        tools: Vec<ToolExecution>,
    },
    Milestone(ToolExecution),
    Approval {
        target: String,
        reason: String,
        decision: Option<ApprovalOutcome>,
    },
    Stopped {
        block_id: i64,
        detail: Option<String>,
    },
    TurnError {
        block_id: i64,
        message: String,
    },
    SkillInjection {
        block_id: i64,
        phase: ManagerSkillInjectionPhase,
        items: Vec<ManagerInjectedContextItemDto>,
    },
    SystemNotice {
        block_id: i64,
        category: ManagerSystemNoticeCategory,
        source: String,
        content: String,
    },
}

impl SpineNode {
    #[must_use]
    pub(super) const fn is_quiet(&self) -> bool {
        matches!(
            self,
            Self::Thinking(_)
                | Self::ThinkingChain { .. }
                | Self::Tool(_)
                | Self::ToolChain { .. }
                | Self::ActivityChain { .. }
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ToolPlacement {
    Thinking,
    Error,
    Milestone,
    Collapsible(CollapsibleToolKind),
}

fn classify_tool_for_spine(tool: &ToolExecution) -> ToolPlacement {
    if tool.status == ToolRunStatus::Error {
        return ToolPlacement::Error;
    }
    if tool.draft_id.is_some() || tool.draft_path.is_some() {
        return ToolPlacement::Milestone;
    }
    if tool.kind == ManagerToolKind::Think {
        return ToolPlacement::Thinking;
    }
    match CollapsibleToolKind::from_tool_kind(tool.kind) {
        Some(kind) => ToolPlacement::Collapsible(kind),
        None => ToolPlacement::Milestone,
    }
}

fn measure_elapsed_ms(started_at_ms: i64, ended_at_ms: Option<i64>) -> Option<u64> {
    if started_at_ms <= 0 {
        return None;
    }
    let end = ended_at_ms?;
    let elapsed = end.checked_sub(started_at_ms)?;
    u64::try_from(elapsed).ok().filter(|&ms| ms > 0)
}

fn thinking_step_from_tool(
    tool: ToolExecution,
    started_at_ms: i64,
    ended_at_ms: Option<i64>,
) -> ThinkingStep {
    let id = ThinkingStableId::Tool(tool.stable_id());
    let streaming = tool.status == ToolRunStatus::Running;
    let content = tool
        .description
        .filter(|desc| !desc.trim().is_empty())
        .or_else(|| tool.output.filter(|out| !out.trim().is_empty()))
        .unwrap_or(tool.summary);
    ThinkingStep {
        id,
        content,
        streaming,
        measured_duration_ms: measure_elapsed_ms(started_at_ms, ended_at_ms),
    }
}

fn flush_quiet_run(buf: &mut Vec<QuietStep>, out: &mut Vec<SpineNode>) {
    if buf.is_empty() {
        return;
    }
    let mut tool_count = 0usize;
    let mut thinking_count = 0usize;
    for item in buf.iter() {
        match item {
            QuietStep::Tool(_) => tool_count += 1,
            QuietStep::Thinking(_) => thinking_count += 1,
        }
    }

    if tool_count <= 1 && thinking_count <= 1 {
        for item in buf.drain(..) {
            match item {
                QuietStep::Tool(tool) => out.push(SpineNode::Tool(tool)),
                QuietStep::Thinking(step) => out.push(SpineNode::Thinking(step)),
            }
        }
        return;
    }

    if thinking_count == 0 {
        let tools: Vec<CollapsibleTool> = buf
            .drain(..)
            .filter_map(|item| match item {
                QuietStep::Tool(tool) => Some(tool),
                QuietStep::Thinking(_) => None,
            })
            .collect();
        if let Some(first) = tools.first() {
            let id = first.stable_id();
            out.push(SpineNode::ToolChain { id, tools });
        }
        return;
    }

    if tool_count == 0 {
        let steps: Vec<ThinkingStep> = buf
            .drain(..)
            .filter_map(|item| match item {
                QuietStep::Thinking(step) => Some(step),
                QuietStep::Tool(_) => None,
            })
            .collect();
        if let Some(first) = steps.first() {
            let id = first.id.clone();
            out.push(SpineNode::ThinkingChain { id, steps });
        }
        return;
    }

    if let Some(first) = buf.first() {
        let id = first.chain_stable_id();
        out.push(SpineNode::ActivityChain {
            id,
            items: std::mem::take(buf),
        });
    }
}

fn flush_error_run(buf: &mut Vec<ToolExecution>, out: &mut Vec<SpineNode>) {
    match buf.len() {
        0 => {}
        1 => {
            if let Some(tool) = buf.pop() {
                out.push(SpineNode::Milestone(tool));
            }
        }
        _ => {
            if let Some(first) = buf.first() {
                let id = first.stable_id();
                out.push(SpineNode::ErrorGroup {
                    id,
                    tools: std::mem::take(buf),
                });
            }
        }
    }
}

#[must_use]
pub(super) fn group_trace_entries(entries: Vec<RawTraceEntry>) -> Vec<SpineNode> {
    let mut nodes = Vec::new();
    let mut quiet = Vec::new();
    let mut errors = Vec::new();

    for entry in entries {
        match entry {
            RawTraceEntry::Tool {
                tool,
                started_at_ms,
                ended_at_ms,
            } => match classify_tool_for_spine(&tool) {
                ToolPlacement::Collapsible(kind) => {
                    flush_error_run(&mut errors, &mut nodes);
                    quiet.push(QuietStep::Tool(CollapsibleTool { kind, tool }));
                }
                ToolPlacement::Thinking => {
                    flush_error_run(&mut errors, &mut nodes);
                    quiet.push(QuietStep::Thinking(thinking_step_from_tool(
                        tool,
                        started_at_ms,
                        ended_at_ms,
                    )));
                }
                ToolPlacement::Error => {
                    flush_quiet_run(&mut quiet, &mut nodes);
                    errors.push(tool);
                }
                ToolPlacement::Milestone => {
                    flush_quiet_run(&mut quiet, &mut nodes);
                    flush_error_run(&mut errors, &mut nodes);
                    nodes.push(SpineNode::Milestone(tool));
                }
            },
            RawTraceEntry::Thinking(step) => {
                flush_error_run(&mut errors, &mut nodes);
                quiet.push(QuietStep::Thinking(step));
            }
            RawTraceEntry::Approval {
                target,
                reason,
                decision,
            } => {
                flush_quiet_run(&mut quiet, &mut nodes);
                flush_error_run(&mut errors, &mut nodes);
                nodes.push(SpineNode::Approval {
                    target,
                    reason,
                    decision,
                });
            }
            RawTraceEntry::Stopped { block_id, detail } => {
                flush_quiet_run(&mut quiet, &mut nodes);
                flush_error_run(&mut errors, &mut nodes);
                nodes.push(SpineNode::Stopped { block_id, detail });
            }
            RawTraceEntry::TurnError { block_id, message } => {
                flush_quiet_run(&mut quiet, &mut nodes);
                flush_error_run(&mut errors, &mut nodes);
                nodes.push(SpineNode::TurnError { block_id, message });
            }
            RawTraceEntry::SkillInjection {
                block_id,
                phase,
                items,
            } => {
                flush_quiet_run(&mut quiet, &mut nodes);
                flush_error_run(&mut errors, &mut nodes);
                nodes.push(SpineNode::SkillInjection {
                    block_id,
                    phase,
                    items,
                });
            }
            RawTraceEntry::SystemNotice {
                block_id,
                category,
                source,
                content,
            } => {
                flush_quiet_run(&mut quiet, &mut nodes);
                flush_error_run(&mut errors, &mut nodes);
                nodes.push(SpineNode::SystemNotice {
                    block_id,
                    category,
                    source,
                    content,
                });
            }
        }
    }

    flush_quiet_run(&mut quiet, &mut nodes);
    flush_error_run(&mut errors, &mut nodes);
    nodes
}

fn total_measured_thinking_ms(steps: &[ThinkingStep]) -> Option<u64> {
    if steps.is_empty() {
        return None;
    }
    let mut total = 0u64;
    for step in steps {
        let ms = step.measured_duration_ms?;
        total = total.saturating_add(ms);
    }
    (total > 0).then_some(total)
}

fn format_thinking_chain_title(steps: &[ThinkingStep]) -> String {
    let any_streaming = steps.iter().any(|step| step.streaming);
    let steps_label = plural(steps.len(), "step", "steps");
    let duration = total_measured_thinking_ms(steps).and_then(format_measured_duration_ms);
    match (any_streaming, duration) {
        (true, Some(dur)) => format!("Thinking for {dur} · {steps_label}"),
        (true, None) => format!("Thinking · {steps_label}"),
        (false, Some(dur)) => format!("Thought for {dur} · {steps_label}"),
        (false, None) => format!("Thought · {steps_label}"),
    }
}

fn thinking_chain_live_preview(steps: &[ThinkingStep]) -> Option<String> {
    steps
        .iter()
        .rev()
        .find(|step| step.streaming)
        .and_then(|step| first_non_empty_line(&step.content))
        .map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ThinkingTrailingPreview {
    Thought(String),
    Detail(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct ThinkingHeaderPresentation {
    title: String,
    live_preview: Option<ThinkingTrailingPreview>,
    duration_label: Option<String>,
    active: bool,
}

impl ThinkingHeaderPresentation {
    const fn has_trailing_meta(&self) -> bool {
        self.duration_label.is_some()
    }
}

fn resolve_thinking_step_header(
    first_line: Option<&str>,
    streaming: bool,
    measured_duration_ms: Option<u64>,
    inline_working: Option<&InlineWorkingStatus>,
) -> ThinkingHeaderPresentation {
    let working_status = (!streaming)
        .then_some(inline_working)
        .flatten()
        .and_then(|status| status.trimmed_label().map(|label| (status, label)));
    let active = streaming || working_status.is_some();
    let duration_label = (!active)
        .then_some(measured_duration_ms)
        .flatten()
        .and_then(format_measured_duration_ms);
    let (title, live_preview) = if streaming {
        (
            String::from("Thinking\u{2026}"),
            first_line.map(|line| ThinkingTrailingPreview::Thought(line.to_owned())),
        )
    } else if let Some((status, label)) = working_status {
        let preview = first_line
            .map(|line| ThinkingTrailingPreview::Thought(line.to_owned()))
            .or_else(|| {
                status
                    .trimmed_detail()
                    .map(|detail| ThinkingTrailingPreview::Detail(detail.to_owned()))
            });
        (format!("Thought \u{00b7} {label}"), preview)
    } else {
        (first_line.unwrap_or("Thought").to_owned(), None)
    };
    ThinkingHeaderPresentation {
        title,
        live_preview,
        duration_label,
        active,
    }
}

fn resolve_thinking_chain_header(
    base_title: &str,
    any_streaming: bool,
    live_preview: Option<&str>,
    inline_working: Option<&InlineWorkingStatus>,
) -> ThinkingHeaderPresentation {
    let working_status = (!any_streaming)
        .then_some(inline_working)
        .flatten()
        .and_then(|status| status.trimmed_label().map(|label| (status, label)));
    let active = any_streaming || working_status.is_some();
    let (title, preview) = match working_status {
        Some((status, label)) => {
            let trailing = live_preview
                .map(|line| ThinkingTrailingPreview::Thought(line.to_owned()))
                .or_else(|| {
                    status
                        .trimmed_detail()
                        .map(|detail| ThinkingTrailingPreview::Detail(detail.to_owned()))
                });
            (format!("{base_title} \u{00b7} {label}"), trailing)
        }
        None => (
            base_title.to_owned(),
            live_preview.map(|line| ThinkingTrailingPreview::Thought(line.to_owned())),
        ),
    };
    ThinkingHeaderPresentation {
        title,
        live_preview: preview,
        duration_label: None,
        active,
    }
}

fn thinking_header_shimmer_parts(
    presentation: &ThinkingHeaderPresentation,
    chain_size: bool,
) -> (ShimmerMode, Vec<ShimmerSegment>, String) {
    let mode = if presentation.active {
        ShimmerMode::Calm
    } else {
        ShimmerMode::None
    };
    let title_typography = if chain_size {
        "text-[13px] tabular-nums font-medium"
    } else {
        "text-[13.5px] font-medium"
    };
    let title_tooltip = presentation.title.clone();
    let mut segments = vec![
        ShimmerSegment::new(
            presentation.title.clone(),
            title_typography,
            "text-text-muted group-hover/thinking:text-text-strong transition-colors",
        )
        .with_title(title_tooltip.clone()),
    ];
    let outer_tooltip = match presentation.live_preview.as_ref() {
        Some(ThinkingTrailingPreview::Thought(text)) => {
            segments.push(
                ShimmerSegment::new(text.clone(), "text-[12px]", "text-text-muted/85")
                    .with_title(text.clone()),
            );
            text.clone()
        }
        Some(ThinkingTrailingPreview::Detail(text)) => {
            segments.push(
                ShimmerSegment::new(text.clone(), "font-mono text-[12px]", "text-text-muted")
                    .with_title(text.clone()),
            );
            text.clone()
        }
        None => title_tooltip,
    };
    (mode, segments, outer_tooltip)
}

fn render_thinking_header_inner(
    resolved: Memo<ThinkingHeaderPresentation>,
    chain_size: bool,
) -> impl IntoView {
    let shimmer_parts = Memo::new(move |_| {
        resolved.with(|presentation| thinking_header_shimmer_parts(presentation, chain_size))
    });
    let shimmer_mode = Memo::new(move |_| shimmer_parts.with(|(mode, _, _)| *mode));
    let shimmer_segments = Memo::new(move |_| shimmer_parts.with(|(_, segs, _)| segs.clone()));
    let shimmer_title = Memo::new(move |_| shimmer_parts.with(|(_, _, title)| title.clone()));
    let duration_label =
        Memo::new(move |_| resolved.with(|presentation| presentation.duration_label.clone()));

    view! {
        <ShimmerLine
            segments=shimmer_segments
            mode=shimmer_mode
            title=shimmer_title
        />
        {move || {
            duration_label.get().map(|dur| {
                view! {
                    <span class="ml-auto text-[12px] text-text-muted tabular-nums whitespace-nowrap flex-none">
                        {dur}
                    </span>
                }
            })
        }}
    }
}

#[component]
pub(super) fn ThinkingSpineRow(
    step: ThinkingStep,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    inline_working: Option<Memo<Option<InlineWorkingStatus>>>,
) -> impl IntoView {
    let step_id = step.id.clone();
    let item_key = StoredValue::new(ExpandKey::ThinkingStep(step_id.clone()));
    let chain_key = StoredValue::new(ExpandKey::Chain(ChainStableId::Thinking(step_id)));
    let streaming = step.streaming;
    let measured_duration_ms = step.measured_duration_ms;
    let has_body = !step.content.trim().is_empty();
    let first_line = StoredValue::new(first_non_empty_line(&step.content).map(str::to_owned));
    let body_text = StoredValue::new(step.content);
    let working_memos = AbsorbedWorkingMemos::new(streaming, inline_working);
    let resolved = Memo::new(move |_| {
        let working = inline_working.and_then(|signal| signal.get());
        first_line.with_value(|line| {
            resolve_thinking_step_header(
                line.as_deref(),
                streaming,
                measured_duration_ms,
                working.as_ref(),
            )
        })
    });

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {spine_status_node(working_memos, || {
                view! { <IconBrain class="!w-3.5 !h-3.5" /> }.into_any()
            })}
            <div class="min-w-0 flex flex-col">
                {if has_body {
                    view! {
                        <button
                            type="button"
                            aria-expanded=move || {
                                aria_expanded_str(item_key.with_value(|k| is_expanded(expanded, k)))
                            }
                            class="group/thinking w-full min-h-[34px] px-2 pl-1.5 py-1 rounded-[9px] flex items-center gap-2 min-w-0 overflow-hidden hover:bg-hover cursor-pointer transition-colors text-left"
                            on:click=move |_| {
                                item_key.with_value(|ik| {
                                    chain_key.with_value(|ck| {
                                        toggle_standalone_expand(expanded, ik, ck);
                                    });
                                });
                            }
                        >
                            {render_thinking_header_inner(resolved, false)}
                            <span class=move || {
                                let base = rotating_chevron_class(
                                    item_key.with_value(|k| is_expanded(expanded, k)),
                                );
                                if resolved.with(ThinkingHeaderPresentation::has_trailing_meta) {
                                    String::from(base)
                                } else {
                                    format!("ml-auto {base}")
                                }
                            }>
                                <IconChevronRight class="!w-3 !h-3" />
                            </span>
                        </button>
                    }
                    .into_any()
                } else {
                    view! {
                        <div class="w-full min-h-[34px] px-2 pl-1.5 py-1 rounded-[9px] flex items-center gap-2 min-w-0 overflow-hidden text-left">
                            {render_thinking_header_inner(resolved, false)}
                        </div>
                    }
                    .into_any()
                }}
                {render_absorbed_working_sr_status(working_memos.sr_label)}
                <Show when=move || has_body && item_key.with_value(|k| is_expanded(expanded, k))>
                    <div class="px-2.5 pt-1 pb-2 text-[13px] leading-[1.65] text-text-muted whitespace-pre-wrap [overflow-wrap:anywhere]">
                        {body_text.get_value()}
                    </div>
                </Show>
            </div>
        </div>
    }
}

#[component]
pub(super) fn ThinkingChainRow(
    id: ThinkingStableId,
    steps: Vec<ThinkingStep>,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    inline_working: Option<Memo<Option<InlineWorkingStatus>>>,
) -> impl IntoView {
    let key = StoredValue::new(ExpandKey::Chain(ChainStableId::Thinking(id)));
    let any_streaming = steps.iter().any(|step| step.streaming);
    let base_title = StoredValue::new(format_thinking_chain_title(&steps));
    let base_preview = StoredValue::new(thinking_chain_live_preview(&steps));
    let stored_steps = StoredValue::new(steps);
    let working_memos = AbsorbedWorkingMemos::new(any_streaming, inline_working);
    let resolved = Memo::new(move |_| {
        let working = inline_working.and_then(|signal| signal.get());
        base_title.with_value(|title| {
            base_preview.with_value(|preview| {
                resolve_thinking_chain_header(
                    title,
                    any_streaming,
                    preview.as_deref(),
                    working.as_ref(),
                )
            })
        })
    });

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {spine_status_node(working_memos, || {
                view! { <IconBrain class="!w-3.5 !h-3.5" /> }.into_any()
            })}
            <div class="min-w-0 flex flex-col">
                <button
                    type="button"
                    aria-expanded=move || {
                        aria_expanded_str(key.with_value(|k| is_expanded(expanded, k)))
                    }
                    class="group/thinking w-full min-h-[34px] px-2 pl-1.5 py-1 rounded-[9px] flex items-center gap-2 min-w-0 overflow-hidden hover:bg-hover cursor-pointer transition-colors text-left"
                    on:click=move |_| key.with_value(|k| toggle_expand(expanded, k))
                >
                    {render_thinking_header_inner(resolved, true)}
                    <span class=move || {
                        let base =
                            rotating_chevron_class(key.with_value(|k| is_expanded(expanded, k)));
                        if resolved.with(ThinkingHeaderPresentation::has_trailing_meta) {
                            String::from(base)
                        } else {
                            format!("ml-auto {base}")
                        }
                    }>
                        <IconChevronRight class="!w-3 !h-3" />
                    </span>
                </button>
                {render_absorbed_working_sr_status(working_memos.sr_label)}

                <Show when=move || key.with_value(|k| is_expanded(expanded, k))>
                    <div class="mt-1 mb-0.5 rounded-[11px] bg-surface/65 shadow-[inset_0_0_0_1px_var(--border)] divide-y divide-border/60 overflow-hidden min-w-0">
                        {stored_steps
                            .get_value()
                            .into_iter()
                            .enumerate()
                            .map(|(idx, step)| {
                                view! {
                                    <ThinkingChainStepRow
                                        index=Some(idx + 1)
                                        step=step
                                        expanded=expanded
                                    />
                                }
                            })
                            .collect_view()}
                    </div>
                </Show>
            </div>
        </div>
    }
}

fn render_thinking_step_leading_marker(index: Option<usize>) -> AnyView {
    if let Some(num) = index {
        return view! {
            <span class="font-mono text-[11px] tabular-nums text-text-muted flex-none">
                {format!("{num}.")}
            </span>
        }
        .into_any();
    }
    view! {
        <span class="text-text-muted flex-none" aria-hidden="true">
            <IconBrain class="!w-3.5 !h-3.5" />
        </span>
    }
    .into_any()
}

fn thinking_step_shimmer_parts(
    index: Option<usize>,
    streaming: bool,
    first_line: Option<&str>,
) -> (ShimmerMode, Vec<ShimmerSegment>, String) {
    let mode = if streaming {
        ShimmerMode::Calm
    } else {
        ShimmerMode::None
    };
    let summary_typography = if streaming {
        "text-[12.5px] font-medium"
    } else {
        "text-[12.5px]"
    };
    match (index, first_line) {
        (None, Some(line)) => {
            let verb = if streaming { "Thinking" } else { "Thought" };
            let tooltip = line.to_owned();
            let segments = vec![
                ShimmerSegment::new(verb, "text-[12px] font-semibold", "text-text-muted"),
                ShimmerSegment::new(line, summary_typography, "text-text"),
            ];
            (mode, segments, tooltip)
        }
        (None, None) => {
            let label = if streaming {
                "Thinking\u{2026}"
            } else {
                "Thought"
            };
            let segments = vec![ShimmerSegment::new(
                label,
                "text-[12px] font-semibold",
                "text-text-muted",
            )];
            (mode, segments, label.to_owned())
        }
        (Some(_), Some(line)) => {
            let tooltip = line.to_owned();
            let segments = vec![ShimmerSegment::new(line, summary_typography, "text-text")];
            (mode, segments, tooltip)
        }
        (Some(_), None) => {
            let label = if streaming {
                "Thinking\u{2026}"
            } else {
                "Thought"
            };
            let segments = vec![ShimmerSegment::new(label, summary_typography, "text-text")];
            (mode, segments, label.to_owned())
        }
    }
}

#[component]
pub(super) fn ThinkingChainStepRow(
    index: Option<usize>,
    step: ThinkingStep,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let step_key = StoredValue::new(ExpandKey::ThinkingStep(step.id));
    let streaming = step.streaming;
    let has_body = !step.content.trim().is_empty();
    let duration_label = (!streaming)
        .then_some(step.measured_duration_ms)
        .flatten()
        .and_then(format_measured_duration_ms);
    let (shimmer_mode, shimmer_segments, summary_tooltip) =
        thinking_step_shimmer_parts(index, streaming, first_non_empty_line(&step.content));
    let body_text = StoredValue::new(step.content);
    let leading_marker = render_thinking_step_leading_marker(index);
    let row_inner = view! {
        {leading_marker}
        <ShimmerLine
            segments=shimmer_segments
            mode=shimmer_mode
            title=summary_tooltip
        />
        {duration_label.map(|dur| view! {
            <span class="text-[11.5px] text-text-muted tabular-nums whitespace-nowrap flex-none">
                {dur}
            </span>
        })}
        {streaming.then(|| view! {
            <span class="inline-flex items-center flex-none">
                <span
                    class="w-[7px] h-[7px] rounded-full bg-live flex-none motion-safe:animate-live-pulse"
                    aria-hidden="true"
                ></span>
                <span class="sr-only">"Running"</span>
            </span>
        })}
    };

    view! {
        <div class="min-w-0">
            {if has_body {
                view! {
                    <button
                        type="button"
                        aria-expanded=move || {
                            aria_expanded_str(step_key.with_value(|k| is_expanded(expanded, k)))
                        }
                        class="w-full min-h-[34px] px-3 py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover/70 cursor-pointer transition-colors text-left"
                        on:click=move |_| step_key.with_value(|k| toggle_expand(expanded, k))
                    >
                        {row_inner}
                        <span class=move || {
                            rotating_chevron_class(
                                step_key.with_value(|k| is_expanded(expanded, k)),
                            )
                        }>
                            <IconChevronRight class="!w-3 !h-3" />
                        </span>
                    </button>
                }
                .into_any()
            } else {
                view! {
                    <div class="w-full min-h-[34px] px-3 py-1.5 flex items-center gap-2 min-w-0 text-left">
                        {row_inner}
                    </div>
                }
                .into_any()
            }}
            <Show when=move || has_body && step_key.with_value(|k| is_expanded(expanded, k))>
                <div class="px-3 pb-2.5 pt-1 text-[12.5px] leading-[1.6] text-text-muted whitespace-pre-wrap [overflow-wrap:anywhere]">
                    {body_text.get_value()}
                </div>
            </Show>
        </div>
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use beamshift_contracts::{ManagerApprovalDecisionKind, ManagerToolKind};

    use super::{
        ApprovalOutcome, QuietStep, RawTraceEntry, SpineNode, ThinkingHeaderPresentation,
        ThinkingStep, ThinkingTrailingPreview, format_thinking_chain_title, group_trace_entries,
        resolve_thinking_chain_header, resolve_thinking_step_header, thinking_chain_live_preview,
        thinking_header_shimmer_parts, thinking_step_shimmer_parts, total_measured_thinking_ms,
    };
    use crate::manager::chain_summary::CollapsibleToolKind;
    use crate::manager::tool_view::tests::sample_tool;
    use crate::manager::tool_view::{
        ChainStableId, ExpandKey, InlineWorkingStatus, ThinkingStableId, ToolExecution,
        ToolRunStatus, ToolStableId, toggle_standalone_expand_set,
    };
    use crate::shimmer::tests::{assert_idle_shimmer_layout, assert_single_active_shimmer_sweep};
    use crate::shimmer::{
        DEFAULT_SHIMMER_LINE_CONTAINER_CLASS, ShimmerMode, build_shimmer_line_layout,
    };

    fn raw_tool(tool: ToolExecution) -> RawTraceEntry {
        let ts = tool.block_id.saturating_mul(1_000);
        RawTraceEntry::Tool {
            tool,
            started_at_ms: ts,
            ended_at_ms: Some(ts),
        }
    }

    fn turn_thinking(
        turn_anchor: i64,
        ordinal: usize,
        content: &str,
        streaming: bool,
    ) -> ThinkingStep {
        ThinkingStep {
            id: ThinkingStableId::TurnSlot {
                turn_anchor,
                ordinal,
            },
            content: content.to_owned(),
            streaming,
            measured_duration_ms: None,
        }
    }

    fn measured_thinking(
        id: ThinkingStableId,
        content: &str,
        streaming: bool,
        duration_ms: u64,
    ) -> ThinkingStep {
        ThinkingStep {
            id,
            content: content.to_owned(),
            streaming,
            measured_duration_ms: Some(duration_ms),
        }
    }

    fn done_tool(block_id: i64, kind: ManagerToolKind, label: &str) -> ToolExecution {
        sample_tool(
            block_id,
            kind,
            label,
            label,
            ToolRunStatus::Done,
            Some("ok"),
        )
    }

    #[test]
    fn single_thought_plus_single_tool_stays_ungrouped_while_longer_interleaved_collapses()
    -> Result<(), &'static str> {
        let short_pair = vec![
            RawTraceEntry::Thinking(turn_thinking(10, 0, "Quick plan", false)),
            raw_tool(done_tool(2, ManagerToolKind::FileRead, "spine.rs")),
        ];
        let short_nodes = group_trace_entries(short_pair);
        let [SpineNode::Thinking(thought), SpineNode::Tool(tool)] = short_nodes.as_slice() else {
            return Err("expected 1 thought + 1 tool to stay ungrouped");
        };
        assert_eq!(
            thought.id,
            ThinkingStableId::TurnSlot {
                turn_anchor: 10,
                ordinal: 0
            }
        );
        assert_eq!(tool.kind, CollapsibleToolKind::FileRead);

        let interleaved = vec![
            RawTraceEntry::Thinking(turn_thinking(10, 0, "Plan the fix", false)),
            raw_tool(done_tool(2, ManagerToolKind::FileRead, "spine.rs")),
            RawTraceEntry::Thinking(turn_thinking(10, 1, "Check edits", false)),
            raw_tool(done_tool(4, ManagerToolKind::Edit, "spine.rs")),
        ];
        let nodes = group_trace_entries(interleaved);
        let [SpineNode::ActivityChain { id, items }] = nodes.as_slice() else {
            return Err("expected interleaved thinking and tools to collapse into ActivityChain");
        };
        assert_eq!(
            *id,
            ChainStableId::Thinking(ThinkingStableId::TurnSlot {
                turn_anchor: 10,
                ordinal: 0
            })
        );
        assert_eq!(items.len(), 4);
        assert!(matches!(items[0], QuietStep::Thinking(_)));
        assert!(matches!(items[1], QuietStep::Tool(_)));
        assert!(matches!(items[2], QuietStep::Thinking(_)));
        assert!(matches!(items[3], QuietStep::Tool(_)));
        Ok(())
    }

    #[test]
    fn pure_tools_and_pure_thinking_chains_and_other_unknown_milestones_group_correctly()
    -> Result<(), &'static str> {
        let entries = vec![
            raw_tool(done_tool(1, ManagerToolKind::FileRead, "a.rs")),
            raw_tool(done_tool(2, ManagerToolKind::Search, "foo")),
            raw_tool(done_tool(3, ManagerToolKind::Edit, "a.rs")),
            raw_tool(done_tool(4, ManagerToolKind::Command, "cargo test")),
            raw_tool(done_tool(5, ManagerToolKind::Other, "ask_user_question")),
            raw_tool(done_tool(6, ManagerToolKind::Unknown, "future_tool")),
            RawTraceEntry::Thinking(turn_thinking(20, 0, "Step one", false)),
            RawTraceEntry::Thinking(turn_thinking(20, 1, "Step two", false)),
            RawTraceEntry::Tool {
                tool: sample_tool(
                    8,
                    ManagerToolKind::Think,
                    "Thought",
                    "Step three",
                    ToolRunStatus::Done,
                    Some("Step three output"),
                ),
                started_at_ms: 30_000,
                ended_at_ms: Some(48_000),
            },
        ];

        let nodes = group_trace_entries(entries);
        let [
            SpineNode::ToolChain { id: tool_id, tools },
            SpineNode::Milestone(other_milestone),
            SpineNode::Milestone(unknown_milestone),
            SpineNode::ThinkingChain {
                id: think_id,
                steps,
            },
        ] = nodes.as_slice()
        else {
            return Err("expected tool chain, two milestones, and thinking chain");
        };
        assert_eq!(*tool_id, ToolStableId::Call(String::from("call-1")));
        assert_eq!(tools.len(), 4);
        assert_eq!(other_milestone.kind, ManagerToolKind::Other);
        assert_eq!(unknown_milestone.kind, ManagerToolKind::Unknown);
        assert_eq!(
            *think_id,
            ThinkingStableId::TurnSlot {
                turn_anchor: 20,
                ordinal: 0
            }
        );
        assert_eq!(steps.len(), 3);
        assert_eq!(
            steps[2].id,
            ThinkingStableId::Tool(ToolStableId::Call(String::from("call-8")))
        );
        assert_eq!(steps[2].measured_duration_ms, Some(18_000));
        assert_eq!(format_thinking_chain_title(steps), "Thought · 3 steps");
        Ok(())
    }

    #[test]
    fn strict_boundaries_split_chains_on_every_error_milestone_approval_and_stop()
    -> Result<(), &'static str> {
        let mut draft_tool = done_tool(11, ManagerToolKind::FileRead, "Draft");
        draft_tool.draft_id = Some(5);

        let entries = vec![
            raw_tool(done_tool(1, ManagerToolKind::Command, "cmd 1")),
            raw_tool(done_tool(2, ManagerToolKind::Command, "cmd 2")),
            raw_tool(sample_tool(
                3,
                ManagerToolKind::Command,
                "cmd fail",
                "cmd fail",
                ToolRunStatus::Error,
                Some("exit status 1"),
            )),
            raw_tool(done_tool(4, ManagerToolKind::Edit, "a.rs")),
            raw_tool(done_tool(5, ManagerToolKind::Edit, "b.rs")),
            RawTraceEntry::Approval {
                target: String::from("git push"),
                reason: String::from("Push branch"),
                decision: None,
            },
            raw_tool(done_tool(6, ManagerToolKind::FileRead, "c.rs")),
            raw_tool(done_tool(7, ManagerToolKind::FileRead, "d.rs")),
            raw_tool(done_tool(8, ManagerToolKind::BoardWrite, "Created #198")),
            raw_tool(draft_tool),
            RawTraceEntry::Thinking(turn_thinking(30, 0, "t1", false)),
            RawTraceEntry::Thinking(turn_thinking(30, 1, "t2", false)),
            RawTraceEntry::Stopped {
                block_id: 14,
                detail: Some(String::from("User cancelled")),
            },
            RawTraceEntry::Thinking(turn_thinking(30, 2, "t3", false)),
            RawTraceEntry::Thinking(turn_thinking(30, 3, "t4", false)),
            RawTraceEntry::TurnError {
                block_id: 17,
                message: String::from("Rate limit reached"),
            },
            RawTraceEntry::Approval {
                target: String::from("rm -rf"),
                reason: String::from("Cleanup"),
                decision: Some(ApprovalOutcome {
                    kind: ManagerApprovalDecisionKind::Denied,
                    auto: false,
                    reason: Some(String::from("No")),
                }),
            },
            raw_tool(sample_tool(
                18,
                ManagerToolKind::Schema,
                "instructions.md",
                "beamshift/instructions.md",
                ToolRunStatus::Error,
                Some("ENOENT: no such file or directory"),
            )),
            raw_tool(done_tool(19, ManagerToolKind::FileRead, "README.md")),
        ];

        let nodes = group_trace_entries(entries);
        assert!(matches!(
            nodes.as_slice(),
            [
                SpineNode::ToolChain { tools: c1, .. },
                SpineNode::Milestone(err_cmd),
                SpineNode::ToolChain { tools: e1, .. },
                SpineNode::Approval { decision: None, .. },
                SpineNode::ToolChain { tools: f1, .. },
                SpineNode::Milestone(board_write),
                SpineNode::Milestone(draft),
                SpineNode::ThinkingChain { steps: th1, .. },
                SpineNode::Stopped { block_id: 14, .. },
                SpineNode::ThinkingChain { steps: th2, .. },
                SpineNode::TurnError { block_id: 17, .. },
                SpineNode::Approval { decision: Some(_), .. },
                SpineNode::Milestone(schema_err),
                SpineNode::Tool(after_err),
            ] if c1.len() == 2
                && err_cmd.status == ToolRunStatus::Error
                && e1.len() == 2
                && f1.len() == 2
                && board_write.kind == ManagerToolKind::BoardWrite
                && draft.draft_id == Some(5)
                && th1.len() == 2
                && th2.len() == 2
                && schema_err.kind == ManagerToolKind::Schema
                && schema_err.status == ToolRunStatus::Error
                && after_err.kind == CollapsibleToolKind::FileRead
        ));
        Ok(())
    }

    #[test]
    fn honest_thinking_durations_require_measured_steps_and_format_subsecond_and_rounded() {
        let unmeasured = vec![
            turn_thinking(1, 0, "First", false),
            turn_thinking(1, 1, "Second", false),
            turn_thinking(1, 2, "Third", false),
        ];
        assert_eq!(total_measured_thinking_ms(&unmeasured), None);
        assert_eq!(
            format_thinking_chain_title(&unmeasured),
            "Thought · 3 steps"
        );

        let partial = vec![
            measured_thinking(
                ThinkingStableId::Tool(ToolStableId::Call(String::from("t1"))),
                "Measured",
                false,
                4_000,
            ),
            turn_thinking(1, 0, "Unmeasured persisted block", false),
        ];
        assert_eq!(total_measured_thinking_ms(&partial), None);
        assert_eq!(format_thinking_chain_title(&partial), "Thought · 2 steps");

        let subsecond = vec![
            measured_thinking(
                ThinkingStableId::Tool(ToolStableId::Call(String::from("t1"))),
                "Quick 1",
                false,
                200,
            ),
            measured_thinking(
                ThinkingStableId::Tool(ToolStableId::Call(String::from("t2"))),
                "Quick 2",
                false,
                250,
            ),
        ];
        assert_eq!(total_measured_thinking_ms(&subsecond), Some(450));
        assert_eq!(
            format_thinking_chain_title(&subsecond),
            "Thought for <1s · 2 steps"
        );

        let rounded = vec![
            measured_thinking(
                ThinkingStableId::Tool(ToolStableId::Call(String::from("t1"))),
                "Step 1",
                false,
                10_400,
            ),
            measured_thinking(
                ThinkingStableId::Tool(ToolStableId::Call(String::from("t2"))),
                "Step 2",
                false,
                27_300,
            ),
        ];
        assert_eq!(total_measured_thinking_ms(&rounded), Some(37_700));
        assert_eq!(
            format_thinking_chain_title(&rounded),
            "Thought for 38s · 2 steps"
        );

        let live = vec![
            turn_thinking(2, 0, "First", false),
            turn_thinking(2, 1, "Second", false),
            turn_thinking(2, 2, "\n  Inspecting edge cases\nMore detail", true),
        ];
        assert_eq!(format_thinking_chain_title(&live), "Thinking · 3 steps");
        assert_eq!(
            thinking_chain_live_preview(&live).as_deref(),
            Some("Inspecting edge cases")
        );
    }

    #[test]
    fn standalone_open_state_survives_error_milestone_and_chain_promotion()
    -> Result<(), &'static str> {
        let mut expanded = HashSet::new();

        let running_tool = sample_tool(
            -1,
            ManagerToolKind::Command,
            "cargo test",
            "cargo test",
            ToolRunStatus::Running,
            None,
        );
        let stable_id = running_tool.stable_id();
        let tool_item_key = ExpandKey::Tool(stable_id.clone());
        let tool_chain_key = ExpandKey::Chain(ChainStableId::Tool(stable_id.clone()));

        toggle_standalone_expand_set(&mut expanded, &tool_item_key, &tool_chain_key);
        assert!(expanded.contains(&tool_item_key));
        assert!(expanded.contains(&tool_chain_key));

        let failed_nodes = group_trace_entries(vec![raw_tool(sample_tool(
            42,
            ManagerToolKind::Command,
            "cargo test",
            "cargo test",
            ToolRunStatus::Error,
            Some("exit 1"),
        ))]);
        let [SpineNode::Milestone(failed_tool)] = failed_nodes.as_slice() else {
            return Err("expected failed tool to become milestone");
        };
        let mut failed_same_call = failed_tool.clone();
        failed_same_call.call_id = running_tool.call_id.clone();
        assert!(expanded.contains(&ExpandKey::Tool(failed_same_call.stable_id())));

        let mut persisted_first = done_tool(42, ManagerToolKind::Command, "cargo test");
        persisted_first.call_id = running_tool.call_id;
        let promoted_nodes = group_trace_entries(vec![
            raw_tool(persisted_first),
            raw_tool(done_tool(43, ManagerToolKind::Command, "cargo clippy")),
        ]);
        let [SpineNode::ToolChain { id, tools }] = promoted_nodes.as_slice() else {
            return Err("expected tool chain after second tool");
        };
        assert!(expanded.contains(&ExpandKey::Chain(ChainStableId::Tool(id.clone()))));
        assert!(expanded.contains(&ExpandKey::Tool(tools[0].stable_id())));

        let mut thinking_expanded = HashSet::new();
        let first_thought_id = ThinkingStableId::TurnSlot {
            turn_anchor: 7,
            ordinal: 0,
        };
        let thought_item_key = ExpandKey::ThinkingStep(first_thought_id.clone());
        let thought_chain_key = ExpandKey::Chain(ChainStableId::Thinking(first_thought_id.clone()));

        toggle_standalone_expand_set(
            &mut thinking_expanded,
            &thought_item_key,
            &thought_chain_key,
        );
        assert!(thinking_expanded.contains(&thought_item_key));
        assert!(thinking_expanded.contains(&thought_chain_key));

        let promoted_thoughts = group_trace_entries(vec![
            RawTraceEntry::Thinking(turn_thinking(7, 0, "Step 1", false)),
            RawTraceEntry::Thinking(turn_thinking(7, 1, "Step 2", true)),
        ]);
        let [
            SpineNode::ThinkingChain {
                id: chain_id,
                steps,
            },
        ] = promoted_thoughts.as_slice()
        else {
            return Err("expected thinking chain after second thought");
        };
        assert!(
            thinking_expanded
                .contains(&ExpandKey::Chain(ChainStableId::Thinking(chain_id.clone())))
        );
        assert!(thinking_expanded.contains(&ExpandKey::ThinkingStep(steps[0].id.clone())));

        let promoted_activity = group_trace_entries(vec![
            RawTraceEntry::Thinking(turn_thinking(7, 0, "Step 1", false)),
            raw_tool(done_tool(50, ManagerToolKind::FileRead, "a.rs")),
            RawTraceEntry::Thinking(turn_thinking(7, 1, "Step 2", false)),
        ]);
        let [
            SpineNode::ActivityChain {
                id: activity_id,
                items,
            },
        ] = promoted_activity.as_slice()
        else {
            return Err("expected activity chain for interleaved thought-tool-thought");
        };
        assert!(thinking_expanded.contains(&ExpandKey::Chain(activity_id.clone())));
        assert!(matches!(
            &items[0],
            QuietStep::Thinking(step)
                if thinking_expanded.contains(&ExpandKey::ThinkingStep(step.id.clone()))
        ));
        Ok(())
    }

    #[test]
    fn spine_node_quiet_classification_matches_collapsible_nodes_only() {
        let step = turn_thinking(1, 0, "Check layout", false);
        let tool = crate::manager::chain_summary::CollapsibleTool {
            kind: CollapsibleToolKind::FileRead,
            tool: done_tool(1, ManagerToolKind::FileRead, "spine.rs"),
        };
        let quiet_nodes = [
            SpineNode::Thinking(step.clone()),
            SpineNode::ThinkingChain {
                id: step.id.clone(),
                steps: vec![step.clone()],
            },
            SpineNode::Tool(tool.clone()),
            SpineNode::ToolChain {
                id: tool.stable_id(),
                tools: vec![tool.clone()],
            },
            SpineNode::ActivityChain {
                id: ChainStableId::Thinking(step.id.clone()),
                items: vec![QuietStep::Thinking(step), QuietStep::Tool(tool)],
            },
        ];
        for node in &quiet_nodes {
            assert!(node.is_quiet());
        }

        let boundary_nodes = [
            SpineNode::Milestone(done_tool(2, ManagerToolKind::BoardWrite, "Updated #252")),
            SpineNode::ErrorGroup {
                id: ToolStableId::Block(10),
                tools: vec![
                    sample_tool(
                        10,
                        ManagerToolKind::FileRead,
                        "Read a.rs",
                        "a.rs",
                        ToolRunStatus::Error,
                        Some("not found"),
                    ),
                    sample_tool(
                        11,
                        ManagerToolKind::FileRead,
                        "Read b.rs",
                        "b.rs",
                        ToolRunStatus::Error,
                        Some("not found"),
                    ),
                ],
            },
            SpineNode::Approval {
                target: String::from("git push"),
                reason: String::from("Push"),
                decision: None,
            },
            SpineNode::Stopped {
                block_id: 3,
                detail: None,
            },
            SpineNode::TurnError {
                block_id: 4,
                message: String::from("Timeout"),
            },
        ];
        for node in &boundary_nodes {
            assert!(!node.is_quiet());
        }
    }

    #[test]
    fn consecutive_failed_tools_collapse_into_error_groups_while_single_errors_stay_milestones()
    -> Result<(), &'static str> {
        let err_tool = |block_id: i64, kind: ManagerToolKind, label: &str| {
            raw_tool(sample_tool(
                block_id,
                kind,
                label,
                label,
                ToolRunStatus::Error,
                Some("failed"),
            ))
        };

        let entries = vec![
            raw_tool(done_tool(1, ManagerToolKind::FileRead, "a.rs")),
            raw_tool(done_tool(2, ManagerToolKind::FileRead, "b.rs")),
            err_tool(3, ManagerToolKind::BoardRead, "Git status (sub-a)"),
            err_tool(4, ManagerToolKind::BoardRead, "Git status (sub-b)"),
            err_tool(5, ManagerToolKind::BoardRead, "Git status (sub-c)"),
            raw_tool(done_tool(6, ManagerToolKind::FileRead, "c.rs")),
            err_tool(7, ManagerToolKind::Command, "cargo test"),
            raw_tool(done_tool(8, ManagerToolKind::BoardWrite, "Updated #1")),
            err_tool(9, ManagerToolKind::FileRead, "Read x.nix"),
            err_tool(10, ManagerToolKind::Search, "Glob *.nix in crates"),
            RawTraceEntry::Stopped {
                block_id: 11,
                detail: None,
            },
            err_tool(12, ManagerToolKind::Edit, "Edited foo.rs"),
            err_tool(13, ManagerToolKind::Edit, "Edited bar.rs"),
        ];

        let nodes = group_trace_entries(entries);
        assert!(matches!(
            nodes.as_slice(),
            [
                SpineNode::ToolChain { tools: quiet1, .. },
                SpineNode::ErrorGroup { id: err_id1, tools: errs1 },
                SpineNode::Tool(quiet2),
                SpineNode::Milestone(single_err),
                SpineNode::Milestone(board_write),
                SpineNode::ErrorGroup { id: err_id2, tools: errs2 },
                SpineNode::Stopped { block_id: 11, .. },
                SpineNode::ErrorGroup { id: err_id3, tools: errs3 },
            ] if quiet1.len() == 2
                && *err_id1 == ToolStableId::Call(String::from("call-3"))
                && errs1.len() == 3
                && quiet2.kind == CollapsibleToolKind::FileRead
                && single_err.status == ToolRunStatus::Error
                && single_err.block_id == 7
                && board_write.kind == ManagerToolKind::BoardWrite
                && *err_id2 == ToolStableId::Call(String::from("call-9"))
                && errs2.len() == 2
                && *err_id3 == ToolStableId::Call(String::from("call-12"))
                && errs3.len() == 2
        ));
        Ok(())
    }

    #[test]
    fn thinking_headers_absorb_inline_working_only_during_inter_step_gaps() {
        let working = InlineWorkingStatus {
            label: String::from("Working\u{2026}"),
            detail: None,
            progress_bps: None,
        };
        let working_with_detail = InlineWorkingStatus {
            label: String::from("Compacting conversation\u{2026}"),
            detail: Some(String::from("summarizing session")),
            progress_bps: Some(4_000),
        };

        assert_eq!(
            resolve_thinking_step_header(
                Some("Inspecting spine rows"),
                false,
                Some(4_000),
                Some(&working),
            ),
            ThinkingHeaderPresentation {
                title: String::from("Thought \u{00b7} Working\u{2026}"),
                live_preview: Some(ThinkingTrailingPreview::Thought(String::from(
                    "Inspecting spine rows",
                ))),
                duration_label: None,
                active: true,
            }
        );

        assert_eq!(
            resolve_thinking_step_header(
                Some("Inspecting spine rows"),
                false,
                Some(4_000),
                Some(&working_with_detail),
            ),
            ThinkingHeaderPresentation {
                title: String::from("Thought \u{00b7} Compacting conversation\u{2026}"),
                live_preview: Some(ThinkingTrailingPreview::Thought(String::from(
                    "Inspecting spine rows",
                ))),
                duration_label: None,
                active: true,
            }
        );

        assert_eq!(
            resolve_thinking_step_header(None, false, None, Some(&working_with_detail)),
            ThinkingHeaderPresentation {
                title: String::from("Thought \u{00b7} Compacting conversation\u{2026}"),
                live_preview: Some(ThinkingTrailingPreview::Detail(String::from(
                    "summarizing session",
                ))),
                duration_label: None,
                active: true,
            }
        );

        assert_eq!(
            resolve_thinking_step_header(None, false, None, Some(&working)),
            ThinkingHeaderPresentation {
                title: String::from("Thought \u{00b7} Working\u{2026}"),
                live_preview: None,
                duration_label: None,
                active: true,
            }
        );

        assert_eq!(
            resolve_thinking_step_header(
                Some("Inspecting spine rows"),
                true,
                None,
                Some(&working_with_detail),
            ),
            ThinkingHeaderPresentation {
                title: String::from("Thinking\u{2026}"),
                live_preview: Some(ThinkingTrailingPreview::Thought(String::from(
                    "Inspecting spine rows",
                ))),
                duration_label: None,
                active: true,
            }
        );

        assert_eq!(
            resolve_thinking_step_header(Some("Inspecting spine rows"), false, Some(4_000), None),
            ThinkingHeaderPresentation {
                title: String::from("Inspecting spine rows"),
                live_preview: None,
                duration_label: Some(String::from("4s")),
                active: false,
            }
        );

        assert_eq!(
            resolve_thinking_chain_header(
                "Thought \u{00b7} 3 steps",
                false,
                None,
                Some(&working_with_detail),
            ),
            ThinkingHeaderPresentation {
                title: String::from(
                    "Thought \u{00b7} 3 steps \u{00b7} Compacting conversation\u{2026}"
                ),
                live_preview: Some(ThinkingTrailingPreview::Detail(String::from(
                    "summarizing session",
                ))),
                duration_label: None,
                active: true,
            }
        );

        assert_eq!(
            resolve_thinking_chain_header(
                "Thinking \u{00b7} 3 steps",
                true,
                Some("Comparing shimmer bands"),
                Some(&working_with_detail),
            ),
            ThinkingHeaderPresentation {
                title: String::from("Thinking \u{00b7} 3 steps"),
                live_preview: Some(ThinkingTrailingPreview::Thought(String::from(
                    "Comparing shimmer bands",
                ))),
                duration_label: None,
                active: true,
            }
        );

        assert_eq!(
            resolve_thinking_chain_header("Thought \u{00b7} 3 steps", false, None, None),
            ThinkingHeaderPresentation {
                title: String::from("Thought \u{00b7} 3 steps"),
                live_preview: None,
                duration_label: None,
                active: false,
            }
        );
    }

    #[test]
    fn thinking_step_row_uses_single_shimmer_sweep_across_verb_and_preview() {
        let (mode, segments, tooltip) =
            thinking_step_shimmer_parts(None, true, Some("Checking concurrency deadlock"));
        let layout =
            build_shimmer_line_layout(segments, mode, DEFAULT_SHIMMER_LINE_CONTAINER_CLASS);
        assert_single_active_shimmer_sweep(&layout, ShimmerMode::Calm);
        assert_eq!(tooltip, "Checking concurrency deadlock");
        assert_eq!(layout.segments.len(), 2);
        assert_eq!(layout.segments[0].text, "Thinking");
        assert_eq!(layout.segments[0].class, "text-[12px] font-semibold");
        assert_eq!(layout.segments[1].text, "Checking concurrency deadlock");
        assert_eq!(layout.segments[1].class, "text-[12.5px] font-medium");

        let (idle_mode, idle_segments, _) =
            thinking_step_shimmer_parts(None, false, Some("Checked concurrency deadlock"));
        let idle_layout = build_shimmer_line_layout(
            idle_segments,
            idle_mode,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_idle_shimmer_layout(&idle_layout);
        assert_eq!(idle_layout.segments.len(), 2);
        assert_eq!(idle_layout.segments[0].text, "Thought");
        assert!(idle_layout.segments[0].class.contains("text-text-muted"));
        assert_eq!(idle_layout.segments[1].text, "Checked concurrency deadlock");
        assert!(idle_layout.segments[1].class.contains("text-text"));

        let (empty_mode, empty_segments, empty_tooltip) =
            thinking_step_shimmer_parts(None, true, None);
        let empty_layout = build_shimmer_line_layout(
            empty_segments,
            empty_mode,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_single_active_shimmer_sweep(&empty_layout, ShimmerMode::Calm);
        assert_eq!(empty_layout.segments.len(), 1);
        assert_eq!(empty_layout.segments[0].text, "Thinking\u{2026}");
        assert_eq!(empty_tooltip, "Thinking\u{2026}");

        let (numbered_mode, numbered_segments, _) =
            thinking_step_shimmer_parts(Some(2), true, Some("Inspecting lock graph"));
        let numbered_layout = build_shimmer_line_layout(
            numbered_segments,
            numbered_mode,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_single_active_shimmer_sweep(&numbered_layout, ShimmerMode::Calm);
        assert_eq!(numbered_layout.segments.len(), 1);
        assert_eq!(numbered_layout.segments[0].text, "Inspecting lock graph");
    }

    #[test]
    fn thinking_headers_merge_title_and_preview_into_single_shimmer_line() {
        let active = resolve_thinking_chain_header(
            "Thinking \u{00b7} 3 steps",
            true,
            Some("Comparing shimmer bands"),
            None,
        );
        let (mode, segments, tooltip) = thinking_header_shimmer_parts(&active, true);
        let layout =
            build_shimmer_line_layout(segments, mode, DEFAULT_SHIMMER_LINE_CONTAINER_CLASS);
        assert_single_active_shimmer_sweep(&layout, ShimmerMode::Calm);
        assert_eq!(tooltip, "Comparing shimmer bands");
        assert_eq!(layout.segments.len(), 2);
        assert_eq!(layout.segments[0].text, "Thinking \u{00b7} 3 steps");
        assert_eq!(layout.segments[1].text, "Comparing shimmer bands");

        let idle = resolve_thinking_step_header(Some("Checked layout"), false, Some(2_000), None);
        let (idle_mode, idle_segments, idle_tooltip) = thinking_header_shimmer_parts(&idle, false);
        let idle_layout = build_shimmer_line_layout(
            idle_segments,
            idle_mode,
            DEFAULT_SHIMMER_LINE_CONTAINER_CLASS,
        );
        assert_idle_shimmer_layout(&idle_layout);
        assert_eq!(idle_tooltip, "Checked layout");
        assert_eq!(idle_layout.segments.len(), 1);
        assert!(
            idle_layout.segments[0]
                .class
                .contains("group-hover/thinking:text-text-strong")
        );
    }
}
