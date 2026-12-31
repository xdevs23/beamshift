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
const CLICKABLE_ROW_CLASS: &str = "group/lens relative px-[9px] py-[7.5px] max-sm:py-[9px] grid grid-cols-[auto_minmax(120px,168px)_minmax(0,1fr)_auto] max-sm:grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-[9px] max-sm:gap-y-[3px] min-w-0 hover:bg-hover transition-colors cursor-pointer";
const STATIC_ROW_CLASS: &str = "group/lens relative px-[9px] py-[7.5px] max-sm:py-[9px] grid grid-cols-[auto_minmax(120px,168px)_minmax(0,1fr)_auto] max-sm:grid-cols-[auto_minmax(0,1fr)_auto] items-center gap-x-[9px] max-sm:gap-y-[3px] min-w-0";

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

fn summary_text_class(
    status: ManagerSubagentStatus,
    visual_state: LensVisualState,
) -> &'static str {
    if status == ManagerSubagentStatus::Running {
        "bs-shimmer-live text-[12px] truncate min-w-0 max-sm:col-start-2 max-sm:col-end-4 max-sm:row-start-2"
    } else if visual_state == LensVisualState::Failed {
        "text-[12px] text-danger-text/90 truncate min-w-0 max-sm:col-start-2 max-sm:col-end-4 max-sm:row-start-2"
    } else {
        "text-[12px] text-text-muted truncate min-w-0 max-sm:col-start-2 max-sm:col-end-4 max-sm:row-start-2"
    }
}

#[component]
fn LensRowIdentity(
    subagent_id: Option<i64>,
    lens: Memo<Option<CodeReviewLensRowState>>,
    on_inspect: Callback<i64>,
) -> impl IntoView {
    let full_name = move || {
        lens.with(|item| {
            item.as_ref()
                .map_or_else(String::new, |row| row.full_name.clone())
        })
    };
    let model_label = move || {
        lens.with(|item| {
            item.as_ref()
                .map_or_else(String::new, |row| row.model_label.clone())
        })
    };
    let has_model_label = Memo::new(move |_| {
        lens.with(|item| item.as_ref().is_some_and(|row| !row.model_label.is_empty()))
    });

    view! {
        <span class="flex flex-col items-start min-w-0">
            {match subagent_id {
                Some(id) => view! {
                    <button
                        type="button"
                        aria-label=move || format!("Inspect {} review lens", full_name())
                        aria-haspopup="dialog"
                        class="max-w-full text-[12.5px] font-[560] text-text-strong truncate leading-[1.3] text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 rounded-[4px]"
                        on:click=move |event| {
                            event.stop_propagation();
                            on_inspect.run(id);
                        }
                    >
                        {full_name}
                    </button>
                }
                .into_any(),
                None => view! {
                    <span class="max-w-full text-[12.5px] font-[560] text-text-strong truncate leading-[1.3]">
                        {full_name}
                    </span>
                }
                .into_any(),
            }}
            <Show when=move || has_model_label.get()>
                <span
                    class="max-w-full text-[10.8px] text-text-muted truncate leading-[1.3]"
                    title=model_label
                >
                    {model_label}
                </span>
            </Show>
        </span>
    }
}

#[component]
fn LensRowTrailing(
    subagent_id: Option<i64>,
    lens: Memo<Option<CodeReviewLensRowState>>,
    visual_state: Memo<LensVisualState>,
    is_running: Memo<bool>,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let is_clean = Memo::new(move |_| visual_state.get() == LensVisualState::Clean);
    let is_stopping = Memo::new(move |_| {
        subagent_id.is_some_and(|id| stopping_ids.with(|set| set.contains(&id)))
    });
    let stop_aria = move || {
        lens.with(|item| {
            let name = item
                .as_ref()
                .map_or("reviewer", |row| row.full_name.as_str());
            format!("Stop {name} review lens")
        })
    };
    let pill_text = move || {
        lens.with(|item| {
            item.as_ref()
                .map_or_else(String::new, CodeReviewLensRowState::pill_label)
        })
    };

    view! {
        <span class="inline-flex items-center gap-1.5 flex-none max-sm:col-start-3 max-sm:row-start-1">
            {subagent_id.map(|id| {
                view! {
                    <Show when=move || is_running.get()>
                        <button
                            type="button"
                            class=ROW_STOP_BTN_CLASS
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
                    </Show>
                }
            })}
            <span class=move || lens_pill_class(visual_state.get())>
                <Show when=move || is_clean.get()>
                    <IconCheck class="!w-2.5 !h-2.5 flex-none" />
                </Show>
                <span>{pill_text}</span>
            </span>
            {subagent_id.is_some().then(|| view! {
                <span
                    class="inline-flex flex-none text-text-muted opacity-45 group-hover/lens:opacity-100 group-focus-within/lens:opacity-100 max-md:opacity-80 transition-opacity"
                    aria-hidden="true"
                >
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            })}
        </span>
    }
}

