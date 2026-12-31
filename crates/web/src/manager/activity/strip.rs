// SPDX-License-Identifier: AGPL-3.0-only

use leptos::html;
use leptos::prelude::*;
use web_sys::HtmlElement;

use crate::icons::{IconBot, IconChevronDown, IconGitFork, IconShield, IconTerminal};
use crate::manager::subagents::CodeReviewGroupSummary;
use crate::styles::{PROGRESS_BAR_DETERMINATE, PROGRESS_BAR_INDETERMINATE, PROGRESS_RAIL_STRIP};

use super::model::{
    ActivityBackgroundTask, ActivityConcern, ActivitySubagentItem, ActivityWorkflow,
};
use super::tray::ACTIVITY_TRAY_PANEL_ID;

const STRIP_SEG_BASE: &str = "relative flex-1 min-w-0 px-2.5 max-sm:px-2 rounded-[11px] flex items-center gap-[7px] max-sm:gap-1.5 text-left overflow-hidden cursor-pointer transition-[background-color,box-shadow] duration-150 focus-visible:outline-2 focus-visible:outline-focus focus-visible:outline-offset-[-2px]";
const GAUGE_PILL_INFO: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-info bg-info-bg shadow-[inset_0_0_0_1px_var(--info-ring)]";
const GAUGE_PILL_DANGER: &str = "inline-flex flex-none items-center justify-center whitespace-nowrap h-[18px] min-w-5 px-[5.5px] rounded-[5.5px] font-mono text-[11px] font-[560] tabular-nums text-danger-text bg-danger-bg shadow-[inset_0_0_0_1px_var(--danger-ring)]";

#[derive(Clone, Copy)]
pub(super) struct StripButtonRefs {
    code_reviews: NodeRef<html::Button>,
    subagents: NodeRef<html::Button>,
    workflows: NodeRef<html::Button>,
    background: NodeRef<html::Button>,
}

impl StripButtonRefs {
    pub(super) fn new() -> Self {
        Self {
            code_reviews: NodeRef::new(),
            subagents: NodeRef::new(),
            workflows: NodeRef::new(),
            background: NodeRef::new(),
        }
    }

    pub(super) fn focus(self, concern: ActivityConcern) {
        let button_ref = match concern {
            ActivityConcern::CodeReviews => self.code_reviews,
            ActivityConcern::Subagents => self.subagents,
            ActivityConcern::Workflows => self.workflows,
            ActivityConcern::Background => self.background,
        };
        if let Some(button) = button_ref.try_get_untracked().flatten() {
            let html_el: &HtmlElement = button.as_ref();
            if let Err(err) = html_el.focus() {
                web_sys::console::warn_2(&"activity strip button focus failed".into(), &err);
            }
        }
    }
}

#[must_use]
pub(super) const fn should_show_strip_preview(expanded: bool, has_preview: bool) -> bool {
    !expanded && has_preview
}

#[must_use]
pub(super) const fn strip_button_aria_controls(expanded: bool) -> Option<&'static str> {
    if expanded {
        Some(ACTIVITY_TRAY_PANEL_ID)
    } else {
        None
    }
}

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
    button_ref: NodeRef<html::Button>,
    on_toggle: Callback<ActivityConcern>,
) -> impl IntoView {
    let expanded = Memo::new(move |_| open_concern.get() == Some(ActivityConcern::Subagents));
    let count = Memo::new(move |_| items.with(Vec::len));
    let live_snippet = Memo::new(move |_| {
        items.with(|list| {
            list.first()
                .map(|item| format!("{} \u{00b7} {}", item.role, item.activity_line))
        })
    });

    view! {
        <button
            node_ref=button_ref
            type="button"
            aria-expanded=move || if expanded.get() { "true" } else { "false" }
            aria-controls=move || strip_button_aria_controls(expanded.get())
            class=move || segment_class(expanded.get())
            on:click=move |_| on_toggle.run(ActivityConcern::Subagents)
        >
            <span class="inline-flex flex-none text-info" aria-hidden="true">
                <IconBot class="!w-3.5 !h-3.5" />
            </span>
            <span class="font-display text-[12.4px] font-[590] tracking-[-0.012em] text-text-strong truncate min-w-0">
                {ActivityConcern::Subagents.label()}
            </span>
            <span class=GAUGE_PILL_INFO>
                {move || count.get()}
            </span>
            <Show when=move || should_show_strip_preview(expanded.get(), live_snippet.with(Option::is_some))>
                <span class="bs-shimmer-live text-[11.5px] truncate flex-1 min-w-0 max-md:hidden">
                    {move || live_snippet.get().unwrap_or_default()}
                </span>
            </Show>
            <span class=move || caret_class(expanded.get()) aria-hidden="true">
                <IconChevronDown class="!w-3.5 !h-3.5" />
            </span>
            <span
                class=format!("{PROGRESS_RAIL_STRIP} {PROGRESS_BAR_INDETERMINATE}")
                aria-hidden="true"
            ></span>
        </button>
    }
}

#[derive(Clone, PartialEq, Eq)]
struct WorkflowsStripSummary {
    total_workflows: usize,
    failed_agents: usize,
    pct: u8,
    indeterminate: bool,
    label: String,
}

