// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{CodeReviewSkippedLensDto, ManagerSubagentStatus};
use leptos::prelude::*;

use crate::icons::{
    IconBug, IconCheck, IconChevronRight, IconEye, IconLayers, IconScale, IconShield,
    IconShieldOutline, IconSlidersHorizontal, IconSparkles, IconStop,
};
use crate::manager::tool_view::{ExpandKey, aria_expanded_str, is_expanded, toggle_expand};

use super::code_review_model::{
    CodeReviewLensRowState, LensVisualState, ReviewLensIconKind, format_skipped_lenses_summary,
    lens_display_info,
};

pub(super) const PILL_BASE: &str = "h-5 px-1.5 rounded-[5px] text-[11px] font-[560] leading-none tabular-nums inline-flex items-center gap-1 whitespace-nowrap flex-none";
pub(super) const PILL_NEUTRAL: &str = "bg-active text-text";
pub(super) const PILL_INFO: &str = "bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)]";
pub(super) const PILL_LIVE: &str = "bg-live-bg text-done shadow-[inset_0_0_0_1px_var(--live-ring)]";
pub(super) const PILL_DANGER: &str =
    "bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)]";
const ROW_STOP_BTN_CLASS: &str = "relative z-[4] h-5 w-5 max-md:min-h-11 max-md:min-w-11 [@media(pointer:coarse)]:min-h-11 [@media(pointer:coarse)]:min-w-11 rounded-[5px] inline-grid place-items-center text-text-muted cursor-pointer flex-none transition-opacity opacity-0 group-hover/lens:opacity-100 group-focus-within/lens:opacity-100 focus-visible:opacity-100 max-md:opacity-100 [@media(pointer:coarse)]:opacity-100 hover:bg-danger-bg hover:text-danger-text focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default";

pub(super) fn render_lens_icon(kind: ReviewLensIconKind, class: &'static str) -> AnyView {
    match kind {
        ReviewLensIconKind::Bug => view! { <IconBug class=class /> }.into_any(),
        ReviewLensIconKind::Layers => view! { <IconLayers class=class /> }.into_any(),
        ReviewLensIconKind::Shield => view! { <IconShieldOutline class=class /> }.into_any(),
        ReviewLensIconKind::Sparkles => view! { <IconSparkles class=class /> }.into_any(),
        ReviewLensIconKind::Scale => view! { <IconScale class=class /> }.into_any(),
        ReviewLensIconKind::Sliders => view! { <IconSlidersHorizontal class=class /> }.into_any(),
        ReviewLensIconKind::Eye => view! { <IconEye class=class /> }.into_any(),
        ReviewLensIconKind::Fallback => view! { <IconShield class=class /> }.into_any(),
    }
}

pub(super) fn lens_pill_class(state: LensVisualState) -> String {
    let tone = match state {
        LensVisualState::Running => PILL_INFO,
        LensVisualState::Clean => PILL_LIVE,
        LensVisualState::Findings | LensVisualState::Failed => PILL_DANGER,
        LensVisualState::Stopped | LensVisualState::Completed => PILL_NEUTRAL,
    };
    format!("{PILL_BASE} {tone}")
}

fn lens_icon_box_class(state: LensVisualState) -> &'static str {
    match state {
        LensVisualState::Running => {
            "w-[22px] h-[22px] rounded-[6px] inline-grid place-items-center bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] flex-none"
        }
        LensVisualState::Clean => {
            "w-[22px] h-[22px] rounded-[6px] inline-grid place-items-center bg-live-bg text-done shadow-[inset_0_0_0_1px_var(--live-ring)] flex-none"
        }
        LensVisualState::Findings | LensVisualState::Failed => {
            "w-[22px] h-[22px] rounded-[6px] inline-grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none"
        }
        LensVisualState::Stopped | LensVisualState::Completed => {
            "w-[22px] h-[22px] rounded-[6px] inline-grid place-items-center bg-surface text-text-muted shadow-[inset_0_0_0_1px_var(--border)] flex-none"
        }
    }
}