#[component]
pub(super) fn LensRow(
    subagent_id: Option<i64>,
    lens: Memo<Option<CodeReviewLensRowState>>,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let status = Memo::new(move |_| {
        lens.with(|item| {
            item.as_ref()
                .map_or(ManagerSubagentStatus::Failed, |row| row.status)
        })
    });
    let visual_state = Memo::new(move |_| {
        lens.with(|item| {
            item.as_ref()
                .map_or(LensVisualState::Failed, |row| row.visual_state)
        })
    });
    let icon_kind = Memo::new(move |_| {
        lens.with(|item| {
            item.as_ref()
                .map_or(ReviewLensIconKind::Fallback, |row| row.icon)
        })
    });
    let is_running = Memo::new(move |_| status.get() == ManagerSubagentStatus::Running);
    let summary_text = move || {
        lens.with(|item| {
            item.as_ref()
                .map_or_else(String::new, |row| row.summary.clone())
        })
    };
    let row_class = if subagent_id.is_some() {
        CLICKABLE_ROW_CLASS
    } else {
        STATIC_ROW_CLASS
    };

    view! {
        <div
            class=row_class
            on:click=move |_| {
                if let Some(id) = subagent_id {
                    on_inspect.run(id);
                }
            }
        >
            <span class=move || lens_icon_box_class(visual_state.get()) aria-hidden="true">
                {move || render_lens_icon(icon_kind.get(), "!w-[13px] !h-[13px]")}
            </span>
            <LensRowIdentity subagent_id=subagent_id lens=lens on_inspect=on_inspect />
            <span
                class=move || summary_text_class(status.get(), visual_state.get())
                title=summary_text
            >
                {summary_text}
            </span>
            <LensRowTrailing
                subagent_id=subagent_id
                lens=lens
                visual_state=visual_state
                is_running=is_running
                stopping_ids=stopping_ids
                on_stop=on_stop
            />
        </div>
    }
}

#[component]
pub(super) fn SkippedLensesFooter(
    group_id: Memo<i64>,
    skipped: Memo<Vec<CodeReviewSkippedLensDto>>,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let has_skipped = Memo::new(move |_| skipped.with(|list| !list.is_empty()));
    let is_open = Memo::new(move |_| {
        let key = ExpandKey::CodeReviewSkipped(group_id.get());
        is_expanded(expanded, &key)
    });
    let toggle_label = Memo::new(move |_| skipped.with(|list| format_skipped_lenses_summary(list)));
    let rows = Memo::new(move |_| {
        skipped.with(|list| {
            list.iter()
                .map(|item| {
                    let name = lens_display_info(&item.id, &item.title).full_name;
                    (name, item.reason.clone())
                })
                .collect::<Vec<_>>()
        })
    });

    view! {
        <Show when=move || has_skipped.get()>
            <div class="px-1 py-0.5 min-w-0">
                <button
                    type="button"
                    aria-expanded=move || aria_expanded_str(is_open.get())
                    class="inline-flex items-center gap-1.5 text-[11.5px] text-text-muted hover:text-text hover:bg-hover/60 px-1.5 py-0.5 max-md:min-h-11 [@media(pointer:coarse)]:min-h-11 rounded-[5px] text-left cursor-pointer transition-colors focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-1"
                    on:click=move |_| {
                        let key = ExpandKey::CodeReviewSkipped(group_id.get_untracked());
                        toggle_expand(expanded, &key);
                    }
                >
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
                        <IconChevronRight class="!w-2.5 !h-2.5" />
                    </span>
                    <span class="truncate min-w-0">{move || toggle_label.get()}</span>
                </button>
                <Show when=move || is_open.get()>
                    <div class="px-1.5 pt-1 pb-1 pl-[21px] flex flex-col gap-1 text-[11.5px] text-text-muted">
                        {move || {
                            rows.get()
                                .into_iter()
                                .map(|(name, reason)| {
                                    view! {
                                        <div class="min-w-0 [overflow-wrap:anywhere]">
                                            <span class="font-[540] text-text">{format!("{name}: ")}</span>
                                            <span>{reason}</span>
                                        </div>
                                    }
                                })
                                .collect_view()
                        }}
                    </div>
                </Show>
            </div>
        </Show>
    }
}
