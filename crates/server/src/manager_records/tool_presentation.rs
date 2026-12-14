// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;

use beamshift_contracts::{ManagerToolCategory, ManagerToolKind, ManagerToolPresentationDto};
use serde::Deserialize;
use serde_json::Value;

#[derive(Debug, Default, Deserialize)]
struct ToolCallInputFields {
    #[serde(default, alias = "Path", alias = "TargetFile", alias = "AbsolutePath")]
    path: Option<String>,
    #[serde(default, alias = "FilePath")]
    file_path: Option<String>,
    #[serde(default, alias = "File")]
    file: Option<String>,
    #[serde(
        default,
        alias = "DirectoryPath",
        alias = "SearchDirectory",
        alias = "Dir"
    )]
    dir: Option<String>,
    #[serde(default, alias = "Query", alias = "SearchTerm")]
    query: Option<String>,
    #[serde(default, alias = "Pattern")]
    pattern: Option<String>,
    #[serde(default, alias = "Glob")]
    glob: Option<String>,
    #[serde(default, alias = "Url", alias = "URL")]
    url: Option<String>,
    #[serde(default, alias = "Title")]
    title: Option<String>,
    #[serde(default, alias = "Name")]
    name: Option<String>,
    #[serde(default, alias = "Summary")]
    summary: Option<String>,
    #[serde(default, alias = "CommandLine", alias = "Command")]
    command: Option<String>,
    #[serde(default, alias = "Cmd")]
    cmd: Option<String>,
    #[serde(default, alias = "ToolName")]
    tool_name: Option<String>,
    #[serde(default, alias = "Arguments")]
    arguments: Option<Value>,
    #[serde(default)]
    task_id: Option<i64>,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    draft_path: Option<String>,
    #[serde(default, alias = "to_status", alias = "new_status")]
    status: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    question: Option<String>,
    #[serde(default)]
    quotes: Vec<String>,
}

#[derive(Debug, Default)]
pub(super) struct ExtractedResultFields {
    pub(super) task_id: Option<i64>,
    pub(super) title: Option<String>,
    pub(super) draft_path: Option<String>,
    pub(super) status_label: Option<String>,
    pub(super) description: Option<String>,
    pub(super) quotes: Vec<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ToolResultFields {
    #[serde(default)]
    task_id: Option<i64>,
    #[serde(default)]
    id: Option<i64>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    draft_path: Option<String>,
    #[serde(default)]
    file_path: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    question: Option<String>,
    #[serde(default)]
    summary: Option<String>,
    #[serde(default)]
    quotes: Vec<String>,
}

#[derive(Deserialize)]
struct LegacyAcpContentBlock {
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    content: Option<LegacyAcpInnerContent>,
}

#[derive(Deserialize)]
struct LegacyAcpInnerContent {
    #[serde(default)]
    text: Option<String>,
}

#[derive(Debug, Default)]
pub(super) struct ToolResultEnrichment {
    pub(super) task_id: Option<i64>,
    pub(super) title: Option<String>,
}

struct PresentationContext<'a> {
    category: ManagerToolCategory,
    kind: ManagerToolKind,
    canonical: &'a str,
    input: &'a str,
    task_id: Option<i64>,
    path: Option<&'a str>,
    query: Option<&'a str>,
    url: Option<&'a str>,
    title: Option<&'a str>,
    command: Option<&'a str>,
    status_label: Option<&'a str>,
    description: Option<&'a str>,
}

