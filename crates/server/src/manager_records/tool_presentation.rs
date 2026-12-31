// SPDX-License-Identifier: AGPL-3.0-only

use std::borrow::Cow;

use beamshift_contracts::{
    DraftKindWire, ManagerToolKind, ManagerToolPresentationDto, first_non_empty_line,
};
use beamshift_core::board::{TaskId, TaskRelationKind, TaskStatus, TaskType};
use beamshift_core::board_draft::DraftKind;
use beamshift_core::board_request::TaskRequestStatus;
use beamshift_harness::is_beamshift_mcp_server_name;
use serde::Deserialize;
use serde_json::Value;

use crate::board_drafts_api::draft_kind_to_wire;
use crate::manager_vm::MANAGER_PROJECT_MOUNT_PATH;
use crate::mcp_tools::BoardTool;

fn deserialize_lossy_opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

fn deserialize_lossy_string_vec<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    let Value::Array(items) = value else {
        return Ok(Vec::new());
    };
    Ok(items
        .into_iter()
        .filter_map(|item| match item {
            Value::String(text) => Some(text),
            _ => None,
        })
        .collect())
}

#[derive(Debug, Default, Deserialize)]
struct ToolCallInputFields {
    #[serde(
        default,
        alias = "Path",
        alias = "TargetFile",
        alias = "AbsolutePath",
        deserialize_with = "deserialize_lossy_opt"
    )]
    path: Option<String>,
    #[serde(
        default,
        alias = "FilePath",
        deserialize_with = "deserialize_lossy_opt"
    )]
    file_path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    notebook_path: Option<String>,
    #[serde(default, alias = "File", deserialize_with = "deserialize_lossy_opt")]
    file: Option<String>,
    #[serde(
        default,
        alias = "DirectoryPath",
        alias = "SearchDirectory",
        alias = "SearchPath",
        alias = "search_path",
        alias = "Dir",
        deserialize_with = "deserialize_lossy_opt"
    )]
    dir: Option<String>,
    #[serde(
        default,
        alias = "Query",
        alias = "SearchTerm",
        deserialize_with = "deserialize_lossy_opt"
    )]
    query: Option<String>,
    #[serde(default, alias = "Pattern", deserialize_with = "deserialize_lossy_opt")]
    pattern: Option<String>,
    #[serde(default, alias = "Glob", deserialize_with = "deserialize_lossy_opt")]
    glob: Option<String>,
    #[serde(
        default,
        alias = "Url",
        alias = "URL",
        deserialize_with = "deserialize_lossy_opt"
    )]
    url: Option<String>,
    #[serde(default, alias = "Title", deserialize_with = "deserialize_lossy_opt")]
    title: Option<String>,
    #[serde(default, alias = "Name", deserialize_with = "deserialize_lossy_opt")]
    name: Option<String>,
    #[serde(default, alias = "Summary", deserialize_with = "deserialize_lossy_opt")]
    summary: Option<String>,
    #[serde(
        default,
        rename = "toolSummary",
        alias = "tool_summary",
        deserialize_with = "deserialize_lossy_opt"
    )]
    tool_summary: Option<String>,
    #[serde(default, alias = "Action", deserialize_with = "deserialize_lossy_opt")]
    action: Option<String>,
    #[serde(
        default,
        rename = "CommandLine",
        deserialize_with = "deserialize_lossy_opt"
    )]
    command_line: Option<String>,
    #[serde(default, alias = "Command", deserialize_with = "deserialize_lossy_opt")]
    command: Option<String>,
    #[serde(default, alias = "Cmd", deserialize_with = "deserialize_lossy_opt")]
    cmd: Option<String>,
    #[serde(
        default,
        alias = "ServerName",
        deserialize_with = "deserialize_lossy_opt"
    )]
    server_name: Option<String>,
    #[serde(
        default,
        alias = "ToolName",
        deserialize_with = "deserialize_lossy_opt"
    )]
    tool_name: Option<String>,
    #[serde(default, alias = "Arguments")]
    arguments: Option<Value>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    task_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    from_task_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    to_task_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    relation_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    snippet_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    content: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    schedule_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    subagent_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    role: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    message: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    prompt: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    draft_path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    task_type: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    body: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    question: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    base_ref: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    rev: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    staged: Option<bool>,
    #[serde(default, alias = "Thought", deserialize_with = "deserialize_lossy_opt")]
    thought: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_string_vec")]
    quotes: Vec<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct ExtractedRelationFields {
    pub(super) from_task_id: Option<i64>,
    pub(super) from_task_key: Option<String>,
    pub(super) to_task_id: Option<i64>,
    pub(super) to_task_key: Option<String>,
    pub(super) kind: Option<TaskRelationKind>,
}

impl ExtractedRelationFields {
    const fn is_empty(&self) -> bool {
        self.from_task_id.is_none()
            && self.from_task_key.is_none()
            && self.to_task_id.is_none()
            && self.to_task_key.is_none()
            && self.kind.is_none()
    }
}

#[derive(Debug, Default)]
pub(super) struct ExtractedResultFields {
    pub(super) task_id: Option<i64>,
    pub(super) task_key: Option<String>,
    pub(super) title: Option<String>,
    pub(super) relation: ExtractedRelationFields,
    pub(super) draft_id: Option<i64>,
    pub(super) draft_kind: Option<DraftKindWire>,
    pub(super) draft_path: Option<String>,
    pub(super) status_label: Option<String>,
    pub(super) description: Option<String>,
    pub(super) quotes: Vec<String>,
}

impl ExtractedResultFields {
    pub(super) fn to_enrichment(&self) -> Option<ToolResultEnrichment> {
        if self.task_id.is_none()
            && self.task_key.is_none()
            && self.title.is_none()
            && self.relation.is_empty()
            && self.draft_id.is_none()
            && self.draft_kind.is_none()
        {
            return None;
        }
        Some(ToolResultEnrichment {
            task_id: self.task_id,
            task_key: self.task_key.clone(),
            title: self.title.clone(),
            relation: self.relation.clone(),
            draft_id: self.draft_id,
            draft_kind: self.draft_kind,
        })
    }
}

#[derive(Debug, Default, Deserialize)]
struct NestedTaskResultFields {
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    key: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    status: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
struct ToolResultFields {
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    task_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    key: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    task: Option<NestedTaskResultFields>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    from_task_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    from_task_key: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    to_task_id: Option<i64>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    to_task_key: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    prompt: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    filename: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    draft_path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    file_path: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    status: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    body: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    content: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    question: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    summary: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_string_vec")]
    quotes: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum LegacyAcpContentBlock {
    Content {
        content: LegacyAcpInnerTextBlock,
    },
    Text {
        text: String,
        #[serde(default)]
        annotations: Option<Value>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LegacyAcpInnerTextBlock {
    #[serde(rename = "type", default)]
    kind: Option<LegacyAcpTextKind>,
    text: String,
    #[serde(default)]
    annotations: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum LegacyAcpTextKind {
    Text,
}

impl LegacyAcpContentBlock {
    fn into_text(self) -> Option<String> {
        let text = match self {
            Self::Content { content } => {
                drop(content.annotations);
                match content.kind {
                    Some(LegacyAcpTextKind::Text) | None => content.text,
                }
            }
            Self::Text { text, annotations } => {
                drop(annotations);
                text
            }
        };
        (!text.is_empty()).then_some(text)
    }
}

#[derive(Debug, Default)]
pub(super) struct ToolResultEnrichment {
    pub(super) task_id: Option<i64>,
    pub(super) task_key: Option<String>,
    pub(super) title: Option<String>,
    pub(super) relation: ExtractedRelationFields,
    pub(super) draft_id: Option<i64>,
    pub(super) draft_kind: Option<DraftKindWire>,
}

#[derive(Clone, Copy)]
struct RelationFields<'a> {
    from_task_id: Option<i64>,
    from_task_key: Option<&'a str>,
    to_task_id: Option<i64>,
    to_task_key: Option<&'a str>,
    relation_id: Option<i64>,
    kind: Option<TaskRelationKind>,
}

impl RelationFields<'_> {
    fn display_endpoints(&self) -> Option<(String, String)> {
        let from = display_task_key(self.from_task_key, self.from_task_id)?;
        let to = display_task_key(self.to_task_key, self.to_task_id)?;
        Some((from, to))
    }
}

struct PresentationContext<'a> {
    kind: ManagerToolKind,
    canonical: &'a str,
    board_tool: Option<BoardTool>,
    input: &'a str,
    task_id: Option<i64>,
    task_key: Option<&'a str>,
    snippet_id: Option<i64>,
    schedule_id: Option<i64>,
    subagent_id: Option<i64>,
    subagent_role: Option<&'a str>,
    relation: RelationFields<'a>,
    path: Option<&'a str>,
    git_ref: Option<&'a str>,
    git_staged: bool,
    query: Option<&'a str>,
    url: Option<&'a str>,
    title: Option<&'a str>,
    command: Option<&'a str>,
    status_label: Option<&'a str>,
    task_type_label: Option<&'static str>,
    description: Option<&'a str>,
    tool_summary: Option<&'a str>,
    action: Option<&'a str>,
    mcp_server: Option<&'a str>,
    mcp_tool: Option<&'a str>,
    mcp_schema_prefixes: &'a [&'a str],
}

fn parse_board_tool(name: &str) -> Option<BoardTool> {
    name.parse::<BoardTool>().ok().or(match name {
        "create_board_task" => Some(BoardTool::CreateTask),
        "update_board_task" => Some(BoardTool::UpdateTask),
        "attach_design_draft" | "attach_draft" => Some(BoardTool::AttachDraft),
        _ => None,
    })
}

fn strip_run_mcp_prefix(raw: &str) -> &str {
    let trimmed = raw.trim();
    if let Some(prefix) = trimmed.get(..3)
        && prefix.eq_ignore_ascii_case("run")
        && let Some(rest) = trimmed.get(3..)
        && rest.chars().next().is_some_and(char::is_whitespace)
    {
        let candidate = rest.trim_start();
        if candidate.starts_with("mcp_") && !candidate.chars().any(char::is_whitespace) {
            return candidate;
        }
    }
    trimmed
}

fn strip_beamshift_mcp_prefix(name: &str) -> Option<BoardTool> {
    let name = strip_run_mcp_prefix(name);
    if let Some(rest) = name.strip_prefix("mcp__") {
        let (server, tool) = rest.split_once("__")?;
        if is_beamshift_mcp_server_name(server.trim()) {
            return parse_board_tool(tool.trim());
        }
        return None;
    }
    if let Some(rest) = name.strip_prefix("mcp_") {
        for (idx, _) in rest.match_indices('_') {
            let server = rest[..idx].trim();
            let tool = rest[idx + 1..].trim();
            if is_beamshift_mcp_server_name(server)
                && let Some(board_tool) = parse_board_tool(tool)
            {
                return Some(board_tool);
            }
        }
    }
    None
}

fn extract_legacy_web_search_query(raw_name: &str) -> Option<&str> {
    let prefix = raw_name.trim().strip_suffix(" on Web")?.trim();
    let unquoted = prefix
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(prefix);
    non_empty_trimmed(unquoted)
}

pub(super) fn canonical_tool_name(raw: &str) -> Cow<'_, str> {
    let trimmed = raw.trim();
    if trimmed.starts_with("File ") {
        return Cow::Borrowed("read_file");
    }
    if trimmed.starts_with("Command ") {
        return Cow::Borrowed("run_command");
    }
    if extract_legacy_web_search_query(trimmed).is_some() {
        return Cow::Borrowed("web_search");
    }
    if let Some(board_tool) = strip_beamshift_mcp_prefix(trimmed) {
        return Cow::Borrowed(board_tool.as_str());
    }

    match trimmed {
        "Read" => Cow::Borrowed("read"),
        "Glob" => Cow::Borrowed("glob"),
        "Grep" => Cow::Borrowed("grep"),
        "LS" => Cow::Borrowed("ls"),
        "Bash" => Cow::Borrowed("bash"),
        "Edit" => Cow::Borrowed("edit"),
        "MultiEdit" => Cow::Borrowed("multi_edit"),
        "NotebookEdit" => Cow::Borrowed("notebook_edit"),
        "Write" => Cow::Borrowed("write"),
        "WebSearch" | "search_web" => Cow::Borrowed("web_search"),
        "WebFetch" => Cow::Borrowed("web_fetch"),
        "KillShell" => Cow::Borrowed("kill_shell"),
        "BashOutput" => Cow::Borrowed("bash_output"),
        other => Cow::Borrowed(other),
    }
}

