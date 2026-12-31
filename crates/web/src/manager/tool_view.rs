// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;

use beamshift_contracts::{
    DraftKindWire, ManagerRunStatusDto, ManagerToolKind, first_non_empty_line,
    progressive_tool_label_for_kind,
};
use leptos::prelude::*;
use serde::Deserialize;
use serde_json::Value;

use crate::api;
use crate::icons::{
    IconAlertCircle, IconArrowUpRight, IconBraces, IconChevronRight, IconCircleCheck, IconColumns,
    IconFileText, IconQuote,
};
use crate::manager::boot_status::progress_percent;
use crate::markdown::{MarkdownFileScope, render_inline_markdown, safe_project_file_href};
use crate::shimmer::{ShimmerLine, ShimmerMode, ShimmerSegment};

pub use crate::shimmer::ShimmerPace;

const SPINE_LIVE_RING_CLASS: &str = "mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-live-bg shadow-[inset_0_0_0_1px_color-mix(in_oklch,var(--live)_34%,transparent)] flex-none";
const WORKING_DOT_MIN_PX: f64 = 8.0;
const WORKING_DOT_MAX_PX: f64 = 18.0;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolStableId {
    Call(String),
    Block(i64),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ThinkingStableId {
    TurnSlot { turn_anchor: i64, ordinal: usize },
    Tool(ToolStableId),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChainStableId {
    Tool(ToolStableId),
    Thinking(ThinkingStableId),
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ExpandKey {
    Chain(ChainStableId),
    ErrorGroup(ToolStableId),
    ThinkingStep(ThinkingStableId),
    Tool(ToolStableId),
    SchemaBatch(ToolStableId),
    MilestoneRaw(ToolStableId),
    SkillInjection(i64),
    SystemNotice(i64),
    CodeReviewOpen(i64),
    CodeReviewClosed(i64),
    CodeReviewSkipped(i64),
    InvocationClosed(i64),
    InvocationRawJson(i64),
    InvocationDefaults(i64),
}

pub fn toggle_expand_set(set: &mut HashSet<ExpandKey>, key: &ExpandKey) {
    if set.contains(key) {
        set.retain(|item| item != key);
    } else {
        set.extend(std::iter::once(key.clone()));
    }
}

pub fn toggle_standalone_expand_set(
    set: &mut HashSet<ExpandKey>,
    item_key: &ExpandKey,
    chain_key: &ExpandKey,
) {
    if set.contains(item_key) {
        set.retain(|item| item != item_key && item != chain_key);
    } else {
        set.extend([item_key.clone(), chain_key.clone()]);
    }
}

pub fn toggle_expand(expanded: RwSignal<HashSet<ExpandKey>>, key: &ExpandKey) {
    expanded.update(|set| toggle_expand_set(set, key));
}

pub fn toggle_standalone_expand(
    expanded: RwSignal<HashSet<ExpandKey>>,
    item_key: &ExpandKey,
    chain_key: &ExpandKey,
) {
    expanded.update(|set| toggle_standalone_expand_set(set, item_key, chain_key));
}

pub fn is_expanded(expanded: RwSignal<HashSet<ExpandKey>>, key: &ExpandKey) -> bool {
    expanded.with(|set| set.contains(key))
}

#[must_use]
pub const fn aria_expanded_str(open: bool) -> &'static str {
    if open { "true" } else { "false" }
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
    pub call_id: String,
    pub kind: ManagerToolKind,
    pub name: String,
    pub label: String,
    pub summary: String,
    pub input: String,
    pub output: Option<String>,
    pub status: ToolRunStatus,
    pub task_id: Option<i64>,
    pub draft_id: Option<i64>,
    pub draft_kind: Option<DraftKindWire>,
    pub draft_path: Option<String>,
    pub status_label: Option<String>,
    pub description: Option<String>,
    pub quotes: Vec<String>,
}

impl ToolExecution {
    pub fn stable_id(&self) -> ToolStableId {
        if self.call_id.is_empty() {
            ToolStableId::Block(self.block_id)
        } else {
            ToolStableId::Call(self.call_id.clone())
        }
    }

    pub fn display_label(&self) -> String {
        let base = if self.label.trim().is_empty() {
            self.name.as_str()
        } else {
            self.label.trim()
        };
        match self.status {
            ToolRunStatus::Running => progressive_tool_label_for_kind(self.kind, base),
            ToolRunStatus::Done => base.to_owned(),
            ToolRunStatus::Error => self.format_error_label(base),
        }
    }

    fn format_error_label(&self, base: &str) -> String {
        if let Some(target_status) = self.moved_to_target_status()
            && let Some(moved_target) = base
                .strip_prefix("Moved ")
                .or_else(|| base.strip_prefix("Move "))
                .map(str::trim)
                .filter(|target| !target.is_empty())
        {
            return format!("Move {moved_target} to {target_status} failed");
        }
        if self.kind == ManagerToolKind::Web {
            let lower_name = self.name.trim().to_ascii_lowercase();
            let lower_base = base.to_ascii_lowercase();
            let is_fetch = matches!(
                lower_name.as_str(),
                "web_fetch" | "webfetch" | "fetch" | "read_url_content" | "view_content_chunk"
            ) || base.starts_with("http://")
                || base.starts_with("https://");
            if is_fetch {
                if !lower_base.starts_with("web fetch") && !lower_base.starts_with("fetch") {
                    return format!("Web fetch {base} failed");
                }
            } else if !lower_base.starts_with("web search") && !lower_base.starts_with("search") {
                return format!("Web search {base} failed");
            }
        }
        format!("{base} failed")
    }

    fn moved_to_target_status(&self) -> Option<&str> {
        first_non_empty_line(&self.summary)
            .and_then(|line| line.strip_prefix("Moved to "))
            .map(str::trim)
            .filter(|status| !status.is_empty())
    }

    pub fn error_target_context(&self) -> Option<String> {
        let base_label = self.label.trim();
        let raw_summary = first_non_empty_line(&self.summary)?;
        if let Some(target_status) = raw_summary
            .strip_prefix("Moved to ")
            .map(str::trim)
            .filter(|status| !status.is_empty())
        {
            if base_label
                .strip_prefix("Moved ")
                .or_else(|| base_label.strip_prefix("Move "))
                .map(str::trim)
                .is_some_and(|target| !target.is_empty())
            {
                return None;
            }
            return Some(format!("target {target_status}"));
        }
        let candidate = strip_label_prefix_from_summary(base_label, raw_summary);
        let candidate = candidate
            .strip_prefix("Removing ")
            .map_or(candidate, str::trim);
        if candidate.is_empty() {
            return None;
        }
        if ends_with_ignore_ascii_case(base_label, candidate) {
            return None;
        }
        Some(candidate.to_owned())
    }

    pub fn error_reason(&self) -> Option<String> {
        self.output
            .as_deref()
            .and_then(first_non_empty_line)
            .map(str::to_owned)
    }

    pub fn display_summary(&self) -> String {
        if self.status == ToolRunStatus::Error {
            let target = self.error_target_context();
            let reason = self.error_reason();
            return match (target, reason) {
                (Some(t), Some(r)) if t != r => format!("{t} \u{00b7} {r}"),
                (Some(t), Some(_)) => t,
                (None, Some(r)) => r,
                (Some(t), None) => format!("{t} \u{00b7} Interrupted"),
                (None, None) => self.output_preview(),
            };
        }
        if let Some(first) = first_non_empty_line(&self.summary) {
            return first.to_owned();
        }
        self.output_preview()
    }

    pub fn output_preview(&self) -> String {
        if let Some(raw) = self.output.as_deref()
            && let Some(first) = first_non_empty_line(raw)
        {
            return first.to_owned();
        }
        match self.status {
            ToolRunStatus::Running => String::from("Running…"),
            ToolRunStatus::Done => String::from("Completed"),
            ToolRunStatus::Error => String::from("Interrupted"),
        }
    }
}

fn strip_leading_action_verb(label: &str) -> &str {
    for prefix in [
        "Read ",
        "Check ",
        "List ",
        "Load ",
        "Remove ",
        "Removed ",
        "Unlink ",
        "Unlinked ",
        "Glob ",
        "Grep ",
        "Find ",
        "Search ",
    ] {
        if let Some(rest) = label.strip_prefix(prefix) {
            let trimmed = rest.trim();
            if !trimmed.is_empty() {
                return trimmed;
            }
        }
    }
    label
}

fn strip_prefix_ignore_ascii_case<'a>(text: &'a str, prefix: &str) -> Option<&'a str> {
    if prefix.is_empty() || text.len() < prefix.len() || !text.is_char_boundary(prefix.len()) {
        return None;
    }
    let (head, tail) = text.split_at(prefix.len());
    head.eq_ignore_ascii_case(prefix).then_some(tail)
}

