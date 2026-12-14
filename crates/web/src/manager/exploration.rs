// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::ManagerToolKind;
use leptos::prelude::*;

use crate::icons::{
    IconAlertCircle, IconBraces, IconBrain, IconCheck, IconChevronRight, IconColumns,
    IconExternalLink, IconFileSearch, IconFileText, IconPencil, IconSearch, IconTerminal,
};
use crate::manager::tool_view::{
    ExpandKey, ShimmerPace, ToolExecution, ToolRunStatus, ToolStableId, is_expanded, pretty_json,
    rotating_chevron_class, running_shimmer_pace, running_spine_dot_node, spine_item_class,
    toggle_expand,
};

const MAX_PREVIEW_CHIPS: usize = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExplorationHeader {
    title: String,
    live_target: Option<String>,
    chips: Vec<String>,
    overflow_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExplorationDisplayItem {
    Single(Box<ToolExecution>),
    SchemaBatch {
        id: ToolStableId,
        tools: Vec<ToolExecution>,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SchemaBatchState {
    Running,
    Loaded,
    NotFound,
    Failed,
}

#[component]
pub fn ExplorationGroupRow(
    id: ToolStableId,
    tools: Vec<ToolExecution>,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let key = StoredValue::new(ExpandKey::Exploration(id));
    let running_pace = running_shimmer_pace(&tools);
    let any_running = running_pace.is_some();
    let any_real_error = has_real_exploration_error(&tools);
    let header = build_exploration_header(&tools);
    let has_chips = !header.chips.is_empty();
    let node_icon_kind = group_node_kind(&tools);
    let display_items = StoredValue::new(collapse_schema_runs(tools));

    let node_cls = if any_real_error {
        "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-danger-bg text-danger-text shadow-[inset_0_0_0_1px_var(--danger-ring)] flex-none"
    } else {
        "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-well text-text-muted shadow-[inset_0_0_0_1px_var(--border)] flex-none"
    };
    let title_tooltip = header.title.clone();
    let title_cls = if let Some(pace) = running_pace {
        format!(
            "text-[13px] font-medium min-w-0 truncate flex-[0_1_auto] {}",
            pace.text_class()
        )
    } else if has_chips {
        String::from("text-[13px] font-medium text-text min-w-0 truncate flex-[0_1_auto]")
    } else {
        String::from("text-[13px] font-medium text-text min-w-0 flex-1 truncate")
    };

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {if any_running {
                running_spine_dot_node().into_any()
            } else {
                view! {
                    <span class=node_cls aria-hidden="true">
                        {if any_real_error {
                            view! { <IconAlertCircle class="!w-3.5 !h-3.5" /> }.into_any()
                        } else {
                            render_group_node_icon(node_icon_kind)
                        }}
                    </span>
                }
                .into_any()
            }}

            <div class="min-w-0 flex flex-col">
                <button
                    type="button"
                    aria-expanded=move || {
                        if key.with_value(|k| is_expanded(expanded, k)) {
                            "true"
                        } else {
                            "false"
                        }
                    }
                    class="w-full min-h-[34px] px-2 pl-1.5 rounded-[9px] flex items-center gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors text-left"
                    on:click=move |_| key.with_value(|k| toggle_expand(expanded, k))
                >
                    <span class=title_cls title=title_tooltip>
                        {header.title}
                    </span>
                    {header.live_target.map(|target| {
                        let target_tooltip = target.clone();
                        view! {
                            <span
                                class="font-mono text-[12px] text-text-muted truncate flex-1 min-w-0"
                                title=target_tooltip
                            >
                                {target}
                            </span>
                        }
                    })}
                    {has_chips.then(|| render_preview_chips(header.chips, header.overflow_count))}
                    <span class=move || {
                        let base =
                            rotating_chevron_class(key.with_value(|k| is_expanded(expanded, k)));
                        format!("ml-auto {base}")
                    }>
                        <IconChevronRight class="!w-3 !h-3" />
                    </span>
                </button>

                <Show when=move || key.with_value(|k| is_expanded(expanded, k))>
                    <div class="mt-1 mb-0.5 rounded-[11px] bg-surface/65 shadow-[inset_0_0_0_1px_var(--border)] divide-y divide-border/60 overflow-hidden min-w-0">
                        {display_items
                            .get_value()
                            .into_iter()
                            .map(|item| match item {
                                ExplorationDisplayItem::Single(tool) => view! {
                                    <ExplorationStepRow tool=*tool expanded=expanded nested=false />
                                }
                                .into_any(),
                                ExplorationDisplayItem::SchemaBatch { id, tools } => view! {
                                    <SchemaBatchRow id=id tools=tools expanded=expanded />
                                }
                                .into_any(),
                            })
                            .collect_view()}
                    </div>
                </Show>
            </div>
        </div>
    }
}

fn render_preview_chips(chips: Vec<String>, overflow: usize) -> impl IntoView {
    view! {
        <span class="flex items-center gap-1.5 flex-1 min-w-0 overflow-hidden">
            {chips
                .into_iter()
                .map(|chip| {
                    let chip_tooltip = chip.clone();
                    view! {
                        <span
                            class="h-5 px-1.5 rounded-[5px] bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11.5px] text-text-muted inline-flex items-center max-w-[168px] max-sm:max-w-[112px] truncate flex-[0_1_auto]"
                            title=chip_tooltip
                        >
                            {chip}
                        </span>
                    }
                })
                .collect_view()}
            {(overflow > 0).then(|| {
                view! {
                    <span class="h-5 px-1.5 rounded-[5px] bg-well shadow-[inset_0_0_0_1px_var(--border)] font-mono text-[11px] text-text-muted inline-flex items-center whitespace-nowrap flex-none">
                        {format!("+{overflow}")}
                    </span>
                }
            })}
        </span>
    }
}

#[component]
fn SchemaBatchRow(
    id: ToolStableId,
    tools: Vec<ToolExecution>,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let key = StoredValue::new(ExpandKey::ExplorationSchemaGroup(id));
    let state = schema_batch_state(&tools);
    let summary = format_schema_batch_label(&tools);
    let summary_tooltip = summary.clone();
    let stored = StoredValue::new(tools);
    let summary_cls = match state {
        SchemaBatchState::Running => format!(
            "text-[12px] truncate flex-1 min-w-0 {}",
            ShimmerPace::Fast.text_class()
        ),
        SchemaBatchState::Failed => {
            String::from("text-[12px] text-danger-text truncate flex-1 min-w-0")
        }
        SchemaBatchState::Loaded | SchemaBatchState::NotFound => {
            String::from("text-[12px] text-text-muted truncate flex-1 min-w-0")
        }
    };

    view! {
        <div class="min-w-0">
            <button
                type="button"
                aria-expanded=move || {
                    if key.with_value(|k| is_expanded(expanded, k)) {
                        "true"
                    } else {
                        "false"
                    }
                }
                class="w-full min-h-[34px] px-3 py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover/70 cursor-pointer transition-colors text-left"
                on:click=move |_| key.with_value(|k| toggle_expand(expanded, k))
            >
                <span class="text-text-muted flex-none" aria-hidden="true">
                    <IconBraces class="!w-3.5 !h-3.5" />
                </span>
                <span class="text-[12px] font-semibold text-text-muted whitespace-nowrap flex-none">
                    "Schemas"
                </span>
                <span class=summary_cls title=summary_tooltip>
                    {summary}
                </span>
                {render_schema_batch_status(state)}
                <span class=move || {
                    rotating_chevron_class(key.with_value(|k| is_expanded(expanded, k)))
                }>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </button>
            <Show when=move || key.with_value(|k| is_expanded(expanded, k))>
                <div class="border-t border-border/50 bg-well/40 divide-y divide-border/50 pl-4 min-w-0">
                    {stored
                        .get_value()
                        .into_iter()
                        .map(|tool| view! { <ExplorationStepRow tool=tool expanded=expanded nested=true /> })
                        .collect_view()}
                </div>
            </Show>
        </div>
    }
}

fn render_schema_batch_status(state: SchemaBatchState) -> AnyView {
    match state {
        SchemaBatchState::Running => view! {
            <span class="w-[7px] h-[7px] rounded-full bg-live flex-none motion-safe:animate-live-pulse"></span>
        }
        .into_any(),
        SchemaBatchState::Loaded => view! {
            <IconCheck class="!w-3.5 !h-3.5 text-text-muted flex-none" />
        }
        .into_any(),
        SchemaBatchState::NotFound => view! {
            <span class="h-5 px-1.5 rounded-[5px] bg-well text-[11px] font-medium text-text-muted inline-flex items-center whitespace-nowrap flex-none">
                "Not found"
            </span>
        }
        .into_any(),
        SchemaBatchState::Failed => view! {
            <span class="inline-flex items-center gap-1 flex-none">
                <span class="h-5 px-1.5 rounded-[5px] bg-danger-bg text-[11px] font-medium text-danger-text inline-flex items-center whitespace-nowrap">
                    "Failed"
                </span>
                <IconAlertCircle class="!w-3.5 !h-3.5 text-danger-text flex-none" />
            </span>
        }
        .into_any(),
    }
}

#[component]
fn ExplorationStepRow(
    tool: ToolExecution,
    expanded: RwSignal<HashSet<ExpandKey>>,
    nested: bool,
) -> impl IntoView {
    let item_key = StoredValue::new(ExpandKey::ExplorationItem(tool.stable_id()));
    let is_running = tool.status == ToolRunStatus::Running;
    let soft_error = is_soft_schema_error(&tool);
    let real_error = tool.status == ToolRunStatus::Error && !soft_error;
    let kind = tool.kind;
    let verb = step_action_verb(kind, is_running);
    let target = step_target_text(&tool);
    let target_tooltip = target.clone();
    let formatted_input = StoredValue::new(format_step_input(&tool.input));
    let formatted_output = StoredValue::new(tool.output.as_deref().map(pretty_json));

    let row_cls = if nested {
        "w-full min-h-[30px] px-2.5 py-1 flex items-center gap-2 min-w-0 hover:bg-hover/60 cursor-pointer transition-colors text-left"
    } else {
        "w-full min-h-[34px] px-3 py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover/70 cursor-pointer transition-colors text-left"
    };
    let verb_cls = if is_running {
        format!(
            "text-[12px] font-semibold whitespace-nowrap flex-none {}",
            ShimmerPace::for_tool_kind(kind).text_class()
        )
    } else {
        String::from("text-[12px] font-semibold text-text-muted whitespace-nowrap flex-none")
    };
    let target_cls = if real_error {
        "font-mono text-[12px] text-danger-text truncate flex-1 min-w-0"
    } else if soft_error {
        "font-mono text-[12px] text-text-muted truncate flex-1 min-w-0"
    } else {
        "font-mono text-[12px] text-text-strong truncate flex-1 min-w-0"
    };

    view! {
        <div class="min-w-0">
            <button
                type="button"
                aria-expanded=move || {
                    if item_key.with_value(|k| is_expanded(expanded, k)) {
                        "true"
                    } else {
                        "false"
                    }
                }
                class=row_cls
                on:click=move |_| item_key.with_value(|k| toggle_expand(expanded, k))
            >
                <span class="text-text-muted flex-none" aria-hidden="true">
                    {render_tool_kind_icon(kind)}
                </span>
                <span class=verb_cls>
                    {verb}
                </span>
                <span class=target_cls title=target_tooltip>
                    {target}
                </span>
                {render_step_status(tool.status, soft_error)}
                <span class=move || {
                    rotating_chevron_class(item_key.with_value(|k| is_expanded(expanded, k)))
                }>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </button>
            <Show when=move || item_key.with_value(|k| is_expanded(expanded, k))>
                <div class="px-3 pb-2.5 pt-1 flex flex-col gap-2 min-w-0">
                    {formatted_input.get_value().map(|input_text| {
                        view! {
                            <div class="min-w-0">
                                <div class="text-[11px] font-medium text-text-muted mb-1">"Input"</div>
                                <pre class="font-mono text-[11.5px] leading-[1.55] text-text bg-well rounded-[8px] px-2.5 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-48">
                                    {input_text}
                                </pre>
                            </div>
                        }
                    })}
                    {render_step_output(formatted_output.get_value(), real_error, soft_error)}
                </div>
            </Show>
        </div>
    }
}

fn render_step_status(status: ToolRunStatus, soft_error: bool) -> AnyView {
    match status {
        ToolRunStatus::Running => view! {
            <span class="w-[7px] h-[7px] rounded-full bg-live flex-none motion-safe:animate-live-pulse"></span>
        }
        .into_any(),
        ToolRunStatus::Done => view! {
            <IconCheck class="!w-3.5 !h-3.5 text-live flex-none" />
        }
        .into_any(),
        ToolRunStatus::Error if soft_error => view! {
            <span class="h-5 px-1.5 rounded-[5px] bg-well text-[11px] font-medium text-text-muted inline-flex items-center whitespace-nowrap flex-none">
                "Not found"
            </span>
        }
        .into_any(),
        ToolRunStatus::Error => view! {
            <span class="inline-flex items-center gap-1 flex-none">
                <span class="h-5 px-1.5 rounded-[5px] bg-danger-bg text-[11px] font-medium text-danger-text inline-flex items-center whitespace-nowrap">
                    "Failed"
                </span>
                <IconAlertCircle class="!w-3.5 !h-3.5 text-danger-text flex-none" />
            </span>
        }
        .into_any(),
    }
}

fn render_step_output(output: Option<String>, real_error: bool, soft_error: bool) -> AnyView {
    match output {
        Some(text) if !text.trim().is_empty() => {
            let pre_cls = if real_error {
                "font-mono text-[11.5px] leading-[1.55] text-danger-text bg-danger-bg rounded-[8px] px-2.5 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-60"
            } else if soft_error {
                "font-mono text-[11.5px] leading-[1.55] text-text-muted bg-well rounded-[8px] px-2.5 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-40"
            } else {
                "font-mono text-[11.5px] leading-[1.55] text-text bg-well rounded-[8px] px-2.5 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-60"
            };
            view! {
                <div class="min-w-0">
                    <div class="text-[11px] font-medium text-text-muted mb-1">
                        {if real_error { "Error" } else { "Output" }}
                    </div>
                    <pre class=pre_cls>{text}</pre>
                </div>
            }
            .into_any()
        }
        Some(_) => view! {
            <div class="text-[12px] text-text-muted">"Completed with empty output."</div>
        }
        .into_any(),
        None => view! {
            <div class="text-[12px] text-text-muted">"Running…"</div>
        }
        .into_any(),
    }
}

fn render_tool_kind_icon(kind: ManagerToolKind) -> AnyView {
    match kind {
        ManagerToolKind::FileRead => view! { <IconFileText class="!w-3.5 !h-3.5" /> }.into_any(),
        ManagerToolKind::Search => view! { <IconSearch class="!w-3.5 !h-3.5" /> }.into_any(),
        ManagerToolKind::Command | ManagerToolKind::Other | ManagerToolKind::Unknown => {
            view! { <IconTerminal class="!w-3.5 !h-3.5" /> }.into_any()
        }
        ManagerToolKind::BoardRead | ManagerToolKind::BoardWrite => {
            view! { <IconColumns class="!w-3.5 !h-3.5" /> }.into_any()
        }
        ManagerToolKind::Schema => view! { <IconBraces class="!w-3.5 !h-3.5" /> }.into_any(),
        ManagerToolKind::Web => view! { <IconExternalLink class="!w-3.5 !h-3.5" /> }.into_any(),
        ManagerToolKind::Edit => view! { <IconPencil class="!w-3.5 !h-3.5" /> }.into_any(),
        ManagerToolKind::Think => view! { <IconBrain class="!w-3.5 !h-3.5" /> }.into_any(),
    }
}

fn render_group_node_icon(kind: Option<ManagerToolKind>) -> AnyView {
    match kind {
        Some(ManagerToolKind::Command) => {
            view! { <IconTerminal class="!w-3.5 !h-3.5" /> }.into_any()
        }
        Some(ManagerToolKind::BoardRead) => {
            view! { <IconColumns class="!w-3.5 !h-3.5" /> }.into_any()
        }
        _ => view! { <IconFileSearch class="!w-3.5 !h-3.5" /> }.into_any(),
    }
}

fn group_node_kind(tools: &[ToolExecution]) -> Option<ManagerToolKind> {
    let mut non_schema = tools
        .iter()
        .filter(|tool| tool.kind != ManagerToolKind::Schema);
    let first = non_schema.next()?;
    if non_schema.all(|tool| tool.kind == first.kind) {
        Some(first.kind)
    } else {
        None
    }
}

fn is_not_found_error_message(message: &str) -> bool {
    let lower = message.to_ascii_lowercase();
    lower.contains("does not exist")
        || lower.contains("no such file")
        || lower.contains("not found")
        || lower.contains("enoent")
}

fn is_soft_schema_error(tool: &ToolExecution) -> bool {
    tool.kind == ManagerToolKind::Schema
        && tool.status == ToolRunStatus::Error
        && tool
            .output
            .as_deref()
            .is_some_and(is_not_found_error_message)
}

fn has_real_exploration_error(tools: &[ToolExecution]) -> bool {
    tools
        .iter()
        .any(|tool| tool.status == ToolRunStatus::Error && !is_soft_schema_error(tool))
}

fn is_beamshift_schema(tool: &ToolExecution) -> bool {
    tool.summary.starts_with("beamshift/") || tool.summary.starts_with("beamshift_beamshift/")
}

fn schema_noun(tools: &[ToolExecution], plural_form: bool) -> &'static str {
    let all_board = !tools.is_empty() && tools.iter().all(is_beamshift_schema);
    match (all_board, plural_form) {
        (true, false) => "board tool schema",
        (true, true) => "board tool schemas",
        (false, false) => "MCP tool schema",
        (false, true) => "MCP tool schemas",
    }
}

fn classify_schema_tools<'a>(
    tools: impl IntoIterator<Item = &'a ToolExecution>,
) -> SchemaBatchState {
    let mut any_real_error = false;
    let mut any_done = false;
    for tool in tools {
        match tool.status {
            ToolRunStatus::Running => return SchemaBatchState::Running,
            ToolRunStatus::Done => any_done = true,
            ToolRunStatus::Error if !is_soft_schema_error(tool) => any_real_error = true,
            ToolRunStatus::Error => {}
        }
    }
    if any_real_error {
        SchemaBatchState::Failed
    } else if any_done {
        SchemaBatchState::Loaded
    } else {
        SchemaBatchState::NotFound
    }
}