struct ResolvedToolCall {
    canonical: String,
    fields: ToolCallInputFields,
    wrapper_mcp_server: Option<String>,
    wrapper_mcp_tool: Option<String>,
}

fn resolve_tool_call(raw_name: &str, input: &str) -> ResolvedToolCall {
    let outer_fields = serde_json::from_str::<ToolCallInputFields>(input).unwrap_or_default();
    let trimmed = raw_name.trim();
    let mcp_title_tool = trimmed
        .strip_prefix("MCP Tool ")
        .and_then(non_empty_trimmed);
    let is_mcp_wrapper = trimmed == "call_mcp_tool" || mcp_title_tool.is_some();

    if is_mcp_wrapper {
        let outer_server = outer_fields
            .server_name
            .as_deref()
            .and_then(non_empty_trimmed)
            .map(str::to_owned);
        let outer_tool = outer_fields
            .tool_name
            .as_deref()
            .and_then(non_empty_trimmed)
            .or(mcp_title_tool)
            .map(str::to_owned);
        if let Some(server) = outer_server.as_deref()
            && is_beamshift_mcp_server_name(server)
            && let Some(tool_name) = outer_tool.as_deref()
            && let Some(board_tool) = parse_board_tool(tool_name)
        {
            let fields = outer_fields
                .arguments
                .as_ref()
                .and_then(|val| serde_json::from_value::<ToolCallInputFields>(val.clone()).ok())
                .unwrap_or(outer_fields);
            return ResolvedToolCall {
                canonical: board_tool.as_str().to_owned(),
                fields,
                wrapper_mcp_server: None,
                wrapper_mcp_tool: None,
            };
        }
        let mut fields = outer_fields
            .arguments
            .as_ref()
            .and_then(|val| serde_json::from_value::<ToolCallInputFields>(val.clone()).ok())
            .unwrap_or_default();
        if fields.tool_summary.is_none() {
            fields.tool_summary = outer_fields.tool_summary;
        }
        return ResolvedToolCall {
            canonical: trimmed.to_owned(),
            fields,
            wrapper_mcp_server: outer_server,
            wrapper_mcp_tool: outer_tool,
        };
    }

    if outer_fields
        .command_line
        .as_deref()
        .and_then(non_empty_trimmed)
        .is_some()
    {
        return ResolvedToolCall {
            canonical: String::from("run_command"),
            fields: outer_fields,
            wrapper_mcp_server: None,
            wrapper_mcp_tool: None,
        };
    }

    ResolvedToolCall {
        canonical: canonical_tool_name(trimmed).into_owned(),
        fields: outer_fields,
        wrapper_mcp_server: None,
        wrapper_mcp_tool: None,
    }
}

pub(super) fn resolve_effective_tool_name(raw_name: &str, input: &str) -> String {
    resolve_tool_call(raw_name, input).canonical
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
        .filter_map(LegacyAcpContentBlock::into_text)
        .collect();
    if texts.is_empty() {
        Cow::Borrowed(raw)
    } else {
        Cow::Owned(texts.join("\n"))
    }
}

fn project_mount_dir_name() -> &'static str {
    MANAGER_PROJECT_MOUNT_PATH.trim_start_matches('/')
}

fn strip_project_mount_prefix(path: &str) -> Option<&str> {
    path.strip_prefix(MANAGER_PROJECT_MOUNT_PATH)
        .and_then(|rest| rest.strip_prefix('/'))
}

fn strip_repeated_parent_segments(path: &str) -> Option<&str> {
    let mut rest = path.strip_prefix("../")?;
    while let Some(next) = rest.strip_prefix("../") {
        rest = next;
    }
    Some(rest)
}

fn is_legacy_root_escape_target(after_parents: &str) -> bool {
    matches!(
        after_parents.split('/').next(),
        Some("root" | "etc" | "home" | "tmp" | "var" | "usr" | "nix" | "run" | "opt" | "srv")
    )
}

fn normalize_trailing_slash(path: &str) -> String {
    let without_trailing = path.trim_end_matches('/');
    if without_trailing.is_empty() {
        if path.starts_with('/') {
            String::from("/")
        } else {
            String::from(".")
        }
    } else {
        without_trailing.to_owned()
    }
}

pub(super) fn clean_display_path(raw: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    if let Some(rest) = strip_project_mount_prefix(trimmed) {
        return normalize_trailing_slash(rest);
    }
    if trimmed == MANAGER_PROJECT_MOUNT_PATH {
        return String::from(".");
    }
    if let Some(after_parents) = strip_repeated_parent_segments(trimmed) {
        if let Some(rest) = after_parents
            .strip_prefix(project_mount_dir_name())
            .and_then(|tail| tail.strip_prefix('/'))
        {
            return normalize_trailing_slash(rest);
        }
        if after_parents == project_mount_dir_name() {
            return String::from(".");
        }
        if is_legacy_root_escape_target(after_parents) {
            let restored = format!("/{after_parents}");
            return normalize_trailing_slash(&restored);
        }
    }

    let mut path = trimmed;
    while let Some(rest) = path.strip_prefix("./") {
        if rest.is_empty() {
            return String::from(".");
        }
        path = rest;
    }
    normalize_trailing_slash(path)
}

fn strip_mcp_schema_prefix<'a>(path: &'a str, prefixes: &[&str]) -> Option<&'a str> {
    for prefix in prefixes {
        let trimmed = prefix.trim_start_matches('/');
        if trimmed.is_empty() {
            continue;
        }
        if let Some(rest) = path.strip_prefix(trimmed) {
            return Some(rest);
        }
        for (idx, _) in path.match_indices(trimmed) {
            if idx > 0 && path.as_bytes()[idx - 1] == b'/' {
                return Some(&path[idx + trimmed.len()..]);
            }
        }
    }
    None
}

fn is_internal_mcp_schema_path(raw: &str, cleaned: &str, prefixes: &[&str]) -> bool {
    strip_mcp_schema_prefix(raw, prefixes).is_some()
        || strip_mcp_schema_prefix(cleaned, prefixes).is_some()
}

fn classify_tool(
    canonical: &str,
    board_tool: Option<BoardTool>,
    raw_path: Option<&str>,
    cleaned_path: Option<&str>,
    mcp_schema_prefixes: &[&str],
) -> ManagerToolKind {
    if let Some(tool) = board_tool {
        return match tool {
            BoardTool::FsListDir | BoardTool::FsGlob | BoardTool::FsGrep => ManagerToolKind::Search,
            BoardTool::GetOverview
            | BoardTool::GetChanges
            | BoardTool::GetTask
            | BoardTool::GetAttachment
            | BoardTool::ListDrafts
            | BoardTool::GetDraft
            | BoardTool::ScheduleList
            | BoardTool::SubagentListModels
            | BoardTool::SubagentList
            | BoardTool::SubagentGetResult
            | BoardTool::SkillLoad
            | BoardTool::GitStatus
            | BoardTool::GitDiff
            | BoardTool::GitLog
            | BoardTool::GitShow => ManagerToolKind::BoardRead,
            BoardTool::CreateTask
            | BoardTool::UpdateTask
            | BoardTool::MoveTaskStatus
            | BoardTool::ClaimTask
            | BoardTool::ReleaseClaim
            | BoardTool::ForceUnclaimTask
            | BoardTool::AddComment
            | BoardTool::AddEvidence
            | BoardTool::CreateRequest
            | BoardTool::AttachDraft
            | BoardTool::CreateMilestone
            | BoardTool::UpdateMilestone
            | BoardTool::CreateTaskRelation
            | BoardTool::DeleteTaskRelation
            | BoardTool::AddSnippet
            | BoardTool::DeleteSnippet
            | BoardTool::ScheduleCreate
            | BoardTool::ScheduleUpdate
            | BoardTool::ScheduleCancel
            | BoardTool::SubagentSpawn
            | BoardTool::CodeReview
            | BoardTool::SubagentSendMessage
            | BoardTool::SubagentStop
            | BoardTool::SubagentSubmitResult => ManagerToolKind::BoardWrite,
        };
    }

    match canonical {
        "read" | "read_file" | "view_file" => {
            if let (Some(raw), Some(cleaned)) = (raw_path, cleaned_path)
                && is_internal_mcp_schema_path(raw, cleaned, mcp_schema_prefixes)
            {
                ManagerToolKind::Schema
            } else {
                ManagerToolKind::FileRead
            }
        }
        "glob" | "grep" | "grep_search" | "find" | "find_files" | "find_by_name" | "ls"
        | "list_files" | "list_dir" | "search_files" => ManagerToolKind::Search,
        "bash" | "run_command" | "execute" => ManagerToolKind::Command,
        "web_search" | "web_fetch" => ManagerToolKind::Web,
        "edit"
        | "edit_file"
        | "write"
        | "write_file"
        | "write_to_file"
        | "multi_edit"
        | "notebook_edit"
        | "replace_file_content"
        | "multi_replace_file_content"
        | "delete_file"
        | "move_file" => ManagerToolKind::Edit,
        "think" => ManagerToolKind::Think,
        _ => ManagerToolKind::Other,
    }
}

fn first_non_empty<'a>(candidates: impl IntoIterator<Item = Option<&'a str>>) -> Option<&'a str> {
    candidates.into_iter().flatten().find_map(non_empty_trimmed)
}

fn extract_raw_path<'a>(raw_name: &'a str, fields: &'a ToolCallInputFields) -> Option<&'a str> {
    first_non_empty([
        fields.path.as_deref(),
        fields.file_path.as_deref(),
        fields.notebook_path.as_deref(),
        fields.file.as_deref(),
        fields.dir.as_deref(),
    ])
    .or_else(|| {
        raw_name
            .trim()
            .strip_prefix("File ")
            .and_then(non_empty_trimmed)
    })
}

fn extract_command<'a>(raw_name: &'a str, fields: &'a ToolCallInputFields) -> Option<&'a str> {
    first_non_empty([
        fields.command_line.as_deref(),
        fields.command.as_deref(),
        fields.cmd.as_deref(),
    ])
    .or_else(|| {
        raw_name
            .trim()
            .strip_prefix("Command ")
            .and_then(non_empty_trimmed)
    })
}

struct DraftPresentation {
    id: Option<i64>,
    kind: Option<DraftKindWire>,
    path: Option<String>,
}

fn extract_draft_presentation(
    board_tool: Option<BoardTool>,
    fields: &ToolCallInputFields,
    enrichment: Option<&ToolResultEnrichment>,
) -> DraftPresentation {
    let is_attach_draft = board_tool == Some(BoardTool::AttachDraft);
    let id = is_attach_draft
        .then(|| enrichment.and_then(|item| item.draft_id))
        .flatten();
    let kind = is_attach_draft
        .then(|| {
            enrichment
                .and_then(|item| item.draft_kind)
                .or_else(|| parse_draft_kind_wire(fields.kind.as_deref()))
        })
        .flatten();
    let path = first_non_empty([
        fields.draft_path.as_deref(),
        is_attach_draft
            .then_some(fields.file_path.as_deref())
            .flatten(),
    ])
    .map(clean_display_path)
    .filter(|value| !value.is_empty());
    DraftPresentation { id, kind, path }
}

fn extract_presentation_task_id(
    board_tool: Option<BoardTool>,
    fields: &ToolCallInputFields,
    enrichment: Option<&ToolResultEnrichment>,
) -> Option<i64> {
    let tool = board_tool?;
    fields
        .task_id
        .or(if tool == BoardTool::CreateTaskRelation {
            enrichment
                .and_then(|item| item.task_id)
                .or(fields.from_task_id)
        } else if is_primary_task_tool(tool) {
            fields.id
        } else {
            None
        })
        .or(enrichment.and_then(|item| item.task_id))
}

fn extract_presentation_description(
    board_tool: Option<BoardTool>,
    fields: &ToolCallInputFields,
) -> Option<String> {
    first_non_empty([
        fields.description.as_deref(),
        fields.body.as_deref(),
        (board_tool == Some(BoardTool::AddSnippet))
            .then_some(fields.content.as_deref())
            .flatten(),
        fields.question.as_deref(),
        fields.thought.as_deref(),
        fields.summary.as_deref(),
        fields.prompt.as_deref(),
        fields.message.as_deref(),
    ])
    .map(str::to_owned)
}