pub(super) fn canonical_tool_name(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    if trimmed.starts_with("File ") {
        return Cow::Borrowed("read_file");
    }
    if trimmed.starts_with("Command ") {
        return Cow::Borrowed("run_command");
    }

    let stripped = strip_tool_prefixes(trimmed);
    match stripped {
        "Read" => Cow::Borrowed("read"),
        "Glob" => Cow::Borrowed("glob"),
        "Grep" => Cow::Borrowed("grep"),
        "LS" => Cow::Borrowed("ls"),
        "Bash" => Cow::Borrowed("bash"),
        "Edit" | "MultiEdit" | "NotebookEdit" => Cow::Borrowed("edit"),
        "Write" => Cow::Borrowed("write"),
        "WebSearch" => Cow::Borrowed("web_search"),
        "WebFetch" => Cow::Borrowed("web_fetch"),
        other if other.bytes().any(|byte| byte.is_ascii_uppercase()) => {
            Cow::Owned(other.to_ascii_lowercase())
        }
        other => Cow::Borrowed(other),
    }
}

fn strip_tool_prefixes(mut name: &str) -> &str {
    loop {
        if let Some(rest) = name.strip_prefix("MCP Tool ") {
            name = rest.trim();
        } else if let Some(rest) = name.strip_prefix("mcp__") {
            if let Some((_, tool)) = rest.split_once("__") {
                name = tool.trim();
            } else {
                break;
            }
        } else if let Some(rest) = name.strip_prefix("beamshift__") {
            name = rest.trim();
        } else if let Some(rest) = name.strip_prefix("beamshift:") {
            name = rest.trim();
        } else {
            break;
        }
    }
    name
}

pub(super) fn resolve_effective_tool_name(raw_name: &str, input: &str) -> String {
    if let Ok(fields) = serde_json::from_str::<ToolCallInputFields>(input)
        && let Some(inner_name) = fields.tool_name.as_deref().and_then(non_empty_trimmed)
    {
        return canonical_tool_name(inner_name).into_owned();
    }
    canonical_tool_name(raw_name).into_owned()
}

pub(super) fn unwrap_legacy_acp_text(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('[') {
        return Cow::Borrowed(raw);
    }
    let Ok(blocks) = serde_json::from_str::<Vec<LegacyAcpContentBlock>>(trimmed) else {
        return Cow::Borrowed(raw);
    };
    if blocks.is_empty() {
        return Cow::Borrowed(raw);
    }
    let texts: Vec<String> = blocks
        .into_iter()
        .filter_map(|block| {
            block
                .content
                .and_then(|inner| inner.text)
                .or(block.text)
                .filter(|text| !text.is_empty())
        })
        .collect();
    if texts.is_empty() {
        Cow::Borrowed(raw)
    } else {
        Cow::Owned(texts.join("\n"))
    }
}

pub(super) fn clean_display_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let mut path = trimmed;
    while let Some(rest) = path.strip_prefix("../") {
        path = rest;
    }
    while let Some(rest) = path.strip_prefix("./") {
        path = rest;
    }
    if let Some(rest) = path.strip_prefix("/project/") {
        path = rest;
    } else if let Some(rest) = path.strip_prefix("project/") {
        path = rest;
    }
    let without_trailing = path.trim_end_matches('/');
    if without_trailing.is_empty() {
        String::from("/")
    } else {
        without_trailing.to_owned()
    }
}

fn is_internal_mcp_schema_path(raw: &str, cleaned: &str) -> bool {
    raw.contains("/.gemini/antigravity-cli/mcp/")
        || raw.starts_with(".gemini/antigravity-cli/mcp/")
        || cleaned.contains("/.gemini/antigravity-cli/mcp/")
        || cleaned.starts_with(".gemini/antigravity-cli/mcp/")
}

