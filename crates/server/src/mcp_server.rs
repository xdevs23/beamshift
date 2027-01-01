// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::body::Bytes;
use axum::extract::State;
use axum::http::header::{ALLOW, AUTHORIZATION, WWW_AUTHENTICATE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::mcp_tools::{self, McpToolContext, ToolDefinition, ToolInvocation};
use crate::routes::ServerContext;
use crate::task_claims::ClaimRuntime;

const JSONRPC_VERSION: &str = "2.0";
const PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

const BOARD_WORKFLOW_INSTRUCTIONS: &str = "\
Beamshift Board Workflow Guide

Statuses: recorded, ready, in_progress, in_review, done. Task types: bug, feature, todo (default), chore, research (independent per task and subtask).

Subtask & parent status derivation:
- Every task payload returns its effective `status`, its backing `stored_status`, and `paused_by_parent`.
- Top-level tasks derive `status` from `stored_status` (`null` derives to `recorded`, e.g. after promoting an untouched subtask); a stored-`ready` parent automatically displays as `in_progress` once any subtask has work (`stored_status != null`).
- Subtasks start with `stored_status: null` (inheriting from their parent) and never store `recorded` or `ready`.
- While a parent is `recorded`, every subtask has effective `status: recorded`; any prior `stored_status` (`in_progress`, `in_review`, `done`) is preserved untouched with `paused_by_parent: true`.
- While a parent is `ready` or `in_progress`, subtasks with `stored_status: null` have effective `status: ready`; subtasks with stored work resume their stored status.

Transition rules:
- Create subtasks under parents in `recorded`, `ready`, or `in_progress` (omit `status` and `track` so they inherit from the parent). Subtasks inherit their parent's `track`; change the parent task's `track` instead.
- Subtasks can change status (`ready`, `in_progress`, `in_review`, or `done` where permitted) while their parent task is `ready` or `in_progress`. Moving a subtask back to `ready` clears `stored_status` to `null`.
- Moving a task out of `recorded` (promoting to `ready`) is user-only and not permitted via MCP. Never set a subtask directly to `recorded`; only the Project Manager (from `ready` or `in_progress`) or the user shelves a parent task.
- A parent task cannot move to `in_review` or `done` until every subtask is `done`, and cannot move back to `ready` while any subtask has stored work (`stored_status != null`).

Manual task claiming & isolation:
- Use `board_claim_task` before working on a manual-track task (defaults to isolated `worktree` on Git-backed projects using the session worktree when `path` is omitted; use `in_tree` only when explicitly targeting the primary checkout, or `read_only` for inspection), and `board_release_claim` when stepping away. Only one active claim per task, no overlapping working trees, and either a parent or its subtasks may be claimed.
- Take over a claim (`force_takeover: true` or `board_force_unclaim_task`) only when the holder's session is stopped. Check `revocations` in `board_get_changes`/`board_get_task`; if forcibly evicted, stop working unless you re-claim.

Role permissions:
- Top-level tasks move between `ready`, `in_progress`, and `in_review` via MCP; Project Manager may also shelve top-level `ready` or `in_progress` tasks back to `recorded`. Moving out of `recorded` (promoting to `ready`), shelving `in_review` or `done` tasks, and marking top-level tasks `done` are user-only and not permitted via MCP.
- Subtasks can be marked `done` (or reopened while their parent is `ready` or `in_progress`) by the Project Manager, manual sessions, and the user, so completed parents can move to `in_review`. Orchestrated agents move subtasks up to `in_review`.
- Project Manager only: use `board_add_snippet` and `board_delete_snippet` to attach or remove verbatim user quotes on tasks.

Change polling & drafts:
- Use `board_get_changes` with `after_cursor` (from `board_get_overview.latest_cursor` or a prior `next_cursor`) to poll updates (`status`: `bootstrap`, `up_to_date`, `changes_available`, `filtered_empty`) and claim revocations.
- Use `board_list_drafts` and `board_get_draft` (`offset_bytes`/`max_bytes` paginate text drafts; HTML design drafts return rendered PNG images with optional `layout`, `theme`, and declared `state`) to inspect task or milestone drafts.";

const JSONRPC_PARSE_ERROR: i32 = -32700;
const JSONRPC_INVALID_REQUEST: i32 = -32600;
const JSONRPC_METHOD_NOT_FOUND: i32 = -32601;
const JSONRPC_INVALID_PARAMS: i32 = -32602;

#[derive(Deserialize)]
struct JsonRpcRequest {
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Serialize)]
struct JsonRpcSuccess<T: Serialize> {
    jsonrpc: &'static str,
    id: Value,
    result: T,
}

