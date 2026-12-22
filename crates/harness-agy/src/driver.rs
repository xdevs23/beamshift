// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_agent_protocol::HarnessTurnEvent;
use beamshift_contracts::{ReasoningEffortLevel, SlashCommandDescriptor};
#[cfg(feature = "terminal-session-import")]
use beamshift_harness::TerminalSessionStore;
use beamshift_harness::{
    BoxFuture, ChildProcess, CompactSupport, DriverError, DriverTurnEvent, ForkSupport,
    HarnessCapabilities, HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessEntrypoint,
    HarnessId, HarnessManifest, HarnessModel, ImagePromptSupport, LiveSessionHandle,
    PreparedTurnAttachments, SessionCommand, SessionStartSpec, SlashCommandRequest, StartedSession,
    SteerTurnRequest, TurnEventSink, TurnRequest, apply_beamshift_mcp_config_env,
    compose_turn_text, format_slash_command_prompt, inject_beamshift_mcp_config_env,
    is_beamshift_mcp_server_entry, is_beamshift_mcp_server_name,
    is_scoped_beamshift_mcp_server_name, normalize_slash_commands, parse_effort_token,
    pick_preferred_effort, prepare_turn_attachments, reply_oneshot, resolve_harness_program,
    resolve_mcp_config_path, scoped_beamshift_mcp_server_name, sort_and_dedup_efforts,
    validate_advertised_command, validate_beamshift_mcp_config_path,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

#[cfg(feature = "terminal-session-import")]
use crate::terminal_sessions::AGY_TERMINAL_SESSION_STORE;

const AGY_ENTRYPOINTS: &[HarnessEntrypoint] = &[HarnessEntrypoint {
    id: "agy",
    label: "Antigravity",
    flag: "--entrypoint agy",
    package_name: None,
}];

pub const AGY_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    id: "agy",
    display_name: "Antigravity",
    short_label: "AGY",
    vendor: Some("Google"),
    package_name: "antigravity-cli",
    binary_name: "agy",
    mcp_config_env_var: Some("BEAMSHIFT_CC_MCP_CONFIG"),
    mcp_schema_path_prefix: Some(".gemini/antigravity-cli/mcp/"),
    terminal_entrypoints: AGY_ENTRYPOINTS,
    accent_css_var: "--info",
    sort_order: 30,
    capabilities: HarnessCapabilities {
        fork: ForkSupport::Session {
            session_dir_copy: false,
        },
        compact: CompactSupport::HandoffOnly,
        native_session_resume: true,
        image_prompt_support: ImagePromptSupport::Negotiated,
        loads_guest_vm_prompt_natively: true,
        supports_mid_turn_steer: true,
    },
};

const AGY_COMPACT_PREFIX: &str = "Do not call any tools or run commands. Output only the summary.";
const AGY_COMPACT_DEFAULT_TASK: &str = "Summarize this conversation concisely for handoff.";

#[derive(Debug, Clone, Copy)]
pub struct AgyDriver;

impl AgyDriver {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl HarnessDriver for AgyDriver {
    fn descriptor(&self) -> &'static HarnessDescriptor {
        &AGY_DESCRIPTOR
    }

    fn discover(
        &self,
        manifest: &HarnessManifest,
    ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
        let program = resolve_harness_program(self.descriptor(), manifest);
        Box::pin(discover_agy(program))
    }

    fn start_session(
        &self,
        spec: SessionStartSpec,
        manifest: &HarnessManifest,
        events: Arc<dyn TurnEventSink>,
    ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
        let program = resolve_harness_program(self.descriptor(), manifest);
        let image_support = self.descriptor().capabilities.image_prompt_support;
        Box::pin(start_agy_session(spec, program, events, image_support))
    }

    #[cfg(feature = "terminal-session-import")]
    fn terminal_session_store(&self) -> Option<&dyn TerminalSessionStore> {
        Some(&AGY_TERMINAL_SESSION_STORE)
    }
}

#[derive(Serialize)]
struct JsonRpcRequest<P> {
    jsonrpc: &'static str,
    id: u64,
    method: &'static str,
    params: P,
}

#[derive(Serialize)]
struct JsonRpcNotification<P> {
    jsonrpc: &'static str,
    method: &'static str,
    params: P,
}

#[derive(Serialize)]
struct JsonRpcReply<R> {
    jsonrpc: &'static str,
    id: Value,
    result: R,
}

#[derive(Serialize)]
struct JsonRpcErrorReply {
    jsonrpc: &'static str,
    id: Value,
    error: JsonRpcErrorOut,
}

#[derive(Serialize)]
struct JsonRpcErrorOut {
    code: i64,
    message: &'static str,
}

#[derive(Deserialize)]
struct JsonRpcIncoming {
    #[serde(default)]
    id: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    error: Option<JsonRpcErrorBody>,
    #[serde(default)]
    params: Option<Value>,
}

