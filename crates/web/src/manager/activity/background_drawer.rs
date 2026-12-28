// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::portal::Portal;
use leptos::prelude::*;

use crate::drawer_shell::setup_modal_drawer_focus_and_keys;
use crate::icons::{IconClose, IconTerminal};
use crate::manager::time_format::format_elapsed_ms;
use crate::styles::{GLASS_SHEET, ICON_BTN, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL};

use super::model::ActivityBackgroundTask;

#[component]
fn BackgroundDrawerHeader(
    active_task: Memo<Option<ActivityBackgroundTask>>,
    inspected_id: RwSignal<Option<String>>,
    now_ms: ReadSignal<i64>,
    close_btn_ref: NodeRef<html::Button>,
) -> impl IntoView {
    view! {
        <header class="flex-none px-4 py-3 border-b border-divider flex items-center gap-2.5">
            <div class="flex-1 min-w-0 flex flex-col gap-0.5">
                <div class="flex items-center gap-2 min-w-0">
                    <IconTerminal class="!w-4 !h-4 text-review flex-none" />
                    <h2
                        class="font-mono text-[13.5px] font-semibold text-text-strong truncate min-w-0"
                        title=move || {
                            active_task.with(|item| {
                                item.as_ref().map_or_else(
                                    || String::from("Background task"),
                                    |task| task.full_command.clone(),
                                )
                            })
                        }
                    >
                        {move || {
                            active_task.with(|item| {
                                item.as_ref().map_or_else(
                                    || String::from("Background task"),
                                    |task| task.command.clone(),
                                )
                            })
                        }}
                    </h2>
                </div>
                {move || {
                    active_task.get().map(|task| {
                        let started = task.started_at_ms;
                        view! {
                            <div class="flex items-center gap-1.5 text-[11.5px] text-text-muted min-w-0">
                                <span class="bs-shimmer-live font-medium">"Running"</span>
                                <span class="text-text-faint" aria-hidden="true">"\u{00b7}"</span>
                                <span class="font-mono tabular-nums text-text-faint">
                                    {move || format_elapsed_ms(started, None, now_ms.get())}
                                </span>
                                <span class="text-text-faint" aria-hidden="true">"\u{00b7}"</span>
                                <span class="font-mono text-text-faint truncate">{task.tool_name}</span>
                            </div>
                        }
                    })
                }}
            </div>
            <button
                node_ref=close_btn_ref
                type="button"
                class=ICON_BTN
                aria-label="Close background task inspector"
                on:click=move |_| inspected_id.set(None)
            >
                <IconClose class="!w-4 !h-4" />
            </button>
        </header>
    }
}

#[component]
fn BackgroundDrawerBody(active_task: Memo<Option<ActivityBackgroundTask>>) -> impl IntoView {
    view! {
        <div class="flex-1 min-h-0 overflow-y-auto overflow-x-hidden overscroll-contain px-4 py-3.5 flex flex-col gap-3.5">
            {move || {
                active_task.get().map(|task| {
                    view! {
                        <div class="flex flex-col gap-2.5 font-mono text-[12px] leading-[1.58]">
                            <div class="grid grid-cols-[16px_minmax(0,1fr)] gap-2 items-start">
                                <span class="text-text-strong text-center select-none" aria-hidden="true">
                                    "\u{203a}"
                                </span>
                                <pre class="text-text-strong whitespace-pre-wrap break-all overflow-x-auto m-0">
                                    {task.full_command}
                                </pre>
                            </div>
                            <div class="grid grid-cols-[16px_minmax(0,1fr)] gap-2 items-start">
                                <span class="text-info text-center select-none" aria-hidden="true">
                                    "\u{23fa}"
                                </span>
                                <span class="bs-shimmer-live">"Command running in session\u{2026}"</span>
                            </div>
                            <div
                                class=format!("{PROGRESS_RAIL} {PROGRESS_BAR_INDETERMINATE} rounded-full")
                                aria-hidden="true"
                            ></div>
                        </div>
                    }
                })
            }}
        </div>
    }
}

#[component]
pub fn BackgroundTaskDrawer(
    inspected_id: RwSignal<Option<String>>,
    tasks: Memo<Vec<ActivityBackgroundTask>>,
    snapshot_loaded: Memo<bool>,
    now_ms: ReadSignal<i64>,
) -> impl IntoView {
    let dialog_ref = NodeRef::<html::Aside>::new();
    let close_btn_ref = NodeRef::<html::Button>::new();

    let is_open = Memo::new(move |_| inspected_id.with(Option::is_some));
    let on_close = Callback::new(move |()| inspected_id.set(None));
    setup_modal_drawer_focus_and_keys(is_open, on_close, dialog_ref, close_btn_ref);

    let active_task = Memo::new(move |_| {
        let target_id = inspected_id.get()?;
        tasks.with(|list| list.iter().find(|task| task.id == target_id).cloned())
    });

    let close_when_missing = Effect::new(move |_| {
        if !snapshot_loaded.get() {
            return;
        }
        let Some(target_id) = inspected_id.get() else {
            return;
        };
        let exists = tasks.with(|list| list.iter().any(|task| task.id == target_id));
        if !exists {
            inspected_id.set(None);
        }
    });
    on_cleanup(move || {
        close_when_missing.stop();
    });

    let aria_label = move || {
        active_task.with(|item| match item {
            Some(task) => format!("Inspect background task {}", task.command),
            None => String::from("Inspect background task"),
        })
    };

    view! {
        <Show when=move || is_open.get()>
            <Portal>
                <div
                    class="fixed inset-0 z-[110] bg-dock-scrim backdrop-blur-[3px]"
                    on:click=move |event| {
                        event.stop_propagation();
                        inspected_id.set(None);
                    }
                >
                    <aside
                        node_ref=dialog_ref
                        tabindex="-1"
                        role="dialog"
                        aria-modal="true"
                        aria-label=aria_label
                        class=format!(
                            "{GLASS_SHEET} fixed top-3 bottom-3 right-3 max-sm:inset-x-2 max-sm:top-[calc(var(--mobile-top-bar-h)+10px)] max-sm:bottom-[calc(env(safe-area-inset-bottom,0px)+8px)] max-sm:right-2 w-[min(540px,calc(100vw-24px))] max-sm:w-auto !rounded-[16px] flex flex-col overflow-hidden focus:outline-none motion-safe:animate-rise"
                        )
                        on:click=move |event| event.stop_propagation()
                    >
                        <BackgroundDrawerHeader
                            active_task=active_task
                            inspected_id=inspected_id
                            now_ms=now_ms
                            close_btn_ref=close_btn_ref
                        />
                        <BackgroundDrawerBody active_task=active_task />
                    </aside>
                </div>
            </Portal>
        </Show>
    }
}
