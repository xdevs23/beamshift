// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod tools;

use std::error::Error;

use beamshift_core::goal::GoalStore;
use beamshift_core::idea::IdeaStore;
use beamshift_core::project::ProjectStore;
use serde::Deserialize;
use serde_json::{Value, json};

pub const MCP_PROTOCOL_VERSION: &str = "2025-03-26";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ProjectScope {
    pub project_id: Option<String>,
    pub path: Option<String>,
    pub header: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum McpOutcome {
    Json(Value),
    Accepted,
}

#[derive(Debug, Deserialize)]
struct RpcRequest {
    #[serde(default)]
    jsonrpc: String,
    #[serde(default)]
    id: Option<Value>,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Debug, Deserialize)]
struct ToolCallParams {
    name: String,
    #[serde(default)]
    arguments: Value,
}

/// Processes a single MCP JSON-RPC 2.0 message against the backing Beamshift store.
pub fn handle_json_request<S, E>(store: &S, scope: &ProjectScope, raw_body: &str) -> McpOutcome
where
    E: Error + Send + Sync + 'static,
    S: ProjectStore<Error = E> + GoalStore<Error = E> + IdeaStore<Error = E>,
{
    let request: RpcRequest = match serde_json::from_str(raw_body) {
        Ok(req) => req,
        Err(err) => {
            return McpOutcome::Json(rpc_error(
                &Value::Null,
                -32700,
                &format!("Parse error: {err}"),
            ));
        }
    };

    if request.jsonrpc != "2.0" {
        return McpOutcome::Json(rpc_error(
            request.id.as_ref().unwrap_or(&Value::Null),
            -32600,
            "Invalid Request: jsonrpc must be \"2.0\".",
        ));
    }

    let Some(id) = request.id else {
        return McpOutcome::Accepted;
    };

    if request.method.starts_with("notifications/") {
        return McpOutcome::Accepted;
    }

    let response = match request.method.as_str() {
        "initialize" => rpc_result(
            &id,
            &json!({
                "protocolVersion": MCP_PROTOCOL_VERSION,
                "capabilities": {
                    "tools": {}
                },
                "serverInfo": {
                    "name": "beamshift",
                    "version": env!("CARGO_PKG_VERSION"),
                }
            }),
        ),
        "ping" => rpc_result(&id, &json!({})),
        "tools/list" => rpc_result(&id, &json!({ "tools": tools::tool_definitions() })),
        "tools/call" => handle_tool_call(store, scope, &id, request.params),
        unknown => rpc_error(&id, -32601, &format!("Method not found: {unknown}")),
    };

    McpOutcome::Json(response)
}

fn handle_tool_call<S, E>(store: &S, scope: &ProjectScope, id: &Value, params: Value) -> Value
where
    E: Error + Send + Sync + 'static,
    S: ProjectStore<Error = E> + GoalStore<Error = E> + IdeaStore<Error = E>,
{
    let call: ToolCallParams = match serde_json::from_value(params) {
        Ok(parsed) => parsed,
        Err(err) => return rpc_error(id, -32602, &format!("Invalid params: {err}")),
    };

    let outcome = tools::dispatch_tool(store, scope, &call.name, &call.arguments);
    let (text, is_error) = match outcome {
        Ok(ok_text) => (ok_text, false),
        Err(err_text) => (err_text, true),
    };

    rpc_result(
        id,
        &json!({
            "content": [{ "type": "text", "text": text }],
            "isError": is_error,
        }),
    )
}

fn rpc_result(id: &Value, result: &Value) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "result": result,
    })
}

fn rpc_error(id: &Value, code: i64, message: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "error": {
            "code": code,
            "message": message,
        }
    })
}
