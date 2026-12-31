// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::ManagerSubagentStatus;
use leptos::html;
use leptos::prelude::*;

use crate::icons::{IconCheck, IconChevronRight, IconShield, IconStop};
use crate::manager::subagents::{CodeReviewGroupSummary, CodeReviewLensRowState, LensVisualState};
use crate::manager::time_format::format_elapsed_ms;
use crate::scroll_fade::{install_scroll_fade_observer, sync_scroll_fade_refs};
use crate::shimmer::ShimmerMode;
use crate::styles::{
    PROGRESS_BAR_DETERMINATE, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL, SCROLL_FADE, SCROLL_INNER,
    SCROLL_WELL,
};

const STOP_ALL_CLASS: &str = "h-6 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 px-2 max-md:px-3 rounded-[6px] text-[11.5px] font-[540] text-text-muted shadow-[inset_0_0_0_1px_var(--border-strong)] inline-flex items-center gap-1 whitespace-nowrap flex-none cursor-pointer transition-colors hover:bg-danger-bg hover:text-danger-text hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default";
const LENS_STOP_CLASS: &str = "relative z-[4] h-5 w-5 max-md:min-h-11 max-md:min-w-11 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:min-w-11 rounded-[5px] inline-grid place-items-center text-text-muted cursor-pointer flex-none opacity-0 group-hover/cr:opacity-100 group-focus-within/cr:opacity-100 focus-visible:opacity-100 max-md:opacity-100 [@media(pointer:coarse)]:opacity-100 hover:bg-danger-bg hover:text-danger-text transition-opacity focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default";

fn status_dot_class(state: LensVisualState) -> &'static str {
    match state {
        LensVisualState::Running => {
            "w-[7px] h-[7px] rounded-full bg-transparent shadow-[inset_0_0_0_1.75px_var(--info)] flex-none"
        }
        LensVisualState::Clean => "w-[7px] h-[7px] rounded-full bg-done flex-none",
        LensVisualState::Findings | LensVisualState::Failed => {
            "w-[7px] h-[7px] rounded-full bg-danger-text flex-none"
        }
        LensVisualState::Stopped | LensVisualState::Completed => {
            "w-[7px] h-[7px] rounded-full bg-text-faint flex-none"
        }
    }
}

#[component]
fn TrayLensRow(
    lens: CodeReviewLensRowState,
    now_ms: ReadSignal<i64>,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let subagent_id = lens.subagent_id;
    let is_running = lens.status == ManagerSubagentStatus::Running;
    let is_clean = lens.visual_state == LensVisualState::Clean;
    let is_stopping = Memo::new(move |_| {
        subagent_id.is_some_and(|id| stopping_ids.with(|set| set.contains(&id)))
    });
    let created_at = lens.created_at;
    let finished_at = lens.finished_at;
    let inspect_aria = format!("Inspect {} review lens", lens.full_name);
    let stop_aria = format!("Stop {} review lens", lens.full_name);
    let pill_label = lens.pill_label();
    let summary_cls = if is_running {
        "bs-shimmer-live text-[11.5px] truncate min-w-0 flex-1"
    } else if lens.visual_state == LensVisualState::Failed {
        "text-[11.5px] text-danger-text/90 truncate min-w-0 flex-1"
    } else {
        "text-[11.5px] text-text-muted truncate min-w-0 flex-1"
    };
    let row_cls = if subagent_id.is_some() {
        "group/cr px-2.5 py-2 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 flex items-center gap-2 min-w-0 rounded-[8px] hover:bg-dock-hover transition-colors cursor-pointer"
    } else {
        "group/cr px-2.5 py-2 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 flex items-center gap-2 min-w-0 rounded-[8px]"
    };

    view! {
        <div
            class=row_cls
            on:click=move |_| {
                if let Some(id) = subagent_id {
                    on_inspect.run(id);
                }
            }
        >
            <span class=status_dot_class(lens.visual_state) aria-hidden="true"></span>
            {match subagent_id {
                Some(id) => view! {
                    <button
                        type="button"
                        aria-label=inspect_aria
                        class="min-w-0 flex-1 flex items-center gap-2 text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 rounded-[4px]"
                        on:click=move |event| {
                            event.stop_propagation();
                            on_inspect.run(id);
                        }
                    >
                        <span class="font-display text-[12.4px] font-[580] text-text-strong whitespace-nowrap flex-none">
                            {lens.full_name}
                        </span>
                        <span class="text-[11px] text-text-muted truncate max-w-[140px] max-sm:hidden flex-none">
                            {lens.model_label}
                        </span>
                        <span class=summary_cls>{lens.summary}</span>
                    </button>
                }
                .into_any(),
                None => view! {
                    <div class="min-w-0 flex-1 flex items-center gap-2 text-left">
                        <span class="font-display text-[12.4px] font-[580] text-text-strong whitespace-nowrap flex-none">
                            {lens.full_name}
                        </span>
                        <span class=summary_cls>{lens.summary}</span>
                    </div>
                }
                .into_any(),
            }}
            <div class="inline-flex items-center gap-1.5 flex-none">
                {subagent_id.is_some().then(|| view! {
                    <span class="font-mono text-[11px] text-text-muted tabular-nums whitespace-nowrap max-sm:hidden">
                        {move || format_elapsed_ms(created_at, finished_at, now_ms.get())}
                    </span>
                })}
                {subagent_id.filter(|_| is_running).map(|id| view! {
                    <button
                        type="button"
                        class=LENS_STOP_CLASS
                        disabled=move || is_stopping.get()
                        aria-label=stop_aria
                        title="Stop reviewer"
                        on:click=move |event| {
                            event.stop_propagation();
                            on_stop.run(id);
                        }
                    >
                        <IconStop class="!w-2.5 !h-2.5 fill-current" />
                    </button>
                })}
                <span class="text-[11px] font-medium text-text-muted inline-flex items-center gap-1 whitespace-nowrap">
                    {is_clean.then(|| view! { <IconCheck class="!w-3 !h-3 text-done flex-none" /> })}
                    <span>{pill_label}</span>
                </span>
                {subagent_id.is_some().then(|| view! {
                    <span
                        class="inline-flex flex-none text-text-faint opacity-50 group-hover/cr:opacity-100 transition-opacity"
                        aria-hidden="true"
                    >
                        <IconChevronRight class="!w-3 !h-3" />
                    </span>
                })}
            </div>
        </div>
    }
}