fn schema_batch_state(tools: &[ToolExecution]) -> SchemaBatchState {
    classify_schema_tools(tools)
}

fn step_action_verb(kind: ManagerToolKind, is_running: bool) -> &'static str {
    match kind {
        ManagerToolKind::FileRead => "Read",
        ManagerToolKind::Search => "Search",
        ManagerToolKind::Command => {
            if is_running {
                "Run"
            } else {
                "Ran"
            }
        }
        ManagerToolKind::BoardRead | ManagerToolKind::BoardWrite => "Board",
        ManagerToolKind::Schema => "Schema",
        ManagerToolKind::Web => "Web",
        ManagerToolKind::Edit => "Edit",
        ManagerToolKind::Think => "Thought",
        ManagerToolKind::Other | ManagerToolKind::Unknown => "Tool",
    }
}

fn step_target_text(tool: &ToolExecution) -> String {
    let summary = tool.summary.trim();
    let base = if !summary.is_empty() {
        summary
    } else if !tool.label.trim().is_empty() {
        tool.label.trim()
    } else {
        tool.name.as_str()
    };
    if tool.kind == ManagerToolKind::Command && !base.starts_with("$ ") {
        format!("$ {base}")
    } else {
        base.to_owned()
    }
}

fn format_step_input(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || trimmed == "{}" {
        None
    } else {
        Some(pretty_json(trimmed))
    }
}

