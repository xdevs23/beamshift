// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::ManagerToolKind;
use leptos::prelude::*;

use crate::icons::{
    IconAlertCircle, IconBraces, IconCheck, IconChevronRight, IconColumns, IconExternalLink,
    IconFileSearch, IconFileText, IconPencil, IconSearch, IconTerminal,
};
use crate::manager::tool_view::{
    ExpandKey, ToolExecution, ToolRunStatus, is_expanded, pretty_json, rotating_chevron_class,
    running_spine_dot_node, spine_item_class, toggle_expand,
};

const SHIMMER_INLINE_CLASS: &str = "text-[13px] font-medium whitespace-nowrap flex-none bg-[linear-gradient(110deg,var(--text-muted)_35%,var(--text-strong)_50%,var(--text-muted)_65%)] bg-[length:200%_100%] bg-clip-text text-transparent motion-safe:animate-thinking-shimmer";
const MAX_PREVIEW_CHIPS: usize = 4;

#[derive(Debug, Clone, PartialEq, Eq)]
struct ExplorationHeader {
    title: String,
    live_target: Option<String>,
    chips: Vec<String>,
    overflow_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum ExplorationDisplayItem {
    Single(ToolExecution),
    SchemaBatch { id: i64, tools: Vec<ToolExecution> },
}

#[component]
pub fn ExplorationGroupRow(
    id: i64,
    tools: Vec<ToolExecution>,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let key = ExpandKey::Exploration(id);
    let any_running = tools.iter().any(|t| t.status == ToolRunStatus::Running);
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
    let title_cls = if any_running {
        SHIMMER_INLINE_CLASS
    } else if has_chips {
        "text-[13px] font-medium text-text whitespace-nowrap flex-none"
    } else {
        "text-[13px] font-medium text-text min-w-0 flex-1 truncate"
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
                    aria-expanded=move || if is_expanded(expanded, key) { "true" } else { "false" }
                    class="w-full min-h-[34px] px-2 pl-1.5 rounded-[9px] flex items-center gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors text-left"
                    on:click=move |_| toggle_expand(expanded, key)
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
                        let base = rotating_chevron_class(is_expanded(expanded, key));
                        format!("ml-auto {base}")
                    }>
                        <IconChevronRight class="!w-3 !h-3" />
                    </span>
                </button>

                <Show when=move || is_expanded(expanded, key)>
                    <div class="mt-1 mb-0.5 rounded-[11px] bg-surface/65 shadow-[inset_0_0_0_1px_var(--border)] divide-y divide-border/60 overflow-hidden min-w-0">
                        {display_items
                            .get_value()
                            .into_iter()
                            .map(|item| match item {
                                ExplorationDisplayItem::Single(tool) => view! {
                                    <ExplorationStepRow tool=tool expanded=expanded nested=false />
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
    id: i64,
    tools: Vec<ToolExecution>,
    expanded: RwSignal<HashSet<ExpandKey>>,
) -> impl IntoView {
    let key = ExpandKey::ExplorationSchemaGroup(id);
    let any_running = tools.iter().any(|t| t.status == ToolRunStatus::Running);
    let summary = format_schema_batch_label(&tools);
    let summary_tooltip = summary.clone();
    let stored = StoredValue::new(tools);

    view! {
        <div class="min-w-0">
            <button
                type="button"
                aria-expanded=move || if is_expanded(expanded, key) { "true" } else { "false" }
                class="w-full min-h-[34px] px-3 py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover/70 cursor-pointer transition-colors text-left"
                on:click=move |_| toggle_expand(expanded, key)
            >
                <span class="text-text-muted flex-none" aria-hidden="true">
                    <IconBraces class="!w-3.5 !h-3.5" />
                </span>
                <span class="text-[12px] font-semibold text-text-muted whitespace-nowrap flex-none">
                    "Schemas"
                </span>
                <span class="text-[12px] text-text-muted truncate flex-1 min-w-0" title=summary_tooltip>
                    {summary}
                </span>
                {if any_running {
                    view! {
                        <span class="w-[7px] h-[7px] rounded-full bg-live flex-none motion-safe:animate-live-pulse"></span>
                    }
                    .into_any()
                } else {
                    view! {
                        <IconCheck class="!w-3.5 !h-3.5 text-text-muted flex-none" />
                    }
                    .into_any()
                }}
                <span class=move || rotating_chevron_class(is_expanded(expanded, key))>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </button>
            <Show when=move || is_expanded(expanded, key)>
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

#[component]
fn ExplorationStepRow(
    tool: ToolExecution,
    expanded: RwSignal<HashSet<ExpandKey>>,
    nested: bool,
) -> impl IntoView {
    let item_key = ExpandKey::ExplorationItem(tool.block_id);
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
                aria-expanded=move || if is_expanded(expanded, item_key) { "true" } else { "false" }
                class=row_cls
                on:click=move |_| toggle_expand(expanded, item_key)
            >
                <span class="text-text-muted flex-none" aria-hidden="true">
                    {render_tool_kind_icon(kind)}
                </span>
                <span class="text-[12px] font-semibold text-text-muted whitespace-nowrap flex-none">
                    {verb}
                </span>
                <span class=target_cls title=target_tooltip>
                    {target}
                </span>
                {render_step_status(tool.status, soft_error)}
                <span class=move || rotating_chevron_class(is_expanded(expanded, item_key))>
                    <IconChevronRight class="!w-3 !h-3" />
                </span>
            </button>
            <Show when=move || is_expanded(expanded, item_key)>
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

fn is_soft_schema_error(tool: &ToolExecution) -> bool {
    tool.kind == ManagerToolKind::Schema && tool.status == ToolRunStatus::Error
}

fn has_real_exploration_error(tools: &[ToolExecution]) -> bool {
    tools
        .iter()
        .any(|tool| tool.status == ToolRunStatus::Error && !is_soft_schema_error(tool))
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
        .filter(|tool| tool.status != ToolRunStatus::Error)
        .count();
    let count = if loaded > 0 { loaded } else { tools.len() };
    if count == 1 {
        String::from("Loaded 1 board tool schema")
    } else {
        format!("Loaded {count} board tool schemas")
    }
}

fn collapse_schema_runs(tools: Vec<ToolExecution>) -> Vec<ExplorationDisplayItem> {
    let mut items = Vec::new();
    let mut schema_buf: Vec<ToolExecution> = Vec::new();

    let flush_schemas = |buf: &mut Vec<ToolExecution>, out: &mut Vec<ExplorationDisplayItem>| {
        if let Some(first) = buf.first() {
            let id = first.block_id;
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
            items.push(ExplorationDisplayItem::Single(tool));
        }
    }
    flush_schemas(&mut schema_buf, &mut items);
    items
}

fn build_exploration_header(tools: &[ToolExecution]) -> ExplorationHeader {
    if let Some(running) = tools
        .iter()
        .rev()
        .find(|tool| tool.status == ToolRunStatus::Running)
    {
        let live_target = if running.kind == ManagerToolKind::Schema {
            Some(String::from("board tool schemas"))
        } else {
            let chip = running.chip_label();
            (!chip.is_empty()).then_some(chip)
        };
        return ExplorationHeader {
            title: String::from("Exploring…"),
            live_target,
            chips: Vec::new(),
            overflow_count: 0,
        };
    }

    let mut file_reads = 0usize;
    let mut searches = 0usize;
    let mut commands = 0usize;
    let mut board_reads = 0usize;
    let mut web_lookups = 0usize;
    let mut schemas = 0usize;
    let mut other = 0usize;

    for tool in tools {
        match tool.kind {
            ManagerToolKind::FileRead => file_reads += 1,
            ManagerToolKind::Search => searches += 1,
            ManagerToolKind::Command => commands += 1,
            ManagerToolKind::BoardRead => board_reads += 1,
            ManagerToolKind::Web => web_lookups += 1,
            ManagerToolKind::Schema => schemas += 1,
            ManagerToolKind::BoardWrite
            | ManagerToolKind::Edit
            | ManagerToolKind::Other
            | ManagerToolKind::Unknown => other += 1,
        }
    }

    let non_schema_count = tools.len().saturating_sub(schemas);

    if non_schema_count == 0 {
        let title = if schemas <= 1 {
            String::from("Loaded board tool schema")
        } else {
            String::from("Loaded board tool schemas")
        };
        return ExplorationHeader {
            title,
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

    let mut parts = Vec::new();
    if file_reads > 0 {
        parts.push(plural(file_reads, "file", "files"));
    }
    if searches > 0 {
        parts.push(plural(searches, "search", "searches"));
    }
    if commands > 0 {
        parts.push(plural(commands, "command", "commands"));
    }
    if board_reads > 0 {
        if board_reads == 1 {
            parts.push(String::from("board"));
        } else {
            parts.push(format!("{board_reads} board checks"));
        }
    }
    if web_lookups > 0 {
        parts.push(plural(web_lookups, "web lookup", "web lookups"));
    }
    if schemas > 0 {
        parts.push(String::from("board tools"));
    }
    if other > 0 {
        parts.push(plural(other, "item", "items"));
    }

    let (chips, overflow_count) = collect_preview_chips(tools);
    ExplorationHeader {
        title: format!("Explored {}", parts.join(" · ")),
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
            if target.eq_ignore_ascii_case("board overview") {
                String::from("Checked board overview")
            } else if target.is_empty() {
                String::from("Checked board")
            } else {
                format!("Checked {target}")
            }
        }
        ManagerToolKind::Web => {
            if target.is_empty() {
                String::from("Web lookup")
            } else {
                format!("Looked up {target}")
            }
        }
        ManagerToolKind::Schema => String::from("Loaded board tool schema"),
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
    use beamshift_contracts::{ManagerToolCategory, ManagerToolKind};

    use super::{
        ExplorationDisplayItem, build_exploration_header, collapse_schema_runs,
        has_real_exploration_error,
    };
    use crate::manager::tool_view::{ToolExecution, ToolRunStatus};

    fn sample_tool(
        block_id: i64,
        kind: ManagerToolKind,
        label: &str,
        summary: &str,
        status: ToolRunStatus,
    ) -> ToolExecution {
        ToolExecution {
            block_id,
            category: ManagerToolCategory::Explore,
            kind,
            name: String::from("tool"),
            label: label.to_owned(),
            summary: summary.to_owned(),
            input: String::new(),
            output: (status != ToolRunStatus::Running).then(|| String::from("ok")),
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
            ),
            sample_tool(
                2,
                ManagerToolKind::Schema,
                "board_get_overview",
                "beamshift/board_get_overview.json",
                ToolRunStatus::Done,
            ),
            sample_tool(
                3,
                ManagerToolKind::FileRead,
                "project-handoff.md",
                ".cache/project-handoff.md",
                ToolRunStatus::Done,
            ),
            sample_tool(
                4,
                ManagerToolKind::FileRead,
                "TODO.md",
                "TODO.md",
                ToolRunStatus::Done,
            ),
            sample_tool(
                5,
                ManagerToolKind::FileRead,
                "AGENTS.md",
                "AGENTS.md",
                ToolRunStatus::Done,
            ),
            sample_tool(
                6,
                ManagerToolKind::Command,
                "git log -n 5",
                "git log -n 5",
                ToolRunStatus::Done,
            ),
            sample_tool(
                7,
                ManagerToolKind::BoardRead,
                "Board overview",
                "Board overview",
                ToolRunStatus::Done,
            ),
        ];

        assert!(!has_real_exploration_error(&tools));

        let header = build_exploration_header(&tools);
        assert_eq!(
            header.title,
            "Explored 3 files · 1 command · board · board tools"
        );
        assert_eq!(
            header.chips,
            vec!["project-handoff.md", "TODO.md", "AGENTS.md", "git log -n 5"]
        );
        assert_eq!(header.overflow_count, 1);

        let collapsed = collapse_schema_runs(tools);
        assert_eq!(collapsed.len(), 6);
        assert!(matches!(
            &collapsed[0],
            ExplorationDisplayItem::SchemaBatch { id: 1, tools } if tools.len() == 2
        ));
        assert!(matches!(&collapsed[1], ExplorationDisplayItem::Single(_)));
    }

    #[test]
    fn real_non_schema_error_surfaces_while_running_shows_live_target() {
        let errored = vec![sample_tool(
            10,
            ManagerToolKind::Command,
            "git status",
            "git status",
            ToolRunStatus::Error,
        )];
        assert!(has_real_exploration_error(&errored));

        let running = vec![
            sample_tool(
                11,
                ManagerToolKind::FileRead,
                "TODO.md",
                "TODO.md",
                ToolRunStatus::Done,
            ),
            sample_tool(
                12,
                ManagerToolKind::Command,
                "git log -n 5",
                "git log -n 5",
                ToolRunStatus::Running,
            ),
        ];
        let header = build_exploration_header(&running);
        assert_eq!(header.title, "Exploring…");
        assert_eq!(header.live_target.as_deref(), Some("git log -n 5"));
    }
}
