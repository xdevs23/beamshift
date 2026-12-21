// SPDX-License-Identifier: AGPL-3.0-only

mod background_drawer;
mod background_panel;
mod drawer_shell;
mod extract;
mod filter_bar;
mod model;
mod scroll_fade;
mod strip;
mod subagent_panel;
#[cfg(test)]
mod tests;
mod tray;
mod workflow_panel;

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    ManagerBlockDto, ManagerStreamKind, ManagerStreamingTailDto, ManagerSubagentDto,
    ManagerSubagentStatus, ManagerToolKind,
};
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::Window;

use crate::float_convert::float_to_u64;
use crate::harness_consent::HarnessConsentCtx;
use crate::manager::subagents::resolve_subagent_harness_name;
use crate::manager::tool_view::ToolRunStatus;

use background_drawer::BackgroundTaskDrawer;
use extract::{extract_background_tasks, partition_subagents};
use model::{ActivityConcern, ActivityTrayState, active_concerns};
use strip::ActivityLiveStrip;
use tray::ActivityTray;

pub(in crate::manager) use drawer_shell::{
    setup_modal_drawer_focus_and_keys, trigger_copy_with_feedback,
};

const ELAPSED_TICK_MS: i32 = 1_000;

#[derive(Clone, Copy)]
pub struct ActivityViewerCtx {
    pub project_id: Memo<String>,
    pub conversation_id: Memo<Option<i64>>,
    pub subagents: Memo<Vec<ManagerSubagentDto>>,
    pub blocks: Memo<Vec<ManagerBlockDto>>,
    pub streaming_tails: Memo<Vec<ManagerStreamingTailDto>>,
    pub is_turn_running: Memo<bool>,
    pub stopping_subagent_ids: RwSignal<HashSet<i64>>,
    pub inspected_subagent_id: RwSignal<Option<i64>>,
    pub on_inspect_subagent: Callback<i64>,
    pub on_stop_subagent: Callback<i64>,
}

fn current_unix_ms() -> i64 {
    let raw = float_to_u64(js_sys::Date::now());
    i64::try_from(raw).unwrap_or(i64::MAX)
}

struct LiveClockGuard {
    window: Window,
    interval_id: i32,
    callback: Option<Closure<dyn FnMut()>>,
}

impl Drop for LiveClockGuard {
    fn drop(&mut self) {
        self.window.clear_interval_with_handle(self.interval_id);
        drop(self.callback.take());
    }
}

fn attach_live_clock(set_now_ms: WriteSignal<i64>) -> Option<LiveClockGuard> {
    let window = web_sys::window()?;
    let callback = Closure::<dyn FnMut()>::new(move || {
        if !set_now_ms.is_disposed() {
            set_now_ms.set(current_unix_ms());
        }
    });
    match window.set_interval_with_callback_and_timeout_and_arguments_0(
        callback.as_ref().unchecked_ref(),
        ELAPSED_TICK_MS,
    ) {
        Ok(interval_id) => Some(LiveClockGuard {
            window,
            interval_id,
            callback: Some(callback),
        }),
        Err(err) => {
            web_sys::console::warn_2(&"activity elapsed clock attach failed".into(), &err);
            None
        }
    }
}

fn setup_activity_effects(
    ctx: ActivityViewerCtx,
    concerns: Memo<Vec<ActivityConcern>>,
    has_running: Memo<bool>,
    tray_state: RwSignal<ActivityTrayState>,
    inspected_bg_id: RwSignal<Option<String>>,
    stream_start_times: StoredValue<HashMap<String, i64>>,
    set_now_ms: WriteSignal<i64>,
) {
    let reconcile_open = Effect::new(move |_| {
        let active = concerns.get();
        tray_state.maybe_update(|state| {
            let before = *state;
            state.reconcile(&active);
            *state != before
        });
    });

    let reset_on_context_change = Effect::new(move |prev: Option<(String, Option<i64>)>| {
        let current = (ctx.project_id.get(), ctx.conversation_id.get());
        if let Some(previous) = prev
            && previous != current
        {
            tray_state.set(ActivityTrayState::default());
            inspected_bg_id.set(None);
            stream_start_times.update_value(HashMap::clear);
        }
        current
    });

    let clock_guard = StoredValue::new_local(Option::<LiveClockGuard>::None);
    let sync_clock = Effect::new(move |_| {
        let running = has_running.get();
        if running {
            set_now_ms.set(current_unix_ms());
            if clock_guard.with_value(Option::is_none) {
                clock_guard.set_value(attach_live_clock(set_now_ms));
            }
        } else if clock_guard.with_value(Option::is_some) {
            clock_guard.set_value(None);
        }
    });

    on_cleanup(move || {
        reconcile_open.stop();
        reset_on_context_change.stop();
        sync_clock.stop();
        clock_guard.set_value(None);
    });
}

