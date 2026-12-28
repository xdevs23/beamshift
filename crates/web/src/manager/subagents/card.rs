// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{ManagerSubagentDto, ManagerSubagentStatus};
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::harness_consent::HarnessConsentCtx;
use crate::icons::{
    IconAlertCircle, IconBot, IconCheck, IconChevronRight, IconCircleCheck, IconStop,
};
use crate::manager::time_format::format_elapsed_ms;
use crate::manager::tool_view::spine_item_class;
use crate::shimmer::ShimmerMode;

use super::{
    SubagentSpineContext, find_subagent_by_id, format_subagent_model_badge,
    format_subagent_status_label, format_subagent_subtitle, resolve_subagent_harness_name,
    subagent_card_tone, subagent_role_label, subagent_status_bar_class, subagent_status_text_class,
};

const COMPACT_CARD_CLASS: &str =
    "bs-rim-card flex flex-col gap-[3px] px-2.5 py-2 min-w-0 group cursor-pointer";
const INLINE_STOPPED_CARD_CLASS: &str =
    "bs-rim-card flex flex-col gap-[3px] px-2.5 py-2 min-w-0 group cursor-pointer opacity-60";
const COMPACT_STOPPED_CARD_CLASS: &str =
    "bs-rim-card flex flex-col gap-[3px] px-2.5 py-2 min-w-0 group cursor-pointer opacity-55";
const GHOST_DANGER_STOP_CLASS: &str = "inline-flex items-center gap-1 h-[22px] px-[7px] rounded-[6px] text-[11.5px] font-[520] text-text-muted bg-transparent cursor-pointer transition-[background-color,color,box-shadow,opacity] duration-150 hover:text-danger-text hover:bg-danger-bg hover:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:text-danger-text focus-visible:bg-danger-bg focus-visible:shadow-[inset_0_0_0_1px_var(--danger-ring)] focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 disabled:opacity-45 disabled:cursor-default disabled:pointer-events-none [@media(hover:none)]:min-h-[30px] [@media(hover:none)]:px-2.5 [@media(hover:none)]:text-danger-text [@media(hover:none)]:opacity-100 [@media(pointer:coarse)]:min-h-[30px] [@media(pointer:coarse)]:px-2.5 [@media(pointer:coarse)]:text-danger-text [@media(pointer:coarse)]:opacity-100 relative z-[4] [@media(hover:hover)_and_(pointer:fine)]:h-5 [@media(hover:hover)_and_(pointer:fine)]:px-1.5 [@media(hover:hover)_and_(pointer:fine)]:opacity-55 group-hover:opacity-100 group-focus-within:opacity-100";

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompactSubagentDisplay {
    pub role: String,
    pub model_label: String,
    pub status: ManagerSubagentStatus,
    pub subtitle: String,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

impl CompactSubagentDisplay {
    #[must_use]
    pub fn from_dto(sub: &ManagerSubagentDto, consent: Option<HarnessConsentCtx>) -> Self {
        Self {
            role: subagent_role_label(&sub.role).to_owned(),
            model_label: format_subagent_model_badge(sub, |hid| {
                resolve_subagent_harness_name(consent, hid)
            }),
            status: sub.status,
            subtitle: format_subagent_subtitle(sub),
            created_at: sub.created_at,
            finished_at: sub.finished_at,
        }
    }
}

fn render_inline_subagent_view(
    sub: &ManagerSubagentDto,
    has_next: Signal<bool>,
    is_stopping: Memo<bool>,
    consent: Option<HarnessConsentCtx>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
) -> impl IntoView + use<> {
    let subagent_id = sub.id;
    let status = sub.status;
    let is_running = status == ManagerSubagentStatus::Running;
    let is_completed = status == ManagerSubagentStatus::Completed;
    let display = CompactSubagentDisplay::from_dto(sub, consent);
    let role_tooltip = display.role.clone();
    let id_ref = format!("#{subagent_id}");
    let model_tooltip = display.model_label.clone();
    let status_label = format_subagent_status_label(status);
    let subtitle_tooltip = display.subtitle.clone();
    let inspect_aria = format!("Inspect subagent {} ({id_ref})", display.role);
    let stop_aria = format!("Stop subagent {} ({id_ref})", display.role);
    let card_cls = if status == ManagerSubagentStatus::Stopped {
        INLINE_STOPPED_CARD_CLASS
    } else {
        COMPACT_CARD_CLASS
    };

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {render_subagent_spine_node(status)}
            <div
                class=card_cls
                data-tone=subagent_card_tone(status).as_data_tone()
                on:pointermove=move |event| update_rim_pointer(&event)
                on:click=move |_| on_inspect.run(subagent_id)
            >
                <div class="flex items-center gap-[7px] min-w-0 min-h-[20px]">
                    <span class=subagent_status_bar_class(status) aria-hidden="true"></span>
                    <button
                        type="button"
                        aria-label=inspect_aria
                        class="flex-1 min-w-0 flex items-center gap-1.5 text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 rounded-[5px]"
                        on:click=move |event| {
                            event.stop_propagation();
                            on_inspect.run(subagent_id);
                        }
                    >
                        <span
                            class="font-display text-[13px] font-semibold tracking-[-0.012em] text-text-strong truncate min-w-0"
                            title=role_tooltip
                        >
                            {display.role}
                        </span>
                        <span class="font-mono tabular-nums text-[11px] text-text-faint flex-none">
                            {id_ref}
                        </span>
                        <span
                            class="text-[11px] text-text-muted truncate max-w-[240px] max-sm:hidden"
                            title=model_tooltip
                        >
                            {display.model_label}
                        </span>
                    </button>
                    <div class="flex items-center gap-1.5 flex-none">
                        <span class=move || subagent_status_text_class(status, is_stopping.get())>
                            {status_label}
                        </span>
                        {is_running.then(|| view! {
                            <SubagentStopButton
                                subagent_id=subagent_id
                                aria_label=stop_aria
                                is_stopping=is_stopping
                                on_stop=on_stop
                            />
                        })}
                        <span
                            class="inline-flex flex-none text-text-faint opacity-45 group-hover:opacity-90 group-hover:text-text-muted transition-opacity"
                            aria-hidden="true"
                        >
                            <IconChevronRight class="!w-3.5 !h-3.5" />
                        </span>
                    </div>
                </div>
                <div class="pl-[9.5px] flex items-center gap-1 min-w-0" title=subtitle_tooltip>
                    {is_completed.then(|| view! {
                        <span class="text-done inline-flex flex-none" aria-hidden="true">
                            <IconCheck class="!w-3 !h-3" />
                        </span>
                    })}
                    <span class=subtitle_class(status)>{display.subtitle}</span>
                </div>
            </div>
        </div>
    }
}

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
                render_inline_subagent_view(
                    &sub,
                    has_next,
                    is_stopping,
                    consent,
                    ctx.on_inspect,
                    ctx.on_stop,
                )
            })
        }}
    }
}

