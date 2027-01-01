// SPDX-License-Identifier: AGPL-3.0-only

mod background_drawer;
mod background_panel;
mod code_review_panel;
mod extract;
mod extract_subagents;
mod filter_bar;
mod model;
mod strip;
mod subagent_panel;
#[cfg(test)]
mod tests;
mod tray;
mod workflow_panel;

use std::collections::{HashMap, HashSet};

use beamshift_contracts::{
    ManagerBackgroundTaskDto, ManagerBlockDto, ManagerStreamKind, ManagerStreamingTailDto,
    ManagerSubagentDto,
};
use leptos::prelude::*;

use crate::harness_consent::HarnessConsentCtx;
use crate::live_clock::use_live_clock;
use crate::manager::subagents::{CodeReviewGroupSummary, resolve_subagent_harness_name};

use background_drawer::BackgroundTaskDrawer;
pub(super) use extract::{
    collect_backend_task_keys, is_background_command_tool, is_background_turn_boundary,
};
use extract::{extract_background_tasks, partition_subagents, reconcile_stream_start_times};
use model::active_concerns;
pub use model::{ActivityConcern, ActivityTrayState};
use strip::{ActivityLiveStrip, StripButtonRefs};
use tray::ActivityTray;

#[derive(Clone, Copy)]
pub struct ActivityViewerCtx {
    pub project_id: Memo<String>,
    pub conversation_id: Memo<Option<i64>>,
    pub snapshot_loaded: Memo<bool>,
    pub subagents: Memo<Vec<ManagerSubagentDto>>,
    pub blocks: Memo<Vec<ManagerBlockDto>>,
    pub streaming_tails: Memo<Vec<ManagerStreamingTailDto>>,
    pub background_tasks: Memo<Vec<ManagerBackgroundTaskDto>>,
    pub has_active_work: Memo<bool>,
    pub stopping_subagent_ids: RwSignal<HashSet<i64>>,
    pub stopping_review_group_ids: RwSignal<HashSet<i64>>,
    pub tray_state: RwSignal<ActivityTrayState>,
    pub inspected_bg_id: RwSignal<Option<String>>,
    pub higher_layer_open: Memo<bool>,
    pub on_inspect_subagent: Callback<i64>,
    pub on_stop_subagent: Callback<i64>,
    pub on_stop_review_group: Callback<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct StreamStartSnapshot {
    context: (String, Option<i64>),
    starts: HashMap<String, i64>,
}

fn setup_activity_effects(
    ctx: ActivityViewerCtx,
    derived: DerivedActivityState,
    stream_starts: RwSignal<StreamStartSnapshot>,
) {
    let reconcile_open = Effect::new(move |_| {
        if !ctx.snapshot_loaded.get() {
            return;
        }
        let active = derived.concerns.get();
        ctx.tray_state.maybe_update(|state| {
            let before = *state;
            state.reconcile(&active);
            *state != before
        });
    });

    let reset_on_context_change = Effect::new(move |prev: Option<(String, Option<i64>)>| {
        let current = (ctx.project_id.get(), ctx.conversation_id.get());
        if let Some((prev_pid, prev_cid)) = prev {
            let project_switched = !prev_pid.is_empty() && prev_pid != current.0;
            let conv_switched = prev_cid.is_some() && prev_cid != current.1;
            if project_switched || conv_switched {
                ctx.tray_state.set(ActivityTrayState::default());
                ctx.inspected_bg_id.set(None);
            }
        }
        current
    });

    let sync_stream_starts = Effect::new(move |_| {
        let current_context = (ctx.project_id.get(), ctx.conversation_id.get());
        let tasks = derived.background_tasks.get();
        stream_starts.maybe_update(|snapshot| {
            let empty = HashMap::new();
            let base = if snapshot.context == current_context {
                &snapshot.starts
            } else {
                &empty
            };
            let next_starts = reconcile_stream_start_times(base, &tasks);
            if snapshot.context == current_context && snapshot.starts == next_starts {
                false
            } else {
                snapshot.context = current_context;
                snapshot.starts = next_starts;
                true
            }
        });
    });

    on_cleanup(move || {
        reconcile_open.stop();
        reset_on_context_change.stop();
        sync_stream_starts.stop();
    });
}

#[derive(Clone, Copy)]
struct DerivedActivityState {
    code_reviews: Memo<Vec<CodeReviewGroupSummary>>,
    standalone_subagents: Memo<Vec<model::ActivitySubagentItem>>,
    workflows: Memo<Vec<model::ActivityWorkflow>>,
    background_tasks: Memo<Vec<model::ActivityBackgroundTask>>,
    concerns: Memo<Vec<ActivityConcern>>,
}

fn derive_activity_state(
    ctx: ActivityViewerCtx,
    consent: Option<HarnessConsentCtx>,
    stream_starts: RwSignal<StreamStartSnapshot>,
) -> DerivedActivityState {
    let partition = Memo::new(move |_| {
        ctx.subagents.with(|list| {
            partition_subagents(list, &|hid| resolve_subagent_harness_name(consent, hid))
        })
    });
    let code_reviews = Memo::new(move |_| partition.with(|part| part.code_reviews.clone()));
    let standalone_subagents = Memo::new(move |_| partition.with(|part| part.standalone.clone()));
    let workflows = Memo::new(move |_| partition.with(|part| part.workflows.clone()));
    let command_streaming_tails = Memo::new(move |_| {
        ctx.streaming_tails.with(|tails| {
            tails
                .iter()
                .filter(|tail| {
                    matches!(
                        &tail.kind,
                        ManagerStreamKind::ToolCall {
                            name,
                            presentation,
                            ..
                        } if is_background_command_tool(presentation.kind, name)
                    )
                })
                .cloned()
                .collect::<Vec<_>>()
        })
    });
    let background_tasks = Memo::new(move |_| {
        let current_context = (ctx.project_id.get(), ctx.conversation_id.get());
        let active = ctx.has_active_work.get();
        ctx.blocks.with(|blocks| {
            command_streaming_tails.with(|tails| {
                ctx.background_tasks.with(|backend_tasks| {
                    stream_starts.with(|snapshot| {
                        let empty = HashMap::new();
                        let starts = if snapshot.context == current_context {
                            &snapshot.starts
                        } else {
                            &empty
                        };
                        extract_background_tasks(blocks, tails, backend_tasks, active, starts)
                    })
                })
            })
        })
    });
    let concerns = Memo::new(move |_| {
        active_concerns(
            code_reviews.with(Vec::len),
            standalone_subagents.with(Vec::len),
            workflows.with(Vec::len),
            background_tasks.with(Vec::len),
        )
    });
    DerivedActivityState {
        code_reviews,
        standalone_subagents,
        workflows,
        background_tasks,
        concerns,
    }
}

const ACTIVITY_CHASSIS_OPEN: &str = "rounded-[14px] overflow-hidden [--scroll-fade-bg:var(--dock-fill-solid)] bg-[linear-gradient(180deg,var(--dock-top)_0%,var(--dock-fill)_100%)] backdrop-blur-[28px] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border),0_18px_44px_-22px_var(--shade)] flex-[0_1_auto] min-h-0 flex flex-col max-h-[max(160px,min(max(360px,calc((100dvh_-_304px)_*_0.5)),calc(100dvh_-_400px)))] max-md:max-h-[max(160px,min(50dvh,calc(100dvh_-_var(--mobile-top-bar-h)_-_220px)))] min-w-0";

const ACTIVITY_CHASSIS_CLOSED: &str = "rounded-[14px] overflow-hidden [--scroll-fade-bg:var(--dock-fill-solid)] bg-[linear-gradient(180deg,var(--dock-top)_0%,var(--dock-fill)_100%)] backdrop-blur-[28px] shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-border),0_18px_44px_-22px_var(--shade)] flex-none flex flex-col min-w-0";

#[component]
pub fn ActivityViewer(ctx: ActivityViewerCtx) -> impl IntoView {
    let consent = use_context::<HarnessConsentCtx>();
    let inspected_bg_id = ctx.inspected_bg_id;
    let stream_starts = RwSignal::new(StreamStartSnapshot::default());
    let strip_button_refs = StripButtonRefs::new();
    let derived = derive_activity_state(ctx, consent, stream_starts);
    let has_active_concerns = Memo::new(move |_| !derived.concerns.with(Vec::is_empty));
    let now_ms = use_live_clock(has_active_concerns);

    setup_activity_effects(ctx, derived, stream_starts);

    let open_concern = Memo::new(move |_| ctx.tray_state.get().open_concern);
    let higher_layer_open =
        Memo::new(move |_| ctx.higher_layer_open.get() || inspected_bg_id.with(Option::is_some));
    let on_toggle = Callback::new(move |concern: ActivityConcern| {
        ctx.tray_state.update(|state| state.toggle(concern));
    });
    let on_close_tray = Callback::new(move |concern: ActivityConcern| {
        ctx.tray_state.update(ActivityTrayState::collapse);
        strip_button_refs.focus(concern);
    });
    let on_inspect_background = Callback::new(move |task_id: String| {
        inspected_bg_id.set(Some(task_id));
    });

    view! {
        <Show when=move || !derived.concerns.with(Vec::is_empty)>
            <section
                class=move || {
                    if open_concern.get().is_some() {
                        ACTIVITY_CHASSIS_OPEN
                    } else {
                        ACTIVITY_CHASSIS_CLOSED
                    }
                }
                aria-label="Live activity"
            >
                <ActivityTray
                    open_concern=open_concern
                    higher_layer_open=higher_layer_open
                    code_reviews=derived.code_reviews
                    standalone_subagents=derived.standalone_subagents
                    workflows=derived.workflows
                    background_tasks=derived.background_tasks
                    now_ms=now_ms
                    stopping_ids=ctx.stopping_subagent_ids
                    stopping_review_groups=ctx.stopping_review_group_ids
                    on_inspect_subagent=ctx.on_inspect_subagent
                    on_stop_subagent=ctx.on_stop_subagent
                    on_stop_review_group=ctx.on_stop_review_group
                    on_inspect_background=on_inspect_background
                    on_close=on_close_tray
                />
                <ActivityLiveStrip
                    concerns=derived.concerns
                    code_reviews=derived.code_reviews
                    standalone_subagents=derived.standalone_subagents
                    workflows=derived.workflows
                    background_tasks=derived.background_tasks
                    open_concern=open_concern
                    button_refs=strip_button_refs
                    on_toggle=on_toggle
                />
            </section>
        </Show>
        <BackgroundTaskDrawer
            inspected_id=inspected_bg_id
            tasks=derived.background_tasks
            snapshot_loaded=ctx.snapshot_loaded
            now_ms=now_ms
        />
    }
}
