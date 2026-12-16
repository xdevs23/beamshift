// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ScheduleDto, ScheduleOutcomeKindWire, ScheduleStatusChangeWire, ScheduleStatusWire,
    UpdateScheduleRequest,
};
use http::StatusCode;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api::{self, ClientApiError};
use crate::icons::{
    IconAlertCircle, IconCircleCheck, IconCircleX, IconFolder, IconLoaderCircle, IconMessageSquare,
    IconPause, IconPlay, IconTrash,
};
use crate::manager::schedules::format::{
    format_fires, format_schedule_timestamp_utc, format_trigger, outcome_presentation,
    schedule_title, status_presentation, target_pill_label,
};

#[derive(Clone, Copy)]
pub(super) struct ScheduleCardActions {
    pub(super) busy_ids: RwSignal<Vec<i64>>,
    pub(super) row_errors: RwSignal<Vec<(i64, String)>>,
    pub(super) on_pause: Callback<i64>,
    pub(super) on_resume: Callback<i64>,
    pub(super) on_delete: Callback<i64>,
}

fn is_schedule_not_found(err: &ClientApiError) -> bool {
    matches!(
        err,
        ClientApiError::Server { status, code, .. }
            if *status == StatusCode::NOT_FOUND.as_u16()
                || code.as_deref() == Some("schedule_not_found")
    )
}

fn try_mark_busy(busy_ids: RwSignal<Vec<i64>>, schedule_id: i64) -> bool {
    let mut started = false;
    busy_ids.maybe_update(|ids| {
        if ids.contains(&schedule_id) {
            false
        } else {
            ids.push(schedule_id);
            started = true;
            true
        }
    });
    started
}

fn clear_busy(busy_ids: RwSignal<Vec<i64>>, schedule_id: i64) {
    busy_ids.maybe_update(|ids| {
        let before = ids.len();
        ids.retain(|id| *id != schedule_id);
        ids.len() != before
    });
}

fn clear_row_error(row_errors: RwSignal<Vec<(i64, String)>>, schedule_id: i64) {
    row_errors.maybe_update(|entries| {
        let before = entries.len();
        entries.retain(|entry| entry.0 != schedule_id);
        entries.len() != before
    });
}

fn set_row_error(row_errors: RwSignal<Vec<(i64, String)>>, schedule_id: i64, message: String) {
    row_errors.update(|entries| {
        entries.retain(|entry| entry.0 != schedule_id);
        entries.push((schedule_id, message));
    });
}

pub(super) fn build_card_actions(
    schedules: RwSignal<Vec<ScheduleDto>>,
    busy_ids: RwSignal<Vec<i64>>,
    row_errors: RwSignal<Vec<(i64, String)>>,
) -> ScheduleCardActions {
    let run_status_change = move |schedule_id: i64, change: ScheduleStatusChangeWire| {
        if !try_mark_busy(busy_ids, schedule_id) {
            return;
        }
        clear_row_error(row_errors, schedule_id);
        spawn_local(async move {
            let req = UpdateScheduleRequest {
                status: Some(change),
                ..UpdateScheduleRequest::default()
            };
            let outcome = api::update_schedule(schedule_id, &req).await;
            if busy_ids.is_disposed() {
                return;
            }
            clear_busy(busy_ids, schedule_id);
            match outcome {
                Ok(updated) => {
                    schedules.update(|list| {
                        if let Some(slot) = list.iter_mut().find(|item| item.id == updated.id) {
                            *slot = updated;
                        }
                    });
                }
                Err(err) if is_schedule_not_found(&err) => {
                    schedules.update(|list| list.retain(|item| item.id != schedule_id));
                }
                Err(err) => {
                    set_row_error(row_errors, schedule_id, err.to_string());
                }
            }
        });
    };

    let on_pause = Callback::new(move |schedule_id: i64| {
        run_status_change(schedule_id, ScheduleStatusChangeWire::Pause);
    });
    let on_resume = Callback::new(move |schedule_id: i64| {
        run_status_change(schedule_id, ScheduleStatusChangeWire::Resume);
    });
    let on_delete = Callback::new(move |schedule_id: i64| {
        if !try_mark_busy(busy_ids, schedule_id) {
            return;
        }
        clear_row_error(row_errors, schedule_id);
        spawn_local(async move {
            let outcome = api::delete_schedule(schedule_id).await;
            if busy_ids.is_disposed() {
                return;
            }
            clear_busy(busy_ids, schedule_id);
            match outcome {
                Ok(()) => {
                    schedules.update(|list| list.retain(|item| item.id != schedule_id));
                }
                Err(err) if is_schedule_not_found(&err) => {
                    schedules.update(|list| list.retain(|item| item.id != schedule_id));
                }
                Err(err) => {
                    set_row_error(row_errors, schedule_id, err.to_string());
                }
            }
        });
    });

    ScheduleCardActions {
        busy_ids,
        row_errors,
        on_pause,
        on_resume,
        on_delete,
    }
}

