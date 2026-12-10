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

use crate::mcp_tools::{self, ToolDefinition, ToolInvocation};
use crate::routes::ServerContext;

const JSONRPC_VERSION: &str = "2.0";
const PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const DEFAULT_PROTOCOL_VERSION: &str = "2025-06-18";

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
    let Ok(principal) = context.mcp_auth.authenticate(token) else {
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
            match mcp_tools::call_tool(&context, &principal, &params.name, params.arguments).await {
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

fn unauthorized() -> Response {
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

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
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
