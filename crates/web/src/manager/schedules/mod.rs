// SPDX-License-Identifier: AGPL-3.0-only

mod card;
mod form;
mod form_request;
mod format;
#[cfg(test)]
mod tests;

use beamshift_contracts::{ManagerCatalogResponse, ManagerConversationDto, ScheduleDto};
use leptos::html::Button;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use crate::api;
use crate::icons::{IconClock, IconClose, IconLoaderCircle, IconPlus};
use crate::manager::pickers::attach_window_escape;
use crate::manager::railbar::focus_html_element;
use crate::manager::schedules::card::{ScheduleCard, ScheduleCardActions, build_card_actions};
use crate::manager::schedules::form::CreateScheduleForm;
use crate::manager::schedules::format::{
    ScheduleCounts, ScheduleScope, count_schedules, filter_schedules, resolve_scope,
};
use crate::styles::{POP_SHEET, SEGMENT_GROUP, SEGMENT_OPTION};

#[derive(Clone, Copy)]
pub(in crate::manager) struct SchedulesControlCtx {
    pub(in crate::manager) project_id: Memo<String>,
    pub(in crate::manager) active_conversation: Memo<Option<ManagerConversationDto>>,
    pub(in crate::manager) catalog: ReadSignal<Option<ManagerCatalogResponse>>,
    pub(in crate::manager) schedules_rev: ReadSignal<u64>,
    pub(in crate::manager) open: RwSignal<bool>,
    pub(in crate::manager) on_open_toggle: Callback<()>,
}

#[must_use]
pub(super) const fn is_latest_request_seq(current: Option<u64>, expected: u64) -> bool {
    matches!(current, Some(active) if active == expected)
}

#[component]
pub(in crate::manager) fn SchedulesControl(ctx: SchedulesControlCtx) -> impl IntoView {
    let trigger_ref = NodeRef::<Button>::new();
    let schedules = RwSignal::new(Vec::<ScheduleDto>::new());
    let loading = RwSignal::new(false);
    let load_error = RwSignal::new(Option::<String>::None);
    let req_seq = RwSignal::new(0_u64);
    let busy_ids = RwSignal::new(Vec::<i64>::new());
    let row_errors = RwSignal::new(Vec::<(i64, String)>::new());
    let creating = RwSignal::new(false);
    let preferred_scope = RwSignal::new(ScheduleScope::ThisChat);

    let active_conversation_id = Memo::new(move |_| {
        ctx.active_conversation
            .with(|conv| conv.as_ref().map(|c| c.id))
    });

    let loader_ctx = SchedulesLoaderCtx {
        project_id: ctx.project_id,
        schedules_rev: ctx.schedules_rev,
        req_seq,
        schedules,
        loading,
        load_error,
        busy_ids,
        row_errors,
    };
    setup_schedules_loader(loader_ctx);

    let reset_on_close = Effect::new(move |_| {
        if !ctx.open.get() {
            creating.set(false);
        }
    });
    let reset_create_on_chat_change = Effect::new(move |previous: Option<Option<i64>>| {
        let current = active_conversation_id.get();
        if previous.is_some_and(|prev| prev != current) {
            creating.set(false);
        }
        current
    });
    on_cleanup(move || {
        reset_on_close.stop();
        reset_create_on_chat_change.stop();
    });

    let counts = Memo::new(move |_| {
        let active_cid = active_conversation_id.get();
        schedules.with(|list| count_schedules(list, active_cid))
    });

    let effective_scope =
        Memo::new(move |_| resolve_scope(preferred_scope.get(), active_conversation_id.get()));

    let visible_schedules = Memo::new(move |_| {
        let scope = effective_scope.get();
        let active_cid = active_conversation_id.get();
        schedules.with(|list| filter_schedules(list, scope, active_cid))
    });

    let actions = build_card_actions(schedules, busy_ids, row_errors);

    view! {
        <div class="relative inline-flex items-center flex-none">
            <SchedulesTriggerButton
                trigger_ref=trigger_ref
                open=ctx.open
                counts=counts
                on_toggle=ctx.on_open_toggle
            />
            <Show when=move || ctx.open.get()>
                <SchedulesPopover
                    ctx=ctx
                    trigger_ref=trigger_ref
                    active_conversation_id=active_conversation_id
                    counts=counts
                    effective_scope=effective_scope
                    preferred_scope=preferred_scope
                    schedules=schedules
                    visible_schedules=visible_schedules
                    loading=loading
                    load_error=load_error
                    creating=creating
                    actions=actions
                />
            </Show>
        </div>
    }
}

