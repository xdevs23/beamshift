// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;

use crate::dom_events::update_rim_pointer;
use crate::icons::{IconAlertCircle, IconCheck, IconChevronRight, IconTerminal};
use crate::manager::time_format::format_elapsed_ms;
use crate::manager::tool_view::ToolRunStatus;

use super::filter_bar::{TrayFilterBar, TrayFilterIcon};
use super::model::{
    ActivityBackgroundTask, ActivityStatusFilter, background_filter_counts, background_status_tone,
    filter_background_tasks,
};
use super::scroll_fade::{install_scroll_fade_observer, sync_scroll_fade_refs};

fn render_background_status_icon(status: ToolRunStatus) -> AnyView {
    match status {
        ToolRunStatus::Running => view! {
            <span class="text-review/85 inline-flex flex-none" aria-hidden="true">
                <IconTerminal class="!w-3.5 !h-3.5" />
            </span>
        }
        .into_any(),
        ToolRunStatus::Done => view! {
            <span class="text-done/85 inline-flex flex-none" aria-hidden="true">
                <IconCheck class="!w-3.5 !h-3.5" />
            </span>
        }
        .into_any(),
        ToolRunStatus::Error => view! {
            <span class="text-danger-text inline-flex flex-none" aria-hidden="true">
                <IconAlertCircle class="!w-3.5 !h-3.5" />
            </span>
        }
        .into_any(),
    }
}

#[component]
fn BackgroundTaskRow(
    task_id: String,
    tasks: Memo<Vec<ActivityBackgroundTask>>,
    now_ms: ReadSignal<i64>,
    on_inspect: Callback<String>,
) -> impl IntoView {
    let id_store = StoredValue::new(task_id);
    let live_task = Memo::new(move |_| {
        id_store.with_value(|wanted| {
            tasks.with(|list| list.iter().find(|task| task.id == *wanted).cloned())
        })
    });
    let status = Memo::new(move |_| {
        live_task.with(|cur| cur.as_ref().map_or(ToolRunStatus::Done, |t| t.status))
    });

    view! {
        <button
            type="button"
            aria-label=move || {
                live_task.with(|cur| {
                    cur.as_ref().map_or_else(
                        || String::from("Inspect background task"),
                        |t| format!("Inspect background task {}", t.command),
                    )
                })
            }
            data-tone=move || background_status_tone(status.get())
            class="bs-rim-row group w-full min-h-[30px] max-sm:min-h-[36px] px-2.5 py-1 flex items-center gap-2 min-w-0 text-left cursor-pointer focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-2"
            on:pointermove=move |event| update_rim_pointer(&event)
            on:click=move |_| on_inspect.run(id_store.get_value())
        >
            {move || render_background_status_icon(status.get())}
            <span
                class="font-mono text-[11.5px] font-medium text-text-strong truncate flex-none max-w-[44%] max-sm:max-w-none max-sm:flex-1"
                title=move || live_task.with(|cur| cur.as_ref().map_or_else(String::new, |t| t.full_command.clone()))
            >
                {move || live_task.with(|cur| cur.as_ref().map_or_else(String::new, |t| t.command.clone()))}
            </span>
            <span
                class=move || match status.get() {
                    ToolRunStatus::Running => {
                        "bs-shimmer-live font-mono text-[11px] truncate flex-1 min-w-0 max-sm:hidden"
                    }
                    ToolRunStatus::Error => {
                        "font-mono text-[11px] text-danger-text/90 truncate flex-1 min-w-0 max-sm:hidden"
                    }
                    ToolRunStatus::Done => {
                        "font-mono text-[11px] text-text-faint truncate flex-1 min-w-0 max-sm:hidden"
                    }
                }
                title=move || live_task.with(|cur| cur.as_ref().map_or_else(String::new, |t| t.tail_preview.clone()))
            >
                {move || live_task.with(|cur| cur.as_ref().map_or_else(String::new, |t| t.tail_preview.clone()))}
            </span>
            <span class="ml-auto font-mono text-[11px] font-medium text-text-faint tabular-nums whitespace-nowrap flex-none">
                {move || {
                    let now = now_ms.get();
                    live_task.with(|cur| {
                        cur.as_ref().map_or_else(String::new, |t| {
                            format_elapsed_ms(t.started_at_ms, t.finished_at_ms, now)
                        })
                    })
                }}
            </span>
            <span
                class="inline-flex flex-none text-text-faint opacity-35 group-hover:opacity-90 group-hover:text-text-muted transition-opacity"
                aria-hidden="true"
            >
                <IconChevronRight class="!w-3 !h-3" />
            </span>
        </button>
    }
}

#[component]
pub fn BackgroundTrayPanel(
    tasks: Memo<Vec<ActivityBackgroundTask>>,
    now_ms: ReadSignal<i64>,
    on_inspect: Callback<String>,
    on_close: Callback<()>,
) -> impl IntoView {
    let filter = RwSignal::new(ActivityStatusFilter::All);
    let query = RwSignal::new(String::new());
    let well_ref = NodeRef::<html::Div>::new();
    let scroller_ref = NodeRef::<html::Div>::new();

    let counts = Memo::new(move |_| tasks.with(|list| background_filter_counts(list)));
    let filtered = Memo::new(move |_| {
        let active_filter = filter.get();
        let search = query.get();
        tasks.with(|list| filter_background_tasks(list, active_filter, &search))
    });
    let filtered_ids = Memo::new(move |_| {
        filtered.with(|list| list.iter().map(|task| task.id.clone()).collect::<Vec<_>>())
    });

    install_scroll_fade_observer(well_ref, scroller_ref, move || {
        filtered.track();
    });

    view! {
        <TrayFilterBar
            title="Background"
            icon=TrayFilterIcon::Background
            counts=counts
            filter=filter
            query=query
            status_group_aria="Filter background tasks by status"
            search_aria="Filter background tasks"
            search_placeholder="Filter commands\u{2026}"
            close_aria="Collapse background tasks tray"
            on_close=on_close
        />
        <div node_ref=well_ref class="bs-scroll-well flex-[0_1_auto]" data-scroll-fade="false">
            <div
                node_ref=scroller_ref
                class="bs-scroll-inner flex-[0_1_auto]"
                on:scroll=move |_| sync_scroll_fade_refs(well_ref, scroller_ref)
            >
                <Show
                    when=move || !filtered_ids.with(Vec::is_empty)
                    fallback=|| view! {
                        <div class="py-5 px-3 text-center text-[12px] text-text-faint">
                            "No background tasks match this filter."
                        </div>
                    }
                >
                    <div class="p-1.5 flex flex-col gap-[2px]">
                        <For
                            each=move || filtered_ids.get()
                            key=|id| id.clone()
                            let:task_id
                        >
                            <BackgroundTaskRow
                                task_id=task_id
                                tasks=filtered
                                now_ms=now_ms
                                on_inspect=on_inspect
                            />
                        </For>
                    </div>
                </Show>
            </div>
            <div class="bs-scroll-fade" aria-hidden="true"></div>
        </div>
    }
}
