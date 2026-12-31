// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{EventTarget, KeyboardEvent};

use crate::dom_events::has_open_modal_dialog;
use crate::manager::subagents::CodeReviewGroupSummary;

use super::background_panel::BackgroundTrayPanel;
use super::code_review_panel::CodeReviewTrayPanel;
use super::model::{
    ActivityBackgroundTask, ActivityConcern, ActivitySubagentItem, ActivityWorkflow,
};
use super::subagent_panel::SubagentTrayPanel;
use super::workflow_panel::WorkflowTrayPanel;

pub(super) const ACTIVITY_TRAY_PANEL_ID: &str = "bs-activity-tray-panel";

#[must_use]
pub(super) const fn should_tray_handle_escape(
    default_prevented: bool,
    open_concern: Option<ActivityConcern>,
    higher_layer_open: bool,
    modal_dialog_open: bool,
) -> Option<ActivityConcern> {
    if default_prevented || higher_layer_open || modal_dialog_open {
        return None;
    }
    open_concern
}

struct TrayEscapeGuard {
    target: EventTarget,
    callback: Closure<dyn FnMut(KeyboardEvent)>,
}

impl Drop for TrayEscapeGuard {
    fn drop(&mut self) {
        if let Err(err) = self
            .target
            .remove_event_listener_with_callback("keydown", self.callback.as_ref().unchecked_ref())
        {
            web_sys::console::warn_2(&"activity tray escape removal failed".into(), &err);
        }
    }
}

fn attach_tray_escape_listener(
    open_concern: Memo<Option<ActivityConcern>>,
    higher_layer_open: Memo<bool>,
    on_close: Callback<ActivityConcern>,
) -> Option<TrayEscapeGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if event.key() != "Escape" {
            return;
        }
        let target_concern = should_tray_handle_escape(
            event.default_prevented(),
            open_concern.try_get_untracked().flatten(),
            higher_layer_open.try_get_untracked().unwrap_or(false),
            has_open_modal_dialog(),
        );
        if let Some(concern) = target_concern {
            event.prevent_default();
            on_close.run(concern);
        }
    });
    match target.add_event_listener_with_callback("keydown", callback.as_ref().unchecked_ref()) {
        Ok(()) => Some(TrayEscapeGuard { target, callback }),
        Err(err) => {
            web_sys::console::warn_2(&"activity tray escape attach failed".into(), &err);
            None
        }
    }
}

#[component]
pub fn ActivityTray(
    open_concern: Memo<Option<ActivityConcern>>,
    higher_layer_open: Memo<bool>,
    code_reviews: Memo<Vec<CodeReviewGroupSummary>>,
    standalone_subagents: Memo<Vec<ActivitySubagentItem>>,
    workflows: Memo<Vec<ActivityWorkflow>>,
    background_tasks: Memo<Vec<ActivityBackgroundTask>>,
    now_ms: ReadSignal<i64>,
    stopping_ids: RwSignal<HashSet<i64>>,
    stopping_review_groups: RwSignal<HashSet<i64>>,
    on_inspect_subagent: Callback<i64>,
    on_stop_subagent: Callback<i64>,
    on_stop_review_group: Callback<i64>,
    on_inspect_background: Callback<String>,
    on_close: Callback<ActivityConcern>,
) -> impl IntoView {
    let listener = StoredValue::new_local(Option::<TrayEscapeGuard>::None);

    let sync_escape = Effect::new(move |_| {
        let is_open = open_concern.get().is_some();
        if is_open && listener.with_value(Option::is_none) {
            listener.set_value(attach_tray_escape_listener(
                open_concern,
                higher_layer_open,
                on_close,
            ));
        } else if !is_open && listener.with_value(Option::is_some) {
            listener.set_value(None);
        }
    });

    on_cleanup(move || {
        sync_escape.stop();
        listener.set_value(None);
    });

    view! {
        {move || {
            open_concern.get().map(|concern| {
                view! {
                    <div
                        id=ACTIVITY_TRAY_PANEL_ID
                        class="border-b border-divider flex-[0_1_auto] min-h-0 flex flex-col overflow-hidden"
                        role="region"
                        aria-label=format!("{} tray", concern.label())
                    >
                        <div class="flex-[0_1_auto] min-h-0 flex flex-col motion-safe:animate-rise">
                            {match concern {
                                ActivityConcern::CodeReviews => view! {
                                    <CodeReviewTrayPanel
                                        reviews=code_reviews
                                        now_ms=now_ms
                                        stopping_ids=stopping_ids
                                        stopping_review_groups=stopping_review_groups
                                        on_inspect=on_inspect_subagent
                                        on_stop=on_stop_subagent
                                        on_stop_group=on_stop_review_group
                                    />
                                }
                                .into_any(),
                                ActivityConcern::Subagents => view! {
                                    <SubagentTrayPanel
                                        subagents=standalone_subagents
                                        now_ms=now_ms
                                        stopping_ids=stopping_ids
                                        on_inspect=on_inspect_subagent
                                        on_stop=on_stop_subagent
                                    />
                                }
                                .into_any(),
                                ActivityConcern::Workflows => view! {
                                    <WorkflowTrayPanel
                                        workflows=workflows
                                        now_ms=now_ms
                                        stopping_ids=stopping_ids
                                        on_inspect=on_inspect_subagent
                                        on_stop=on_stop_subagent
                                    />
                                }
                                .into_any(),
                                ActivityConcern::Background => view! {
                                    <BackgroundTrayPanel
                                        tasks=background_tasks
                                        now_ms=now_ms
                                        on_inspect=on_inspect_background
                                    />
                                }
                                .into_any(),
                            }}
                        </div>
                    </div>
                }
            })
        }}
    }
}