fn strip_label_prefix_from_summary<'a>(base_label: &str, raw_summary: &'a str) -> &'a str {
    if base_label.is_empty() {
        return raw_summary;
    }
    let verb_stripped = strip_leading_action_verb(base_label);
    for prefix in [base_label, verb_stripped] {
        if let Some(rest) = strip_prefix_ignore_ascii_case(raw_summary, prefix)
            && let Some(after_sep) = rest.trim_start().strip_prefix('\u{00b7}')
        {
            return after_sep.trim();
        }
    }
    raw_summary
}

fn ends_with_ignore_ascii_case(text: &str, suffix: &str) -> bool {
    if text.is_empty() || suffix.is_empty() || text.len() < suffix.len() {
        return false;
    }
    let split_at = text.len() - suffix.len();
    if !text.is_char_boundary(split_at) {
        return false;
    }
    let (head, tail) = text.split_at(split_at);
    tail.eq_ignore_ascii_case(suffix)
        && (head.is_empty() || head.chars().next_back().is_some_and(char::is_whitespace))
}

fn deserialize_lossy_opt_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    Ok(value.as_str().map(str::to_owned))
}

#[derive(Default, Deserialize)]
struct CommandToolInput {
    #[serde(
        default,
        rename = "CommandLine",
        alias = "command_line",
        deserialize_with = "deserialize_lossy_opt_string"
    )]
    command_line: Option<String>,
    #[serde(
        default,
        alias = "Command",
        deserialize_with = "deserialize_lossy_opt_string"
    )]
    command: Option<String>,
    #[serde(
        default,
        alias = "Cmd",
        deserialize_with = "deserialize_lossy_opt_string"
    )]
    cmd: Option<String>,
}

const COMMAND_INPUT_KEYS: [&str; 6] = [
    "CommandLine",
    "command_line",
    "command",
    "Command",
    "cmd",
    "Cmd",
];

#[must_use]
pub fn extract_command_from_input(raw_input: &str) -> Option<String> {
    let parsed: CommandToolInput = serde_json::from_str(raw_input).ok()?;
    [parsed.command_line, parsed.command, parsed.cmd]
        .into_iter()
        .flatten()
        .find_map(|candidate| {
            let trimmed = candidate.trim();
            (!trimmed.is_empty()).then(|| trimmed.to_owned())
        })
}

#[must_use]
pub fn extract_command_with_extra_input(raw_input: &str) -> (Option<String>, Option<String>) {
    let command = extract_command_from_input(raw_input);
    if command.is_none() {
        return (None, None);
    }
    let extra = serde_json::from_str::<Value>(raw_input)
        .ok()
        .and_then(|value| match value {
            Value::Object(mut map) => {
                for key in COMMAND_INPUT_KEYS {
                    if map.get(key).is_some_and(Value::is_string) {
                        drop(map.remove(key));
                    }
                }
                (!map.is_empty())
                    .then(|| serde_json::to_string_pretty(&Value::Object(map)).ok())
                    .flatten()
            }
            _ => None,
        });
    (command, extra)
}

#[derive(Default, Deserialize)]
struct ReadFileToolInput {
    #[serde(
        default,
        alias = "Path",
        alias = "TargetFile",
        alias = "AbsolutePath",
        deserialize_with = "deserialize_lossy_opt_string"
    )]
    path: Option<String>,
    #[serde(
        default,
        alias = "FilePath",
        deserialize_with = "deserialize_lossy_opt_string"
    )]
    file_path: Option<String>,
    #[serde(
        default,
        alias = "File",
        deserialize_with = "deserialize_lossy_opt_string"
    )]
    file: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReadFileImagePreview {
    pub href: String,
    pub alt: String,
}

#[must_use]
pub fn is_previewable_image_path(path: &str) -> bool {
    let without_fragment = path.split('#').next().unwrap_or(path).trim();
    let filename = without_fragment
        .rsplit('/')
        .next()
        .unwrap_or(without_fragment);
    let Some((stem, ext)) = filename.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() {
        return false;
    }
    matches!(
        ext.to_ascii_lowercase().as_str(),
        "png" | "jpg" | "jpeg" | "webp" | "gif"
    )
}

fn is_file_read_tool(tool: &ToolExecution) -> bool {
    tool.kind == ManagerToolKind::FileRead
        || matches!(
            tool.name.trim().to_ascii_lowercase().as_str(),
            "read_file" | "view_file" | "read"
        )
}

fn extract_read_file_path(tool: &ToolExecution) -> Option<String> {
    if let Ok(parsed) = serde_json::from_str::<ReadFileToolInput>(&tool.input)
        && let Some(found) = [parsed.path, parsed.file_path, parsed.file]
            .into_iter()
            .flatten()
            .find_map(|candidate| {
                let trimmed = candidate.trim();
                (!trimmed.is_empty()).then(|| trimmed.to_owned())
            })
    {
        return Some(found);
    }
    let summary = tool.summary.trim();
    (!summary.is_empty()).then(|| summary.to_owned())
}