#[derive(Deserialize)]
struct JsonRpcErrorBody {
    #[serde(default)]
    code: i64,
    #[serde(default)]
    message: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct InitializeParams {
    protocol_version: u32,
    client_info: ClientInfo,
    client_capabilities: EmptyObject,
}

#[derive(Serialize)]
struct ClientInfo {
    name: &'static str,
    version: &'static str,
}

#[derive(Serialize)]
struct EmptyObject {}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct InitializeResult {
    #[serde(default)]
    agent_capabilities: AgentCapabilities,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentCapabilities {
    #[serde(default)]
    prompt_capabilities: PromptCapabilities,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptCapabilities {
    #[serde(default)]
    image: bool,
}

fn parse_supports_image_prompt(init_result: &Value) -> bool {
    match serde_json::from_value::<InitializeResult>(init_result.clone()) {
        Ok(parsed) => parsed.agent_capabilities.prompt_capabilities.image,
        Err(err) => {
            debug!(error = %err, "failed to parse agy initialize agentCapabilities; defaulting image support to false");
            false
        }
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionNewParams {
    cwd: String,
    mcp_servers: Vec<AcpMcpServer>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<AcpSessionMeta>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionResumeParams {
    session_id: String,
    cwd: String,
    mcp_servers: Vec<AcpMcpServer>,
    #[serde(rename = "_meta", skip_serializing_if = "Option::is_none")]
    meta: Option<AcpSessionMeta>,
}

#[derive(Serialize)]
struct AcpSessionMeta {
    antigravity: AntigravityMeta,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AntigravityMeta {
    system_prompt: SystemPromptMeta,
}

#[derive(Serialize)]
struct SystemPromptMeta {
    append: String,
}

#[derive(Serialize)]
struct AcpMcpServer {
    name: String,
    command: String,
    args: Vec<String>,
    env: Vec<AcpEnvVar>,
}

#[derive(Serialize)]
struct AcpEnvVar {
    name: String,
    value: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct McpConfigFile {
    #[serde(default)]
    mcp_servers: BTreeMap<String, McpServerEntry>,
}

#[derive(Deserialize)]
struct McpServerEntry {
    command: String,
    #[serde(default)]
    args: Vec<String>,
    #[serde(default)]
    env: BTreeMap<String, String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetConfigOptionParams {
    session_id: String,
    config_id: &'static str,
    value: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionPromptParams {
    session_id: String,
    prompt: Vec<PromptContentBlock>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum PromptContentBlock {
    Text {
        text: String,
    },
    Image {
        data: String,
        #[serde(rename = "mimeType")]
        mime_type: String,
    },
}

fn build_session_prompt_request(
    rpc_id: u64,
    session_id: String,
    prompt: &str,
    prepared: PreparedTurnAttachments,
) -> JsonRpcRequest<SessionPromptParams> {
    let text = compose_turn_text(prompt, &prepared);
    let mut prompt_blocks = Vec::with_capacity(prepared.images.len() + 1);
    for img in prepared.images {
        prompt_blocks.push(PromptContentBlock::Image {
            data: img.data_base64,
            mime_type: img.media_type,
        });
    }
    if !text.is_empty() || prompt_blocks.is_empty() {
        prompt_blocks.push(PromptContentBlock::Text { text });
    }
    JsonRpcRequest {
        jsonrpc: "2.0",
        id: rpc_id,
        method: "session/prompt",
        params: SessionPromptParams {
            session_id,
            prompt: prompt_blocks,
        },
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionCancelParams {
    session_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SessionForkParams {
    session_id: String,
    cwd: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionNewResult {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    models: Option<AcpModelsSection>,
    #[serde(default)]
    config_options: Vec<AcpConfigOption>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpModelsSection {
    #[serde(default)]
    available_models: Vec<AcpAvailableModel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpAvailableModel {
    model_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpConfigOption {
    id: String,
    #[serde(default)]
    current_value: Option<String>,
    #[serde(default)]
    options: Vec<AcpConfigChoice>,
}

#[derive(Deserialize)]
struct AcpConfigChoice {
    value: String,
    #[serde(default)]
    name: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionPromptResult {
    #[serde(default)]
    stop_reason: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionForkResult {
    session_id: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionUpdateParams {
    update: SessionUpdateBody,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionUpdateBody {
    session_update: String,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    kind: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    raw_input: Option<Value>,
    #[serde(default)]
    raw_output: Option<Value>,
    #[serde(default)]
    available_commands: Option<Vec<AcpAvailableCommand>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpAvailableCommand {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    input: Option<AcpCommandInput>,
}

#[derive(Deserialize)]
struct AcpCommandInput {
    #[serde(default)]
    hint: Option<String>,
}

fn parse_acp_available_commands(commands: Vec<AcpAvailableCommand>) -> Vec<SlashCommandDescriptor> {
    normalize_slash_commands(
        commands.into_iter().map(|entry| SlashCommandDescriptor {
            name: entry.name,
            description: entry.description,
            argument_hint: entry.input.and_then(|input| input.hint),
        }),
        AGY_DESCRIPTOR.capabilities.compact,
    )
}

fn extract_available_commands_update(params: &Value) -> Option<Vec<SlashCommandDescriptor>> {
    let parsed: SessionUpdateParams = serde_json::from_value(params.clone()).ok()?;
    if parsed.update.session_update != "available_commands_update" {
        return None;
    }
    parsed
        .update
        .available_commands
        .map(parse_acp_available_commands)
}

#[derive(Deserialize)]
struct TextChunkContent {
    #[serde(default)]
    text: Option<String>,
}

fn deserialize_lossy_opt<'de, D, T>(deserializer: D) -> Result<Option<T>, D::Error>
where
    D: serde::Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let value = Value::deserialize(deserializer)?;
    Ok(serde_json::from_value(value).ok())
}

#[derive(Default, Deserialize)]
struct AcpRawInput {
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
    #[serde(
        default,
        alias = "Path",
        alias = "FilePath",
        alias = "TargetFile",
        alias = "AbsolutePath",
        deserialize_with = "deserialize_lossy_opt"
    )]
    path: Option<String>,
    #[serde(
        default,
        rename = "CommandLine",
        deserialize_with = "deserialize_lossy_opt"
    )]
    command_line: Option<String>,
    #[serde(
        default,
        alias = "Command",
        alias = "Cmd",
        deserialize_with = "deserialize_lossy_opt"
    )]
    command: Option<String>,
    #[serde(default, alias = "Thought", deserialize_with = "deserialize_lossy_opt")]
    thought: Option<String>,
    #[serde(
        default,
        alias = "Query",
        alias = "SearchTerm",
        deserialize_with = "deserialize_lossy_opt"
    )]
    query: Option<String>,
    #[serde(
        default,
        alias = "Url",
        alias = "URL",
        deserialize_with = "deserialize_lossy_opt"
    )]
    url: Option<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
enum AcpContentBlock {
    Content {
        content: AcpInnerTextBlock,
    },
    Text {
        text: String,
        #[serde(default)]
        annotations: Option<Value>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpInnerTextBlock {
    #[serde(rename = "type", default)]
    kind: Option<AcpTextKind>,
    text: String,
    #[serde(default)]
    annotations: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AcpTextKind {
    Text,
}

impl AcpContentBlock {
    fn into_text(self) -> Option<String> {
        let text = match self {
            Self::Content { content } => {
                drop(content.annotations);
                match content.kind {
                    Some(AcpTextKind::Text) | None => content.text,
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

#[derive(Deserialize)]
#[serde(untagged)]
enum AcpOutputWrapper {
    Output(AcpOutputField),
    Text(AcpTextField),
    Content(AcpContentField),
    Error(AcpErrorField),
    Message(AcpMessageField),
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpOutputField {
    output: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpTextField {
    text: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpContentField {
    content: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpErrorField {
    error: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpMessageField {
    message: String,
}

#[derive(Deserialize)]
struct PermissionRequestParams {
    #[serde(default)]
    options: Vec<PermissionOption>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionOption {
    option_id: String,
    #[serde(default)]
    kind: String,
}

#[derive(Serialize)]
struct PermissionOutcomeReply {
    outcome: PermissionOutcome,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PermissionOutcome {
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    option_id: Option<String>,
}

fn spawn_agy(
    program: &OsStr,
    cwd: Option<&str>,
    skip_permissions: bool,
    beamshift_mcp_config_path: Option<&str>,
) -> Result<ChildProcess, DriverError> {
    let mut command = Command::new(program);
    let mut args = vec!["acp", "--stdio", "--disable-telemetry"];
    if skip_permissions {
        args.push("--dangerously-skip-permissions");
    }
    let configured = command.args(args);
    let configured = match cwd {
        Some(dir) => configured.current_dir(dir),
        None => configured,
    };
    let configured = apply_beamshift_mcp_config_env(configured, beamshift_mcp_config_path)?;
    ChildProcess::spawn(AGY_DESCRIPTOR.binary_name, configured, AGY_DESCRIPTOR.id)
}

async fn rpc_call<P: Serialize>(
    child: &mut ChildProcess,
    id: u64,
    method: &'static str,
    params: P,
    captured_commands: &mut Option<Vec<SlashCommandDescriptor>>,
) -> Result<Value, DriverError> {
    let request = JsonRpcRequest {
        jsonrpc: "2.0",
        id,
        method,
        params,
    };
    child.send_json(&request)?;
    loop {
        let Some(line_result) = child.recv_line().await else {
            return Err(DriverError::Protocol {
                message: format!("agy closed stdout while waiting for {method} response"),
            });
        };
        let line = line_result?;
        if line.trim().is_empty() {
            continue;
        }
        let incoming: JsonRpcIncoming =
            serde_json::from_str(&line).map_err(|source| DriverError::Deserialize { source })?;
        if let Some(incoming_method) = incoming.method.as_deref() {
            if incoming.id.is_some() {
                reply_server_request(child, incoming)?;
            } else if incoming_method == "session/update"
                && let Some(params) = incoming.params.as_ref()
                && let Some(commands) = extract_available_commands_update(params)
            {
                *captured_commands = Some(commands);
            }
            continue;
        }
        if incoming.id.as_ref().and_then(Value::as_u64) == Some(id) {
            if let Some(error) = incoming.error {
                return Err(DriverError::Protocol {
                    message: format!("agy {method} error ({}): {}", error.code, error.message),
                });
            }
            return Ok(incoming.result.unwrap_or(Value::Null));
        }
    }
}

fn reply_server_request(
    child: &ChildProcess,
    incoming: JsonRpcIncoming,
) -> Result<(), DriverError> {
    let Some(id) = incoming.id else {
        return Ok(());
    };
    let method = incoming.method.as_deref().unwrap_or("");
    if method == "session/request_permission" {
        let parsed: PermissionRequestParams = incoming
            .params
            .and_then(|value| serde_json::from_value(value).ok())
            .unwrap_or(PermissionRequestParams {
                options: Vec::new(),
            });
        let chosen = parsed
            .options
            .iter()
            .find(|option| option.kind.contains("allow"))
            .or_else(|| parsed.options.first())
            .map(|option| option.option_id.clone());
        let outcome = if chosen.is_some() {
            PermissionOutcome {
                outcome: "selected",
                option_id: chosen,
            }
        } else {
            PermissionOutcome {
                outcome: "cancelled",
                option_id: None,
            }
        };
        let reply = JsonRpcReply {
            jsonrpc: "2.0",
            id,
            result: PermissionOutcomeReply { outcome },
        };
        child.send_json(&reply)?;
    } else {
        let reply = JsonRpcErrorReply {
            jsonrpc: "2.0",
            id,
            error: JsonRpcErrorOut {
                code: -32601,
                message: "Method not found",
            },
        };
        child.send_json(&reply)?;
    }
    Ok(())
}

fn reply_compact_server_request(
    child: &ChildProcess,
    incoming: JsonRpcIncoming,
) -> Result<(), DriverError> {
    let Some(id) = incoming.id else {
        return Ok(());
    };
    let method = incoming.method.as_deref().unwrap_or("");
    if method == "session/request_permission" {
        let reply = JsonRpcReply {
            jsonrpc: "2.0",
            id,
            result: PermissionOutcomeReply {
                outcome: PermissionOutcome {
                    outcome: "cancelled",
                    option_id: None,
                },
            },
        };
        child.send_json(&reply)?;
    } else {
        let reply = JsonRpcErrorReply {
            jsonrpc: "2.0",
            id,
            error: JsonRpcErrorOut {
                code: -32601,
                message: "Method not found",
            },
        };
        child.send_json(&reply)?;
    }
    Ok(())
}

struct EphemeralDir {
    path: PathBuf,
}

impl EphemeralDir {
    async fn create() -> Result<Self, DriverError> {
        let path = std::env::temp_dir().join(format!("beamshift-agy-discover-{}", Uuid::new_v4()));
        tokio::fs::create_dir_all(&path)
            .await
            .map_err(|source| DriverError::Io {
                context: "create temporary directory for agy discovery",
                source,
            })?;
        Ok(Self { path })
    }

    fn as_str(&self) -> Result<&str, DriverError> {
        self.path.to_str().ok_or_else(|| DriverError::Protocol {
            message: "temporary discovery directory path is not valid utf-8".to_owned(),
        })
    }
}

impl Drop for EphemeralDir {
    fn drop(&mut self) {
        if let Err(err) = std::fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            debug!(path = %self.path.display(), error = %err, "failed to remove agy discovery temp dir");
        }
    }
}

async fn discover_agy(program: OsString) -> Result<HarnessDiscovery, DriverError> {
    let temp_dir = EphemeralDir::create().await?;
    let cwd = temp_dir.as_str()?.to_owned();

    let mut child = spawn_agy(&program, Some(&cwd), false, None)?;
    let mut captured_commands = None;
    let init_params = InitializeParams {
        protocol_version: 1,
        client_info: ClientInfo {
            name: "beamshift-agentd",
            version: env!("CARGO_PKG_VERSION"),
        },
        client_capabilities: EmptyObject {},
    };
    let init_result = rpc_call(
        &mut child,
        1,
        "initialize",
        init_params,
        &mut captured_commands,
    )
    .await;
    if let Err(err) = init_result {
        child.terminate().await;
        return Err(err);
    }

    let session_params = SessionNewParams {
        cwd,
        mcp_servers: Vec::new(),
        meta: None,
    };
    let session_result = rpc_call(
        &mut child,
        2,
        "session/new",
        session_params,
        &mut captured_commands,
    )
    .await;
    child.terminate().await;
    let raw_value = session_result?;

    let parsed: SessionNewResult =
        serde_json::from_value(raw_value).map_err(|source| DriverError::Deserialize { source })?;
    let models = parse_discovered_agy_models(&parsed);
    Ok(HarnessDiscovery {
        models,
        commands: captured_commands,
    })
}

fn parse_discovered_agy_models(session: &SessionNewResult) -> Vec<HarnessModel> {
    let model_option = session
        .config_options
        .iter()
        .find(|option| option.id == "model");
    let current_model = model_option.and_then(|option| option.current_value.as_deref());
    let thought_option = session
        .config_options
        .iter()
        .find(|option| option.id == "thought_level");
    let current_thought = thought_option
        .and_then(|option| option.current_value.as_deref())
        .and_then(parse_effort_token);
    let mut fallback_efforts: Vec<ReasoningEffortLevel> = thought_option
        .map(|option| {
            option
                .options
                .iter()
                .filter_map(|choice| parse_effort_token(&choice.value))
                .collect()
        })
        .unwrap_or_default();
    sort_and_dedup_efforts(&mut fallback_efforts);

    let available_ids: Vec<&str> = session
        .models
        .as_ref()
        .map(|section| {
            section
                .available_models
                .iter()
                .map(|entry| entry.model_id.as_str())
                .collect()
        })
        .unwrap_or_default();

    let Some(model_option) = model_option else {
        return Vec::new();
    };

    let mut models = Vec::with_capacity(model_option.options.len());
    for choice in &model_option.options {
        let mut supported_efforts = Vec::new();
        for model_id in &available_ids {
            if let Some(rest) = model_id
                .strip_prefix(choice.value.as_str())
                .and_then(|tail| tail.strip_prefix('-').or_else(|| tail.strip_prefix('/')))
                && let Some(level) = parse_effort_token(rest)
            {
                supported_efforts.push(level);
            }
        }
        if supported_efforts.is_empty() {
            if fallback_efforts.is_empty() {
                supported_efforts.push(ReasoningEffortLevel::None);
            } else {
                supported_efforts.clone_from(&fallback_efforts);
            }
        } else {
            sort_and_dedup_efforts(&mut supported_efforts);
        }
        let preferred = if current_model == Some(choice.value.as_str()) {
            current_thought
        } else {
            None
        };
        let default_effort = pick_preferred_effort(&supported_efforts, preferred);
        let name = if choice.name.is_empty() {
            choice.value.clone()
        } else {
            choice.name.clone()
        };
        models.push(HarnessModel {
            id: choice.value.clone(),
            name,
            context: None,
            default_effort,
            supported_efforts,
        });
    }
    models
}

struct LoadedMcpServers {
    servers: Vec<AcpMcpServer>,
    scoped_names: Vec<String>,
}

fn cleanup_scoped_mcp_schema_dirs_in(home: &Path, scoped_names: &[String]) {
    let Some(prefix) = AGY_DESCRIPTOR.mcp_schema_path_prefix else {
        return;
    };
    let mcp_root = home.join(prefix);
    let Ok(root_meta) = std::fs::symlink_metadata(&mcp_root) else {
        return;
    };
    if !root_meta.file_type().is_dir() {
        return;
    }
    for name in scoped_names {
        if !is_scoped_beamshift_mcp_server_name(name) {
            continue;
        }
        let dir = mcp_root.join(name);
        let Ok(dir_meta) = std::fs::symlink_metadata(&dir) else {
            continue;
        };
        if !dir_meta.file_type().is_dir() {
            continue;
        }
        if let Err(err) = std::fs::remove_dir_all(&dir)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            debug!(
                path = %dir.display(),
                error = %err,
                "failed to remove scoped agy mcp schema dir"
            );
        }
    }
}

fn cleanup_scoped_mcp_schema_dirs(scoped_names: &[String]) {
    if scoped_names.is_empty() {
        return;
    }
    let Some(home) = std::env::var_os("HOME").filter(|value| !value.is_empty()) else {
        return;
    };
    cleanup_scoped_mcp_schema_dirs_in(Path::new(&home), scoped_names);
}

fn record_scoped_names(target: &mut Vec<String>, names: Vec<String>) {
    for name in names {
        if !target.contains(&name) {
            target.push(name);
        }
    }
}

fn load_mcp_servers(
    path: Option<&str>,
    beamshift_mcp_config_path: Option<&str>,
) -> Result<LoadedMcpServers, DriverError> {
    let Some(path) = resolve_mcp_config_path(path, AGY_DESCRIPTOR.mcp_config_env_var) else {
        return Ok(LoadedMcpServers {
            servers: Vec::new(),
            scoped_names: Vec::new(),
        });
    };
    let content = std::fs::read_to_string(Path::new(&path)).map_err(|source| DriverError::Io {
        context: "read mcp config file",
        source,
    })?;
    let parsed: McpConfigFile =
        serde_json::from_str(&content).map_err(|source| DriverError::Deserialize { source })?;
    let cred_override = validate_beamshift_mcp_config_path(beamshift_mcp_config_path)?;
    let mut scoped_names = Vec::new();
    let servers = parsed
        .mcp_servers
        .into_iter()
        .map(|(mut name, mut entry)| {
            if let Some(cred_path) = cred_override
                && is_beamshift_mcp_server_entry(&name, &entry.command)
            {
                inject_beamshift_mcp_config_env(&name, &entry.command, &mut entry.env, cred_path);
                let scoped_name = scoped_beamshift_mcp_server_name(&name, cred_path);
                scoped_names.push(scoped_name.clone());
                name = scoped_name;
            }
            AcpMcpServer {
                name,
                command: entry.command,
                args: entry.args,
                env: entry
                    .env
                    .into_iter()
                    .map(|(k, v)| AcpEnvVar { name: k, value: v })
                    .collect(),
            }
        })
        .collect();
    Ok(LoadedMcpServers {
        servers,
        scoped_names,
    })
}

fn build_session_meta(spec: &SessionStartSpec) -> Option<AcpSessionMeta> {
    let mut parts = Vec::new();
    if let Some(append) = &spec.system_prompt_append
        && !append.trim().is_empty()
    {
        parts.push(append.trim().to_owned());
    }
    if spec.disable_tools {
        parts.push("Do not call any tools or run commands.".to_owned());
    }
    if spec.disable_subagents {
        parts.push(
            "Do not use native harness subagent, swarm, or workflow tools (such as `invoke_subagent`, `define_subagent`, `run_workflow`, or `swarm`). When delegating work to subagents, use only the Beamshift MCP `subagent_*` tools if they are available in your session."
                .to_owned(),
        );
    }
    if parts.is_empty() {
        None
    } else {
        Some(AcpSessionMeta {
            antigravity: AntigravityMeta {
                system_prompt: SystemPromptMeta {
                    append: parts.join("\n\n"),
                },
            },
        })
    }
}

const fn agy_effort_value(level: ReasoningEffortLevel) -> Option<&'static str> {
    match level {
        ReasoningEffortLevel::Minimal => Some("minimal"),
        ReasoningEffortLevel::Low => Some("low"),
        ReasoningEffortLevel::Medium => Some("medium"),
        ReasoningEffortLevel::High => Some("high"),
        ReasoningEffortLevel::XHigh => Some("xhigh"),
        ReasoningEffortLevel::Maximum => Some("max"),
        ReasoningEffortLevel::None | ReasoningEffortLevel::Unknown => None,
    }
}

fn mcp_servers_for_spec(spec: &SessionStartSpec) -> Result<LoadedMcpServers, DriverError> {
    if spec.disable_tools {
        Ok(LoadedMcpServers {
            servers: Vec::new(),
            scoped_names: Vec::new(),
        })
    } else {
        load_mcp_servers(
            spec.mcp_config_path.as_deref(),
            spec.effective_beamshift_mcp_config_path()?,
        )
    }
}

async fn open_or_resume_agy_session(
    child: &mut ChildProcess,
    spec: &SessionStartSpec,
    next_rpc_id: &mut u64,
    captured_commands: &mut Option<Vec<SlashCommandDescriptor>>,
    scoped_mcp_server_names: &mut Vec<String>,
) -> Result<Value, DriverError> {
    if let Some(resume_id) = &spec.resume_session_id {
        let loaded = mcp_servers_for_spec(spec)?;
        record_scoped_names(scoped_mcp_server_names, loaded.scoped_names);
        let load_params = SessionResumeParams {
            session_id: resume_id.clone(),
            cwd: spec.cwd.clone(),
            mcp_servers: loaded.servers,
            meta: build_session_meta(spec),
        };
        let load_id = *next_rpc_id;
        *next_rpc_id += 1;
        match rpc_call(
            child,
            load_id,
            "session/load",
            load_params,
            captured_commands,
        )
        .await
        {
            Ok(value) => return Ok(value),
            Err(load_err) => {
                warn!(
                    session_id = %resume_id,
                    error = %load_err,
                    "agy session/load failed; falling back to session/resume"
                );
            }
        }
        let loaded = mcp_servers_for_spec(spec)?;
        record_scoped_names(scoped_mcp_server_names, loaded.scoped_names);
        let resume_params = SessionResumeParams {
            session_id: resume_id.clone(),
            cwd: spec.cwd.clone(),
            mcp_servers: loaded.servers,
            meta: build_session_meta(spec),
        };
        let resume_rpc_id = *next_rpc_id;
        *next_rpc_id += 1;
        return rpc_call(
            child,
            resume_rpc_id,
            "session/resume",
            resume_params,
            captured_commands,
        )
        .await;
    }

    let loaded = mcp_servers_for_spec(spec)?;
    record_scoped_names(scoped_mcp_server_names, loaded.scoped_names);
    let new_params = SessionNewParams {
        cwd: spec.cwd.clone(),
        mcp_servers: loaded.servers,
        meta: build_session_meta(spec),
    };
    let new_id = *next_rpc_id;
    *next_rpc_id += 1;
    rpc_call(child, new_id, "session/new", new_params, captured_commands).await
}

async fn configure_agy_session(
    child: &mut ChildProcess,
    session_id: &str,
    spec: &SessionStartSpec,
    initial_effort: Option<ReasoningEffortLevel>,
    next_rpc_id: &mut u64,
    captured_commands: &mut Option<Vec<SlashCommandDescriptor>>,
) -> Result<Option<ReasoningEffortLevel>, DriverError> {
    if !spec.model.is_empty() {
        let set_model_id = *next_rpc_id;
        *next_rpc_id += 1;
        let params = SetConfigOptionParams {
            session_id: session_id.to_owned(),
            config_id: "model",
            value: spec.model.clone(),
        };
        let response = rpc_call(
            child,
            set_model_id,
            "session/set_config_option",
            params,
            captured_commands,
        )
        .await?;
        debug!(?response, "agy initial model configured");
    }

    let mut applied_effort = initial_effort;
    if let Some(effort_str) = agy_effort_value(spec.reasoning_effort) {
        let set_effort_id = *next_rpc_id;
        *next_rpc_id += 1;
        let params = SetConfigOptionParams {
            session_id: session_id.to_owned(),
            config_id: "thought_level",
            value: effort_str.to_owned(),
        };
        match rpc_call(
            child,
            set_effort_id,
            "session/set_config_option",
            params,
            captured_commands,
        )
        .await
        {
            Ok(response) => {
                debug!(?response, "agy initial thought_level configured");
                applied_effort = Some(spec.reasoning_effort);
            }
            Err(err) => {
                warn!(error = %err, "agy thought_level config option rejected for model");
            }
        }
    }
    Ok(applied_effort)
}

async fn initialize_agy_connection(
    child: &mut ChildProcess,
    image_support: ImagePromptSupport,
    next_rpc_id: &mut u64,
    captured_commands: &mut Option<Vec<SlashCommandDescriptor>>,
) -> Result<bool, DriverError> {
    let init_params = InitializeParams {
        protocol_version: 1,
        client_info: ClientInfo {
            name: "beamshift-agentd",
            version: env!("CARGO_PKG_VERSION"),
        },
        client_capabilities: EmptyObject {},
    };
    let rpc_id = *next_rpc_id;
    *next_rpc_id += 1;
    let init_value = rpc_call(child, rpc_id, "initialize", init_params, captured_commands).await?;
    Ok(match image_support {
        ImagePromptSupport::Always => true,
        ImagePromptSupport::Negotiated => parse_supports_image_prompt(&init_value),
        ImagePromptSupport::Unsupported => false,
    })
}

struct AgyHandshakeResult {
    session_id: String,
    supports_image_prompt: bool,
    current_effort: Option<ReasoningEffortLevel>,
    commands: Vec<SlashCommandDescriptor>,
    next_rpc_id: u64,
}

async fn setup_agy_session_handshake(
    child: &mut ChildProcess,
    spec: &SessionStartSpec,
    image_support: ImagePromptSupport,
    scoped_mcp_server_names: &mut Vec<String>,
) -> Result<AgyHandshakeResult, DriverError> {
    let mut next_rpc_id: u64 = 1;
    let mut captured_commands = None;

    let supports_image_prompt = initialize_agy_connection(
        child,
        image_support,
        &mut next_rpc_id,
        &mut captured_commands,
    )
    .await?;

    let session_value = open_or_resume_agy_session(
        child,
        spec,
        &mut next_rpc_id,
        &mut captured_commands,
        scoped_mcp_server_names,
    )
    .await?;

    let parsed: SessionNewResult = serde_json::from_value(session_value)
        .map_err(|source| DriverError::Deserialize { source })?;
    let initial_effort = parsed
        .config_options
        .iter()
        .find(|option| option.id == "thought_level")
        .and_then(|option| option.current_value.as_deref())
        .and_then(parse_effort_token);
    let mut session_id = if !parsed.session_id.is_empty() {
        parsed.session_id
    } else if let Some(resume_id) = spec.resume_session_id.clone() {
        resume_id
    } else {
        return Err(DriverError::Protocol {
            message: "agy session response did not contain sessionId".to_owned(),
        });
    };

    if spec.fork_on_resume && spec.resume_session_id.is_some() {
        let fork_rpc_id = next_rpc_id;
        next_rpc_id += 1;
        let forked_id = fork_agy_session_rpc(
            child,
            fork_rpc_id,
            &session_id,
            &spec.cwd,
            &mut captured_commands,
        )
        .await?;
        if forked_id == session_id {
            return Err(DriverError::Protocol {
                message: "agy session/fork did not return a new sessionId".to_owned(),
            });
        }
        session_id = forked_id;
    }

    let current_effort = configure_agy_session(
        child,
        &session_id,
        spec,
        initial_effort,
        &mut next_rpc_id,
        &mut captured_commands,
    )
    .await?;

    let commands = captured_commands.unwrap_or_else(|| {
        normalize_slash_commands(Vec::new(), AGY_DESCRIPTOR.capabilities.compact)
    });

    Ok(AgyHandshakeResult {
        session_id,
        supports_image_prompt,
        current_effort,
        commands,
        next_rpc_id,
    })
}

async fn start_agy_session(
    spec: SessionStartSpec,
    program: OsString,
    events: Arc<dyn TurnEventSink>,
    image_support: ImagePromptSupport,
) -> Result<StartedSession, DriverError> {
    let beamshift_mcp = spec.effective_beamshift_mcp_config_path()?;
    let mut child = spawn_agy(&program, Some(&spec.cwd), true, beamshift_mcp)?;
    let mut scoped_mcp_server_names = Vec::new();
    let handshake = match setup_agy_session_handshake(
        &mut child,
        &spec,
        image_support,
        &mut scoped_mcp_server_names,
    )
    .await
    {
        Ok(res) => res,
        Err(err) => {
            child.terminate().await;
            cleanup_scoped_mcp_schema_dirs(&scoped_mcp_server_names);
            return Err(err);
        }
    };

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let actor = AgySessionActor {
        child,
        events,
        harness: spec.harness,
        cwd: spec.cwd,
        session_id: handshake.session_id.clone(),
        known_commands: handshake.commands.clone(),
        supports_image_prompt: handshake.supports_image_prompt,
        current_model: spec.model,
        current_effort: handshake.current_effort,
        next_rpc_id: handshake.next_rpc_id,
        active_turn: None,
        scoped_mcp_server_names,
    };
    let task = tokio::spawn(actor.run(cmd_rx));
    Ok(StartedSession {
        session_id: handshake.session_id,
        commands: handshake.commands,
        handle: LiveSessionHandle::new(cmd_tx, task),
    })
}

async fn fork_agy_session_rpc(
    child: &mut ChildProcess,
    rpc_id: u64,
    session_id: &str,
    cwd: &str,
    captured_commands: &mut Option<Vec<SlashCommandDescriptor>>,
) -> Result<String, DriverError> {
    let fork_params = SessionForkParams {
        session_id: session_id.to_owned(),
        cwd: cwd.to_owned(),
    };
    let fork_value = rpc_call(
        child,
        rpc_id,
        "session/fork",
        fork_params,
        captured_commands,
    )
    .await?;
    let forked: SessionForkResult =
        serde_json::from_value(fork_value).map_err(|source| DriverError::Deserialize { source })?;
    if forked.session_id.is_empty() {
        return Err(DriverError::Protocol {
            message: "agy session/fork returned empty sessionId".to_owned(),
        });
    }
    Ok(forked.session_id)
}

fn emit_turn_event(events: &dyn TurnEventSink, turn_id: &str, event: HarnessTurnEvent) {
    events.emit(DriverTurnEvent {
        turn_id: turn_id.to_owned(),
        event,
    });
}

enum OpenStreamKind {
    Text,
    Thinking,
}

struct OpenStream {
    kind: OpenStreamKind,
    stream_id: String,
    content: String,
}

struct ActiveAgyTurn {
    turn_id: String,
    in_flight_prompt_rpc_ids: BTreeSet<u64>,
    steered_prompt_rpc_ids: BTreeSet<u64>,
    cancel_requested: bool,
    open_stream: Option<OpenStream>,
    stream_seq: u64,
    open_tool_calls: Vec<String>,
    closed_tool_calls: HashSet<String>,
}

impl ActiveAgyTurn {
    fn new(turn_id: String, prompt_rpc_id: u64) -> Self {
        Self {
            turn_id,
            in_flight_prompt_rpc_ids: BTreeSet::from([prompt_rpc_id]),
            steered_prompt_rpc_ids: BTreeSet::new(),
            cancel_requested: false,
            open_stream: None,
            stream_seq: 0,
            open_tool_calls: Vec::new(),
            closed_tool_calls: HashSet::new(),
        }
    }

    fn record_open_tool_call(&mut self, call_id: &str) {
        if !self.closed_tool_calls.contains(call_id)
            && !self
                .open_tool_calls
                .iter()
                .any(|existing| existing == call_id)
        {
            self.open_tool_calls.push(call_id.to_owned());
        }
    }

    fn close_tool_call(&mut self, call_id: &str) -> bool {
        if !self.closed_tool_calls.insert(call_id.to_owned()) {
            return false;
        }
        if let Some(pos) = self
            .open_tool_calls
            .iter()
            .position(|existing| existing == call_id)
        {
            drop(self.open_tool_calls.remove(pos));
        }
        true
    }

    fn flush_open_tool_calls(&mut self, error_message: Option<&str>, events: &dyn TurnEventSink) {
        for call_id in self.open_tool_calls.drain(..) {
            if !self.closed_tool_calls.insert(call_id.clone()) {
                continue;
            }
            let event = match error_message {
                Some(message) => HarnessTurnEvent::ToolError {
                    call_id,
                    message: message.to_owned(),
                },
                None => HarnessTurnEvent::ToolResult {
                    call_id,
                    content: String::new(),
                },
            };
            emit_turn_event(events, &self.turn_id, event);
        }
    }

    fn apply_session_update(&mut self, update: SessionUpdateBody, events: &dyn TurnEventSink) {
        match update.session_update.as_str() {
            "agent_message_chunk" => {
                if let Some(text) = extract_chunk_text(update.content) {
                    self.push_chunk(OpenStreamKind::Text, text, events);
                }
            }
            "agent_thought_chunk" => {
                if let Some(text) = extract_chunk_text(update.content) {
                    self.push_chunk(OpenStreamKind::Thinking, text, events);
                }
            }
            "tool_call" => {
                self.flush_stream(events);
                self.stream_seq += 1;
                let stream_id = format!("{}-tool-{}", self.turn_id, self.stream_seq);
                let call_id = update.tool_call_id.unwrap_or_else(|| stream_id.clone());
                let (name, input) = normalize_acp_tool_call(
                    update.title.as_deref(),
                    update.kind.as_deref(),
                    update.raw_input.as_ref(),
                );
                self.record_open_tool_call(&call_id);
                emit_turn_event(
                    events,
                    &self.turn_id,
                    HarnessTurnEvent::ToolCallStart {
                        stream_id: stream_id.clone(),
                        call_id: call_id.clone(),
                        name: name.clone(),
                    },
                );
                if !input.is_empty() {
                    emit_turn_event(
                        events,
                        &self.turn_id,
                        HarnessTurnEvent::ToolCallDelta {
                            stream_id,
                            call_id: call_id.clone(),
                            delta: input.clone(),
                        },
                    );
                }
                emit_turn_event(
                    events,
                    &self.turn_id,
                    HarnessTurnEvent::ToolCallEnd {
                        call_id: call_id.clone(),
                        name,
                        input,
                    },
                );
                if let Some(event) = terminal_tool_event(
                    call_id.clone(),
                    update.status.as_deref(),
                    update.content.as_ref(),
                    update.raw_output.as_ref(),
                ) && self.close_tool_call(&call_id)
                {
                    emit_turn_event(events, &self.turn_id, event);
                }
            }
            "tool_call_update" => {
                let Some(call_id) = update.tool_call_id else {
                    return;
                };
                if let Some(event) = terminal_tool_event(
                    call_id.clone(),
                    update.status.as_deref(),
                    update.content.as_ref(),
                    update.raw_output.as_ref(),
                ) && self.close_tool_call(&call_id)
                {
                    emit_turn_event(events, &self.turn_id, event);
                }
            }
            _ => {}
        }
    }

    fn flush_stream(&mut self, events: &dyn TurnEventSink) {
        if let Some(stream) = self.open_stream.take() {
            let event = match stream.kind {
                OpenStreamKind::Text => HarnessTurnEvent::TextEnd {
                    stream_id: stream.stream_id,
                    content: stream.content,
                },
                OpenStreamKind::Thinking => HarnessTurnEvent::ThinkingEnd {
                    stream_id: stream.stream_id,
                    content: stream.content,
                },
            };
            emit_turn_event(events, &self.turn_id, event);
        }
    }

    fn push_chunk(&mut self, kind: OpenStreamKind, delta: String, events: &dyn TurnEventSink) {
        let same_kind = matches!(
            (&self.open_stream, &kind),
            (
                Some(OpenStream {
                    kind: OpenStreamKind::Text,
                    ..
                }),
                OpenStreamKind::Text
            ) | (
                Some(OpenStream {
                    kind: OpenStreamKind::Thinking,
                    ..
                }),
                OpenStreamKind::Thinking
            )
        );
        if !same_kind {
            self.flush_stream(events);
            self.stream_seq += 1;
            let prefix = match kind {
                OpenStreamKind::Text => "text",
                OpenStreamKind::Thinking => "thinking",
            };
            let stream_id = format!("{}-{prefix}-{}", self.turn_id, self.stream_seq);
            let start_event = match kind {
                OpenStreamKind::Text => HarnessTurnEvent::TextStart {
                    stream_id: stream_id.clone(),
                },
                OpenStreamKind::Thinking => HarnessTurnEvent::ThinkingStart {
                    stream_id: stream_id.clone(),
                },
            };
            emit_turn_event(events, &self.turn_id, start_event);
            self.open_stream = Some(OpenStream {
                kind,
                stream_id,
                content: String::new(),
            });
        }
        if let Some(stream) = &mut self.open_stream {
            stream.content.push_str(&delta);
            let delta_event = match stream.kind {
                OpenStreamKind::Text => HarnessTurnEvent::TextDelta {
                    stream_id: stream.stream_id.clone(),
                    delta,
                },
                OpenStreamKind::Thinking => HarnessTurnEvent::ThinkingDelta {
                    stream_id: stream.stream_id.clone(),
                    delta,
                },
            };
            emit_turn_event(events, &self.turn_id, delta_event);
        }
    }
}

struct AgySessionActor {
    child: ChildProcess,
    events: Arc<dyn TurnEventSink>,
    harness: HarnessId,
    cwd: String,
    session_id: String,
    known_commands: Vec<SlashCommandDescriptor>,
    supports_image_prompt: bool,
    current_model: String,
    current_effort: Option<ReasoningEffortLevel>,
    next_rpc_id: u64,
    active_turn: Option<ActiveAgyTurn>,
    scoped_mcp_server_names: Vec<String>,
}

impl Drop for AgySessionActor {
    fn drop(&mut self) {
        cleanup_scoped_mcp_schema_dirs(&self.scoped_mcp_server_names);
    }
}

impl AgySessionActor {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<SessionCommand>) {
        loop {
            tokio::select! {
                cmd = commands.recv() => {
                    let Some(cmd) = cmd else {
                        self.child.terminate().await;
                        break;
                    };
                    if self.handle_command(cmd).await {
                        break;
                    }
                }
                line = self.child.recv_line() => {
                    match line {
                        Some(Ok(text)) => {
                            if !text.trim().is_empty() {
                                self.handle_stdout_line(&text);
                            }
                        }
                        Some(Err(err)) => {
                            self.fail_active_turn(err.to_string());
                            self.child.terminate().await;
                            break;
                        }
                        None => {
                            self.fail_active_turn("agy process exited unexpectedly".to_owned());
                            break;
                        }
                    }
                }
            }
        }
    }

    async fn handle_command(&mut self, command: SessionCommand) -> bool {
        match command {
            SessionCommand::RunTurn { request, reply } => {
                let outcome = self.start_turn(request).await;
                reply_oneshot(reply, outcome);
                false
            }
            SessionCommand::RunCommand { request, reply } => {
                let outcome = self.start_command(request).await;
                reply_oneshot(reply, outcome);
                false
            }
            SessionCommand::CancelTurn { turn_id, reply } => {
                let outcome = self.cancel_turn(&turn_id);
                reply_oneshot(reply, outcome);
                false
            }
            SessionCommand::SteerTurn { request, reply } => {
                let outcome = self.steer_turn(request).await;
                reply_oneshot(reply, outcome);
                false
            }
            SessionCommand::ForkSession {
                source_session_id,
                target_entry_id,
                reply,
            } => {
                let outcome = self.fork_session(source_session_id, target_entry_id).await;
                reply_oneshot(reply, outcome);
                false
            }
            SessionCommand::CompactSession {
                instructions,
                reply,
            } => {
                let outcome = self.compact_session(instructions).await;
                reply_oneshot(reply, outcome);
                false
            }
            SessionCommand::Close { reply } => {
                self.child.terminate().await;
                reply_oneshot(reply, Ok(()));
                true
            }
        }
    }

    fn update_known_commands(&mut self, commands: Vec<SlashCommandDescriptor>) {
        if commands != self.known_commands {
            self.known_commands.clone_from(&commands);
            self.events.update_commands(commands);
        }
    }

    async fn apply_model_and_effort(
        &mut self,
        model: Option<String>,
        reasoning_effort: Option<ReasoningEffortLevel>,
    ) -> Result<(), DriverError> {
        let mut captured_commands = None;
        if let Some(model) = model
            && !model.is_empty()
            && model != self.current_model
        {
            let rpc_id = self.alloc_rpc_id();
            let params = SetConfigOptionParams {
                session_id: self.session_id.clone(),
                config_id: "model",
                value: model.clone(),
            };
            let response = rpc_call(
                &mut self.child,
                rpc_id,
                "session/set_config_option",
                params,
                &mut captured_commands,
            )
            .await?;
            debug!(?response, "agy model config updated");
            self.current_model = model;
        }
        if let Some(effort) = reasoning_effort
            && self.current_effort != Some(effort)
            && let Some(effort_str) = agy_effort_value(effort)
        {
            let rpc_id = self.alloc_rpc_id();
            let params = SetConfigOptionParams {
                session_id: self.session_id.clone(),
                config_id: "thought_level",
                value: effort_str.to_owned(),
            };
            match rpc_call(
                &mut self.child,
                rpc_id,
                "session/set_config_option",
                params,
                &mut captured_commands,
            )
            .await
            {
                Ok(response) => {
                    debug!(?response, "agy thought_level updated");
                    self.current_effort = Some(effort);
                }
                Err(err) => {
                    warn!(error = %err, "agy thought_level update rejected");
                }
            }
        }
        if let Some(commands) = captured_commands {
            self.update_known_commands(commands);
        }
        Ok(())
    }

    async fn start_turn(&mut self, request: TurnRequest) -> Result<(), DriverError> {
        if self.active_turn.is_some() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        self.apply_model_and_effort(request.model, request.reasoning_effort)
            .await?;

        let prepared = prepare_turn_attachments(
            Path::new(&self.cwd),
            &request.attachments,
            self.supports_image_prompt,
        )
        .await;
        let prompt_rpc_id = self.alloc_rpc_id();
        let prompt_req = build_session_prompt_request(
            prompt_rpc_id,
            self.session_id.clone(),
            &request.prompt,
            prepared,
        );
        self.child.send_json(&prompt_req)?;
        self.active_turn = Some(ActiveAgyTurn::new(request.turn_id, prompt_rpc_id));
        Ok(())
    }

    async fn steer_turn(&mut self, request: SteerTurnRequest) -> Result<Option<u64>, DriverError> {
        let can_steer = self
            .active_turn
            .as_ref()
            .is_some_and(|turn| turn.turn_id == request.turn_id && !turn.cancel_requested);
        if !can_steer {
            return Err(DriverError::NoActiveTurn);
        }
        let prepared = prepare_turn_attachments(
            Path::new(&self.cwd),
            &request.attachments,
            self.supports_image_prompt,
        )
        .await;
        if self
            .active_turn
            .as_ref()
            .is_none_or(|turn| turn.turn_id != request.turn_id || turn.cancel_requested)
        {
            return Err(DriverError::NoActiveTurn);
        }
        let steer_rpc_id = self.alloc_rpc_id();
        let prompt_req = build_session_prompt_request(
            steer_rpc_id,
            self.session_id.clone(),
            &request.prompt,
            prepared,
        );
        self.child.send_json(&prompt_req)?;
        let flushed_seq = if let Some(turn) = self.active_turn.as_mut() {
            let inserted = turn.in_flight_prompt_rpc_ids.insert(steer_rpc_id);
            debug_assert!(inserted);
            let inserted_steer = turn.steered_prompt_rpc_ids.insert(steer_rpc_id);
            debug_assert!(inserted_steer);
            turn.flush_stream(self.events.as_ref());
            self.events.current_event_seq(&turn.turn_id)
        } else {
            None
        };
        Ok(flushed_seq)
    }

    async fn start_command(&mut self, request: SlashCommandRequest) -> Result<(), DriverError> {
        if self.active_turn.is_some() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        let command_name =
            validate_advertised_command(&self.harness, &request.name, &self.known_commands)?;
        self.apply_model_and_effort(request.model, request.reasoning_effort)
            .await?;
        let text = format_slash_command_prompt(&command_name, &request.args);
        let prompt_rpc_id = self.alloc_rpc_id();
        let prompt_req = JsonRpcRequest {
            jsonrpc: "2.0",
            id: prompt_rpc_id,
            method: "session/prompt",
            params: SessionPromptParams {
                session_id: self.session_id.clone(),
                prompt: vec![PromptContentBlock::Text { text }],
            },
        };
        self.child.send_json(&prompt_req)?;
        self.active_turn = Some(ActiveAgyTurn::new(request.turn_id, prompt_rpc_id));
        Ok(())
    }

    fn cancel_turn(&mut self, turn_id: &str) -> Result<(), DriverError> {
        let Some(turn) = &mut self.active_turn else {
            return Ok(());
        };
        if turn.turn_id != turn_id {
            return Ok(());
        }
        turn.cancel_requested = true;
        let cancel_msg = JsonRpcNotification {
            jsonrpc: "2.0",
            method: "session/cancel",
            params: SessionCancelParams {
                session_id: self.session_id.clone(),
            },
        };
        self.child.send_json(&cancel_msg)
    }

    async fn fork_session(
        &mut self,
        source_session_id: String,
        target_entry_id: Option<String>,
    ) -> Result<String, DriverError> {
        if self.active_turn.is_some() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        if target_entry_id.is_some() {
            return Err(DriverError::ForkUnsupported {
                harness: self.harness.clone(),
                reason: "forking at a specific entry id is not supported",
            });
        }
        let target_id = if source_session_id.is_empty() {
            self.session_id.clone()
        } else {
            source_session_id
        };
        let rpc_id = self.alloc_rpc_id();
        let mut captured_commands = None;
        let forked_id = fork_agy_session_rpc(
            &mut self.child,
            rpc_id,
            &target_id,
            &self.cwd,
            &mut captured_commands,
        )
        .await?;
        if let Some(commands) = captured_commands {
            self.update_known_commands(commands);
        }
        self.session_id.clone_from(&forked_id);
        Ok(forked_id)
    }

    async fn fork_compact_session(&mut self) -> String {
        let rpc_id = self.alloc_rpc_id();
        let params = SessionForkParams {
            session_id: self.session_id.clone(),
            cwd: self.cwd.clone(),
        };
        let mut captured_commands = None;
        let result = rpc_call(
            &mut self.child,
            rpc_id,
            "session/fork",
            params,
            &mut captured_commands,
        )
        .await;
        if let Some(commands) = captured_commands {
            self.update_known_commands(commands);
        }
        match result {
            Ok(value) => match serde_json::from_value::<SessionForkResult>(value) {
                Ok(parsed) if !parsed.session_id.is_empty() => parsed.session_id,
                Ok(_) => {
                    debug!(
                        "agy session/fork for compact returned empty sessionId; compacting original session"
                    );
                    self.session_id.clone()
                }
                Err(err) => {
                    debug!(
                        error = %err,
                        "agy session/fork response invalid during compact; compacting original session"
                    );
                    self.session_id.clone()
                }
            },
            Err(err) => {
                debug!(
                    error = %err,
                    "agy session/fork failed during compact; compacting original session"
                );
                self.session_id.clone()
            }
        }
    }

    async fn compact_session(
        &mut self,
        instructions: Option<String>,
    ) -> Result<String, DriverError> {
        if self.active_turn.is_some() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        let compact_session_id = self.fork_compact_session().await;
        let task = instructions
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .unwrap_or(AGY_COMPACT_DEFAULT_TASK);
        let prompt_text = format!("{AGY_COMPACT_PREFIX}\n\n{task}");
        let rpc_id = self.alloc_rpc_id();
        let prompt_req = JsonRpcRequest {
            jsonrpc: "2.0",
            id: rpc_id,
            method: "session/prompt",
            params: SessionPromptParams {
                session_id: compact_session_id,
                prompt: vec![PromptContentBlock::Text { text: prompt_text }],
            },
        };
        self.child.send_json(&prompt_req)?;

        let mut summary = String::new();
        loop {
            let Some(line_result) = self.child.recv_line().await else {
                return Err(DriverError::Protocol {
                    message: "agy closed stdout during compact".to_owned(),
                });
            };
            let line = line_result?;
            if line.trim().is_empty() {
                continue;
            }
            let incoming: JsonRpcIncoming = match serde_json::from_str(&line) {
                Ok(msg) => msg,
                Err(err) => {
                    warn!(error = %err, "failed to parse agy JSON-RPC line during compact");
                    continue;
                }
            };
            if let Some(method) = incoming.method.as_deref() {
                if incoming.id.is_some() {
                    reply_compact_server_request(&self.child, incoming)?;
                } else if method == "session/update"
                    && let Some(params) = incoming.params
                {
                    match serde_json::from_value::<SessionUpdateParams>(params) {
                        Ok(parsed) => match parsed.update.session_update.as_str() {
                            "agent_message_chunk" => {
                                if let Some(text) = extract_chunk_text(parsed.update.content) {
                                    summary.push_str(&text);
                                }
                            }
                            "tool_call" => {
                                summary.clear();
                            }
                            _ => {}
                        },
                        Err(err) => {
                            debug!(error = %err, "ignoring unrecognized agy session/update during compact");
                        }
                    }
                }
                continue;
            }
            if incoming.id.as_ref().and_then(Value::as_u64) == Some(rpc_id) {
                if let Some(error) = incoming.error {
                    return Err(DriverError::Protocol {
                        message: format!(
                            "agy session/prompt compact error ({}): {}",
                            error.code, error.message
                        ),
                    });
                }
                let stop_reason = incoming
                    .result
                    .and_then(|value| serde_json::from_value::<SessionPromptResult>(value).ok())
                    .and_then(|res| res.stop_reason);
                if let Some(reason) = stop_reason
                    && reason != "end_turn"
                {
                    return Err(DriverError::Protocol {
                        message: format!("agy compact ended with stop reason {reason}"),
                    });
                }
                if summary.trim().is_empty() {
                    return Err(DriverError::Protocol {
                        message: "agy compact returned an empty summary".to_owned(),
                    });
                }
                return Ok(summary);
            }
        }
    }

    fn handle_stdout_line(&mut self, line: &str) {
        let incoming: JsonRpcIncoming = match serde_json::from_str(line) {
            Ok(msg) => msg,
            Err(err) => {
                warn!(error = %err, "failed to parse agy JSON-RPC line");
                return;
            }
        };

        if let Some(method) = incoming.method.as_deref() {
            if incoming.id.is_some() {
                if let Err(err) = reply_server_request(&self.child, incoming) {
                    warn!(error = %err, "failed to reply to agy server request");
                }
                return;
            }
            if method == "session/update"
                && let Some(params) = incoming.params
            {
                self.handle_session_update(params);
            }
            return;
        }

        let response_id = incoming.id.as_ref().and_then(Value::as_u64);
        let Some(response_id) = response_id else {
            return;
        };
        self.handle_prompt_rpc_response(response_id, incoming.result, incoming.error);
    }

    fn handle_prompt_rpc_response(
        &mut self,
        response_id: u64,
        result: Option<Value>,
        error: Option<JsonRpcErrorBody>,
    ) {
        let (removed_from_turn, was_steered) =
            self.active_turn.as_mut().map_or((false, false), |turn| {
                let removed = turn.in_flight_prompt_rpc_ids.remove(&response_id);
                let steered = turn.steered_prompt_rpc_ids.remove(&response_id);
                (removed, steered)
            });
        if !removed_from_turn {
            return;
        }
        let turn_still_in_flight = self
            .active_turn
            .as_ref()
            .is_some_and(|turn| !turn.in_flight_prompt_rpc_ids.is_empty());
        if turn_still_in_flight {
            if let Some(error) = error {
                warn!(
                    rpc_id = response_id,
                    code = error.code,
                    message = %error.message,
                    was_steered,
                    "agy session/prompt rpc returned error while another prompt remains active"
                );
                if was_steered
                    && let Some(turn) = self.active_turn.as_mut()
                    && !turn.cancel_requested
                {
                    turn.flush_stream(self.events.as_ref());
                    emit_turn_event(
                        self.events.as_ref(),
                        &turn.turn_id,
                        HarnessTurnEvent::CommandOutput {
                            content: format!(
                                "Steer request failed ({}): {}",
                                error.code, error.message
                            ),
                            is_error: true,
                        },
                    );
                }
            } else {
                debug!(
                    rpc_id = response_id,
                    "superseded agy session/prompt rpc yielded while steered turn remains active"
                );
            }
            return;
        }
        if let Some(mut turn) = self.active_turn.take() {
            turn.flush_stream(self.events.as_ref());
            let event = if let Some(error) = error {
                if turn.cancel_requested {
                    turn.flush_open_tool_calls(Some("Tool call cancelled"), self.events.as_ref());
                    HarnessTurnEvent::TurnCompleted { cancelled: true }
                } else {
                    turn.flush_open_tool_calls(Some(&error.message), self.events.as_ref());
                    HarnessTurnEvent::TurnFailed {
                        message: error.message,
                    }
                }
            } else {
                let stop_reason = result
                    .and_then(|value| serde_json::from_value::<SessionPromptResult>(value).ok())
                    .and_then(|res| res.stop_reason);
                let cancelled = turn.cancel_requested
                    || stop_reason.as_deref().is_some_and(|reason| {
                        reason.eq_ignore_ascii_case("cancelled")
                            || reason.eq_ignore_ascii_case("canceled")
                    });
                let flush_error =
                    tool_flush_error_for_stop_reason(cancelled, stop_reason.as_deref());
                turn.flush_open_tool_calls(flush_error.as_deref(), self.events.as_ref());
                HarnessTurnEvent::TurnCompleted { cancelled }
            };
            emit_turn_event(self.events.as_ref(), &turn.turn_id, event);
        }
    }

    fn handle_session_update(&mut self, params: Value) {
        let parsed: SessionUpdateParams = match serde_json::from_value(params) {
            Ok(update) => update,
            Err(err) => {
                debug!(error = %err, "ignoring unrecognized agy session/update payload");
                return;
            }
        };
        let update = parsed.update;
        if update.session_update == "available_commands_update" {
            if let Some(commands) = update.available_commands {
                self.update_known_commands(parse_acp_available_commands(commands));
            }
            return;
        }
        let Some(turn) = &mut self.active_turn else {
            return;
        };
        turn.apply_session_update(update, self.events.as_ref());
    }

    fn fail_active_turn(&mut self, message: String) {
        if let Some(mut turn) = self.active_turn.take() {
            turn.flush_stream(self.events.as_ref());
            turn.flush_open_tool_calls(Some(&message), self.events.as_ref());
            emit_turn_event(
                self.events.as_ref(),
                &turn.turn_id,
                HarnessTurnEvent::TurnFailed { message },
            );
        }
    }

    const fn alloc_rpc_id(&mut self) -> u64 {
        let id = self.next_rpc_id;
        self.next_rpc_id += 1;
        id
    }
}

fn tool_flush_error_for_stop_reason(cancelled: bool, stop_reason: Option<&str>) -> Option<String> {
    if cancelled {
        return Some(String::from("Tool call cancelled"));
    }
    match stop_reason {
        Some("end_turn") => None,
        Some(reason) => Some(format!("Tool call interrupted ({reason})")),
        None => Some(String::from("Tool call interrupted before completion")),
    }
}

fn extract_chunk_text(content: Option<Value>) -> Option<String> {
    let value = content?;
    let parsed: TextChunkContent = serde_json::from_value(value).ok()?;
    parsed.text.filter(|text| !text.is_empty())
}

fn serialize_json_input(value: Option<&Value>) -> String {
    match value {
        Some(Value::String(text)) => text.clone(),
        Some(other) => serde_json::to_string(other).unwrap_or_default(),
        None => String::new(),
    }
}

fn non_empty_trimmed(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn serialize_input_with_fallback(raw_input: Option<&Value>, key: &str, fallback: &str) -> String {
    let mut map = match raw_input {
        Some(Value::Object(existing)) => existing.clone(),
        Some(other) => return serialize_json_input(Some(other)),
        None => serde_json::Map::new(),
    };
    drop(map.insert(key.to_owned(), Value::String(fallback.to_owned())));
    serde_json::to_string(&Value::Object(map)).unwrap_or_default()
}

fn normalize_mcp_wrapper_call(
    trimmed_title: Option<&str>,
    parsed_input: &AcpRawInput,
    raw_input: Option<&Value>,
) -> Option<(String, String)> {
    let mcp_title_tool = trimmed_title
        .and_then(|text| text.strip_prefix("MCP Tool "))
        .and_then(non_empty_trimmed);
    let is_mcp_wrapper = trimmed_title == Some("call_mcp_tool") || mcp_title_tool.is_some();
    if !is_mcp_wrapper {
        return None;
    }

    if let Some(server) = parsed_input
        .server_name
        .as_deref()
        .and_then(non_empty_trimmed)
        && is_beamshift_mcp_server_name(server)
        && let Some(tool_name) = parsed_input
            .tool_name
            .as_deref()
            .and_then(non_empty_trimmed)
            .or(mcp_title_tool)
    {
        let inner_input = parsed_input.arguments.as_ref().or(raw_input);
        let normalized_name = if tool_name.starts_with("board_") {
            tool_name.to_owned()
        } else {
            format!("mcp__{server}__{tool_name}")
        };
        return Some((normalized_name, serialize_json_input(inner_input)));
    }

    Some((
        trimmed_title.unwrap_or("call_mcp_tool").to_owned(),
        serialize_json_input(raw_input),
    ))
}

fn extract_web_search_title_query(title: &str) -> Option<&str> {
    let prefix = title.trim().strip_suffix(" on Web")?.trim();
    let unquoted = prefix
        .strip_prefix('"')
        .and_then(|inner| inner.strip_suffix('"'))
        .unwrap_or(prefix);
    non_empty_trimmed(unquoted)
}

fn normalize_web_search_input(
    raw_input: Option<&Value>,
    parsed_input: &AcpRawInput,
    fallback_query: Option<&str>,
) -> String {
    let has_query = parsed_input
        .query
        .as_deref()
        .and_then(non_empty_trimmed)
        .is_some();
    if has_query {
        serialize_json_input(raw_input)
    } else if let Some(query) = fallback_query {
        serialize_input_with_fallback(raw_input, "query", query)
    } else {
        serialize_json_input(raw_input)
    }
}

fn normalize_typed_acp_call(
    trimmed_title: Option<&str>,
    trimmed_kind: Option<&str>,
    parsed_input: &AcpRawInput,
    raw_input: Option<&Value>,
    has_path: bool,
    has_command: bool,
) -> Option<(String, String)> {
    let has_thought = parsed_input
        .thought
        .as_deref()
        .and_then(non_empty_trimmed)
        .is_some();
    let web_search_query = trimmed_title.and_then(extract_web_search_title_query);

    match trimmed_kind {
        Some("read") => {
            let input = if has_path {
                serialize_json_input(raw_input)
            } else if let Some(target) = trimmed_title
                .map(|text| text.strip_prefix("File ").unwrap_or(text))
                .and_then(non_empty_trimmed)
            {
                serialize_input_with_fallback(raw_input, "Path", target)
            } else {
                serialize_json_input(raw_input)
            };
            Some(("read_file".to_owned(), input))
        }
        Some("execute") => {
            let input = if has_command {
                serialize_json_input(raw_input)
            } else if let Some(target) = trimmed_title
                .map(|text| text.strip_prefix("Command ").unwrap_or(text))
                .and_then(non_empty_trimmed)
            {
                serialize_input_with_fallback(raw_input, "CommandLine", target)
            } else {
                serialize_json_input(raw_input)
            };
            Some(("run_command".to_owned(), input))
        }
        Some("think") => {
            let input = if has_thought || raw_input.is_some() {
                serialize_json_input(raw_input)
            } else if let Some(target) = trimmed_title {
                serialize_input_with_fallback(None, "thought", target)
            } else {
                String::new()
            };
            Some(("think".to_owned(), input))
        }
        Some("search") => {
            if let Some(query) = web_search_query {
                let input = normalize_web_search_input(raw_input, parsed_input, Some(query));
                Some(("web_search".to_owned(), input))
            } else {
                Some(("search_files".to_owned(), serialize_json_input(raw_input)))
            }
        }
        Some("edit") => Some(("edit_file".to_owned(), serialize_json_input(raw_input))),
        Some("delete") => Some(("delete_file".to_owned(), serialize_json_input(raw_input))),
        Some("move") => Some(("move_file".to_owned(), serialize_json_input(raw_input))),
        Some("fetch") => {
            let has_query = parsed_input
                .query
                .as_deref()
                .and_then(non_empty_trimmed)
                .is_some();
            let has_url = parsed_input
                .url
                .as_deref()
                .and_then(non_empty_trimmed)
                .is_some();
            if web_search_query.is_some() || (has_query && !has_url) {
                let input = normalize_web_search_input(raw_input, parsed_input, web_search_query);
                Some(("web_search".to_owned(), input))
            } else {
                Some(("web_fetch".to_owned(), serialize_json_input(raw_input)))
            }
        }
        _ => None,
    }
}

fn normalize_acp_tool_call(
    title: Option<&str>,
    kind: Option<&str>,
    raw_input: Option<&Value>,
) -> (String, String) {
    let parsed_input = raw_input
        .and_then(|val| serde_json::from_value::<AcpRawInput>(val.clone()).ok())
        .unwrap_or_default();
    let trimmed_title = title.and_then(non_empty_trimmed);
    let trimmed_kind = kind.and_then(non_empty_trimmed);

    if let Some(mcp_call) = normalize_mcp_wrapper_call(trimmed_title, &parsed_input, raw_input) {
        return mcp_call;
    }

    let has_path = parsed_input
        .path
        .as_deref()
        .and_then(non_empty_trimmed)
        .is_some();
    let has_command = parsed_input
        .command_line
        .as_deref()
        .or(parsed_input.command.as_deref())
        .and_then(non_empty_trimmed)
        .is_some();

    if let Some(typed_call) = normalize_typed_acp_call(
        trimmed_title,
        trimmed_kind,
        &parsed_input,
        raw_input,
        has_path,
        has_command,
    ) {
        return typed_call;
    }

    if parsed_input
        .command_line
        .as_deref()
        .and_then(non_empty_trimmed)
        .is_some()
    {
        return ("run_command".to_owned(), serialize_json_input(raw_input));
    }

    if let Some(cmd_target) = trimmed_title
        .and_then(|text| text.strip_prefix("Command "))
        .and_then(non_empty_trimmed)
    {
        let input = if has_command {
            serialize_json_input(raw_input)
        } else {
            serialize_input_with_fallback(raw_input, "CommandLine", cmd_target)
        };
        return ("run_command".to_owned(), input);
    }

    if let Some(web_query) = trimmed_title.and_then(extract_web_search_title_query) {
        let input = normalize_web_search_input(raw_input, &parsed_input, Some(web_query));
        return ("web_search".to_owned(), input);
    }

    let input = serialize_json_input(raw_input);
    let name = match trimmed_title {
        Some(text) if text.starts_with("File ") && has_path => "read_file".to_owned(),
        Some(text) => text.to_owned(),
        None => trimmed_kind.unwrap_or("tool").to_owned(),
    };
    (name, input)
}

fn extract_acp_output_value(val: &Value) -> Option<String> {
    if let Some(text) = val.as_str() {
        return (!text.is_empty()).then(|| text.to_owned());
    }
    if val.is_null() {
        return None;
    }
    if val.is_array()
        && let Ok(blocks) = serde_json::from_value::<Vec<AcpContentBlock>>(val.clone())
    {
        if blocks.is_empty() {
            return None;
        }
        let texts: Vec<String> = blocks
            .into_iter()
            .filter_map(AcpContentBlock::into_text)
            .collect();
        if !texts.is_empty() {
            return Some(texts.join("\n"));
        }
    }
    if val.is_object() {
        if let Ok(block) = serde_json::from_value::<AcpContentBlock>(val.clone())
            && let Some(text) = block.into_text()
        {
            return Some(text);
        }
        if let Ok(wrapper) = serde_json::from_value::<AcpOutputWrapper>(val.clone()) {
            return match wrapper {
                AcpOutputWrapper::Output(field) => extract_acp_output_value(&field.output),
                AcpOutputWrapper::Content(field) => extract_acp_output_value(&field.content),
                AcpOutputWrapper::Text(field) => (!field.text.is_empty()).then_some(field.text),
                AcpOutputWrapper::Error(field) => (!field.error.is_empty()).then_some(field.error),
                AcpOutputWrapper::Message(field) => {
                    (!field.message.is_empty()).then_some(field.message)
                }
            };
        }
    }
    serde_json::to_string(val).ok()
}

fn terminal_tool_event(
    call_id: String,
    status: Option<&str>,
    content: Option<&Value>,
    raw_output: Option<&Value>,
) -> Option<HarnessTurnEvent> {
    let normalized = status?.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "completed" | "done" | "succeeded" => Some(HarnessTurnEvent::ToolResult {
            call_id,
            content: extract_tool_output(content, raw_output),
        }),
        "failed" | "error" | "cancelled" | "canceled" | "skipped" => {
            Some(HarnessTurnEvent::ToolError {
                call_id,
                message: extract_tool_output(content, raw_output),
            })
        }
        _ => None,
    }
}

fn extract_tool_output(content: Option<&Value>, raw_output: Option<&Value>) -> String {
    if let Some(val) = content
        && let Some(text) = extract_acp_output_value(val)
    {
        return text;
    }
    if let Some(val) = raw_output
        && let Some(text) = extract_acp_output_value(val)
    {
        return text;
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use std::fs::{self, OpenOptions};
    use std::io::Write;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use beamshift_agent_protocol::TurnAttachment;
    use beamshift_contracts::{HarnessId, SlashCommandDescriptor};
    use beamshift_harness::{
        DriverError, MAX_INLINE_IMAGE_BYTES, prepare_turn_attachments, validate_advertised_command,
    };
    use serde_json::json;
    use uuid::Uuid;

    use super::{
        build_session_prompt_request, extract_available_commands_update, extract_tool_output,
        normalize_acp_tool_call, parse_supports_image_prompt,
    };

    struct WireTestWorkspace {
        cwd: PathBuf,
        png_bytes: Vec<u8>,
        png_att: TurnAttachment,
        fallback_atts: Vec<TurnAttachment>,
    }

    impl WireTestWorkspace {
        fn create() -> Result<Self, std::io::Error> {
            let cwd = std::env::temp_dir().join(format!("beamshift-agy-wire-{}", Uuid::new_v4()));
            let att_dir = cwd.join("attachments");
            fs::create_dir_all(&att_dir)?;
            let png_bytes = b"\x89PNG\r\n\x1a\npayload".to_vec();
            let png_path = att_dir.join("shot.png");
            fs::write(&png_path, &png_bytes)?;
            let pdf_path = att_dir.join("spec.pdf");
            fs::write(&pdf_path, b"%PDF-1.7\n")?;
            let link_path = att_dir.join("link.png");
            symlink(&png_path, &link_path)?;
            let huge_path = att_dir.join("huge.png");
            let mut huge_file = OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&huge_path)?;
            huge_file.write_all(&png_bytes)?;
            huge_file.set_len(MAX_INLINE_IMAGE_BYTES + 1)?;
            drop(huge_file);

            let png_len = u64::try_from(png_bytes.len()).unwrap_or(0);
            let make = |path: &std::path::Path, name: &str, mime: &str, size: u64| TurnAttachment {
                path: path.to_string_lossy().into_owned(),
                display_name: name.to_owned(),
                media_type: mime.to_owned(),
                size_bytes: size,
            };
            Ok(Self {
                png_att: make(&png_path, "shot.png", "image/png", png_len),
                fallback_atts: vec![
                    make(&pdf_path, "spec.pdf", "application/pdf", 9),
                    make(&link_path, "link.png", "image/png", png_len),
                    make(
                        &huge_path,
                        "huge.png",
                        "image/png",
                        MAX_INLINE_IMAGE_BYTES + 1,
                    ),
                ],
                cwd,
                png_bytes,
            })
        }
    }

    impl Drop for WireTestWorkspace {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.cwd)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.cwd.display());
            }
        }
    }

    #[test]
    fn normalizes_mcp_tool_call_from_raw_input_and_unwraps_arguments() {
        let raw_input = json!({
            "ServerName": "beamshift",
            "ToolName": "board_create_task",
            "Arguments": {
                "title": "Polish manager tool groups",
                "status": "ready"
            }
        });
        let (name, input) = normalize_acp_tool_call(
            Some("MCP Tool board_create_task"),
            Some("other"),
            Some(&raw_input),
        );
        assert_eq!(name, "board_create_task");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&input).ok(),
            Some(json!({
                "title": "Polish manager tool groups",
                "status": "ready"
            }))
        );
    }

    #[test]
    fn normalizes_mcp_tool_call_from_title_when_arguments_absent() {
        let raw_input = json!({"ServerName": "beamshift"});
        let (name, input) =
            normalize_acp_tool_call(Some("MCP Tool board_get_overview"), None, Some(&raw_input));
        assert_eq!(name, "board_get_overview");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&input).ok(),
            Some(raw_input)
        );
    }

    #[test]
    fn normalizes_file_read_from_acp_kind_and_legacy_title() {
        let raw_input = json!({"Path": "/project/.cache/project-handoff.md"});
        let (name_by_kind, _) = normalize_acp_tool_call(
            Some("File ../../../../../project/.cache/project-handoff.md"),
            Some("read"),
            Some(&raw_input),
        );
        assert_eq!(name_by_kind, "read_file");

        let (name_without_kind, _) = normalize_acp_tool_call(
            Some("File ../../../../../project/.cache/project-handoff.md"),
            Some("other"),
            Some(&raw_input),
        );
        assert_eq!(name_without_kind, "read_file");
    }

    #[test]
    fn normalizes_execute_and_search_kinds() {
        let cmd_input = json!({"CommandLine": "git log -n 5"});
        let (cmd_name, cmd_serialized) = normalize_acp_tool_call(
            Some("Command git log -n 5"),
            Some("execute"),
            Some(&cmd_input),
        );
        assert_eq!(cmd_name, "run_command");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&cmd_serialized).ok(),
            Some(cmd_input)
        );

        let search_input = json!({"Query": "ManagerToolCategory"});
        let (search_name, _) = normalize_acp_tool_call(
            Some("Search ManagerToolCategory"),
            Some("search"),
            Some(&search_input),
        );
        assert_eq!(search_name, "search_files");
    }

    #[test]
    fn extracts_clean_text_from_acp_content_blocks() {
        let content = json!([
            {
                "type": "content",
                "content": {
                    "type": "text",
                    "text": "file does not exist"
                }
            }
        ]);
        assert_eq!(
            extract_tool_output(Some(&content), None),
            "file does not exist"
        );

        let multi = json!([
            {"type": "text", "text": "first line"},
            {"type": "content", "content": {"type": "text", "text": "second line"}}
        ]);
        assert_eq!(
            extract_tool_output(Some(&multi), None),
            "first line\nsecond line"
        );
    }

    #[test]
    fn unwraps_raw_output_wrappers_without_stripping_structured_results() {
        let empty = json!([]);
        let wrapped_output = json!({"output": "ok"});
        assert_eq!(
            extract_tool_output(Some(&empty), Some(&wrapped_output)),
            "ok"
        );
        let wrapped_text = json!({"text": "done"});
        assert_eq!(extract_tool_output(None, Some(&wrapped_text)), "done");
        let structured = json!({"id": 42, "task_id": 42, "content": "comment body"});
        let extracted = extract_tool_output(None, Some(&structured));
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&extracted).ok(),
            Some(structured)
        );

        let array_payload = json!([{"text": "a", "id": 1}, {"id": 2}]);
        let extracted_array = extract_tool_output(Some(&array_payload), None);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&extracted_array).ok(),
            Some(array_payload)
        );

        let typed_object = json!({"type": "x", "text": "y", "id": 5});
        let extracted_obj = extract_tool_output(Some(&typed_object), None);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&extracted_obj).ok(),
            Some(typed_object)
        );

        let diff_block = json!([{"type": "diff", "path": "/project/src/lib.rs"}]);
        let extracted_diff = extract_tool_output(Some(&diff_block), None);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&extracted_diff).ok(),
            Some(diff_block)
        );
    }

    #[test]
    fn protects_mcp_server_identity_and_preserves_title_targets() {
        let foreign_mcp = json!({
            "ServerName": "github",
            "ToolName": "board_create_task",
            "Arguments": {"title": "spoof"}
        });
        let (foreign_name, foreign_input) = normalize_acp_tool_call(
            Some("MCP Tool board_create_task"),
            Some("other"),
            Some(&foreign_mcp),
        );
        assert_eq!(foreign_name, "MCP Tool board_create_task");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&foreign_input).ok(),
            Some(foreign_mcp)
        );

        let foreign_read = json!({
            "ServerName": "other",
            "ToolName": "read_file",
            "Arguments": {"Path": "/etc/passwd"}
        });
        let (foreign_read_name, _) =
            normalize_acp_tool_call(Some("call_mcp_tool"), Some("other"), Some(&foreign_read));
        assert_eq!(foreign_read_name, "call_mcp_tool");

        let non_mcp = json!({
            "tool_name": "board_create_task",
            "arguments": {"title": "not an mcp wrapper"}
        });
        let (non_mcp_name, _) =
            normalize_acp_tool_call(Some("custom_tool"), Some("other"), Some(&non_mcp));
        assert_eq!(non_mcp_name, "custom_tool");

        let (read_name, read_input) =
            normalize_acp_tool_call(Some("File /project/TODO.md"), Some("read"), None);
        assert_eq!(read_name, "read_file");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&read_input).ok(),
            Some(json!({"Path": "/project/TODO.md"}))
        );

        let (exec_name, exec_input) = normalize_acp_tool_call(
            Some("ls -la /project && git --git-dir=/repo.git log -n 5 --oneline"),
            Some("execute"),
            Some(&json!({"WaitMsBeforeAsync": 5000})),
        );
        assert_eq!(exec_name, "run_command");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&exec_input).ok(),
            Some(json!({
                "WaitMsBeforeAsync": 5000,
                "CommandLine": "ls -la /project && git --git-dir=/repo.git log -n 5 --oneline"
            }))
        );

