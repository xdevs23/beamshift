// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::wire_items::{
    CodexCollabAgentState, CodexDynamicToolOutputItem, CodexFileChange, CodexItemStatus,
    CodexMcpToolError, CodexMcpToolResult, CodexThreadItem,
};

#[derive(Serialize)]
struct CommandToolInput<'a> {
    command: &'a str,
    #[serde(skip_serializing_if = "str::is_empty")]
    cwd: &'a str,
}

#[derive(Serialize)]
struct FileChangeToolInput<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    path: Option<&'a str>,
    changes: &'a [CodexFileChange],
}

#[derive(Serialize)]
struct WebSearchToolInput<'a> {
    query: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    action: Option<&'a Value>,
}

#[derive(Serialize)]
struct PathToolInput<'a> {
    path: &'a str,
}

#[derive(Serialize)]
struct CollabAgentToolInput<'a> {
    tool: &'a str,
    #[serde(skip_serializing_if = "Option::is_none")]
    prompt: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    model: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning_effort: Option<&'a str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    receiver_thread_ids: &'a Vec<String>,
}

#[derive(Serialize)]
struct ImageGenerationToolInput<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    revised_prompt: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    saved_path: Option<&'a str>,
}

pub(crate) fn describe_tool_call(item: &CodexThreadItem) -> Option<(String, String, String)> {
    match item {
        CodexThreadItem::CommandExecution {
            id, command, cwd, ..
        } => Some((
            id.clone(),
            "run_command".to_owned(),
            encode_json_or_empty(&CommandToolInput { command, cwd }),
        )),
        CodexThreadItem::FileChange { id, changes, .. } => Some(describe_file_change(id, changes)),
        CodexThreadItem::McpToolCall {
            id,
            server,
            tool,
            arguments,
            ..
        } => Some(describe_mcp_tool(id, server, tool, arguments)),
        CodexThreadItem::WebSearch {
            id, query, action, ..
        } => Some((
            id.clone(),
            "web_search".to_owned(),
            encode_json_or_empty(&WebSearchToolInput {
                query,
                action: action.as_ref(),
            }),
        )),
        CodexThreadItem::DynamicToolCall {
            id,
            tool,
            namespace,
            arguments,
            ..
        } => Some(describe_dynamic_tool(
            id,
            tool,
            namespace.as_deref(),
            arguments,
        )),
        CodexThreadItem::ImageView { id, path } => Some((
            id.clone(),
            "view_file".to_owned(),
            encode_json_or_empty(&PathToolInput { path }),
        )),
        CodexThreadItem::CollabAgentToolCall {
            id,
            tool,
            prompt,
            model,
            reasoning_effort,
            receiver_thread_ids,
            ..
        } => Some((
            id.clone(),
            "collab_agent".to_owned(),
            encode_json_or_empty(&CollabAgentToolInput {
                tool,
                prompt: prompt.as_deref(),
                model: model.as_deref(),
                reasoning_effort: reasoning_effort.as_deref(),
                receiver_thread_ids,
            }),
        )),
        CodexThreadItem::ImageGeneration {
            id,
            revised_prompt,
            saved_path,
            ..
        } => Some((
            id.clone(),
            "image_generation".to_owned(),
            encode_json_or_empty(&ImageGenerationToolInput {
                revised_prompt: revised_prompt.as_deref(),
                saved_path: saved_path.as_deref(),
            }),
        )),
        CodexThreadItem::AgentMessage { .. }
        | CodexThreadItem::Reasoning { .. }
        | CodexThreadItem::ContextCompaction { .. }
        | CodexThreadItem::EnteredReviewMode { .. }
        | CodexThreadItem::ExitedReviewMode { .. }
        | CodexThreadItem::Other => None,
    }
}

fn describe_file_change(id: &str, changes: &[CodexFileChange]) -> (String, String, String) {
    let primary_path = changes
        .first()
        .map(|entry| entry.path.as_str())
        .filter(|path| !path.is_empty());
    let name = if changes.len() > 1 {
        "multi_edit"
    } else {
        "edit_file"
    };
    (
        id.to_owned(),
        name.to_owned(),
        encode_json_or_empty(&FileChangeToolInput {
            path: primary_path,
            changes,
        }),
    )
}