#[must_use]
pub fn resolve_read_file_image_preview(
    tool: &ToolExecution,
    scope: MarkdownFileScope<'_>,
) -> Option<ReadFileImagePreview> {
    if tool.status != ToolRunStatus::Done || !is_file_read_tool(tool) {
        return None;
    }
    let raw_path = extract_read_file_path(tool)?;
    if !is_previewable_image_path(&raw_path) {
        return None;
    }
    let clean_path = raw_path.split('#').next().unwrap_or(&raw_path).trim();
    let href = safe_project_file_href(clean_path, scope)?;
    let alt = clean_path
        .rsplit('/')
        .find(|segment| !segment.is_empty())
        .unwrap_or(clean_path)
        .to_owned();
    Some(ReadFileImagePreview { href, alt })
}

#[component]
pub fn ReadFileImagePreviewView(
    preview: ReadFileImagePreview,
    fallback_text: Option<String>,
) -> impl IntoView {
    let load_failed = RwSignal::new(false);
    let fallback = StoredValue::new(fallback_text);
    let href = StoredValue::new(preview.href);
    let alt = StoredValue::new(preview.alt);

    view! {
        <Show
            when=move || !load_failed.get()
            fallback=move || {
                match fallback.get_value() {
                    Some(text) if !text.trim().is_empty() => view! {
                        <pre class="font-mono text-[11.5px] leading-[1.55] text-text bg-well rounded-[8px] px-2.5 py-2 overflow-x-auto whitespace-pre-wrap [overflow-wrap:anywhere] max-h-60">
                            {text}
                        </pre>
                    }
                    .into_any(),
                    _ => view! {
                        <div class="text-[12px] text-text-muted">"Image preview unavailable."</div>
                    }
                    .into_any(),
                }
            }
        >
            <img
                src=move || href.get_value()
                alt=move || alt.get_value()
                loading="lazy"
                class="block max-w-full max-h-64 rounded-lg border border-border object-contain bg-well"
                on:error=move |_| load_failed.set(true)
            />
        </Show>
    }
}