fn classify_tool(
    canonical: &str,
    raw_path: Option<&str>,
    cleaned_path: Option<&str>,
) -> (ManagerToolCategory, ManagerToolKind) {
    match canonical {
        "read" | "read_file" | "view_file" => {
            if let (Some(raw), Some(cleaned)) = (raw_path, cleaned_path)
                && is_internal_mcp_schema_path(raw, cleaned)
            {
                (ManagerToolCategory::Explore, ManagerToolKind::Schema)
            } else {
                (ManagerToolCategory::Explore, ManagerToolKind::FileRead)
            }
        }
        "glob" | "grep" | "grep_search" | "find" | "find_files" | "find_by_name" | "ls"
        | "list_files" | "list_dir" | "search_files" => {
            (ManagerToolCategory::Explore, ManagerToolKind::Search)
        }
        "bash" | "run_command" | "execute" => {
            (ManagerToolCategory::Explore, ManagerToolKind::Command)
        }
        "board_get_overview" | "board_get_task" => {
            (ManagerToolCategory::Explore, ManagerToolKind::BoardRead)
        }
        "web_search" | "web_fetch" => (ManagerToolCategory::Explore, ManagerToolKind::Web),
        "board_create_task"
        | "board_update_task"
        | "board_move_task_status"
        | "board_add_comment"
        | "board_add_evidence"
        | "board_create_request"
        | "board_attach_draft"
        | "board_create_milestone"
        | "board_update_milestone"
        | "create_board_task"
        | "update_board_task"
        | "attach_design_draft"
        | "attach_draft" => (ManagerToolCategory::Milestone, ManagerToolKind::BoardWrite),
        "edit"
        | "edit_file"
        | "write"
        | "write_file"
        | "write_to_file"
        | "multi_edit"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "delete_file"
        | "move_file" => (ManagerToolCategory::Other, ManagerToolKind::Edit),
        _ => (ManagerToolCategory::Other, ManagerToolKind::Other),
    }
}

fn unwrap_tool_call_fields(raw_name: &str, input: &str) -> (String, ToolCallInputFields) {
    let outer_fields = serde_json::from_str::<ToolCallInputFields>(input).unwrap_or_default();
    let canonical = outer_fields
        .tool_name
        .as_deref()
        .and_then(non_empty_trimmed)
        .map_or_else(
            || canonical_tool_name(raw_name).into_owned(),
            |inner| canonical_tool_name(inner).into_owned(),
        );
    let fields = outer_fields
        .arguments
        .as_ref()
        .and_then(|val| serde_json::from_value::<ToolCallInputFields>(val.clone()).ok())
        .unwrap_or(outer_fields);
    (canonical, fields)
}

fn extract_raw_path<'a>(raw_name: &'a str, fields: &'a ToolCallInputFields) -> Option<&'a str> {
    fields
        .path
        .as_deref()
        .or(fields.file_path.as_deref())
        .or(fields.file.as_deref())
        .or(fields.dir.as_deref())
        .and_then(non_empty_trimmed)
        .or_else(|| {
            raw_name
                .trim()
                .strip_prefix("File ")
                .and_then(non_empty_trimmed)
        })
}

fn extract_command<'a>(raw_name: &'a str, fields: &'a ToolCallInputFields) -> Option<&'a str> {
    fields
        .command
        .as_deref()
        .or(fields.cmd.as_deref())
        .and_then(non_empty_trimmed)
        .or_else(|| {
            raw_name
                .trim()
                .strip_prefix("Command ")
                .and_then(non_empty_trimmed)
        })
}