fn format_schema_batch_label(tools: &[ToolExecution]) -> String {
    let loaded = tools
        .iter()
        .filter(|tool| tool.status == ToolRunStatus::Done)
        .count();
    match schema_batch_state(tools) {
        SchemaBatchState::Running => {
            format!("Loading {}…", schema_noun(tools, tools.len() > 1))
        }
        SchemaBatchState::Loaded => {
            format!("Loaded {loaded} {}", schema_noun(tools, loaded > 1))
        }
        SchemaBatchState::NotFound => {
            format!(
                "Checked {} (not found)",
                schema_noun(tools, tools.len() > 1)
            )
        }
        SchemaBatchState::Failed => {
            if loaded > 0 {
                format!(
                    "Loaded {loaded} {} · failed",
                    schema_noun(tools, loaded > 1)
                )
            } else {
                format!("Failed to load {}", schema_noun(tools, tools.len() > 1))
            }
        }
    }
}

fn collapse_schema_runs(tools: Vec<ToolExecution>) -> Vec<ExplorationDisplayItem> {
    let mut items = Vec::new();
    let mut schema_buf: Vec<ToolExecution> = Vec::new();

    let flush_schemas = |buf: &mut Vec<ToolExecution>, out: &mut Vec<ExplorationDisplayItem>| {
        if let Some(first) = buf.first() {
            let id = first.stable_id();
            out.push(ExplorationDisplayItem::SchemaBatch {
                id,
                tools: std::mem::take(buf),
            });
        }
    };

    for tool in tools {
        if tool.kind == ManagerToolKind::Schema {
            schema_buf.push(tool);
        } else {
            flush_schemas(&mut schema_buf, &mut items);
            items.push(ExplorationDisplayItem::Single(Box::new(tool)));
        }
    }
    flush_schemas(&mut schema_buf, &mut items);
    items
}

