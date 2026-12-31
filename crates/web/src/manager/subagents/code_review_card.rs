// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{IconCheckCheck, IconChevronRight, IconShield, IconStop};
use crate::manager::tool_view::{ExpandKey, aria_expanded_str, spine_item_class};
use crate::shimmer::ShimmerMode;
use crate::styles::RimTone;

use super::code_review_model::{
    CodeReviewAggregateStatus, CodeReviewGroupSummary, CodeReviewLensRowState, CodeReviewToolSeed,
    LensVisualState, ReviewLensRowKey, build_code_review_group_summary, format_findings_count,
    is_code_review_card_open, set_code_review_card_open,
};
use super::code_review_rows::{
    LensRow, PILL_BASE, PILL_DANGER, PILL_INFO, PILL_LIVE, PILL_NEUTRAL, SkippedLensesFooter,
};
use super::{SubagentSpineContext, resolve_subagent_harness_name};

const CARD_SHELL_CLASS: &str = "bs-rim-card !rounded-[11px] !bg-surface/70 shadow-[inset_0_0_0_1px_var(--border-strong),inset_0_1px_0_0_var(--specular),0_5px_16px_-14px_var(--shade)] min-w-0";
const STOP_ALL_BTN_CLASS: &str = "relative z-[4] h-5 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-[7px] max-md:px-2.5 rounded-[5px] text-[11px] font-[540] leading-none text-text-muted shadow-[inset_0_0_0_1px_var(--border-strong)] inline-flex items-center gap-1 whitespace-nowrap flex-none cursor-pointer transition-colors hover:bg-danger-bg hover:text-danger-text hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default";

#[derive(Debug, Clone, PartialEq, Eq)]
struct ReviewHeaderStatusState {
    review_group_id: i64,
    aggregate: CodeReviewAggregateStatus,
    done_count: usize,
    total_count: usize,
    running_count: usize,
    lens_states: Vec<LensVisualState>,
}

