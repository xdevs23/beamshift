// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;

use crate::icons::{IconCheck, IconClose, IconCopy, IconTerminal};
use crate::manager::time_format::format_elapsed_ms;
use crate::manager::tool_view::ToolRunStatus;
use crate::styles::{GLASS_SHEET, ICON_BTN};

use super::model::{ActivityBackgroundTask, background_status_label};
use crate::drawer_shell::{setup_modal_drawer_focus_and_keys, trigger_copy_with_feedback};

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
                        let status = task.status;
                        let started = task.started_at_ms;
                        let finished = task.finished_at_ms;
                        let status_cls = match status {
                            ToolRunStatus::Running => "bs-shimmer-live font-medium",
                            ToolRunStatus::Done => "text-done font-medium",
                            ToolRunStatus::Error => "text-danger-text font-medium",
                        };
                        view! {
                            <div class="flex items-center gap-1.5 text-[11.5px] text-text-muted min-w-0">
                                <span class=status_cls>{background_status_label(status)}</span>
                                <span class="text-text-faint" aria-hidden="true">"\u{00b7}"</span>
                                <span class="font-mono tabular-nums text-text-faint">
                                    {move || format_elapsed_ms(started, finished, now_ms.get())}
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
fn BackgroundDrawerOutputWell(
    output_text: Option<String>,
    is_running: bool,
    is_failed: bool,
    copied_output: RwSignal<bool>,
) -> impl IntoView {
    let has_output = output_text
        .as_deref()
        .is_some_and(|raw| !raw.trim().is_empty());
    let copy_payload = output_text.clone();
    view! {
        <div class="grid grid-cols-[16px_minmax(0,1fr)] gap-2 items-start">
            <span class="text-text-faint text-center select-none pt-2.5" aria-hidden="true">
                "\u{23bf}"
            </span>
            <div class="rounded-[12px] bg-well/60 overflow-hidden min-w-0">
                <div class="px-3 py-1.5 border-b border-divider flex items-center justify-between gap-2">
                    <span class="font-sans text-[11.5px] font-medium text-text-muted">"Output"</span>
                    {has_output.then(|| {
                        let text_to_copy = copy_payload.clone().unwrap_or_default();
                        view! {
                            <button
                                type="button"
                                aria-label="Copy command output"
                                class="h-6 px-2 rounded-[6px] font-sans text-[11.5px] font-medium inline-flex items-center gap-1 text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                                on:click=move |_| trigger_copy_with_feedback(copied_output, text_to_copy.clone())
                            >
                                <Show
                                    when=move || copied_output.get()
                                    fallback=|| view! {
                                        <IconCopy class="!w-3 !h-3" />
                                        <span>"Copy"</span>
                                    }
                                >
                                    <IconCheck class="!w-3 !h-3 text-done" />
                                    <span class="text-done">"Copied"</span>
                                </Show>
                            </button>
                        }
                    })}
                </div>
                <div class="px-3.5 py-2.5">
                    {match output_text {
                        Some(raw) if !raw.trim().is_empty() => view! {
                            <pre class=if is_failed {
                                "font-mono text-[11.8px] leading-[1.6] text-danger-text whitespace-pre-wrap [overflow-wrap:anywhere] m-0"
                            } else {
                                "font-mono text-[11.8px] leading-[1.6] text-text whitespace-pre-wrap [overflow-wrap:anywhere] m-0"
                            }>
                                {raw}
                            </pre>
                        }
                        .into_any(),
                        _ if is_running => view! {
                            <div class="bs-shimmer-live text-[11.8px]">"Waiting for output\u{2026}"</div>
                        }
                        .into_any(),
                        _ => view! {
                            <div class="text-[11.8px] text-text-faint">"No output captured."</div>
                        }
                        .into_any(),
                    }}
                </div>
            </div>
        </div>
    }
}

#[component]
fn BackgroundDrawerBody(
    active_task: Memo<Option<ActivityBackgroundTask>>,
    copied_output: RwSignal<bool>,
) -> impl IntoView {
    view! {
        <div class="flex-1 min-h-0 overflow-y-auto overflow-x-hidden overscroll-contain px-4 py-3.5 flex flex-col gap-3.5">
            {move || {
                active_task.get().map(|task| {
                    let is_running = task.status == ToolRunStatus::Running;
                    let is_failed = task.status == ToolRunStatus::Error;
                    let sym_cls = if is_failed {
                        "text-danger-text text-center select-none"
                    } else if is_running {
                        "text-info text-center select-none"
                    } else {
                        "text-done text-center select-none"
                    };
                    let status_line_cls = if is_running {
                        "bs-shimmer-live"
                    } else if is_failed {
                        "text-danger-text"
                    } else {
                        "text-text-muted"
                    };
                    let status_line_text = if is_running {
                        "Command running in session\u{2026}"
                    } else if is_failed {
                        "Command exited with error"
                    } else {
                        "Command completed"
                    };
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
                                <span class=sym_cls aria-hidden="true">"\u{23fa}"</span>
                                <span class=status_line_cls>{status_line_text}</span>
                            </div>
                            {is_running.then(|| view! {
                                <div class="bs-progress-rail is-indeterminate rounded-full" aria-hidden="true"></div>
                            })}
                            <BackgroundDrawerOutputWell
                                output_text=task.output
                                is_running=is_running
                                is_failed=is_failed
                                copied_output=copied_output
                            />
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
    now_ms: ReadSignal<i64>,
) -> impl IntoView {
    let dialog_ref = NodeRef::<html::Aside>::new();
    let close_btn_ref = NodeRef::<html::Button>::new();
    let copied_output = RwSignal::new(false);

    let is_open = Memo::new(move |_| inspected_id.with(Option::is_some));
    let on_close = Callback::new(move |()| inspected_id.set(None));
    setup_modal_drawer_focus_and_keys(is_open, on_close, dialog_ref, close_btn_ref);

    let active_task = Memo::new(move |_| {
        let target_id = inspected_id.get()?;
        tasks.with(|list| list.iter().find(|task| task.id == target_id).cloned())
    });

    let close_when_missing = Effect::new(move |_| {
        let Some(target_id) = inspected_id.get() else {
            return;
        };
        let exists = tasks.with(|list| list.iter().any(|task| task.id == target_id));
        if !exists {
            inspected_id.set(None);
        }
    });

    let reset_copy_state = Effect::new(move |_| {
        inspected_id.track();
        copied_output.set(false);
    });
    on_cleanup(move || {
        close_when_missing.stop();
        reset_copy_state.stop();
    });

    let aria_label = move || {
        active_task.with(|item| match item {
            Some(task) => format!("Inspect background task {}", task.command),
            None => String::from("Inspect background task"),
        })
    };

    view! {
        <Show when=move || is_open.get()>
            <div
                class="fixed inset-0 z-[95] bg-dock-scrim backdrop-blur-[3px]"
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
                        "{GLASS_SHEET} fixed top-3 bottom-3 right-3 max-sm:inset-x-2 max-sm:top-14 max-sm:bottom-2 max-sm:right-2 w-[min(540px,calc(100vw-24px))] max-sm:w-auto !rounded-[16px] flex flex-col overflow-hidden focus:outline-none motion-safe:animate-rise"
                    )
                    on:click=move |event| event.stop_propagation()
                >
                    <BackgroundDrawerHeader
                        active_task=active_task
                        inspected_id=inspected_id
                        now_ms=now_ms
                        close_btn_ref=close_btn_ref
                    />
                    <BackgroundDrawerBody
                        active_task=active_task
                        copied_output=copied_output
                    />
                </aside>
            </div>
        </Show>
    }
}