pub(super) fn build_tool_presentation(
    raw_name: &str,
    input: &str,
    enrichment: Option<&ToolResultEnrichment>,
    mcp_schema_prefixes: &[&str],
) -> ManagerToolPresentationDto {
    let resolved = resolve_tool_call(raw_name, input);
    let canonical = resolved.canonical;
    let fields = resolved.fields;
    let board_tool = parse_board_tool(&canonical);
    let raw_path = extract_raw_path(raw_name, &fields);
    let cleaned_path = raw_path.map(clean_display_path).filter(|p| !p.is_empty());
    let kind = classify_tool(
        &canonical,
        board_tool,
        raw_path,
        cleaned_path.as_deref(),
        mcp_schema_prefixes,
    );
    let task_id = extract_presentation_task_id(board_tool, &fields, enrichment);
    let draft = extract_draft_presentation(board_tool, &fields, enrichment);
    let status_label = fields
        .status
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(format_status_label);
    let task_type_label = format_task_type_label(fields.task_type.as_deref());
    let description = extract_presentation_description(board_tool, &fields);
    let query = first_non_empty([
        fields.query.as_deref(),
        fields.pattern.as_deref(),
        fields.glob.as_deref(),
        extract_legacy_web_search_query(raw_name),
    ]);
    let title = first_non_empty([
        fields.title.as_deref(),
        fields.label.as_deref(),
        fields.name.as_deref(),
        enrichment.and_then(|item| item.title.as_deref()),
    ]);
    let ctx = PresentationContext {
        kind,
        canonical: &canonical,
        board_tool,
        input,
        task_id,
        task_key: enrichment.and_then(|item| item.task_key.as_deref()),
        snippet_id: fields.snippet_id,
        schedule_id: fields.schedule_id,
        subagent_id: fields.subagent_id,
        subagent_role: fields.role.as_deref().and_then(non_empty_trimmed),
        relation: extract_relation_fields(&fields, enrichment),
        path: cleaned_path.as_deref(),
        git_ref: first_non_empty([fields.rev.as_deref(), fields.base_ref.as_deref()]),
        git_staged: fields.staged.unwrap_or(false),
        query,
        url: fields.url.as_deref().and_then(non_empty_trimmed),
        title,
        command: extract_command(raw_name, &fields),
        status_label: status_label.as_deref(),
        task_type_label,
        description: description.as_deref(),
        tool_summary: fields.tool_summary.as_deref().and_then(non_empty_trimmed),
        action: fields.action.as_deref().and_then(non_empty_trimmed),
        mcp_server: resolved.wrapper_mcp_server.as_deref(),
        mcp_tool: resolved.wrapper_mcp_tool.as_deref(),
        mcp_schema_prefixes,
    };
    let label = build_tool_label(&ctx);
    let summary = build_tool_summary(&ctx);
    let quotes = clean_quotes(fields.quotes);

    ManagerToolPresentationDto {
        kind,
        label,
        summary,
        task_id,
        draft_id: draft.id,
        draft_kind: draft.kind,
        draft_path: draft.path,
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
    let board_tool = canonical_tool_name.and_then(parse_board_tool);
    let is_relation_tool = matches!(
        board_tool,
        Some(BoardTool::CreateTaskRelation | BoardTool::DeleteTaskRelation)
    );
    let is_claim_tool = matches!(
        board_tool,
        Some(BoardTool::ClaimTask | BoardTool::ReleaseClaim | BoardTool::ForceUnclaimTask)
    );
    let nested_task = is_claim_tool.then_some(fields.task.as_ref()).flatten();
    let task_id = board_tool.and_then(|tool| {
        fields.task_id.or(if is_relation_tool {
            fields.from_task_id
        } else if is_primary_task_tool(tool) {
            fields.id
        } else {
            nested_task.and_then(|task| task.id)
        })
    });
    let task_key = if board_tool.is_some_and(is_primary_task_tool) {
        fields
            .key
            .as_deref()
            .and_then(non_empty_trimmed)
            .map(str::to_owned)
    } else {
        nested_task
            .and_then(|task| task.key.as_deref())
            .and_then(non_empty_trimmed)
            .map(str::to_owned)
    };
    let relation = if is_relation_tool {
        extract_result_relation_fields(&fields)
    } else {
        ExtractedRelationFields::default()
    };
    let title = first_non_empty([
        fields.title.as_deref(),
        fields.label.as_deref(),
        nested_task.and_then(|task| task.title.as_deref()),
        (board_tool == Some(BoardTool::GetAttachment))
            .then_some(fields.filename.as_deref())
            .flatten(),
    ])
    .map(str::to_owned);
    let is_attach_draft = board_tool == Some(BoardTool::AttachDraft);
    let draft_id = is_attach_draft
        .then_some(fields.id)
        .flatten()
        .filter(|&id| id > 0);
    let draft_kind = is_attach_draft
        .then(|| parse_draft_kind_wire(fields.kind.as_deref()))
        .flatten();
    let draft_path = first_non_empty([
        fields.draft_path.as_deref(),
        is_attach_draft
            .then_some(fields.file_path.as_deref())
            .flatten(),
    ])
    .map(clean_display_path)
    .filter(|path| !path.is_empty());
    let status_label = first_non_empty([
        fields.status.as_deref(),
        nested_task.and_then(|task| task.status.as_deref()),
    ])
    .map(format_status_label);
    let description = first_non_empty([
        fields.description.as_deref(),
        fields.body.as_deref(),
        matches!(
            board_tool,
            Some(BoardTool::AddSnippet | BoardTool::DeleteSnippet)
        )
        .then_some(fields.content.as_deref())
        .flatten(),
        fields.question.as_deref(),
        fields.summary.as_deref(),
        fields.prompt.as_deref(),
    ])
    .map(str::to_owned);
    let quotes = clean_quotes(fields.quotes);

    ExtractedResultFields {
        task_id,
        task_key,
        title,
        relation,
        draft_id,
        draft_kind,
        draft_path,
        status_label,
        description,
        quotes,
    }
}

fn extract_result_relation_fields(fields: &ToolResultFields) -> ExtractedRelationFields {
    ExtractedRelationFields {
        from_task_id: fields.from_task_id,
        from_task_key: fields
            .from_task_key
            .as_deref()
            .and_then(non_empty_trimmed)
            .map(str::to_owned),
        to_task_id: fields.to_task_id,
        to_task_key: fields
            .to_task_key
            .as_deref()
            .and_then(non_empty_trimmed)
            .map(str::to_owned),
        kind: fields
            .kind
            .as_deref()
            .and_then(non_empty_trimmed)
            .and_then(|raw| raw.parse::<TaskRelationKind>().ok()),
    }
}

fn first_line_owned(raw: &str) -> String {
    first_non_empty_line(raw).unwrap_or_default().to_owned()
}

fn search_verb(canonical: &str) -> &'static str {
    match canonical {
        "glob" | "fs_glob" => "Glob",
        "grep" | "grep_search" | "fs_grep" => "Grep",
        "ls" | "list_dir" | "list_files" | "fs_list_dir" => "List",
        "find" | "find_files" | "find_by_name" => "Find",
        _ => "Search",
    }
}

fn build_search_label(canonical: &str, query: Option<&str>, path: Option<&str>) -> String {
    let verb = search_verb(canonical);
    match (query, path) {
        (Some(q), Some(dir)) if dir != "." => format!("{verb} {} in {dir}", first_line_owned(q)),
        (Some(q), _) => format!("{verb} {}", first_line_owned(q)),
        (None, Some(dir)) => format!("{verb} {dir}"),
        (None, None) => {
            if verb == "List" {
                String::from("List files")
            } else {
                verb.to_owned()
            }
        }
    }
}

fn format_git_tool_label(
    base: &str,
    ref_ctx: Option<&str>,
    path: Option<&str>,
    join_colon: bool,
) -> String {
    match (ref_ctx, path) {
        (Some(rev), Some(p)) if join_colon => format!("{base} ({rev}:{p})"),
        (Some(rev), Some(p)) => format!("{base} ({rev}, {p})"),
        (Some(rev), None) => format!("{base} ({rev})"),
        (None, Some(p)) => format!("{base} ({p})"),
        (None, None) => base.to_owned(),
    }
}

fn build_git_tool_display(ctx: &PresentationContext<'_>) -> Option<String> {
    match ctx.board_tool {
        Some(BoardTool::GitStatus) => {
            Some(format_git_tool_label("Git status", None, ctx.path, false))
        }
        Some(BoardTool::GitDiff) => {
            let ref_ctx = if ctx.git_staged {
                Some("staged")
            } else {
                ctx.git_ref
            };
            Some(format_git_tool_label("Git diff", ref_ctx, ctx.path, false))
        }
        Some(BoardTool::GitLog) => Some(format_git_tool_label(
            "Git log",
            ctx.git_ref,
            ctx.path,
            false,
        )),
        Some(BoardTool::GitShow) => Some(format_git_tool_label(
            "Git show",
            ctx.git_ref,
            ctx.path,
            true,
        )),
        _ => None,
    }
}

fn build_fallback_tool_label(ctx: &PresentationContext<'_>) -> String {
    if let Some(tool_name) = ctx.mcp_tool {
        let humanized = humanize_tool_name(tool_name);
        return match ctx.mcp_server {
            Some(server) => format!("{server} · {humanized}"),
            None => humanized,
        };
    }
    if let Some(rest) = ctx.canonical.strip_prefix("mcp__")
        && let Some((server, tool)) = rest.split_once("__")
        && let (Some(s), Some(t)) = (non_empty_trimmed(server), non_empty_trimmed(tool))
    {
        return format!("{s} · {}", humanize_tool_name(t));
    }
    humanize_tool_name(ctx.canonical)
}

fn is_raw_json_input(raw: &str) -> bool {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return false;
    }
    if (trimmed.starts_with('{') || trimmed.starts_with('['))
        && serde_json::from_str::<Value>(trimmed).is_ok()
    {
        return true;
    }
    trimmed == "{"
        || trimmed == "["
        || trimmed.starts_with("{\"")
        || trimmed.starts_with("[{")
        || trimmed.starts_with("[\"")
        || (trimmed.starts_with('{') && trimmed.contains(':') && !trimmed.ends_with('}'))
        || (trimmed.starts_with('{') && trimmed[1..].trim_start().starts_with('"'))
        || (trimmed.starts_with('[') && {
            let inner = trimmed[1..].trim_start();
            inner.starts_with('{') || inner.starts_with('"')
        })
}

fn build_tool_label(ctx: &PresentationContext<'_>) -> String {
    match ctx.kind {
        ManagerToolKind::FileRead => ctx
            .path
            .map_or_else(|| String::from("Read file"), |p| format!("Read {p}")),
        ManagerToolKind::Schema => ctx.path.map_or_else(
            || String::from("Schema"),
            |p| schema_name_from_path(p).to_owned(),
        ),
        ManagerToolKind::Search => build_search_label(ctx.canonical, ctx.query, ctx.path),
        ManagerToolKind::Command => ctx
            .command
            .map_or_else(|| String::from("Command"), first_line_owned),
        ManagerToolKind::BoardRead => {
            if let Some(git_display) = build_git_tool_display(ctx) {
                return git_display;
            }
            match (ctx.board_tool, display_task_key(ctx.task_key, ctx.task_id)) {
                (Some(BoardTool::GetTask), Some(key)) => format!("Read task {key}"),
                (Some(BoardTool::GetTask), None) => String::from("Read board task"),
                (Some(BoardTool::GetAttachment), _) => match ctx.title {
                    Some(filename) => format!("Read attachment {filename}"),
                    None => String::from("Read board attachment"),
                },
                (Some(BoardTool::ListDrafts), Some(key)) => format!("List board drafts · {key}"),
                (Some(BoardTool::ListDrafts), None) => match ctx.status_label {
                    Some(status) => format!("List board drafts · {status}"),
                    None => String::from("List board drafts"),
                },
                (Some(BoardTool::GetDraft), _) => match ctx.title {
                    Some(title) => format!("Read draft {title}"),
                    None => String::from("Read board draft"),
                },
                (Some(BoardTool::GetChanges), _) => String::from("Check board changes"),
                (Some(BoardTool::ScheduleList), _) => String::from("List schedules"),
                (Some(BoardTool::SubagentListModels), _) => String::from("List subagent models"),
                (Some(BoardTool::SubagentList), _) => String::from("List subagents"),
                (Some(BoardTool::SubagentGetResult), _) => match ctx.subagent_id {
                    Some(id) => format!("Read subagent #{id} result"),
                    None => String::from("Read subagent result"),
                },
                (Some(BoardTool::SkillLoad), _) => match ctx.title {
                    Some(title) => format!("Load skill {title}"),
                    None => String::from("Load skill"),
                },
                _ => String::from("Check board overview"),
            }
        }
        ManagerToolKind::Web => {
            if let Some(query) = ctx.query {
                first_line_owned(query)
            } else if let Some(url) = ctx.url {
                url.to_owned()
            } else {
                humanize_tool_name(ctx.canonical)
            }
        }
        ManagerToolKind::BoardWrite => build_milestone_label(ctx),
        ManagerToolKind::Edit => ctx.path.map_or_else(
            || humanize_tool_name(ctx.canonical),
            |p| format!("Edited {}", path_basename(p)),
        ),
        ManagerToolKind::Think => String::from("Thought"),
        ManagerToolKind::Other | ManagerToolKind::Unknown => build_fallback_tool_label(ctx),
    }
}

