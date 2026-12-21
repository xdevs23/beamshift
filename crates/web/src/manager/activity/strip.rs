// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ManagerSubagentStatus;
use leptos::prelude::*;

use crate::icons::{IconBot, IconChevronDown, IconGitFork, IconTerminal};
use crate::manager::tool_view::ToolRunStatus;

use super::model::{
    ActivityBackgroundTask, ActivityConcern, ActivitySubagentItem, ActivityWorkflow,
    background_filter_counts, subagent_filter_counts,
};

const STRIP_SEG_BASE: &str = "relative flex-1 min-w-0 px-2.5 max-sm:px-2 rounded-[9.5px] flex items-center gap-[7px] max-sm:gap-1.5 text-left overflow-hidden cursor-pointer transition-[background-color,box-shadow] duration-150 focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]";

fn segment_class(expanded: bool) -> String {
    if expanded {
        format!(
            "{STRIP_SEG_BASE} bg-dock-active shadow-[inset_0_1px_0_0_var(--dock-specular),inset_0_0_0_1px_var(--dock-active-ring)]"
        )
    } else {
        format!("{STRIP_SEG_BASE} hover:bg-dock-hover")
    }
}

fn caret_class(expanded: bool) -> &'static str {
    if expanded {
        "ml-auto inline-flex flex-none text-text-muted rotate-180 transition-transform duration-150"
    } else {
        "ml-auto inline-flex flex-none text-text-faint transition-transform duration-150"
    }
}