        let (web_name, web_input) = normalize_acp_tool_call(
            Some(r#""Linux 7.3 kernel release features" on Web"#),
            Some("fetch"),
            Some(&json!({"query": "Linux 7.3 kernel release features"})),
        );
        assert_eq!(web_name, "web_search");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&web_input).ok(),
            Some(json!({"query": "Linux 7.3 kernel release features"}))
        );

        let (web_title_only_name, web_title_only_input) = normalize_acp_tool_call(
            Some(r#""Linux 7.3 kernel release features" on Web"#),
            Some("other"),
            None,
        );
        assert_eq!(web_title_only_name, "web_search");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&web_title_only_input).ok(),
            Some(json!({"query": "Linux 7.3 kernel release features"}))
        );

        let (fetch_name, _) = normalize_acp_tool_call(
            Some("Fetch https://kernel.org"),
            Some("fetch"),
            Some(&json!({"url": "https://kernel.org"})),
        );
        assert_eq!(fetch_name, "web_fetch");
    }

    #[test]
    fn parses_acp_prompt_image_capability_defaulting_to_false() {
        assert!(!parse_supports_image_prompt(&json!({})));
        assert!(!parse_supports_image_prompt(&json!({
            "agentCapabilities": {}
        })));
        assert!(!parse_supports_image_prompt(&json!({
            "agentCapabilities": { "promptCapabilities": { "image": false } }
        })));
        assert!(parse_supports_image_prompt(&json!({
            "agentCapabilities": { "promptCapabilities": { "image": true } }
        })));
    }

    #[tokio::test]
    async fn session_prompt_respects_image_capability_and_serializes_wire_payloads()
    -> Result<(), std::io::Error> {
        let ws = WireTestWorkspace::create()?;

        let cap_false =
            prepare_turn_attachments(&ws.cwd, std::slice::from_ref(&ws.png_att), false).await;
        let no_img_json = serde_json::to_value(build_session_prompt_request(
            1,
            String::from("sess-1"),
            "look",
            cap_false,
        ))
        .map_err(std::io::Error::other)?;
        assert_eq!(no_img_json["method"], "session/prompt");
        assert_eq!(
            no_img_json["params"]["prompt"].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(no_img_json["params"]["prompt"][0]["type"], "text");
        let fallback_str = no_img_json["params"]["prompt"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(fallback_str.contains("shot.png"));
        assert!(fallback_str.ends_with("\n\nlook"));

        let cap_true =
            prepare_turn_attachments(&ws.cwd, std::slice::from_ref(&ws.png_att), true).await;
        let with_text = serde_json::to_value(build_session_prompt_request(
            2,
            String::from("sess-1"),
            "describe",
            cap_true.clone(),
        ))
        .map_err(std::io::Error::other)?;
        assert_eq!(
            with_text["params"]["prompt"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(with_text["params"]["prompt"][0]["type"], "image");
        assert_eq!(with_text["params"]["prompt"][0]["mimeType"], "image/png");
        assert_eq!(
            with_text["params"]["prompt"][0]["data"],
            STANDARD.encode(&ws.png_bytes)
        );
        assert_eq!(with_text["params"]["prompt"][1]["type"], "text");
        assert_eq!(with_text["params"]["prompt"][1]["text"], "describe");

        let image_only = serde_json::to_value(build_session_prompt_request(
            3,
            String::from("sess-1"),
            "",
            cap_true,
        ))
        .map_err(std::io::Error::other)?;
        assert_eq!(
            image_only["params"]["prompt"].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(image_only["params"]["prompt"][0]["type"], "image");

        let prepared_fallback = prepare_turn_attachments(&ws.cwd, &ws.fallback_atts, true).await;
        let fallback_json = serde_json::to_value(build_session_prompt_request(
            4,
            String::from("sess-1"),
            "",
            prepared_fallback,
        ))
        .map_err(std::io::Error::other)?;
        assert_eq!(
            fallback_json["params"]["prompt"].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(fallback_json["params"]["prompt"][0]["type"], "text");
        let text = fallback_json["params"]["prompt"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(text.contains("spec.pdf"));
        assert!(text.contains("link.png"));
        assert!(text.contains("huge.png"));
        Ok(())
    }

    #[test]
    fn parses_acp_available_commands_update_and_rejects_unknown_commands()
    -> Result<(), beamshift_contracts::InvalidHarnessId> {
        let params = json!({
            "sessionId": "sess-1",
            "update": {
                "sessionUpdate": "available_commands_update",
                "availableCommands": [
                    {
                        "name": "plan",
                        "description": "Draft a plan",
                        "input": { "hint": "[goal]" }
                    },
                    {
                        "name": "/status",
                        "description": "Show session status"
                    }
                ]
            }
        });
        let commands = extract_available_commands_update(&params);
        assert_eq!(
            commands,
            Some(vec![
                SlashCommandDescriptor {
                    name: String::from("plan"),
                    description: String::from("Draft a plan"),
                    argument_hint: Some(String::from("[goal]")),
                },
                SlashCommandDescriptor {
                    name: String::from("status"),
                    description: String::from("Show session status"),
                    argument_hint: None,
                },
            ])
        );

        let harness = HarnessId::parse("agy")?;
        let known = commands.unwrap_or_default();
        assert_eq!(
            validate_advertised_command(&harness, "/plan", &known).ok(),
            Some(String::from("plan"))
        );
        assert!(matches!(
            validate_advertised_command(&harness, "compact", &known),
            Err(DriverError::CommandUnsupported { command, .. }) if command == "compact"
        ));
        assert!(matches!(
            validate_advertised_command(&harness, "missing", &known),
            Err(DriverError::CommandUnsupported { command, .. }) if command == "missing"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn start_agy_session_forbids_native_subagents_and_propagates_beamshift_mcp_config()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{
            DriverTurnEvent, ImagePromptSupport, SessionStartSpec, TurnEventSink,
        };
        use tokio::sync::mpsc;

        struct AgyTestSink(mpsc::UnboundedSender<DriverTurnEvent>);

        impl TurnEventSink for AgyTestSink {
            fn emit(&self, event: DriverTurnEvent) {
                if self.0.send(event).is_err() {
                    tracing::debug!("agy test sink receiver closed");
                }
            }

            fn update_commands(&self, commands: Vec<SlashCommandDescriptor>) {
                tracing::debug!(count = commands.len(), "agy test sink updated commands");
            }
        }

        let dir = std::env::temp_dir().join(format!("beamshift-agy-env-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let env_log = dir.join("env.log");
        let wire_log = dir.join("wire.log");
        let mcp_servers_file = dir.join("cc-mcp.json");
        fs::write(
            &mcp_servers_file,
            r#"{"mcpServers":{"beamshift":{"command":"beamshift-mcp-stdio"}}}"#,
        )?;
        let subagent_creds = dir.join("subagent-9.json");
        fs::write(
            &subagent_creds,
            r#"{"url":"http://127.0.0.1/mcp","token":"s"}"#,
        )?;

        let script = dir.join("fake-agy");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
printf '%s' "$BEAMSHIFT_MCP_CONFIG" > '{}'
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"agentCapabilities":{{"promptCapabilities":{{"image":false}}}}}}}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"agy-sess-1","configOptions":[]}}}}'
      ;;
    *'"method":"session/set_config_option"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
  esac
done
"#,
                env_log.display(),
                wire_log.display()
            ),
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(AgyTestSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: Some(mcp_servers_file.to_string_lossy().into_owned()),
            beamshift_mcp_config_path: Some(subagent_creds.to_string_lossy().into_owned()),
            disable_subagents: true,
            disable_tools: false,
        };
        let started = super::start_agy_session(
            spec,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
        )
        .await?;
        started.handle.close().await?;
        assert!(rx.try_recv().is_err());

        let recorded_env = fs::read_to_string(&env_log)?;
        let wire = fs::read_to_string(&wire_log)?;
        fs::remove_dir_all(&dir)?;

        assert_eq!(recorded_env.as_str(), subagent_creds.to_string_lossy());
        assert!(wire.contains("invoke_subagent"));
        assert!(wire.contains("run_workflow"));
        assert!(wire.contains("subagent_*"));
        assert!(!wire.contains("complete all work directly"));
        assert!(wire.contains("BEAMSHIFT_MCP_CONFIG"));
        let subagent_creds_str = subagent_creds.to_string_lossy().into_owned();
        let expected_scoped =
            beamshift_harness::scoped_beamshift_mcp_server_name("beamshift", &subagent_creds_str);
        assert!(wire.contains(&expected_scoped));
        assert!(wire.contains(&subagent_creds_str));
        Ok(())
    }

    #[test]
    fn load_mcp_servers_scopes_only_attenuated_beamshift_entries()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("beamshift-agy-mcp-scope-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let config_path = dir.join("cc-mcp.json");
        fs::write(
            &config_path,
            r#"{"mcpServers":{"beamshift":{"command":"beamshift-mcp-stdio"},"other":{"command":"other-mcp"}}}"#,
        )?;
        let config_str = config_path.to_string_lossy().into_owned();

        let parent = super::load_mcp_servers(Some(&config_str), None)?;
        let parent_names: Vec<&str> = parent
            .servers
            .iter()
            .map(|server| server.name.as_str())
            .collect();
        assert_eq!(parent_names, vec!["beamshift", "other"]);
        assert!(parent.scoped_names.is_empty());

        let cred_a = "/tmp/subagent-a.json";
        let cred_b = "/tmp/subagent-b.json";
        let expected_a = beamshift_harness::scoped_beamshift_mcp_server_name("beamshift", cred_a);
        let expected_b = beamshift_harness::scoped_beamshift_mcp_server_name("beamshift", cred_b);
        assert_ne!(expected_a, expected_b);

        let sub_a = super::load_mcp_servers(Some(&config_str), Some(cred_a))?;
        let sub_b = super::load_mcp_servers(Some(&config_str), Some(cred_b))?;
        let names_a: Vec<&str> = sub_a
            .servers
            .iter()
            .map(|server| server.name.as_str())
            .collect();
        let names_b: Vec<&str> = sub_b
            .servers
            .iter()
            .map(|server| server.name.as_str())
            .collect();
        assert_eq!(names_a, vec![expected_a.as_str(), "other"]);
        assert_eq!(names_b, vec![expected_b.as_str(), "other"]);
        assert_eq!(sub_a.scoped_names, vec![expected_a.clone()]);
        assert_eq!(sub_b.scoped_names, vec![expected_b]);

        let beamshift_a = sub_a
            .servers
            .iter()
            .find(|server| server.name == expected_a);
        assert!(beamshift_a.is_some_and(|server| {
            server.env.iter().any(|var| {
                var.name == beamshift_harness::BEAMSHIFT_MCP_CONFIG_ENV_VAR && var.value == cred_a
            })
        }));

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn normalizes_scoped_beamshift_mcp_wrapper_calls_for_board_and_subagent_tools() {
        let scoped = "beamshift_scoped_0123456789abcdef";
        let board_input = json!({
            "ServerName": scoped,
            "ToolName": "board_get_task",
            "Arguments": {"task_id": 7}
        });
        let (board_name, board_args) =
            normalize_acp_tool_call(Some("call_mcp_tool"), Some("other"), Some(&board_input));
        assert_eq!(board_name, "board_get_task");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&board_args).ok(),
            Some(json!({"task_id": 7}))
        );

        let subagent_input = json!({
            "ServerName": scoped,
            "ToolName": "subagent_submit_result",
            "Arguments": {"summary": "done"}
        });
        let (subagent_name, subagent_args) =
            normalize_acp_tool_call(Some("call_mcp_tool"), Some("other"), Some(&subagent_input));
        assert_eq!(
            subagent_name,
            format!("mcp__{scoped}__subagent_submit_result")
        );
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&subagent_args).ok(),
            Some(json!({"summary": "done"}))
        );
    }

    #[test]
    fn cleanup_scoped_mcp_schema_dirs_removes_only_exact_scoped_dirs() -> Result<(), std::io::Error>
    {
        let home = std::env::temp_dir().join(format!("beamshift-agy-cleanup-{}", Uuid::new_v4()));
        let mcp_root = home.join(".gemini/antigravity-cli/mcp");
        let parent_dir = mcp_root.join("beamshift");
        let scoped_name = String::from("beamshift_scoped_0123456789abcdef");
        let scoped_dir = mcp_root.join(&scoped_name);
        let other_scoped = mcp_root.join("beamshift_scoped_fedcba9876543210");
        fs::create_dir_all(&parent_dir)?;
        fs::create_dir_all(&scoped_dir)?;
        fs::create_dir_all(&other_scoped)?;
        fs::write(parent_dir.join("subagent_spawn.json"), "{}")?;
        fs::write(scoped_dir.join("subagent_submit_result.json"), "{}")?;

        super::cleanup_scoped_mcp_schema_dirs_in(
            &home,
            &[
                scoped_name,
                String::from("beamshift"),
                String::from("beamshift_scoped_../beamshift"),
                String::from("beamshift_scoped_0000000000000000"),
            ],
        );

        assert!(!scoped_dir.exists());
        assert!(parent_dir.join("subagent_spawn.json").exists());
        assert!(other_scoped.exists());

        fs::remove_dir_all(&home)?;
        Ok(())
    }

    #[tokio::test]
    async fn start_agy_session_forks_resumed_session_when_fork_on_resume_is_set()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;
        use std::sync::Arc;

        use beamshift_contracts::{ReasoningEffortLevel, SlashCommandDescriptor};
        use beamshift_harness::{
            DriverTurnEvent, ImagePromptSupport, SessionStartSpec, TurnEventSink,
        };
        use tokio::sync::mpsc;

        struct AgyForkTestSink(mpsc::UnboundedSender<DriverTurnEvent>);

        impl TurnEventSink for AgyForkTestSink {
            fn emit(&self, event: DriverTurnEvent) {
                if self.0.send(event).is_err() {
                    tracing::debug!("agy test sink receiver closed");
                }
            }

            fn update_commands(&self, commands: Vec<SlashCommandDescriptor>) {
                tracing::debug!(count = commands.len(), "agy test sink updated commands");
            }
        }

        let dir =
            std::env::temp_dir().join(format!("beamshift-agy-fork-resume-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let wire_log = dir.join("wire.log");
        let script = dir.join("fake-agy");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"agentCapabilities":{{"promptCapabilities":{{"image":false}}}}}}}}'
      ;;
    *'"method":"session/resume"'*|*'"method":"session/load"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"agy-orig-1","configOptions":[]}}}}\n' "$id"
      ;;
    *'"method":"session/fork"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"agy-forked-2"}}}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
  esac
