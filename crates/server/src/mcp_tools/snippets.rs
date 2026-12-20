// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use beamshift_core::subagent::SubagentStore;
use beamshift_core::task_snippet::{NewTaskSnippet, TaskSnippetId};
use beamshift_store::SqliteStore;
use serde_json::Value;

use super::types::{AddSnippetArgs, CallToolResult, DeleteSnippetArgs, SnippetOutput};
use super::{ToolCallError, encode_json_result, parse_args, require_permission, run_store};

pub(super) async fn handle_add_snippet(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardSnippetsWrite)?;
    let args: AddSnippetArgs = parse_args(arguments)?;
    let source = resolve_snippet_source(store, principal, args.source.as_deref()).await?;
    let input = NewTaskSnippet::new(args.content, &source).map_err(ToolCallError::Snippet)?;
    let task_id = TaskId::new(args.task_id);
    let guard = principal.snippet_write_guard();
    let store = Arc::clone(store);
    let created =
        run_store(move || store.create_task_snippet(task_id, &input, Some(&guard))).await?;

    encode_json_result(&SnippetOutput::from(&created))
}

pub(super) async fn handle_delete_snippet(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardSnippetsWrite)?;
    let args: DeleteSnippetArgs = parse_args(arguments)?;
    let snippet_id = TaskSnippetId::new(args.snippet_id);
    let guard = principal.snippet_write_guard();
    let store = Arc::clone(store);
    let deleted = run_store(move || store.delete_task_snippet(snippet_id, Some(&guard))).await?;
    let Some(removed) = deleted else {
        return Err(ToolCallError::SnippetNotFound);
    };

    encode_json_result(&SnippetOutput::from(&removed))
}

async fn resolve_snippet_source(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    requested: Option<&str>,
) -> Result<String, ToolCallError> {
    if let Some(trimmed) = requested.map(str::trim).filter(|value| !value.is_empty()) {
        return Ok(trimmed.to_owned());
    }
    match &principal.sub {
        McpSubject::ManagerConversation(conv_id) => Ok(format!("PM chat #{}", conv_id.as_i64())),
        McpSubject::Subagent(subagent_id) => {
            let subagent_id = *subagent_id;
            let project_id = principal.project_id.clone();
            let store = Arc::clone(store);
            let run = run_store(move || store.get_subagent(subagent_id)).await?;
            Ok(run
                .filter(|run| run.project_id == project_id)
                .map_or_else(String::new, |run| {
                    format!("PM chat #{}", run.parent_conversation_id.as_i64())
                }))
        }
        McpSubject::Tab(_) | McpSubject::Vm(_) | McpSubject::CodingConversation(_) => {
            Ok(String::new())
        }
    }
}
