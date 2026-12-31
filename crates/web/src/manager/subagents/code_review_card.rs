// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{IconCheckCheck, IconChevronRight, IconShield, IconStop};
use crate::manager::tool_view::{
    ExpandKey, aria_expanded_str, is_expanded, spine_item_class, toggle_expand,
};
use crate::shimmer::ShimmerMode;
use crate::styles::RimTone;

use super::code_review_model::{
    CodeReviewAggregateStatus, CodeReviewGroupSummary, CodeReviewToolSeed, LensVisualState,
    build_code_review_group_summary, format_findings_count,
};
use super::code_review_rows::{
    LensRow, PILL_BASE, PILL_DANGER, PILL_INFO, PILL_LIVE, PILL_NEUTRAL, SkippedLensesFooter,
};
use super::{SubagentSpineContext, resolve_subagent_harness_name};

const CARD_SHELL_CLASS: &str = "bs-rim-card !rounded-[11px] !bg-surface/70 shadow-[inset_0_0_0_1px_var(--border-strong),inset_0_1px_0_0_var(--specular),0_5px_16px_-14px_var(--shade)] min-w-0";
const STOP_ALL_BTN_CLASS: &str = "relative z-[4] h-5 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-[7px] max-md:px-2.5 rounded-[5px] text-[11px] font-[540] leading-none text-text-muted shadow-[inset_0_0_0_1px_var(--border-strong)] inline-flex items-center gap-1 whitespace-nowrap flex-none cursor-pointer transition-colors hover:bg-danger-bg hover:text-danger-text hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default";

fn spine_node_class(tone: RimTone) -> &'static str {
    match tone {
        RimTone::Running | RimTone::Info => {
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] flex-none"
        }
        RimTone::Done => {
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-live-bg text-done shadow-[inset_0_0_0_1px_var(--live-ring)] flex-none"
        }
        RimTone::Failed => {
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none"
        }
        RimTone::Warn | RimTone::Bg | RimTone::Neutral => {
            "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-well text-text-muted shadow-[inset_0_0_0_1px_var(--border)] flex-none"
        }
    }
}

fn pip_class(state: LensVisualState) -> &'static str {
    match state {
        LensVisualState::Running => {
            "relative block w-[11px] h-[3.5px] rounded-full bg-info/35 overflow-hidden flex-none after:content-[''] after:absolute after:inset-0 after:bg-[linear-gradient(90deg,transparent,var(--info),transparent)] motion-safe:after:animate-rail-sweep"
        }
        LensVisualState::Clean => "block w-[11px] h-[3.5px] rounded-full bg-done flex-none",
        LensVisualState::Findings | LensVisualState::Failed => {
            "block w-[11px] h-[3.5px] rounded-full bg-danger-text flex-none"
        }
        LensVisualState::Stopped | LensVisualState::Completed => {
            "block w-[11px] h-[3.5px] rounded-full bg-border-strong flex-none"
        }
    }
}

#[component]
fn ScopeMetaRow(segments: Vec<String>) -> impl IntoView {
    if segments.is_empty() {
        return view! { <span class="hidden"></span> }.into_any();
    }
    let last_idx = segments.len().saturating_sub(1);
    view! {
        <span class="inline-flex items-center gap-1.5 min-w-0 text-[11.5px] text-text-muted whitespace-nowrap max-sm:hidden">
            {segments
                .into_iter()
                .enumerate()
                .map(|(idx, seg)| {
                    let is_path = idx == 0 && (seg.contains('/') || seg.contains('.'));
                    let seg_cls = if is_path {
                        "font-mono truncate min-w-0 max-w-[200px]"
                    } else {
                        "tabular-nums flex-none"
                    };
                    let title = seg.clone();
                    view! {
                        <span class=seg_cls title=title>{seg}</span>
                        {(idx < last_idx).then(|| view! {
                            <span class="text-text-faint flex-none" aria-hidden="true">"\u{00b7}"</span>
                        })}
                    }
                })
                .collect_view()}
        </span>
    }
    .into_any()
}