#[derive(Serialize)]
struct JsonRpcErrorBody {
    code: i32,
    message: String,
}

#[derive(Serialize)]
struct JsonRpcFailure {
    jsonrpc: &'static str,
    id: Value,
    error: JsonRpcErrorBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    protocol_version: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InitializeResult {
    protocol_version: &'static str,
    capabilities: ServerCapabilities,
    server_info: ServerInfo,
    instructions: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerCapabilities {
    tools: ToolsCapability,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ToolsCapability {
    list_changed: bool,
}

#[derive(Serialize)]
struct ServerInfo {
    name: &'static str,
    version: &'static str,
}

#[derive(Serialize)]
struct EmptyResult {}

#[derive(Serialize)]
struct ToolsListResult {
    tools: Vec<ToolDefinition>,
}

#[derive(Deserialize)]
struct CallToolParams {
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

pub async fn method_not_allowed() -> Response {
    (
        StatusCode::METHOD_NOT_ALLOWED,
        [(ALLOW, HeaderValue::from_static("POST"))],
    )
        .into_response()
}

pub async fn handle_post(
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    body: Bytes,
) -> Response {
    let Some(token) = extract_bearer_token(&headers) else {
        return unauthorized();
    };
    let Ok(principal) = context.mcp_auth.authenticate_live(token).await else {
        return unauthorized();
    };

    let Ok(raw_value) = serde_json::from_slice::<Value>(&body) else {
        return rpc_error(Value::Null, JSONRPC_PARSE_ERROR, "Parse error");
    };
    let Some(object) = raw_value.as_object() else {
        return rpc_error(Value::Null, JSONRPC_INVALID_REQUEST, "Invalid Request");
    };
    let raw_id = object.get("id").cloned();
    if let Some(ref candidate) = raw_id
        && !is_valid_rpc_id(candidate)
    {
        return rpc_error(Value::Null, JSONRPC_INVALID_REQUEST, "Invalid Request");
    }
    let error_id = raw_id.unwrap_or(Value::Null);
    let Ok(request) = serde_json::from_value::<JsonRpcRequest>(raw_value) else {
        return rpc_error(error_id, JSONRPC_INVALID_REQUEST, "Invalid Request");
    };
    if request.jsonrpc != JSONRPC_VERSION || request.method.is_empty() {
        return rpc_error(error_id, JSONRPC_INVALID_REQUEST, "Invalid Request");
    }

    let Some(id) = request.id else {
        return StatusCode::ACCEPTED.into_response();
    };

    match request.method.as_str() {
        "initialize" => {
            let Some(raw_params) = request.params else {
                return rpc_error(id, JSONRPC_INVALID_PARAMS, "Missing initialize params");
            };
            let Ok(params) = serde_json::from_value::<InitializeParams>(raw_params) else {
                return rpc_error(id, JSONRPC_INVALID_PARAMS, "Invalid initialize params");
            };
            let requested = params.protocol_version.trim();
            if requested.is_empty() {
                return rpc_error(id, JSONRPC_INVALID_PARAMS, "Missing protocolVersion");
            }
            let protocol_version = negotiate_protocol_version(requested);
            rpc_ok(
                id,
                InitializeResult {
                    protocol_version,
                    capabilities: ServerCapabilities {
                        tools: ToolsCapability {
                            list_changed: false,
                        },
                    },
                    server_info: ServerInfo {
                        name: "beamshift",
                        version: env!("CARGO_PKG_VERSION"),
                    },
                    instructions: BOARD_WORKFLOW_INSTRUCTIONS,
                },
            )
        }
        "ping" => rpc_ok(id, EmptyResult {}),
        "tools/list" => rpc_ok(
            id,
            ToolsListResult {
                tools: mcp_tools::list_tools(&principal),
            },
        ),
        "tools/call" => {
            let Some(raw_params) = request.params else {
                return rpc_error(id, JSONRPC_INVALID_PARAMS, "Missing tools/call params");
            };
            let Ok(params) = serde_json::from_value::<CallToolParams>(raw_params) else {
                return rpc_error(id, JSONRPC_INVALID_PARAMS, "Invalid tools/call params");
            };
            let tool_ctx = McpToolContext {
                store: &context.store,
                data_dir: &context.data_dir,
                bus: &context.bus,
                schedule_notify: &context.schedule_notify,
                subagents: &context.subagents,
                claim_runtime: ClaimRuntime::from_context(&context),
                draft_renderer: Arc::clone(&context.draft_renderer),
            };
            match mcp_tools::call_tool(&tool_ctx, &principal, &params.name, params.arguments).await
            {
                ToolInvocation::Result(result) => rpc_ok(id, result),
                ToolInvocation::UnknownTool(name) => {
                    rpc_error(id, JSONRPC_INVALID_PARAMS, format!("Unknown tool: {name}"))
                }
            }
        }
        other => rpc_error(
            id,
            JSONRPC_METHOD_NOT_FOUND,
            format!("Method not found: {other}"),
        ),
    }
}

pub(crate) fn unauthorized() -> Response {
    (
        StatusCode::UNAUTHORIZED,
        [(
            WWW_AUTHENTICATE,
            HeaderValue::from_static("Bearer realm=\"beamshift\""),
        )],
    )
        .into_response()
}

fn is_valid_rpc_id(value: &Value) -> bool {
    match value {
        Value::String(_) => true,
        Value::Number(number) => number.is_i64() || number.is_u64(),
        _ => false,
    }
}

fn negotiate_protocol_version(requested: &str) -> &'static str {
    PROTOCOL_VERSIONS
        .iter()
        .copied()
        .find(|&supported| supported == requested)
        .unwrap_or(DEFAULT_PROTOCOL_VERSION)
}

pub(crate) fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    let raw = headers.get(AUTHORIZATION)?.to_str().ok()?;
    let (scheme, rest) = raw.split_once(' ')?;
    if !scheme.eq_ignore_ascii_case("bearer") {
        return None;
    }
    let token = rest.trim_start_matches(' ');
    (!token.is_empty()).then_some(token)
}

fn rpc_ok<T: Serialize>(id: Value, result: T) -> Response {
    (
        StatusCode::OK,
        Json(JsonRpcSuccess {
            jsonrpc: JSONRPC_VERSION,
            id,
            result,
        }),
    )
        .into_response()
}

fn rpc_error(id: Value, code: i32, message: impl Into<String>) -> Response {
    (
        StatusCode::OK,
        Json(JsonRpcFailure {
            jsonrpc: JSONRPC_VERSION,
            id,
            error: JsonRpcErrorBody {
                code,
                message: message.into(),
            },
        }),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use std::error::Error;

    use serde::Deserialize;

    use super::{
        BOARD_WORKFLOW_INSTRUCTIONS, DEFAULT_PROTOCOL_VERSION, InitializeResult,
        ServerCapabilities, ServerInfo, ToolsCapability,
    };

    #[derive(Deserialize)]
    #[serde(rename_all = "camelCase")]
    struct DecodedInitialize {
        protocol_version: String,
        instructions: String,
    }

    #[test]
    fn initialize_result_includes_concise_board_workflow_instructions() -> Result<(), Box<dyn Error>>
    {
        let payload = InitializeResult {
            protocol_version: DEFAULT_PROTOCOL_VERSION,
            capabilities: ServerCapabilities {
                tools: ToolsCapability {
                    list_changed: false,
                },
            },
            server_info: ServerInfo {
                name: "beamshift",
                version: env!("CARGO_PKG_VERSION"),
            },
            instructions: BOARD_WORKFLOW_INSTRUCTIONS,
        };
        let encoded = serde_json::to_string(&payload)?;
        let decoded: DecodedInitialize = serde_json::from_str(&encoded)?;
        assert_eq!(decoded.protocol_version, DEFAULT_PROTOCOL_VERSION);
        assert!(decoded.instructions.contains("stored_status"));
        assert!(decoded.instructions.contains("paused_by_parent"));
        assert!(decoded.instructions.contains("Project Manager"));
        assert!(decoded.instructions.contains("in_progress"));
        let (transition_section, role_section) = decoded
            .instructions
            .split_once("Role permissions:")
            .ok_or("missing Role permissions section")?;
        assert!(transition_section.contains("out of `recorded` (promoting to `ready`)"));
        assert!(transition_section.contains("Never set a subtask directly to `recorded`"));
        assert!(transition_section.contains("user-only and not permitted via MCP"));
        assert!(role_section.contains("out of `recorded` (promoting to `ready`)"));
        assert!(role_section.contains(
            "Project Manager may also shelve top-level `ready` or `in_progress` tasks back to `recorded`"
        ));
        assert!(role_section.contains("shelving `in_review` or `done` tasks"));
        assert!(role_section.contains("user-only and not permitted via MCP"));
        assert!(decoded.instructions.contains("board_list_drafts"));
        assert!(decoded.instructions.contains("board_get_draft"));
        assert!(decoded.instructions.contains("board_add_snippet"));
        assert!(decoded.instructions.contains("board_delete_snippet"));
        let line_count = decoded.instructions.lines().count();
        assert!((15..=30).contains(&line_count));
        Ok(())
    }
}