fn build_schema_only_title(tools: &[ToolExecution]) -> String {
    let total = tools.len();
    match schema_batch_state(tools) {
        SchemaBatchState::Running => format!("Loading {}…", schema_noun(tools, total > 1)),
        SchemaBatchState::Loaded => {
            let loaded = tools
                .iter()
                .filter(|tool| tool.status == ToolRunStatus::Done)
                .count();
            format!("Loaded {}", schema_noun(tools, loaded > 1))
        }
        SchemaBatchState::NotFound => format!("Checked {}", schema_noun(tools, total > 1)),
        SchemaBatchState::Failed => format!("Failed to load {}", schema_noun(tools, total > 1)),
    }
}

fn format_mixed_schema_clause(tools: &[ToolExecution]) -> Option<String> {
    if !tools
        .iter()
        .any(|tool| tool.kind == ManagerToolKind::Schema)
    {
        return None;
    }
    let all_board = tools
        .iter()
        .filter(|tool| tool.kind == ManagerToolKind::Schema)
        .all(is_beamshift_schema);
    let noun = if all_board {
        "board tools"
    } else {
        "MCP tools"
    };
    let state = classify_schema_tools(
        tools
            .iter()
            .filter(|tool| tool.kind == ManagerToolKind::Schema),
    );
    let clause = match state {
        SchemaBatchState::Running => format!("Loading {noun}…"),
        SchemaBatchState::Loaded => format!("Loaded {noun}"),
        SchemaBatchState::NotFound => format!("Checked {noun}"),
        SchemaBatchState::Failed => format!("Failed to load {noun}"),
    };
    Some(clause)
}