#[component]
fn CompactSubagentTrailingMeta(
    subagent_id: i64,
    item: Signal<Option<CompactSubagentDisplay>>,
    status: Memo<ManagerSubagentStatus>,
    now_ms: Option<ReadSignal<i64>>,
    stop_aria: Signal<String>,
    is_stopping: Memo<bool>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    let is_running = Memo::new(move |_| status.get() == ManagerSubagentStatus::Running);
    view! {
        <div class="ml-auto inline-flex items-center gap-1.5 flex-none">
            {match now_ms {
                Some(clock) => view! {
                    <span class="font-mono text-[11px] font-medium text-text-faint tabular-nums whitespace-nowrap">
                        {move || {
                            let now = clock.get();
                            item.with(|cur| {
                                cur.as_ref().map_or_else(String::new, |d| {
                                    format_elapsed_ms(d.created_at, d.finished_at, now)
                                })
                            })
                        }}
                    </span>
                }
                .into_any(),
                None => view! {
                    <span class=move || subagent_status_text_class(status.get(), is_stopping.get())>
                        {move || format_subagent_status_label(status.get())}
                    </span>
                }
                .into_any(),
            }}
            <Show when=move || is_running.get()>
                <SubagentStopButton
                    subagent_id=subagent_id
                    aria_label=stop_aria
                    is_stopping=is_stopping
                    on_stop=on_stop
                />
            </Show>
            <span
                class="inline-flex flex-none text-text-faint opacity-40 group-hover:opacity-90 group-hover:text-text-muted transition-opacity"
                aria-hidden="true"
            >
                <IconChevronRight class="!w-3 !h-3" />
            </span>
        </div>
    }
}