#[component]
fn TrayReviewGroupBlock(
    group: CodeReviewGroupSummary,
    now_ms: ReadSignal<i64>,
    stopping_ids: RwSignal<HashSet<i64>>,
    stopping_review_groups: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
    on_stop_group: Callback<i64>,
) -> impl IntoView {
    let group_id = group.review_group_id;
    let total = group.lenses.len();
    let done = group.done_count;
    let pct = group.progress_pct();
    let scope_line = group.scope_segments().join(" \u{00b7} ");
    let is_stopping_group =
        Memo::new(move |_| stopping_review_groups.with(|set| set.contains(&group_id)));

    view! {
        <div class="flex flex-col min-w-0">
            <div class="px-2.5 py-2 flex items-center gap-2 min-w-0">
                <IconShield class="!w-3.5 !h-3.5 text-info flex-none" />
                <span class="font-display text-[12.5px] font-semibold text-text-strong whitespace-nowrap flex-none">
                    "Code Review"
                </span>
                <span class="font-mono text-[11px] text-info tabular-nums flex-none">
                    {format!("{done}/{total}")}
                </span>
                {(!scope_line.is_empty()).then(|| view! {
                    <span class="text-[11px] font-mono text-text-muted truncate min-w-0 flex-1 max-sm:hidden">
                        {scope_line}
                    </span>
                })}
                <button
                    type="button"
                    class=format!("ml-auto {STOP_ALL_CLASS}")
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
            </div>
            <div
                class=if pct == 0 {
                    format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE} flex-none")
                } else {
                    format!("{PROGRESS_RAIL} {PROGRESS_BAR_DETERMINATE} flex-none")
                }
                style=format!("--progress: {pct}%;")
                aria-hidden="true"
            ></div>
            <div class="p-1.5 flex flex-col gap-0.5 min-w-0">
                {group
                    .lenses
                    .into_iter()
                    .map(|lens| {
                        view! {
                            <TrayLensRow
                                lens=lens
                                now_ms=now_ms
                                stopping_ids=stopping_ids
                                on_inspect=on_inspect
                                on_stop=on_stop
                            />
                        }
                    })
                    .collect_view()}
            </div>
        </div>
    }
}

#[component]
pub fn CodeReviewTrayPanel(
    reviews: Memo<Vec<CodeReviewGroupSummary>>,
    now_ms: ReadSignal<i64>,
    stopping_ids: RwSignal<HashSet<i64>>,
    stopping_review_groups: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
    on_stop_group: Callback<i64>,
) -> impl IntoView {
    let well_ref = NodeRef::<html::Div>::new();
    let scroller_ref = NodeRef::<html::Div>::new();

    install_scroll_fade_observer(well_ref, scroller_ref, move || {
        reviews.track();
    });

    view! {
        <div node_ref=well_ref class=format!("{SCROLL_WELL} flex-[0_1_auto]") data-scroll-fade="false">
            <div
                node_ref=scroller_ref
                class=format!("{SCROLL_INNER} flex-[0_1_auto] divide-y divide-divider")
                data-scroll-inner="true"
                on:scroll=move |_| sync_scroll_fade_refs(well_ref, scroller_ref)
            >
                {move || {
                    reviews
                        .get()
                        .into_iter()
                        .map(|group| {
                            view! {
                                <TrayReviewGroupBlock
                                    group=group
                                    now_ms=now_ms
                                    stopping_ids=stopping_ids
                                    stopping_review_groups=stopping_review_groups
                                    on_inspect=on_inspect
                                    on_stop=on_stop
                                    on_stop_group=on_stop_group
                                />
                            }
                        })
                        .collect_view()
                }}
            </div>
            <div class=SCROLL_FADE aria-hidden="true"></div>
        </div>
    }
}
