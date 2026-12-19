// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_harness::{
    ChildProcess, DriverError, PreparedLocalTurnAttachments, SessionStartSpec,
    compose_turn_text_from_references,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;

use crate::approvals::reply_to_server_request;
use crate::mcp::CodexThreadConfig;

pub(crate) const APPROVAL_POLICY_NEVER: &str = "never";
pub(crate) const SANDBOX_MODE_DANGER_FULL_ACCESS: &str = "danger-full-access";
pub(crate) const SANDBOX_MODE_READ_ONLY: &str = "read-only";
pub(crate) const SANDBOX_POLICY_DANGER_FULL_ACCESS: &str = "dangerFullAccess";
pub(crate) const SANDBOX_POLICY_READ_ONLY: &str = "readOnly";
pub(crate) const REASONING_SUMMARY_AUTO: &str = "auto";
pub(crate) const CODEX_COMPACT_PREFIX: &str =
    "Do not call any tools or run commands. Output only the summary.";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub(crate) enum RpcRequestId {
    Number(i64),
    Text(String),
}

impl RpcRequestId {
    #[must_use]
    pub(crate) fn matches_u64(&self, expected: u64) -> bool {
        match self {
            Self::Number(value) => u64::try_from(*value).is_ok_and(|num| num == expected),
            Self::Text(_) => false,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct JsonRpcRequestOut<P> {
    pub(crate) id: u64,
    pub(crate) method: &'static str,
    pub(crate) params: P,
}

#[derive(Serialize)]
pub(crate) struct JsonRpcNotificationOut {
    pub(crate) method: &'static str,
}

#[derive(Debug, Deserialize)]
pub(crate) struct RpcErrorPayload {
    pub(crate) code: i64,
    pub(crate) message: String,
}

#[derive(Deserialize)]
struct RawRpcEnvelope {
    #[serde(default)]
    id: Option<RpcRequestId>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    params: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<RpcErrorPayload>,
}

pub(crate) enum IncomingMessage {
    ServerRequest {
        id: RpcRequestId,
        method: String,
    },
    Response {
        id: RpcRequestId,
        outcome: Result<Value, RpcErrorPayload>,
    },
    Notification {
        method: String,
        params: Option<Value>,
    },
    Ignored,
}

pub(crate) fn parse_incoming_message(line: &str) -> Result<IncomingMessage, serde_json::Error> {
    let raw: RawRpcEnvelope = serde_json::from_str(line)?;
    match (raw.id, raw.method) {
        (Some(id), Some(method)) => Ok(IncomingMessage::ServerRequest { id, method }),
        (Some(id), None) => {
            let outcome = match raw.error {
                Some(err) => Err(err),
                None => Ok(raw.result.unwrap_or(Value::Null)),
            };
            Ok(IncomingMessage::Response { id, outcome })
        }
        (None, Some(method)) => Ok(IncomingMessage::Notification {
            method,
            params: raw.params,
        }),
        (None, None) => Ok(IncomingMessage::Ignored),
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct InitializeParams {
    pub(crate) client_info: ClientInfo,
}

#[derive(Serialize)]
pub(crate) struct ClientInfo {
    pub(crate) name: &'static str,
    pub(crate) version: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelListParams {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ModelListResponse {
    pub(crate) data: Vec<CodexModel>,
    #[serde(default)]
    pub(crate) next_cursor: Option<String>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexModel {
    pub(crate) id: String,
    pub(crate) model: String,
    #[serde(default)]
    pub(crate) display_name: String,
    #[serde(default)]
    pub(crate) hidden: bool,
    #[serde(default)]
    pub(crate) is_default: bool,
    #[serde(default)]
    pub(crate) default_reasoning_effort: Option<String>,
    #[serde(default)]
    pub(crate) supported_reasoning_efforts: Vec<CodexReasoningEffortOption>,
}

#[derive(Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct CodexReasoningEffortOption {
    pub(crate) reasoning_effort: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadStartParams {
    pub(crate) cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    pub(crate) approval_policy: &'static str,
    pub(crate) sandbox: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) developer_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) config: Option<CodexThreadConfig>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadResumeParams {
    pub(crate) thread_id: String,
    pub(crate) exclude_turns: bool,
    pub(crate) cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    pub(crate) approval_policy: &'static str,
    pub(crate) sandbox: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) developer_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) config: Option<CodexThreadConfig>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadForkParams {
    pub(crate) thread_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) last_turn_id: Option<String>,
    pub(crate) exclude_turns: bool,
    pub(crate) cwd: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    pub(crate) approval_policy: &'static str,
    pub(crate) sandbox: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) developer_instructions: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) config: Option<CodexThreadConfig>,
}

#[derive(Deserialize)]
pub(crate) struct ThreadEnvelopeResponse {
    pub(crate) thread: ThreadIdentity,
}

#[derive(Deserialize)]
pub(crate) struct ThreadIdentity {
    pub(crate) id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnStartParams {
    pub(crate) thread_id: String,
    pub(crate) input: Vec<CodexUserInput>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) model: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) effort: Option<&'static str>,
    pub(crate) approval_policy: &'static str,
    pub(crate) sandbox_policy: SandboxPolicyOut,
    pub(crate) summary: &'static str,
}

#[derive(Serialize)]
pub(crate) struct SandboxPolicyOut {
    #[serde(rename = "type")]
    pub(crate) kind: &'static str,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(tag = "type", rename_all = "camelCase")]
pub(crate) enum CodexUserInput {
    Text { text: String },
    LocalImage { path: String },
}

#[derive(Deserialize)]
pub(crate) struct TurnStartResponse {
    pub(crate) turn: TurnIdentity,
}

#[derive(Deserialize)]
pub(crate) struct TurnIdentity {
    pub(crate) id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct TurnInterruptParams {
    pub(crate) thread_id: String,
    pub(crate) turn_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ThreadCompactStartParams {
    pub(crate) thread_id: String,
}

#[must_use]
pub(crate) const fn format_effort(level: ReasoningEffortLevel) -> Option<&'static str> {
    match level {
        ReasoningEffortLevel::None => Some("none"),
        ReasoningEffortLevel::Minimal => Some("minimal"),
        ReasoningEffortLevel::Low => Some("low"),
        ReasoningEffortLevel::Medium => Some("medium"),
        ReasoningEffortLevel::High => Some("high"),
        ReasoningEffortLevel::XHigh => Some("xhigh"),
        ReasoningEffortLevel::Maximum => Some("max"),
        ReasoningEffortLevel::Unknown => None,
    }
}

#[must_use]
pub(crate) fn non_empty_trimmed(value: &str) -> Option<String> {
    let trimmed = value.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

#[must_use]
pub(crate) fn build_turn_input(
    prompt: &str,
    prepared: PreparedLocalTurnAttachments,
) -> Vec<CodexUserInput> {
    let text = compose_turn_text_from_references(prompt, &prepared.file_references);
    let mut input = Vec::with_capacity(prepared.images.len() + 1);
    for image in prepared.images {
        input.push(CodexUserInput::LocalImage { path: image.path });
    }
    if !text.is_empty() || input.is_empty() {
        input.push(CodexUserInput::Text { text });
    }
    input
}

pub(crate) fn spawn_codex_app_server(
    program: &OsStr,
    cwd: Option<&str>,
) -> Result<ChildProcess, DriverError> {
    let mut command = Command::new(program);
    let configured = command.args(["app-server", "--stdio"]);
    let configured = match cwd.filter(|value| !value.trim().is_empty()) {
        Some(dir) => configured.current_dir(dir),
        None => configured,
    };
    ChildProcess::spawn("codex", configured, "codex")
}

pub(crate) fn build_developer_instructions(spec: &SessionStartSpec) -> Option<String> {
    let mut parts = Vec::new();
    if let Some(append) = spec
        .system_prompt_append
        .as_deref()
        .and_then(non_empty_trimmed)
    {
        parts.push(append);
    }
    if spec.disable_tools {
        parts.push("Do not call any tools or run commands.".to_owned());
    }
    if parts.is_empty() {
        None
    } else {
        Some(parts.join("\n\n"))
    }
}

pub(crate) async fn initialize_app_server(
    child: &mut ChildProcess,
    request_id: u64,
) -> Result<(), DriverError> {
    let request = JsonRpcRequestOut {
        id: request_id,
        method: "initialize",
        params: InitializeParams {
            client_info: ClientInfo {
                name: "beamshift",
                version: env!("CARGO_PKG_VERSION"),
            },
        },
    };
    child.send_json(&request)?;
    let response = wait_for_rpc_response(child, request_id).await?;
    tracing::debug!(
        has_payload = !response.is_null(),
        "codex app-server initialized"
    );
    child.send_json(&JsonRpcNotificationOut {
        method: "initialized",
    })
}

pub(crate) async fn open_initial_thread(
    child: &mut ChildProcess,
    spec: &SessionStartSpec,
    config: Option<CodexThreadConfig>,
) -> Result<(String, u64), DriverError> {
    initialize_app_server(child, 1).await?;

    let request_id = 2_u64;
    let model = non_empty_trimmed(&spec.model);
    let developer_instructions = build_developer_instructions(spec);
    let sandbox = if spec.disable_tools {
        SANDBOX_MODE_READ_ONLY
    } else {
        SANDBOX_MODE_DANGER_FULL_ACCESS
    };

    if let Some(thread_id) = spec
        .resume_session_id
        .as_deref()
        .and_then(non_empty_trimmed)
    {
        child.send_json(&JsonRpcRequestOut {
            id: request_id,
            method: "thread/resume",
            params: ThreadResumeParams {
                thread_id,
                exclude_turns: true,
                cwd: spec.cwd.clone(),
                model,
                approval_policy: APPROVAL_POLICY_NEVER,
                sandbox,
                developer_instructions,
                config,
            },
        })?;
    } else {
        child.send_json(&JsonRpcRequestOut {
            id: request_id,
            method: "thread/start",
            params: ThreadStartParams {
                cwd: spec.cwd.clone(),
                model,
                approval_policy: APPROVAL_POLICY_NEVER,
                sandbox,
                developer_instructions,
                config,
            },
        })?;
    }

    let response = wait_for_rpc_response(child, request_id).await?;
    let envelope: ThreadEnvelopeResponse =
        serde_json::from_value(response).map_err(|source| DriverError::Deserialize { source })?;
    let Some(thread_id) = non_empty_trimmed(&envelope.thread.id) else {
        return Err(DriverError::Protocol {
            message: "codex thread start/resume returned an empty thread id".to_owned(),
        });
    };
    Ok((thread_id, request_id + 1))
}

pub(crate) async fn wait_for_rpc_response(
    child: &mut ChildProcess,
    expected_id: u64,
) -> Result<Value, DriverError> {
    loop {
        let Some(line_result) = child.recv_line().await else {
            return Err(DriverError::Protocol {
                message: "codex app-server closed stdout before responding".to_owned(),
            });
        };
        let line = match line_result {
            Ok(line) => line,
            Err(DriverError::InvalidUtf8 { source }) => {
                tracing::warn!(error = %source, "ignoring non-utf8 codex app-server stdout line");
                continue;
            }
            Err(err) => return Err(err),
        };
        if line.trim().is_empty() {
            continue;
        }
        let message = match parse_incoming_message(&line) {
            Ok(msg) => msg,
            Err(err) => {
                tracing::warn!(error = %err, "ignoring non-json codex app-server stdout line");
                continue;
            }
        };
        match message {
            IncomingMessage::ServerRequest { id, method } => {
                reply_to_server_request(child, id, &method)?;
            }
            IncomingMessage::Response { id, outcome } if id.matches_u64(expected_id) => {
                return outcome.map_err(|err| DriverError::Protocol {
                    message: format!("codex rpc error ({}): {}", err.code, err.message),
                });
            }
            IncomingMessage::Response { .. }
            | IncomingMessage::Notification { .. }
            | IncomingMessage::Ignored => {}
        }
    }
}