done
"#,
                wire_log.display()
            ),
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(AgyForkTestSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            resume_session_id: Some(String::from("agy-orig-1")),
            fork_on_resume: true,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            disable_subagents: false,
            disable_tools: false,
        };
        let started = super::start_agy_session(
            spec,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
        )
        .await?;
        assert_eq!(started.session_id, "agy-forked-2");
        started.handle.close().await?;
        assert!(rx.try_recv().is_err());

        let wire = fs::read_to_string(&wire_log)?;
        fs::remove_dir_all(&dir)?;
        assert!(wire.contains(r#""method":"session/fork""#));
        assert!(wire.contains("agy-orig-1"));
        Ok(())
    }

    #[test]
    fn maps_terminal_tool_statuses_case_insensitively() {
        let ok = super::terminal_tool_event(
            String::from("c-1"),
            Some("COMPLETED"),
            Some(&json!({"type": "text", "text": "ok"})),
            None,
        );
        assert!(matches!(
            ok,
            Some(beamshift_agent_protocol::HarnessTurnEvent::ToolResult { call_id, content })
                if call_id == "c-1" && content == "ok"
        ));

        let cancelled = super::terminal_tool_event(
            String::from("c-2"),
            Some("cancelled"),
            None,
            Some(&json!({"error": "aborted"})),
        );
        assert!(matches!(
            cancelled,
            Some(beamshift_agent_protocol::HarnessTurnEvent::ToolError { call_id, message })
                if call_id == "c-2" && message == "aborted"
        ));

        let skipped = super::terminal_tool_event(
            String::from("c-4"),
            Some("skipped"),
            None,
            Some(&json!({"message": "skipped"})),
        );
        assert!(matches!(
            skipped,
            Some(beamshift_agent_protocol::HarnessTurnEvent::ToolError { call_id, message })
                if call_id == "c-4" && message == "skipped"
        ));

        assert!(
            super::terminal_tool_event(String::from("c-3"), Some("in_progress"), None, None)
                .is_none()
        );
    }

    struct RecordingSink(tokio::sync::mpsc::UnboundedSender<beamshift_harness::DriverTurnEvent>);
    impl beamshift_harness::TurnEventSink for RecordingSink {
        fn emit(&self, event: beamshift_harness::DriverTurnEvent) {
            assert!(self.0.send(event).is_ok());
        }

        fn update_commands(&self, _commands: Vec<SlashCommandDescriptor>) {}
    }

    #[test]
    fn active_turn_closes_immediate_completed_cancelled_and_turn_end_open_tool_calls()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut turn = super::ActiveAgyTurn::new(String::from("turn-1"), 7);

        let immediate: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-fast-read",
            "title": "File SKILL.md",
            "kind": "read",
            "status": "completed",
            "rawInput": { "Path": "SKILL.md" },
            "rawOutput": { "text": "# Skill" }
        }))?;
        turn.apply_session_update(immediate, &sink);

        let dup_update: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-fast-read",
            "status": "completed",
            "rawOutput": { "text": "duplicate" }
        }))?;
        turn.apply_session_update(dup_update, &sink);

        let cancelled_call: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-cancel",
            "title": "Command git status",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "CommandLine": "git status" }
        }))?;
        turn.apply_session_update(cancelled_call, &sink);

        let cancelled_update: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-cancel",
            "status": "cancelled",
            "rawOutput": { "message": "user cancelled" }
        }))?;
        turn.apply_session_update(cancelled_update, &sink);

        let unclosed_call: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-unclosed",
            "title": "File README.md",
            "kind": "read",
            "status": "in_progress",
            "rawInput": { "Path": "README.md" }
        }))?;
        turn.apply_session_update(unclosed_call, &sink);

        assert_eq!(turn.open_tool_calls, vec![String::from("call-unclosed")]);
        turn.flush_open_tool_calls(None, &sink);
        assert!(turn.open_tool_calls.is_empty());

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev.event);
        }

        let results: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                beamshift_agent_protocol::HarnessTurnEvent::ToolResult { call_id, content } => {
                    Some((call_id.as_str(), content.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            results,
            vec![("call-fast-read", "# Skill"), ("call-unclosed", "")]
        );

        let errors: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                beamshift_agent_protocol::HarnessTurnEvent::ToolError { call_id, message } => {
                    Some((call_id.as_str(), message.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(errors, vec![("call-cancel", "user cancelled")]);
        Ok(())
    }

    #[test]
    fn active_turn_handles_out_of_order_updates_and_non_end_turn_flushes()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut turn = super::ActiveAgyTurn::new(String::from("turn-2"), 8);

        let early_update: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-update-first",
            "status": "completed",
            "rawOutput": { "text": "early result" }
        }))?;
        turn.apply_session_update(early_update, &sink);

        let late_call: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-update-first",
            "title": "File EARLY.md",
            "kind": "read",
            "status": "in_progress",
            "rawInput": { "Path": "EARLY.md" }
        }))?;
        turn.apply_session_update(late_call, &sink);
        assert!(turn.open_tool_calls.is_empty());

        let max_tokens_call: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-max-tokens",
            "title": "Command cargo build",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "CommandLine": "cargo build" }
        }))?;
        turn.apply_session_update(max_tokens_call, &sink);
        let flush_err = super::tool_flush_error_for_stop_reason(false, Some("max_tokens"));
        assert!(flush_err.is_some());
        turn.flush_open_tool_calls(flush_err.as_deref(), &sink);
        assert!(turn.open_tool_calls.is_empty());

        assert_eq!(
            super::tool_flush_error_for_stop_reason(false, Some("end_turn")),
            None
        );
        assert!(super::tool_flush_error_for_stop_reason(false, Some("refusal")).is_some());
        assert!(
            super::tool_flush_error_for_stop_reason(false, Some("max_turn_requests")).is_some()
        );
        assert!(super::tool_flush_error_for_stop_reason(true, Some("end_turn")).is_some());
        assert!(super::tool_flush_error_for_stop_reason(false, None).is_some());

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev.event);
        }

        let results: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                beamshift_agent_protocol::HarnessTurnEvent::ToolResult { call_id, content } => {
                    Some((call_id.as_str(), content.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(results, vec![("call-update-first", "early result")]);

        let errors: Vec<_> = events
            .iter()
            .filter_map(|ev| match ev {
                beamshift_agent_protocol::HarnessTurnEvent::ToolError { call_id, message } => {
                    Some((call_id.as_str(), message.as_str()))
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            errors,
            vec![("call-max-tokens", "Tool call interrupted (max_tokens)")]
        );
        Ok(())
    }

    fn write_fake_agy_steer_script(
        dir: &std::path::Path,
        wire_log: &std::path::Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join("fake-agy-steer");
        fs::write(
            &script,
            format!(
                r#"#!/bin/sh
first_prompt_id=""
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"agentCapabilities":{{"promptCapabilities":{{"image":true}}}}}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"agy-steer-1","configOptions":[]}}}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"initial-1"'*)
      first_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"working "}}}}}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"steer-1"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$first_prompt_id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"steered-1"}}}}}}}}'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"initial-2"'*)
      first_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"phase1 "}}}}}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"steer-2"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"phase2"}}}}}}}}'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$first_prompt_id"
      ;;
    *'"method":"session/prompt"'*'"text":"initial-err"'*)
      first_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"running"}}}}}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"steer-err"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32001,"message":"steer rejected"}}}}\n' "$id"
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$first_prompt_id"
      ;;
    *'"method":"session/prompt"'*'"text":"initial-cancel"'*)
      first_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"cancelling"}}}}}}}}'
      ;;
    *'"method":"session/cancel"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$first_prompt_id"
      ;;
  esac