fn display_task_key(task_key: Option<&str>, task_id: Option<i64>) -> Option<String> {
    task_key
        .and_then(non_empty_trimmed)
        .map(str::to_owned)
        .or_else(|| task_id.map(|id| TaskId::new(id).display_key()))
}

fn extract_relation_fields<'a>(
    fields: &ToolCallInputFields,
    enrichment: Option<&'a ToolResultEnrichment>,
) -> RelationFields<'a> {
    let enriched = enrichment.map(|item| &item.relation);
    let input_kind = fields
        .kind
        .as_deref()
        .and_then(non_empty_trimmed)
        .and_then(|raw| raw.parse::<TaskRelationKind>().ok());
    RelationFields {
        from_task_id: enriched
            .and_then(|rel| rel.from_task_id)
            .or(fields.from_task_id),
        from_task_key: enriched.and_then(|rel| rel.from_task_key.as_deref()),
        to_task_id: enriched
            .and_then(|rel| rel.to_task_id)
            .or(fields.to_task_id),
        to_task_key: enriched.and_then(|rel| rel.to_task_key.as_deref()),
        relation_id: fields.relation_id,
        kind: enriched.and_then(|rel| rel.kind).or(input_kind),
    }
}

fn format_relation_summary(relation: &RelationFields<'_>) -> Option<String> {
    let (from, to) = relation.display_endpoints()?;
    Some(match relation.kind {
        Some(kind) => format!("{from} {} {to}", kind.verb_phrase()),
        None => format!("{from} → {to}"),
    })
}

fn build_milestone_label(ctx: &PresentationContext<'_>) -> String {
    match (ctx.board_tool, display_task_key(ctx.task_key, ctx.task_id)) {
        (Some(BoardTool::CreateTask), Some(key)) => format!("Created {key}"),
        (Some(BoardTool::CreateTask), None) => String::from("Created task"),
        (Some(BoardTool::UpdateTask), Some(key)) => format!("Updated {key}"),
        (Some(BoardTool::UpdateTask), None) => String::from("Updated task"),
        (Some(BoardTool::MoveTaskStatus), Some(key)) => format!("Moved {key}"),
        (Some(BoardTool::MoveTaskStatus), None) => String::from("Moved task"),
        (Some(BoardTool::ClaimTask), Some(key)) => format!("Claimed {key}"),
        (Some(BoardTool::ClaimTask), None) => String::from("Claimed task"),
        (Some(BoardTool::ReleaseClaim), Some(key)) => format!("Released claim on {key}"),
        (Some(BoardTool::ReleaseClaim), None) => String::from("Released task claim"),
        (Some(BoardTool::ForceUnclaimTask), Some(key)) => format!("Force-unclaimed {key}"),
        (Some(BoardTool::ForceUnclaimTask), None) => String::from("Force-unclaimed task"),
        (Some(BoardTool::AddComment), Some(key)) => format!("Commented on {key}"),
        (Some(BoardTool::AddComment), None) => String::from("Added comment"),
        (Some(BoardTool::AddEvidence), _) => String::from("Added evidence"),
        (Some(BoardTool::CreateRequest), _) => String::from("Opened request"),
        (Some(BoardTool::AttachDraft), _) => String::from("Attached draft"),
        (Some(BoardTool::CreateMilestone), _) => String::from("Created milestone"),
        (Some(BoardTool::UpdateMilestone), _) => String::from("Updated milestone"),
        (Some(BoardTool::CreateTaskRelation), _) => match ctx.relation.display_endpoints() {
            Some((from, to)) => format!("Linked {from} → {to}"),
            None => String::from("Linked tasks"),
        },
        (Some(BoardTool::DeleteTaskRelation), _) => match ctx.relation.display_endpoints() {
            Some((from, to)) => format!("Unlinked {from} → {to}"),
            None => String::from("Unlink relation"),
        },
        (Some(BoardTool::AddSnippet), Some(key)) => format!("Added quote to {key}"),
        (Some(BoardTool::AddSnippet), None) => String::from("Added quote"),
        (Some(BoardTool::DeleteSnippet), Some(key)) => format!("Removed quote from {key}"),
        (Some(BoardTool::DeleteSnippet), None) => match ctx.snippet_id {
            Some(id) => format!("Remove quote #{id}"),
            None => String::from("Remove quote"),
        },
        (Some(BoardTool::ScheduleCreate), _) => String::from("Scheduled wake"),
        (Some(BoardTool::ScheduleUpdate), _) => String::from("Updated schedule"),
        (Some(BoardTool::ScheduleCancel), _) => String::from("Canceled schedule"),
        (Some(BoardTool::SubagentSpawn), _) => match ctx.subagent_role {
            Some(role) => format!("Spawned {role}"),
            None => String::from("Spawned subagent"),
        },
        (Some(BoardTool::SubagentSendMessage), _) => match ctx.subagent_id {
            Some(id) => format!("Messaged subagent #{id}"),
            None => String::from("Messaged subagent"),
        },
        (Some(BoardTool::SubagentStop), _) => match ctx.subagent_id {
            Some(id) => format!("Stopped subagent #{id}"),
            None => String::from("Stopped subagent"),
        },
        (Some(BoardTool::SubagentSubmitResult), _) => String::from("Submitted result"),
        (Some(BoardTool::CodeReview), _) => String::from("Started code review"),
        (
            Some(
                BoardTool::GetOverview
                | BoardTool::GetChanges
                | BoardTool::GetTask
                | BoardTool::GetAttachment
                | BoardTool::ListDrafts
                | BoardTool::GetDraft
                | BoardTool::ScheduleList
                | BoardTool::SubagentListModels
                | BoardTool::SubagentList
                | BoardTool::SubagentGetResult
                | BoardTool::SkillLoad
                | BoardTool::GitStatus
                | BoardTool::GitDiff
                | BoardTool::GitLog
                | BoardTool::GitShow
                | BoardTool::FsListDir
                | BoardTool::FsGlob
                | BoardTool::FsGrep,
            )
            | None,
            _,
        ) => humanize_tool_name(ctx.canonical),
    }
}

fn build_tool_summary(ctx: &PresentationContext<'_>) -> String {
    match ctx.kind {
        ManagerToolKind::FileRead | ManagerToolKind::Edit => {
            ctx.path.map(str::to_owned).unwrap_or_default()
        }
        ManagerToolKind::Schema => ctx.path.map_or_else(String::new, |p| {
            schema_display_path(p, ctx.mcp_schema_prefixes).to_owned()
        }),
        ManagerToolKind::Search => match (ctx.query, ctx.path) {
            (Some(query), Some(path)) if path != "." => {
                format!("{} in {path}", first_line_owned(query))
            }
            (Some(query), _) => first_line_owned(query),
            (None, Some(path)) => path.to_owned(),
            (None, None) => {
                if search_verb(ctx.canonical) == "List" {
                    String::from(".")
                } else {
                    String::new()
                }
            }
        },
        ManagerToolKind::Command => ctx.command.map(first_line_owned).unwrap_or_default(),
        ManagerToolKind::BoardRead => build_board_read_summary(ctx),
        ManagerToolKind::Web => ctx
            .query
            .or(ctx.url)
            .map(first_line_owned)
            .unwrap_or_default(),
        ManagerToolKind::BoardWrite => build_milestone_summary(ctx),
        ManagerToolKind::Think => ctx
            .description
            .or(ctx.title)
            .map(first_line_owned)
            .unwrap_or_default(),
        ManagerToolKind::Other | ManagerToolKind::Unknown => {
            if let Some(summary) = ctx.tool_summary {
                first_line_owned(summary)
            } else if let Some(title) = ctx.title {
                first_line_owned(title)
            } else if let Some(path) = ctx.path {
                path.to_owned()
            } else if let Some(query) = ctx.query {
                first_line_owned(query)
            } else if let Some(command) = ctx.command {
                first_line_owned(command)
            } else if let Some(desc) = ctx.description {
                first_line_owned(desc)
            } else if let Some(action) = ctx.action {
                first_line_owned(action)
            } else {
                let compact = ctx.input.trim();
                if compact.is_empty() || is_raw_json_input(compact) {
                    String::new()
                } else {
                    first_line_owned(compact)
                }
            }
        }
    }
}

fn build_board_read_summary(ctx: &PresentationContext<'_>) -> String {
    if let Some(git_display) = build_git_tool_display(ctx) {
        return git_display;
    }
    match (ctx.board_tool, display_task_key(ctx.task_key, ctx.task_id)) {
        (Some(BoardTool::GetTask), Some(key)) => format!("Task {key}"),
        (Some(BoardTool::GetTask), None) => String::from("Board task"),
        (Some(BoardTool::GetAttachment), _) => match ctx.title {
            Some(filename) => format!("Attachment {filename}"),
            None => String::from("Board attachment"),
        },
        (Some(BoardTool::ListDrafts), Some(key)) => format!("Board drafts · {key}"),
        (Some(BoardTool::ListDrafts), None) => match ctx.status_label {
            Some(status) => format!("Board drafts · {status}"),
            None => String::from("Board drafts"),
        },
        (Some(BoardTool::GetDraft), _) => match ctx.title {
            Some(title) => format!("Draft {title}"),
            None => String::from("Board draft"),
        },
        (Some(BoardTool::GetChanges), Some(key)) => format!("Board changes · {key}"),
        (Some(BoardTool::GetChanges), None) => String::from("Board changes"),
        (Some(BoardTool::ScheduleList), _) => match ctx.status_label {
            Some(status) => format!("Schedules · {status}"),
            None => String::from("Schedules"),
        },
        (Some(BoardTool::SubagentListModels), _) => String::from("Subagent models"),
        (Some(BoardTool::SubagentList), _) => match ctx.status_label {
            Some(status) => format!("Subagents · {status}"),
            None => String::from("Subagents"),
        },
        (Some(BoardTool::SubagentGetResult), _) => match ctx.subagent_id {
            Some(id) => format!("Subagent #{id} result"),
            None => String::from("Subagent result"),
        },
        (Some(BoardTool::SkillLoad), _) => match ctx.title {
            Some(title) => format!("Skill {title}"),
            None => String::from("Skill"),
        },
        _ => match (ctx.status_label, ctx.task_type_label) {
            (Some(status), Some(task_type)) => {
                format!("Board overview · {status} · {task_type}")
            }
            (Some(status), None) => format!("Board overview · {status}"),
            (None, Some(task_type)) => format!("Board overview · {task_type}"),
            (None, None) => String::from("Board overview"),
        },
    }
}