fn format_exploration_title(tools: &[ToolExecution]) -> String {
    let mut file_reads = 0usize;
    let mut searches = 0usize;
    let mut commands = 0usize;
    let mut board_reads = 0usize;
    let mut web_lookups = 0usize;
    let mut other = 0usize;

    for tool in tools {
        match tool.kind {
            ManagerToolKind::FileRead => file_reads += 1,
            ManagerToolKind::Search => searches += 1,
            ManagerToolKind::Command => commands += 1,
            ManagerToolKind::BoardRead => board_reads += 1,
            ManagerToolKind::Web => web_lookups += 1,
            ManagerToolKind::Schema => {}
            ManagerToolKind::BoardWrite
            | ManagerToolKind::Edit
            | ManagerToolKind::Think
            | ManagerToolKind::Other
            | ManagerToolKind::Unknown => other += 1,
        }
    }

    let mut clauses = Vec::new();
    if file_reads > 0 {
        clauses.push(format!("Explored {}", plural(file_reads, "file", "files")));
    }
    if searches > 0 {
        clauses.push(format!("Ran {}", plural(searches, "search", "searches")));
    }
    if commands > 0 {
        clauses.push(format!("Ran {}", plural(commands, "command", "commands")));
    }
    if board_reads > 0 {
        clauses.push(String::from("Checked board"));
    }
    if web_lookups > 0 {
        clauses.push(String::from("Searched web"));
    }
    if let Some(schema_clause) = format_mixed_schema_clause(tools) {
        clauses.push(schema_clause);
    }
    if other > 0 {
        clauses.push(format!("Explored {}", plural(other, "item", "items")));
    }
    if clauses.is_empty() {
        String::from("Explored")
    } else {
        clauses.join(" · ")
    }
}