#[component]
fn SchedulesTriggerButton(
    trigger_ref: NodeRef<Button>,
    open: RwSignal<bool>,
    counts: Memo<ScheduleCounts>,
    on_toggle: Callback<()>,
) -> impl IntoView {
    view! {
        <button
            node_ref=trigger_ref
            type="button"
            aria-haspopup="dialog"
            aria-expanded=move || if open.get() { "true" } else { "false" }
            class="h-7 px-2.5 rounded-[8px] bg-surface/80 hover:bg-surface-hi shadow-[inset_0_0_0_1px_var(--border)] inline-flex items-center gap-1.5 text-[12px] font-medium text-text-muted hover:text-text-strong cursor-pointer transition-colors flex-none"
            on:click=move |_| on_toggle.run(())
        >
            <IconClock class="!w-3.5 !h-3.5 flex-none" />
            <span>"Schedules"</span>
            {move || {
                let current = counts.get();
                view! {
                    {(current.active > 0).then(|| view! {
                        <span class="min-w-[17px] h-[17px] px-1 rounded-[5px] bg-hover text-[10.5px] font-semibold text-text tabular-nums grid place-items-center">
                            {current.active}
                        </span>
                    })}
                    {(current.failed_paused > 0).then(|| view! {
                        <span
                            class="min-w-[17px] h-[17px] px-1 rounded-[5px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[10.5px] font-semibold tabular-nums inline-flex items-center gap-1"
                            title=format!("{} failed schedule(s) paused", current.failed_paused)
                        >
                            <span class="w-1.5 h-1.5 rounded-full bg-danger-text flex-none" aria-hidden="true"></span>
                            <span>{current.failed_paused}</span>
                        </span>
                    })}
                }
            }}
        </button>
    }
}

