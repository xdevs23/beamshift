// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{ManagerSubagentDto, ManagerSubagentStatus};
use leptos::prelude::*;

use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{
    IconAlertCircle, IconBot, IconChevronRight, IconCircleCheck, IconLoaderCircle, IconStop,
};
use crate::manager::tool_view::{ShimmerPace, running_spine_dot_node, spine_item_class};

use super::{
    SubagentSpineContext, find_subagent_by_id, format_subagent_model_badge,
    format_subagent_status_label, format_subagent_subtitle, resolve_subagent_harness_name,
    status_pill_class,
};

#[component]
pub fn InlineSubagentCard(
    subagent_id: i64,
    has_next: Signal<bool>,
    ctx: SubagentSpineContext,
) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let live_subagent = Memo::new(move |_| {
        ctx.subagents
            .with(|list| find_subagent_by_id(list, subagent_id).cloned())
    });
    let is_stopping = Memo::new(move |_| ctx.stopping_ids.with(|set| set.contains(&subagent_id)));

    view! {
        {move || {
            live_subagent.get().map(|sub| {
                let status = sub.status;
                let is_running = status == ManagerSubagentStatus::Running;
                let role_label = if sub.role.trim().is_empty() {
                    String::from("Subagent")
                } else {
                    sub.role.trim().to_owned()
                };
                let role_tooltip = role_label.clone();
                let id_chip = format!("#{}", sub.id);
                let model_badge = format_subagent_model_badge(&sub, |hid| {
                    resolve_subagent_harness_name(consent, hid)
                });
                let model_tooltip = model_badge.clone();
                let status_label = format_subagent_status_label(status);
                let subtitle = format_subagent_subtitle(&sub);
                let subtitle_tooltip = subtitle.clone();
                let inspect_aria = format!("Inspect subagent {role_label} ({id_chip})");
                let stop_aria = format!("Stop subagent {role_label} ({id_chip})");

                view! {
                    <div class=move || spine_item_class(has_next.get())>
                        {render_subagent_spine_node(status)}
                        <div
                            class="min-w-0 rounded-[12px] bg-card-bg border border-card-border hover:bg-card-bg-hover transition-colors cursor-pointer overflow-hidden"
                            on:click=move |_| ctx.on_inspect.run(subagent_id)
                        >
                            <div class="px-3 py-2.5 flex flex-col gap-1.5 min-w-0">
                                <div class="flex items-center gap-2 min-w-0">
                                    <button
                                        type="button"
                                        aria-label=inspect_aria
                                        class="flex-1 min-w-0 flex items-center gap-2 text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 rounded-[6px]"
                                        on:click=move |event| {
                                            event.stop_propagation();
                                            ctx.on_inspect.run(subagent_id);
                                        }
                                    >
                                        <span
                                            class="text-[13.5px] font-semibold text-text-strong truncate min-w-0"
                                            title=role_tooltip
                                        >
                                            {role_label}
                                        </span>
                                        <span class="font-mono tabular-nums text-[11px] px-1.5 py-0.5 rounded-[5px] bg-well text-text-muted flex-none">
                                            {id_chip}
                                        </span>
                                        <span
                                            class="text-[11px] px-1.5 py-0.5 rounded-[5px] bg-well/80 text-text-muted truncate max-w-[230px] max-sm:hidden"
                                            title=model_tooltip
                                        >
                                            {model_badge}
                                        </span>
                                    </button>
                                    <div class="flex items-center gap-1.5 flex-none">
                                        <span class=status_pill_class(status)>{status_label}</span>
                                        {is_running.then(|| {
                                            view! {
                                                <SubagentStopButton
                                                    subagent_id=subagent_id
                                                    aria_label=stop_aria
                                                    is_stopping=is_stopping
                                                    on_stop=ctx.on_stop
                                                />
                                            }
                                        })}
                                        <span class="inline-flex flex-none text-text-muted" aria-hidden="true">
                                            <IconChevronRight class="!w-3.5 !h-3.5" />
                                        </span>
                                    </div>
                                </div>
                                <div
                                    class=subtitle_class(status)
                                    title=subtitle_tooltip
                                >
                                    {subtitle}
                                </div>
                            </div>
                        </div>
                    </div>
                }
            })
        }}
    }
}