#[derive(Clone, Copy)]
struct CardSignals {
    status: Memo<ScheduleStatusWire>,
    title: Memo<String>,
    target_pill: Memo<(bool, String)>,
    prompt_preview: Memo<Option<String>>,
    trigger_text: Memo<String>,
    next_fire_text: Memo<Option<String>>,
    fires_text: Memo<String>,
    outcome_info: Memo<Option<(beamshift_contracts::ScheduleOutcomeDto, u32)>>,
    is_busy: Memo<bool>,
    row_error: Memo<Option<String>>,
}

fn derive_card_signals(
    schedule_id: i64,
    schedules: Memo<Vec<ScheduleDto>>,
    actions: ScheduleCardActions,
) -> CardSignals {
    let schedule = Memo::new(move |_| {
        schedules.with(|list| list.iter().find(|item| item.id == schedule_id).cloned())
    });
    let status = Memo::new(move |_| {
        schedule.with(|item| {
            item.as_ref()
                .map_or(ScheduleStatusWire::Unknown, |dto| dto.status)
        })
    });
    let title = Memo::new(move |_| {
        schedule.with(|item| {
            item.as_ref()
                .map_or_else(|| format!("Schedule #{schedule_id}"), schedule_title)
        })
    });
    let target_pill = Memo::new(move |_| {
        schedule.with(|item| {
            item.as_ref()
                .map_or_else(|| (false, String::from("Project")), target_pill_label)
        })
    });
    let prompt_preview = Memo::new(move |_| {
        let current_title = title.get();
        schedule.with(|item| {
            item.as_ref()
                .and_then(|dto| dto.action.prompt())
                .map(str::trim)
                .filter(|text| !text.is_empty() && *text != current_title)
                .map(str::to_owned)
        })
    });
    let trigger_text = Memo::new(move |_| {
        schedule.with(|item| {
            item.as_ref()
                .map_or_else(String::new, |dto| format_trigger(&dto.trigger))
        })
    });
    let next_fire_text = Memo::new(move |_| {
        schedule.with(|item| {
            item.as_ref()
                .and_then(|dto| dto.next_fire_at)
                .and_then(format_schedule_timestamp_utc)
        })
    });
    let fires_text = Memo::new(move |_| {
        schedule.with(|item| {
            item.as_ref().map_or_else(String::new, |dto| {
                format_fires(dto.fire_count, dto.max_fires)
            })
        })
    });
    let outcome_info = Memo::new(move |_| {
        schedule.with(|item| {
            item.as_ref().and_then(|dto| {
                dto.last_outcome
                    .clone()
                    .map(|outcome| (outcome, dto.consecutive_failures))
            })
        })
    });
    let is_busy = Memo::new(move |_| actions.busy_ids.with(|ids| ids.contains(&schedule_id)));
    let row_error = Memo::new(move |_| {
        actions.row_errors.with(|entries| {
            entries
                .iter()
                .find(|entry| entry.0 == schedule_id)
                .map(|entry| entry.1.clone())
        })
    });
    CardSignals {
        status,
        title,
        target_pill,
        prompt_preview,
        trigger_text,
        next_fire_text,
        fires_text,
        outcome_info,
        is_busy,
        row_error,
    }
}