#[component]
fn ReviewHeaderStatusRight(
    summary: CodeReviewGroupSummary,
    is_stopping_group: Memo<bool>,
    on_stop_group: Callback<i64>,
) -> impl IntoView {
    let group_id = summary.review_group_id;
    let total = summary.lenses.len();
    let done = summary.done_count;
    let running = summary.running_count;
    let pips_aria = format!("{done} of {total} lenses complete");
    let lens_states: Vec<LensVisualState> = summary
        .lenses
        .iter()
        .map(|lens| lens.visual_state)
        .collect();

    match summary.aggregate {
        CodeReviewAggregateStatus::Running => view! {
            <span class="inline-flex items-center gap-[2.5px] px-0.5 max-sm:hidden" role="img" aria-label=pips_aria>
                {lens_states
                    .into_iter()
                    .map(|state| view! { <span class=pip_class(state)></span> })
                    .collect_view()}
            </span>
            <span class=format!("{PILL_BASE} {PILL_INFO}")>
                {format!("{done} / {total} lenses")}
            </span>
            {(running > 0).then(|| view! {
                <button
                    type="button"
                    class=STOP_ALL_BTN_CLASS
                    disabled=move || is_stopping_group.get()
                    aria-label="Stop all running review lenses"
                    on:click=move |event| {
                        event.stop_propagation();
                        on_stop_group.run(group_id);
                    }
                >
                    <IconStop class="!w-2.5 !h-2.5 fill-current flex-none" />
                    <span class=move || if is_stopping_group.get() { ShimmerMode::Live.text_class() } else { "" }>
                        {move || if is_stopping_group.get() { "Stopping\u{2026}" } else { "Stop all" }}
                    </span>
                </button>
            })}
        }
        .into_any(),
        CodeReviewAggregateStatus::Clean => view! {
            <span class=format!("{PILL_BASE} {PILL_LIVE}")>
                <IconCheckCheck class="!w-3 !h-3 flex-none" />
                <span>"All clean"</span>
            </span>
        }
        .into_any(),
        CodeReviewAggregateStatus::Findings { total_findings } => view! {
            <span class=format!("{PILL_BASE} {PILL_DANGER}")>
                {format_findings_count(total_findings)}
            </span>
        }
        .into_any(),
        CodeReviewAggregateStatus::Failed {
            failed_count,
            total_findings,
        } => view! {
            {(total_findings > 0).then(|| view! {
                <span class=format!("{PILL_BASE} {PILL_DANGER}")>
                    {format_findings_count(total_findings)}
                </span>
            })}
            <span class=format!("{PILL_BASE} {PILL_DANGER}")>
                {format!("{failed_count} failed")}
            </span>
        }
        .into_any(),
        CodeReviewAggregateStatus::Stopped => view! {
            <span class=format!("{PILL_BASE} {PILL_NEUTRAL}")>"Stopped"</span>
        }
        .into_any(),
        CodeReviewAggregateStatus::Completed => view! {
            <span class=format!("{PILL_BASE} {PILL_NEUTRAL}")>
                {format!("{done} / {total} complete")}
            </span>
        }
        .into_any(),
    }
}

fn render_launching_review_card(
    seed: &CodeReviewToolSeed,
    is_running_tool: bool,
    has_next: Signal<bool>,
) -> AnyView {
    let mut scope_segments = Vec::new();
    if !seed.workspace_subdir.is_empty() {
        scope_segments.push(seed.workspace_subdir.clone());
    }
    if let Some(base_ref) = seed.base_ref.as_ref() {
        scope_segments.push(base_ref.clone());
    }
    let is_rereview = seed.is_rereview;
    let tone = if is_running_tool {
        RimTone::Running
    } else {
        RimTone::Neutral
    };
    let status_text = if is_running_tool {
        "Launching lenses\u{2026}"
    } else {
        "Review started"
    };

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span class=spine_node_class(tone) aria-hidden="true">
                <IconShield class="!w-3.5 !h-3.5" />
            </span>
            <div
                class=CARD_SHELL_CLASS
                data-tone=tone.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <div class="min-h-[38px] max-md:min-h-[44px] px-[11px] py-[7px] flex items-center gap-2 min-w-0">
                    <div class="flex items-center gap-2 min-w-0 flex-1">
                        <span class="font-display text-[13px] font-[620] tracking-[-0.012em] text-text-strong whitespace-nowrap">
                            "Code Review"
                        </span>
                        {is_rereview.then(|| view! {
                            <span class="h-[18px] px-[5.5px] rounded-[4.5px] bg-review-bg text-review shadow-[inset_0_0_0_1px_var(--review-ring)] text-[10.5px] font-semibold inline-flex items-center whitespace-nowrap flex-none">
                                "Re-review"
                            </span>
                        })}
                        <ScopeMetaRow segments=scope_segments />
                    </div>
                    <span class=if is_running_tool {
                        "bs-shimmer-live text-[11.5px] whitespace-nowrap flex-none"
                    } else {
                        "text-[11.5px] text-text-muted whitespace-nowrap flex-none"
                    }>
                        {status_text}
                    </span>
                </div>
            </div>
        </div>
    }
    .into_any()
}