#[component]
fn WorkflowsStripSegment(
    workflows: Memo<Vec<ActivityWorkflow>>,
    open_concern: Memo<Option<ActivityConcern>>,
    button_ref: NodeRef<html::Button>,
    on_toggle: Callback<ActivityConcern>,
) -> impl IntoView {
    let expanded = Memo::new(move |_| open_concern.get() == Some(ActivityConcern::Workflows));
    let summary = Memo::new(move |_| {
        workflows.with(|list| {
            let total_workflows = list.len();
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
                failed_agents,
                pct,
                indeterminate: pct == 0,
                label,
            }
        })
    });

    view! {
        <button
            node_ref=button_ref
            type="button"
            aria-expanded=move || if expanded.get() { "true" } else { "false" }
            aria-controls=move || strip_button_aria_controls(expanded.get())
            class=move || segment_class(expanded.get())
            on:click=move |_| on_toggle.run(ActivityConcern::Workflows)
        >
            <span class="inline-flex flex-none text-info" aria-hidden="true">
                <IconGitFork class="!w-3.5 !h-3.5" />
            </span>
            <span class="font-display text-[12.4px] font-[590] tracking-[-0.012em] text-text-strong truncate min-w-0">
                {move || summary.with(|cur| cur.label.clone())}
            </span>
            <span class=GAUGE_PILL_INFO>
                {move || summary.with(|cur| cur.total_workflows)}
            </span>
            <Show when=move || summary.with(|cur| cur.failed_agents > 0)>
                <span class=GAUGE_PILL_DANGER>
                    {move || format!("{} failed", summary.with(|cur| cur.failed_agents))}
                </span>
            </Show>
            <span class=move || caret_class(expanded.get()) aria-hidden="true">
                <IconChevronDown class="!w-3.5 !h-3.5" />
            </span>
            <span
                class=move || {
                    if summary.with(|cur| cur.indeterminate) {
                        format!("{PROGRESS_RAIL_STRIP} {PROGRESS_BAR_INDETERMINATE}")
                    } else {
                        format!("{PROGRESS_RAIL_STRIP} {PROGRESS_BAR_DETERMINATE}")
                    }
                }
                style=move || format!("--progress: {}%;", summary.with(|cur| cur.pct))
                aria-hidden="true"
            ></span>
        </button>
    }
}

#[component]
fn BackgroundStripSegment(
    tasks: Memo<Vec<ActivityBackgroundTask>>,
    open_concern: Memo<Option<ActivityConcern>>,
    button_ref: NodeRef<html::Button>,
    on_toggle: Callback<ActivityConcern>,
) -> impl IntoView {
    let expanded = Memo::new(move |_| open_concern.get() == Some(ActivityConcern::Background));
    let count = Memo::new(move |_| tasks.with(Vec::len));
    let live_cmd =
        Memo::new(move |_| tasks.with(|list| list.first().map(|task| task.command.clone())));

    view! {
        <button
            node_ref=button_ref
            type="button"
            aria-expanded=move || if expanded.get() { "true" } else { "false" }
            aria-controls=move || strip_button_aria_controls(expanded.get())
            class=move || segment_class(expanded.get())
            on:click=move |_| on_toggle.run(ActivityConcern::Background)
        >
            <span class="inline-flex flex-none text-review" aria-hidden="true">
                <IconTerminal class="!w-3.5 !h-3.5" />
            </span>
            <span class="font-display text-[12.4px] font-[590] tracking-[-0.012em] text-text-strong truncate min-w-0">
                {ActivityConcern::Background.label()}
            </span>
            <span class=GAUGE_PILL_INFO>
                {move || count.get()}
            </span>
            <Show when=move || should_show_strip_preview(expanded.get(), live_cmd.with(Option::is_some))>
                <span class="bs-shimmer-live font-mono text-[11px] truncate flex-1 min-w-0 max-md:hidden">
                    {move || live_cmd.get().unwrap_or_default()}
                </span>
            </Show>
            <span class=move || caret_class(expanded.get()) aria-hidden="true">
                <IconChevronDown class="!w-3.5 !h-3.5" />
            </span>
            <span
                class=format!("{PROGRESS_RAIL_STRIP} {PROGRESS_BAR_INDETERMINATE} [--rail-tone:var(--review)]")
                aria-hidden="true"
            ></span>
        </button>
    }
}

#[derive(Clone, PartialEq, Eq)]
struct CodeReviewStripSummary {
    done_lenses: usize,
    total_lenses: usize,
    failed_lenses: usize,
    pct: u8,
    preview: Option<String>,
}