#[component]
fn SchedulesPopover(
    ctx: SchedulesControlCtx,
    trigger_ref: NodeRef<Button>,
    active_conversation_id: Memo<Option<i64>>,
    counts: Memo<ScheduleCounts>,
    effective_scope: Memo<ScheduleScope>,
    preferred_scope: RwSignal<ScheduleScope>,
    schedules: RwSignal<Vec<ScheduleDto>>,
    visible_schedules: Memo<Vec<ScheduleDto>>,
    loading: RwSignal<bool>,
    load_error: RwSignal<Option<String>>,
    creating: RwSignal<bool>,
    actions: ScheduleCardActions,
) -> impl IntoView {
    let close_btn_ref = NodeRef::<Button>::new();

    let focus_on_open = Effect::new(move |focused: Option<bool>| {
        if focused == Some(true) {
            return true;
        }
        if close_btn_ref.get().is_some() {
            focus_html_element(&close_btn_ref, false, "schedules close");
            return true;
        }
        false
    });
    on_cleanup(move || focus_on_open.stop());

    attach_window_escape(Callback::new(move |()| {
        if creating.get_untracked() {
            creating.set(false);
        } else {
            ctx.open.set(false);
            focus_html_element(&trigger_ref, false, "schedules trigger");
        }
    }));

    let on_created = Callback::new(move |created: ScheduleDto| {
        creating.set(false);
        schedules.update(|list| {
            if let Some(slot) = list.iter_mut().find(|item| item.id == created.id) {
                *slot = created;
            } else {
                list.push(created);
            }
        });
    });
    let on_cancel_create = Callback::new(move |()| creating.set(false));

    view! {
        <div
            class=format!(
                "{POP_SHEET} absolute top-[calc(100%+6px)] right-0 max-sm:fixed max-sm:top-[calc(var(--mobile-top-bar-h)+47px)] max-sm:left-3 max-sm:right-3 w-[min(460px,calc(100vw-24px))] max-sm:w-auto max-h-[min(72vh,560px)] flex flex-col overflow-hidden z-[65]"
            )
            role="dialog"
            aria-label="Schedules"
        >
            <div class="flex-none flex items-center justify-between gap-2 px-3 py-2.5 border-b border-border/80">
                <div class="flex items-center gap-1.5 min-w-0">
                    <IconClock class="!w-3.5 !h-3.5 text-text-muted flex-none" />
                    <h2 class="text-[13px] font-semibold text-text-strong truncate">"Schedules"</h2>
                </div>
                <div class="flex items-center gap-1 flex-none">
                    <button
                        type="button"
                        class="h-7 px-2 rounded-[7px] bg-surface-hi hover:bg-active shadow-[inset_0_0_0_1px_var(--border)] inline-flex items-center gap-1 text-[11.5px] font-medium text-text hover:text-text-strong cursor-pointer transition-colors"
                        on:click=move |_| creating.update(|mode| *mode = !*mode)
                    >
                        <Show
                            when=move || creating.get()
                            fallback=|| view! {
                                <IconPlus class="!w-3 !h-3 [stroke-width:2]" />
                                <span>"New schedule"</span>
                            }
                        >
                            <span>"Back to list"</span>
                        </Show>
                    </button>
                    <button
                        node_ref=close_btn_ref
                        type="button"
                        class="w-7 h-7 rounded-[7px] grid place-items-center text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                        aria-label="Close schedules"
                        title="Close"
                        on:click=move |_| {
                            ctx.open.set(false);
                            focus_html_element(&trigger_ref, false, "schedules trigger");
                        }
                    >
                        <IconClose class="!w-3.5 !h-3.5" />
                    </button>
                </div>
            </div>

            <div class="flex-1 min-h-0 overflow-y-auto p-3 flex flex-col gap-2.5">
                <Show
                    when=move || creating.get()
                    fallback=move || view! {
                        <SchedulesListView
                            active_conversation_id=active_conversation_id
                            counts=counts
                            effective_scope=effective_scope
                            preferred_scope=preferred_scope
                            visible_schedules=visible_schedules
                            loading=loading
                            load_error=load_error
                            actions=actions
                        />
                    }
                >
                    <CreateScheduleForm
                        project_id=ctx.project_id
                        target_conversation_id=active_conversation_id.get_untracked()
                        catalog=ctx.catalog
                        on_created=on_created
                        on_cancel=on_cancel_create
                    />
                </Show>
            </div>
        </div>
    }
}