#[component]
pub(super) fn LensRow(
    lens: CodeReviewLensRowState,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let subagent_id = lens.subagent_id;
    let is_running = lens.status == ManagerSubagentStatus::Running;
    let is_clean = lens.visual_state == LensVisualState::Clean;
    let is_stopping = Memo::new(move |_| stopping_ids.with(|set| set.contains(&subagent_id)));
    let pill_cls = lens_pill_class(lens.visual_state);
    let pill_text = lens.pill_label();
    let inspect_aria = format!("Inspect {} review lens", lens.full_name);
    let stop_aria = format!("Stop {} review lens", lens.full_name);
    let summary_cls = if is_running {
        "bs-shimmer-live text-[12px] truncate min-w-0 max-sm:col-start-2 max-sm:col-end-4 max-sm:row-start-2"
    } else if lens.visual_state == LensVisualState::Failed {
        "text-[12px] text-danger-text/90 truncate min-w-0 max-sm:col-start-2 max-sm:col-end-4 max-sm:row-start-2"
    } else {
        "text-[12px] text-text-muted truncate min-w-0 max-sm:col-start-2 max-sm:col-end-4 max-sm:row-start-2"
    };
    let summary_tooltip = lens.summary.clone();
    let model_tooltip = lens.model_label.clone();

    view! {
        <div
            class="group/lens relative px-[9px] py-[7.5px] max-sm:py-[9px] grid grid-cols-[auto_minmax(120px,168px)_minmax(0,1fr)_auto] max-sm:grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-[9px] max-sm:gap-y-[3px] min-w-0 hover:bg-hover transition-colors cursor-pointer"
            on:click=move |_| on_inspect.run(subagent_id)
        >
            <span class=lens_icon_box_class(lens.visual_state) aria-hidden="true">
                {render_lens_icon(lens.icon, "!w-[13px] !h-[13px]")}
            </span>
            <span class="flex flex-col items-start min-w-0">
                <button
                    type="button"
                    aria-label=inspect_aria
                    aria-haspopup="dialog"
                    class="max-w-full text-[12.5px] font-[560] text-text-strong truncate leading-[1.3] text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 rounded-[4px]"
                    on:click=move |event| {
                        event.stop_propagation();
                        on_inspect.run(subagent_id);
                    }
                >
                    {lens.full_name}
                </button>
                <span class="max-w-full text-[10.8px] text-text-muted truncate leading-[1.3]" title=model_tooltip>
                    {lens.model_label}
                </span>
            </span>
            <span class=summary_cls title=summary_tooltip>{lens.summary}</span>
            <span class="inline-flex items-center gap-1.5 flex-none max-sm:col-start-3 max-sm:row-start-1">
                {is_running.then(|| view! {
                    <button
                        type="button"
                        class=ROW_STOP_BTN_CLASS
                        disabled=move || is_stopping.get()
                        aria-label=stop_aria
                        title="Stop reviewer"
                        on:click=move |event| {
                            event.stop_propagation();
                            on_stop.run(subagent_id);
                        }
                    >
                        <IconStop class="!w-2.5 !h-2.5 fill-current" />
                    </button>
                })}
                <span class=pill_cls>
                    {is_clean.then(|| view! { <IconCheck class="!w-2.5 !h-2.5 flex-none" /> })}
                    <span>{pill_text}</span>
                </span>
                <span
                    class="inline-flex flex-none text-text-muted opacity-45 group-hover/lens:opacity-100 group-focus-within/lens:opacity-100 max-md:opacity-80 transition-opacity"
                    aria-hidden="true"
                >
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </span>
        </div>
    }
}

#[component]
pub(super) fn SkippedLensesFooter(
    group_id: i64,
    skipped: Vec<CodeReviewSkippedLensDto>,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    if skipped.is_empty() {
        return view! { <span class="hidden"></span> }.into_any();
    }
    let key = StoredValue::new(ExpandKey::CodeReviewSkipped(group_id));
    let toggle_label = format_skipped_lenses_summary(&skipped);
    let rows: Vec<(String, String)> = skipped
        .into_iter()
        .map(|item| {
            let name = lens_display_info(&item.id, &item.title).full_name;
            (name, item.reason)
        })
        .collect();
    let stored_rows = StoredValue::new(rows);

    view! {
        <div class="px-1 py-0.5 min-w-0">
            <button
                type="button"
                aria-expanded=move || aria_expanded_str(key.with_value(|k| is_expanded(expanded, k)))
                class="inline-flex items-center gap-1.5 text-[11.5px] text-text-muted hover:text-text hover:bg-hover/60 px-1.5 py-0.5 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 rounded-[5px] text-left cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-1"
                on:click=move |_| key.with_value(|k| toggle_expand(expanded, k))
            >
                <span
                    class=move || {
                        if key.with_value(|k| is_expanded(expanded, k)) {
                            "inline-flex flex-none text-text-muted rotate-90 transition-transform duration-150"
                        } else {
                            "inline-flex flex-none text-text-muted transition-transform duration-150"
                        }
                    }
                    aria-hidden="true"
                >
                    <IconChevronRight class="!w-2.5 !h-2.5" />
                </span>
                <span class="truncate min-w-0">{toggle_label}</span>
            </button>
            <Show when=move || key.with_value(|k| is_expanded(expanded, k))>
                <div class="px-1.5 pt-1 pb-1 pl-[21px] flex flex-col gap-1 text-[11.5px] text-text-muted">
                    {stored_rows
                        .get_value()
                        .into_iter()
                        .map(|(name, reason)| {
                            view! {
                                <div class="min-w-0 [overflow-wrap:anywhere]">
                                    <span class="font-[540] text-text">{format!("{name}: ")}</span>
                                    <span>{reason}</span>
                                </div>
                            }
                        })
                        .collect_view()}
                </div>
            </Show>
        </div>
    }
    .into_any()
}