#[component]
pub(super) fn ScheduleCard(
    schedule_id: i64,
    schedules: Memo<Vec<ScheduleDto>>,
    actions: ScheduleCardActions,
) -> impl IntoView {
    let sig = derive_card_signals(schedule_id, schedules, actions);

    view! {
        <div class="rounded-[11px] bg-surface/85 shadow-[inset_0_0_0_1px_var(--border)] p-2.5 flex flex-col gap-1.5">
            <div class="flex items-start justify-between gap-2">
                <div class="min-w-0 flex-1 flex flex-col gap-1">
                    <div class="flex items-center gap-1.5 flex-wrap min-w-0">
                        <span class="text-[12.5px] font-semibold text-text-strong truncate max-w-full">
                            {move || sig.title.get()}
                        </span>
                        {move || {
                            let info = status_presentation(sig.status.get());
                            view! {
                                <span class=format!(
                                    "h-[18px] px-1.5 rounded-[5px] text-[10.5px] font-semibold inline-flex items-center whitespace-nowrap flex-none {}",
                                    info.badge_class
                                )>
                                    {info.label}
                                </span>
                            }
                        }}
                        {move || {
                            let (is_chat_target, target_label) = sig.target_pill.get();
                            view! {
                                <span class="h-[18px] px-1.5 rounded-[5px] bg-hover text-[10.5px] font-medium text-text-muted inline-flex items-center gap-1 whitespace-nowrap flex-none">
                                    {if is_chat_target {
                                        view! { <IconMessageSquare class="!w-2.5 !h-2.5 flex-none" /> }.into_any()
                                    } else {
                                        view! { <IconFolder class="!w-2.5 !h-2.5 flex-none" /> }.into_any()
                                    }}
                                    <span>{target_label}</span>
                                </span>
                            }
                        }}
                    </div>
                    {move || sig.prompt_preview.get().map(|preview| view! {
                        <p class="text-[11.5px] text-text-muted line-clamp-2 break-words leading-[1.4]">
                            {preview}
                        </p>
                    })}
                </div>
                <CardControls
                    schedule_id=schedule_id
                    status=sig.status
                    is_busy=sig.is_busy
                    actions=actions
                />
            </div>

            <div class="flex items-center gap-x-2 gap-y-0.5 flex-wrap text-[11px] text-text-muted">
                <span class="font-mono text-text/90">{move || sig.trigger_text.get()}</span>
                <span class="text-text-faint" aria-hidden="true">"·"</span>
                <span class="tabular-nums">{move || sig.fires_text.get()}</span>
                {move || sig.next_fire_text.get().map(|next_text| view! {
                    <span class="text-text-faint" aria-hidden="true">"·"</span>
                    <span class="font-mono tabular-nums">{format!("Next: {next_text}")}</span>
                })}
            </div>

            {move || sig.outcome_info.get().map(|(outcome, consecutive_failures)| view! {
                <OutcomeRow
                    kind=outcome.kind
                    detail=outcome.detail
                    consecutive_failures=consecutive_failures
                />
            })}

            {move || sig.row_error.get().map(|err_text| view! {
                <p
                    class="px-2 py-1 rounded-[7px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[11px] leading-[1.4] break-words"
                    role="alert"
                >
                    {err_text}
                </p>
            })}
        </div>
    }
}