impl ReviewHeaderStatusState {
    fn from_summary(summary: &CodeReviewGroupSummary) -> Self {
        Self {
            review_group_id: summary.review_group_id,
            aggregate: summary.aggregate,
            done_count: summary.done_count,
            total_count: summary.lenses.len(),
            running_count: summary.running_count,
            lens_states: summary
                .lenses
                .iter()
                .map(|lens| lens.visual_state)
                .collect(),
        }
    }
}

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
fn ScopeMetaRow(segments: Signal<Vec<String>>) -> impl IntoView {
    view! {
        {move || {
            let list = segments.get();
            if list.is_empty() {
                return view! { <span class="hidden"></span> }.into_any();
            }
            let last_idx = list.len().saturating_sub(1);
            view! {
                <span class="inline-flex items-center gap-1.5 min-w-0 text-[11.5px] text-text-muted whitespace-nowrap max-sm:hidden">
                    {list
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
        }}
    }
}

#[component]
fn ReviewHeaderStatusRight(
    status: Memo<Option<ReviewHeaderStatusState>>,
    is_stopping_group: Memo<bool>,
    on_stop_group: Callback<i64>,
) -> impl IntoView {
    let show_stop_all = Memo::new(move |_| {
        status.with(|item| {
            item.as_ref().is_some_and(|s| {
                s.aggregate == CodeReviewAggregateStatus::Running && s.running_count > 0
            })
        })
    });
    let group_id =
        Memo::new(move |_| status.with(|item| item.as_ref().map_or(0_i64, |s| s.review_group_id)));

    view! {
        {move || {
            let Some(state) = status.get() else {
                return view! { <span class="hidden"></span> }.into_any();
            };
            let done = state.done_count;
            let total = state.total_count;
            match state.aggregate {
                CodeReviewAggregateStatus::Running => {
                    let pips_aria = format!("{done} of {total} lenses complete");
                    view! {
                        <span class="inline-flex items-center gap-[2.5px] px-0.5 max-sm:hidden" role="img" aria-label=pips_aria>
                            {state
                                .lens_states
                                .into_iter()
                                .map(|lens_state| view! { <span class=pip_class(lens_state)></span> })
                                .collect_view()}
                        </span>
                        <span class=format!("{PILL_BASE} {PILL_INFO}")>
                            {format!("{done} / {total} lenses")}
                        </span>
                    }
                    .into_any()
                }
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
        }}
        <Show when=move || show_stop_all.get()>
            <button
                type="button"
                class=STOP_ALL_BTN_CLASS
                disabled=move || is_stopping_group.get()
                aria-label="Stop all running review lenses"
                on:click=move |event| {
                    event.stop_propagation();
                    on_stop_group.run(group_id.get_untracked());
                }
            >
                <IconStop class="!w-2.5 !h-2.5 fill-current flex-none" />
                <span class=move || if is_stopping_group.get() { ShimmerMode::Live.text_class() } else { "" }>
                    {move || if is_stopping_group.get() { "Stopping\u{2026}" } else { "Stop all" }}
                </span>
            </button>
        </Show>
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
    let scope_signal = Signal::stored(scope_segments);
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
                <div class="min-h-[38px] max-md:min-h-[44px] [@media(pointer:coarse)]:min-h-[44px] px-[11px] py-[7px] flex items-center gap-2 min-w-0">
                    <div class="flex items-center gap-2 min-w-0 flex-1">
                        <span class="font-display text-[13px] font-[620] tracking-[-0.012em] text-text-strong whitespace-nowrap">
                            "Code Review"
                        </span>
                        {is_rereview.then(|| view! {
                            <span class="h-[18px] px-[5.5px] rounded-[4.5px] bg-review-bg text-review shadow-[inset_0_0_0_1px_var(--review-ring)] text-[10.5px] font-semibold inline-flex items-center whitespace-nowrap flex-none">
                                "Re-review"
                            </span>
                        })}
                        <ScopeMetaRow segments=scope_signal />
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

#[component]
fn GroupReviewCard(
    group_summary: Memo<Option<CodeReviewGroupSummary>>,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    ctx: SubagentSpineContext,
) -> impl IntoView {
    let group_id = Memo::new(move |_| {
        group_summary.with(|item| item.as_ref().map_or(0_i64, |g| g.review_group_id))
    });
    let tone = Memo::new(move |_| {
        group_summary.with(|item| item.as_ref().map_or(RimTone::Neutral, |g| g.tone))
    });
    let is_rereview =
        Memo::new(move |_| group_summary.with(|item| item.as_ref().is_some_and(|g| g.is_rereview)));
    let default_open = Memo::new(move |_| {
        group_summary.with(|item| item.as_ref().is_some_and(|g| g.default_open))
    });
    let is_open = Memo::new(move |_| {
        let gid = group_id.get();
        let def = default_open.get();
        expanded.with(|set| is_code_review_card_open(set, gid, def))
    });
    let is_stopping_group = Memo::new(move |_| {
        let gid = group_id.get();
        ctx.stopping_review_groups.with(|set| set.contains(&gid))
    });
    let scope_segments = Memo::new(move |_| {
        group_summary.with(|item| {
            item.as_ref()
                .map_or_else(Vec::new, CodeReviewGroupSummary::scope_segments)
        })
    });
    let header_status = Memo::new(move |_| {
        group_summary.with(|item| item.as_ref().map(ReviewHeaderStatusState::from_summary))
    });
    let lens_keys = Memo::new(move |_| {
        group_summary.with(|item| {
            item.as_ref().map_or_else(Vec::new, |group| {
                group
                    .lenses
                    .iter()
                    .map(CodeReviewLensRowState::row_key)
                    .collect::<Vec<ReviewLensRowKey>>()
            })
        })
    });
    let skipped_lenses = Memo::new(move |_| {
        group_summary.with(|item| {
            item.as_ref()
                .map_or_else(Vec::new, |group| group.skipped_lenses.clone())
        })
    });

    view! {
        <div class=move || spine_item_class(has_next.get())>
            <span class=move || spine_node_class(tone.get()) aria-hidden="true">
                <IconShield class="!w-3.5 !h-3.5" />
            </span>
            <div
                class=CARD_SHELL_CLASS
                data-tone=move || tone.get().as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
            >
                <div class="relative min-h-[38px] max-md:min-h-[44px] [@media(pointer:coarse)]:min-h-[44px] px-[11px] py-[7px] flex max-[420px]:flex-wrap items-center gap-2 max-[420px]:gap-y-1.5 min-w-0 hover:bg-hover/60 transition-colors">
                    <div class="flex items-center gap-2 min-w-0 flex-1">
                        <button
                            type="button"
                            aria-expanded=move || aria_expanded_str(is_open.get())
                            class="font-display text-[13px] font-[620] tracking-[-0.012em] text-text-strong whitespace-nowrap flex-none cursor-pointer text-left after:content-[''] after:absolute after:inset-0 focus-visible:outline-none focus-visible:after:outline-2 focus-visible:after:outline-focus focus-visible:after:outline-offset-[-3px] focus-visible:after:rounded-[11px]"
                            on:click=move |_| {
                                let gid = group_id.get_untracked();
                                let next_open = !is_open.get_untracked();
                                expanded.update(|set| {
                                    set_code_review_card_open(set, gid, next_open);
                                });
                            }
                        >
                            "Code Review"
                        </button>
                        <Show when=move || is_rereview.get()>
                            <span class="h-[18px] px-[5.5px] rounded-[4.5px] bg-review-bg text-review shadow-[inset_0_0_0_1px_var(--review-ring)] text-[10.5px] font-semibold inline-flex items-center whitespace-nowrap flex-none">
                                "Re-review"
                            </span>
                        </Show>
                        <ScopeMetaRow segments=scope_segments.into() />
                    </div>
                    <div class="inline-flex items-center gap-1.5 flex-none max-[420px]:ml-auto">
                        <ReviewHeaderStatusRight
                            status=header_status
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
                            <For each=move || lens_keys.get() key=|key| key.clone() let:row_key>
                                {
                                    let subagent_id = match &row_key {
                                        ReviewLensRowKey::Subagent(id) => Some(*id),
                                        ReviewLensRowKey::FailedSpawn(_) => None,
                                    };
                                    let lens_row = Memo::new(move |_| {
                                        group_summary.with(|maybe_group| {
                                            maybe_group
                                                .as_ref()?
                                                .lenses
                                                .iter()
                                                .find(|lens| lens.row_key() == row_key)
                                                .cloned()
                                        })
                                    });
                                    view! {
                                        <LensRow
                                            subagent_id=subagent_id
                                            lens=lens_row
                                            stopping_ids=ctx.stopping_ids
                                            on_inspect=ctx.on_inspect
                                            on_stop=ctx.on_stop
                                        />
                                    }
                                }
                            </For>
                        </div>
                        <SkippedLensesFooter
                            group_id=group_id
                            skipped=skipped_lenses
                            expanded=expanded
                        />
                    </div>
                </Show>
            </div>
        </div>
    }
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
        seed.with_value(|item| {
            let group_id = item.review_group_id?;
            ctx.subagents.with(|list| {
                build_code_review_group_summary(list, group_id, &item.failed_spawns, &|hid| {
                    resolve_subagent_harness_name(consent, hid)
                })
            })
        })
    });
    let has_group = Memo::new(move |_| group_summary.with(Option::is_some));

    view! {
        <Show
            when=move || has_group.get()
            fallback=move || {
                seed.with_value(|item| render_launching_review_card(item, is_running_tool, has_next))
            }
        >
            <GroupReviewCard
                group_summary=group_summary
                has_next=has_next
                expanded=expanded
                ctx=ctx
            />
        </Show>
    }
}