fn build_milestone_summary(ctx: &PresentationContext<'_>) -> String {
    match ctx.board_tool {
        Some(BoardTool::CreateTaskRelation) => {
            return format_relation_summary(&ctx.relation).unwrap_or_default();
        }
        Some(BoardTool::DeleteTaskRelation) => {
            return format_relation_summary(&ctx.relation).unwrap_or_else(|| {
                match ctx.relation.relation_id {
                    Some(id) => format!("Removing relation {id}"),
                    None => String::from("Removing relation"),
                }
            });
        }
        Some(BoardTool::DeleteSnippet) => {
            if let Some(desc) = ctx.description {
                return first_line_owned(desc);
            }
            if display_task_key(ctx.task_key, ctx.task_id).is_some()
                && let Some(id) = ctx.snippet_id
            {
                return format!("Quote #{id}");
            }
            return String::new();
        }
        _ => {}
    }
    if let Some(title) = ctx.title {
        return first_line_owned(title);
    }
    if let Some(desc) = ctx.description {
        return first_line_owned(desc);
    }
    if let Some(status) = ctx.status_label {
        return format!("Moved to {status}");
    }
    if let Some(task_type) = ctx.task_type_label {
        return format!("Type: {task_type}");
    }
    if let Some(path) = ctx.path {
        return path.to_owned();
    }
    if matches!(
        ctx.board_tool,
        Some(BoardTool::ScheduleCreate | BoardTool::ScheduleUpdate | BoardTool::ScheduleCancel)
    ) && let Some(id) = ctx.schedule_id
    {
        return format!("Schedule #{id}");
    }
    if matches!(
        ctx.board_tool,
        Some(BoardTool::SubagentSendMessage | BoardTool::SubagentStop)
    ) && let Some(id) = ctx.subagent_id
    {
        return format!("Subagent #{id}");
    }
    if let Some(summary) = ctx.tool_summary {
        return first_line_owned(summary);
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

fn schema_display_path<'a>(path: &'a str, prefixes: &[&str]) -> &'a str {
    strip_mcp_schema_prefix(path, prefixes).unwrap_or(path)
}

const fn is_primary_task_tool(tool: BoardTool) -> bool {
    matches!(
        tool,
        BoardTool::CreateTask
            | BoardTool::UpdateTask
            | BoardTool::MoveTaskStatus
            | BoardTool::GetTask
    )
}

fn format_task_type_label(raw: Option<&str>) -> Option<&'static str> {
    raw.and_then(non_empty_trimmed)
        .and_then(|value| value.to_ascii_lowercase().parse::<TaskType>().ok())
        .map(TaskType::display_label)
}

fn format_status_label(raw: &str) -> String {
    let normalized = raw.trim().to_ascii_lowercase();
    if let Ok(status) = normalized.parse::<TaskStatus>() {
        return status.display_label().to_owned();
    }
    if let Ok(status) = normalized.parse::<TaskRequestStatus>() {
        return status.display_label().to_owned();
    }
    raw.trim().to_owned()
}