fn render_group_review_card(
    summary: CodeReviewGroupSummary,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    ctx: SubagentSpineContext,
) -> AnyView {
    let group_id = summary.review_group_id;
    let tone = summary.tone;
    let default_open = summary.default_open;
    let is_rereview = summary.is_rereview;
    let scope_segments = summary.scope_segments();
    let skipped_lenses = summary.skipped_lenses.clone();
    let lenses = summary.lenses.clone();
    let fold_key = StoredValue::new(ExpandKey::CodeReview(group_id));
    let is_open = Memo::new(move |_| {
        let toggled = fold_key.with_value(|key| is_expanded(expanded, key));
        default_open ^ toggled
    });
    let is_stopping_group = Memo::new(move |_| {
        ctx.stopping_review_groups
            .with(|set| set.contains(&group_id))
    });

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span class=spine_node_class(tone) aria-hidden="true">
                <IconShield class="!w-3.5 !h-3.5" />
            </span>
            <div
                class=CARD_SHELL_CLASS
                data-tone=tone.as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <div class="relative min-h-[38px] max-md:min-h-[44px] px-[11px] py-[7px] flex max-[420px]:flex-wrap items-center gap-2 max-[420px]:gap-y-1.5 min-w-0 hover:bg-hover/60 transition-colors">
                    <div class="flex items-center gap-2 min-w-0 flex-1">
                        <button
                            type="button"
                            aria-expanded=move || aria_expanded_str(is_open.get())
                            class="font-display text-[13px] font-[620] tracking-[-0.012em] text-text-strong whitespace-nowrap flex-none cursor-pointer text-left after:content-[''] after:absolute after:inset-0 focus-visible:outline-none focus-visible:after:outline-2 focus-visible:after:outline-focus focus-visible:after:outline-offset-[-3px] focus-visible:after:rounded-[11px]"
                            on:click=move |_| fold_key.with_value(|key| toggle_expand(expanded, key))
                        >
                            "Code Review"
                        </button>
                        {is_rereview.then(|| view! {
                            <span class="h-[18px] px-[5.5px] rounded-[4.5px] bg-review-bg text-review shadow-[inset_0_0_0_1px_var(--review-ring)] text-[10.5px] font-semibold inline-flex items-center whitespace-nowrap flex-none">
                                "Re-review"
                            </span>
                        })}
                        <ScopeMetaRow segments=scope_segments />
                    </div>
                    <div class="inline-flex items-center gap-1.5 flex-none max-[420px]:ml-auto">
                        <ReviewHeaderStatusRight
                            summary=summary
                            is_stopping_group=is_stopping_group
                            on_stop_group=ctx.on_stop_review_group
                        />
                        <span
                            class=move || {
                                if is_open.get() {
                                    "inline-flex flex-none text-text-muted rotate-90 transition-transform duration-150"
                                } else {
                                    "inline-flex flex-none text-text-muted transition-transform duration-150"
                                }
                            }
                            aria-hidden="true"
                        >
                            <IconChevronRight class="!w-3 !h-3" />
                        </span>
                    </div>
                </div>
                <Show when=move || is_open.get()>
                    <div class="border-t border-border p-[5px] flex flex-col gap-[5px] min-w-0">
                        <div class="rounded-[7px] bg-well shadow-[inset_0_0_0_1px_var(--border)] overflow-hidden divide-y divide-border/60 min-w-0">
                            {lenses
                                .clone()
                                .into_iter()
                                .map(|lens| {
                                    view! {
                                        <LensRow
                                            lens=lens
                                            stopping_ids=ctx.stopping_ids
                                            on_inspect=ctx.on_inspect
                                            on_stop=ctx.on_stop
                                        />
                                    }
                                })
                                .collect_view()}
                        </div>
                        <SkippedLensesFooter
                            group_id=group_id
                            skipped=skipped_lenses.clone()
                            expanded=expanded
                        />
                    </div>
                </Show>
            </div>
        </div>
    }
    .into_any()
}

#[component]
pub fn CodeReviewSpineCard(
    seed: CodeReviewToolSeed,
    is_running_tool: bool,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    ctx: SubagentSpineContext,
) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let seed = StoredValue::new(seed);
    let group_summary = Memo::new(move |_| {
        let group_id = seed.with_value(|item| item.review_group_id)?;
        ctx.subagents.with(|list| {
            build_code_review_group_summary(list, group_id, &|hid| {
                resolve_subagent_harness_name(consent, hid)
            })
        })
    });

    view! {
        {move || {
            if let Some(summary) = group_summary.get() {
                render_group_review_card(summary, has_next, expanded, ctx)
            } else {
                seed.with_value(|item| render_launching_review_card(item, is_running_tool, has_next))
            }
        }}
    }
}