#[component]
pub fn CompactSubagentCard(
    subagent_id: i64,
    #[prop(into)] item: Signal<Option<CompactSubagentDisplay>>,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_inspect: Callback<i64>,
    on_stop: Callback<i64>,
    #[prop(optional)] now_ms: Option<ReadSignal<i64>>,
    #[prop(default = true)] show_id: bool,
    #[prop(optional, into)] compact_model: Signal<bool>,
) -> impl IntoView {
    let is_stopping = Memo::new(move |_| stopping_ids.with(|set| set.contains(&subagent_id)));
    let status = Memo::new(move |_| {
        item.with(|cur| {
            cur.as_ref()
                .map_or(ManagerSubagentStatus::Unknown, |d| d.status)
        })
    });
    let id_ref = format!("#{subagent_id}");
    let inspect_aria = Signal::derive(move || {
        item.with(|cur| {
            let role = cur.as_ref().map_or("Subagent", |d| d.role.as_str());
            format!("Inspect subagent {role} (#{subagent_id})")
        })
    });
    let stop_aria = Signal::derive(move || {
        item.with(|cur| {
            let role = cur.as_ref().map_or("Subagent", |d| d.role.as_str());
            format!("Stop subagent {role} (#{subagent_id})")
        })
    });
    let is_completed = Memo::new(move |_| status.get() == ManagerSubagentStatus::Completed);

    view! {
        <div
            class=move || {
                if status.get() == ManagerSubagentStatus::Stopped {
                    COMPACT_STOPPED_CARD_CLASS
                } else {
                    COMPACT_CARD_CLASS
                }
            }
            data-tone=move || subagent_card_tone(status.get()).as_data_tone()
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| on_inspect.run(subagent_id)
        >
            <div class="flex items-center gap-[7px] min-w-0 min-h-[20px]">
                <span class=move || subagent_status_bar_class(status.get()) aria-hidden="true"></span>
                <button
                    type="button"
                    aria-label=move || inspect_aria.get()
                    class="flex-1 min-w-0 flex items-center gap-[7px] text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2 rounded-[5px]"
                    on:click=move |event| {
                        event.stop_propagation();
                        on_inspect.run(subagent_id);
                    }
                >
                    <span
                        class="font-display text-[12.6px] font-[590] tracking-[-0.012em] text-text-strong truncate min-w-0"
                        title=move || item.with(|cur| cur.as_ref().map_or_else(String::new, |d| d.role.clone()))
                    >
                        {move || item.with(|cur| cur.as_ref().map_or_else(String::new, |d| d.role.clone()))}
                    </span>
                    {show_id.then(|| view! {
                        <span class="font-mono tabular-nums text-[11px] text-text-faint flex-none">
                            {id_ref}
                        </span>
                    })}
                    <span
                        class=move || {
                            if compact_model.get() {
                                "text-[11px] font-normal text-text-muted truncate min-w-0 flex-[0_1_auto] hidden"
                            } else {
                                "text-[11px] font-normal text-text-muted truncate min-w-0 flex-[0_1_auto] max-sm:hidden"
                            }
                        }
                        title=move || item.with(|cur| cur.as_ref().map_or_else(String::new, |d| d.model_label.clone()))
                    >
                        {move || item.with(|cur| cur.as_ref().map_or_else(String::new, |d| d.model_label.clone()))}
                    </span>
                </button>
                <CompactSubagentTrailingMeta
                    subagent_id=subagent_id
                    item=item
                    status=status
                    now_ms=now_ms
                    stop_aria=stop_aria
                    is_stopping=is_stopping
                    on_stop=on_stop
                />
            </div>
            <div
                class="pl-[9.5px] text-[11.7px] leading-[1.35] flex items-center gap-1 min-w-0"
                title=move || item.with(|cur| cur.as_ref().map_or_else(String::new, |d| d.subtitle.clone()))
            >
                <Show when=move || is_completed.get()>
                    <span class="text-done inline-flex flex-none" aria-hidden="true">
                        <IconCheck class="!w-3 !h-3" />
                    </span>
                </Show>
                <span class=move || subtitle_class(status.get())>
                    {move || item.with(|cur| cur.as_ref().map_or_else(String::new, |d| d.subtitle.clone()))}
                </span>
            </div>
        </div>
    }
}

#[component]
pub(in crate::manager) fn SubagentStopButton(
    subagent_id: i64,
    #[prop(into)] aria_label: Signal<String>,
    is_stopping: Memo<bool>,
    on_stop: Callback<i64>,
) -> impl IntoView {
    view! {
        <button
            type="button"
            aria-label=move || aria_label.get()
            disabled=move || is_stopping.get()
            class=GHOST_DANGER_STOP_CLASS
            on:click=move |event| {
                event.stop_propagation();
                on_stop.run(subagent_id);
            }
        >
            <span class=move || {
                if is_stopping.get() {
                    ShimmerMode::Live.text_class()
                } else {
                    ""
                }
            }>
                {move || if is_stopping.get() { "Stopping\u{2026}" } else { "Stop" }}
            </span>
        </button>
    }
}

fn render_subagent_spine_node(status: ManagerSubagentStatus) -> AnyView {
    match status {
        ManagerSubagentStatus::Running => view! {
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-info-bg text-info shadow-[inset_0_0_0_1px_var(--info-ring)] flex-none"
                aria-hidden="true"
            >
                <IconBot class="!w-3.5 !h-3.5" />
            </span>
        }
        .into_any(),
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

const fn subtitle_class(status: ManagerSubagentStatus) -> &'static str {
    match status {
        ManagerSubagentStatus::Running => "bs-shimmer-live truncate min-w-0",
        ManagerSubagentStatus::Failed => "text-danger-text/90 truncate min-w-0",
        ManagerSubagentStatus::Stopped => "text-text-faint truncate min-w-0",
        ManagerSubagentStatus::Completed | ManagerSubagentStatus::Unknown => {
            "text-text-muted truncate min-w-0"
        }
    }
}