#[derive(Clone, Copy)]
struct DerivedActivityState {
    standalone_subagents: Memo<Vec<model::ActivitySubagentItem>>,
    workflows: Memo<Vec<model::ActivityWorkflow>>,
    background_tasks: Memo<Vec<model::ActivityBackgroundTask>>,
    concerns: Memo<Vec<ActivityConcern>>,
    has_running: Memo<bool>,
}

fn derive_activity_state(
    ctx: ActivityViewerCtx,
    consent: Option<HarnessConsentCtx>,
    stream_start_times: StoredValue<HashMap<String, i64>>,
) -> DerivedActivityState {
    let partition = Memo::new(move |_| {
        ctx.subagents.with(|list| {
            partition_subagents(list, &|hid| resolve_subagent_harness_name(consent, hid))
        })
    });
    let standalone_subagents = Memo::new(move |_| partition.with(|part| part.standalone.clone()));
    let workflows = Memo::new(move |_| partition.with(|part| part.workflows.clone()));
    let command_streaming_tails = Memo::new(move |_| {
        ctx.streaming_tails.with(|tails| {
            tails
                .iter()
                .filter(|tail| {
                    matches!(
                        &tail.kind,
                        ManagerStreamKind::ToolCall { presentation, .. }
                            if presentation.kind == ManagerToolKind::Command
                    )
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let background_tasks = Memo::new(move |_| {
        let running = ctx.is_turn_running.get();
        ctx.blocks.with(|blocks| {
            command_streaming_tails.with(|tails| {
                stream_start_times
                    .try_update_value(|starts| {
                        extract_background_tasks(blocks, tails, running, starts)
                    })
                    .unwrap_or_default()
            })
        })
    });
    let concerns = Memo::new(move |_| {
        active_concerns(
            standalone_subagents.with(Vec::len),
            workflows.with(Vec::len),
            background_tasks.with(Vec::len),
        )
    });
    let has_running = Memo::new(move |_| {
        ctx.subagents.with(|list| {
            list.iter()
                .any(|item| item.status == ManagerSubagentStatus::Running)
        }) || background_tasks.with(|list| {
            list.iter()
                .any(|item| item.status == ToolRunStatus::Running)
        })
    });
    DerivedActivityState {
        standalone_subagents,
        workflows,
        background_tasks,
        concerns,
        has_running,
    }
}

#[component]
pub fn ActivityViewer(ctx: ActivityViewerCtx) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let tray_state = RwSignal::new(ActivityTrayState::default());
    let inspected_bg_id = RwSignal::new(Option::<String>::None);
    let stream_start_times = StoredValue::new(HashMap::<String, i64>::new());
    let (now_ms, set_now_ms) = signal(current_unix_ms());
    let derived = derive_activity_state(ctx, consent, stream_start_times);

    setup_activity_effects(
        ctx,
        derived.concerns,
        derived.has_running,
        tray_state,
        inspected_bg_id,
        stream_start_times,
        set_now_ms,
    );

    let open_concern = Memo::new(move |_| tray_state.get().open_concern);
    let drawer_open = Memo::new(move |_| {
        ctx.inspected_subagent_id.with(Option::is_some) || inspected_bg_id.with(Option::is_some)
    });
    let on_toggle = Callback::new(move |concern: ActivityConcern| {
        tray_state.update(|state| state.toggle(concern));
    });
    let on_close_tray = Callback::new(move |()| {
        tray_state.update(ActivityTrayState::collapse);
    });
    let on_inspect_background = Callback::new(move |task_id: String| {
        inspected_bg_id.set(Some(task_id));
    });

    view! {
        <Show when=move || !derived.concerns.with(Vec::is_empty)>
            <section
                class="flex-[0_1_auto] min-h-0 flex flex-col gap-1.5"
                aria-label="Live activity"
            >
                <ActivityTray
                    open_concern=open_concern
                    drawer_open=drawer_open
                    standalone_subagents=derived.standalone_subagents
                    workflows=derived.workflows
                    background_tasks=derived.background_tasks
                    now_ms=now_ms
                    stopping_ids=ctx.stopping_subagent_ids
                    on_inspect_subagent=ctx.on_inspect_subagent
                    on_stop_subagent=ctx.on_stop_subagent
                    on_inspect_background=on_inspect_background
                    on_close=on_close_tray
                />
                <ActivityLiveStrip
                    concerns=derived.concerns
                    standalone_subagents=derived.standalone_subagents
                    workflows=derived.workflows
                    background_tasks=derived.background_tasks
                    open_concern=open_concern
                    on_toggle=on_toggle
                />
            </section>
        </Show>
        <BackgroundTaskDrawer
            inspected_id=inspected_bg_id
            tasks=derived.background_tasks
            now_ms=now_ms
        />
    }
}