#[component]
fn SubagentsStripSegment(
    items: Memo<Vec<ActivitySubagentItem>>,
    open_concern: Memo<Option<ActivityConcern>>,
    on_toggle: Callback<ActivityConcern>,
) -> impl IntoView {
    let expanded = Memo::new(move |_| open_concern.get() == Some(ActivityConcern::Subagents));
    let counts = Memo::new(move |_| items.with(|list| subagent_filter_counts(list)));
    let live_snippet = Memo::new(move |_| {
        items.with(|list| {
            list.iter()
                .find(|item| item.status == ManagerSubagentStatus::Running)
                .map(|item| format!("{} \u{00b7} {}", item.role, item.activity_line))
        })
    });

    view! {
        <button
            type="button"
            aria-expanded=move || if expanded.get() { "true" } else { "false" }
            class=move || segment_class(expanded.get())
            on:click=move |_| on_toggle.run(ActivityConcern::Subagents)
        >
            <span
                class=move || {
                    let cur = counts.get();
                    if cur.running > 0 {
                        "inline-flex flex-none text-info"
                    } else if cur.failed > 0 {
                        "inline-flex flex-none text-danger-text"
                    } else {
                        "inline-flex flex-none text-done"
                    }
                }
                aria-hidden="true"
            >
                <IconBot class="!w-3.5 !h-3.5" />
            </span>
            <span class="font-display text-[12.4px] font-[590] tracking-[-0.012em] text-text-strong whitespace-nowrap">
                {ActivityConcern::Subagents.label()}
            </span>
            <span class=move || {
                if counts.get().running > 0 {
                    "bs-gauge-pill is-info"
                } else {
                    "bs-gauge-pill"
                }
            }>
                {move || {
                    let cur = counts.get();
                    if cur.running > 0 {
                        format!("{}/{}", cur.running, cur.total)
                    } else {
                        cur.total.to_string()
                    }
                }}
            </span>
            <Show when=move || counts.with(|cur| cur.failed > 0)>
                <span class="bs-gauge-pill is-danger">
                    {move || format!("{} failed", counts.get().failed)}
                </span>
            </Show>
            <Show when=move || live_snippet.with(Option::is_some)>
                <span class="bs-shimmer-live text-[11.5px] truncate flex-1 min-w-0 max-md:hidden">
                    {move || live_snippet.get().unwrap_or_default()}
                </span>
            </Show>
            <span class=move || caret_class(expanded.get()) aria-hidden="true">
                <IconChevronDown class="!w-3.5 !h-3.5" />
            </span>
        </button>
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WorkflowsStripSummary {
    total_workflows: usize,
    active_workflows: usize,
    failed_agents: usize,
    pct: u8,
    indeterminate: bool,
    label: String,
}

#[component]
fn WorkflowsStripSegment(
    workflows: Memo<Vec<ActivityWorkflow>>,
    open_concern: Memo<Option<ActivityConcern>>,
    on_toggle: Callback<ActivityConcern>,
) -> impl IntoView {
    let expanded = Memo::new(move |_| open_concern.get() == Some(ActivityConcern::Workflows));
    let summary = Memo::new(move |_| {
        workflows.with(|list| {
            let total_workflows = list.len();
            let active_workflows = list.iter().filter(|wf| wf.is_running()).count();
            let failed_agents: usize = list.iter().map(|wf| wf.failed_agents).sum();
            let total_agents: usize = list.iter().map(|wf| wf.total_agents).sum();
            let completed_agents: usize = list.iter().map(|wf| wf.completed_agents).sum();
            let pct = completed_agents
                .saturating_mul(100)
                .checked_div(total_agents)
                .and_then(|value| u8::try_from(value.min(100)).ok())
                .unwrap_or(0);
            let label = if total_workflows == 1 {
                list[0].title.clone()
            } else {
                ActivityConcern::Workflows.label().to_owned()
            };
            WorkflowsStripSummary {
                total_workflows,
                active_workflows,
                failed_agents,
                pct,
                indeterminate: active_workflows > 0 && pct == 0,
                label,
            }
        })
    });

    view! {
        <button
            type="button"
            aria-expanded=move || if expanded.get() { "true" } else { "false" }
            class=move || segment_class(expanded.get())
            on:click=move |_| on_toggle.run(ActivityConcern::Workflows)
        >
            <span
                class=move || {
                    summary.with(|cur| {
                        if cur.active_workflows > 0 {
                            "inline-flex flex-none text-info"
                        } else if cur.failed_agents > 0 {
                            "inline-flex flex-none text-danger-text"
                        } else {
                            "inline-flex flex-none text-done"
                        }
                    })
                }
                aria-hidden="true"
            >
                <IconGitFork class="!w-3.5 !h-3.5" />
            </span>
            <span class="font-display text-[12.4px] font-[590] tracking-[-0.012em] text-text-strong truncate min-w-0">
                {move || summary.with(|cur| cur.label.clone())}
            </span>
            <span class=move || {
                if summary.with(|cur| cur.active_workflows > 0) {
                    "bs-gauge-pill is-info"
                } else {
                    "bs-gauge-pill"
                }
            }>
                {move || {
                    summary.with(|cur| {
                        if cur.active_workflows > 0 {
                            format!("{}/{}", cur.active_workflows, cur.total_workflows)
                        } else {
                            cur.total_workflows.to_string()
                        }
                    })
                }}
            </span>
            <Show when=move || summary.with(|cur| cur.failed_agents > 0)>
                <span class="bs-gauge-pill is-danger">
                    {move || format!("{} failed", summary.with(|cur| cur.failed_agents))}
                </span>
            </Show>
            <span class=move || caret_class(expanded.get()) aria-hidden="true">
                <IconChevronDown class="!w-3.5 !h-3.5" />
            </span>
            <div
                class=move || {
                    if summary.with(|cur| cur.indeterminate) {
                        "bs-progress-rail is-indeterminate !absolute left-2.5 right-2.5 bottom-[1.5px] !w-auto rounded-full pointer-events-none"
                    } else {
                        "bs-progress-rail !absolute left-2.5 right-2.5 bottom-[1.5px] !w-auto rounded-full pointer-events-none"
                    }
                }
                style=move || format!("--progress: {}%;", summary.with(|cur| cur.pct))
                aria-hidden="true"
            ></div>
        </button>
    }
}

#[component]
fn BackgroundStripSegment(
    tasks: Memo<Vec<ActivityBackgroundTask>>,
    open_concern: Memo<Option<ActivityConcern>>,
    on_toggle: Callback<ActivityConcern>,
) -> impl IntoView {
    let expanded = Memo::new(move |_| open_concern.get() == Some(ActivityConcern::Background));
    let counts = Memo::new(move |_| tasks.with(|list| background_filter_counts(list)));
    let live_cmd = Memo::new(move |_| {
        tasks.with(|list| {
            list.iter()
                .find(|task| task.status == ToolRunStatus::Running)
                .map(|task| task.command.clone())
        })
    });

    view! {
        <button
            type="button"
            aria-expanded=move || if expanded.get() { "true" } else { "false" }
            class=move || segment_class(expanded.get())
            on:click=move |_| on_toggle.run(ActivityConcern::Background)
        >
            <span
                class=move || {
                    let cur = counts.get();
                    if cur.running > 0 {
                        "inline-flex flex-none text-review"
                    } else if cur.failed > 0 {
                        "inline-flex flex-none text-danger-text"
                    } else {
                        "inline-flex flex-none text-done"
                    }
                }
                aria-hidden="true"
            >
                <IconTerminal class="!w-3.5 !h-3.5" />
            </span>
            <span class="font-display text-[12.4px] font-[590] tracking-[-0.012em] text-text-strong whitespace-nowrap">
                {ActivityConcern::Background.label()}
            </span>
            <span class=move || {
                if counts.get().running > 0 {
                    "bs-gauge-pill is-info"
                } else {
                    "bs-gauge-pill"
                }
            }>
                {move || {
                    let cur = counts.get();
                    if cur.running > 0 {
                        format!("{}/{}", cur.running, cur.total)
                    } else {
                        cur.total.to_string()
                    }
                }}
            </span>
            <Show when=move || counts.with(|cur| cur.failed > 0)>
                <span class="bs-gauge-pill is-danger">
                    {move || format!("{} failed", counts.get().failed)}
                </span>
            </Show>
            <Show when=move || live_cmd.with(Option::is_some)>
                <span class="bs-shimmer-live font-mono text-[11px] truncate flex-1 min-w-0 max-md:hidden">
                    {move || live_cmd.get().unwrap_or_default()}
                </span>
            </Show>
            <span class=move || caret_class(expanded.get()) aria-hidden="true">
                <IconChevronDown class="!w-3.5 !h-3.5" />
            </span>
        </button>
    }
}

#[component]
pub fn ActivityLiveStrip(
    concerns: Memo<Vec<ActivityConcern>>,
    standalone_subagents: Memo<Vec<ActivitySubagentItem>>,
    workflows: Memo<Vec<ActivityWorkflow>>,
    background_tasks: Memo<Vec<ActivityBackgroundTask>>,
    open_concern: Memo<Option<ActivityConcern>>,
    on_toggle: Callback<ActivityConcern>,
) -> impl IntoView {
    let has_subagents =
        Memo::new(move |_| concerns.with(|list| list.contains(&ActivityConcern::Subagents)));
    let has_workflows =
        Memo::new(move |_| concerns.with(|list| list.contains(&ActivityConcern::Workflows)));
    let has_background =
        Memo::new(move |_| concerns.with(|list| list.contains(&ActivityConcern::Background)));

    view! {
        <div
            class="bs-glass-bar h-[38px] max-sm:h-[40px] flex-none min-w-0"
            role="region"
            aria-label="Activity status strip"
        >
            <Show when=move || has_subagents.get()>
                <SubagentsStripSegment
                    items=standalone_subagents
                    open_concern=open_concern
                    on_toggle=on_toggle
                />
            </Show>
            <Show when=move || has_subagents.get() && (has_workflows.get() || has_background.get())>
                <span
                    class="w-px h-3.5 self-center bg-border-strong flex-none"
                    aria-hidden="true"
                ></span>
            </Show>
            <Show when=move || has_workflows.get()>
                <WorkflowsStripSegment
                    workflows=workflows
                    open_concern=open_concern
                    on_toggle=on_toggle
                />
            </Show>
            <Show when=move || has_workflows.get() && has_background.get()>
                <span
                    class="w-px h-3.5 self-center bg-border-strong flex-none"
                    aria-hidden="true"
                ></span>
            </Show>
            <Show when=move || has_background.get()>
                <BackgroundStripSegment
                    tasks=background_tasks
                    open_concern=open_concern
                    on_toggle=on_toggle
                />
            </Show>
        </div>
    }
}
