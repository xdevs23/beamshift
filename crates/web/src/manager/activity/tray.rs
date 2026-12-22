// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use web_sys::{EventTarget, KeyboardEvent};

use super::background_panel::BackgroundTrayPanel;
use super::model::{
    ActivityBackgroundTask, ActivityConcern, ActivitySubagentItem, ActivityWorkflow,
};
use super::subagent_panel::SubagentTrayPanel;
use super::workflow_panel::WorkflowTrayPanel;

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
    drawer_open: Memo<bool>,
    on_close: Callback<()>,
) -> Option<TrayEscapeGuard> {
    let window = web_sys::window()?;
    let target: EventTarget = window.into();
    let callback = Closure::<dyn FnMut(KeyboardEvent)>::new(move |event: KeyboardEvent| {
        if event.default_prevented() || event.key() != "Escape" {
            return;
        }
        let tray_open = open_concern.try_get_untracked().flatten().is_some();
        let any_drawer = drawer_open.try_get_untracked().unwrap_or(false);
        if tray_open && !any_drawer {
            event.prevent_default();
            on_close.run(());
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
    drawer_open: Memo<bool>,
    standalone_subagents: Memo<Vec<ActivitySubagentItem>>,
    workflows: Memo<Vec<ActivityWorkflow>>,
    background_tasks: Memo<Vec<ActivityBackgroundTask>>,
    now_ms: ReadSignal<i64>,
    stopping_ids: RwSignal<HashSet<i64>>,
    on_inspect_subagent: Callback<i64>,
    on_stop_subagent: Callback<i64>,
    on_inspect_background: Callback<String>,
    on_close: Callback<()>,
) -> impl IntoView {
    let listener = StoredValue::new_local(Option::<TrayEscapeGuard>::None);

    let sync_escape = Effect::new(move |_| {
        let is_open = open_concern.get().is_some();
        if is_open && listener.with_value(Option::is_none) {
            listener.set_value(attach_tray_escape_listener(
                open_concern,
                drawer_open,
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
                        class="border-t border-divider flex-[0_1_auto] min-h-0 flex flex-col overflow-hidden"
                        role="region"
                        aria-label=format!("{} tray", concern.label())
                    >
                        <div class="flex-[0_1_auto] min-h-0 flex flex-col motion-safe:animate-rise">
                            {match concern {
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
