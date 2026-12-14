// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{ManagerRunStatusDto, ManagerToolCategory};
use leptos::prelude::*;
use serde_json::Value;

use crate::icons::{
    IconAlertCircle, IconArrowUpRight, IconBraces, IconCheck, IconChevronRight, IconCircleCheck,
    IconColumns, IconFileText, IconPlay, IconQuote, IconTerminal,
};
use crate::manager::boot_status::progress_percent;
use crate::markdown::{render_inline_markdown, safe_project_file_href};

const SPINE_LIVE_RING_CLASS: &str = "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-live-bg shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--live)_34%,transparent)] flex-none";

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ExpandKey {
    Thinking(i64),
    Exploration(i64),
    Milestone(i64),
    MilestoneRaw(i64),
    BranchCall(i64),
    BranchResult(i64),
}

pub fn toggle_expand(expanded: RwSignal<HashSet<ExpandKey>>, key: ExpandKey) {
    expanded.update(|set| {
        if set.contains(&key) {
            set.retain(|item| *item != key);
        } else {
            set.extend(std::iter::once(key));
        }
    });
}

pub fn is_expanded(expanded: RwSignal<HashSet<ExpandKey>>, key: ExpandKey) -> bool {
    expanded.with(|set| set.contains(&key))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ToolRunStatus {
    Running,
    Done,
    Error,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolExecution {
    pub block_id: i64,
    pub category: ManagerToolCategory,
    pub name: String,
    pub label: String,
    pub summary: String,
    pub input: String,
    pub output: Option<String>,
    pub status: ToolRunStatus,
    pub task_id: Option<i64>,
    pub draft_path: Option<String>,
    pub status_label: Option<String>,
    pub description: Option<String>,
    pub quotes: Vec<String>,
}

impl ToolExecution {
    pub fn chip_label(&self) -> String {
        let trimmed = self.summary.trim();
        if !trimmed.is_empty() {
            return truncate_chars(trimmed.rsplit('/').next().unwrap_or(trimmed), 28);
        }
        let label = self.label.trim();
        if !label.is_empty() {
            return truncate_chars(label, 28);
        }
        self.name.clone()
    }

    pub fn display_label(&self) -> String {
        let base = if self.label.trim().is_empty() {
            self.name.as_str()
        } else {
            self.label.trim()
        };
        if self.status == ToolRunStatus::Error {
            format!("{base} failed")
        } else {
            base.to_owned()
        }
    }

    pub fn display_summary(&self) -> String {
        if self.status == ToolRunStatus::Error
            && let Some(err_out) = self.output.as_deref()
        {
            let first = err_out.lines().next().unwrap_or(err_out).trim();
            if !first.is_empty() {
                return truncate_chars(first, 96);
            }
        }
        let trimmed = self.summary.trim();
        if !trimmed.is_empty() {
            return truncate_chars(trimmed, 96);
        }
        self.output_preview()
    }

    pub fn output_preview(&self) -> String {
        let Some(raw) = self.output.as_deref() else {
            return String::from("Running…");
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return String::from("Completed");
        }
        let first_line = trimmed.lines().next().unwrap_or(trimmed).trim();
        truncate_chars(first_line, 96)
    }
}

#[component]
pub fn MilestoneToolRow(
    tool: ToolExecution,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    on_open_task: Callback<i64>,
) -> impl IntoView {
    let block_id = tool.block_id;
    let is_error = tool.status == ToolRunStatus::Error;
    let is_running = tool.status == ToolRunStatus::Running;
    let label = tool.display_label();
    let summary = tool.display_summary();
    let status_label = (!is_error).then(|| tool.status_label.clone()).flatten();
    let quote_count = if is_error { 0 } else { tool.quotes.len() };
    let body_data = StoredValue::new(MilestoneBodyData::from_tool(tool));
    let expand_key = ExpandKey::Milestone(block_id);
    let raw_key = ExpandKey::MilestoneRaw(block_id);

    let (node_cls, card_cls, head_cls, label_cls, summary_cls) = milestone_classes(is_error);

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {if is_running {
                running_spine_dot_node().into_any()
            } else {
                view! {
                    <span class=node_cls aria-hidden="true">
                        {milestone_node_icon(is_error)}
                    </span>
                }
                .into_any()
            }}
            <div class="min-w-0 flex flex-col">
                <div class=card_cls>
                    <button
                        type="button"
                        aria-expanded=move || if is_expanded(expanded, expand_key) { "true" } else { "false" }
                        class=head_cls
                        on:click=move |_| toggle_expand(expanded, expand_key)
                    >
                        <span class=label_cls>{label}</span>
                        <span class=summary_cls>{summary}</span>
                        <span class="flex items-center gap-2 flex-none">
                            {status_label.map(|status| {
                                view! {
                                    <span class="h-5 px-1.5 rounded-[5px] bg-active text-[11px] font-medium text-text inline-flex items-center whitespace-nowrap max-sm:hidden">
                                        {status}
                                    </span>
                                }
                            })}
                            {(quote_count > 0).then(|| {
                                let text = if quote_count == 1 {
                                    String::from("1 quote")
                                } else {
                                    format!("{quote_count} quotes")
                                };
                                view! {
                                    <span class="text-[12px] text-text-muted whitespace-nowrap max-sm:hidden">
                                        {text}
                                    </span>
                                }
                            })}
                            <span class=move || rotating_chevron_class(is_expanded(expanded, expand_key))>
                                <IconChevronRight class="!w-3 !h-3" />
                            </span>
                        </span>
                    </button>
                    <Show when=move || is_expanded(expanded, expand_key)>
                        <MilestoneToolBody
                            data=body_data
                            raw_key=raw_key
                            expanded=expanded
                            project_id=project_id
                            project_root=project_root
                            on_open_task=on_open_task
                        />
                    </Show>
                </div>
            </div>
        </div>
    }
}

#[derive(Clone)]
struct MilestoneBodyData {
    is_error: bool,
    task_id: Option<i64>,
    draft_path: Option<String>,
    description: Option<String>,
    quotes: Vec<String>,
    formatted_input: String,
    formatted_output: Option<String>,
}

impl MilestoneBodyData {
    fn from_tool(tool: ToolExecution) -> Self {
        let is_error = tool.status == ToolRunStatus::Error;
        Self {
            is_error,
            task_id: (!is_error).then_some(tool.task_id).flatten(),
            draft_path: (!is_error).then_some(tool.draft_path).flatten(),
            description: (!is_error)
                .then_some(tool.description)
                .flatten()
                .filter(|d| !d.trim().is_empty()),
            quotes: if is_error { Vec::new() } else { tool.quotes },
            formatted_input: pretty_json(&tool.input),
            formatted_output: tool.output.as_deref().map(pretty_json),
        }
    }

    fn has_structured_body(&self) -> bool {
        self.description.is_some() || !self.quotes.is_empty() || self.draft_path.is_some()
    }
}

#[component]
fn MilestoneToolBody(
    data: StoredValue<MilestoneBodyData>,
    raw_key: ExpandKey,
    expanded: RwSignal<HashSet<ExpandKey>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    on_open_task: Callback<i64>,
) -> impl IntoView {
    let body = data.get_value();
    let wrap_cls = if body.is_error {
        "px-3 py-2.5 border-t border-[var(--danger-ring)] flex flex-col gap-2.5 min-w-0"
    } else {
        "px-3 py-2.5 border-t border-border flex flex-col gap-2.5 min-w-0"
    };
    let pid = project_id.get_untracked();
    let root = project_root.get_untracked();
    let has_structured = body.has_structured_body();
    let draft_card = body
        .draft_path
        .as_deref()
        .map(|path| render_draft_card(path, body.task_id, &pid, &root));
    let quote_section =
        (!body.quotes.is_empty()).then(|| render_quotes_section(&body.quotes, &pid, &root));

    view! {
        <div class=wrap_cls>
            {body.description.map(|desc| view! {
                <p class="text-[13px] leading-[1.6] text-text whitespace-pre-wrap [overflow-wrap:anywhere]">
                    {desc}
                </p>
            })}
            {quote_section}
            {draft_card}
            {render_milestone_output(body.is_error, has_structured, body.formatted_output.as_deref())}
            <div class="flex items-center gap-1.5 flex-wrap">
                {body.task_id.map(|id| {
                    view! {
                        <button
                            type="button"
                            class="h-7 px-2.5 rounded-[8px] text-[12.5px] font-medium inline-flex items-center gap-1.5 text-text bg-surface-hi hover:bg-active shadow-[inset_0_0_0_1px_var(--border)] cursor-pointer transition-colors"
                            on:click=move |_| on_open_task.run(id)
                        >
                            <IconColumns class="!w-3.5 !h-3.5" />
                            <span>"Open on Board"</span>
                        </button>
                    }
                })}
                <button
                    type="button"
                    aria-expanded=move || if is_expanded(expanded, raw_key) { "true" } else { "false" }
                    class="ml-auto h-7 px-2.5 rounded-[8px] text-[12px] font-medium inline-flex items-center gap-1.5 text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                    on:click=move |_| toggle_expand(expanded, raw_key)
                >
                    <IconBraces class="!w-3.5 !h-3.5" />
                    <span>"Raw JSON"</span>
                </button>
            </div>
            <Show when=move || is_expanded(expanded, raw_key)>
                <MilestoneRawJson data=data />
            </Show>
        </div>
    }
}

#[component]
fn MilestoneRawJson(data: StoredValue<MilestoneBodyData>) -> impl IntoView {
    let body = data.get_value();
    view! {
        <div class="flex flex-col gap-2 min-w-0">
            <div>
                <div class="text-[11.5px] font-medium text-text-muted mb-1">"Input"</div>
                <pre class="font-mono text-[12px] leading-[1.6] text-text bg-well rounded-[8px] px-3 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-56">
                    {body.formatted_input}
                </pre>
            </div>
            {body.formatted_output.map(|out| {
                view! {
                    <div>
                        <div class="text-[11.5px] font-medium text-text-muted mb-1">"Output"</div>
                        <pre class="font-mono text-[12px] leading-[1.6] text-text bg-well rounded-[8px] px-3 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-56">
                            {out}
                        </pre>
                    </div>
                }
            })}
        </div>
    }
}

fn render_milestone_output(
    is_error: bool,
    has_structured: bool,
    formatted_output: Option<&str>,
) -> Option<AnyView> {
    if is_error {
        let text = formatted_output
            .unwrap_or("Tool execution failed.")
            .to_owned();
        return Some(
            view! {
                <pre class="font-mono text-[12px] leading-[1.6] text-danger-text bg-danger-bg rounded-[8px] px-3 py-2.5 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-60">
                    {text}
                </pre>
            }
            .into_any(),
        );
    }
    if has_structured {
        return None;
    }
    match formatted_output {
        Some(output) => Some(
            view! {
                <pre class="font-mono text-[12px] leading-[1.6] text-text bg-well rounded-[8px] px-3 py-2.5 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-60">
                    {output.to_owned()}
                </pre>
            }
            .into_any(),
        ),
        None => Some(
            view! {
                <div class="text-[12.5px] text-text-muted">"Executing tool…"</div>
            }
            .into_any(),
        ),
    }
}

fn render_quotes_section(
    quotes: &[String],
    project_id: &str,
    project_root: &str,
) -> impl IntoView + use<> {
    let count = quotes.len();
    let heading = if count == 1 {
        String::from("1 verbatim quote")
    } else {
        format!("{count} verbatim quotes")
    };
    let items: Vec<AnyView> = quotes
        .iter()
        .map(|quote| {
            view! {
                <div class="border-l-2 border-border-strong pl-2.5 text-[13px] leading-[1.55] text-text">
                    {render_inline_markdown(quote, project_id, project_root)}
                </div>
            }
            .into_any()
        })
        .collect();
    view! {
        <div class="flex flex-col gap-1.5">
            <div class="flex items-center gap-1.5 text-[12px] font-medium text-text-muted">
                <IconQuote class="!w-3 !h-3" />
                <span>{heading}</span>
            </div>
            {items}
        </div>
    }
}

fn render_draft_card(
    draft_path: &str,
    task_id: Option<i64>,
    project_id: &str,
    project_root: &str,
) -> impl IntoView + use<> {
    let file_name = draft_path
        .rsplit('/')
        .next()
        .unwrap_or(draft_path)
        .to_owned();
    let subtitle = match task_id {
        Some(id) => format!("Design draft · attached to #{id}"),
        None => String::from("Draft artifact"),
    };
    let safe_href = safe_project_file_href(draft_path, project_id, project_root);

    view! {
        <div class="flex items-center gap-3 px-3 py-2.5 rounded-[9px] bg-well min-w-0">
            <span class="w-8 h-8 rounded-[8px] grid place-items-center bg-surface-hi shadow-[inset_0_0_0_1px_var(--border)] text-text flex-none">
                <IconFileText class="!w-4 !h-4" />
            </span>
            <span class="flex-1 min-w-0 flex flex-col gap-0.5">
                <span class="font-mono text-[12.5px] text-text-strong truncate">{file_name}</span>
                <span class="text-[12px] text-text-muted truncate">{subtitle}</span>
            </span>
            {safe_href.map(|href| {
                view! {
                    <a
                        href=href
                        target="_blank"
                        rel="noopener noreferrer"
                        class="h-7 px-2.5 rounded-[8px] text-[12.5px] font-medium inline-flex items-center gap-1.5 text-text bg-surface-hi hover:bg-active shadow-[inset_0_0_0_1px_var(--border)] cursor-pointer transition-colors flex-none"
                    >
                        <IconArrowUpRight class="!w-3.5 !h-3.5" />
                        <span>"Open"</span>
                    </a>
                }
            })}
        </div>
    }
}

#[component]
pub fn BranchedToolCard(
    tool: ToolExecution,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let call_key = ExpandKey::BranchCall(tool.block_id);
    let result_key = ExpandKey::BranchResult(tool.block_id);
    let is_running = tool.status == ToolRunStatus::Running;
    let is_error = tool.status == ToolRunStatus::Error;
    let target = tool.summary.trim().to_owned();
    let output_summary = tool.output_preview();
    let pretty_in = StoredValue::new(pretty_json(&tool.input));
    let pretty_out = tool
        .output
        .as_deref()
        .map(pretty_json)
        .map(StoredValue::new);
    let name = tool.name;

    let pair_cls = if is_running {
        "rounded-[11px] bg-surface shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--live)_34%,var(--border-strong))] min-w-0 overflow-hidden"
    } else if is_error {
        "rounded-[11px] bg-surface/70 shadow-[inset_0_0_0_1px_var(--danger-ring)] min-w-0 overflow-hidden"
    } else {
        "rounded-[11px] bg-surface/70 shadow-[inset_0_0_0_1px_var(--border-strong)] min-w-0 overflow-hidden"
    };

    view! {
        <div class="relative min-w-0 before:content-[''] before:absolute before:-left-3.5 max-sm:before:-left-2.5 before:top-[17px] before:w-3.5 max-sm:before:w-2.5 before:h-px before:bg-border-strong">
            <div class=pair_cls>
                <div class="min-w-0">
                    <button
                        type="button"
                        aria-expanded=move || if is_expanded(expanded, call_key) { "true" } else { "false" }
                        class="w-full h-[34px] px-[11px] flex items-center gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors text-left"
                        on:click=move |_| toggle_expand(expanded, call_key)
                    >
                        <span class=move || rotating_chevron_class(is_expanded(expanded, call_key))>
                            <IconChevronRight class="!w-3 !h-3" />
                        </span>
                        {if is_running {
                            view! { <IconPlay class="!w-3.5 !h-3.5 text-live flex-none" /> }.into_any()
                        } else {
                            view! { <IconTerminal class="!w-3.5 !h-3.5 text-text-muted flex-none" /> }.into_any()
                        }}
                        <span class="font-mono text-[11.5px] font-medium text-text-muted whitespace-nowrap flex-none">
                            {name}
                        </span>
                        <span class="font-mono text-[12px] text-text-muted truncate flex-1 min-w-0">
                            {target}
                        </span>
                        {is_running.then(|| view! {
                            <span class="w-[7px] h-[7px] rounded-full bg-live flex-none motion-safe:animate-live-pulse"></span>
                        })}
                    </button>
                    <Show when=move || is_expanded(expanded, call_key)>
                        <div class="px-[11px] pb-[11px] min-w-0">
                            <pre class="font-mono text-[12px] leading-[1.6] text-text bg-well rounded-[8px] px-3 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-56">
                                {pretty_in.get_value()}
                            </pre>
                        </div>
                    </Show>
                </div>
                {pretty_out.map(|out| {
                    view! {
                        <BranchedToolResult
                            result_key=result_key
                            expanded=expanded
                            is_error=is_error
                            summary=output_summary
                            output=out
                        />
                    }
                })}
            </div>
        </div>
    }
}

#[component]
fn BranchedToolResult(
    result_key: ExpandKey,
    expanded: RwSignal<HashSet<ExpandKey>>,
    is_error: bool,
    summary: String,
    output: StoredValue<String>,
) -> impl IntoView {
    let res_wrap_cls = if is_error {
        "border-t border-[var(--danger-ring)] bg-danger-bg min-w-0"
    } else {
        "border-t border-border min-w-0"
    };
    let sum_cls = if is_error {
        "text-[12.5px] font-medium text-danger-text truncate flex-1 min-w-0"
    } else {
        "text-[12.5px] font-medium text-text truncate flex-1 min-w-0"
    };
    let out_cls = if is_error {
        "font-mono text-[12px] leading-[1.6] text-danger-text bg-danger-bg rounded-[8px] px-3 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-60"
    } else {
        "font-mono text-[12px] leading-[1.6] text-text bg-well rounded-[8px] px-3 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-60"
    };

    view! {
        <div class=res_wrap_cls>
            <button
                type="button"
                aria-expanded=move || if is_expanded(expanded, result_key) { "true" } else { "false" }
                class="w-full h-[34px] px-[11px] flex items-center gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors text-left"
                on:click=move |_| toggle_expand(expanded, result_key)
            >
                <span class=move || rotating_chevron_class(is_expanded(expanded, result_key))>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
                {if is_error {
                    view! { <IconAlertCircle class="!w-3.5 !h-3.5 text-danger-text flex-none" /> }.into_any()
                } else {
                    view! { <IconCheck class="!w-3.5 !h-3.5 text-live flex-none" /> }.into_any()
                }}
                <span class=sum_cls>{summary}</span>
            </button>
            <Show when=move || is_expanded(expanded, result_key)>
                <div class="px-[11px] pb-[11px] min-w-0">
                    <pre class=out_cls>{output.get_value()}</pre>
                </div>
            </Show>
        </div>
    }
}

fn milestone_classes(
    is_error: bool,
) -> (
    &'static str,
    &'static str,
    &'static str,
    &'static str,
    &'static str,
) {
    let node = if is_error {
        "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none"
    } else {
        "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-live-bg text-live shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--live)_28%,transparent)] flex-none"
    };
    let card = if is_error {
        "rounded-[11px] bg-surface/70 shadow-[inset_0_0_0_1px_var(--danger-ring)] overflow-hidden min-w-0"
    } else {
        "rounded-[11px] bg-surface/70 shadow-[inset_0_0_0_1px_var(--border-strong)] overflow-hidden min-w-0"
    };
    let head = if is_error {
        "w-full min-h-[34px] px-[11px] py-1.5 flex items-center gap-2 min-w-0 bg-danger-bg hover:opacity-95 cursor-pointer transition-colors text-left"
    } else {
        "w-full min-h-[34px] px-[11px] py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors text-left"
    };
    let label = if is_error {
        "text-[13px] font-semibold text-danger-text whitespace-nowrap flex-none"
    } else {
        "text-[13px] font-semibold text-text-strong whitespace-nowrap flex-none"
    };
    let summary = if is_error {
        "text-[13px] text-danger-text/90 truncate flex-1 min-w-0"
    } else {
        "text-[13px] text-text-muted truncate flex-1 min-w-0"
    };
    (node, card, head, label, summary)
}

fn milestone_node_icon(is_error: bool) -> AnyView {
    if is_error {
        view! { <IconAlertCircle class="!w-3.5 !h-3.5" /> }.into_any()
    } else {
        view! { <IconCircleCheck class="!w-3.5 !h-3.5" /> }.into_any()
    }
}

pub fn running_spine_dot_node() -> impl IntoView {
    view! {
        <span class=SPINE_LIVE_RING_CLASS aria-hidden="true">
            <span class="w-[7px] h-[7px] rounded-full bg-live motion-safe:animate-live-pulse"></span>
        </span>
    }
}

pub fn working_spine_dot_node(
    progress_bps: Memo<Option<u16>>,
    label: Memo<String>,
) -> impl IntoView {
    let dot_size = move || {
        let bps = progress_bps
            .get()
            .unwrap_or(0)
            .min(ManagerRunStatusDto::MAX_PROGRESS_BPS);
        let px = 7.0 + (f64::from(bps) / f64::from(ManagerRunStatusDto::MAX_PROGRESS_BPS)) * 11.0;
        format!("{px:.2}px")
    };
    view! {
        <span
            class=SPINE_LIVE_RING_CLASS
            role=move || progress_bps.get().map(|_| "progressbar")
            aria-valuemin=move || progress_bps.get().map(|_| "0")
            aria-valuemax=move || progress_bps.get().map(|_| "100")
            aria-valuenow=move || progress_bps.get().map(|bps| progress_percent(bps).to_string())
            aria-label=move || progress_bps.get().map(|_| label.get())
            aria-hidden=move || progress_bps.get().is_none().then_some("true")
        >
            <span
                class="rounded-full bg-live transition-[width,height] duration-300 ease-out motion-reduce:transition-none motion-safe:animate-live-pulse"
                style:width=dot_size
                style:height=dot_size
            ></span>
        </span>
    }
}

pub const fn rotating_chevron_class(open: bool) -> &'static str {
    if open {
        "inline-flex rotate-90 transition-transform text-text-muted flex-none"
    } else {
        "inline-flex transition-transform text-text-muted flex-none"
    }
}

pub const fn spine_item_class(has_next: bool) -> &'static str {
    if has_next {
        "relative grid grid-cols-[24px_minmax(0,1fr)] gap-x-2.5 max-sm:gap-x-2 items-start min-w-0 before:content-[''] before:absolute before:left-[11.5px] before:top-[29px] before:-bottom-[13px] before:w-px before:bg-border-strong before:pointer-events-none"
    } else {
        "relative grid grid-cols-[24px_minmax(0,1fr)] gap-x-2.5 max-sm:gap-x-2 items-start min-w-0"
    }
}

pub fn pretty_json(raw: &str) -> String {
    serde_json::from_str::<Value>(raw)
        .and_then(|val| serde_json::to_string_pretty(&val))
        .unwrap_or_else(|_| raw.to_owned())
}

pub fn truncate_chars(text: &str, limit: usize) -> String {
    let mut chars = text.chars();
    let taken: String = chars.by_ref().take(limit).collect();
    if chars.next().is_some() {
        format!("{}…", taken.trim_end())
    } else {
        taken
    }
}