#[component]
pub fn CompactSubagentCard(
    subagent: ManagerSubagentDto,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let subagent_id = subagent.id;
    let status = subagent.status;
    let is_running = status == ManagerSubagentStatus::Running;
    let is_stopping = Memo::new(move |_| stopping_ids.with(|set| set.contains(&subagent_id)));
    let id_chip = format!("#{subagent_id}");
    let model_badge =
        format_subagent_model_badge(&subagent, |hid| resolve_subagent_harness_name(consent, hid));
    let status_label = format_subagent_status_label(status);
    let subtitle = format_subagent_subtitle(&subagent);
    let subtitle_tooltip = subtitle.clone();
    let role_raw = subagent.role;
    let role_trimmed = role_raw.trim();
    let role_label = if role_trimmed.is_empty() {
        String::from("Subagent")
    } else if role_trimmed.len() == role_raw.len() {
        role_raw
    } else {
        role_trimmed.to_owned()
    };
    let inspect_aria = format!("Inspect subagent {role_label} ({id_chip})");
    let stop_aria = format!("Stop subagent {role_label} ({id_chip})");

    view! {
        <div
            class="min-w-0 rounded-[11px] bg-card-bg border border-card-border hover:bg-card-bg-hover transition-colors cursor-pointer px-3 py-2 flex flex-col gap-1"
            on:click=move |_| on_inspect.run(subagent_id)
        >
            <div class="flex items-center gap-2 min-w-0">
                <button
                    type="button"
                    aria-label=inspect_aria
                    class="flex-1 min-w-0 flex items-center gap-1.5 text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 rounded-[6px]"
                    on:click=move |event| {
                        event.stop_propagation();
                        on_inspect.run(subagent_id);
                    }
                >
                    <IconBot class="!w-3.5 !h-3.5 text-text-muted flex-none" />
                    <span class="text-[13px] font-semibold text-text-strong truncate min-w-0">
                        {role_label}
                    </span>
                    <span class="font-mono tabular-nums text-[11px] px-1.5 py-0.5 rounded-[5px] bg-well text-text-muted flex-none">
                        {id_chip}
                    </span>
                    <span class="text-[11px] text-text-muted truncate max-sm:hidden">
                        {model_badge}
                    </span>
                </button>
                <div class="flex items-center gap-1.5 flex-none">
                    <span class=status_pill_class(status)>{status_label}</span>
                    {is_running.then(|| {
                        view! {
                            <SubagentStopButton
                                subagent_id=subagent_id
                                aria_label=stop_aria
                                is_stopping=is_stopping
                                on_stop=on_stop
                            />
                        }
                    })}
                    <span class="inline-flex flex-none text-text-muted" aria-hidden="true">
                        <IconChevronRight class="!w-3.5 !h-3.5" />
                    </span>
                </div>
            </div>
            <div class=subtitle_class(status) title=subtitle_tooltip>
                {subtitle}
            </div>
        </div>
    }
}

#[component]
pub(super) fn SubagentStopButton(
    subagent_id: i64,
    aria_label: String,
    is_stopping: Memo<bool>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            aria-label=aria_label
            disabled=move || is_stopping.get()
            class="h-6 px-2 rounded-[7px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] hover:opacity-90 disabled:opacity-50 text-[11.5px] font-medium inline-flex items-center gap-1 cursor-pointer disabled:cursor-default transition-opacity focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
            on:click=move |event| {
                event.stop_propagation();
                on_stop.run(subagent_id);
            }
        >
            <Show
                when=move || is_stopping.get()
                fallback=|| view! { <IconStop class="!w-2.5 !h-2.5 fill-current" /> }
            >
                <IconLoaderCircle class="!w-3 !h-3 motion-safe:animate-spin" />
            </Show>
            <span>"Stop"</span>
        </button>
    }
}

fn render_subagent_spine_node(status: ManagerSubagentStatus) -> AnyView {
    match status {
        ManagerSubagentStatus::Running => running_spine_dot_node().into_any(),
        ManagerSubagentStatus::Completed => view! {
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-live-bg text-done shadow-[inset_0_0_0_1px_var(--live-ring)] flex-none"
                aria-hidden="true"
            >
                <IconCircleCheck class="!w-3.5 !h-3.5" />
            </span>
        }
        .into_any(),
        ManagerSubagentStatus::Failed => view! {
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none"
                aria-hidden="true"
            >
                <IconAlertCircle class="!w-3.5 !h-3.5" />
            </span>
        }
        .into_any(),
        ManagerSubagentStatus::Stopped => view! {
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-hover text-text-muted shadow-[inset_0_0_0_1px_var(--border)] flex-none"
                aria-hidden="true"
            >
                <IconStop class="!w-2.5 !h-2.5 fill-current" />
            </span>
        }
        .into_any(),
        ManagerSubagentStatus::Unknown => view! {
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-well text-text-muted shadow-[inset_0_0_0_1px_var(--border)] flex-none"
                aria-hidden="true"
            >
                <IconBot class="!w-3.5 !h-3.5" />
            </span>
        }
        .into_any(),
    }
}

fn subtitle_class(status: ManagerSubagentStatus) -> String {
    match status {
        ManagerSubagentStatus::Running => {
            format!(
                "text-[12.5px] leading-[1.45] truncate {}",
                ShimmerPace::Calm.text_class()
            )
        }
        ManagerSubagentStatus::Failed => {
            String::from("text-[12.5px] leading-[1.45] text-danger-text/90 truncate")
        }
        ManagerSubagentStatus::Completed
        | ManagerSubagentStatus::Stopped
        | ManagerSubagentStatus::Unknown => {
            String::from("text-[12.5px] leading-[1.45] text-text-muted truncate")
        }
    }
}