pub(super) fn build_tool_presentation(
    raw_name: &str,
    input: &str,
    enrichment: Option<&ToolResultEnrichment>,
) -> ManagerToolPresentationDto {
    let (canonical, fields) = unwrap_tool_call_fields(raw_name, input);
    let raw_path = extract_raw_path(raw_name, &fields);
    let cleaned_path = raw_path.map(clean_display_path).filter(|p| !p.is_empty());
    let (category, kind) = classify_tool(&canonical, raw_path, cleaned_path.as_deref());

    let task_id = fields
        .task_id
        .or(if is_primary_task_tool(&canonical) {
            fields.id
        } else {
            None
        })
        .or(enrichment.and_then(|item| item.task_id));

    let draft_path = fields
        .draft_path
        .as_deref()
        .and_then(non_empty_trimmed)
        .or_else(|| {
            is_draft_tool(&canonical)
                .then(|| fields.file_path.as_deref().and_then(non_empty_trimmed))
                .flatten()
        })
        .map(clean_display_path)
        .filter(|path| !path.is_empty());

    let status_label = fields
        .status
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(format_status_label);

    let description = fields
        .description
        .as_deref()
        .or(fields.body.as_deref())
        .or(fields.question.as_deref())
        .or(fields.summary.as_deref())
        .and_then(non_empty_trimmed)
        .map(str::to_owned);

    let query = fields
        .query
        .as_deref()
        .or(fields.pattern.as_deref())
        .or(fields.glob.as_deref())
        .and_then(non_empty_trimmed);
    let url = fields.url.as_deref().and_then(non_empty_trimmed);
    let title = fields
        .title
        .as_deref()
        .or(fields.name.as_deref())
        .and_then(non_empty_trimmed)
        .or_else(|| enrichment.and_then(|item| item.title.as_deref()));
    let command = extract_command(raw_name, &fields);

    let ctx = PresentationContext {
        category,
        kind,
        canonical: &canonical,
        input,
        task_id,
        path: cleaned_path.as_deref(),
        query,
        url,
        title,
        command,
        status_label: status_label.as_deref(),
        description: description.as_deref(),
    };
    let label = build_tool_label(&ctx);
    let summary = build_tool_summary(&ctx);
    let quotes = clean_quotes(fields.quotes);

    ManagerToolPresentationDto {
        category,
        kind,
        label,
        summary,
        task_id,
        draft_path,
        status_label,
        description,
        quotes,
    }
}

pub(super) fn extract_result_fields(
    canonical_tool_name: Option<&str>,
    content: &str,
) -> ExtractedResultFields {
    let Ok(fields) = serde_json::from_str::<ToolResultFields>(content) else {
        return ExtractedResultFields::default();
    };
    let primary_task_tool = canonical_tool_name.is_some_and(is_primary_task_tool);
    let draft_tool = canonical_tool_name.is_some_and(is_draft_tool);
    let task_id = fields
        .task_id
        .or(if primary_task_tool { fields.id } else { None });
    let title = fields
        .title
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(str::to_owned);
    let draft_path = fields
        .draft_path
        .as_deref()
        .and_then(non_empty_trimmed)
        .or_else(|| {
            draft_tool
                .then(|| fields.file_path.as_deref().and_then(non_empty_trimmed))
                .flatten()
        })
        .map(clean_display_path)
        .filter(|path| !path.is_empty());
    let status_label = fields
        .status
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(format_status_label);
    let description = fields
        .description
        .as_deref()
        .or(fields.body.as_deref())
        .or(fields.question.as_deref())
        .or(fields.summary.as_deref())
        .and_then(non_empty_trimmed)
        .map(str::to_owned);
    let quotes = clean_quotes(fields.quotes);

    ExtractedResultFields {
        task_id,
        title,
        draft_path,
        status_label,
        description,
        quotes,
    }
}

fn build_tool_label(ctx: &PresentationContext<'_>) -> String {
    match ctx.category {
        ManagerToolCategory::Explore => build_explore_label(ctx),
        ManagerToolCategory::Milestone => build_milestone_label(ctx.canonical, ctx.task_id),
        ManagerToolCategory::Other | ManagerToolCategory::Unknown => {
            if ctx.kind == ManagerToolKind::Edit
                && let Some(path) = ctx.path
            {
                return format!("Edited {}", path_basename(path));
            }
            humanize_tool_name(ctx.canonical)
        }
    }
}