fn describe_mcp_tool(
    id: &str,
    server: &str,
    tool: &str,
    arguments: &Value,
) -> (String, String, String) {
    let name = if server.trim().is_empty() {
        tool.to_owned()
    } else {
        format!("mcp__{server}__{tool}")
    };
    (id.to_owned(), name, encode_arguments(arguments))
}

fn describe_dynamic_tool(
    id: &str,
    tool: &str,
    namespace: Option<&str>,
    arguments: &Value,
) -> (String, String, String) {
    let name = match namespace.filter(|ns| !ns.trim().is_empty()) {
        Some(ns) => format!("{ns}.{tool}"),
        None => tool.to_owned(),
    };
    (id.to_owned(), name, encode_arguments(arguments))
}

fn encode_arguments(arguments: &Value) -> String {
    if arguments.is_null() {
        "{}".to_owned()
    } else {
        encode_json_or_empty(arguments)
    }
}

pub(crate) fn extract_tool_outcome(item: &CodexThreadItem) -> Result<String, String> {
    match item {
        CodexThreadItem::CommandExecution {
            status,
            aggregated_output,
            exit_code,
            ..
        } => extract_command_outcome(*status, aggregated_output.as_deref(), *exit_code),
        CodexThreadItem::FileChange {
            changes, status, ..
        } => extract_file_change_outcome(*status, changes),
        CodexThreadItem::McpToolCall {
            status,
            result,
            error,
            ..
        } => extract_mcp_outcome(*status, result.as_ref(), error.as_ref()),
        CodexThreadItem::WebSearch {
            query,
            action,
            results,
            ..
        } => match results {
            Some(items) if !items.is_empty() => Ok(encode_json_or_empty(items)),
            _ => Ok(extract_codex_web_search_action_output(
                action.as_ref(),
                query,
            )),
        },
        CodexThreadItem::DynamicToolCall {
            status,
            content_items,
            success,
            ..
        } => {
            let output = format_dynamic_tool_output(content_items.as_deref());
            if *status == CodexItemStatus::Failed || *success == Some(false) {
                if output.trim().is_empty() {
                    Err("Dynamic tool call failed.".to_owned())
                } else {
                    Err(output)
                }
            } else {
                Ok(output)
            }
        }
        CodexThreadItem::ImageView { path, .. } => Ok(path.clone()),
        CodexThreadItem::CollabAgentToolCall {
            status,
            agents_states,
            ..
        } => extract_collab_outcome(*status, agents_states),
        CodexThreadItem::ImageGeneration {
            status,
            result,
            saved_path,
            failure,
            ..
        } => {
            if failure.is_some() || *status == CodexItemStatus::Failed {
                let message = failure
                    .as_ref()
                    .map(encode_json_or_empty)
                    .filter(|text| !text.is_empty() && text != "{}")
                    .unwrap_or_else(|| "Image generation failed.".to_owned());
                Err(message)
            } else {
                Ok(saved_path.clone().unwrap_or_else(|| result.clone()))
            }
        }
        CodexThreadItem::AgentMessage { .. }
        | CodexThreadItem::Reasoning { .. }
        | CodexThreadItem::ContextCompaction { .. }
        | CodexThreadItem::EnteredReviewMode { .. }
        | CodexThreadItem::ExitedReviewMode { .. }
        | CodexThreadItem::Other => Ok(String::new()),
    }
}

fn extract_command_outcome(
    status: CodexItemStatus,
    aggregated_output: Option<&str>,
    exit_code: Option<i32>,
) -> Result<String, String> {
    let output = aggregated_output.unwrap_or_default().to_owned();
    let failed = matches!(status, CodexItemStatus::Failed | CodexItemStatus::Declined)
        || exit_code.is_some_and(|code| code != 0);
    if failed {
        if !output.trim().is_empty() {
            Err(output)
        } else if status == CodexItemStatus::Declined {
            Err("Command execution was declined.".to_owned())
        } else if let Some(code) = exit_code {
            Err(format!("Command exited with status {code}."))
        } else {
            Err("Command execution failed.".to_owned())
        }
    } else {
        Ok(output)
    }
}