const fn running_header_title(kind: ManagerToolKind) -> &'static str {
    match kind {
        ManagerToolKind::Command => "Running…",
        ManagerToolKind::BoardRead => "Checking…",
        ManagerToolKind::Web => "Searching web…",
        ManagerToolKind::Schema => "Loading…",
        ManagerToolKind::FileRead
        | ManagerToolKind::Search
        | ManagerToolKind::BoardWrite
        | ManagerToolKind::Edit
        | ManagerToolKind::Think
        | ManagerToolKind::Other
        | ManagerToolKind::Unknown => "Exploring…",
    }
}

fn build_exploration_header(tools: &[ToolExecution]) -> ExplorationHeader {
    if let Some(running) = tools
        .iter()
        .rev()
        .find(|tool| tool.status == ToolRunStatus::Running)
    {
        let live_target = if running.kind == ManagerToolKind::Schema {
            Some(String::from(if is_beamshift_schema(running) {
                "board tool schemas"
            } else {
                "MCP tool schemas"
            }))
        } else {
            let chip = running.chip_label();
            (!chip.is_empty()).then_some(chip)
        };
        return ExplorationHeader {
            title: String::from(running_header_title(running.kind)),
            live_target,
            chips: Vec::new(),
            overflow_count: 0,
        };
    }

    if !tools.is_empty()
        && tools
            .iter()
            .all(|tool| tool.kind == ManagerToolKind::Schema)
    {
        return ExplorationHeader {
            title: build_schema_only_title(tools),
            live_target: None,
            chips: Vec::new(),
            overflow_count: 0,
        };
    }

    if tools.len() == 1 {
        return ExplorationHeader {
            title: single_tool_title(&tools[0]),
            live_target: None,
            chips: Vec::new(),
            overflow_count: 0,
        };
    }

    let (chips, overflow_count) = collect_preview_chips(tools);
    ExplorationHeader {
        title: format_exploration_title(tools),
        live_target: None,
        chips,
        overflow_count,
    }
}

fn single_tool_title(tool: &ToolExecution) -> String {
    let target = tool.chip_label();
    match tool.kind {
        ManagerToolKind::FileRead => {
            if target.is_empty() {
                String::from("Read file")
            } else {
                format!("Read {target}")
            }
        }
        ManagerToolKind::Search => {
            if target.is_empty() {
                String::from("Searched workspace")
            } else {
                format!("Searched {target}")
            }
        }
        ManagerToolKind::Command => {
            if target.is_empty() {
                String::from("Ran command")
            } else {
                format!("Ran {target}")
            }
        }
        ManagerToolKind::BoardRead => {
            if let Some(id) = tool.task_id {
                format!("Checked task #{id}")
            } else if tool.name == "board_get_task" {
                String::from("Checked board task")
            } else {
                String::from("Checked board overview")
            }
        }
        ManagerToolKind::Web => {
            if target.is_empty() {
                String::from("Searched web")
            } else {
                format!("Looked up {target}")
            }
        }
        ManagerToolKind::Schema => {
            let noun = schema_noun(std::slice::from_ref(tool), false);
            match schema_batch_state(std::slice::from_ref(tool)) {
                SchemaBatchState::Running => format!("Loading {noun}…"),
                SchemaBatchState::Loaded => format!("Loaded {noun}"),
                SchemaBatchState::NotFound => format!("Checked {noun}"),
                SchemaBatchState::Failed => format!("Failed to load {noun}"),
            }
        }
        ManagerToolKind::Think => String::from("Thought"),
        ManagerToolKind::BoardWrite
        | ManagerToolKind::Edit
        | ManagerToolKind::Other
        | ManagerToolKind::Unknown => {
            if target.is_empty() {
                String::from("Explored 1 item")
            } else {
                target
            }
        }
    }
}

fn collect_preview_chips(tools: &[ToolExecution]) -> (Vec<String>, usize) {
    let mut seen = HashSet::new();
    let mut unique = Vec::new();
    for tool in tools {
        if tool.kind == ManagerToolKind::Schema {
            continue;
        }
        let chip = tool.chip_label();
        if !chip.is_empty() && seen.insert(chip.clone()) {
            unique.push(chip);
        }
    }
    let overflow = unique.len().saturating_sub(MAX_PREVIEW_CHIPS);
    unique.truncate(MAX_PREVIEW_CHIPS);
    (unique, overflow)
}