done
"#,
                wire_log.display()
            ),
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        Ok(script)
    }

    async fn collect_agy_turn_events(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<beamshift_harness::DriverTurnEvent>,
    ) -> Vec<beamshift_agent_protocol::HarnessTurnEvent> {
        let mut out = Vec::new();
        while let Some(ev) = rx.recv().await {
            let done = matches!(
                ev.event,
                beamshift_agent_protocol::HarnessTurnEvent::TurnCompleted { .. }
            );
            out.push(ev.event);
            if done {
                break;
            }
        }
        out
    }

    async fn run_agy_turn_and_steer(
        handle: &beamshift_harness::LiveSessionHandle,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<beamshift_harness::DriverTurnEvent>,
        turn_id: &str,
        prompt: &str,
        steer_prompt: &str,
        attachments: Vec<beamshift_agent_protocol::TurnAttachment>,
    ) -> Result<Vec<beamshift_agent_protocol::HarnessTurnEvent>, Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{DriverError, SteerTurnRequest, TurnRequest};

        handle
            .run_turn(TurnRequest {
                turn_id: String::from(turn_id),
                prompt: String::from(prompt),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        assert!(matches!(
            rx.recv().await.ok_or("missing text start")?.event,
            HarnessTurnEvent::TextStart { .. }
        ));
        assert!(matches!(
            handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-other"),
                    prompt: String::from("wrong"),
                    attachments: Vec::new(),
                })
                .await,
            Err(DriverError::NoActiveTurn)
        ));
        assert_eq!(
            handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from(turn_id),
                    prompt: String::from(steer_prompt),
                    attachments,
                })
                .await?,
            None
        );
        Ok(collect_agy_turn_events(rx).await)
    }

    fn assert_agy_steer_split(
        events: &[beamshift_agent_protocol::HarnessTurnEvent],
        pre_stream_id: &str,
        pre_content: &str,
        post_stream_id: &str,
        post_content: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;

        let pre_end = events
            .iter()
            .position(|ev| {
                ev == &HarnessTurnEvent::TextEnd {
                    stream_id: pre_stream_id.to_owned(),
                    content: pre_content.to_owned(),
                }
            })
            .ok_or("missing pre-steer TextEnd")?;
        let post_start = events
            .iter()
            .position(|ev| {
                ev == &HarnessTurnEvent::TextStart {
                    stream_id: post_stream_id.to_owned(),
                }
            })
            .ok_or("missing post-steer TextStart")?;
        let post_end = events
            .iter()
            .position(|ev| {
                ev == &HarnessTurnEvent::TextEnd {
                    stream_id: post_stream_id.to_owned(),
                    content: post_content.to_owned(),
                }
            })
            .ok_or("missing post-steer TextEnd")?;
        assert!(pre_end < post_start);
        assert!(post_start < post_end);
        assert_eq!(
            events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );
        Ok(())
    }

    #[tokio::test]
    async fn steer_turn_keeps_turn_open_across_superseded_rpc_responses_and_rejects_idle()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::TurnAttachment;
        use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
        use beamshift_harness::{
            DriverError, ImagePromptSupport, SessionStartSpec, SteerTurnRequest, TurnEventSink,
        };
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-steer-{}", Uuid::new_v4()));
        let att_dir = dir.join("attachments");
        fs::create_dir_all(&att_dir)?;
        let wire_log = dir.join("wire.log");
        let img_path = att_dir.join("frame.png");
        fs::write(&img_path, b"\x89PNG\r\n\x1a\npayload")?;
        let script = write_fake_agy_steer_script(&dir, &wire_log)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            disable_subagents: false,
            disable_tools: false,
        };
        let started = super::start_agy_session(
            spec,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
        )
        .await?;

        assert!(matches!(
            started
                .handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-1"),
                    prompt: String::from("idle"),
                    attachments: Vec::new(),
                })
                .await,
            Err(DriverError::NoActiveTurn)
        ));

        let events1 = run_agy_turn_and_steer(
            &started.handle,
            &mut rx,
            "t-1",
            "initial-1",
            "steer-1",
            vec![TurnAttachment {
                path: img_path.display().to_string(),
                display_name: String::from("frame.png"),
                media_type: String::from("image/png"),
                size_bytes: 15,
            }],
        )
        .await?;
        assert_agy_steer_split(
            &events1,
            "t-1-text-1",
            "working ",
            "t-1-text-2",
            "steered-1",
        )?;

        let events2 = run_agy_turn_and_steer(
            &started.handle,
            &mut rx,
            "t-2",
            "initial-2",
            "steer-2",
            Vec::new(),
        )
        .await?;
        assert_agy_steer_split(&events2, "t-2-text-1", "phase1 ", "t-2-text-2", "phase2")?;

        verify_agy_steer_error_and_cancel_blocks_steer(&started.handle, &mut rx).await?;

        started.handle.close().await?;
        let wire = fs::read_to_string(&wire_log)?;
        fs::remove_dir_all(&dir)?;
        assert!(wire.contains(r#""text":"steer-1""#));
        assert!(wire.contains(r#""mimeType":"image/png""#));
        assert!(wire.contains(r#""text":"steer-2""#));
        assert!(!wire.contains("must-not-steer-after-cancel"));
        Ok(())
    }

    async fn verify_agy_steer_error_and_cancel_blocks_steer(
        handle: &beamshift_harness::LiveSessionHandle,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<beamshift_harness::DriverTurnEvent>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{DriverError, SessionCommand, SteerTurnRequest, TurnRequest};
        use tokio::sync::oneshot;

        let events_err =
            run_agy_turn_and_steer(handle, rx, "t-err", "initial-err", "steer-err", Vec::new())
                .await?;
        assert!(events_err.contains(&HarnessTurnEvent::CommandOutput {
            content: String::from("Steer request failed (-32001): steer rejected"),
            is_error: true,
        }));
        assert_eq!(
            events_err.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );

        handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-cancel"),
                prompt: String::from("initial-cancel"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        assert!(matches!(
            rx.recv().await.ok_or("missing cancel start")?.event,
            HarnessTurnEvent::TextStart { .. }
        ));
        let (cancel_tx, cancel_rx) = oneshot::channel();
        handle
            .commands_sender()
            .send(SessionCommand::CancelTurn {
                turn_id: String::from("t-cancel"),
                reply: cancel_tx,
            })
            .map_err(|_| "cancel send failed")?;
        cancel_rx.await??;
        assert!(matches!(
            handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-cancel"),
                    prompt: String::from("must-not-steer-after-cancel"),
                    attachments: Vec::new(),
                })
                .await,
            Err(DriverError::NoActiveTurn)
        ));
        let cancel_events = collect_agy_turn_events(rx).await;
        assert_eq!(
            cancel_events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: true })
        );
        Ok(())
    }

    fn write_fake_agy_steer_flush_script(
        dir: &std::path::Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        use std::os::unix::fs::PermissionsExt;

        let script = dir.join("fake-agy-steer-flush");
        fs::write(
            &script,
            r#"#!/bin/sh
first_prompt_id=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-flush-1","configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"init-text"'*)
      first_prompt_id="$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"pre-1 "}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"pre-2"}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"steer-text"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$first_prompt_id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"post-text"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"init-think"'*)
      first_prompt_id="$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"text":"pre-thought"}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"steer-think"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$first_prompt_id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_thought_chunk","content":{"text":"post-thought"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#,
        )?;
        fs::set_permissions(&script, fs::Permissions::from_mode(0o755))?;
        Ok(script)
    }

    struct AgySteerFlushExpectation<'a> {
        turn_id: &'a str,
        initial_prompt: &'a str,
        steer_prompt: &'a str,
        pre_events: Vec<beamshift_agent_protocol::HarnessTurnEvent>,
        expected_flushed: beamshift_agent_protocol::HarnessTurnEvent,
        expected_post: Vec<beamshift_agent_protocol::HarnessTurnEvent>,
    }

    async fn verify_agy_steer_flush_case(
        handle: &beamshift_harness::LiveSessionHandle,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<beamshift_harness::DriverTurnEvent>,
        case: AgySteerFlushExpectation<'_>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_harness::{SteerTurnRequest, TurnRequest};

        handle
            .run_turn(TurnRequest {
                turn_id: case.turn_id.to_owned(),
                prompt: case.initial_prompt.to_owned(),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        for expected in case.pre_events {
            assert_eq!(
                rx.recv().await.ok_or("missing pre-steer event")?.event,
                expected
            );
        }
        assert_eq!(
            handle
                .steer_turn(SteerTurnRequest {
                    turn_id: case.turn_id.to_owned(),
                    prompt: case.steer_prompt.to_owned(),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );
        let flushed = rx.try_recv().map_err(|err| {
            format!("expected flushed end event before steer_turn returned: {err}")
        })?;
        assert_eq!(flushed.event, case.expected_flushed);
        assert_eq!(collect_agy_turn_events(rx).await, case.expected_post);
        Ok(())
    }

    fn agy_steer_test_spec(
        dir: &std::path::Path,
    ) -> Result<beamshift_harness::SessionStartSpec, Box<dyn std::error::Error>> {
        use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
        use beamshift_harness::SessionStartSpec;

        Ok(SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            disable_subagents: false,
            disable_tools: false,
        })
    }

    fn agy_text_steer_flush_case() -> AgySteerFlushExpectation<'static> {
        use beamshift_agent_protocol::HarnessTurnEvent;

        let text_s1 = String::from("t-flush-text-text-1");
        let text_s2 = String::from("t-flush-text-text-2");
        AgySteerFlushExpectation {
            turn_id: "t-flush-text",
            initial_prompt: "init-text",
            steer_prompt: "steer-text",
            pre_events: vec![
                HarnessTurnEvent::TextStart {
                    stream_id: text_s1.clone(),
                },
                HarnessTurnEvent::TextDelta {
                    stream_id: text_s1.clone(),
                    delta: String::from("pre-1 "),
                },
                HarnessTurnEvent::TextDelta {
                    stream_id: text_s1.clone(),
                    delta: String::from("pre-2"),
                },
            ],
            expected_flushed: HarnessTurnEvent::TextEnd {
                stream_id: text_s1,
                content: String::from("pre-1 pre-2"),
            },
            expected_post: vec![
                HarnessTurnEvent::TextStart {
                    stream_id: text_s2.clone(),
                },
                HarnessTurnEvent::TextDelta {
                    stream_id: text_s2.clone(),
                    delta: String::from("post-text"),
                },
                HarnessTurnEvent::TextEnd {
                    stream_id: text_s2,
                    content: String::from("post-text"),
                },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ],
        }
    }

    fn agy_thinking_steer_flush_case() -> AgySteerFlushExpectation<'static> {
        use beamshift_agent_protocol::HarnessTurnEvent;

        let think_s1 = String::from("t-flush-think-thinking-1");
        let think_s2 = String::from("t-flush-think-thinking-2");
        AgySteerFlushExpectation {
            turn_id: "t-flush-think",
            initial_prompt: "init-think",
            steer_prompt: "steer-think",
            pre_events: vec![
                HarnessTurnEvent::ThinkingStart {
                    stream_id: think_s1.clone(),
                },
                HarnessTurnEvent::ThinkingDelta {
                    stream_id: think_s1.clone(),
                    delta: String::from("pre-thought"),
                },
            ],
            expected_flushed: HarnessTurnEvent::ThinkingEnd {
                stream_id: think_s1,
                content: String::from("pre-thought"),
            },
            expected_post: vec![
                HarnessTurnEvent::ThinkingStart {
                    stream_id: think_s2.clone(),
                },
                HarnessTurnEvent::ThinkingDelta {
                    stream_id: think_s2.clone(),
                    delta: String::from("post-thought"),
                },
                HarnessTurnEvent::ThinkingEnd {
                    stream_id: think_s2,
                    content: String::from("post-thought"),
                },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ],
        }
    }

    #[tokio::test]
    async fn steer_turn_flushes_open_text_and_thinking_with_fresh_post_steer_stream_ids()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_harness::{ImagePromptSupport, TurnEventSink};
        use tokio::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("beamshift-agy-steer-flush-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = write_fake_agy_steer_flush_script(&dir)?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
        )
        .await?;

        verify_agy_steer_flush_case(&started.handle, &mut rx, agy_text_steer_flush_case()).await?;
        verify_agy_steer_flush_case(&started.handle, &mut rx, agy_thinking_steer_flush_case())
            .await?;

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }
}