fn build_explore_label(ctx: &PresentationContext<'_>) -> String {
    match ctx.kind {
        ManagerToolKind::FileRead => ctx.path.map_or_else(
            || String::from("Read file"),
            |p| path_basename(p).to_owned(),
        ),
        ManagerToolKind::Schema => ctx.path.map_or_else(
            || String::from("Schema"),
            |p| schema_name_from_path(p).to_owned(),
        ),
        ManagerToolKind::Search => {
            if let Some(query) = ctx.query {
                first_non_empty_line(query)
            } else if let Some(path) = ctx.path {
                path_basename(path).to_owned()
            } else {
                String::from("Search")
            }
        }
        ManagerToolKind::Command => ctx
            .command
            .map_or_else(|| String::from("Command"), first_non_empty_line),
        ManagerToolKind::BoardRead => match (ctx.canonical, ctx.task_id) {
            ("board_get_task", Some(id)) => format!("Task #{id}"),
            ("board_get_task", None) => String::from("Board task"),
            _ => String::from("Board overview"),
        },
        ManagerToolKind::Web => {
            if let Some(query) = ctx.query {
                first_non_empty_line(query)
            } else if let Some(url) = ctx.url {
                url.to_owned()
            } else {
                humanize_tool_name(ctx.canonical)
            }
        }
        ManagerToolKind::BoardWrite
        | ManagerToolKind::Edit
        | ManagerToolKind::Other
        | ManagerToolKind::Unknown => ctx.path.map_or_else(
            || humanize_tool_name(ctx.canonical),
            |p| path_basename(p).to_owned(),
        ),
    }
}

fn build_milestone_label(canonical: &str, task_id: Option<i64>) -> String {
    match (canonical, task_id) {
        ("create_board_task" | "board_create_task", Some(id)) => format!("Created #{id}"),
        ("create_board_task" | "board_create_task", None) => String::from("Created task"),
        ("update_board_task" | "board_update_task", Some(id)) => format!("Updated #{id}"),
        ("update_board_task" | "board_update_task", None) => String::from("Updated task"),
        ("board_move_task_status", Some(id)) => format!("Moved #{id}"),
        ("board_move_task_status", None) => String::from("Moved task"),
        ("board_add_comment", Some(id)) => format!("Commented on #{id}"),
        ("board_add_comment", None) => String::from("Added comment"),
        ("board_add_evidence", _) => String::from("Added evidence"),
        ("board_create_request", _) => String::from("Opened request"),
        ("attach_design_draft" | "attach_draft" | "board_attach_draft", _) => {
            String::from("Attached draft")
        }
        ("board_create_milestone", _) => String::from("Created milestone"),
        ("board_update_milestone", _) => String::from("Updated milestone"),
        _ => humanize_tool_name(canonical),
    }
}

fn build_tool_summary(ctx: &PresentationContext<'_>) -> String {
    match ctx.kind {
        ManagerToolKind::FileRead | ManagerToolKind::Edit => {
            ctx.path.map(str::to_owned).unwrap_or_default()
        }
        ManagerToolKind::Schema => ctx
            .path
            .map_or_else(String::new, |p| schema_display_path(p).to_owned()),
        ManagerToolKind::Search => match (ctx.query, ctx.path) {
            (Some(query), Some(path)) => format!("{} in {path}", first_non_empty_line(query)),
            (Some(query), None) => first_non_empty_line(query),
            (None, Some(path)) => path.to_owned(),
            (None, None) => String::new(),
        },
        ManagerToolKind::Command => ctx.command.map(first_non_empty_line).unwrap_or_default(),
        ManagerToolKind::BoardRead => match (ctx.canonical, ctx.task_id) {
            ("board_get_task", Some(id)) => format!("Task #{id}"),
            ("board_get_task", None) => String::from("Board task"),
            _ => match ctx.status_label {
                Some(status) => format!("Board overview · {status}"),
                None => String::from("Board overview"),
            },
        },
        ManagerToolKind::Web => ctx
            .query
            .or(ctx.url)
            .map(first_non_empty_line)
            .unwrap_or_default(),
        ManagerToolKind::BoardWrite => build_milestone_summary(ctx),
        ManagerToolKind::Other | ManagerToolKind::Unknown => {
            if let Some(title) = ctx.title {
                first_non_empty_line(title)
            } else if let Some(path) = ctx.path {
                path.to_owned()
            } else if let Some(query) = ctx.query {
                first_non_empty_line(query)
            } else if let Some(command) = ctx.command {
                first_non_empty_line(command)
            } else {
                let compact = ctx.input.trim();
                if compact.is_empty() || compact == "{}" {
                    String::new()
                } else {
                    first_non_empty_line(compact)
                }
            }
        }
    }
}