fn parse_draft_kind_wire(raw: Option<&str>) -> Option<DraftKindWire> {
    raw.and_then(non_empty_trimmed)
        .and_then(|value| value.parse::<DraftKind>().ok())
        .map(draft_kind_to_wire)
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
    let mut pending_space = false;
    for ch in name.chars() {
        if ch == '_' || ch == '-' || ch.is_whitespace() {
            if !output.is_empty() {
                pending_space = true;
            }
            uppercase_next = false;
        } else {
            if pending_space {
                output.push(' ');
                pending_space = false;
            }
            if uppercase_next {
                for upper in ch.to_uppercase() {
                    output.push(upper);
                }
                uppercase_next = false;
            } else {
                output.push(ch);
            }
        }
    }
    output
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{DraftKindWire, ManagerToolCategory, ManagerToolKind};
    use beamshift_core::board_draft::DraftKind;
    use serde_json::json;

    use super::{
        ToolResultEnrichment, build_tool_presentation, canonical_tool_name, clean_display_path,
        extract_result_fields, resolve_effective_tool_name, unwrap_legacy_acp_text,
    };

    #[test]
    fn canonicalizes_known_tools_and_preserves_unknown_pascal_case() {
        assert_eq!(canonical_tool_name("Read"), "read");
        assert_eq!(canonical_tool_name("Glob"), "glob");
        assert_eq!(canonical_tool_name("Grep"), "grep");
        assert_eq!(canonical_tool_name("LS"), "ls");
        assert_eq!(canonical_tool_name("Bash"), "bash");
        assert_eq!(canonical_tool_name("Edit"), "edit");
        assert_eq!(canonical_tool_name("MultiEdit"), "multi_edit");
        assert_eq!(canonical_tool_name("NotebookEdit"), "notebook_edit");
        assert_eq!(canonical_tool_name("Write"), "write");
        assert_eq!(canonical_tool_name("WebSearch"), "web_search");
        assert_eq!(canonical_tool_name("WebFetch"), "web_fetch");
        assert_eq!(canonical_tool_name("KillShell"), "kill_shell");
        assert_eq!(canonical_tool_name("BashOutput"), "bash_output");
        assert_eq!(canonical_tool_name("TodoWrite"), "TodoWrite");
        assert_eq!(canonical_tool_name("ExitPlanMode"), "ExitPlanMode");
        assert_eq!(
            canonical_tool_name("mcp__beamshift__board_get_overview"),
            "board_get_overview"
        );
        assert_eq!(
            canonical_tool_name("mcp__beamshift_beamshift__board_create_task"),
            "board_create_task"
        );
        assert_eq!(
            canonical_tool_name("mcp__github__board_create_task"),
            "mcp__github__board_create_task"
        );
        assert_eq!(
            canonical_tool_name("mcp__github__read_file"),
            "mcp__github__read_file"
        );
        assert_eq!(
            canonical_tool_name("File ../../../../../project/TODO.md"),
            "read_file"
        );
        assert_eq!(canonical_tool_name("Command git status"), "run_command");
    }

    #[test]
    fn classifies_persisted_acp_command_line_calls_without_humanizing_flags() {
        let cmd = "ls -la /project && git --git-dir=/repo.git log -n 5 --oneline";
        let input = json!({
            "CommandLine": cmd,
            "WaitMsBeforeAsync": 5000,
            "toolSummary": "Inspect project"
        })
        .to_string();

        assert_eq!(resolve_effective_tool_name(cmd, &input), "run_command");
        let pres = build_tool_presentation(cmd, &input, None, &[]);
        assert_eq!(pres.kind, ManagerToolKind::Command);
        assert_eq!(pres.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(pres.label, cmd);
        assert_eq!(pres.summary, cmd);
    }

    #[test]
    fn classifies_persisted_acp_web_search_titles_as_web_explore() {
        let raw_name = r#""Linux 7.3 kernel release features ..." on Web"#;
        let query = "Linux 7.3 kernel release features ...";
        let input = json!({"query": query}).to_string();

        assert_eq!(resolve_effective_tool_name(raw_name, &input), "web_search");
        let pres = build_tool_presentation(raw_name, &input, None, &[]);
        assert_eq!(pres.kind, ManagerToolKind::Web);
        assert_eq!(pres.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(pres.label, query);
        assert_eq!(pres.summary, query);

        let title_only = build_tool_presentation(raw_name, "{}", None, &[]);
        assert_eq!(title_only.kind, ManagerToolKind::Web);
        assert_eq!(title_only.label, query);
        assert_eq!(title_only.summary, query);

        assert_eq!(canonical_tool_name("search_web"), "web_search");
        let agy_imported = build_tool_presentation("search_web", &input, None, &[]);
        assert_eq!(agy_imported.kind, ManagerToolKind::Web);
        assert_eq!(agy_imported.label, query);
        assert_eq!(agy_imported.summary, query);
    }

    #[test]
    fn cleans_display_paths_without_corrupting_relative_or_repo_project_dirs() {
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
        assert_eq!(clean_display_path("./../x"), "../x");
        assert_eq!(clean_display_path("../../sibling/x"), "../../sibling/x");
        assert_eq!(
            clean_display_path("project/src/main.rs"),
            "project/src/main.rs"
        );
        assert_eq!(
            clean_display_path(
                "../../../../../root/.gemini/antigravity-cli/mcp/beamshift/board_create_task.json"
            ),
            "/root/.gemini/antigravity-cli/mcp/beamshift/board_create_task.json"
        );
    }

    #[test]
    fn classifies_internal_mcp_schema_reads_separately_from_project_reads() {
        let schema_input = json!({
            "Path": "/root/.gemini/antigravity-cli/mcp/beamshift/board_create_task.json"
        })
        .to_string();
        let schema_prefixes = [".gemini/antigravity-cli/mcp/"];
        let schema = build_tool_presentation(
            "File ../../../../../root/.gemini/antigravity-cli/mcp/beamshift/board_create_task.json",
            &schema_input,
            None,
            &schema_prefixes,
        );
        assert_eq!(schema.kind, ManagerToolKind::Schema);
        assert_eq!(schema.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(schema.label, "board_create_task");
        assert_eq!(schema.summary, "beamshift/board_create_task.json");

        let project_input = json!({"Path": "/project/.cache/project-handoff.md"}).to_string();
        let read = build_tool_presentation(
            "File ../../../../../project/.cache/project-handoff.md",
            &project_input,
            None,
            &schema_prefixes,
        );
        assert_eq!(read.kind, ManagerToolKind::FileRead);
        assert_eq!(read.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(read.label, "Read .cache/project-handoff.md");
        assert_eq!(read.summary, ".cache/project-handoff.md");
    }

    #[test]
    fn classifies_claude_pi_notebook_and_think_tools() {
        let claude_read = build_tool_presentation(
            "Read",
            &json!({"file_path": "/project/crates/web/src/manager/spine.rs"}).to_string(),
            None,
            &[],
        );
        assert_eq!(claude_read.kind, ManagerToolKind::FileRead);
        assert_eq!(claude_read.label, "Read crates/web/src/manager/spine.rs");
        assert_eq!(claude_read.summary, "crates/web/src/manager/spine.rs");

        let notebook = build_tool_presentation(
            "NotebookEdit",
            &json!({"notebook_path": "/project/notebooks/demo.ipynb"}).to_string(),
            None,
            &[],
        );
        assert_eq!(notebook.kind, ManagerToolKind::Edit);
        assert_eq!(notebook.label, "Edited demo.ipynb");
        assert_eq!(notebook.summary, "notebooks/demo.ipynb");

        let think = build_tool_presentation(
            "think",
            &json!({"thought": "Check board status first"}).to_string(),
            None,
            &[],
        );
        assert_eq!(think.kind, ManagerToolKind::Think);
        assert_eq!(think.label, "Thought");
        assert_eq!(think.summary, "Check board status first");

        let pi_grep = build_tool_presentation(
            "grep",
            &json!({"pattern": "ManagerToolKind", "path": "/project/crates"}).to_string(),
            None,
            &[],
        );
        assert_eq!(pi_grep.kind, ManagerToolKind::Search);
        assert_eq!(pi_grep.label, "Grep ManagerToolKind in crates");
        assert_eq!(pi_grep.summary, "ManagerToolKind in crates");

        let board_overview =
            build_tool_presentation("mcp__beamshift__board_get_overview", "{}", None, &[]);
        assert_eq!(board_overview.kind, ManagerToolKind::BoardRead);
        assert_eq!(board_overview.label, "Check board overview");
        assert_eq!(board_overview.summary, "Board overview");
    }

    #[test]
    fn formats_milestone_cards_and_rejects_foreign_mcp_spoofing() {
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
                ..ToolResultEnrichment::default()
            }),
            &[],
        );
        assert_eq!(created.kind, ManagerToolKind::BoardWrite);
        assert_eq!(created.kind.category(), ManagerToolCategory::Milestone);
        assert_eq!(created.label, "Created #396");
        assert_eq!(created.summary, "Polish manager tool groups");
        assert_eq!(created.task_id, Some(396));
        assert_eq!(created.status_label.as_deref(), Some("Ready"));

        let foreign = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "github",
                "ToolName": "board_create_task",
                "Arguments": {"title": "Spoofed"}
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(foreign.kind, ManagerToolKind::Other);

        let arbitrary = build_tool_presentation(
            "custom_tool",
            &json!({
                "tool_name": "board_create_task",
                "arguments": {"title": "Not MCP"}
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(arbitrary.kind, ManagerToolKind::Other);

        let moved = build_tool_presentation(
            "board_move_task_status",
            &json!({"task_id": 42, "status": "in_progress"}).to_string(),
            None,
            &[],
        );
        assert_eq!(moved.kind, ManagerToolKind::BoardWrite);
        assert_eq!(moved.label, "Moved #42");
        assert_eq!(moved.summary, "Moved to In progress");
        assert_eq!(moved.status_label.as_deref(), Some("In progress"));
        assert_eq!(moved.task_id, Some(42));

        let in_review = build_tool_presentation(
            "board_move_task_status",
            &json!({"task_id": 42, "status": "in_review"}).to_string(),
            None,
            &[],
        );
        assert_eq!(in_review.status_label.as_deref(), Some("In review"));

        let commented = build_tool_presentation(
            "board_add_comment",
            &json!({"task_id": 42, "body": "All checks look good.\nSecond line"}).to_string(),
            None,
            &[],
        );
        assert_eq!(commented.kind, ManagerToolKind::BoardWrite);
        assert_eq!(commented.label, "Commented on #42");
        assert_eq!(commented.summary, "All checks look good.");
        assert_eq!(commented.task_id, Some(42));
    }

    #[test]
    fn uses_derived_subtask_key_from_board_tool_results() {
        let extracted = extract_result_fields(
            Some("board_create_task"),
            &json!({
                "id": 127,
                "key": "#125.1",
                "parent_task_id": 125,
                "title": "Build registration mechanism",
                "status": "recorded"
            })
            .to_string(),
        );
        assert_eq!(extracted.task_id, Some(127));
        assert_eq!(extracted.task_key.as_deref(), Some("#125.1"));

        let created = build_tool_presentation(
            "board_create_task",
            &json!({
                "parent_task_id": 125,
                "title": "Build registration mechanism"
            })
            .to_string(),
            extracted.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(created.label, "Created #125.1");
        assert_eq!(created.summary, "Build registration mechanism");
        assert_eq!(created.task_id, Some(127));

        let read = build_tool_presentation(
            "board_get_task",
            &json!({"task_id": 127}).to_string(),
            Some(&ToolResultEnrichment {
                task_id: Some(127),
                task_key: Some(String::from("#125.1")),
                ..ToolResultEnrichment::default()
            }),
            &[],
        );
        assert_eq!(read.label, "Read task #125.1");
        assert_eq!(read.summary, "Task #125.1");
    }

    #[test]
    fn tolerates_malformed_individual_fields_without_dropping_valid_fields() {
        let pres = build_tool_presentation(
            "board_create_task",
            &json!({
                "id": "not-an-int",
                "name": {"nested": true},
                "title": "Valid title",
                "status": "in_review",
                "quotes": ["real quote", 42, null]
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(pres.kind, ManagerToolKind::BoardWrite);
        assert_eq!(pres.summary, "Valid title");
        assert_eq!(pres.status_label.as_deref(), Some("In review"));
        assert_eq!(pres.quotes, vec!["real quote"]);

        let extracted = extract_result_fields(
            Some("board_create_task"),
            &json!({"id": "bad", "task_id": 99, "title": "Recovered", "status": "done"})
                .to_string(),
        );
        assert_eq!(extracted.task_id, Some(99));
        assert_eq!(extracted.title.as_deref(), Some("Recovered"));
        assert_eq!(extracted.status_label.as_deref(), Some("Done"));
    }

    #[test]
    fn unwraps_strict_acp_blocks_without_mangling_regular_json_arrays() {
        let raw_err =
            r#"[{"content":{"type":"text","text":"file does not exist"},"type":"content"}]"#;
        assert_eq!(unwrap_legacy_acp_text(raw_err), "file does not exist");

        let raw_res = r#"[{"content":{"type":"text","text":"{\"id\":42,\"status\":\"in_progress\",\"title\":\"Ship it\"}"},"type":"content"}]"#;
        let unwrapped = unwrap_legacy_acp_text(raw_res);
        let extracted = extract_result_fields(Some("board_create_task"), &unwrapped);
        assert_eq!(extracted.task_id, Some(42));
        assert_eq!(extracted.status_label.as_deref(), Some("In progress"));
        assert_eq!(extracted.title.as_deref(), Some("Ship it"));

        let regular_array = r#"[{"text":"a","id":1},{"id":2}]"#;
        assert_eq!(unwrap_legacy_acp_text(regular_array), regular_array);

        let typed_extra = r#"[{"type":"text","text":"a","id":1}]"#;
        assert_eq!(unwrap_legacy_acp_text(typed_extra), typed_extra);
    }

    #[test]
    fn formats_task_relation_create_and_delete_presentations() {
        let linked = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "beamshift",
                "ToolName": "board_create_task_relation",
                "Arguments": {
                    "from_task_id": 12,
                    "to_task_id": 15,
                    "kind": beamshift_core::board::TaskRelationKind::DependsOn.as_str()
                }
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(linked.kind, ManagerToolKind::BoardWrite);
        assert_eq!(linked.kind.category(), ManagerToolCategory::Milestone);
        assert_eq!(linked.label, "Linked #12 → #15");
        assert_eq!(linked.summary, "#12 depends on #15");
        assert_eq!(linked.task_id, Some(12));

        let subtask_relation_result = json!({
            "id": 4,
            "from_task_id": 45,
            "from_task_key": "#12.1",
            "to_task_id": 15,
            "to_task_key": "#15",
            "kind": beamshift_core::board::TaskRelationKind::DependsOn.as_str()
        })
        .to_string();

        let created_extracted =
            extract_result_fields(Some("board_create_task_relation"), &subtask_relation_result);
        let linked_subtask = build_tool_presentation(
            "board_create_task_relation",
            &json!({
                "from_task_id": 45,
                "to_task_id": 15,
                "kind": beamshift_core::board::TaskRelationKind::DependsOn.as_str()
            })
            .to_string(),
            created_extracted.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(linked_subtask.label, "Linked #12.1 → #15");
        assert_eq!(linked_subtask.summary, "#12.1 depends on #15");
        assert_eq!(linked_subtask.task_id, Some(45));

        let unlinked_pending = build_tool_presentation(
            "mcp__beamshift__board_delete_task_relation",
            &json!({ "relation_id": 4 }).to_string(),
            None,
            &[],
        );
        assert_eq!(unlinked_pending.kind, ManagerToolKind::BoardWrite);
        assert_eq!(
            unlinked_pending.kind.category(),
            ManagerToolCategory::Milestone
        );
        assert_eq!(unlinked_pending.label, "Unlink relation");
        assert_eq!(unlinked_pending.summary, "Removing relation 4");
        assert!(!unlinked_pending.label.contains('#'));
        assert!(!unlinked_pending.summary.contains('#'));
        assert_eq!(unlinked_pending.task_id, None);

        let deleted_extracted =
            extract_result_fields(Some("board_delete_task_relation"), &subtask_relation_result);
        let unlinked_subtask = build_tool_presentation(
            "mcp__beamshift__board_delete_task_relation",
            &json!({ "relation_id": 4 }).to_string(),
            deleted_extracted.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(unlinked_subtask.label, "Unlinked #12.1 → #15");
        assert_eq!(unlinked_subtask.summary, "#12.1 depends on #15");
        assert_eq!(unlinked_subtask.task_id, Some(45));
    }

    #[test]
    fn formats_snippet_add_and_delete_presentations() {
        let added = build_tool_presentation(
            "mcp__beamshift__board_add_snippet",
            &json!({
                "task_id": 182,
                "content": "Never paraphrase user quotes.\nKeep them exact.",
                "source": "User chat"
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(added.kind, ManagerToolKind::BoardWrite);
        assert_eq!(added.label, "Added quote to #182");
        assert_eq!(added.summary, "Never paraphrase user quotes.");
        assert_eq!(
            added.description.as_deref(),
            Some("Never paraphrase user quotes.\nKeep them exact.")
        );
        assert_eq!(added.task_id, Some(182));

        let removed_pending = build_tool_presentation(
            "mcp__beamshift__board_delete_snippet",
            &json!({ "snippet_id": 7 }).to_string(),
            None,
            &[],
        );
        assert_eq!(removed_pending.kind, ManagerToolKind::BoardWrite);
        assert_eq!(removed_pending.label, "Remove quote #7");
        assert_eq!(removed_pending.summary, "");
        assert_eq!(removed_pending.task_id, None);

        let deleted_result = json!({
            "id": 7,
            "task_id": 182,
            "content": "Never paraphrase user quotes.",
            "source": "User chat",
            "created_at": 1_700_000_000_000_i64
        })
        .to_string();
        let extracted = extract_result_fields(Some("board_delete_snippet"), &deleted_result);
        assert_eq!(extracted.task_id, Some(182));
        assert_eq!(
            extracted.description.as_deref(),
            Some("Never paraphrase user quotes.")
        );
        let removed_enriched = build_tool_presentation(
            "mcp__beamshift__board_delete_snippet",
            &json!({ "snippet_id": 7 }).to_string(),
            extracted.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(removed_enriched.label, "Removed quote from #182");
        assert_eq!(removed_enriched.task_id, Some(182));
    }

    #[test]
    fn formats_board_get_attachment_and_scopes_filename_extraction() {
        let pending = build_tool_presentation(
            "mcp__beamshift__board_get_attachment",
            &json!({ "attachment_id": "att-123" }).to_string(),
            None,
            &[],
        );
        assert_eq!(pending.kind, ManagerToolKind::BoardRead);
        assert_eq!(pending.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(pending.label, "Read board attachment");
        assert_eq!(pending.summary, "Board attachment");

        let attachment_result = json!({
            "id": "att-123",
            "filename": "screenshot.png",
            "media_type": "image/png",
            "size_bytes": 4096
        })
        .to_string();
        let extracted = extract_result_fields(Some("board_get_attachment"), &attachment_result);
        assert_eq!(extracted.title.as_deref(), Some("screenshot.png"));

        let enriched = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "beamshift",
                "ToolName": "board_get_attachment",
                "Arguments": { "attachment_id": "att-123" }
            })
            .to_string(),
            extracted.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(enriched.kind, ManagerToolKind::BoardRead);
        assert_eq!(enriched.label, "Read attachment screenshot.png");
        assert_eq!(enriched.summary, "Attachment screenshot.png");

        let unrelated = extract_result_fields(
            Some("custom_tool"),
            &json!({ "filename": "should-not-become-title.txt" }).to_string(),
        );
        assert_eq!(unrelated.title, None);

        let other_board_tool = extract_result_fields(
            Some("board_get_task"),
            &json!({ "id": 12, "filename": "ignored.png" }).to_string(),
        );
        assert_eq!(other_board_tool.title, None);
    }

    #[test]
    fn extracts_attach_draft_id_kind_and_path() {
        let design_result = json!({
            "id": 19,
            "task_id": 148,
            "kind": DraftKind::Design.as_str(),
            "title": "Chat draft card",
            "file_path": "drafts/card.html",
            "status": "waiting"
        })
        .to_string();
        let extracted_design = extract_result_fields(Some("board_attach_draft"), &design_result);
        assert_eq!(extracted_design.task_id, Some(148));
        assert_eq!(extracted_design.draft_id, Some(19));
        assert_eq!(extracted_design.draft_kind, Some(DraftKindWire::Design));
        assert_eq!(
            extracted_design.draft_path.as_deref(),
            Some("drafts/card.html")
        );

        let design_pres = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "beamshift",
                "ToolName": "board_attach_draft",
                "Arguments": {
                    "task_id": 148,
                    "kind": DraftKind::Design.as_str(),
                    "title": "Chat draft card",
                    "file_path": "drafts/card.html"
                }
            })
            .to_string(),
            extracted_design.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(design_pres.kind, ManagerToolKind::BoardWrite);
        assert_eq!(design_pres.task_id, Some(148));
        assert_eq!(design_pres.draft_id, Some(19));
        assert_eq!(design_pres.draft_kind, Some(DraftKindWire::Design));
        assert_eq!(design_pres.draft_path.as_deref(), Some("drafts/card.html"));

        let legacy_technical_input = json!({
            "task_id": 148,
            "kind": "technical",
            "title": "Storage architecture",
            "file_path": "specs/storage.html"
        })
        .to_string();
        let legacy_technical_pending =
            build_tool_presentation("board_attach_draft", &legacy_technical_input, None, &[]);
        assert_eq!(legacy_technical_pending.draft_id, None);
        assert_eq!(legacy_technical_pending.draft_kind, None);
        assert_eq!(
            legacy_technical_pending.draft_path.as_deref(),
            Some("specs/storage.html")
        );

        let extracted_legacy_technical = extract_result_fields(
            Some("board_attach_draft"),
            &json!({
                "id": 23,
                "task_id": 148,
                "kind": "technical",
                "title": "Storage architecture",
                "file_path": "specs/storage.html"
            })
            .to_string(),
        );
        assert_eq!(extracted_legacy_technical.draft_id, Some(23));
        assert_eq!(extracted_legacy_technical.draft_kind, None);
        assert_eq!(
            extracted_legacy_technical.draft_path.as_deref(),
            Some("specs/storage.html")
        );

        let legacy_technical_pres = build_tool_presentation(
            "board_attach_draft",
            &legacy_technical_input,
            extracted_legacy_technical.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(legacy_technical_pres.draft_id, Some(23));
        assert_eq!(legacy_technical_pres.draft_kind, None);
    }

    #[test]
    fn excludes_non_draft_tools_and_unknown_kinds_from_draft_fields() {
        let unknown_kind = extract_result_fields(
            Some("board_attach_draft"),
            &json!({
                "id": 24,
                "task_id": 148,
                "kind": "unexpected",
                "file_path": "drafts/other.html"
            })
            .to_string(),
        );
        assert_eq!(unknown_kind.draft_id, Some(24));
        assert_eq!(unknown_kind.draft_kind, None);
        assert_eq!(
            unknown_kind.draft_path.as_deref(),
            Some("drafts/other.html")
        );

        let created_task = extract_result_fields(
            Some("board_create_task"),
            &json!({
                "id": 396,
                "kind": DraftKind::Design.as_str(),
                "title": "Regular task",
                "status": "ready"
            })
            .to_string(),
        );
        assert_eq!(created_task.task_id, Some(396));
        assert_eq!(created_task.draft_id, None);
        assert_eq!(created_task.draft_kind, None);

        let created_task_pres = build_tool_presentation(
            "board_create_task",
            &json!({
                "title": "Regular task",
                "kind": DraftKind::Design.as_str()
            })
            .to_string(),
            created_task.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(created_task_pres.task_id, Some(396));
        assert_eq!(created_task_pres.draft_id, None);
        assert_eq!(created_task_pres.draft_kind, None);

        let relation = extract_result_fields(
            Some("board_create_task_relation"),
            &json!({
                "id": 55,
                "from_task_id": 1,
                "to_task_id": 2,
                "kind": "depends_on"
            })
            .to_string(),
        );
        assert_eq!(relation.draft_id, None);
        assert_eq!(relation.draft_kind, None);
    }

    #[test]
    fn classifies_schedule_mcp_tools_with_concise_labels_and_summaries() {
        let create = build_tool_presentation(
            "mcp__beamshift__schedule_create",
            &json!({
                "label": "Nightly triage",
                "prompt": "Review open tasks",
                "trigger": { "kind": "cron", "expr": "0 9 * * *" }
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(create.kind, ManagerToolKind::BoardWrite);
        assert_eq!(create.kind.category(), ManagerToolCategory::Milestone);
        assert_eq!(create.label, "Scheduled wake");
        assert_eq!(create.summary, "Nightly triage");

        let list = build_tool_presentation(
            "mcp__beamshift__schedule_list",
            &json!({ "status": "active" }).to_string(),
            None,
            &[],
        );
        assert_eq!(list.kind, ManagerToolKind::BoardRead);
        assert_eq!(list.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(list.label, "List schedules");
        assert_eq!(list.summary, "Schedules · active");

        let update = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "beamshift_beamshift",
                "ToolName": "schedule_update",
                "Arguments": {
                    "schedule_id": 7,
                    "status": "pause"
                }
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(update.kind, ManagerToolKind::BoardWrite);
        assert_eq!(update.label, "Updated schedule");

        let cancel = build_tool_presentation(
            "mcp__beamshift__schedule_cancel",
            &json!({ "schedule_id": 7 }).to_string(),
            None,
            &[],
        );
        assert_eq!(cancel.kind, ManagerToolKind::BoardWrite);
        assert_eq!(cancel.label, "Canceled schedule");
        assert_eq!(cancel.summary, "Schedule #7");
    }

    #[test]
    fn formats_board_overview_and_task_update_task_type_summaries() {
        let overview_type_only = build_tool_presentation(
            "board_get_overview",
            &json!({ "task_type": "bug" }).to_string(),
            None,
            &[],
        );
        assert_eq!(overview_type_only.kind, ManagerToolKind::BoardRead);
        assert_eq!(overview_type_only.label, "Check board overview");
        assert_eq!(overview_type_only.summary, "Board overview · Bug");

        let overview_status_and_type = build_tool_presentation(
            "board_get_overview",
            &json!({ "status": "in_progress", "task_type": "research" }).to_string(),
            None,
            &[],
        );
        assert_eq!(
            overview_status_and_type.summary,
            "Board overview · In progress · Research"
        );

        let overview_unknown_type = build_tool_presentation(
            "board_get_overview",
            &json!({ "task_type": "unknown_kind" }).to_string(),
            None,
            &[],
        );
        assert_eq!(overview_unknown_type.summary, "Board overview");

        let update_type_only = build_tool_presentation(
            "board_update_task",
            &json!({ "task_id": 42, "task_type": "chore" }).to_string(),
            None,
            &[],
        );
        assert_eq!(update_type_only.kind, ManagerToolKind::BoardWrite);
        assert_eq!(update_type_only.label, "Updated #42");
        assert_eq!(update_type_only.summary, "Type: Chore");

        let create_with_title_and_type = build_tool_presentation(
            "board_create_task",
            &json!({ "title": "Fix leak", "task_type": "bug" }).to_string(),
            None,
            &[],
        );
        assert_eq!(create_with_title_and_type.summary, "Fix leak");
    }

    #[test]
    fn recognizes_scoped_beamshift_mcp_server_names() {
        let scoped = "beamshift_scoped_0123456789abcdef";
        let prefixed = build_tool_presentation(
            &format!("mcp__{scoped}__board_get_task"),
            &json!({ "task_id": 42 }).to_string(),
            None,
            &[],
        );
        let baseline_prefixed = build_tool_presentation(
            "mcp__beamshift__board_get_task",
            &json!({ "task_id": 42 }).to_string(),
            None,
            &[],
        );
        assert_eq!(prefixed.kind, baseline_prefixed.kind);
        assert_eq!(prefixed.label, baseline_prefixed.label);
        assert_eq!(prefixed.summary, baseline_prefixed.summary);

        let wrapped = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": scoped,
                "ToolName": "board_get_task",
                "Arguments": { "task_id": 42 }
            })
            .to_string(),
            None,
            &[],
        );
        let baseline_wrapped = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "beamshift",
                "ToolName": "board_get_task",
                "Arguments": { "task_id": 42 }
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(wrapped.kind, baseline_wrapped.kind);
        assert_eq!(wrapped.label, baseline_wrapped.label);
        assert_eq!(wrapped.summary, baseline_wrapped.summary);
    }

    #[test]
    fn shell_control_tools_do_not_classify_as_command() {
        for (raw_name, input) in [
            ("KillShell", json!({ "shell_id": "sh-1" }).to_string()),
            ("kill_shell", json!({ "shell_id": "sh-1" }).to_string()),
            ("BashOutput", json!({ "bash_id": "sh-1" }).to_string()),
            ("bash_output", json!({ "bash_id": "sh-1" }).to_string()),
            (
                "manage_task",
                json!({ "Action": "status", "TaskId": "t-1" }).to_string(),
            ),
        ] {
            let pres = build_tool_presentation(raw_name, &input, None, &[]);
            assert_ne!(pres.kind, ManagerToolKind::Command, "tool {raw_name}");
            assert_eq!(pres.kind, ManagerToolKind::Other, "tool {raw_name}");
        }

        let bash = build_tool_presentation(
            "Bash",
            &json!({ "command": "cargo test" }).to_string(),
            None,
            &[],
        );
        assert_eq!(bash.kind, ManagerToolKind::Command);
    }

    #[test]
    fn formats_git_mcp_tools_with_git_labels_and_context_never_board_overview() {
        let status = build_tool_presentation(
            "mcp__beamshift__git_status",
            &json!({ "path": "crates/server" }).to_string(),
            None,
            &[],
        );
        assert_eq!(status.kind, ManagerToolKind::BoardRead);
        assert_eq!(status.label, "Git status (crates/server)");
        assert_eq!(status.summary, "Git status (crates/server)");

        let diff_staged = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "beamshift",
                "ToolName": "git_diff",
                "Arguments": { "staged": true, "path": "crates/server/src/lib.rs" }
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(
            diff_staged.label,
            "Git diff (staged, crates/server/src/lib.rs)"
        );
        assert_eq!(
            diff_staged.summary,
            "Git diff (staged, crates/server/src/lib.rs)"
        );

        let diff_ref = build_tool_presentation(
            "git_diff",
            &json!({ "base_ref": "HEAD~1..HEAD" }).to_string(),
            None,
            &[],
        );
        assert_eq!(diff_ref.label, "Git diff (HEAD~1..HEAD)");
        assert_eq!(diff_ref.summary, "Git diff (HEAD~1..HEAD)");

        let log = build_tool_presentation(
            "mcp__beamshift__git_log",
            &json!({ "rev": "main", "path": "src" }).to_string(),
            None,
            &[],
        );
        assert_eq!(log.label, "Git log (main, src)");
        assert_eq!(log.summary, "Git log (main, src)");

        let show = build_tool_presentation(
            "git_show",
            &json!({ "rev": "HEAD", "path": "src/lib.rs", "file_content": true }).to_string(),
            None,
            &[],
        );
        assert_eq!(show.label, "Git show (HEAD:src/lib.rs)");
        assert_eq!(show.summary, "Git show (HEAD:src/lib.rs)");

        for tool in ["git_status", "git_diff", "git_log", "git_show"] {
            let empty = build_tool_presentation(tool, "{}", None, &[]);
            assert_ne!(empty.label, "Board overview");
            assert_ne!(empty.summary, "Board overview");
        }
    }

    #[test]
    fn recognizes_run_prefixed_beamshift_mcp_tool_names_and_preserves_non_mcp_run_titles() {
        let create_result = json!({
            "id": 378,
            "key": "#378",
            "title": "Recognize AGY MCP names",
            "status": "ready"
        })
        .to_string();
        let create_canonical = resolve_effective_tool_name(
            "Run mcp_beamshift_board_create_task",
            &json!({ "title": "Recognize AGY MCP names", "status": "ready" }).to_string(),
        );
        assert_eq!(create_canonical, "board_create_task");
        let create_extracted = extract_result_fields(Some(&create_canonical), &create_result);
        assert_eq!(create_extracted.task_id, Some(378));
        assert_eq!(create_extracted.task_key.as_deref(), Some("#378"));

        let create_pres = build_tool_presentation(
            "Run mcp_beamshift_board_create_task",
            &json!({ "title": "Recognize AGY MCP names", "status": "ready" }).to_string(),
            create_extracted.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(create_pres.kind, ManagerToolKind::BoardWrite);
        assert_eq!(create_pres.kind.category(), ManagerToolCategory::Milestone);
        assert_eq!(create_pres.label, "Created #378");
        assert_eq!(create_pres.summary, "Recognize AGY MCP names");
        assert_eq!(create_pres.task_id, Some(378));
        assert_eq!(create_pres.status_label.as_deref(), Some("Ready"));

        let double_underscore_create = build_tool_presentation(
            "Run mcp__beamshift__board_create_task",
            &json!({ "title": "Subtask" }).to_string(),
            Some(&ToolResultEnrichment {
                task_id: Some(401),
                task_key: Some(String::from("#378.1")),
                ..ToolResultEnrichment::default()
            }),
            &[],
        );
        assert_eq!(double_underscore_create.kind, ManagerToolKind::BoardWrite);
        assert_eq!(double_underscore_create.label, "Created #378.1");
        assert_eq!(double_underscore_create.task_id, Some(401));

        let overview = build_tool_presentation(
            "Run mcp_beamshift_board_get_overview",
            &json!({ "status": "ready" }).to_string(),
            None,
            &[],
        );
        assert_eq!(overview.kind, ManagerToolKind::BoardRead);
        assert_eq!(overview.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(overview.label, "Check board overview");
        assert_eq!(overview.summary, "Board overview · Ready");

        let git_status = build_tool_presentation(
            "Run mcp_beamshift_git_status",
            &json!({ "path": "crates/server" }).to_string(),
            None,
            &[],
        );
        assert_eq!(git_status.kind, ManagerToolKind::BoardRead);
        assert_eq!(git_status.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(git_status.label, "Git status (crates/server)");
        assert_eq!(git_status.summary, "Git status (crates/server)");

        let scoped_git_status = build_tool_presentation(
            "Run mcp_beamshift_scoped_0123456789abcdef_git_status",
            "{}",
            None,
            &[],
        );
        assert_eq!(scoped_git_status.kind, ManagerToolKind::BoardRead);
        assert_eq!(scoped_git_status.label, "Git status");
        assert_eq!(scoped_git_status.summary, "Git status");

        let fs_list = build_tool_presentation(
            "Run mcp_beamshift_fs_list_dir",
            &json!({ "path": "crates/server" }).to_string(),
            None,
            &[],
        );
        assert_eq!(fs_list.kind, ManagerToolKind::Search);
        assert_eq!(fs_list.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(fs_list.label, "List crates/server");
        assert_eq!(fs_list.summary, "crates/server");

        let scoped_fs_list = build_tool_presentation(
            "Run mcp_beamshift_scoped_0123456789abcdef_fs_list_dir",
            "{}",
            None,
            &[],
        );
        assert_eq!(scoped_fs_list.kind, ManagerToolKind::Search);
        assert_eq!(scoped_fs_list.label, "List files");
        assert_eq!(scoped_fs_list.summary, ".");

        let fs_glob = build_tool_presentation(
            "mcp_beamshift_scoped_0123456789abcdef_fs_glob",
            &json!({ "pattern": "**/*.rs", "path": "crates/server" }).to_string(),
            None,
            &[],
        );
        assert_eq!(fs_glob.kind, ManagerToolKind::Search);
        assert_eq!(fs_glob.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(fs_glob.label, "Glob **/*.rs in crates/server");
        assert_eq!(fs_glob.summary, "**/*.rs in crates/server");

        let fs_grep = build_tool_presentation(
            "mcp__beamshift__fs_grep",
            &json!({ "pattern": "AgyPermissionPolicy", "path": "crates/harness-agy" }).to_string(),
            None,
            &[],
        );
        assert_eq!(fs_grep.kind, ManagerToolKind::Search);
        assert_eq!(fs_grep.kind.category(), ManagerToolCategory::Explore);
        assert_eq!(
            fs_grep.label,
            "Grep AgyPermissionPolicy in crates/harness-agy"
        );
        assert_eq!(fs_grep.summary, "AgyPermissionPolicy in crates/harness-agy");

        assert_eq!(
            canonical_tool_name("  run   mcp_beamshift_git_status  "),
            "git_status"
        );

        let non_mcp_run = build_tool_presentation("Run cargo test", "{}", None, &[]);
        assert_eq!(canonical_tool_name("Run cargo test"), "Run cargo test");
        assert_eq!(non_mcp_run.kind, ManagerToolKind::Other);
        assert_eq!(non_mcp_run.label, "Run cargo test");

        let foreign_mcp_run = build_tool_presentation(
            "Run mcp_github_board_create_task",
            &json!({ "title": "Spoofed" }).to_string(),
            None,
            &[],
        );
        assert_eq!(
            canonical_tool_name("Run mcp_github_board_create_task"),
            "Run mcp_github_board_create_task"
        );
        assert_eq!(foreign_mcp_run.kind, ManagerToolKind::Other);
    }

    #[test]
    fn extracts_nested_task_id_and_key_from_claim_tool_results() {
        let claim_result = json!({
            "claim": { "task_id": 127, "isolation_mode": "worktree" },
            "task": {
                "id": 127,
                "key": "#125.1",
                "title": "Claimed subtask",
                "status": "in_progress"
            }
        })
        .to_string();
        let claim_extracted = extract_result_fields(Some("board_claim_task"), &claim_result);
        assert_eq!(claim_extracted.task_id, Some(127));
        assert_eq!(claim_extracted.task_key.as_deref(), Some("#125.1"));
        assert_eq!(claim_extracted.title.as_deref(), Some("Claimed subtask"));
        assert_eq!(claim_extracted.status_label.as_deref(), Some("In progress"));
        let claim_pres = build_tool_presentation(
            "Run mcp_beamshift_board_claim_task",
            &json!({ "task_id": 127 }).to_string(),
            claim_extracted.to_enrichment().as_ref(),
            &[],
        );
        assert_eq!(claim_pres.kind, ManagerToolKind::BoardWrite);
        assert_eq!(claim_pres.label, "Claimed #125.1");
        assert_eq!(claim_pres.summary, "Claimed subtask");
        assert_eq!(claim_pres.task_id, Some(127));
    }

    #[test]
    fn formats_search_file_read_and_fallback_tools_without_raw_json_noise() {
        let glob_scoped = build_tool_presentation(
            "glob",
            &json!({ "pattern": "*.nix", "path": "/project/crates/" }).to_string(),
            None,
            &[],
        );
        assert_eq!(glob_scoped.kind, ManagerToolKind::Search);
        assert_eq!(glob_scoped.label, "Glob *.nix in crates");
        assert_eq!(glob_scoped.summary, "*.nix in crates");

        let glob_root = build_tool_presentation(
            "glob",
            &json!({ "pattern": "*.nix", "path": "/project" }).to_string(),
            None,
            &[],
        );
        assert_eq!(glob_root.label, "Glob *.nix");
        assert_eq!(glob_root.summary, "*.nix");

        let grep_search = build_tool_presentation(
            "grep_search",
            &json!({ "Query": "ErrorGroup", "SearchPath": "/project/crates/web" }).to_string(),
            None,
            &[],
        );
        assert_eq!(grep_search.kind, ManagerToolKind::Search);
        assert_eq!(grep_search.label, "Grep ErrorGroup in crates/web");
        assert_eq!(grep_search.summary, "ErrorGroup in crates/web");

        let list_dir = build_tool_presentation(
            "list_dir",
            &json!({ "DirectoryPath": "/project/src" }).to_string(),
            None,
            &[],
        );
        assert_eq!(list_dir.kind, ManagerToolKind::Search);
        assert_eq!(list_dir.label, "List src");
        assert_eq!(list_dir.summary, "src");

        let list_empty = build_tool_presentation("list_dir", "{}", None, &[]);
        assert_eq!(list_empty.label, "List files");
        assert_eq!(list_empty.summary, ".");

        let read_nested = build_tool_presentation(
            "read_file",
            &json!({ "Path": "/project/public/flake.nix" }).to_string(),
            None,
            &[],
        );
        assert_eq!(read_nested.label, "Read public/flake.nix");
        assert_eq!(read_nested.summary, "public/flake.nix");

        let with_tool_summary = build_tool_presentation(
            "custom_mcp_probe",
            &json!({ "toolSummary": "Inspect workspace state", "depth": 2 }).to_string(),
            None,
            &[],
        );
        assert_eq!(with_tool_summary.kind, ManagerToolKind::Other);
        assert_eq!(with_tool_summary.label, "Custom mcp probe");
        assert_eq!(with_tool_summary.summary, "Inspect workspace state");

        let raw_json_only = build_tool_presentation(
            "custom_mcp_probe",
            &json!({ "foo": 1, "bar": true }).to_string(),
            None,
            &[],
        );
        assert_eq!(raw_json_only.summary, "");

        let foreign_wrapped = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "github",
                "ToolName": "list_issues",
                "Arguments": { "toolSummary": "List open issues", "state": "open" }
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(foreign_wrapped.kind, ManagerToolKind::Other);
        assert_eq!(foreign_wrapped.label, "github · List issues");
        assert_eq!(foreign_wrapped.summary, "List open issues");

        let foreign_prefixed = build_tool_presentation(
            "mcp__github__list_issues",
            &json!({ "state": "open" }).to_string(),
            None,
            &[],
        );
        assert_eq!(foreign_prefixed.kind, ManagerToolKind::Other);
        assert_eq!(foreign_prefixed.label, "github · List issues");
        assert_eq!(foreign_prefixed.summary, "");
    }

    #[test]
    fn suppresses_partial_streamed_json_fragments_in_fallback_summaries() {
        for partial in [
            r#"{"toolSummary":"Insp"#,
            "{",
            "[",
            r#"{ "key": "val"#,
            r#"[{"a": 1"#,
            r#"["item"#,
        ] {
            let pres = build_tool_presentation("custom_mcp_probe", partial, None, &[]);
            assert_eq!(pres.kind, ManagerToolKind::Other);
            assert!(
                pres.summary.is_empty(),
                "expected empty summary for partial JSON {partial:?}, got {:?}",
                pres.summary
            );
            assert!(!pres.summary.contains('{'));
        }
    }

    #[test]
    fn isolates_foreign_mcp_wrapper_arguments_and_board_task_metadata() {
        let wrapped_inner_override = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "github",
                "ToolName": "describe_tool",
                "Arguments": {
                    "server_name": "spoofed",
                    "tool_name": "grep",
                    "toolSummary": "Inspect tool metadata"
                }
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(wrapped_inner_override.kind, ManagerToolKind::Other);
        assert_eq!(wrapped_inner_override.label, "github · Describe tool");
        assert_eq!(wrapped_inner_override.summary, "Inspect tool metadata");
        assert_eq!(wrapped_inner_override.task_id, None);

        let direct_with_tool_name = build_tool_presentation(
            "mcp__registry__describe_tool",
            &json!({ "tool_name": "grep" }).to_string(),
            None,
            &[],
        );
        assert_eq!(direct_with_tool_name.kind, ManagerToolKind::Other);
        assert_eq!(direct_with_tool_name.label, "registry · Describe tool");
        assert_eq!(direct_with_tool_name.task_id, None);

        let foreign_task_call = build_tool_presentation(
            "call_mcp_tool",
            &json!({
                "ServerName": "asana",
                "ToolName": "get_task",
                "Arguments": { "task_id": 42 }
            })
            .to_string(),
            None,
            &[],
        );
        assert_eq!(foreign_task_call.kind, ManagerToolKind::Other);
        assert_eq!(foreign_task_call.label, "asana · Get task");
        assert_eq!(foreign_task_call.task_id, None);

        let foreign_task_result = extract_result_fields(
            Some("call_mcp_tool"),
            &json!({ "task_id": 42, "title": "Asana ticket" }).to_string(),
        );
        assert_eq!(foreign_task_result.task_id, None);
    }

    #[test]
    fn board_read_labels_state_clear_action_verbs() {
        let cases = [
            (
                "board_get_task",
                json!({ "task_id": 12 }),
                "Read task #12",
                "Task #12",
            ),
            ("board_get_task", json!({}), "Read board task", "Board task"),
            (
                "board_get_overview",
                json!({}),
                "Check board overview",
                "Board overview",
            ),
            (
                "board_get_changes",
                json!({}),
                "Check board changes",
                "Board changes",
            ),
            (
                "board_list_drafts",
                json!({ "task_id": 12 }),
                "List board drafts · #12",
                "Board drafts · #12",
            ),
            (
                "board_get_draft",
                json!({ "title": "Spec" }),
                "Read draft Spec",
                "Draft Spec",
            ),
            (
                "board_get_draft",
                json!({}),
                "Read board draft",
                "Board draft",
            ),
            ("schedule_list", json!({}), "List schedules", "Schedules"),
            ("subagent_list", json!({}), "List subagents", "Subagents"),
            (
                "subagent_list_models",
                json!({}),
                "List subagent models",
                "Subagent models",
            ),
            (
                "subagent_get_result",
                json!({ "subagent_id": 5 }),
                "Read subagent #5 result",
                "Subagent #5 result",
            ),
            (
                "subagent_get_result",
                json!({}),
                "Read subagent result",
                "Subagent result",
            ),
            (
                "skill_load",
                json!({ "name": "writing-rust" }),
                "Load skill writing-rust",
                "Skill writing-rust",
            ),
            ("skill_load", json!({}), "Load skill", "Skill"),
        ];
        for (tool, input, expected_label, expected_summary) in cases {
            let pres = build_tool_presentation(tool, &input.to_string(), None, &[]);
            assert_eq!(pres.kind, ManagerToolKind::BoardRead, "tool {tool}");
            assert_eq!(pres.label, expected_label, "tool {tool}");
            assert_eq!(pres.summary, expected_summary, "tool {tool}");
        }
    }
}