#[component]
fn CodeReviewStripSegment(
    reviews: Memo<Vec<CodeReviewGroupSummary>>,
    open_concern: Memo<Option<ActivityConcern>>,
    button_ref: NodeRef<html::Button>,
    on_toggle: Callback<ActivityConcern>,
) -> impl IntoView {
    let expanded = Memo::new(move |_| open_concern.get() == Some(ActivityConcern::CodeReviews));
    let summary = Memo::new(move |_| {
        reviews.with(|list| {
            let total_lenses: usize = list.iter().map(|group| group.lenses.len()).sum();
            let done_lenses: usize = list.iter().map(|group| group.done_count).sum();
            let failed_lenses: usize = list.iter().map(|group| group.failed_count).sum();
            let pct = done_lenses
                .saturating_mul(100)
                .checked_div(total_lenses)
                .and_then(|value| u8::try_from(value.min(100)).ok())
                .unwrap_or(0);
            let preview = list.iter().find_map(|group| {
                group
                    .lenses
                    .iter()
                    .find(|lens| lens.status == beamshift_contracts::ManagerSubagentStatus::Running)
                    .map(|lens| format!("{} \u{00b7} {}", lens.full_name, lens.summary))
            });
            CodeReviewStripSummary {
                done_lenses,
                total_lenses,
                failed_lenses,
                pct,
                preview,
            }
        })
    });

    view! {
        <button
            node_ref=button_ref
            type="button"
            aria-expanded=move || if expanded.get() { "true" } else { "false" }
            aria-controls=move || strip_button_aria_controls(expanded.get())
            class=move || segment_class(expanded.get())
            on:click=move |_| on_toggle.run(ActivityConcern::CodeReviews)
        >
            <span class="inline-flex flex-none text-info" aria-hidden="true">
                <IconShield class="!w-3.5 !h-3.5" />
            </span>
            <span class="font-display text-[12.4px] font-[590] tracking-[-0.012em] text-text-strong truncate min-w-0">
                {ActivityConcern::CodeReviews.label()}
            </span>
            <span class=GAUGE_PILL_INFO>
                {move || {
                    summary.with(|cur| format!("{}/{}", cur.done_lenses, cur.total_lenses))
                }}
            </span>
            <Show when=move || summary.with(|cur| cur.failed_lenses > 0)>
                <span class=GAUGE_PILL_DANGER>
                    {move || format!("{} failed", summary.with(|cur| cur.failed_lenses))}
                </span>
            </Show>
            <Show when=move || {
                should_show_strip_preview(expanded.get(), summary.with(|cur| cur.preview.is_some()))
            }>
                <span class="bs-shimmer-live text-[11.5px] truncate flex-1 min-w-0 max-md:hidden">
                    {move || summary.with(|cur| cur.preview.clone().unwrap_or_default())}
                </span>
            </Show>
            <span class=move || caret_class(expanded.get()) aria-hidden="true">
                <IconChevronDown class="!w-3.5 !h-3.5" />
            </span>
            <span
                class=move || {
                    if summary.with(|cur| cur.pct == 0) {
                        format!("{PROGRESS_RAIL_STRIP} {PROGRESS_BAR_INDETERMINATE}")
                    } else {
                        format!("{PROGRESS_RAIL_STRIP} {PROGRESS_BAR_DETERMINATE}")
                    }
                }
                style=move || format!("--progress: {}%;", summary.with(|cur| cur.pct))
                aria-hidden="true"
            ></span>
        </button>
    }
}

#[component]
pub fn ActivityLiveStrip(
    concerns: Memo<Vec<ActivityConcern>>,
    code_reviews: Memo<Vec<CodeReviewGroupSummary>>,
    standalone_subagents: Memo<Vec<ActivitySubagentItem>>,
    workflows: Memo<Vec<ActivityWorkflow>>,
    background_tasks: Memo<Vec<ActivityBackgroundTask>>,
    open_concern: Memo<Option<ActivityConcern>>,
    button_refs: StripButtonRefs,
    on_toggle: Callback<ActivityConcern>,
) -> impl IntoView {
    let has_code_reviews =
        Memo::new(move |_| concerns.with(|list| list.contains(&ActivityConcern::CodeReviews)));
    let has_subagents =
        Memo::new(move |_| concerns.with(|list| list.contains(&ActivityConcern::Subagents)));
    let has_workflows =
        Memo::new(move |_| concerns.with(|list| list.contains(&ActivityConcern::Workflows)));
    let has_background =
        Memo::new(move |_| concerns.with(|list| list.contains(&ActivityConcern::Background)));

    view! {
        <div
            class="h-[38px] max-sm:h-[40px] p-[3px] flex items-stretch gap-0.5 flex-none min-w-0"
            role="region"
            aria-label="Activity status strip"
        >
            <Show when=move || has_code_reviews.get()>
                <CodeReviewStripSegment
                    reviews=code_reviews
                    open_concern=open_concern
                    button_ref=button_refs.code_reviews
                    on_toggle=on_toggle
                />
            </Show>
            <Show when=move || has_code_reviews.get() && (has_subagents.get() || has_workflows.get() || has_background.get())>
                <span
                    class="w-px h-3.5 self-center bg-border-strong flex-none"
                    aria-hidden="true"
                ></span>
            </Show>
            <Show when=move || has_subagents.get()>
                <SubagentsStripSegment
                    items=standalone_subagents
                    open_concern=open_concern
                    button_ref=button_refs.subagents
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
                    button_ref=button_refs.workflows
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
                    button_ref=button_refs.background
                    on_toggle=on_toggle
                />
            </Show>
        </div>
    }
}