#[component]
fn CardControls(
    schedule_id: i64,
    status: Memo<ScheduleStatusWire>,
    is_busy: Memo<bool>,
    actions: ScheduleCardActions,
) -> impl IntoView {
    let icon_btn_cls = "w-7 h-7 max-md:w-9 max-md:h-9 rounded-[7px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus";
    let delete_btn_cls = "w-7 h-7 max-md:w-9 max-md:h-9 rounded-[7px] grid place-items-center text-text-faint hover:bg-danger-bg hover:text-danger-text transition-colors cursor-pointer disabled:opacity-40 disabled:cursor-default focus-visible:outline-2 focus-visible:outline-focus";
    let can_toggle = Memo::new(move |_| {
        matches!(
            status.get(),
            ScheduleStatusWire::Active
                | ScheduleStatusWire::Paused
                | ScheduleStatusWire::FailedPaused
        )
    });

    view! {
        <div class="flex items-center gap-0.5 flex-none">
            <Show when=move || is_busy.get()>
                <span
                    class="w-7 h-7 grid place-items-center text-text-muted"
                    role="status"
                    aria-label="Updating schedule"
                >
                    <IconLoaderCircle class="!w-3.5 !h-3.5 animate-spin" />
                </span>
            </Show>
            <Show when=move || can_toggle.get()>
                <button
                    type="button"
                    class=icon_btn_cls
                    title=move || if status.get() == ScheduleStatusWire::Active { "Pause schedule" } else { "Resume schedule" }
                    aria-label=move || if status.get() == ScheduleStatusWire::Active { "Pause schedule" } else { "Resume schedule" }
                    disabled=move || is_busy.get()
                    on:click=move |_| {
                        if status.get_untracked() == ScheduleStatusWire::Active {
                            actions.on_pause.run(schedule_id);
                        } else {
                            actions.on_resume.run(schedule_id);
                        }
                    }
                >
                    <Show
                        when=move || status.get() == ScheduleStatusWire::Active
                        fallback=|| view! { <IconPlay class="!w-3.5 !h-3.5" /> }
                    >
                        <IconPause class="!w-3.5 !h-3.5" />
                    </Show>
                </button>
            </Show>
            <button
                type="button"
                class=delete_btn_cls
                title="Delete schedule"
                aria-label="Delete schedule"
                disabled=move || is_busy.get()
                on:click=move |_| actions.on_delete.run(schedule_id)
            >
                <IconTrash class="!w-3.5 !h-3.5" />
            </button>
        </div>
    }
}

#[component]
fn OutcomeRow(
    kind: ScheduleOutcomeKindWire,
    detail: Option<String>,
    consecutive_failures: u32,
) -> impl IntoView {
    let info = outcome_presentation(kind);
    let detail_text = detail
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned);

    view! {
        <div class="flex items-start gap-1.5 pt-1 border-t border-border/70 text-[11px] leading-[1.4]">
            <span class=format!("mt-[1px] flex-none {}", info.text_class)>
                {match kind {
                    ScheduleOutcomeKindWire::Succeeded | ScheduleOutcomeKindWire::Coalesced => {
                        view! { <IconCircleCheck class="!w-3 !h-3" /> }.into_any()
                    }
                    ScheduleOutcomeKindWire::Failed => {
                        view! { <IconCircleX class="!w-3 !h-3" /> }.into_any()
                    }
                    ScheduleOutcomeKindWire::SkippedStopped
                    | ScheduleOutcomeKindWire::SkippedBusy
                    | ScheduleOutcomeKindWire::MisfiredSkipped
                    | ScheduleOutcomeKindWire::Unknown => {
                        view! { <IconAlertCircle class="!w-3 !h-3" /> }.into_any()
                    }
                }}
            </span>
            <div class="min-w-0 flex-1 flex items-center gap-1.5 flex-wrap">
                <span class=format!("font-medium {}", info.text_class)>{info.label}</span>
                {(consecutive_failures > 0).then(|| view! {
                    <span class="px-1.5 py-[1px] rounded bg-danger-bg text-danger-text text-[10px] font-semibold tabular-nums">
                        {format!("{consecutive_failures} consecutive")}
                    </span>
                })}
                {detail_text.map(|text| view! {
                    <span class="text-text-muted break-words">{text}</span>
                })}
            </div>
        </div>
    }
}