#[component]
pub fn MilestoneToolRow(
    tool: ToolExecution,
    has_next: Signal<bool>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    on_open_task: Callback<i64>,
) -> impl IntoView {
    let stable_id = tool.stable_id();
    let kind = tool.kind;
    let status = tool.status;
    let is_error = status == ToolRunStatus::Error;
    let is_running = status == ToolRunStatus::Running;
    let label = tool.display_label();
    let summary = tool.display_summary();
    let summary_tooltip = summary.clone();
    let status_label = (!is_error).then(|| tool.status_label.clone()).flatten();
    let quote_count = if is_error { 0 } else { tool.quotes.len() };
    let body_data = StoredValue::new(MilestoneBodyData::from_tool(tool));
    let expand_key = StoredValue::new(ExpandKey::Tool(stable_id.clone()));
    let error_group_key = StoredValue::new(ExpandKey::ErrorGroup(stable_id.clone()));
    let raw_key = StoredValue::new(ExpandKey::MilestoneRaw(stable_id));

    let classes = milestone_classes(status);
    let (shimmer_mode, shimmer_segments) = milestone_shimmer_parts(status, kind, label, summary);

    view! {
        <div class=move || spine_item_class(has_next.get())>
            {if is_running {
                running_spine_dot_node().into_any()
            } else {
                view! {
                    <span class=classes.node aria-hidden="true">
                        {milestone_node_icon(is_error)}
                    </span>
                }
                .into_any()
            }}
            <div class="min-w-0 flex flex-col">
                <div class=classes.card>
                    <button
                        type="button"
                        aria-expanded=move || {
                            aria_expanded_str(
                                expand_key.with_value(|key| is_expanded(expanded, key)),
                            )
                        }
                        class=classes.head
                        on:click=move |_| {
                            if is_error {
                                expand_key.with_value(|item_key| {
                                    error_group_key.with_value(|group_key| {
                                        toggle_standalone_expand(expanded, item_key, group_key);
                                    });
                                });
                            } else {
                                expand_key.with_value(|key| toggle_expand(expanded, key));
                            }
                        }
                    >
                        <ShimmerLine
                            segments=shimmer_segments
                            mode=shimmer_mode
                            title=summary_tooltip
                        />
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
                            <span class=move || {
                                rotating_chevron_class(
                                    expand_key.with_value(|key| is_expanded(expanded, key)),
                                )
                            }>
                                <IconChevronRight class="!w-3 !h-3" />
                            </span>
                        </span>
                    </button>
                    <Show when=move || expand_key.with_value(|key| is_expanded(expanded, key))>
                        <MilestoneToolBody
                            data=body_data
                            raw_key=raw_key
                            expanded=expanded
                            project_id=project_id
                            project_root=project_root
                            worktree_id=worktree_id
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
    is_running: bool,
    command_text: Option<String>,
    task_id: Option<i64>,
    draft_id: Option<i64>,
    draft_kind: Option<DraftKindWire>,
    draft_path: Option<String>,
    description: Option<String>,
    quotes: Vec<String>,
    formatted_input: String,
    formatted_output: Option<String>,
}

impl MilestoneBodyData {
    fn from_tool(tool: ToolExecution) -> Self {
        let is_error = tool.status == ToolRunStatus::Error;
        let is_running = tool.status == ToolRunStatus::Running;
        let command_text = (tool.kind == ManagerToolKind::Command)
            .then(|| extract_command_from_input(&tool.input))
            .flatten();
        Self {
            is_error,
            is_running,
            command_text,
            task_id: (!is_error).then_some(tool.task_id).flatten(),
            draft_id: (!is_error).then_some(tool.draft_id).flatten(),
            draft_kind: (!is_error).then_some(tool.draft_kind).flatten(),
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
        self.description.is_some()
            || !self.quotes.is_empty()
            || self.draft_path.is_some()
            || self.draft_id.is_some()
    }
}

#[component]
fn MilestoneToolBody(
    data: StoredValue<MilestoneBodyData>,
    raw_key: StoredValue<ExpandKey>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    project_id: Memo<String>,
    project_root: Memo<String>,
    worktree_id: Memo<Option<String>>,
    on_open_task: Callback<i64>,
) -> impl IntoView {
    let body = data.get_value();
    let wrap_cls = if body.is_error {
        "px-3 py-2.5 border-t border-[var(--danger-ring)] flex flex-col gap-2.5 min-w-0"
    } else {
        "px-3 py-2.5 border-t border-border flex flex-col gap-2.5 min-w-0"
    };
    let has_structured = body.has_structured_body();
    let has_draft_card = body.draft_path.is_some() || body.draft_id.is_some();
    let has_quotes = !body.quotes.is_empty();

    view! {
        <div class=wrap_cls>
            {body.description.map(|desc| view! {
                <p class="text-[13px] leading-[1.6] text-text whitespace-pre-wrap [overflow-wrap:anywhere]">
                    {desc}
                </p>
            })}
            {has_quotes.then_some(move || {
                let pid = project_id.get();
                let root = project_root.get();
                let wt_id = worktree_id.get();
                data.with_value(|stored| {
                    render_quotes_section(&stored.quotes, &pid, &root, wt_id.as_deref())
                })
            })}
            {has_draft_card.then_some(move || {
                let pid = project_id.get();
                let root = project_root.get();
                let wt_id = worktree_id.get();
                data.with_value(|stored| {
                    render_draft_card(
                        stored.draft_id,
                        stored.draft_kind,
                        stored.draft_path.as_deref(),
                        stored.task_id,
                        &pid,
                        &root,
                        wt_id.as_deref(),
                    )
                })
            })}
            {body.command_text.map(|command| {
                view! {
                    <div class="min-w-0">
                        <div class="text-[11.5px] font-medium text-text-muted mb-1">"Command"</div>
                        <pre class="font-mono text-[12px] leading-[1.6] text-text-strong bg-well rounded-[8px] px-3 py-2 overflow-x-auto whitespace-pre-wrap break-all max-h-60">
                            {command}
                        </pre>
                    </div>
                }
            })}
            {render_milestone_output(
                body.is_error,
                body.is_running,
                has_structured,
                body.formatted_output.as_deref(),
            )}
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
                    aria-expanded=move || {
                        aria_expanded_str(raw_key.with_value(|key| is_expanded(expanded, key)))
                    }
                    class="ml-auto h-7 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-[8px] text-[12px] font-medium inline-flex items-center gap-1.5 text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                    on:click=move |_| raw_key.with_value(|key| toggle_expand(expanded, key))
                >
                    <IconBraces class="!w-3.5 !h-3.5" />
                    <span>"Raw JSON"</span>
                </button>
            </div>
            <Show when=move || raw_key.with_value(|key| is_expanded(expanded, key))>
                <MilestoneRawJson data=data />
            </Show>
        </div>
    }
}

#[component]
pub(super) fn ErrorToolDetailBody(
    tool: StoredValue<ToolExecution>,
    raw_key: StoredValue<ExpandKey>,
    expanded: RwSignal<HashSet<ExpandKey>>,
    #[prop(default = "px-3 pb-2.5 pt-1 flex flex-col gap-2 min-w-0")] container_class: &'static str,
) -> impl IntoView {
    let body = StoredValue::new(tool.with_value(|exec| MilestoneBodyData::from_tool(exec.clone())));
    let command_text = body.with_value(|data| data.command_text.clone());
    let formatted_output = body.with_value(|data| data.formatted_output.clone());
    view! {
        <div class=container_class>
            {command_text.map(|command| {
                view! {
                    <div class="min-w-0">
                        <div class="text-[11.5px] font-medium text-text-muted mb-1">"Command"</div>
                        <pre class="font-mono text-[12px] leading-[1.6] text-text-strong bg-well rounded-[8px] px-3 py-2 overflow-x-auto whitespace-pre-wrap break-all max-h-60">
                            {command}
                        </pre>
                    </div>
                }
            })}
            {render_milestone_output(true, false, false, formatted_output.as_deref())}
            <div class="flex items-center gap-1.5 flex-wrap">
                <button
                    type="button"
                    aria-expanded=move || {
                        aria_expanded_str(raw_key.with_value(|key| is_expanded(expanded, key)))
                    }
                    class="ml-auto h-7 [@media(pointer:coarse)]:min-h-11 px-2.5 rounded-[8px] text-[12px] font-medium inline-flex items-center gap-1.5 text-text-muted hover:bg-hover hover:text-text-strong cursor-pointer transition-colors"
                    on:click=move |_| raw_key.with_value(|key| toggle_expand(expanded, key))
                >
                    <IconBraces class="!w-3.5 !h-3.5" />
                    <span>"Raw JSON"</span>
                </button>
            </div>
            <Show when=move || raw_key.with_value(|key| is_expanded(expanded, key))>
                <MilestoneRawJson data=body />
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
    is_running: bool,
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
        None if is_running => Some(
            view! {
                <div class="text-[12.5px] text-text-muted">"Executing tool…"</div>
            }
            .into_any(),
        ),
        None => Some(
            view! {
                <div class="text-[12.5px] text-text-muted">"Completed."</div>
            }
            .into_any(),
        ),
    }
}

fn render_quotes_section(
    quotes: &[String],
    project_id: &str,
    project_root: &str,
    worktree_id: Option<&str>,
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
                    {render_inline_markdown(quote, MarkdownFileScope::chat(project_id, project_root, worktree_id))}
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

fn draft_card_href(
    draft_id: Option<i64>,
    draft_path: Option<&str>,
    project_id: &str,
    project_root: &str,
    worktree_id: Option<&str>,
) -> Option<String> {
    if let Some(id) = draft_id.filter(|&id| id > 0) {
        return Some(api::draft_content_url(id));
    }
    draft_path.and_then(|path| {
        safe_project_file_href(
            path,
            MarkdownFileScope::chat(project_id, project_root, worktree_id),
        )
    })
}

fn draft_card_subtitle(draft_kind: Option<DraftKindWire>, task_id: Option<i64>) -> String {
    let phrase =
        crate::board_draft_index::kind_phrase(draft_kind.unwrap_or(DraftKindWire::Unknown));
    match task_id {
        Some(id) => format!("{phrase} · attached to #{id}"),
        None => phrase.to_owned(),
    }
}

fn render_draft_card(
    draft_id: Option<i64>,
    draft_kind: Option<DraftKindWire>,
    draft_path: Option<&str>,
    task_id: Option<i64>,
    project_id: &str,
    project_root: &str,
    worktree_id: Option<&str>,
) -> impl IntoView + use<> {
    let valid_draft_id = draft_id.filter(|&id| id > 0);
    let file_name = match (draft_path, valid_draft_id) {
        (Some(path), _) => path.rsplit('/').next().unwrap_or(path).to_owned(),
        (None, Some(id)) => format!("Draft #{id}"),
        (None, None) => String::from("Draft"),
    };
    let subtitle = draft_card_subtitle(draft_kind, task_id);
    let safe_href = draft_card_href(
        valid_draft_id,
        draft_path,
        project_id,
        project_root,
        worktree_id,
    );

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

struct MilestoneClasses {
    node: &'static str,
    card: &'static str,
    head: &'static str,
}

fn milestone_classes(status: ToolRunStatus) -> MilestoneClasses {
    let is_error = status == ToolRunStatus::Error;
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
        "w-full min-h-[34px] [@media(pointer:coarse)]:min-h-11 px-[11px] py-1.5 flex items-center gap-2 min-w-0 bg-danger-bg hover:opacity-95 cursor-pointer transition-colors text-left"
    } else {
        "w-full min-h-[34px] [@media(pointer:coarse)]:min-h-11 px-[11px] py-1.5 flex items-center gap-2 min-w-0 hover:bg-hover cursor-pointer transition-colors text-left"
    };
    MilestoneClasses { node, card, head }
}

fn milestone_shimmer_parts(
    status: ToolRunStatus,
    kind: ManagerToolKind,
    label: String,
    summary: String,
) -> (ShimmerMode, Vec<ShimmerSegment>) {
    let is_error = status == ToolRunStatus::Error;
    let mode = match status {
        ToolRunStatus::Running => ShimmerMode::from(ShimmerPace::for_tool_kind(kind)),
        ToolRunStatus::Done | ToolRunStatus::Error => ShimmerMode::None,
    };
    let label_tooltip = label.clone();
    let summary_tooltip = summary.clone();
    let summary_text = if is_error && !summary.is_empty() {
        format!("\u{00b7} {summary}")
    } else {
        summary
    };
    let segments = vec![
        ShimmerSegment::new(
            label,
            "text-[13px] font-semibold",
            if is_error {
                "text-danger-text"
            } else {
                "text-text-strong"
            },
        )
        .with_title(label_tooltip),
        ShimmerSegment::new(
            summary_text,
            "text-[13px]",
            if is_error {
                "text-danger-text/90"
            } else {
                "text-text-muted"
            },
        )
        .with_title(summary_tooltip),
    ];
    (mode, segments)
}

fn milestone_node_icon(is_error: bool) -> AnyView {
    if is_error {
        view! { <IconAlertCircle class="!w-3.5 !h-3.5" /> }.into_any()
    } else {
        view! { <IconCircleCheck class="!w-3.5 !h-3.5" /> }.into_any()
    }
}

fn working_dot_scale(progress_bps: Option<u16>) -> f64 {
    let bps = progress_bps
        .unwrap_or(0)
        .min(ManagerRunStatusDto::MAX_PROGRESS_BPS);
    let progress = f64::from(bps) / f64::from(ManagerRunStatusDto::MAX_PROGRESS_BPS);
    (WORKING_DOT_MIN_PX + progress * (WORKING_DOT_MAX_PX - WORKING_DOT_MIN_PX)) / WORKING_DOT_MAX_PX
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineWorkingStatus {
    pub label: String,
    pub detail: Option<String>,
    pub progress_bps: Option<u16>,
}

impl InlineWorkingStatus {
    #[must_use]
    pub fn trimmed_label(&self) -> Option<&str> {
        let trimmed = self.label.trim();
        (!trimmed.is_empty()).then_some(trimmed)
    }

    #[must_use]
    pub fn trimmed_detail(&self) -> Option<&str> {
        self.detail
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpineDotKind {
    Idle,
    Running,
    Progress,
}

#[derive(Clone, Copy)]
pub struct AbsorbedWorkingMemos {
    pub dot_kind: Memo<SpineDotKind>,
    pub progress_bps: Memo<Option<u16>>,
    pub label: Memo<String>,
    pub sr_label: Memo<Option<String>>,
}

impl AbsorbedWorkingMemos {
    #[must_use]
    pub fn new(
        base_active: bool,
        inline_working: Option<Memo<Option<InlineWorkingStatus>>>,
    ) -> Self {
        let absorbed = Memo::new(move |_| {
            if base_active {
                return None;
            }
            inline_working
                .and_then(|signal| signal.get())
                .filter(|status| status.trimmed_label().is_some())
        });
        let progress_bps = Memo::new(move |_| {
            absorbed.with(|status| status.as_ref().and_then(|item| item.progress_bps))
        });
        let sr_label = Memo::new(move |_| {
            absorbed.with(|status| {
                status
                    .as_ref()
                    .and_then(|item| item.trimmed_label().map(str::to_owned))
            })
        });
        let label = Memo::new(move |_| sr_label.get().unwrap_or_default());
        let dot_kind = Memo::new(move |_| {
            if base_active {
                SpineDotKind::Running
            } else {
                absorbed.with(|status| match status {
                    None => SpineDotKind::Idle,
                    Some(item) if item.progress_bps.is_some() => SpineDotKind::Progress,
                    Some(_) => SpineDotKind::Running,
                })
            }
        });
        Self {
            dot_kind,
            progress_bps,
            label,
            sr_label,
        }
    }
}

pub fn running_spine_dot_node() -> impl IntoView {
    view! {
        <span class=SPINE_LIVE_RING_CLASS>
            <span
                class="w-[8px] h-[8px] rounded-full bg-live motion-safe:animate-live-pulse"
                aria-hidden="true"
            ></span>
            <span class="sr-only">"Running"</span>
        </span>
    }
}

pub fn spine_status_node(
    working: AbsorbedWorkingMemos,
    idle_icon: impl Fn() -> AnyView + Send + 'static,
) -> impl IntoView {
    move || {
        match working.dot_kind.get() {
        SpineDotKind::Idle => view! {
            <span
                class="mt-[5px] w-6 h-6 rounded-full grid place-items-center bg-well text-text-muted shadow-[inset_0_0_0_1px_var(--border)] flex-none"
                aria-hidden="true"
            >
                {idle_icon()}
            </span>
        }
        .into_any(),
        SpineDotKind::Running => running_spine_dot_node().into_any(),
        SpineDotKind::Progress => {
            working_spine_dot_node(working.progress_bps, working.label).into_any()
        }
    }
    }
}

pub fn render_absorbed_working_sr_status(sr_label: Memo<Option<String>>) -> impl IntoView {
    view! {
        <Show when=move || sr_label.with(Option::is_some)>
            <span class="sr-only" role="status" aria-live="polite">
                {move || sr_label.get().unwrap_or_default()}
            </span>
        </Show>
    }
}

pub fn working_spine_dot_node(
    progress_bps: Memo<Option<u16>>,
    label: Memo<String>,
) -> impl IntoView {
    let dot_transform = move || format!("scale({:.4})", working_dot_scale(progress_bps.get()));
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
                class="w-[18px] h-[18px] rounded-full bg-live origin-center transition-transform duration-300 ease-out motion-reduce:transition-none motion-safe:animate-live-pulse"
                style:transform=dot_transform
            ></span>
        </span>
    }
}

pub const fn rotating_chevron_class(open: bool) -> &'static str {
    if open {
        "inline-flex rotate-90 transition-transform motion-reduce:transition-none text-text-muted flex-none"
    } else {
        "inline-flex transition-transform motion-reduce:transition-none text-text-muted flex-none"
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

#[cfg(test)]
pub(super) mod tests {
    use beamshift_contracts::{DraftKindWire, ManagerRunStatusDto, ManagerToolKind};

    use crate::markdown::MarkdownFileScope;
    use crate::shimmer::tests::{assert_idle_shimmer_layout, assert_single_active_shimmer_sweep};
    use crate::shimmer::{
        DEFAULT_SHIMMER_LINE_CONTAINER_CLASS, ShimmerLineLayout, ShimmerMode,
        build_shimmer_line_layout,
    };

    use super::{
        ReadFileImagePreview, ToolExecution, ToolRunStatus, draft_card_href, draft_card_subtitle,
        extract_command_from_input, extract_command_with_extra_input, is_previewable_image_path,
        milestone_shimmer_parts, resolve_read_file_image_preview, working_dot_scale,
    };

    fn milestone_shimmer_layout(
        status: ToolRunStatus,
        kind: ManagerToolKind,
        label: &str,
        summary: &str,
    ) -> ShimmerLineLayout {
        let (mode, segments) =
            milestone_shimmer_parts(status, kind, label.to_owned(), summary.to_owned());
        build_shimmer_line_layout(segments, mode, DEFAULT_SHIMMER_LINE_CONTAINER_CLASS)
    }

    pub(in crate::manager) fn sample_tool(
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
            draft_id: None,
            draft_kind: None,
            draft_path: None,
            status_label: None,
            description: None,
            quotes: Vec::new(),
        }
    }

    #[test]
    fn milestone_shimmer_layout_merges_label_and_summary_only_while_running() {
        let running_fast = milestone_shimmer_layout(
            ToolRunStatus::Running,
            ManagerToolKind::BoardWrite,
            "Updating task",
            "Task #42",
        );
        assert_single_active_shimmer_sweep(&running_fast, ShimmerMode::Fast);
        assert_eq!(running_fast.segments.len(), 2);
        assert_eq!(running_fast.segments[0].class, "text-[13px] font-semibold");
        assert_eq!(running_fast.segments[1].class, "text-[13px]");

        let running_calm = milestone_shimmer_layout(
            ToolRunStatus::Running,
            ManagerToolKind::Edit,
            "Editing file",
            "src/lib.rs",
        );
        assert_single_active_shimmer_sweep(&running_calm, ShimmerMode::Calm);
        assert_eq!(running_calm.segments.len(), 2);

        let done = milestone_shimmer_layout(
            ToolRunStatus::Done,
            ManagerToolKind::BoardWrite,
            "Updated task",
            "Task #42",
        );
        assert_idle_shimmer_layout(&done);
        assert!(done.segments[0].class.contains("text-text-strong"));
        assert!(done.segments[1].class.contains("text-text-muted"));

        let errored = milestone_shimmer_layout(
            ToolRunStatus::Error,
            ManagerToolKind::BoardWrite,
            "Update failed",
            "Permission denied",
        );
        assert_idle_shimmer_layout(&errored);
        assert!(errored.segments[0].class.contains("text-danger-text"));
        assert!(errored.segments[1].class.contains("text-danger-text/90"));
    }

    #[test]
    fn draft_card_href_prefers_managed_draft_endpoint_and_falls_back_to_project_file() {
        assert_eq!(
            draft_card_href(Some(42), Some("drafts/card.html"), "proj-1", "/repo", None),
            Some(String::from("/api/drafts/42/content"))
        );
        assert_eq!(
            draft_card_href(
                Some(42),
                Some("/workspace/drafts/card.html"),
                "proj-1",
                "/repo",
                None
            ),
            Some(String::from("/api/drafts/42/content"))
        );
        assert_eq!(
            draft_card_href(Some(42), None, "proj-1", "/repo", None),
            Some(String::from("/api/drafts/42/content"))
        );
        assert_eq!(
            draft_card_href(None, Some("drafts/card.html"), "proj-1", "/repo", None),
            Some(String::from("/api/projects/proj-1/files/drafts/card.html"))
        );
        assert_eq!(
            draft_card_href(
                None,
                Some("drafts/card.html"),
                "proj-1",
                "/repo/wt-2",
                Some("wt-2")
            ),
            Some(String::from(
                "/api/projects/proj-1/worktrees/wt-2/files/drafts/card.html"
            ))
        );
        assert_eq!(
            draft_card_href(
                None,
                Some("/workspace/drafts/card.html"),
                "proj-1",
                "/repo",
                None
            ),
            None
        );
        assert_eq!(draft_card_href(None, None, "proj-1", "/repo", None), None);
        assert_eq!(
            draft_card_href(Some(0), None, "proj-1", "/repo", None),
            None
        );
        assert_eq!(
            draft_card_href(Some(-3), None, "proj-1", "/repo", None),
            None
        );
        assert_eq!(
            draft_card_href(Some(0), Some("drafts/card.html"), "proj-1", "/repo", None),
            Some(String::from("/api/projects/proj-1/files/drafts/card.html"))
        );
    }

    #[test]
    fn draft_card_subtitle_formats_all_draft_kind_variants() {
        assert_eq!(
            draft_card_subtitle(Some(DraftKindWire::Design), None),
            "Design draft"
        );
        assert_eq!(
            draft_card_subtitle(Some(DraftKindWire::Unknown), None),
            "Draft"
        );
        assert_eq!(draft_card_subtitle(None, None), "Draft");

        assert_eq!(
            draft_card_subtitle(Some(DraftKindWire::Design), Some(148)),
            "Design draft · attached to #148"
        );
        assert_eq!(
            draft_card_subtitle(Some(DraftKindWire::Unknown), Some(148)),
            "Draft · attached to #148"
        );
        assert_eq!(
            draft_card_subtitle(None, Some(148)),
            "Draft · attached to #148"
        );
    }

    #[test]
    fn working_dot_scale_interpolates_from_min_to_full_and_clamps() {
        let eps = 1e-12;
        assert!((working_dot_scale(None) - (8.0 / 18.0)).abs() < eps);
        assert!((working_dot_scale(Some(0)) - (8.0 / 18.0)).abs() < eps);
        assert!(
            (working_dot_scale(Some(ManagerRunStatusDto::MAX_PROGRESS_BPS / 2)) - (13.0 / 18.0))
                .abs()
                < eps
        );
        assert!((working_dot_scale(Some(ManagerRunStatusDto::MAX_PROGRESS_BPS)) - 1.0).abs() < eps);
        assert!((working_dot_scale(Some(u16::MAX)) - 1.0).abs() < eps);
    }

    #[test]
    fn resolves_inline_image_preview_for_completed_contained_read_file_only() {
        let scope = MarkdownFileScope::chat("proj-1", "/repo", None);
        let wt_scope = MarkdownFileScope::chat("proj-1", "/repo/wt-2", Some("wt-2"));

        let mut png_read = sample_tool(
            1,
            ManagerToolKind::FileRead,
            "logo.png",
            "assets/logo.png",
            ToolRunStatus::Done,
            Some("Showing binary file of type image/png (MediaResolution=low)"),
        );
        png_read.name = String::from("read_file");
        png_read.input = String::from(r#"{"Path":"/repo/assets/logo.png"}"#);
        assert_eq!(
            resolve_read_file_image_preview(&png_read, scope),
            Some(ReadFileImagePreview {
                href: String::from("/api/projects/proj-1/files/assets/logo.png"),
                alt: String::from("logo.png"),
            })
        );

        let mut vm_read = png_read.clone();
        vm_read.name = String::from("view_file");
        vm_read.input = format!(
            r#"{{"Path":"{}/shots/hero.WEBP"}}"#,
            beamshift_contracts::MANAGER_PROJECT_MOUNT_PATH
        );
        assert_eq!(
            resolve_read_file_image_preview(&vm_read, wt_scope),
            Some(ReadFileImagePreview {
                href: String::from("/api/projects/proj-1/worktrees/wt-2/files/shots/hero.WEBP"),
                alt: String::from("hero.WEBP"),
            })
        );

        let mut outside = png_read.clone();
        outside.input = String::from(r#"{"Path":"/etc/secret.png"}"#);
        assert_eq!(resolve_read_file_image_preview(&outside, scope), None);

        let mut traversal = png_read.clone();
        traversal.input = String::from(r#"{"Path":"../outside.png"}"#);
        assert_eq!(resolve_read_file_image_preview(&traversal, scope), None);

        let mut non_image = png_read.clone();
        non_image.input = String::from(r#"{"Path":"/repo/src/main.rs"}"#);
        assert_eq!(resolve_read_file_image_preview(&non_image, scope), None);

        let mut running = png_read.clone();
        running.status = ToolRunStatus::Running;
        assert_eq!(resolve_read_file_image_preview(&running, scope), None);

        let mut cmd = png_read;
        cmd.kind = ManagerToolKind::Command;
        cmd.name = String::from("run_command");
        assert_eq!(resolve_read_file_image_preview(&cmd, scope), None);

        for ext in ["png", "jpg", "jpeg", "webp", "gif"] {
            assert!(is_previewable_image_path(&format!("img/sample.{ext}")));
        }
        for ext in ["svg", "avif", "bmp"] {
            assert!(!is_previewable_image_path(&format!("img/sample.{ext}")));
        }
        assert!(!is_previewable_image_path("img/.png"));
        assert!(!is_previewable_image_path("dir.png/file.txt"));
    }

    #[test]
    fn resolves_conversation_attachment_image_previews_and_rejects_cross_conversation() {
        use crate::chat_role::ChatSurfaceRole;

        let make_read = |path: &str| {
            let mut exec = sample_tool(
                10,
                ManagerToolKind::FileRead,
                path,
                path,
                ToolRunStatus::Done,
                Some("Showing binary file of type image/png"),
            );
            exec.name = String::from("read_file");
            exec.input = format!(r#"{{"Path":"{path}"}}"#);
            exec
        };

        let manager_scope = MarkdownFileScope::for_chat(
            ChatSurfaceRole::Manager,
            "proj-1",
            "/repo",
            None,
            Some(12),
        );
        let mgr_read = make_read(
            "/home/simao/.local/share/beamshift/manager-workspaces/conv-12/attachments/mock.png#preview",
        );
        assert_eq!(
            resolve_read_file_image_preview(&mgr_read, manager_scope),
            Some(ReadFileImagePreview {
                href: String::from(
                    "/api/projects/proj-1/manager/conversations/12/attachments/mock.png"
                ),
                alt: String::from("mock.png"),
            })
        );

        let session_scope = MarkdownFileScope::for_chat(
            ChatSurfaceRole::CodingSession,
            "proj-1",
            "/repo/.worktrees/wt-1",
            Some("wt-1"),
            Some(301),
        );
        let session_read = make_read(
            "/home/simao/.local/share/beamshift/manager-workspaces/conv-301/attachments/attached-shot.png",
        );
        assert_eq!(
            resolve_read_file_image_preview(&session_read, session_scope),
            Some(ReadFileImagePreview {
                href: String::from(
                    "/api/projects/proj-1/sessions/conversations/301/attachments/attached-shot.png"
                ),
                alt: String::from("attached-shot.png"),
            })
        );

        let scratch_scope = MarkdownFileScope::for_chat(
            ChatSurfaceRole::ScratchSession,
            "",
            "/tmp/beamshift-scratch/lab",
            None,
            Some(401),
        );
        let scratch_read = make_read(
            "/home/simao/.local/share/beamshift/manager-workspaces/conv-401/attachments/cap.webp",
        );
        assert_eq!(
            resolve_read_file_image_preview(&scratch_read, scratch_scope),
            Some(ReadFileImagePreview {
                href: String::from("/api/scratch/conversations/401/attachments/cap.webp"),
                alt: String::from("cap.webp"),
            })
        );

        let other_conv = make_read(
            "/home/simao/.local/share/beamshift/manager-workspaces/conv-999/attachments/attached-shot.png",
        );
        assert_eq!(
            resolve_read_file_image_preview(&other_conv, session_scope),
            None
        );

        let traversal = make_read(
            "/home/simao/.local/share/beamshift/manager-workspaces/conv-301/attachments/../leak.png",
        );
        assert_eq!(
            resolve_read_file_image_preview(&traversal, session_scope),
            None
        );
    }

    #[test]
    fn extracts_multiline_commands_from_all_command_input_keys() {
        assert_eq!(
            extract_command_from_input(
                r#"{"CommandLine":"claude -p --model claude-opus-5-5 \\\n  --effort high"}"#
            ),
            Some(String::from(
                "claude -p --model claude-opus-5-5 \\\n  --effort high"
            ))
        );
        assert_eq!(
            extract_command_from_input(r#"{"command":"echo line1\necho line2"}"#),
            Some(String::from("echo line1\necho line2"))
        );
        assert_eq!(
            extract_command_from_input(r#"{"Cmd":"ls -la\npwd"}"#),
            Some(String::from("ls -la\npwd"))
        );
        assert_eq!(extract_command_from_input(r#"{"CommandLine":"   "}"#), None);

        let (cmd, extra) = extract_command_with_extra_input(
            r#"{"CommandLine":"cargo test","Cwd":"/repo","WaitMsBeforeAsync":5000}"#,
        );
        assert_eq!(cmd.as_deref(), Some("cargo test"));
        let extra_text = extra.as_deref().unwrap_or("");
        assert!(extra_text.contains("\"Cwd\": \"/repo\""));
        assert!(extra_text.contains("\"WaitMsBeforeAsync\": 5000"));
        assert!(!extra_text.contains("CommandLine"));

        let (only_cmd, no_extra) = extract_command_with_extra_input(r#"{"CommandLine":"ls -la"}"#);
        assert_eq!(only_cmd.as_deref(), Some("ls -la"));
        assert_eq!(no_extra, None);
    }

    #[test]
    fn display_label_uses_progressive_tense_while_running_and_past_tense_when_done() {
        let mut tool = ToolExecution {
            block_id: 1,
            call_id: String::from("call-1"),
            kind: ManagerToolKind::BoardWrite,
            name: String::from("subagent_submit_result"),
            label: String::from("Submitted result"),
            summary: String::new(),
            input: String::new(),
            output: None,
            status: ToolRunStatus::Running,
            task_id: None,
            draft_id: None,
            draft_kind: None,
            draft_path: None,
            status_label: None,
            description: None,
            quotes: Vec::new(),
        };
        assert_eq!(tool.display_label(), "Submitting result");
        tool.status = ToolRunStatus::Done;
        assert_eq!(tool.display_label(), "Submitted result");
        tool.status = ToolRunStatus::Error;
        assert_eq!(tool.display_label(), "Submitted result failed");
    }

    #[test]
    fn error_display_preserves_target_and_reason_without_duplication() {
        let read_err = sample_tool(
            1,
            ManagerToolKind::FileRead,
            "Read public/flake.nix",
            "public/flake.nix",
            ToolRunStatus::Error,
            Some("file does not exist\nstack trace"),
        );
        assert_eq!(read_err.display_label(), "Read public/flake.nix failed");
        assert_eq!(read_err.display_summary(), "file does not exist");

        let git_err = sample_tool(
            2,
            ManagerToolKind::BoardRead,
            "Git status (sub-repo)",
            "Git status (sub-repo)",
            ToolRunStatus::Error,
            Some("Workspace directory is not a Git repository."),
        );
        assert_eq!(git_err.display_label(), "Git status (sub-repo) failed");
        assert_eq!(
            git_err.display_summary(),
            "Workspace directory is not a Git repository."
        );

        let legacy_read_err = sample_tool(
            3,
            ManagerToolKind::FileRead,
            "flake.nix",
            "public/flake.nix",
            ToolRunStatus::Error,
            Some("file does not exist"),
        );
        assert_eq!(legacy_read_err.display_label(), "flake.nix failed");
        assert_eq!(
            legacy_read_err.display_summary(),
            "public/flake.nix · file does not exist"
        );

        let legacy_git_err = sample_tool(
            4,
            ManagerToolKind::BoardRead,
            "Git status",
            "Git status · sub-repo",
            ToolRunStatus::Error,
            Some("Workspace directory is not a Git repository."),
        );
        assert_eq!(legacy_git_err.display_label(), "Git status failed");
        assert_eq!(
            legacy_git_err.display_summary(),
            "sub-repo · Workspace directory is not a Git repository."
        );

        let edit_err = sample_tool(
            5,
            ManagerToolKind::Edit,
            "Edited spine.rs",
            "crates/web/src/manager/spine.rs",
            ToolRunStatus::Error,
            Some("Target text not found"),
        );
        assert_eq!(edit_err.display_label(), "Edited spine.rs failed");
        assert_eq!(
            edit_err.display_summary(),
            "crates/web/src/manager/spine.rs · Target text not found"
        );

        let glob_err = sample_tool(
            6,
            ManagerToolKind::Search,
            "Glob *.nix in crates",
            "*.nix in crates",
            ToolRunStatus::Error,
            Some("Directory does not exist"),
        );
        assert_eq!(glob_err.display_label(), "Glob *.nix in crates failed");
        assert_eq!(glob_err.display_summary(), "Directory does not exist");

        let interrupted_err = sample_tool(
            7,
            ManagerToolKind::BoardWrite,
            "Created task",
            "Fix login flow",
            ToolRunStatus::Error,
            None,
        );
        assert_eq!(
            interrupted_err.display_summary(),
            "Fix login flow · Interrupted"
        );
    }

    #[test]
    fn failed_status_moves_and_snippet_deletes_never_claim_succeeded_outcomes() {
        let mut move_err = sample_tool(
            20,
            ManagerToolKind::BoardWrite,
            "Moved #383",
            "Moved to Done",
            ToolRunStatus::Error,
            Some("Open subtasks remain"),
        );
        move_err.name = String::from("board_move_task_status");
        assert_eq!(move_err.display_label(), "Move #383 to Done failed");
        assert_eq!(move_err.display_summary(), "Open subtasks remain");
        assert!(!move_err.display_summary().contains("Moved to Done"));

        let mut delete_snippet_new = sample_tool(
            21,
            ManagerToolKind::BoardWrite,
            "Remove quote #5",
            "",
            ToolRunStatus::Error,
            Some("Quote not found"),
        );
        delete_snippet_new.name = String::from("board_delete_snippet");
        assert_eq!(delete_snippet_new.display_label(), "Remove quote #5 failed");
        assert_eq!(delete_snippet_new.display_summary(), "Quote not found");
        assert!(
            !delete_snippet_new
                .display_summary()
                .contains("Removing quote")
        );

        let mut delete_snippet_legacy = sample_tool(
            22,
            ManagerToolKind::BoardWrite,
            "Remove quote",
            "Removing quote 5",
            ToolRunStatus::Error,
            Some("Quote not found"),
        );
        delete_snippet_legacy.name = String::from("board_delete_snippet");
        assert_eq!(delete_snippet_legacy.display_label(), "Remove quote failed");
        assert_eq!(
            delete_snippet_legacy.display_summary(),
            "quote 5 · Quote not found"
        );
        assert!(
            !delete_snippet_legacy
                .display_summary()
                .contains("Removing quote 5")
        );
    }

    #[test]
    fn board_read_and_web_error_and_running_labels_state_clear_actions() {
        let mut running_web = sample_tool(
            30,
            ManagerToolKind::Web,
            "Git worktree prune docs",
            "Git worktree prune docs",
            ToolRunStatus::Running,
            None,
        );
        running_web.name = String::from("web_search");
        assert_eq!(running_web.display_label(), "Git worktree prune docs");

        let mut web_search_err = sample_tool(
            31,
            ManagerToolKind::Web,
            "rust async runtimes",
            "rust async runtimes",
            ToolRunStatus::Error,
            Some("Rate limited"),
        );
        web_search_err.name = String::from("web_search");
        assert_eq!(
            web_search_err.display_label(),
            "Web search rust async runtimes failed"
        );
        assert_eq!(web_search_err.display_summary(), "Rate limited");

        let mut web_fetch_err = sample_tool(
            32,
            ManagerToolKind::Web,
            "https://example.com/docs",
            "https://example.com/docs",
            ToolRunStatus::Error,
            Some("HTTP 404"),
        );
        web_fetch_err.name = String::from("web_fetch");
        assert_eq!(
            web_fetch_err.display_label(),
            "Web fetch https://example.com/docs failed"
        );
        assert_eq!(web_fetch_err.display_summary(), "HTTP 404");

        let board_task_err = sample_tool(
            33,
            ManagerToolKind::BoardRead,
            "Read task #12",
            "Task #12",
            ToolRunStatus::Error,
            Some("Task not found"),
        );
        assert_eq!(board_task_err.display_label(), "Read task #12 failed");
        assert_eq!(board_task_err.display_summary(), "Task not found");

        let board_overview_err = sample_tool(
            34,
            ManagerToolKind::BoardRead,
            "Check board overview",
            "Board overview · Ready",
            ToolRunStatus::Error,
            Some("Access denied"),
        );
        assert_eq!(
            board_overview_err.display_label(),
            "Check board overview failed"
        );
        assert_eq!(
            board_overview_err.display_summary(),
            "Ready · Access denied"
        );
    }
}