fn build_milestone_summary(ctx: &PresentationContext<'_>) -> String {
    if let Some(title) = ctx.title {
        return first_non_empty_line(title);
    }
    if let Some(desc) = ctx.description {
        return first_non_empty_line(desc);
    }
    if let Some(status) = ctx.status_label {
        return format!("Moved to {status}");
    }
    if let Some(path) = ctx.path {
        return path.to_owned();
    }
    String::new()
}

fn path_basename(path: &str) -> &str {
    path.rsplit('/').next().unwrap_or(path)
}

fn schema_name_from_path(path: &str) -> &str {
    let file = path_basename(path);
    file.strip_suffix(".json").unwrap_or(file)
}

fn schema_display_path(path: &str) -> &str {
    path.split_once("/.gemini/antigravity-cli/mcp/")
        .map_or_else(
            || {
                path.strip_prefix(".gemini/antigravity-cli/mcp/")
                    .unwrap_or(path)
            },
            |(_, rest)| rest,
        )
}

fn is_primary_task_tool(canonical: &str) -> bool {
    matches!(
        canonical,
        "create_board_task"
            | "update_board_task"
            | "board_create_task"
            | "board_update_task"
            | "board_move_task_status"
            | "board_get_task"
    )
}

fn is_draft_tool(canonical: &str) -> bool {
    matches!(
        canonical,
        "attach_design_draft" | "attach_draft" | "board_attach_draft"
    )
}

fn format_status_label(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "recorded" => String::from("Recorded"),
        "ready" => String::from("Ready"),
        "in_progress" => String::from("In Progress"),
        "in_review" => String::from("In Review"),
        "done" => String::from("Done"),
        "open" => String::from("Open"),
        "resolved" => String::from("Resolved"),
        _ => raw.trim().to_owned(),
    }
}

fn first_non_empty_line(raw: &str) -> String {
    raw.lines()
        .find_map(non_empty_trimmed)
        .unwrap_or_else(|| raw.trim())
        .to_owned()
}