fn extract_file_change_outcome(
    status: CodexItemStatus,
    changes: &[CodexFileChange],
) -> Result<String, String> {
    match status {
        CodexItemStatus::Declined => Err("File change was declined.".to_owned()),
        CodexItemStatus::Failed => Err("File change failed.".to_owned()),
        CodexItemStatus::InProgress
        | CodexItemStatus::Completed
        | CodexItemStatus::Interrupted
        | CodexItemStatus::Unknown => {
            let paths: Vec<&str> = changes
                .iter()
                .map(|entry| entry.path.as_str())
                .filter(|path| !path.is_empty())
                .collect();
            Ok(paths.join("\n"))
        }
    }
}

#[derive(Deserialize)]
struct McpContentBlock {
    #[serde(default)]
    text: Option<String>,
}

fn extract_mcp_outcome(
    status: CodexItemStatus,
    result: Option<&CodexMcpToolResult>,
    error: Option<&CodexMcpToolError>,
) -> Result<String, String> {
    if status == CodexItemStatus::Failed || error.is_some() {
        let message = error
            .map(|err| err.message.trim())
            .filter(|msg| !msg.is_empty())
            .unwrap_or("MCP tool call failed.");
        return Err(message.to_owned());
    }
    let Some(res) = result else {
        return Ok(String::new());
    };
    let mut parts = Vec::new();
    for item in &res.content {
        if let Ok(block) = serde_json::from_value::<McpContentBlock>(item.clone())
            && let Some(text) = block.text
            && !text.is_empty()
        {
            parts.push(text);
            continue;
        }
        parts.push(encode_json_or_empty(item));
    }
    if parts.is_empty()
        && let Some(structured) = res.structured_content.as_ref()
        && !structured.is_null()
    {
        return Ok(encode_json_or_empty(structured));
    }
    Ok(parts.join("\n"))
}

fn format_dynamic_tool_output(items: Option<&[CodexDynamicToolOutputItem]>) -> String {
    let Some(items) = items else {
        return String::new();
    };
    let mut parts = Vec::new();
    for item in items {
        match item {
            CodexDynamicToolOutputItem::InputText { text } if !text.is_empty() => {
                parts.push(text.clone());
            }
            CodexDynamicToolOutputItem::InputImage { image_url } if !image_url.is_empty() => {
                parts.push(image_url.clone());
            }
            CodexDynamicToolOutputItem::InputAudio { audio_url } if !audio_url.is_empty() => {
                parts.push(audio_url.clone());
            }
            CodexDynamicToolOutputItem::InputText { .. }
            | CodexDynamicToolOutputItem::InputImage { .. }
            | CodexDynamicToolOutputItem::InputAudio { .. }
            | CodexDynamicToolOutputItem::Other => {}
        }
    }
    parts.join("\n")
}

fn extract_collab_outcome(
    status: CodexItemStatus,
    agents_states: &BTreeMap<String, CodexCollabAgentState>,
) -> Result<String, String> {
    let encoded = if agents_states.is_empty() {
        String::new()
    } else {
        encode_json_or_empty(agents_states)
    };
    match status {
        CodexItemStatus::Failed => Err(if encoded.is_empty() {
            "Collab agent tool call failed.".to_owned()
        } else {
            encoded
        }),
        CodexItemStatus::Interrupted => Err(if encoded.is_empty() {
            "Collab agent tool call interrupted.".to_owned()
        } else {
            encoded
        }),
        CodexItemStatus::InProgress
        | CodexItemStatus::Completed
        | CodexItemStatus::Declined
        | CodexItemStatus::Unknown => Ok(encoded),
    }
}

fn encode_json_or_empty<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).unwrap_or_else(|_| "{}".to_owned())
}

#[derive(Deserialize)]
struct CodexWebSearchAction {
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
}

#[derive(Serialize)]
struct CodexWebSearchFallbackItem<'a> {
    title: &'a str,
    url: &'a str,
}

fn extract_codex_web_search_action_output(action: Option<&Value>, query: &str) -> String {
    if let Some(raw_action) = action
        && let Ok(parsed) = serde_json::from_value::<CodexWebSearchAction>(raw_action.clone())
        && let Some(url) = parsed
            .url
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
    {
        let title = parsed
            .title
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .or_else(|| {
                let q = query.trim();
                (!q.is_empty()).then_some(q)
            })
            .unwrap_or(url);
        return encode_json_or_empty(&[CodexWebSearchFallbackItem { title, url }]);
    }
    String::new()
}