#[component]
fn SchedulesListView(
    active_conversation_id: Memo<Option<i64>>,
    counts: Memo<ScheduleCounts>,
    effective_scope: Memo<ScheduleScope>,
    preferred_scope: RwSignal<ScheduleScope>,
    visible_schedules: Memo<Vec<ScheduleDto>>,
    loading: RwSignal<bool>,
    load_error: RwSignal<Option<String>>,
    actions: ScheduleCardActions,
) -> impl IntoView {
    let visible_schedule_ids = Memo::new(move |_| {
        visible_schedules.with(|list| list.iter().map(|item| item.id).collect::<Vec<_>>())
    });

    view! {
        <div class=SEGMENT_GROUP role="tablist" aria-label="Schedule scope">
            <Show when=move || active_conversation_id.get().is_some()>
                <button
                    type="button"
                    role="tab"
                    aria-selected=move || if effective_scope.get() == ScheduleScope::ThisChat { "true" } else { "false" }
                    aria-controls="schedules-tabpanel"
                    class=format!("{SEGMENT_OPTION} !h-7 !text-[11.5px] inline-flex items-center justify-center gap-1.5")
                    on:click=move |_| preferred_scope.set(ScheduleScope::ThisChat)
                >
                    <span>"This chat"</span>
                    <span class="px-1 rounded bg-hover text-[10.5px] tabular-nums text-text-muted">
                        {move || counts.get().this_chat}
                    </span>
                </button>
            </Show>
            <button
                type="button"
                role="tab"
                aria-selected=move || if effective_scope.get() == ScheduleScope::Project { "true" } else { "false" }
                aria-controls="schedules-tabpanel"
                class=format!("{SEGMENT_OPTION} !h-7 !text-[11.5px] inline-flex items-center justify-center gap-1.5")
                on:click=move |_| preferred_scope.set(ScheduleScope::Project)
            >
                <span>"Project"</span>
                <span class="px-1 rounded bg-hover text-[10.5px] tabular-nums text-text-muted">
                    {move || counts.get().project}
                </span>
            </button>
        </div>

        <div id="schedules-tabpanel" role="tabpanel" class="flex flex-col gap-2.5">
            {move || load_error.get().map(|err_text| view! {
                <p
                    class="px-2.5 py-2 rounded-[8px] bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] text-[11.5px] leading-[1.4]"
                    role="alert"
                >
                    {err_text}
                </p>
            })}

            <Show when=move || loading.get() && visible_schedules.with(Vec::is_empty)>
                <div class="py-6 flex items-center justify-center gap-2 text-[12px] text-text-muted">
                    <IconLoaderCircle class="!w-3.5 !h-3.5 animate-spin" />
                    <span>"Loading schedules…"</span>
                </div>
            </Show>

            <Show when=move || !loading.get() && visible_schedules.with(Vec::is_empty)>
                <div class="py-6 px-3 text-center flex flex-col items-center gap-1 text-[12px] text-text-muted">
                    <p class="font-medium text-text">
                        {move || match effective_scope.get() {
                            ScheduleScope::ThisChat => "No schedules for this chat yet.",
                            ScheduleScope::Project => "No schedules for this project yet.",
                        }}
                    </p>
                    <p class="text-[11.5px] text-text-muted max-w-[34ch] leading-relaxed">
                        "Create a schedule to wake this conversation or start a new manager chat automatically."
                    </p>
                </div>
            </Show>

            <div class="flex flex-col gap-2">
                <For
                    each=move || visible_schedule_ids.get()
                    key=|schedule_id| *schedule_id
                    let:schedule_id
                >
                    <ScheduleCard
                        schedule_id=schedule_id
                        schedules=visible_schedules
                        actions=actions
                    />
                </For>
            </div>
        </div>
    }
}

#[derive(Clone, Copy)]
struct SchedulesLoaderCtx {
    project_id: Memo<String>,
    schedules_rev: ReadSignal<u64>,
    req_seq: RwSignal<u64>,
    schedules: RwSignal<Vec<ScheduleDto>>,
    loading: RwSignal<bool>,
    load_error: RwSignal<Option<String>>,
    busy_ids: RwSignal<Vec<i64>>,
    row_errors: RwSignal<Vec<(i64, String)>>,
}

fn setup_schedules_loader(ctx: SchedulesLoaderCtx) {
    let loader = Effect::new(move |previous_project: Option<String>| {
        let pid = ctx.project_id.get();
        ctx.schedules_rev.track();
        if previous_project.as_deref() != Some(pid.as_str()) {
            ctx.schedules.set(Vec::new());
            ctx.load_error.set(None);
            ctx.busy_ids.set(Vec::new());
            ctx.row_errors.set(Vec::new());
        }
        let seq = ctx.req_seq.get_untracked().wrapping_add(1);
        ctx.req_seq.set(seq);
        if pid.is_empty() {
            ctx.loading.set(false);
            ctx.load_error.set(None);
            return pid;
        }
        ctx.loading.set(true);
        let target_pid = pid.clone();
        spawn_local(async move {
            let outcome = api::list_project_schedules(&target_pid).await;
            if !is_latest_request_seq(ctx.req_seq.try_get_untracked(), seq)
                || ctx.schedules.is_disposed()
            {
                return;
            }
            ctx.loading.set(false);
            match outcome {
                Ok(resp) => {
                    ctx.load_error.set(None);
                    ctx.schedules.set(resp.schedules);
                }
                Err(err) => {
                    ctx.load_error.set(Some(err.to_string()));
                }
            }
        });
        pid
    });
    on_cleanup(move || loader.stop());
}