fn non_empty_trimmed(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn clean_quotes(quotes: Vec<String>) -> Vec<String> {
    quotes
        .into_iter()
        .filter_map(|quote| non_empty_trimmed(&quote).map(str::to_owned))
        .collect()
}

fn humanize_tool_name(name: &str) -> String {
    let mut output = String::with_capacity(name.len());
    let mut uppercase_next = true;
    for ch in name.chars() {
        if ch == '_' || ch == '-' {
            output.push(' ');
            uppercase_next = false;
        } else if uppercase_next {
            for upper in ch.to_uppercase() {
                output.push(upper);
            }
            uppercase_next = false;
        } else {
            output.push(ch);
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{ManagerToolCategory, ManagerToolKind};
    use serde_json::json;

    use super::{
        ToolResultEnrichment, build_tool_presentation, canonical_tool_name, clean_display_path,
        extract_result_fields, unwrap_legacy_acp_text,
    };

    #[test]
    fn canonicalizes_claude_agy_pi_and_mcp_prefixes() {
        assert_eq!(canonical_tool_name("Read"), "read");
        assert_eq!(canonical_tool_name("Glob"), "glob");
        assert_eq!(canonical_tool_name("Grep"), "grep");
        assert_eq!(canonical_tool_name("LS"), "ls");
        assert_eq!(canonical_tool_name("Bash"), "bash");
        assert_eq!(canonical_tool_name("WebSearch"), "web_search");
        assert_eq!(canonical_tool_name("WebFetch"), "web_fetch");
        assert_eq!(canonical_tool_name("read_file"), "read_file");
        assert_eq!(canonical_tool_name("run_command"), "run_command");
        assert_eq!(canonical_tool_name("read"), "read");
        assert_eq!(canonical_tool_name("bash"), "bash");
        assert_eq!(
            canonical_tool_name("mcp__beamshift__board_get_overview"),
            "board_get_overview"
        );
        assert_eq!(
            canonical_tool_name("mcp__beamshift_beamshift__board_create_task"),
            "board_create_task"
        );
        assert_eq!(
            canonical_tool_name("beamshift__board_update_task"),
            "board_update_task"
        );
        assert_eq!(
            canonical_tool_name("beamshift:board_move_task_status"),
            "board_move_task_status"
        );
        assert_eq!(
            canonical_tool_name("MCP Tool board_get_overview"),
            "board_get_overview"
        );
        assert_eq!(
            canonical_tool_name("File ../../../../../project/TODO.md"),
            "read_file"
        );
        assert_eq!(canonical_tool_name("Command git status"), "run_command");
    }

    #[test]
    fn cleans_display_paths_preserving_hyphens_and_underscores() {
        assert_eq!(
            clean_display_path("../../../../../project/.cache/project-handoff.md"),
            ".cache/project-handoff.md"
        );
        assert_eq!(
            clean_display_path("/project/crates/server/src/manager_records.rs"),
            "crates/server/src/manager_records.rs"
        );
        assert_eq!(clean_display_path("/project/TODO.md"), "TODO.md");
        assert_eq!(clean_display_path("./AGENTS.md"), "AGENTS.md");
    }

    #[test]
    fn classifies_internal_mcp_schema_reads_separately_from_project_reads() {
        let schema_input = json!({
            "Path": "/root/.gemini/antigravity-cli/mcp/beamshift/board_create_task.json"
        })
        .to_string();
        let schema = build_tool_presentation(
            "File ../../../../../root/.gemini/antigravity-cli/mcp/beamshift/board_create_task.json",
            &schema_input,
            None,
        );
        assert_eq!(schema.category, ManagerToolCategory::Explore);
        assert_eq!(schema.kind, ManagerToolKind::Schema);
        assert_eq!(schema.label, "board_create_task");
        assert_eq!(schema.summary, "beamshift/board_create_task.json");

        let project_input = json!({"Path": "/project/.cache/project-handoff.md"}).to_string();
        let read = build_tool_presentation(
            "File ../../../../../project/.cache/project-handoff.md",
            &project_input,
            None,
        );
        assert_eq!(read.category, ManagerToolCategory::Explore);
        assert_eq!(read.kind, ManagerToolKind::FileRead);
        assert_eq!(read.label, "project-handoff.md");
        assert_eq!(read.summary, ".cache/project-handoff.md");
    }

    #[test]
    fn classifies_claude_and_pi_tools_and_pascal_case_inputs() {
        let claude_read = build_tool_presentation(
            "Read",
            &json!({"file_path": "/project/crates/web/src/manager/spine.rs"}).to_string(),
            None,
        );
        assert_eq!(claude_read.category, ManagerToolCategory::Explore);
        assert_eq!(claude_read.kind, ManagerToolKind::FileRead);
        assert_eq!(claude_read.label, "spine.rs");
        assert_eq!(claude_read.summary, "crates/web/src/manager/spine.rs");

        let agy_cmd = build_tool_presentation(
            "run_command",
            &json!({"CommandLine": "git log -n 5"}).to_string(),
            None,
        );
        assert_eq!(agy_cmd.category, ManagerToolCategory::Explore);
        assert_eq!(agy_cmd.kind, ManagerToolKind::Command);
        assert_eq!(agy_cmd.label, "git log -n 5");
        assert_eq!(agy_cmd.summary, "git log -n 5");

        let pi_grep = build_tool_presentation(
            "grep",
            &json!({"pattern": "ManagerToolKind", "path": "/project/crates"}).to_string(),
            None,
        );
        assert_eq!(pi_grep.category, ManagerToolCategory::Explore);
        assert_eq!(pi_grep.kind, ManagerToolKind::Search);
        assert_eq!(pi_grep.label, "ManagerToolKind");
        assert_eq!(pi_grep.summary, "ManagerToolKind in crates");

        let board_overview =
            build_tool_presentation("mcp__beamshift__board_get_overview", "{}", None);
        assert_eq!(board_overview.category, ManagerToolCategory::Explore);
        assert_eq!(board_overview.kind, ManagerToolKind::BoardRead);
        assert_eq!(board_overview.label, "Board overview");
        assert_eq!(board_overview.summary, "Board overview");
    }

    #[test]
    fn formats_milestone_cards_for_all_board_mutations_and_legacy_mcp_wrappers() {
        let created = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "beamshift",
                "ToolName": "board_create_task",
                "Arguments": {
                    "title": "Polish manager tool groups",
                    "status": "ready"
                }
            })
            .to_string(),
            Some(&ToolResultEnrichment {
                task_id: Some(396),
                title: None,
            }),
        );
        assert_eq!(created.category, ManagerToolCategory::Milestone);
        assert_eq!(created.kind, ManagerToolKind::BoardWrite);
        assert_eq!(created.label, "Created #396");
        assert_eq!(created.summary, "Polish manager tool groups");
        assert_eq!(created.task_id, Some(396));
        assert_eq!(created.status_label.as_deref(), Some("Ready"));

        let moved = build_tool_presentation(
            "board_move_task_status",
            &json!({"task_id": 42, "status": "in_progress"}).to_string(),
            None,
        );
        assert_eq!(moved.category, ManagerToolCategory::Milestone);
        assert_eq!(moved.label, "Moved #42");
        assert_eq!(moved.summary, "Moved to In Progress");
        assert_eq!(moved.status_label.as_deref(), Some("In Progress"));
        assert_eq!(moved.task_id, Some(42));

        let commented = build_tool_presentation(
            "board_add_comment",
            &json!({"task_id": 42, "body": "All checks look good.\nSecond line"}).to_string(),
            None,
        );
        assert_eq!(commented.category, ManagerToolCategory::Milestone);
        assert_eq!(commented.label, "Commented on #42");
        assert_eq!(commented.summary, "All checks look good.");
        assert_eq!(commented.task_id, Some(42));

        let request = build_tool_presentation(
            "board_create_request",
            &json!({"task_id": 42, "question": "Should we keep schema rows collapsed?"})
                .to_string(),
            None,
        );
        assert_eq!(request.category, ManagerToolCategory::Milestone);
        assert_eq!(request.label, "Opened request");
        assert_eq!(request.summary, "Should we keep schema rows collapsed?");
        assert_eq!(request.task_id, Some(42));

        let evidence = build_tool_presentation(
            "board_add_evidence",
            &json!({"task_id": 42, "kind": "command", "title": "cargo test"}).to_string(),
            None,
        );
        assert_eq!(evidence.category, ManagerToolCategory::Milestone);
        assert_eq!(evidence.label, "Added evidence");
        assert_eq!(evidence.summary, "cargo test");
        assert_eq!(evidence.task_id, Some(42));
    }

    #[test]
    fn unwraps_legacy_acp_error_and_result_arrays() {
        let raw_err = r#"[{"content":{"text":"file does not exist"},"type":"content"}]"#;
        assert_eq!(unwrap_legacy_acp_text(raw_err), "file does not exist");

        let raw_res = r#"[{"content":{"text":"{\"id\":42,\"status\":\"in_progress\",\"title\":\"Ship it\"}"},"type":"content"}]"#;
        let unwrapped = unwrap_legacy_acp_text(raw_res);
        let extracted = extract_result_fields(Some("board_create_task"), &unwrapped);
        assert_eq!(extracted.task_id, Some(42));
        assert_eq!(extracted.status_label.as_deref(), Some("In Progress"));
        assert_eq!(extracted.title.as_deref(), Some("Ship it"));
    }
}