fn plural(count: usize, singular: &str, plural_word: &str) -> String {
    if count == 1 {
        format!("1 {singular}")
    } else {
        format!("{count} {plural_word}")
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ManagerToolKind;

    use super::{
        ExplorationDisplayItem, SchemaBatchState, build_exploration_header, collapse_schema_runs,
        format_schema_batch_label, has_real_exploration_error, schema_batch_state,
    };
    use crate::manager::tool_view::{ToolExecution, ToolRunStatus, ToolStableId};

    fn sample_tool(
        block_id: i64,
        kind: ManagerToolKind,
        label: &str,
        summary: &str,
        status: ToolRunStatus,
        output: Option<&str>,
    ) -> ToolExecution {
        ToolExecution {
            block_id,
            call_id: format!("call-{block_id}"),
            kind,
            name: String::from("tool"),
            label: label.to_owned(),
            summary: summary.to_owned(),
            input: String::new(),
            output: output.map(str::to_owned),
            status,
            task_id: None,
            draft_path: None,
            status_label: None,
            description: None,
            quotes: Vec::new(),
        }
    }

    #[test]
    fn single_file_read_renders_concise_title_without_redundant_chips() {
        let tools = vec![sample_tool(
            1,
            ManagerToolKind::FileRead,
            "project-handoff.md",
            ".cache/project-handoff.md",
            ToolRunStatus::Done,
            Some("ok"),
        )];
        let header = build_exploration_header(&tools);
        assert_eq!(header.title, "Read project-handoff.md");
        assert!(header.chips.is_empty());
        assert_eq!(header.overflow_count, 0);
    }

    #[test]
    fn multi_kind_exploration_separates_schemas_and_computes_overflow() {
        let tools = vec![
            sample_tool(
                1,
                ManagerToolKind::Schema,
                "instructions.md",
                "beamshift/instructions.md",
                ToolRunStatus::Error,
                Some("file does not exist"),
            ),
            sample_tool(
                2,
                ManagerToolKind::Schema,
                "board_get_overview",
                "beamshift/board_get_overview.json",
                ToolRunStatus::Done,
                Some("{}"),
            ),
            sample_tool(
                3,
                ManagerToolKind::FileRead,
                "project-handoff.md",
                ".cache/project-handoff.md",
                ToolRunStatus::Done,
                Some("ok"),
            ),
            sample_tool(
                4,
                ManagerToolKind::FileRead,
                "TODO.md",
                "TODO.md",
                ToolRunStatus::Done,
                Some("ok"),
            ),
            sample_tool(
                5,
                ManagerToolKind::FileRead,
                "AGENTS.md",
                "AGENTS.md",
                ToolRunStatus::Done,
                Some("ok"),
            ),
            sample_tool(
                6,
                ManagerToolKind::Command,
                "git log -n 5",
                "git log -n 5",
                ToolRunStatus::Done,
                Some("ok"),
            ),
            sample_tool(
                7,
                ManagerToolKind::BoardRead,
                "Board overview",
                "Board overview",
                ToolRunStatus::Done,
                Some("ok"),
            ),
        ];

        assert!(!has_real_exploration_error(&tools));

        let header = build_exploration_header(&tools);
        assert_eq!(
            header.title,
            "Explored 3 files · Ran 1 command · Checked board · Loaded board tools"
        );
        assert_eq!(
            header.chips,
            vec!["project-handoff.md", "TODO.md", "AGENTS.md"]
        );
        assert_eq!(header.overflow_count, 2);

        let collapsed = collapse_schema_runs(tools);
        assert_eq!(collapsed.len(), 6);
        assert!(matches!(
            &collapsed[0],
            ExplorationDisplayItem::SchemaBatch { id, tools }
                if *id == ToolStableId::Call(String::from("call-1")) && tools.len() == 2
        ));
        assert!(matches!(&collapsed[1], ExplorationDisplayItem::Single(_)));
    }

    #[test]
    fn distinguishes_soft_not_found_from_real_schema_errors_and_non_beamshift_schemas() {
        let permission_denied = vec![sample_tool(
            1,
            ManagerToolKind::Schema,
            "board_create_task",
            "beamshift/board_create_task.json",
            ToolRunStatus::Error,
            Some("permission denied (os error 13)"),
        )];
        assert!(has_real_exploration_error(&permission_denied));
        assert_eq!(
            schema_batch_state(&permission_denied),
            SchemaBatchState::Failed
        );
        assert_eq!(
            format_schema_batch_label(&permission_denied),
            "Failed to load board tool schema"
        );

        let all_missing = vec![sample_tool(
            2,
            ManagerToolKind::Schema,
            "instructions.md",
            "beamshift/instructions.md",
            ToolRunStatus::Error,
            Some("ENOENT: no such file or directory"),
        )];
        assert!(!has_real_exploration_error(&all_missing));
        assert_eq!(schema_batch_state(&all_missing), SchemaBatchState::NotFound);
        assert_eq!(
            format_schema_batch_label(&all_missing),
            "Checked board tool schema (not found)"
        );

        let foreign_mcp = vec![sample_tool(
            3,
            ManagerToolKind::Schema,
            "list_issues",
            "github/list_issues.json",
            ToolRunStatus::Done,
            Some("{}"),
        )];
        assert_eq!(
            format_schema_batch_label(&foreign_mcp),
            "Loaded 1 MCP tool schema"
        );
        assert_eq!(
            build_exploration_header(&foreign_mcp).title,
            "Loaded MCP tool schema"
        );
    }

    #[test]
    fn real_non_schema_error_surfaces_while_running_shows_live_target() {
        let errored = vec![sample_tool(
            10,
            ManagerToolKind::Command,
            "git status",
            "git status",
            ToolRunStatus::Error,
            Some("fatal: not a git repository"),
        )];
        assert!(has_real_exploration_error(&errored));

        let running = vec![
            sample_tool(
                11,
                ManagerToolKind::FileRead,
                "TODO.md",
                "TODO.md",
                ToolRunStatus::Done,
                Some("ok"),
            ),
            sample_tool(
                12,
                ManagerToolKind::Command,
                "git log -n 5",
                "git log -n 5",
                ToolRunStatus::Running,
                None,
            ),
        ];
        let header = build_exploration_header(&running);
        assert_eq!(header.title, "Running…");
        assert_eq!(header.live_target.as_deref(), Some("git log -n 5"));
    }

    fn done_tool(block_id: i64, kind: ManagerToolKind, label: &str) -> ToolExecution {
        sample_tool(
            block_id,
            kind,
            label,
            label,
            ToolRunStatus::Done,
            Some("ok"),
        )
    }

    #[test]
    fn commands_only_and_mixed_command_groups_use_ran_verb() {
        let four_commands = vec![
            done_tool(1, ManagerToolKind::Command, "git status"),
            done_tool(2, ManagerToolKind::Command, "git diff"),
            done_tool(3, ManagerToolKind::Command, "cargo check"),
            done_tool(4, ManagerToolKind::Command, "cargo test"),
        ];
        let header = build_exploration_header(&four_commands);
        assert_eq!(header.title, "Ran 4 commands");
        assert_eq!(header.chips, vec!["git status", "git diff", "cargo check"]);
        assert_eq!(header.overflow_count, 1);

        let files_and_one_command = vec![
            done_tool(5, ManagerToolKind::FileRead, "spine.rs"),
            done_tool(6, ManagerToolKind::FileRead, "exploration.rs"),
            done_tool(7, ManagerToolKind::Command, "git log -n 3"),
        ];
        assert_eq!(
            build_exploration_header(&files_and_one_command).title,
            "Explored 2 files · Ran 1 command"
        );

        let files_and_three_commands = vec![
            done_tool(8, ManagerToolKind::FileRead, "a.rs"),
            done_tool(9, ManagerToolKind::FileRead, "b.rs"),
            done_tool(10, ManagerToolKind::Command, "cmd 1"),
            done_tool(11, ManagerToolKind::Command, "cmd 2"),
            done_tool(12, ManagerToolKind::Command, "cmd 3"),
        ];
        assert_eq!(
            build_exploration_header(&files_and_three_commands).title,
            "Explored 2 files · Ran 3 commands"
        );

        let single_command = vec![done_tool(13, ManagerToolKind::Command, "git status")];
        assert_eq!(
            build_exploration_header(&single_command).title,
            "Ran git status"
        );
    }

    #[test]
    fn searches_web_board_and_mixed_schema_clauses_use_natural_verbs() {
        let two_searches = vec![
            done_tool(1, ManagerToolKind::Search, "shimmer"),
            done_tool(2, ManagerToolKind::Search, "live-pulse"),
        ];
        assert_eq!(
            build_exploration_header(&two_searches).title,
            "Ran 2 searches"
        );

        let two_web = vec![
            done_tool(3, ManagerToolKind::Web, "leptos"),
            done_tool(4, ManagerToolKind::Web, "tailwind"),
        ];
        assert_eq!(build_exploration_header(&two_web).title, "Searched web");

        let two_board = vec![
            done_tool(5, ManagerToolKind::BoardRead, "Board overview"),
            done_tool(6, ManagerToolKind::BoardRead, "Task #65"),
        ];
        assert_eq!(build_exploration_header(&two_board).title, "Checked board");

        let file_and_web_and_not_found_schema = vec![
            done_tool(7, ManagerToolKind::FileRead, "style.css"),
            done_tool(8, ManagerToolKind::Web, "css mask"),
            sample_tool(
                9,
                ManagerToolKind::Schema,
                "instructions.md",
                "github/instructions.md",
                ToolRunStatus::Error,
                Some("file does not exist"),
            ),
        ];
        assert_eq!(
            build_exploration_header(&file_and_web_and_not_found_schema).title,
            "Explored 1 file · Searched web · Checked MCP tools"
        );
    }

    #[test]
    fn running_headers_match_active_tool_kind() {
        let cases = [
            (
                ManagerToolKind::FileRead,
                "style.css",
                "crates/web/style.css",
                "Exploring…",
                "style.css",
            ),
            (
                ManagerToolKind::Web,
                "rust wasm",
                "rust wasm",
                "Searching web…",
                "rust wasm",
            ),
            (
                ManagerToolKind::BoardRead,
                "Board overview",
                "Board overview",
                "Checking…",
                "Board overview",
            ),
            (
                ManagerToolKind::Schema,
                "board_get_overview",
                "beamshift/board_get_overview.json",
                "Loading…",
                "board tool schemas",
            ),
        ];

        for (idx, (kind, label, summary, expected_title, expected_target)) in
            cases.into_iter().enumerate()
        {
            let block_id = i64::try_from(idx).unwrap_or(0) + 10;
            let running = vec![sample_tool(
                block_id,
                kind,
                label,
                summary,
                ToolRunStatus::Running,
                None,
            )];
            let header = build_exploration_header(&running);
            assert_eq!(header.title, expected_title);
            assert_eq!(header.live_target.as_deref(), Some(expected_target));
        }
    }
}
