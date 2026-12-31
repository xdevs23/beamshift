// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, HashMap, HashSet};
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_agent_protocol::{HarnessBackgroundTask, HarnessTurnEvent};
use beamshift_contracts::{ReasoningEffortLevel, SlashCommandDescriptor, first_non_empty_line};
#[cfg(feature = "terminal-session-import")]
use beamshift_harness::TerminalSessionStore;
use beamshift_harness::{
    BoxFuture, CancelSessionPolicy, ChildProcess, CompactSupport, DriverError, DriverTurnEvent,
    ForkSupport, HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus, HarnessCapabilities,
    HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessEntrypoint, HarnessId,
    HarnessManifest, HarnessModel, HarnessModelAlias, ImagePromptSupport, LiveSessionHandle,
    PreparedTurnAttachments, SessionCommand, SessionStartSpec, SlashCommandRequest, StartedSession,
    SteerTurnRequest, TurnEventSink, TurnRequest, compose_turn_text, finalize_model_aliases,
    format_slash_command_prompt, inject_beamshift_mcp_config_env,
    is_allowed_read_only_beamshift_mcp_tool, is_beamshift_mcp_server_entry,
    is_beamshift_mcp_server_name, is_scoped_beamshift_mcp_server_name, normalize_slash_commands,
    parse_effort_token, pick_preferred_effort, prepare_turn_attachments, record_model_alias,
    reply_oneshot, resolve_harness_program, resolve_mcp_config_path,
    scoped_beamshift_mcp_server_name, sort_and_dedup_efforts, validate_advertised_command,
    validate_beamshift_mcp_config_path,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::auth::{AGY_AUTH_SPEC, check_agy_auth};
use crate::command::spawn_agy_process;
#[cfg(feature = "terminal-session-import")]
use crate::terminal_sessions::AGY_TERMINAL_SESSION_STORE;
use crate::transcript_notices::{
    CapturedSystemNotice, TranscriptNoticeCursor, scan_new_system_notices, snapshot_notice_cursor,
};
use crate::transcript_search::{
    RecoveredTranscriptToolResult, TranscriptSearchOffsets, resolve_web_search_batch_in_transcript,
    snapshot_transcript_offsets,
};
use crate::transcript_tail::{
    TranscriptTailState, default_transcript_brain_dir, inspect_transcript_tail,
    transcript_path_for_session,
};
use crate::transcript_watch::TranscriptWatcher;
use crate::yaml_leak_guard::{is_leaked_yaml_delta_chunk, strip_duplicated_yaml_content_leak};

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
        cancel_session_policy: CancelSessionPolicy::KeepSession,
    },
};

const AGY_COMPACT_PREFIX: &str = "Do not call any tools or run commands. Output only the summary.";
const AGY_COMPACT_DEFAULT_TASK: &str = "Summarize this conversation concisely for handoff.";
const MIN_EAGER_MCP_AGY_VERSION: (u64, u64, u64) = (1, 5, 26);
const OUT_OF_TURN_ID_PREFIX: &str = "agy-oob-";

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

    fn auth_spec(&self) -> Option<HarnessAuthSpec> {
        Some(AGY_AUTH_SPEC)
    }

    fn canonical_model_slug(&self, wire_model_id: &str) -> beamshift_harness::CanonicalModelSlug {
        let lowered = beamshift_harness::normalize_wire_model_id(wire_model_id);
        let without_ctx = beamshift_harness::strip_context_window_suffix(&lowered);
        let (without_effort, _) = beamshift_harness::split_trailing_effort_suffix(without_ctx);
        let leaf = beamshift_harness::strip_provider_prefix(without_effort);
        let normalized = beamshift_harness::normalize_claude_slug_version(leaf);
        let without_date = beamshift_harness::strip_claude_date_suffix(&normalized);
        beamshift_harness::CanonicalModelSlug::new(without_date)
    }

    fn is_native_canonical_model(
        &self,
        canonical_slug: &beamshift_harness::CanonicalModelSlug,
    ) -> bool {
        canonical_slug.as_str().starts_with("gemini-")
    }

    fn check_auth_with_command<'a>(
        &'a self,
        program: &'a OsStr,
        prefix_args: &'a [OsString],
        _target: HarnessAuthCheckTarget<'a>,
    ) -> BoxFuture<'a, HarnessAuthStatus> {
        Box::pin(check_agy_auth(program, prefix_args))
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
    agent_info: Option<Value>,
    #[serde(default)]
    agent_capabilities: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentInfo {
    #[serde(default)]
    version: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AgentCapabilities {
    #[serde(default)]
    prompt_capabilities: Option<Value>,
    #[serde(default, rename = "_meta")]
    meta: Option<Value>,
}

#[derive(Default, Deserialize)]
struct AgentCapabilitiesMeta {
    #[serde(default)]
    antigravity: Option<AntigravityCapabilitiesMeta>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AntigravityCapabilitiesMeta {
    #[serde(default)]
    system_prompt: Option<SystemPromptCapabilityMeta>,
}

#[derive(Default, Deserialize)]
struct SystemPromptCapabilityMeta {
    #[serde(default)]
    append: Option<bool>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PromptCapabilities {
    #[serde(default)]
    image: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AgyInitCapabilities {
    supports_image_prompt: bool,
    supports_eager_mcp_servers: bool,
    supports_system_prompt_append: bool,
}

fn parse_semver_triple(raw: &str) -> Option<(u64, u64, u64)> {
    raw.split(|ch: char| !ch.is_ascii_digit() && ch != '.')
        .find_map(|token| {
            let segments: Vec<&str> = token.split('.').collect();
            segments.windows(3).find_map(|window| {
                let major = window[0].parse::<u64>().ok()?;
                let minor = window[1].parse::<u64>().ok()?;
                let patch = window[2].parse::<u64>().ok()?;
                Some((major, minor, patch))
            })
        })
}

fn parse_init_capabilities(init_result: &Value) -> AgyInitCapabilities {
    let parsed = match serde_json::from_value::<InitializeResult>(init_result.clone()) {
        Ok(parsed) => parsed,
        Err(err) => {
            debug!(error = %err, "failed to parse agy initialize result; using default capabilities");
            return AgyInitCapabilities {
                supports_image_prompt: false,
                supports_eager_mcp_servers: false,
                supports_system_prompt_append: true,
            };
        }
    };
    let version = parsed
        .agent_info
        .and_then(|value| match serde_json::from_value::<AgentInfo>(value) {
            Ok(info) => info.version,
            Err(err) => {
                debug!(error = %err, "failed to parse agy initialize agentInfo");
                None
            }
        })
        .as_deref()
        .and_then(parse_semver_triple);
    let agent_capabilities =
        parsed.agent_capabilities.and_then(|value| {
            match serde_json::from_value::<AgentCapabilities>(value) {
                Ok(caps) => Some(caps),
                Err(err) => {
                    debug!(error = %err, "failed to parse agy initialize agentCapabilities");
                    None
                }
            }
        });
    let supports_image_prompt = agent_capabilities
        .as_ref()
        .and_then(|caps| caps.prompt_capabilities.clone())
        .and_then(
            |value| match serde_json::from_value::<PromptCapabilities>(value) {
                Ok(prompt_caps) => Some(prompt_caps.image),
                Err(err) => {
                    debug!(error = %err, "failed to parse agy initialize promptCapabilities");
                    None
                }
            },
        )
        .unwrap_or(false);
    let supports_system_prompt_append = agent_capabilities.and_then(|caps| caps.meta).and_then(
        |value| match serde_json::from_value::<AgentCapabilitiesMeta>(value) {
            Ok(meta) => meta
                .antigravity
                .and_then(|agy| agy.system_prompt)
                .and_then(|sp| sp.append),
            Err(err) => {
                debug!(error = %err, "failed to parse agy initialize agentCapabilities._meta");
                None
            }
        },
    ) != Some(false);
    AgyInitCapabilities {
        supports_image_prompt,
        supports_eager_mcp_servers: version
            .is_some_and(|triple| triple >= MIN_EAGER_MCP_AGY_VERSION),
        supports_system_prompt_append,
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
    #[serde(skip_serializing_if = "Option::is_none")]
    system_prompt: Option<SystemPromptMeta>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    eager_mcp_servers: Vec<String>,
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
    current_model_id: Option<String>,
    #[serde(default)]
    available_models: Vec<AcpAvailableModel>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AcpSetConfigResponse {
    #[serde(default)]
    config_options: Vec<AcpConfigOption>,
    #[serde(default)]
    models: Option<AcpModelsSection>,
    #[serde(default)]
    current_model_id: Option<String>,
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
    #[serde(default)]
    session_id: Option<String>,
    update: SessionUpdateBody,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum SessionUpdateKind {
    AgentMessageChunk,
    AgentThoughtChunk,
    UserMessageChunk,
    ToolCall,
    ToolCallUpdate,
    UsageUpdate,
    StateUpdate,
    AvailableCommandsUpdate,
    ConfigOptionUpdate,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum AcpSessionState {
    Running,
    Idle,
    RequiresAction,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AcpBackgroundItem {
    id: String,
    tool_name: Option<String>,
    command: Option<String>,
    started_at_ms: Option<i64>,
}

#[derive(Default, Deserialize)]
struct RawAcpBackgroundItem {
    #[serde(
        default,
        alias = "taskId",
        alias = "task_id",
        deserialize_with = "deserialize_lossy_opt"
    )]
    id: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    description: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    command: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    title: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    label: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    name: Option<String>,
    #[serde(
        default,
        alias = "toolName",
        deserialize_with = "deserialize_lossy_opt"
    )]
    tool_name: Option<String>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    kind: Option<String>,
    #[serde(default, rename = "type", deserialize_with = "deserialize_lossy_opt")]
    item_type: Option<String>,
    #[serde(
        default,
        alias = "startedAt",
        alias = "createdAt",
        alias = "created_at",
        deserialize_with = "deserialize_lossy_opt"
    )]
    started_at: Option<i64>,
}

const fn normalize_timestamp_millis(raw: i64) -> i64 {
    if raw > 0 && raw < 10_000_000_000 {
        raw.saturating_mul(1_000)
    } else {
        raw
    }
}

fn current_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| i64::try_from(dur.as_millis()).ok())
        .unwrap_or(0)
}

fn parse_acp_background_entry(index: usize, entry: Value) -> AcpBackgroundItem {
    if let Value::String(raw) = entry {
        let id = non_empty_trimmed(&raw).map_or_else(|| format!("bg-{index}"), str::to_owned);
        return AcpBackgroundItem {
            id,
            tool_name: None,
            command: None,
            started_at_ms: None,
        };
    }
    if let Ok(raw) = serde_json::from_value::<RawAcpBackgroundItem>(entry) {
        let id = raw
            .id
            .as_deref()
            .and_then(non_empty_trimmed)
            .map_or_else(|| format!("bg-{index}"), str::to_owned);
        let tool_name = raw
            .tool_name
            .as_deref()
            .or(raw.kind.as_deref())
            .or(raw.item_type.as_deref())
            .and_then(non_empty_trimmed)
            .map(str::to_owned);
        let command = raw
            .command
            .as_deref()
            .or(raw.description.as_deref())
            .or(raw.title.as_deref())
            .or(raw.label.as_deref())
            .or(raw.name.as_deref())
            .and_then(non_empty_trimmed)
            .map(str::to_owned);
        let started_at_ms = raw.started_at.map(normalize_timestamp_millis);
        return AcpBackgroundItem {
            id,
            tool_name,
            command,
            started_at_ms,
        };
    }
    AcpBackgroundItem {
        id: format!("bg-{index}"),
        tool_name: None,
        command: None,
        started_at_ms: None,
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum AcpBackgroundItems {
    #[default]
    Absent,
    Present(Vec<AcpBackgroundItem>),
    Malformed,
}

const fn json_value_type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "null",
        Value::Bool(_) => "bool",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn deserialize_background_items<'de, D>(deserializer: D) -> Result<AcpBackgroundItems, D::Error>
where
    D: serde::Deserializer<'de>,
{
    let value = Value::deserialize(deserializer)?;
    if value.is_null() {
        return Ok(AcpBackgroundItems::Absent);
    }
    match value {
        Value::Array(entries) => {
            let items = entries
                .into_iter()
                .enumerate()
                .map(|(idx, entry)| parse_acp_background_entry(idx, entry))
                .collect();
            Ok(AcpBackgroundItems::Present(items))
        }
        other => {
            debug!(
                kind = json_value_type_name(&other),
                "ignoring malformed agy state_update background payload"
            );
            Ok(AcpBackgroundItems::Malformed)
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SessionUpdateBody {
    session_update: SessionUpdateKind,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    name: Option<String>,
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
    locations: Option<Value>,
    #[serde(default)]
    available_commands: Option<Vec<AcpAvailableCommand>>,
    #[serde(default)]
    config_options: Option<Vec<AcpConfigOption>>,
    #[serde(default, deserialize_with = "deserialize_lossy_opt")]
    state: Option<AcpSessionState>,
    #[serde(default, deserialize_with = "deserialize_background_items")]
    background: AcpBackgroundItems,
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
    if parsed.update.session_update != SessionUpdateKind::AvailableCommandsUpdate {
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
        alias = "serverName",
        deserialize_with = "deserialize_lossy_opt"
    )]
    server_name: Option<String>,
    #[serde(
        default,
        alias = "ToolName",
        alias = "toolName",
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
    ResourceLink {
        uri: String,
        #[serde(default)]
        name: Option<String>,
        #[serde(default)]
        title: Option<String>,
        #[serde(default)]
        description: Option<String>,
        #[serde(default, rename = "mimeType")]
        mime_type: Option<String>,
        #[serde(default)]
        size: Option<u64>,
        #[serde(default)]
        annotations: Option<Value>,
    },
    Resource {
        resource: AcpEmbeddedResource,
        #[serde(default)]
        annotations: Option<Value>,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AcpEmbeddedResource {
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default, rename = "mimeType")]
    mime_type: Option<String>,
    #[serde(default)]
    blob: Option<String>,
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
            Self::ResourceLink {
                uri,
                name,
                title,
                description,
                mime_type,
                size,
                annotations,
            } => {
                drop((description, mime_type, size, annotations));
                let uri_trimmed = uri.trim();
                if uri_trimmed.is_empty() {
                    String::new()
                } else if let Some(label) = title
                    .as_deref()
                    .or(name.as_deref())
                    .and_then(non_empty_trimmed)
                {
                    format!("[{label}]({uri_trimmed})")
                } else {
                    uri_trimmed.to_owned()
                }
            }
            Self::Resource {
                resource,
                annotations,
            } => {
                drop((resource.mime_type, resource.blob, annotations));
                if let Some(text) = resource.text.filter(|value| !value.is_empty()) {
                    text
                } else {
                    resource.uri.unwrap_or_default()
                }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyPermissionPolicy {
    AllowAll,
    ReadOnly,
    DenyAll,
}

const fn permission_policy_for_spec(spec: &SessionStartSpec) -> AgyPermissionPolicy {
    if spec.tool_policy.disable_tools {
        AgyPermissionPolicy::DenyAll
    } else if spec.tool_policy.read_only {
        AgyPermissionPolicy::ReadOnly
    } else {
        AgyPermissionPolicy::AllowAll
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AcpToolKind {
    Read,
    Edit,
    Delete,
    Move,
    Search,
    Execute,
    Think,
    Fetch,
    SwitchMode,
    Other,
    Unknown,
}

impl AcpToolKind {
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "read" => Self::Read,
            "edit" => Self::Edit,
            "delete" => Self::Delete,
            "move" => Self::Move,
            "search" => Self::Search,
            "execute" => Self::Execute,
            "think" => Self::Think,
            "fetch" => Self::Fetch,
            "switch_mode" => Self::SwitchMode,
            "other" => Self::Other,
            _ => Self::Unknown,
        }
    }
}

impl<'de> Deserialize<'de> for AcpToolKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match Value::deserialize(deserializer)? {
            Value::String(raw) => Ok(Self::parse(&raw)),
            _ => Ok(Self::Unknown),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
enum AcpPermissionOptionKind {
    AllowOnce,
    AllowAlways,
    RejectOnce,
    RejectAlways,
    #[default]
    Unknown,
}

impl AcpPermissionOptionKind {
    fn parse(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "allow_once" => Self::AllowOnce,
            "allow_always" => Self::AllowAlways,
            "reject_once" => Self::RejectOnce,
            "reject_always" => Self::RejectAlways,
            _ => Self::Unknown,
        }
    }

    const fn is_allow(self) -> bool {
        matches!(self, Self::AllowOnce | Self::AllowAlways)
    }
}

impl<'de> Deserialize<'de> for AcpPermissionOptionKind {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        match Value::deserialize(deserializer)? {
            Value::String(raw) => Ok(Self::parse(&raw)),
            _ => Ok(Self::Unknown),
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionToolCall {
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    kind: Option<AcpToolKind>,
    #[serde(default, alias = "toolName", alias = "tool_name")]
    name: Option<String>,
    #[serde(default, alias = "raw_input")]
    raw_input: Option<Value>,
}

#[derive(Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionRequestParams {
    #[serde(default)]
    options: Vec<PermissionOption>,
    #[serde(default, alias = "tool_call")]
    tool_call: Option<PermissionToolCall>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    kind: Option<AcpToolKind>,
    #[serde(default, alias = "toolName", alias = "tool_name")]
    name: Option<String>,
    #[serde(default, alias = "raw_input")]
    raw_input: Option<Value>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PermissionOption {
    option_id: String,
    #[serde(default)]
    kind: AcpPermissionOptionKind,
}

#[derive(Serialize)]
struct PermissionOutcomeReply {
    outcome: PermissionOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
struct PermissionOutcome {
    outcome: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    option_id: Option<String>,
}

fn is_direct_mcp_tool_name(raw: &str) -> bool {
    raw.starts_with("mcp_") && !raw.chars().any(char::is_whitespace)
}

fn strip_run_mcp_prefix(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    let prefix = trimmed.get(..3)?;
    if !prefix.eq_ignore_ascii_case("run") {
        return None;
    }
    let rest = trimmed.get(3..)?;
    if !rest.chars().next().is_some_and(char::is_whitespace) {
        return None;
    }
    let candidate = rest.trim_start();
    is_direct_mcp_tool_name(candidate).then_some(candidate)
}

fn normalize_direct_mcp_tool_name(raw: &str) -> Option<&str> {
    strip_run_mcp_prefix(raw)
        .or_else(|| non_empty_trimmed(raw).filter(|candidate| is_direct_mcp_tool_name(candidate)))
}

fn extract_beamshift_mcp_tool_name(raw: &str) -> Option<&str> {
    let trimmed = strip_run_mcp_prefix(raw).unwrap_or_else(|| raw.trim());
    if let Some(rest) = trimmed.strip_prefix("mcp__") {
        let (server, tool) = rest.split_once("__")?;
        return (is_beamshift_mcp_server_name(server) && !tool.is_empty()).then_some(tool);
    }
    let rest = trimmed.strip_prefix("mcp_")?;
    for (idx, _) in rest.rmatch_indices('_') {
        let server = &rest[..idx];
        let tool = &rest[idx + 1..];
        if is_beamshift_mcp_server_name(server) && !tool.is_empty() {
            return Some(tool);
        }
    }
    None
}

fn is_allowed_read_only_builtin_tool(raw: &str) -> bool {
    let normalized = raw.trim().to_ascii_lowercase();
    matches!(
        normalized.as_str(),
        "read"
            | "read_file"
            | "view"
            | "view_file"
            | "view_file_outline"
            | "view_code_item"
            | "search"
            | "search_files"
            | "codebase_search"
            | "grep"
            | "grep_search"
            | "ripgrep"
            | "find"
            | "find_by_name"
            | "find_files"
            | "glob"
            | "glob_files"
            | "list"
            | "ls"
            | "list_dir"
            | "list_directory"
            | "list_files"
            | "think"
    )
}

fn is_mcp_prefixed(raw: &str) -> bool {
    raw.trim().to_ascii_lowercase().starts_with("mcp_")
}

fn is_mcp_resource_tool(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "read_resource" | "list_resources"
    )
}

fn raw_input_has_command_field(raw_input: Option<&Value>) -> bool {
    let Some(Value::Object(map)) = raw_input else {
        return false;
    };
    map.iter().any(|(key, value)| {
        !value.is_null()
            && matches!(
                key.trim().to_ascii_lowercase().as_str(),
                "command" | "commandline" | "command_line" | "cmd" | "argv" | "args"
            )
    })
}

fn is_server_name_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "servername" | "server_name"
    )
}

fn is_tool_name_key(key: &str) -> bool {
    matches!(
        key.trim().to_ascii_lowercase().as_str(),
        "toolname" | "tool_name"
    )
}

fn raw_input_has_non_beamshift_mcp_server(raw_input: Option<&Value>) -> bool {
    let Some(Value::Object(map)) = raw_input else {
        return false;
    };
    map.iter().any(|(key, value)| {
        if is_server_name_key(key) {
            return match value {
                Value::String(server) => !is_beamshift_mcp_server_name(server.trim()),
                Value::Null
                | Value::Bool(_)
                | Value::Number(_)
                | Value::Array(_)
                | Value::Object(_) => true,
            };
        }
        if is_tool_name_key(key) {
            return !matches!(value, Value::String(_));
        }
        false
    })
}

fn raw_input_has_mcp_identity_key(raw_input: Option<&Value>) -> bool {
    let Some(Value::Object(map)) = raw_input else {
        return false;
    };
    map.keys()
        .any(|key| is_server_name_key(key) || is_tool_name_key(key))
}

fn is_web_tool_name(raw: &str) -> bool {
    matches!(
        raw.trim().to_ascii_lowercase().as_str(),
        "search_web"
            | "web_search"
            | "web_fetch"
            | "fetch"
            | "read_url_content"
            | "view_content_chunk"
    )
}

fn raw_input_has_web_field(raw_input: Option<&Value>) -> bool {
    let Some(Value::Object(map)) = raw_input else {
        return false;
    };
    map.iter().any(|(key, value)| {
        !value.is_null()
            && matches!(
                key.trim().to_ascii_lowercase().as_str(),
                "url" | "domain" | "domains" | "allowed_domains" | "blocked_domains"
            )
    })
}

fn is_web_request(
    kind: Option<AcpToolKind>,
    name: Option<&str>,
    title: Option<&str>,
    raw_input: Option<&Value>,
) -> bool {
    if kind == Some(AcpToolKind::Fetch) {
        return true;
    }
    if name.is_some_and(is_web_tool_name) || title.is_some_and(is_web_tool_name) {
        return true;
    }
    if title.is_some_and(|text| text.trim().to_ascii_lowercase().ends_with(" on web")) {
        return true;
    }
    raw_input_has_web_field(raw_input)
}

fn is_local_search_title(title: &str) -> bool {
    let lowered = title.trim().to_ascii_lowercase();
    ["search ", "find ", "grep ", "glob ", "list "]
        .into_iter()
        .any(|prefix| lowered.starts_with(prefix))
}

fn evaluate_read_only_mcp_request(
    name: Option<&str>,
    title: Option<&str>,
    parsed_input: &AcpRawInput,
) -> Option<bool> {
    let server = parsed_input
        .server_name
        .as_deref()
        .and_then(non_empty_trimmed);
    let input_tool = parsed_input
        .tool_name
        .as_deref()
        .and_then(non_empty_trimmed);

    if name.is_some_and(is_mcp_resource_tool) || title.is_some_and(is_mcp_resource_tool) {
        return Some(server.is_some_and(is_beamshift_mcp_server_name));
    }

    let mcp_title_tool = title
        .and_then(|text| text.strip_prefix("MCP Tool "))
        .and_then(non_empty_trimmed);
    let is_mcp_wrapper = name.is_some_and(|raw| raw.eq_ignore_ascii_case("call_mcp_tool"))
        || title.is_some_and(|raw| raw.eq_ignore_ascii_case("call_mcp_tool"))
        || mcp_title_tool.is_some();
    if is_mcp_wrapper {
        let tool_from_title = mcp_title_tool.and_then(|raw| {
            if is_mcp_prefixed(raw) {
                extract_beamshift_mcp_tool_name(raw)
            } else {
                Some(raw)
            }
        });
        if let Some(server_name) = server {
            if !is_beamshift_mcp_server_name(server_name) {
                return Some(false);
            }
            let tool_allowed = match (input_tool, tool_from_title) {
                (Some(a), Some(b)) => a == b && is_allowed_read_only_beamshift_mcp_tool(a),
                (Some(tool), None) | (None, Some(tool)) => {
                    is_allowed_read_only_beamshift_mcp_tool(tool)
                }
                (None, None) => false,
            };
            return Some(tool_allowed);
        }
        return Some(
            mcp_title_tool
                .and_then(extract_beamshift_mcp_tool_name)
                .is_some_and(is_allowed_read_only_beamshift_mcp_tool),
        );
    }

    if let Some(tool_name) = name.map(|raw| strip_run_mcp_prefix(raw).unwrap_or(raw))
        && is_mcp_prefixed(tool_name)
    {
        let extracted = extract_beamshift_mcp_tool_name(tool_name);
        return Some(
            extracted.is_some_and(is_allowed_read_only_beamshift_mcp_tool)
                && input_tool.is_none_or(|tool| extracted == Some(tool))
                && server.is_none_or(is_beamshift_mcp_server_name),
        );
    }
    if name.is_none()
        && let Some(title_text) = title.map(|raw| strip_run_mcp_prefix(raw).unwrap_or(raw))
        && is_mcp_prefixed(title_text)
    {
        let extracted = extract_beamshift_mcp_tool_name(title_text);
        return Some(
            extracted.is_some_and(is_allowed_read_only_beamshift_mcp_tool)
                && input_tool.is_none_or(|tool| extracted == Some(tool))
                && server.is_none_or(is_beamshift_mcp_server_name),
        );
    }

    if let Some(server_name) = server {
        return Some(
            is_beamshift_mcp_server_name(server_name)
                && input_tool.is_some_and(is_allowed_read_only_beamshift_mcp_tool),
        );
    }

    None
}

const fn is_mutating_or_unknown_tool_kind(kind: Option<AcpToolKind>) -> bool {
    matches!(
        kind,
        Some(
            AcpToolKind::Edit
                | AcpToolKind::Delete
                | AcpToolKind::Move
                | AcpToolKind::Execute
                | AcpToolKind::Fetch
                | AcpToolKind::SwitchMode
                | AcpToolKind::Unknown
        )
    )
}

fn is_read_only_permission_allowed(params: &PermissionRequestParams) -> bool {
    let kind = params
        .tool_call
        .as_ref()
        .and_then(|tc| tc.kind)
        .or(params.kind);
    let name = params
        .tool_call
        .as_ref()
        .and_then(|tc| tc.name.as_deref())
        .or(params.name.as_deref())
        .and_then(non_empty_trimmed);
    let title = params
        .tool_call
        .as_ref()
        .and_then(|tc| tc.title.as_deref())
        .or(params.title.as_deref())
        .and_then(non_empty_trimmed);
    let raw_input = params
        .tool_call
        .as_ref()
        .and_then(|tc| tc.raw_input.as_ref())
        .or(params.raw_input.as_ref());

    if raw_input_has_command_field(raw_input)
        || raw_input_has_non_beamshift_mcp_server(raw_input)
        || is_web_request(kind, name, title, raw_input)
        || is_mutating_or_unknown_tool_kind(kind)
    {
        return false;
    }

    let parsed_input = raw_input
        .and_then(|val| serde_json::from_value::<AcpRawInput>(val.clone()).ok())
        .unwrap_or_default();

    if let Some(mcp_allowed) = evaluate_read_only_mcp_request(name, title, &parsed_input) {
        return mcp_allowed;
    }

    let has_mcp_key = raw_input_has_mcp_identity_key(raw_input);

    if let Some(tool_name) = name {
        return !has_mcp_key && is_allowed_read_only_builtin_tool(tool_name);
    }

    match kind {
        Some(AcpToolKind::Read) => {
            !has_mcp_key
                && match title {
                    Some(text) => {
                        is_allowed_read_only_builtin_tool(text) || text.starts_with("File ")
                    }
                    None => parsed_input
                        .path
                        .as_deref()
                        .and_then(non_empty_trimmed)
                        .is_some(),
                }
        }
        Some(AcpToolKind::Search) => {
            !has_mcp_key
                && title.is_some_and(|text| {
                    is_allowed_read_only_builtin_tool(text) || is_local_search_title(text)
                })
        }
        Some(AcpToolKind::Think) => {
            !has_mcp_key
                && match title {
                    Some(text) => is_allowed_read_only_builtin_tool(text),
                    None => parsed_input
                        .thought
                        .as_deref()
                        .and_then(non_empty_trimmed)
                        .is_some(),
                }
        }
        Some(AcpToolKind::Other) | None => {
            !has_mcp_key && title.is_some_and(is_allowed_read_only_builtin_tool)
        }
        Some(
            AcpToolKind::Edit
            | AcpToolKind::Delete
            | AcpToolKind::Move
            | AcpToolKind::Execute
            | AcpToolKind::Fetch
            | AcpToolKind::SwitchMode
            | AcpToolKind::Unknown,
        ) => false,
    }
}

fn select_permission_outcome(
    params: Option<&Value>,
    policy: AgyPermissionPolicy,
) -> PermissionOutcome {
    if matches!(policy, AgyPermissionPolicy::DenyAll) {
        return PermissionOutcome {
            outcome: "cancelled",
            option_id: None,
        };
    }
    let parsed: PermissionRequestParams = params
        .and_then(|value| serde_json::from_value(value.clone()).ok())
        .unwrap_or_default();
    if matches!(policy, AgyPermissionPolicy::ReadOnly) && !is_read_only_permission_allowed(&parsed)
    {
        return PermissionOutcome {
            outcome: "cancelled",
            option_id: None,
        };
    }
    let chosen = if matches!(policy, AgyPermissionPolicy::ReadOnly) {
        parsed
            .options
            .iter()
            .find(|option| option.kind == AcpPermissionOptionKind::AllowOnce)
            .or_else(|| parsed.options.iter().find(|option| option.kind.is_allow()))
            .map(|option| option.option_id.clone())
    } else {
        parsed
            .options
            .iter()
            .find(|option| option.kind.is_allow())
            .or_else(|| parsed.options.first())
            .map(|option| option.option_id.clone())
    };
    if chosen.is_some() {
        PermissionOutcome {
            outcome: "selected",
            option_id: chosen,
        }
    } else {
        PermissionOutcome {
            outcome: "cancelled",
            option_id: None,
        }
    }
}

fn spawn_agy(
    program: &OsStr,
    cwd: Option<&str>,
    skip_permissions: bool,
    beamshift_mcp_config_path: Option<&str>,
) -> Result<ChildProcess, DriverError> {
    let mut args = vec!["acp", "--stdio", "--disable-telemetry"];
    if skip_permissions {
        args.push("--dangerously-skip-permissions");
    }
    spawn_agy_process(
        AGY_DESCRIPTOR.binary_name,
        AGY_DESCRIPTOR.id,
        program,
        &args,
        cwd,
        beamshift_mcp_config_path,
    )
}

async fn rpc_call<P: Serialize>(
    child: &mut ChildProcess,
    id: u64,
    method: &'static str,
    params: P,
    captured_commands: &mut Option<Vec<SlashCommandDescriptor>>,
    permission_policy: AgyPermissionPolicy,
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
                reply_server_request(child, incoming, permission_policy)?;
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
    permission_policy: AgyPermissionPolicy,
) -> Result<(), DriverError> {
    let Some(id) = incoming.id else {
        return Ok(());
    };
    let method = incoming.method.as_deref().unwrap_or("");
    if method == "session/request_permission" {
        let outcome = select_permission_outcome(incoming.params.as_ref(), permission_policy);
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
        AgyPermissionPolicy::DenyAll,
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
        AgyPermissionPolicy::DenyAll,
    )
    .await;
    child.terminate().await;
    let raw_value = session_result?;

    let parsed: SessionNewResult =
        serde_json::from_value(raw_value).map_err(|source| DriverError::Deserialize { source })?;
    let (models, model_aliases) = parse_discovered_agy_models_and_aliases(&parsed);
    Ok(HarnessDiscovery {
        models,
        commands: captured_commands,
        model_aliases,
    })
}

fn strip_agy_effort_variant<'a>(model_id: &'a str, base_value: &str) -> Option<&'a str> {
    if model_id.len() <= base_value.len() {
        return None;
    }
    let (prefix, rest) = model_id.split_at_checked(base_value.len())?;
    if !prefix.eq_ignore_ascii_case(base_value) {
        return None;
    }
    rest.strip_prefix('-')
        .or_else(|| rest.strip_prefix('/'))
        .or_else(|| rest.strip_prefix(':'))
}

fn collect_agy_section_aliases(
    models_section: Option<&AcpModelsSection>,
    config_options: &[AcpConfigOption],
    aliases: &mut BTreeMap<String, String>,
) {
    let Some(model_option) = config_options.iter().find(|option| option.id == "model") else {
        return;
    };
    if let Some(section) = models_section {
        for choice in &model_option.options {
            let value = choice.value.trim();
            if value.is_empty() {
                continue;
            }
            for entry in &section.available_models {
                if let Some(tail) = strip_agy_effort_variant(entry.model_id.trim(), value)
                    && parse_effort_token(tail).is_some()
                {
                    record_model_alias(aliases, &entry.model_id, value);
                }
            }
        }
        if let (Some(current_model_id), Some(current_value)) = (
            section.current_model_id.as_deref(),
            model_option.current_value.as_deref(),
        ) {
            record_model_alias(aliases, current_model_id, current_value);
        }
    }
}

fn collect_agy_set_config_aliases(
    requested_model: &str,
    response: &Value,
) -> Vec<HarnessModelAlias> {
    let Ok(parsed) = serde_json::from_value::<AcpSetConfigResponse>(response.clone()) else {
        return Vec::new();
    };
    let mut aliases = BTreeMap::new();
    collect_agy_section_aliases(parsed.models.as_ref(), &parsed.config_options, &mut aliases);

    let config_current = parsed
        .config_options
        .iter()
        .find(|option| option.id == "model")
        .and_then(|option| option.current_value.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let models_current = parsed
        .models
        .as_ref()
        .and_then(|section| section.current_model_id.as_deref())
        .map(str::trim)
        .filter(|value| !value.is_empty());
    let top_current = parsed
        .current_model_id
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty());

    if let (Some(model_id), Some(config_value)) = (top_current, config_current) {
        record_model_alias(&mut aliases, model_id, config_value);
    }
    if let Some(resolved) = config_current.or(models_current).or(top_current) {
        record_model_alias(&mut aliases, requested_model, resolved);
    }
    finalize_model_aliases(aliases)
}

fn parse_discovered_agy_models_and_aliases(
    session: &SessionNewResult,
) -> (Vec<HarnessModel>, Vec<HarnessModelAlias>) {
    let mut aliases = BTreeMap::new();
    collect_agy_section_aliases(
        session.models.as_ref(),
        &session.config_options,
        &mut aliases,
    );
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
        return (Vec::new(), finalize_model_aliases(aliases));
    };

    let mut models = Vec::with_capacity(model_option.options.len());
    for choice in &model_option.options {
        let mut supported_efforts = Vec::new();
        for model_id in &available_ids {
            if let Some(rest) = strip_agy_effort_variant(model_id, choice.value.as_str())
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
            provider: None,
            context: None,
            default_effort,
            supported_efforts,
        });
    }
    (models, finalize_model_aliases(aliases))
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

fn collect_eager_beamshift_mcp_servers(
    servers: &[AcpMcpServer],
    init_caps: AgyInitCapabilities,
) -> Vec<String> {
    if !init_caps.supports_eager_mcp_servers {
        return Vec::new();
    }
    let mut eager = Vec::new();
    for server in servers {
        if (is_beamshift_mcp_server_name(&server.name)
            || is_beamshift_mcp_server_entry(&server.name, &server.command))
            && !eager.contains(&server.name)
        {
            eager.push(server.name.clone());
        }
    }
    eager
}

fn build_session_meta(
    spec: &SessionStartSpec,
    servers: &[AcpMcpServer],
    init_caps: AgyInitCapabilities,
) -> Option<AcpSessionMeta> {
    let mut parts = Vec::new();
    if let Some(append) = &spec.system_prompt_append
        && !append.trim().is_empty()
    {
        parts.push(append.trim().to_owned());
    }
    if spec.tool_policy.disable_tools {
        parts.push("Do not call any tools or run commands.".to_owned());
    } else {
        if spec.tool_policy.read_only {
            parts.push(
                "You are running in strictly read-only mode. Do not edit, create, or delete files, do not run shell commands, and do not mutate repository or board state."
                    .to_owned(),
            );
        }
        parts.push(
            "Do not call the native `ask_question` tool. Ask any clarifying questions directly in plain text in your reply."
                .to_owned(),
        );
    }
    if spec.tool_policy.disable_subagents {
        parts.push(
            "Do not use native harness subagent, swarm, or workflow tools (such as `invoke_subagent`, `define_subagent`, `run_workflow`, or `swarm`). When delegating work to subagents, use only the Beamshift MCP `subagent_*` tools if they are available in your session."
                .to_owned(),
        );
    }
    let system_prompt = if init_caps.supports_system_prompt_append {
        (!parts.is_empty()).then(|| SystemPromptMeta {
            append: parts.join("\n\n"),
        })
    } else {
        if !parts.is_empty() {
            warn!(
                dropped_parts = parts.len(),
                "agy server does not advertise systemPrompt.append support; dropping system prompt append instructions"
            );
        }
        None
    };
    let eager_mcp_servers = collect_eager_beamshift_mcp_servers(servers, init_caps);
    if system_prompt.is_none() && eager_mcp_servers.is_empty() {
        None
    } else {
        Some(AcpSessionMeta {
            antigravity: AntigravityMeta {
                system_prompt,
                eager_mcp_servers,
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
    if spec.tool_policy.disable_tools {
        Ok(LoadedMcpServers {
            servers: Vec::new(),
            scoped_names: Vec::new(),
        })
    } else if spec.tool_policy.read_only {
        let mut loaded = load_mcp_servers(None, spec.effective_beamshift_mcp_config_path()?)?;
        loaded.servers.retain(|server| {
            is_beamshift_mcp_server_name(&server.name)
                || is_beamshift_mcp_server_entry(&server.name, &server.command)
        });
        Ok(loaded)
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
    init_caps: AgyInitCapabilities,
    next_rpc_id: &mut u64,
    captured_commands: &mut Option<Vec<SlashCommandDescriptor>>,
    scoped_mcp_server_names: &mut Vec<String>,
) -> Result<Value, DriverError> {
    let permission_policy = permission_policy_for_spec(spec);
    if let Some(resume_id) = &spec.resume_session_id {
        let loaded = mcp_servers_for_spec(spec)?;
        record_scoped_names(scoped_mcp_server_names, loaded.scoped_names);
        let meta = build_session_meta(spec, &loaded.servers, init_caps);
        let load_params = SessionResumeParams {
            session_id: resume_id.clone(),
            cwd: spec.cwd.clone(),
            mcp_servers: loaded.servers,
            meta,
        };
        let load_id = *next_rpc_id;
        *next_rpc_id += 1;
        match rpc_call(
            child,
            load_id,
            "session/load",
            load_params,
            captured_commands,
            permission_policy,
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
        let meta = build_session_meta(spec, &loaded.servers, init_caps);
        let resume_params = SessionResumeParams {
            session_id: resume_id.clone(),
            cwd: spec.cwd.clone(),
            mcp_servers: loaded.servers,
            meta,
        };
        let resume_rpc_id = *next_rpc_id;
        *next_rpc_id += 1;
        return rpc_call(
            child,
            resume_rpc_id,
            "session/resume",
            resume_params,
            captured_commands,
            permission_policy,
        )
        .await;
    }

    let loaded = mcp_servers_for_spec(spec)?;
    record_scoped_names(scoped_mcp_server_names, loaded.scoped_names);
    let meta = build_session_meta(spec, &loaded.servers, init_caps);
    let new_params = SessionNewParams {
        cwd: spec.cwd.clone(),
        mcp_servers: loaded.servers,
        meta,
    };
    let new_id = *next_rpc_id;
    *next_rpc_id += 1;
    rpc_call(
        child,
        new_id,
        "session/new",
        new_params,
        captured_commands,
        permission_policy,
    )
    .await
}

async fn configure_agy_session(
    child: &mut ChildProcess,
    session_id: &str,
    spec: &SessionStartSpec,
    initial_effort: Option<ReasoningEffortLevel>,
    next_rpc_id: &mut u64,
    captured_commands: &mut Option<Vec<SlashCommandDescriptor>>,
    observed_aliases: &mut Vec<HarnessModelAlias>,
) -> Result<Option<ReasoningEffortLevel>, DriverError> {
    let permission_policy = permission_policy_for_spec(spec);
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
            permission_policy,
        )
        .await?;
        debug!(?response, "agy initial model configured");
        observed_aliases.extend(collect_agy_set_config_aliases(&spec.model, &response));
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
            permission_policy,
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
    permission_policy: AgyPermissionPolicy,
) -> Result<AgyInitCapabilities, DriverError> {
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
    let init_value = rpc_call(
        child,
        rpc_id,
        "initialize",
        init_params,
        captured_commands,
        permission_policy,
    )
    .await?;
    let mut caps = parse_init_capabilities(&init_value);
    caps.supports_image_prompt = match image_support {
        ImagePromptSupport::Always => true,
        ImagePromptSupport::Negotiated => caps.supports_image_prompt,
        ImagePromptSupport::Unsupported => false,
    };
    Ok(caps)
}

struct AgyHandshakeResult {
    session_id: String,
    supports_image_prompt: bool,
    current_effort: Option<ReasoningEffortLevel>,
    commands: Vec<SlashCommandDescriptor>,
    observed_aliases: Vec<HarnessModelAlias>,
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

    let permission_policy = permission_policy_for_spec(spec);
    let init_caps = initialize_agy_connection(
        child,
        image_support,
        &mut next_rpc_id,
        &mut captured_commands,
        permission_policy,
    )
    .await?;

    let session_value = open_or_resume_agy_session(
        child,
        spec,
        init_caps,
        &mut next_rpc_id,
        &mut captured_commands,
        scoped_mcp_server_names,
    )
    .await?;

    let parsed: SessionNewResult = serde_json::from_value(session_value)
        .map_err(|source| DriverError::Deserialize { source })?;
    let mut initial_aliases = BTreeMap::new();
    collect_agy_section_aliases(
        parsed.models.as_ref(),
        &parsed.config_options,
        &mut initial_aliases,
    );
    let mut observed_aliases = finalize_model_aliases(initial_aliases);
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
            permission_policy,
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
        &mut observed_aliases,
    )
    .await?;

    let commands = captured_commands.unwrap_or_else(|| {
        normalize_slash_commands(Vec::new(), AGY_DESCRIPTOR.capabilities.compact)
    });

    Ok(AgyHandshakeResult {
        session_id,
        supports_image_prompt: init_caps.supports_image_prompt,
        current_effort,
        commands,
        observed_aliases,
        next_rpc_id,
    })
}

async fn start_agy_session(
    spec: SessionStartSpec,
    program: OsString,
    events: Arc<dyn TurnEventSink>,
    image_support: ImagePromptSupport,
) -> Result<StartedSession, DriverError> {
    start_agy_session_with_brain_dir(
        spec,
        program,
        events,
        image_support,
        default_transcript_brain_dir(),
    )
    .await
}

async fn start_agy_session_with_brain_dir(
    spec: SessionStartSpec,
    program: OsString,
    events: Arc<dyn TurnEventSink>,
    image_support: ImagePromptSupport,
    transcript_brain_dir: Option<PathBuf>,
) -> Result<StartedSession, DriverError> {
    let permission_policy = permission_policy_for_spec(&spec);
    let skip_permissions = matches!(permission_policy, AgyPermissionPolicy::AllowAll);
    let beamshift_mcp = spec.effective_beamshift_mcp_config_path()?;
    let mut child = spawn_agy(&program, Some(&spec.cwd), skip_permissions, beamshift_mcp)?;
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

    if !handshake.observed_aliases.is_empty() {
        events.record_model_aliases(handshake.observed_aliases);
    }

    let attachments_root = spec.attachments_root_path().to_path_buf();
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let transcript_watcher =
        TranscriptWatcher::new(transcript_brain_dir.as_deref(), &handshake.session_id);
    let search_transcript_offsets = {
        let brain_dir = transcript_brain_dir.clone();
        let session_id = handshake.session_id.clone();
        tokio::task::spawn_blocking(move || {
            snapshot_transcript_offsets(brain_dir.as_deref(), &session_id)
        })
        .await
        .unwrap_or_default()
    };
    let notice_cursor = {
        let brain_dir = transcript_brain_dir.clone();
        let session_id = handshake.session_id.clone();
        tokio::task::spawn_blocking(move || {
            snapshot_notice_cursor(brain_dir.as_deref(), &session_id)
        })
        .await
        .unwrap_or_default()
    };
    let actor = AgySessionActor {
        child,
        events,
        harness: spec.harness,
        cwd: spec.cwd,
        attachments_root,
        session_id: handshake.session_id.clone(),
        known_commands: handshake.commands.clone(),
        supports_image_prompt: handshake.supports_image_prompt,
        permission_policy,
        current_model: spec.model,
        current_effort: handshake.current_effort,
        next_rpc_id: handshake.next_rpc_id,
        active_turn: None,
        background_tasks: AgyBackgroundTaskTracker::default(),
        scoped_mcp_server_names,
        transcript_brain_dir,
        transcript_watcher,
        last_handled_text_only_step: None,
        consumed_search_steps: BTreeSet::new(),
        search_transcript_offsets,
        transcript_check_generation: 0,
        pending_transcript_check: None,
        search_lookup_generation: 0,
        pending_search_lookup: None,
        notice_cursor,
        notice_scan_generation: 0,
        pending_notice_scan: None,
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
    permission_policy: AgyPermissionPolicy,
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
        permission_policy,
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SessionUpdateOutcome {
    Continue,
    CompleteOutOfTurn,
    CheckTranscriptForBackgroundWait,
    EnteredWaitingViaStateUpdate,
    ResolvePendingSearchResults,
}

fn is_substantive_out_of_turn_update(update: &SessionUpdateBody) -> bool {
    match update.session_update {
        SessionUpdateKind::AgentMessageChunk | SessionUpdateKind::AgentThoughtChunk => {
            extract_chunk_text(update.content.clone()).is_some()
        }
        SessionUpdateKind::ToolCall => true,
        SessionUpdateKind::UserMessageChunk
        | SessionUpdateKind::ToolCallUpdate
        | SessionUpdateKind::UsageUpdate
        | SessionUpdateKind::StateUpdate
        | SessionUpdateKind::AvailableCommandsUpdate
        | SessionUpdateKind::ConfigOptionUpdate
        | SessionUpdateKind::Unknown => false,
    }
}

fn is_terminal_tool_status(status: Option<&str>) -> bool {
    let Some(status) = status else {
        return false;
    };
    matches!(
        status.trim().to_ascii_lowercase().as_str(),
        "completed"
            | "done"
            | "succeeded"
            | "failed"
            | "error"
            | "cancelled"
            | "canceled"
            | "skipped"
    )
}

fn should_cancel_transcript_check(update: &SessionUpdateBody) -> bool {
    match update.session_update {
        SessionUpdateKind::AgentThoughtChunk
        | SessionUpdateKind::UserMessageChunk
        | SessionUpdateKind::ToolCall
        | SessionUpdateKind::StateUpdate => true,
        SessionUpdateKind::ToolCallUpdate => is_terminal_tool_status(update.status.as_deref()),
        SessionUpdateKind::AgentMessageChunk
        | SessionUpdateKind::UsageUpdate
        | SessionUpdateKind::AvailableCommandsUpdate
        | SessionUpdateKind::ConfigOptionUpdate
        | SessionUpdateKind::Unknown => false,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AgyTurnOrigin {
    Prompt,
    OutOfTurn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackgroundWaitState {
    Foreground,
    Waiting,
}

struct OpenAgyToolCall {
    name: String,
    web_search_query: Option<String>,
    buffered_output: Option<String>,
}

struct PendingTranscriptSearchResult {
    call_id: String,
    query: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptRecoveryMode {
    Disabled,
    Enabled,
}

const AGY_BACKGROUND_HANDOFF_PREFIX: &str = "Tool is running as a background task with task id: ";

fn is_command_execution_tool(tool_name: &str) -> bool {
    matches!(
        tool_name.trim().to_ascii_lowercase().as_str(),
        "run_command" | "bash" | "shell" | "execute_command"
    )
}

fn is_valid_agy_background_task_id(candidate: &str) -> bool {
    !candidate.is_empty()
        && candidate
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'_' | b'/' | b'-'))
}

fn parse_agy_background_handoff(content: &str) -> Option<(String, Option<String>)> {
    let mut lines = content.lines();
    let first_line = lines.next()?.trim();
    let handoff_rest = if let Some(rest) = first_line.strip_prefix(AGY_BACKGROUND_HANDOFF_PREFIX) {
        rest
    } else if first_line.starts_with("Created At:") {
        lines
            .next()?
            .trim()
            .strip_prefix(AGY_BACKGROUND_HANDOFF_PREFIX)?
    } else {
        return None;
    };
    let task_id = handoff_rest.trim();
    if !is_valid_agy_background_task_id(task_id) {
        return None;
    }
    let mut description = None;
    for line in lines {
        let trimmed = line.trim();
        if let Some(rest) = trimmed.strip_prefix("Task Description:") {
            let candidate = rest.trim();
            if !candidate.is_empty() {
                description = Some(candidate.to_owned());
                break;
            }
        }
    }
    Some((task_id.to_owned(), description))
}

fn extract_command_from_serialized_input(raw_input: &str) -> Option<String> {
    let parsed: AcpRawInput = serde_json::from_str(raw_input).ok()?;
    parsed
        .command_line
        .as_deref()
        .or(parsed.command.as_deref())
        .and_then(non_empty_trimmed)
        .map(str::to_owned)
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct TrackedAgyBackgroundTask {
    task: HarnessBackgroundTask,
    has_explicit_tool_name: bool,
    has_explicit_command: bool,
    confirmed_by_state_update: bool,
}

#[derive(Default)]
struct AgyBackgroundTaskTracker {
    tasks: BTreeMap<String, TrackedAgyBackgroundTask>,
    recent_command_calls: HashMap<String, (String, String)>,
}

impl AgyBackgroundTaskTracker {
    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    fn clear_all(&mut self) {
        self.tasks.clear();
        self.recent_command_calls.clear();
    }

    fn clear_tasks(&mut self) {
        self.tasks.clear();
    }

    fn has_confirmed_tasks(&self) -> bool {
        self.tasks
            .values()
            .any(|tracked| tracked.confirmed_by_state_update)
    }

    fn retain_live_command_calls(&mut self) {
        let tasks = &self.tasks;
        self.recent_command_calls.retain(|call_id, _| {
            tasks.contains_key(call_id)
                || tasks
                    .values()
                    .any(|tracked| tracked.task.call_id.as_ref() == Some(call_id))
        });
    }

    fn finish_turn(&mut self, turn_id: &str, events: &dyn TurnEventSink) {
        self.clear_unconfirmed(turn_id, events);
        self.retain_live_command_calls();
    }

    fn record_command_call(&mut self, call_id: String, name: String, input: String) {
        if is_command_execution_tool(&name) {
            drop(self.recent_command_calls.insert(call_id, (name, input)));
        }
    }

    fn emit_updated(&self, turn_id: &str, events: &dyn TurnEventSink) {
        let tasks = self
            .tasks
            .values()
            .map(|tracked| tracked.task.clone())
            .collect();
        emit_turn_event(
            events,
            turn_id,
            HarnessTurnEvent::BackgroundTasksUpdated { tasks },
        );
    }

    fn clear_unconfirmed(&mut self, turn_id: &str, events: &dyn TurnEventSink) {
        let before_len = self.tasks.len();
        self.tasks
            .retain(|_, tracked| tracked.confirmed_by_state_update);
        if self.tasks.len() != before_len {
            self.emit_updated(turn_id, events);
        }
    }

    fn record_background_handoff(
        &mut self,
        turn_id: &str,
        call_id: &str,
        command_call: &(String, String),
        content: &str,
        events: &dyn TurnEventSink,
    ) {
        let (recorded_name, raw_input) = command_call;
        let Some((task_id, description)) = parse_agy_background_handoff(content) else {
            return;
        };
        let input_cmd = extract_command_from_serialized_input(raw_input);
        let explicit_tool = non_empty_trimmed(recorded_name);
        let has_explicit_tool_name = explicit_tool.is_some();
        let tool_name = explicit_tool.unwrap_or("run_command").to_owned();
        let explicit_cmd = input_cmd.as_deref().or(description.as_deref());
        let has_explicit_command = explicit_cmd.is_some();
        let full_command = explicit_cmd.unwrap_or(task_id.as_str()).to_owned();
        let command = first_non_empty_line(&full_command)
            .unwrap_or(&full_command)
            .to_owned();
        let existing = self.tasks.get(&task_id);
        let started_at_ms =
            existing.map_or_else(current_unix_millis, |entry| entry.task.started_at_ms);
        let confirmed_by_state_update =
            existing.is_some_and(|entry| entry.confirmed_by_state_update);
        let entry = TrackedAgyBackgroundTask {
            task: HarnessBackgroundTask {
                id: task_id.clone(),
                call_id: (!call_id.is_empty()).then(|| call_id.to_owned()),
                tool_name,
                command,
                full_command,
                started_at_ms,
            },
            has_explicit_tool_name,
            has_explicit_command,
            confirmed_by_state_update,
        };
        let changed = existing.is_none_or(|prev| prev.task != entry.task);
        drop(self.tasks.insert(task_id, entry));
        if changed {
            self.emit_updated(turn_id, events);
        }
    }

    fn reconcile_state_update_background(&mut self, items: &[AcpBackgroundItem]) -> bool {
        let mut next = BTreeMap::new();
        for item in items {
            let entry = if let Some(existing) = self.tasks.get(&item.id) {
                let mut merged = existing.clone();
                merged.confirmed_by_state_update = true;
                if !merged.has_explicit_command
                    && let Some(cmd) = item.command.as_deref()
                {
                    cmd.clone_into(&mut merged.task.full_command);
                    first_non_empty_line(cmd)
                        .unwrap_or(cmd)
                        .clone_into(&mut merged.task.command);
                    merged.has_explicit_command = true;
                }
                if !merged.has_explicit_tool_name
                    && let Some(tool) = item.tool_name.as_deref()
                {
                    tool.clone_into(&mut merged.task.tool_name);
                    merged.has_explicit_tool_name = true;
                }
                merged
            } else {
                let recorded = self.recent_command_calls.get(&item.id);
                let input_cmd = recorded
                    .and_then(|(_, raw_input)| extract_command_from_serialized_input(raw_input));
                let explicit_tool = recorded
                    .and_then(|(name, _)| non_empty_trimmed(name))
                    .or(item.tool_name.as_deref());
                let has_explicit_tool_name = explicit_tool.is_some();
                let tool_name = explicit_tool.unwrap_or("background").to_owned();
                let explicit_cmd = input_cmd.as_deref().or(item.command.as_deref());
                let has_explicit_command = explicit_cmd.is_some();
                let full_command = explicit_cmd.unwrap_or(item.id.as_str()).to_owned();
                let command = first_non_empty_line(&full_command)
                    .unwrap_or(&full_command)
                    .to_owned();
                TrackedAgyBackgroundTask {
                    task: HarnessBackgroundTask {
                        id: item.id.clone(),
                        call_id: recorded.map(|_| item.id.clone()),
                        tool_name,
                        command,
                        full_command,
                        started_at_ms: item.started_at_ms.unwrap_or_else(current_unix_millis),
                    },
                    has_explicit_tool_name,
                    has_explicit_command,
                    confirmed_by_state_update: true,
                }
            };
            drop(next.insert(item.id.clone(), entry));
        }
        let visible_changed = next.len() != self.tasks.len()
            || next
                .iter()
                .zip(self.tasks.iter())
                .any(|((k1, v1), (k2, v2))| k1 != k2 || v1.task != v2.task);
        self.tasks = next;
        visible_changed
    }
}

struct ActiveAgyTurn {
    turn_id: String,
    in_flight_prompt_rpc_ids: BTreeSet<u64>,
    steered_prompt_rpc_ids: BTreeSet<u64>,
    resumed_from_waiting_pending_output: bool,
    transcript_recovery: TranscriptRecoveryMode,
    origin: AgyTurnOrigin,
    cancel_requested: bool,
    open_stream: Option<OpenStream>,
    stream_seq: u64,
    open_tool_calls: Vec<String>,
    open_tool_meta: BTreeMap<String, OpenAgyToolCall>,
    pending_search_results: Vec<PendingTranscriptSearchResult>,
    closed_tool_calls: HashSet<String>,
    last_step_produced_text: bool,
    background_wait: BackgroundWaitState,
}

impl ActiveAgyTurn {
    fn new(turn_id: String, prompt_rpc_id: u64) -> Self {
        Self {
            turn_id,
            in_flight_prompt_rpc_ids: BTreeSet::from([prompt_rpc_id]),
            steered_prompt_rpc_ids: BTreeSet::new(),
            resumed_from_waiting_pending_output: false,
            transcript_recovery: TranscriptRecoveryMode::Disabled,
            origin: AgyTurnOrigin::Prompt,
            cancel_requested: false,
            open_stream: None,
            stream_seq: 0,
            open_tool_calls: Vec::new(),
            open_tool_meta: BTreeMap::new(),
            pending_search_results: Vec::new(),
            closed_tool_calls: HashSet::new(),
            last_step_produced_text: false,
            background_wait: BackgroundWaitState::Foreground,
        }
    }

    fn new_out_of_turn(turn_id: String) -> Self {
        Self {
            turn_id,
            in_flight_prompt_rpc_ids: BTreeSet::new(),
            steered_prompt_rpc_ids: BTreeSet::new(),
            resumed_from_waiting_pending_output: false,
            transcript_recovery: TranscriptRecoveryMode::Disabled,
            origin: AgyTurnOrigin::OutOfTurn,
            cancel_requested: false,
            open_stream: None,
            stream_seq: 0,
            open_tool_calls: Vec::new(),
            open_tool_meta: BTreeMap::new(),
            pending_search_results: Vec::new(),
            closed_tool_calls: HashSet::new(),
            last_step_produced_text: false,
            background_wait: BackgroundWaitState::Foreground,
        }
    }

    const fn with_transcript_dir(mut self, has_transcript_dir: bool) -> Self {
        self.transcript_recovery = if has_transcript_dir {
            TranscriptRecoveryMode::Enabled
        } else {
            TranscriptRecoveryMode::Disabled
        };
        self
    }

    const fn is_out_of_turn(&self) -> bool {
        matches!(self.origin, AgyTurnOrigin::OutOfTurn)
    }

    const fn is_waiting_for_background(&self) -> bool {
        matches!(self.background_wait, BackgroundWaitState::Waiting)
    }

    fn resume_from_background_if_waiting(&mut self, events: &dyn TurnEventSink) {
        let was_waiting = self.is_waiting_for_background();
        self.background_wait = BackgroundWaitState::Foreground;
        if was_waiting {
            emit_turn_event(
                events,
                &self.turn_id,
                HarnessTurnEvent::TurnResumedFromBackground,
            );
        }
    }

    fn enter_background_wait(&mut self, events: &dyn TurnEventSink) {
        self.resumed_from_waiting_pending_output = false;
        self.background_wait = BackgroundWaitState::Waiting;
        emit_turn_event(
            events,
            &self.turn_id,
            HarnessTurnEvent::TurnWaitingForBackground,
        );
    }

    fn has_live_background_work(&self, background_tasks: &AgyBackgroundTaskTracker) -> bool {
        !self.open_tool_calls.is_empty() || background_tasks.has_confirmed_tasks()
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
        drop(self.open_tool_meta.remove(call_id));
        true
    }

    fn flush_open_tool_calls(&mut self, error_message: Option<&str>, events: &dyn TurnEventSink) {
        for call_id in self.open_tool_calls.drain(..) {
            if !self.closed_tool_calls.insert(call_id.clone()) {
                continue;
            }
            let buffered = self
                .open_tool_meta
                .remove(&call_id)
                .and_then(|meta| meta.buffered_output);
            let event = match error_message {
                Some(message) => HarnessTurnEvent::ToolError {
                    call_id,
                    message: message.to_owned(),
                },
                None => HarnessTurnEvent::ToolResult {
                    call_id,
                    content: buffered.unwrap_or_default(),
                },
            };
            emit_turn_event(events, &self.turn_id, event);
        }
        self.open_tool_meta.clear();
    }

    fn finish_tool_update(
        &mut self,
        call_id: String,
        update: &SessionUpdateBody,
        background_tasks: &mut AgyBackgroundTaskTracker,
        events: &dyn TurnEventSink,
    ) -> bool {
        let status = update.status.as_deref();
        let extracted = extract_tool_output_with_locations(
            update.content.as_ref(),
            update.raw_output.as_ref(),
            update.locations.as_ref(),
        );
        if !is_terminal_tool_status(status) {
            if !extracted.is_empty()
                && let Some(meta) = self.open_tool_meta.get_mut(&call_id)
            {
                meta.buffered_output = Some(extracted);
            }
            return false;
        }

        let command_call = background_tasks.recent_command_calls.remove(&call_id);
        let meta = self.open_tool_meta.get(&call_id);
        let is_web_search = meta.is_some_and(|entry| entry.name == "web_search");
        let query = meta.and_then(|entry| entry.web_search_query.clone());
        let buffered = meta.and_then(|entry| entry.buffered_output.clone());

        let effective_output = if extracted.is_empty() {
            buffered.unwrap_or_default()
        } else {
            extracted
        };

        let Some(event) =
            terminal_tool_event_from_output(call_id.clone(), status, effective_output)
        else {
            return false;
        };

        let defer_to_transcript = self.transcript_recovery == TranscriptRecoveryMode::Enabled
            && is_web_search
            && matches!(&event, HarnessTurnEvent::ToolResult { content, .. } if content.is_empty());

        if !self.close_tool_call(&call_id) {
            return false;
        }
        if defer_to_transcript {
            self.pending_search_results
                .push(PendingTranscriptSearchResult { call_id, query });
            return true;
        }
        let handoff = match (&event, command_call) {
            (HarnessTurnEvent::ToolResult { content, .. }, Some(command_call)) => {
                Some((command_call, content.clone()))
            }
            _ => None,
        };
        emit_turn_event(events, &self.turn_id, event);
        if let Some((command_call, content)) = handoff {
            background_tasks.record_background_handoff(
                &self.turn_id,
                &call_id,
                &command_call,
                &content,
                events,
            );
        }
        false
    }

    fn apply_tool_call(
        &mut self,
        update: &SessionUpdateBody,
        background_tasks: &mut AgyBackgroundTaskTracker,
        events: &dyn TurnEventSink,
    ) -> bool {
        self.resumed_from_waiting_pending_output = false;
        self.resume_from_background_if_waiting(events);
        self.last_step_produced_text = false;
        self.flush_stream(events);
        self.stream_seq += 1;
        let stream_id = format!("{}-tool-{}", self.turn_id, self.stream_seq);
        let call_id = update
            .tool_call_id
            .clone()
            .unwrap_or_else(|| stream_id.clone());
        let (name, input) = normalize_acp_tool_call_with_name(
            update.name.as_deref(),
            update.title.as_deref(),
            update.kind.as_deref(),
            update.raw_input.as_ref(),
        );
        let web_search_query = (name == "web_search")
            .then(|| extract_query_from_serialized_input(&input))
            .flatten();
        self.record_open_tool_call(&call_id);
        drop(self.open_tool_meta.insert(
            call_id.clone(),
            OpenAgyToolCall {
                name: name.clone(),
                web_search_query,
                buffered_output: None,
            },
        ));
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
        background_tasks.record_command_call(call_id.clone(), name.clone(), input.clone());
        emit_turn_event(
            events,
            &self.turn_id,
            HarnessTurnEvent::ToolCallEnd {
                call_id: call_id.clone(),
                name,
                input,
            },
        );
        self.finish_tool_update(call_id, update, background_tasks, events)
    }

    fn apply_state_update(
        &mut self,
        update: &SessionUpdateBody,
        background_tasks: &mut AgyBackgroundTaskTracker,
        events: &dyn TurnEventSink,
    ) -> SessionUpdateOutcome {
        if let AcpBackgroundItems::Present(items) = &update.background
            && background_tasks.reconcile_state_update_background(items)
        {
            background_tasks.emit_updated(&self.turn_id, events);
        }
        match update.state {
            Some(AcpSessionState::Idle) => {
                self.flush_stream(events);
                self.last_step_produced_text = false;
                if matches!(update.background, AcpBackgroundItems::Absent) {
                    background_tasks.clear_unconfirmed(&self.turn_id, events);
                }
                if self.has_live_background_work(background_tasks) {
                    if !self.is_waiting_for_background() && !self.cancel_requested {
                        self.enter_background_wait(events);
                        return SessionUpdateOutcome::EnteredWaitingViaStateUpdate;
                    }
                } else if !matches!(update.background, AcpBackgroundItems::Malformed)
                    && self.is_out_of_turn()
                    && self.in_flight_prompt_rpc_ids.is_empty()
                    && !self.cancel_requested
                {
                    return SessionUpdateOutcome::CompleteOutOfTurn;
                }
            }
            Some(AcpSessionState::Running) => {
                self.resumed_from_waiting_pending_output = false;
                self.resume_from_background_if_waiting(events);
            }
            Some(AcpSessionState::RequiresAction | AcpSessionState::Unknown) | None => {}
        }
        SessionUpdateOutcome::Continue
    }

    fn apply_session_update(
        &mut self,
        update: SessionUpdateBody,
        background_tasks: &mut AgyBackgroundTaskTracker,
        events: &dyn TurnEventSink,
    ) -> SessionUpdateOutcome {
        match update.session_update {
            SessionUpdateKind::AgentMessageChunk => {
                if let Some(text) = extract_chunk_text(update.content) {
                    self.resumed_from_waiting_pending_output = false;
                    self.resume_from_background_if_waiting(events);
                    self.last_step_produced_text = true;
                    self.push_chunk(OpenStreamKind::Text, text, events);
                }
            }
            SessionUpdateKind::AgentThoughtChunk => {
                if let Some(text) = extract_chunk_text(update.content) {
                    self.resumed_from_waiting_pending_output = false;
                    self.resume_from_background_if_waiting(events);
                    self.push_chunk(OpenStreamKind::Thinking, text, events);
                }
            }
            SessionUpdateKind::ToolCall => {
                if self.apply_tool_call(&update, background_tasks, events) {
                    return SessionUpdateOutcome::ResolvePendingSearchResults;
                }
            }
            SessionUpdateKind::ToolCallUpdate => {
                if let Some(call_id) = update.tool_call_id.clone() {
                    let is_terminal = is_terminal_tool_status(update.status.as_deref());
                    if is_terminal {
                        self.resumed_from_waiting_pending_output = false;
                        self.resume_from_background_if_waiting(events);
                        self.last_step_produced_text = false;
                    }
                    if self.finish_tool_update(call_id, &update, background_tasks, events) {
                        return SessionUpdateOutcome::ResolvePendingSearchResults;
                    }
                }
            }
            SessionUpdateKind::UsageUpdate => {
                self.flush_stream(events);
                let produced_text = self.last_step_produced_text;
                self.last_step_produced_text = false;
                if produced_text
                    && !self.cancel_requested
                    && !self.is_waiting_for_background()
                    && (self.is_out_of_turn() || !self.open_tool_calls.is_empty())
                {
                    return SessionUpdateOutcome::CheckTranscriptForBackgroundWait;
                }
            }
            SessionUpdateKind::StateUpdate => {
                return self.apply_state_update(&update, background_tasks, events);
            }
            SessionUpdateKind::UserMessageChunk
            | SessionUpdateKind::AvailableCommandsUpdate
            | SessionUpdateKind::ConfigOptionUpdate
            | SessionUpdateKind::Unknown => {}
        }
        SessionUpdateOutcome::Continue
    }

    fn flush_stream(&mut self, events: &dyn TurnEventSink) {
        if let Some(stream) = self.open_stream.take() {
            let event = match stream.kind {
                OpenStreamKind::Text => HarnessTurnEvent::TextEnd {
                    stream_id: stream.stream_id,
                    content: strip_duplicated_yaml_content_leak(&stream.content).into_owned(),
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
            if matches!(stream.kind, OpenStreamKind::Text)
                && is_leaked_yaml_delta_chunk(&stream.content, &delta)
            {
                debug!(
                    turn_id = %self.turn_id,
                    stream_id = %stream.stream_id,
                    "suppressed duplicated YAML parts/thoughtSignature chunk from agy stream"
                );
                return;
            }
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TranscriptCheckPurpose {
    CheckForWaiting,
    RecordWaitingStep,
}

struct PendingTranscriptCheck {
    turn_id: String,
    generation: u64,
    purpose: TranscriptCheckPurpose,
    handle: tokio::task::JoinHandle<TranscriptTailState>,
}

struct PendingSearchLookup {
    turn_id: String,
    generation: u64,
    handle: tokio::task::JoinHandle<Vec<(String, RecoveredTranscriptToolResult)>>,
}

struct PendingNoticeScan {
    turn_id: String,
    generation: u64,
    handle: tokio::task::JoinHandle<(TranscriptNoticeCursor, Vec<CapturedSystemNotice>)>,
}

struct AgySessionActor {
    child: ChildProcess,
    events: Arc<dyn TurnEventSink>,
    harness: HarnessId,
    cwd: String,
    attachments_root: PathBuf,
    session_id: String,
    known_commands: Vec<SlashCommandDescriptor>,
    supports_image_prompt: bool,
    permission_policy: AgyPermissionPolicy,
    current_model: String,
    current_effort: Option<ReasoningEffortLevel>,
    next_rpc_id: u64,
    active_turn: Option<ActiveAgyTurn>,
    background_tasks: AgyBackgroundTaskTracker,
    scoped_mcp_server_names: Vec<String>,
    transcript_brain_dir: Option<PathBuf>,
    transcript_watcher: TranscriptWatcher,
    last_handled_text_only_step: Option<u64>,
    consumed_search_steps: BTreeSet<u64>,
    search_transcript_offsets: TranscriptSearchOffsets,
    transcript_check_generation: u64,
    pending_transcript_check: Option<PendingTranscriptCheck>,
    search_lookup_generation: u64,
    pending_search_lookup: Option<PendingSearchLookup>,
    notice_cursor: TranscriptNoticeCursor,
    notice_scan_generation: u64,
    pending_notice_scan: Option<PendingNoticeScan>,
}

impl Drop for AgySessionActor {
    fn drop(&mut self) {
        if let Some(pending) = self.pending_transcript_check.take() {
            pending.handle.abort();
        }
        if let Some(pending) = self.pending_search_lookup.take() {
            pending.handle.abort();
        }
        if let Some(pending) = self.pending_notice_scan.take() {
            pending.handle.abort();
        }
        cleanup_scoped_mcp_schema_dirs(&self.scoped_mcp_server_names);
    }
}

impl AgySessionActor {
    fn cancel_pending_transcript_check(&mut self) {
        self.transcript_check_generation = self.transcript_check_generation.wrapping_add(1);
        if let Some(pending) = self.pending_transcript_check.take() {
            pending.handle.abort();
        }
    }

    fn cancel_pending_search_lookup(&mut self) {
        self.search_lookup_generation = self.search_lookup_generation.wrapping_add(1);
        if let Some(pending) = self.pending_search_lookup.take() {
            pending.handle.abort();
        }
    }

    fn cancel_pending_notice_scan(&mut self) {
        self.notice_scan_generation = self.notice_scan_generation.wrapping_add(1);
        if let Some(pending) = self.pending_notice_scan.take() {
            pending.handle.abort();
        }
    }

    async fn snapshot_notice_cursor(&mut self) {
        let brain_dir = self.transcript_brain_dir.clone();
        let session_id = self.session_id.clone();
        if let Ok(cursor) = tokio::task::spawn_blocking(move || {
            snapshot_notice_cursor(brain_dir.as_deref(), &session_id)
        })
        .await
        {
            self.notice_cursor = cursor;
        }
    }

    fn emit_captured_system_notices(
        &mut self,
        turn_id: &str,
        next_cursor: TranscriptNoticeCursor,
        notices: Vec<CapturedSystemNotice>,
    ) {
        self.notice_cursor = next_cursor;
        let Some(turn) = self.active_turn.as_ref() else {
            return;
        };
        if turn.turn_id != turn_id {
            return;
        }
        for notice in notices {
            emit_turn_event(
                self.events.as_ref(),
                turn_id,
                HarnessTurnEvent::SystemNotice {
                    category: notice.category,
                    source: notice.source,
                    content: notice.content,
                },
            );
        }
    }

    fn schedule_pending_notice_scan(&mut self) {
        if self.transcript_brain_dir.is_none() {
            return;
        }
        let Some(turn_id) = self.active_turn.as_ref().map(|turn| turn.turn_id.clone()) else {
            return;
        };
        self.cancel_pending_notice_scan();
        let brain_dir = self.transcript_brain_dir.clone();
        let session_id = self.session_id.clone();
        let cursor = self.notice_cursor.clone();
        let generation = self.notice_scan_generation;
        let handle = tokio::task::spawn_blocking(move || {
            scan_new_system_notices(brain_dir.as_deref(), &session_id, cursor, false)
        });
        self.pending_notice_scan = Some(PendingNoticeScan {
            turn_id,
            generation,
            handle,
        });
    }

    async fn flush_pending_system_notices(&mut self) {
        self.cancel_pending_notice_scan();
        if self.transcript_brain_dir.is_none() {
            return;
        }
        let Some(turn_id) = self.active_turn.as_ref().map(|turn| turn.turn_id.clone()) else {
            return;
        };
        let brain_dir = self.transcript_brain_dir.clone();
        let session_id = self.session_id.clone();
        let cursor = self.notice_cursor.clone();
        if let Ok((next_cursor, notices)) = tokio::task::spawn_blocking(move || {
            scan_new_system_notices(brain_dir.as_deref(), &session_id, cursor, true)
        })
        .await
        {
            self.emit_captured_system_notices(&turn_id, next_cursor, notices);
        }
    }

    fn finish_pending_notice_scan(
        &mut self,
        turn_id: &str,
        generation: u64,
        join_result: Result<
            (TranscriptNoticeCursor, Vec<CapturedSystemNotice>),
            tokio::task::JoinError,
        >,
    ) {
        if generation != self.notice_scan_generation {
            return;
        }
        match join_result {
            Ok((next_cursor, notices)) => {
                self.emit_captured_system_notices(turn_id, next_cursor, notices);
            }
            Err(err) => {
                debug!(error = %err, "agy transcript system notice scan did not complete");
            }
        }
    }

    async fn snapshot_search_offsets(&mut self) {
        let brain_dir = self.transcript_brain_dir.clone();
        let session_id = self.session_id.clone();
        if let Ok(offsets) = tokio::task::spawn_blocking(move || {
            snapshot_transcript_offsets(brain_dir.as_deref(), &session_id)
        })
        .await
        {
            self.search_transcript_offsets = offsets;
        }
    }

    fn active_turn_id_eligible_for_transcript_watch(&self) -> Option<String> {
        let turn = self.active_turn.as_ref()?;
        if turn.cancel_requested || turn.is_waiting_for_background() {
            return None;
        }
        if turn.is_out_of_turn() || !turn.open_tool_calls.is_empty() {
            Some(turn.turn_id.clone())
        } else {
            None
        }
    }

    fn apply_resolved_search_batch(
        &mut self,
        turn_id: &str,
        resolved: Vec<(String, RecoveredTranscriptToolResult)>,
    ) {
        let Some(turn) = self.active_turn.as_mut() else {
            return;
        };
        if turn.turn_id != turn_id || turn.pending_search_results.is_empty() {
            return;
        }
        let mut by_call: BTreeMap<String, RecoveredTranscriptToolResult> =
            resolved.into_iter().collect();
        let pending = std::mem::take(&mut turn.pending_search_results);
        let mut still_pending = Vec::new();
        for item in pending {
            if let Some(found) = by_call.remove(&item.call_id) {
                if let Some(step) = found.step_index {
                    self.consumed_search_steps.extend(std::iter::once(step));
                }
                emit_turn_event(
                    self.events.as_ref(),
                    turn_id,
                    HarnessTurnEvent::ToolResult {
                        call_id: item.call_id,
                        content: found.content,
                    },
                );
            } else {
                still_pending.push(item);
            }
        }
        turn.pending_search_results = still_pending;
    }

    fn schedule_pending_search_lookup(&mut self) {
        self.cancel_pending_search_lookup();
        let Some(turn) = self.active_turn.as_ref() else {
            return;
        };
        if turn.pending_search_results.is_empty() {
            return;
        }
        let turn_id = turn.turn_id.clone();
        let queries: Vec<(String, Option<String>)> = turn
            .pending_search_results
            .iter()
            .map(|item| (item.call_id.clone(), item.query.clone()))
            .collect();
        let brain_dir = self.transcript_brain_dir.clone();
        let session_id = self.session_id.clone();
        let consumed = self.consumed_search_steps.clone();
        let offsets = self.search_transcript_offsets;
        let generation = self.search_lookup_generation;
        let handle = tokio::task::spawn_blocking(move || {
            resolve_web_search_batch_in_transcript(
                brain_dir.as_deref(),
                &session_id,
                &queries,
                consumed,
                offsets,
            )
        });
        self.pending_search_lookup = Some(PendingSearchLookup {
            turn_id,
            generation,
            handle,
        });
    }

    async fn flush_pending_search_results(&mut self) {
        self.cancel_pending_search_lookup();
        let Some((turn_id, queries)) = self.active_turn.as_ref().and_then(|turn| {
            (!turn.pending_search_results.is_empty()).then(|| {
                (
                    turn.turn_id.clone(),
                    turn.pending_search_results
                        .iter()
                        .map(|item| (item.call_id.clone(), item.query.clone()))
                        .collect::<Vec<_>>(),
                )
            })
        }) else {
            return;
        };
        let brain_dir = self.transcript_brain_dir.clone();
        let session_id = self.session_id.clone();
        let consumed = self.consumed_search_steps.clone();
        let offsets = self.search_transcript_offsets;
        if let Ok(resolved) = tokio::task::spawn_blocking(move || {
            resolve_web_search_batch_in_transcript(
                brain_dir.as_deref(),
                &session_id,
                &queries,
                consumed,
                offsets,
            )
        })
        .await
        {
            self.apply_resolved_search_batch(&turn_id, resolved);
        }
        if let Some(turn) = self.active_turn.as_mut()
            && turn.turn_id == turn_id
        {
            for item in std::mem::take(&mut turn.pending_search_results) {
                emit_turn_event(
                    self.events.as_ref(),
                    &turn_id,
                    HarnessTurnEvent::ToolResult {
                        call_id: item.call_id,
                        content: String::new(),
                    },
                );
            }
        }
    }

    fn ensure_transcript_watching(&mut self) {
        if self.transcript_watcher.ensure_watching() {
            self.schedule_pending_search_lookup();
            self.schedule_pending_notice_scan();
            if let Some(turn_id) = self.active_turn_id_eligible_for_transcript_watch() {
                self.schedule_transcript_check(turn_id, TranscriptCheckPurpose::CheckForWaiting);
            }
        }
    }

    fn schedule_transcript_check(&mut self, turn_id: String, purpose: TranscriptCheckPurpose) {
        self.cancel_pending_transcript_check();
        let Some(path) =
            transcript_path_for_session(self.transcript_brain_dir.as_deref(), &self.session_id)
        else {
            return;
        };
        let generation = self.transcript_check_generation;
        let handle = tokio::task::spawn_blocking(move || inspect_transcript_tail(&path));
        self.pending_transcript_check = Some(PendingTranscriptCheck {
            turn_id,
            generation,
            purpose,
            handle,
        });
    }

    fn record_handled_text_only_step(&mut self, outcome: TranscriptTailState) {
        if let TranscriptTailState::TextOnlyPlannerDone {
            step_index: Some(step),
        } = outcome
            && self
                .last_handled_text_only_step
                .is_none_or(|handled| step > handled)
        {
            self.last_handled_text_only_step = Some(step);
        }
    }

    async fn record_tail_step_before_waiting_resume(&mut self) {
        let Some(path) =
            transcript_path_for_session(self.transcript_brain_dir.as_deref(), &self.session_id)
        else {
            return;
        };
        match tokio::task::spawn_blocking(move || inspect_transcript_tail(&path)).await {
            Ok(outcome) => self.record_handled_text_only_step(outcome),
            Err(err) => {
                debug!(error = %err, "agy transcript tail snapshot before steer did not complete");
            }
        }
    }

    fn finish_pending_search_lookup(
        &mut self,
        turn_id: &str,
        generation: u64,
        join_result: Result<Vec<(String, RecoveredTranscriptToolResult)>, tokio::task::JoinError>,
    ) {
        if generation != self.search_lookup_generation {
            return;
        }
        match join_result {
            Ok(resolved) => self.apply_resolved_search_batch(turn_id, resolved),
            Err(err) => {
                debug!(error = %err, "agy transcript search lookup task did not complete");
            }
        }
    }

    async fn finish_pending_transcript_check(
        &mut self,
        turn_id: &str,
        generation: u64,
        purpose: TranscriptCheckPurpose,
        join_result: Result<TranscriptTailState, tokio::task::JoinError>,
    ) {
        match join_result {
            Ok(outcome) => {
                self.handle_transcript_check_outcome(turn_id, generation, purpose, outcome)
                    .await;
            }
            Err(err) => {
                debug!(error = %err, "agy transcript inspection task did not complete");
            }
        }
    }

    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<SessionCommand>) {
        loop {
            tokio::select! {
                biased;
                cmd = commands.recv() => {
                    let Some(cmd) = cmd else {
                        self.cancel_pending_transcript_check();
                        self.cancel_pending_search_lookup();
                        self.cancel_pending_notice_scan();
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
                                self.handle_stdout_line(&text).await;
                            }
                        }
                        Some(Err(err)) => {
                            self.cancel_pending_transcript_check();
                            self.fail_active_turn(err.to_string()).await;
                            self.child.terminate().await;
                            break;
                        }
                        None => {
                            self.cancel_pending_transcript_check();
                            self.fail_active_turn("agy process exited unexpectedly".to_owned()).await;
                            break;
                        }
                    }
                }
                lookup = async {
                    if let Some(pending) = self.pending_search_lookup.as_mut() {
                        Some((
                            pending.turn_id.clone(),
                            pending.generation,
                            (&mut pending.handle).await,
                        ))
                    } else {
                        None
                    }
                }, if self.pending_search_lookup.is_some() => {
                    self.pending_search_lookup = None;
                    if let Some((turn_id, generation, join_result)) = lookup {
                        self.finish_pending_search_lookup(&turn_id, generation, join_result);
                    }
                }
                check = async {
                    if let Some(pending) = self.pending_transcript_check.as_mut() {
                        Some((
                            pending.turn_id.clone(),
                            pending.generation,
                            pending.purpose,
                            (&mut pending.handle).await,
                        ))
                    } else {
                        None
                    }
                }, if self.pending_transcript_check.is_some() => {
                    self.pending_transcript_check = None;
                    if let Some((turn_id, generation, purpose, join_result)) = check {
                        self.finish_pending_transcript_check(&turn_id, generation, purpose, join_result).await;
                    }
                }
                notice_scan = async {
                    if let Some(pending) = self.pending_notice_scan.as_mut() {
                        Some((
                            pending.turn_id.clone(),
                            pending.generation,
                            (&mut pending.handle).await,
                        ))
                    } else {
                        None
                    }
                }, if self.pending_notice_scan.is_some() => {
                    self.pending_notice_scan = None;
                    if let Some((turn_id, generation, join_result)) = notice_scan {
                        self.finish_pending_notice_scan(&turn_id, generation, join_result);
                    }
                }
                changed = self.transcript_watcher.wait_for_change(), if self.transcript_watcher.is_active() => {
                    if changed {
                        self.schedule_pending_search_lookup();
                        self.schedule_pending_notice_scan();
                        if let Some(turn_id) = self.active_turn_id_eligible_for_transcript_watch() {
                            self.schedule_transcript_check(
                                turn_id,
                                TranscriptCheckPurpose::CheckForWaiting,
                            );
                        }
                    }
                }
            }
        }
    }

    async fn handle_transcript_check_outcome(
        &mut self,
        turn_id: &str,
        generation: u64,
        purpose: TranscriptCheckPurpose,
        outcome: TranscriptTailState,
    ) {
        if generation != self.transcript_check_generation {
            return;
        }
        if purpose == TranscriptCheckPurpose::RecordWaitingStep {
            if self
                .active_turn
                .as_ref()
                .is_some_and(|turn| turn.turn_id == turn_id && turn.is_waiting_for_background())
            {
                self.record_handled_text_only_step(outcome);
            }
            return;
        }
        let TranscriptTailState::TextOnlyPlannerDone { step_index } = outcome else {
            return;
        };
        if let Some(step) = step_index
            && self
                .last_handled_text_only_step
                .is_some_and(|handled| step <= handled)
        {
            return;
        }
        let should_complete_oob = {
            let Some(turn) = self.active_turn.as_mut() else {
                return;
            };
            if turn.turn_id != turn_id || turn.cancel_requested || turn.is_waiting_for_background()
            {
                return;
            }
            let has_live_work = turn.has_live_background_work(&self.background_tasks);
            let can_complete = turn.is_out_of_turn() && turn.in_flight_prompt_rpc_ids.is_empty();
            if !has_live_work && !can_complete {
                return;
            }
            if let Some(step) = step_index {
                self.last_handled_text_only_step = Some(step);
            }
            if has_live_work {
                turn.flush_stream(self.events.as_ref());
                turn.enter_background_wait(self.events.as_ref());
            }
            !has_live_work
        };
        if should_complete_oob {
            self.complete_out_of_turn().await;
        }
    }

    async fn complete_out_of_turn(&mut self) {
        self.cancel_pending_transcript_check();
        self.flush_pending_search_results().await;
        self.flush_pending_system_notices().await;
        if let Some(mut turn) = self.active_turn.take() {
            turn.flush_stream(self.events.as_ref());
            turn.flush_open_tool_calls(None, self.events.as_ref());
            self.background_tasks
                .finish_turn(&turn.turn_id, self.events.as_ref());
            emit_turn_event(
                self.events.as_ref(),
                &turn.turn_id,
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            );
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
                let outcome = self.cancel_turn(&turn_id).await;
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
                self.cancel_pending_transcript_check();
                self.flush_pending_search_results().await;
                self.flush_pending_system_notices().await;
                self.background_tasks.clear_all();
                if let Some(mut turn) = self.active_turn.take() {
                    turn.flush_stream(self.events.as_ref());
                    turn.flush_open_tool_calls(Some("Session closed"), self.events.as_ref());
                    emit_turn_event(
                        self.events.as_ref(),
                        &turn.turn_id,
                        HarnessTurnEvent::TurnCompleted { cancelled: true },
                    );
                }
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

    async fn actor_rpc_call<P: Serialize>(
        &mut self,
        method: &'static str,
        params: P,
    ) -> Result<Value, DriverError> {
        let id = self.alloc_rpc_id();
        let request = JsonRpcRequest {
            jsonrpc: "2.0",
            id,
            method,
            params,
        };
        self.child.send_json(&request)?;
        loop {
            let Some(line_result) = self.child.recv_line().await else {
                return Err(DriverError::Protocol {
                    message: format!("agy closed stdout while waiting for {method} response"),
                });
            };
            let line = line_result?;
            if line.trim().is_empty() {
                continue;
            }
            let incoming: JsonRpcIncoming = serde_json::from_str(&line)
                .map_err(|source| DriverError::Deserialize { source })?;
            if let Some(incoming_method) = incoming.method.as_deref() {
                if incoming.id.is_some() {
                    reply_server_request(&self.child, incoming, self.permission_policy)?;
                } else if incoming_method == "session/update"
                    && let Some(params) = incoming.params
                {
                    self.handle_session_update(params).await;
                }
                continue;
            }
            let response_id = incoming.id.as_ref().and_then(Value::as_u64);
            if response_id == Some(id) {
                if let Some(error) = incoming.error {
                    return Err(DriverError::Protocol {
                        message: format!("agy {method} error ({}): {}", error.code, error.message),
                    });
                }
                return Ok(incoming.result.unwrap_or(Value::Null));
            }
            if let Some(other_id) = response_id {
                self.handle_prompt_rpc_response(other_id, incoming.result, incoming.error)
                    .await;
            }
        }
    }

    async fn apply_model_and_effort(
        &mut self,
        model: Option<String>,
        reasoning_effort: Option<ReasoningEffortLevel>,
    ) -> Result<(), DriverError> {
        if let Some(model) = model
            && !model.is_empty()
            && model != self.current_model
        {
            let params = SetConfigOptionParams {
                session_id: self.session_id.clone(),
                config_id: "model",
                value: model.clone(),
            };
            let response = self
                .actor_rpc_call("session/set_config_option", params)
                .await?;
            debug!(?response, "agy model config updated");
            let observed = collect_agy_set_config_aliases(&model, &response);
            if !observed.is_empty() {
                self.events.record_model_aliases(observed);
            }
            self.current_model = model;
        }
        if let Some(effort) = reasoning_effort
            && self.current_effort != Some(effort)
            && let Some(effort_str) = agy_effort_value(effort)
        {
            let params = SetConfigOptionParams {
                session_id: self.session_id.clone(),
                config_id: "thought_level",
                value: effort_str.to_owned(),
            };
            match self
                .actor_rpc_call("session/set_config_option", params)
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
        Ok(())
    }

    async fn start_turn(&mut self, request: TurnRequest) -> Result<(), DriverError> {
        if self
            .active_turn
            .as_ref()
            .is_some_and(|turn| !turn.is_out_of_turn())
        {
            return Err(DriverError::TurnAlreadyRunning);
        }
        self.apply_model_and_effort(request.model, request.reasoning_effort)
            .await?;

        let prepared = prepare_turn_attachments(
            &self.attachments_root,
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
        self.snapshot_search_offsets().await;
        self.child.send_json(&prompt_req)?;
        self.complete_out_of_turn().await;
        let turn_id = request.turn_id;
        self.active_turn = Some(
            ActiveAgyTurn::new(turn_id.clone(), prompt_rpc_id)
                .with_transcript_dir(self.transcript_brain_dir.is_some()),
        );
        if !self.background_tasks.is_empty() {
            self.background_tasks
                .emit_updated(&turn_id, self.events.as_ref());
        }
        self.ensure_transcript_watching();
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
        self.cancel_pending_transcript_check();
        let prepared = prepare_turn_attachments(
            &self.attachments_root,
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
        if self
            .active_turn
            .as_ref()
            .is_some_and(ActiveAgyTurn::is_waiting_for_background)
        {
            self.record_tail_step_before_waiting_resume().await;
            if self
                .active_turn
                .as_ref()
                .is_none_or(|turn| turn.turn_id != request.turn_id || turn.cancel_requested)
            {
                return Err(DriverError::NoActiveTurn);
            }
        }
        let steer_rpc_id = self.alloc_rpc_id();
        let prompt_req = build_session_prompt_request(
            steer_rpc_id,
            self.session_id.clone(),
            &request.prompt,
            prepared,
        );
        self.child.send_json(&prompt_req)?;
        self.cancel_pending_transcript_check();
        self.ensure_transcript_watching();
        let flushed_seq = if let Some(turn) = self.active_turn.as_mut() {
            let was_waiting_before_steer = turn.is_waiting_for_background();
            let inserted = turn.in_flight_prompt_rpc_ids.insert(steer_rpc_id);
            debug_assert!(inserted);
            let inserted_steer = turn.steered_prompt_rpc_ids.insert(steer_rpc_id);
            debug_assert!(inserted_steer);
            if was_waiting_before_steer {
                turn.resumed_from_waiting_pending_output = true;
            }
            turn.flush_stream(self.events.as_ref());
            turn.resume_from_background_if_waiting(self.events.as_ref());
            self.events.current_event_seq(&turn.turn_id)
        } else {
            None
        };
        Ok(flushed_seq)
    }

    async fn start_command(&mut self, request: SlashCommandRequest) -> Result<(), DriverError> {
        if self
            .active_turn
            .as_ref()
            .is_some_and(|turn| !turn.is_out_of_turn())
        {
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
        self.snapshot_search_offsets().await;
        self.child.send_json(&prompt_req)?;
        self.complete_out_of_turn().await;
        let turn_id = request.turn_id;
        self.active_turn = Some(
            ActiveAgyTurn::new(turn_id.clone(), prompt_rpc_id)
                .with_transcript_dir(self.transcript_brain_dir.is_some()),
        );
        if !self.background_tasks.is_empty() {
            self.background_tasks
                .emit_updated(&turn_id, self.events.as_ref());
        }
        self.ensure_transcript_watching();
        Ok(())
    }

    async fn cancel_turn(&mut self, turn_id: &str) -> Result<(), DriverError> {
        let complete_oob_now = {
            let Some(turn) = &mut self.active_turn else {
                return Ok(());
            };
            if turn.turn_id != turn_id {
                return Ok(());
            }
            turn.cancel_requested = true;
            turn.is_out_of_turn() && turn.in_flight_prompt_rpc_ids.is_empty()
        };
        self.cancel_pending_transcript_check();
        let cancel_msg = JsonRpcNotification {
            jsonrpc: "2.0",
            method: "session/cancel",
            params: SessionCancelParams {
                session_id: self.session_id.clone(),
            },
        };
        let send_result = self.child.send_json(&cancel_msg);
        if complete_oob_now {
            self.flush_pending_search_results().await;
            self.flush_pending_system_notices().await;
            if let Some(mut turn) = self.active_turn.take() {
                turn.flush_stream(self.events.as_ref());
                turn.flush_open_tool_calls(Some("Tool call cancelled"), self.events.as_ref());
                self.background_tasks
                    .finish_turn(&turn.turn_id, self.events.as_ref());
                emit_turn_event(
                    self.events.as_ref(),
                    &turn.turn_id,
                    HarnessTurnEvent::TurnCompleted { cancelled: true },
                );
            }
        }
        send_result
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
            self.permission_policy,
        )
        .await?;
        if let Some(commands) = captured_commands {
            self.update_known_commands(commands);
        }
        self.session_id.clone_from(&forked_id);
        self.background_tasks.clear_all();
        self.last_handled_text_only_step = None;
        self.consumed_search_steps.clear();
        self.snapshot_search_offsets().await;
        self.snapshot_notice_cursor().await;
        self.transcript_watcher =
            TranscriptWatcher::new(self.transcript_brain_dir.as_deref(), &self.session_id);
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
            AgyPermissionPolicy::DenyAll,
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
                session_id: compact_session_id.clone(),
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
                    reply_server_request(&self.child, incoming, AgyPermissionPolicy::DenyAll)?;
                } else if method == "session/update"
                    && let Some(params) = incoming.params
                {
                    self.reconcile_background_during_compact(&params);
                    apply_compact_session_update(params, &compact_session_id, &mut summary);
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

    async fn handle_stdout_line(&mut self, line: &str) {
        let incoming: JsonRpcIncoming = match serde_json::from_str(line) {
            Ok(msg) => msg,
            Err(err) => {
                warn!(error = %err, "failed to parse agy JSON-RPC line");
                return;
            }
        };

        if let Some(method) = incoming.method.as_deref() {
            if incoming.id.is_some() {
                if let Err(err) =
                    reply_server_request(&self.child, incoming, self.permission_policy)
                {
                    warn!(error = %err, "failed to reply to agy server request");
                }
                return;
            }
            if method == "session/update"
                && let Some(params) = incoming.params
            {
                self.handle_session_update(params).await;
            }
            return;
        }

        let response_id = incoming.id.as_ref().and_then(Value::as_u64);
        let Some(response_id) = response_id else {
            return;
        };
        self.handle_prompt_rpc_response(response_id, incoming.result, incoming.error)
            .await;
    }

    fn emit_failed_steer_and_restore_waiting(&mut self, error: &JsonRpcErrorBody) {
        if let Some(turn) = self.active_turn.as_mut()
            && !turn.cancel_requested
        {
            turn.flush_stream(self.events.as_ref());
            emit_turn_event(
                self.events.as_ref(),
                &turn.turn_id,
                HarnessTurnEvent::CommandOutput {
                    content: format!("Steer request failed ({}): {}", error.code, error.message),
                    is_error: true,
                },
            );
            if turn.steered_prompt_rpc_ids.is_empty()
                && turn.resumed_from_waiting_pending_output
                && !turn.is_waiting_for_background()
            {
                turn.enter_background_wait(self.events.as_ref());
            }
        }
    }

    async fn handle_prompt_rpc_response(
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
                if was_steered {
                    self.emit_failed_steer_and_restore_waiting(&error);
                }
            } else {
                debug!(
                    rpc_id = response_id,
                    "superseded agy session/prompt rpc yielded while steered turn remains active"
                );
            }
            return;
        }
        if let Some(error_body) = error.as_ref()
            && was_steered
            && self.active_turn.as_ref().is_some_and(|turn| {
                turn.is_out_of_turn()
                    && !turn.cancel_requested
                    && turn.resumed_from_waiting_pending_output
            })
        {
            warn!(
                rpc_id = response_id,
                code = error_body.code,
                message = %error_body.message,
                "agy steered session/prompt rpc on waiting out-of-turn continuation returned error"
            );
            self.emit_failed_steer_and_restore_waiting(error_body);
            return;
        }
        self.cancel_pending_transcript_check();
        self.flush_pending_search_results().await;
        self.flush_pending_system_notices().await;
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
            self.background_tasks
                .finish_turn(&turn.turn_id, self.events.as_ref());
            emit_turn_event(self.events.as_ref(), &turn.turn_id, event);
        }
    }

    async fn handle_session_update(&mut self, params: Value) {
        let parsed: SessionUpdateParams = match serde_json::from_value(params) {
            Ok(update) => update,
            Err(err) => {
                debug!(error = %err, "ignoring unrecognized agy session/update payload");
                return;
            }
        };
        if let Some(update_session_id) = parsed.session_id.as_deref()
            && update_session_id != self.session_id
        {
            debug!(
                expected = %self.session_id,
                received = %update_session_id,
                "ignoring agy session/update for different session"
            );
            return;
        }
        let update = parsed.update;
        if update.session_update == SessionUpdateKind::AvailableCommandsUpdate {
            if let Some(commands) = update.available_commands {
                self.update_known_commands(parse_acp_available_commands(commands));
            }
            return;
        }
        if update.session_update == SessionUpdateKind::ConfigOptionUpdate {
            if let Some(config_options) = update.config_options
                && let Some(resolved) = config_options
                    .iter()
                    .find(|option| option.id == "model")
                    .and_then(|option| option.current_value.as_deref())
            {
                let mut aliases = BTreeMap::new();
                record_model_alias(&mut aliases, &self.current_model, resolved);
                let finalized = finalize_model_aliases(aliases);
                if !finalized.is_empty() {
                    self.events.record_model_aliases(finalized);
                }
            }
            return;
        }
        let should_ensure_watch = matches!(
            update.session_update,
            SessionUpdateKind::UsageUpdate
                | SessionUpdateKind::ToolCall
                | SessionUpdateKind::StateUpdate
        ) || (update.session_update
            == SessionUpdateKind::AgentMessageChunk
            && self.transcript_watcher.is_active());
        if should_cancel_transcript_check(&update) {
            self.cancel_pending_transcript_check();
        }
        if self.active_turn.is_none() {
            if update.session_update == SessionUpdateKind::StateUpdate {
                self.apply_between_turn_state_update(&update).await;
                return;
            }
            if !is_substantive_out_of_turn_update(&update) {
                return;
            }
            let oob_turn_id = format!("{OUT_OF_TURN_ID_PREFIX}{}", Uuid::new_v4());
            self.active_turn = Some(
                ActiveAgyTurn::new_out_of_turn(oob_turn_id.clone())
                    .with_transcript_dir(self.transcript_brain_dir.is_some()),
            );
            if !self.background_tasks.is_empty() {
                self.background_tasks
                    .emit_updated(&oob_turn_id, self.events.as_ref());
            }
        }
        let should_flush_pending_searches = matches!(
            update.session_update,
            SessionUpdateKind::AgentMessageChunk
                | SessionUpdateKind::AgentThoughtChunk
                | SessionUpdateKind::ToolCall
                | SessionUpdateKind::UsageUpdate
                | SessionUpdateKind::StateUpdate
        );
        if should_flush_pending_searches {
            self.flush_pending_search_results().await;
        }
        let outcome = match &mut self.active_turn {
            Some(turn) => {
                turn.apply_session_update(update, &mut self.background_tasks, self.events.as_ref())
            }
            None => SessionUpdateOutcome::Continue,
        };
        self.dispatch_session_update_outcome(outcome, should_ensure_watch)
            .await;
    }

    fn reconcile_between_turn_background(&mut self, items: &[AcpBackgroundItem]) {
        let changed = self
            .background_tasks
            .reconcile_state_update_background(items);
        self.background_tasks.retain_live_command_calls();
        debug!(
            changed,
            active_background_tasks = self.background_tasks.tasks.len(),
            "reconciled agy background tasks between turns"
        );
    }

    async fn apply_between_turn_state_update(&mut self, update: &SessionUpdateBody) {
        let AcpBackgroundItems::Present(items) = &update.background else {
            return;
        };
        self.reconcile_between_turn_background(items);
        if self.background_tasks.is_empty() || update.state == Some(AcpSessionState::Running) {
            return;
        }
        let mut turn =
            ActiveAgyTurn::new_out_of_turn(format!("{OUT_OF_TURN_ID_PREFIX}{}", Uuid::new_v4()))
                .with_transcript_dir(self.transcript_brain_dir.is_some());
        self.background_tasks
            .emit_updated(&turn.turn_id, self.events.as_ref());
        turn.enter_background_wait(self.events.as_ref());
        self.active_turn = Some(turn);
        self.dispatch_session_update_outcome(
            SessionUpdateOutcome::EnteredWaitingViaStateUpdate,
            true,
        )
        .await;
    }

    fn reconcile_background_during_compact(&mut self, params: &Value) {
        let Ok(parsed) = SessionUpdateParams::deserialize(params) else {
            return;
        };
        if parsed.session_id.as_deref() == Some(self.session_id.as_str())
            && parsed.update.session_update == SessionUpdateKind::StateUpdate
            && let AcpBackgroundItems::Present(items) = &parsed.update.background
        {
            self.reconcile_between_turn_background(items);
        }
    }

    async fn dispatch_session_update_outcome(
        &mut self,
        outcome: SessionUpdateOutcome,
        should_ensure_watch: bool,
    ) {
        match outcome {
            SessionUpdateOutcome::Continue => {
                if should_ensure_watch {
                    self.ensure_transcript_watching();
                }
            }
            SessionUpdateOutcome::ResolvePendingSearchResults => {
                self.schedule_pending_search_lookup();
                if self
                    .active_turn
                    .as_ref()
                    .is_some_and(|turn| !turn.pending_search_results.is_empty())
                {
                    self.ensure_transcript_watching();
                }
            }
            SessionUpdateOutcome::CompleteOutOfTurn => {
                self.complete_out_of_turn().await;
            }
            SessionUpdateOutcome::CheckTranscriptForBackgroundWait => {
                if should_ensure_watch {
                    self.ensure_transcript_watching();
                }
                if let Some(turn_id) = self.active_turn.as_ref().map(|turn| turn.turn_id.clone()) {
                    self.schedule_transcript_check(
                        turn_id,
                        TranscriptCheckPurpose::CheckForWaiting,
                    );
                }
            }
            SessionUpdateOutcome::EnteredWaitingViaStateUpdate => {
                if should_ensure_watch {
                    self.ensure_transcript_watching();
                }
                if let Some(turn_id) = self.active_turn.as_ref().map(|turn| turn.turn_id.clone()) {
                    self.schedule_transcript_check(
                        turn_id,
                        TranscriptCheckPurpose::RecordWaitingStep,
                    );
                }
            }
        }
    }

    async fn fail_active_turn(&mut self, message: String) {
        self.cancel_pending_transcript_check();
        self.flush_pending_search_results().await;
        self.flush_pending_system_notices().await;
        if let Some(mut turn) = self.active_turn.take() {
            turn.flush_stream(self.events.as_ref());
            turn.flush_open_tool_calls(Some(&message), self.events.as_ref());
            if !self.background_tasks.is_empty() {
                self.background_tasks.clear_tasks();
                self.background_tasks
                    .emit_updated(&turn.turn_id, self.events.as_ref());
            }
            self.background_tasks.clear_all();
            emit_turn_event(
                self.events.as_ref(),
                &turn.turn_id,
                HarnessTurnEvent::TurnFailed { message },
            );
        } else {
            self.background_tasks.clear_all();
        }
    }

    const fn alloc_rpc_id(&mut self) -> u64 {
        let id = self.next_rpc_id;
        self.next_rpc_id += 1;
        id
    }
}

fn apply_compact_session_update(params: Value, compact_session_id: &str, summary: &mut String) {
    let parsed = match serde_json::from_value::<SessionUpdateParams>(params) {
        Ok(parsed) => parsed,
        Err(err) => {
            debug!(error = %err, "ignoring unrecognized agy session/update during compact");
            return;
        }
    };
    if let Some(update_session_id) = parsed.session_id.as_deref()
        && update_session_id != compact_session_id
    {
        debug!(
            expected = %compact_session_id,
            received = %update_session_id,
            "ignoring agy session/update for different session during compact"
        );
        return;
    }
    match parsed.update.session_update {
        SessionUpdateKind::AgentMessageChunk => {
            if let Some(text) = extract_chunk_text(parsed.update.content) {
                summary.push_str(&text);
            }
        }
        SessionUpdateKind::ToolCall => {
            summary.clear();
        }
        SessionUpdateKind::AgentThoughtChunk
        | SessionUpdateKind::UserMessageChunk
        | SessionUpdateKind::ToolCallUpdate
        | SessionUpdateKind::UsageUpdate
        | SessionUpdateKind::StateUpdate
        | SessionUpdateKind::AvailableCommandsUpdate
        | SessionUpdateKind::ConfigOptionUpdate
        | SessionUpdateKind::Unknown => {}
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

fn extract_query_from_serialized_input(raw_input: &str) -> Option<String> {
    let parsed: AcpRawInput = serde_json::from_str(raw_input).ok()?;
    parsed
        .query
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(str::to_owned)
}

fn normalize_acp_tool_call_with_name(
    name: Option<&str>,
    title: Option<&str>,
    kind: Option<&str>,
    raw_input: Option<&Value>,
) -> (String, String) {
    if name.is_some_and(|raw| {
        matches!(
            raw.trim().to_ascii_lowercase().as_str(),
            "search_web" | "web_search"
        )
    }) {
        let parsed_input = raw_input
            .and_then(|val| serde_json::from_value::<AcpRawInput>(val.clone()).ok())
            .unwrap_or_default();
        let fallback_query = title.and_then(extract_web_search_title_query);
        let input = normalize_web_search_input(raw_input, &parsed_input, fallback_query);
        return ("web_search".to_owned(), input);
    }
    if let Some(mcp_name) = name.and_then(normalize_direct_mcp_tool_name) {
        return (mcp_name.to_owned(), serialize_json_input(raw_input));
    }
    normalize_acp_tool_call(title, kind, raw_input)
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

    if let Some(mcp_name) = trimmed_title.and_then(normalize_direct_mcp_tool_name) {
        return (mcp_name.to_owned(), serialize_json_input(raw_input));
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

#[derive(Deserialize)]
struct AcpLocationEntry {
    #[serde(default)]
    uri: Option<String>,
    #[serde(default)]
    url: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

fn extract_web_locations_output(locations: Option<&Value>) -> Option<String> {
    let value = locations?;
    let items = serde_json::from_value::<Vec<AcpLocationEntry>>(value.clone()).ok()?;
    let mut lines = Vec::new();
    for item in items {
        let Some(raw_url) = item
            .uri
            .as_deref()
            .or(item.url.as_deref())
            .and_then(non_empty_trimmed)
        else {
            continue;
        };
        let lowered = raw_url.to_ascii_lowercase();
        if !lowered.starts_with("http://") && !lowered.starts_with("https://") {
            continue;
        }
        if let Some(label) = item
            .title
            .as_deref()
            .or(item.name.as_deref())
            .and_then(non_empty_trimmed)
        {
            lines.push(format!("[{label}]({raw_url})"));
        } else {
            lines.push(raw_url.to_owned());
        }
    }
    (!lines.is_empty()).then(|| lines.join("\n"))
}

fn terminal_tool_event_from_output(
    call_id: String,
    status: Option<&str>,
    output: String,
) -> Option<HarnessTurnEvent> {
    let normalized = status?.trim().to_ascii_lowercase();
    match normalized.as_str() {
        "completed" | "done" | "succeeded" => Some(HarnessTurnEvent::ToolResult {
            call_id,
            content: output,
        }),
        "failed" | "error" | "cancelled" | "canceled" | "skipped" => {
            Some(HarnessTurnEvent::ToolError {
                call_id,
                message: output,
            })
        }
        _ => None,
    }
}

fn extract_tool_output_with_locations(
    content: Option<&Value>,
    raw_output: Option<&Value>,
    locations: Option<&Value>,
) -> String {
    let base = extract_tool_output(content, raw_output);
    if !base.is_empty() {
        return base;
    }
    extract_web_locations_output(locations).unwrap_or_default()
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
    use std::io::{self, Write};
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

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
        normalize_acp_tool_call, parse_init_capabilities,
    };

    fn write_executable_test_script(path: &Path, content: &str) -> io::Result<()> {
        let mut child = Command::new("/bin/sh")
            .arg("-c")
            .arg(r#"cat > "$1" && chmod 0755 "$1""#)
            .arg("_")
            .arg(path)
            .stdin(Stdio::piped())
            .spawn()?;
        let write_result = if let Some(mut stdin) = child.stdin.take() {
            let res = stdin.write_all(content.as_bytes());
            drop(stdin);
            res
        } else {
            Err(io::Error::other(
                "missing piped stdin for test script writer",
            ))
        };
        let status = child.wait()?;
        write_result?;
        if !status.success() {
            return Err(io::Error::other(format!(
                "test script writer failed with status {status}"
            )));
        }
        Ok(())
    }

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
        assert!(!parse_init_capabilities(&json!({})).supports_image_prompt);
        assert!(
            !parse_init_capabilities(&json!({
                "agentCapabilities": {}
            }))
            .supports_image_prompt
        );
        assert!(
            !parse_init_capabilities(&json!({
                "agentCapabilities": { "promptCapabilities": { "image": false } }
            }))
            .supports_image_prompt
        );
        assert!(
            parse_init_capabilities(&json!({
                "agentCapabilities": { "promptCapabilities": { "image": true } }
            }))
            .supports_image_prompt
        );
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
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{ImagePromptSupport, SessionStartSpec, TurnEventSink};
        use tokio::sync::mpsc;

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
        write_executable_test_script(
            &script,
            &format!(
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

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: Some(mcp_servers_file.to_string_lossy().into_owned()),
            beamshift_mcp_config_path: Some(subagent_creds.to_string_lossy().into_owned()),
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: true,
                disable_tools: false,
                read_only: false,
            },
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
    fn strips_run_prefix_from_direct_mcp_tool_titles_without_mangling_non_mcp_titles() {
        let create_input = json!({"title": "Fix bug", "status": "ready"});
        let (create_name, create_serialized) = normalize_acp_tool_call(
            Some("Run mcp_beamshift_board_create_task"),
            Some("other"),
            Some(&create_input),
        );
        assert_eq!(create_name, "mcp_beamshift_board_create_task");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&create_serialized).ok(),
            Some(create_input)
        );

        let (overview_name, _) = normalize_acp_tool_call(
            Some("Run mcp_beamshift_board_get_overview"),
            None,
            Some(&json!({})),
        );
        assert_eq!(overview_name, "mcp_beamshift_board_get_overview");

        let (git_status_name, _) = normalize_acp_tool_call(
            Some("Run mcp_beamshift_git_status"),
            Some("other"),
            Some(&json!({"path": "crates/server"})),
        );
        assert_eq!(git_status_name, "mcp_beamshift_git_status");

        let (scoped_git_name, _) = normalize_acp_tool_call(
            Some("Run mcp_beamshift_scoped_0123456789abcdef_git_status"),
            Some("other"),
            Some(&json!({})),
        );
        assert_eq!(
            scoped_git_name,
            "mcp_beamshift_scoped_0123456789abcdef_git_status"
        );

        let (double_underscore_name, _) = normalize_acp_tool_call(
            Some("  run   mcp__beamshift__board_create_task  "),
            Some("other"),
            Some(&json!({"title": "Subtask"})),
        );
        assert_eq!(double_underscore_name, "mcp__beamshift__board_create_task");

        let (non_mcp_run, _) =
            normalize_acp_tool_call(Some("Run cargo test"), Some("other"), Some(&json!({})));
        assert_eq!(non_mcp_run, "Run cargo test");

        let (spaced_mcp_run, _) = normalize_acp_tool_call(
            Some("Run mcp_server --port 8080"),
            Some("other"),
            Some(&json!({})),
        );
        assert_eq!(spaced_mcp_run, "Run mcp_server --port 8080");

        let (exec_cmd_name, _) = normalize_acp_tool_call(
            Some("Run mcp_beamshift_git_status"),
            Some("execute"),
            Some(&json!({"CommandLine": "cargo test"})),
        );
        assert_eq!(exec_cmd_name, "run_command");

        let (exec_mcp_title_name, exec_mcp_title_input) = normalize_acp_tool_call(
            Some("mcp_beamshift_board_create_task"),
            Some("execute"),
            Some(&json!({"WaitMsBeforeAsync": 5000})),
        );
        assert_eq!(exec_mcp_title_name, "run_command");
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&exec_mcp_title_input)
                .ok()
                .and_then(|v| v.get("CommandLine")?.as_str().map(str::to_owned)),
            Some(String::from("mcp_beamshift_board_create_task"))
        );

        let (read_mcp_file_name, _) =
            normalize_acp_tool_call(Some("mcp_config.json"), Some("read"), Some(&json!({})));
        assert_eq!(read_mcp_file_name, "read_file");

        let (mcp_with_command_arg, _) = normalize_acp_tool_call(
            Some("Run mcp_beamshift_git_status"),
            Some("other"),
            Some(&json!({"command": "status"})),
        );
        assert_eq!(mcp_with_command_arg, "mcp_beamshift_git_status");

        let (named_mcp, _) = super::normalize_acp_tool_call_with_name(
            Some("mcp_beamshift_board_create_task"),
            Some("Create a task"),
            Some("other"),
            Some(&json!({"title": "From name"})),
        );
        assert_eq!(named_mcp, "mcp_beamshift_board_create_task");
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
        write_executable_test_script(
            &script,
            &format!(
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

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(AgyForkTestSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: Some(String::from("agy-orig-1")),
            fork_on_resume: true,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: false,
                disable_tools: false,
                read_only: false,
            },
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
        let map_event = |call_id: &str,
                         status: Option<&str>,
                         content: Option<&serde_json::Value>,
                         raw_output: Option<&serde_json::Value>| {
            super::terminal_tool_event_from_output(
                call_id.to_owned(),
                status,
                extract_tool_output(content, raw_output),
            )
        };
        let ok = map_event(
            "c-1",
            Some("COMPLETED"),
            Some(&json!({"type": "text", "text": "ok"})),
            None,
        );
        assert!(matches!(
            ok,
            Some(beamshift_agent_protocol::HarnessTurnEvent::ToolResult { call_id, content })
                if call_id == "c-1" && content == "ok"
        ));

        let cancelled = map_event(
            "c-2",
            Some("cancelled"),
            None,
            Some(&json!({"error": "aborted"})),
        );
        assert!(matches!(
            cancelled,
            Some(beamshift_agent_protocol::HarnessTurnEvent::ToolError { call_id, message })
                if call_id == "c-2" && message == "aborted"
        ));

        let skipped = map_event(
            "c-4",
            Some("skipped"),
            None,
            Some(&json!({"message": "skipped"})),
        );
        assert!(matches!(
            skipped,
            Some(beamshift_agent_protocol::HarnessTurnEvent::ToolError { call_id, message })
                if call_id == "c-4" && message == "skipped"
        ));

        assert!(map_event("c-3", Some("in_progress"), None, None).is_none());
    }

    struct RecordingSink(tokio::sync::mpsc::UnboundedSender<beamshift_harness::DriverTurnEvent>);
    impl beamshift_harness::TurnEventSink for RecordingSink {
        fn emit(&self, event: beamshift_harness::DriverTurnEvent) {
            assert!(self.0.send(event).is_ok());
        }

        fn update_commands(&self, _commands: Vec<SlashCommandDescriptor>) {}
    }

    fn apply_test_update(
        turn: &mut super::ActiveAgyTurn,
        payload: serde_json::Value,
        sink: &RecordingSink,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mut bg = super::AgyBackgroundTaskTracker::default();
        let update: super::SessionUpdateBody = serde_json::from_value(payload)?;
        assert_eq!(
            turn.apply_session_update(update, &mut bg, sink),
            super::SessionUpdateOutcome::Continue
        );
        Ok(())
    }

    #[test]
    fn active_turn_closes_immediate_completed_cancelled_and_turn_end_open_tool_calls()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut turn = super::ActiveAgyTurn::new(String::from("turn-1"), 7);

        apply_test_update(
            &mut turn,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-fast-read",
                "title": "File SKILL.md",
                "kind": "read",
                "status": "completed",
                "rawInput": { "Path": "SKILL.md" },
                "rawOutput": { "text": "# Skill" }
            }),
            &sink,
        )?;
        apply_test_update(
            &mut turn,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-fast-read",
                "status": "completed",
                "rawOutput": { "text": "duplicate" }
            }),
            &sink,
        )?;
        apply_test_update(
            &mut turn,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-cancel",
                "title": "Command git status",
                "kind": "execute",
                "status": "in_progress",
                "rawInput": { "CommandLine": "git status" }
            }),
            &sink,
        )?;
        apply_test_update(
            &mut turn,
            json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "call-cancel",
                "status": "cancelled",
                "rawOutput": { "message": "user cancelled" }
            }),
            &sink,
        )?;
        apply_test_update(
            &mut turn,
            json!({
                "sessionUpdate": "tool_call",
                "toolCallId": "call-unclosed",
                "title": "File README.md",
                "kind": "read",
                "status": "in_progress",
                "rawInput": { "Path": "README.md" }
            }),
            &sink,
        )?;

        assert_eq!(turn.open_tool_calls, vec![String::from("call-unclosed")]);
        assert_eq!(
            super::tool_flush_error_for_stop_reason(false, Some("end_turn")),
            None
        );
        turn.flush_open_tool_calls(Some("Session closed"), &sink);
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
        assert_eq!(results, vec![("call-fast-read", "# Skill")]);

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
            vec![
                ("call-cancel", "user cancelled"),
                ("call-unclosed", "Session closed"),
            ]
        );
        Ok(())
    }

    #[test]
    fn active_turn_handles_out_of_order_updates_and_non_end_turn_flushes()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut turn = super::ActiveAgyTurn::new(String::from("turn-2"), 8);
        let mut bg = super::AgyBackgroundTaskTracker::default();

        let early_update: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-update-first",
            "status": "completed",
            "rawOutput": { "text": "early result" }
        }))?;
        assert_eq!(
            turn.apply_session_update(early_update, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );

        let late_call: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-update-first",
            "title": "File EARLY.md",
            "kind": "read",
            "status": "in_progress",
            "rawInput": { "Path": "EARLY.md" }
        }))?;
        assert_eq!(
            turn.apply_session_update(late_call, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );
        assert!(turn.open_tool_calls.is_empty());

        let max_tokens_call: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "call-max-tokens",
            "title": "Command cargo build",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": { "CommandLine": "cargo build" }
        }))?;
        assert_eq!(
            turn.apply_session_update(max_tokens_call, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );
        let flush_err = super::tool_flush_error_for_stop_reason(false, Some("max_tokens"));
        let Some(flush_err) = flush_err else {
            return Err("expected flush error for max_tokens".into());
        };
        turn.flush_open_tool_calls(Some(&flush_err), &sink);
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
        let script = dir.join("fake-agy-steer");
        write_executable_test_script(
            &script,
            &format!(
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
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: false,
                disable_tools: false,
                read_only: false,
            },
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
        let script = dir.join("fake-agy-steer-flush");
        write_executable_test_script(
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
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: false,
                disable_tools: false,
                read_only: false,
            },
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

    #[test]
    fn parses_agy_semver_and_init_capabilities() {
        assert_eq!(super::parse_semver_triple("1.5.26"), Some((1, 5, 26)));
        assert_eq!(
            super::parse_semver_triple("agy_acp_server_1.5.26"),
            Some((1, 5, 26))
        );
        assert_eq!(super::parse_semver_triple("v1.5.29-rc1"), Some((1, 5, 29)));
        assert_eq!(super::parse_semver_triple("1.5"), None);
        assert_eq!(super::parse_semver_triple(""), None);

        let newer = super::parse_init_capabilities(&json!({
            "agentInfo": { "version": "agy_acp_server_1.5.26" },
            "agentCapabilities": {
                "promptCapabilities": { "image": true },
                "_meta": { "antigravity": { "systemPrompt": { "append": true } } }
            }
        }));
        assert!(newer.supports_image_prompt);
        assert!(newer.supports_eager_mcp_servers);
        assert!(newer.supports_system_prompt_append);

        let older = super::parse_init_capabilities(&json!({
            "agentInfo": { "version": "1.5.25" },
            "agentCapabilities": {
                "promptCapabilities": { "image": false },
                "_meta": { "antigravity": { "systemPrompt": { "append": false } } }
            }
        }));
        assert!(!older.supports_image_prompt);
        assert!(!older.supports_eager_mcp_servers);
        assert!(!older.supports_system_prompt_append);
    }

    async fn run_eager_mcp_case(
        dir: &std::path::Path,
        mcp_path: &str,
        version: &str,
        resume_id: Option<String>,
        creds: Option<String>,
        tag: &str,
    ) -> Result<String, Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{ImagePromptSupport, SessionStartSpec, TurnEventSink};
        use tokio::sync::mpsc;

        let wire_log = dir.join(format!("wire-{tag}.log"));
        let script = dir.join(format!("fake-agy-{tag}"));
        write_executable_test_script(
            &script,
            &format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"agentInfo":{{"version":"{}"}},"agentCapabilities":{{"promptCapabilities":{{"image":false}}}}}}}}\n' "$id"
      ;;
    *'"method":"session/load"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"error":{{"code":-32601,"message":"unsupported"}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*|*'"method":"session/resume"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"agy-eager-1","configOptions":[]}}}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
  esac
done
"#,
                wire_log.display(),
                version
            ),
        )?;
        let (tx, _rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: resume_id,
            fork_on_resume: false,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: Some(mcp_path.to_owned()),
            beamshift_mcp_config_path: creds,
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: false,
                disable_tools: false,
                read_only: false,
            },
        };
        let started = super::start_agy_session(
            spec,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
        )
        .await?;
        started.handle.close().await?;
        Ok(fs::read_to_string(&wire_log)?)
    }

    fn find_rpc_method(
        wire: &str,
        method: &str,
    ) -> Result<serde_json::Value, Box<dyn std::error::Error>> {
        wire.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .find(|msg| msg["method"] == method)
            .ok_or_else(|| format!("missing {method}").into())
    }

    #[tokio::test]
    async fn eager_mcp_servers_sent_for_agy_1_5_26_and_omitted_for_older_versions()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("beamshift-agy-eager-mcp-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let mcp_file = dir.join("cc-mcp.json");
        fs::write(
            &mcp_file,
            r#"{"mcpServers":{"beamshift":{"command":"beamshift-mcp-stdio"},"other":{"command":"other-mcp"}}}"#,
        )?;
        let sub_creds = dir.join("subagent-eager.json");
        fs::write(&sub_creds, r#"{"url":"http://127.0.0.1/mcp","token":"t"}"#)?;
        let mcp_path = mcp_file.to_string_lossy().into_owned();

        let wire_new =
            run_eager_mcp_case(&dir, &mcp_path, "agy_acp_server_1.5.26", None, None, "new").await?;
        let new_req = find_rpc_method(&wire_new, "session/new")?;
        assert_eq!(
            new_req["params"]["_meta"]["antigravity"]["eagerMcpServers"],
            json!(["beamshift"])
        );

        let creds_str = sub_creds.to_string_lossy().into_owned();
        let expected_scoped =
            beamshift_harness::scoped_beamshift_mcp_server_name("beamshift", &creds_str);
        let wire_resume = run_eager_mcp_case(
            &dir,
            &mcp_path,
            "v1.5.29-rc1",
            Some(String::from("agy-prev-1")),
            Some(creds_str),
            "resume",
        )
        .await?;
        let resume_req = find_rpc_method(&wire_resume, "session/resume")?;
        assert_eq!(
            resume_req["params"]["_meta"]["antigravity"]["eagerMcpServers"],
            json!([expected_scoped])
        );

        let wire_old = run_eager_mcp_case(&dir, &mcp_path, "1.5.25", None, None, "old").await?;
        let old_req = find_rpc_method(&wire_old, "session/new")?;
        assert!(
            old_req["params"]["_meta"]["antigravity"]
                .get("eagerMcpServers")
                .is_none()
        );

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    fn write_fake_agy_bg_wait_script(
        dir: &std::path::Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-agy-bg");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
first_prompt_id=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentInfo":{"version":"1.5.26"},"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-bg-1","configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"tool-immediate"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"checking"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"call-1","title":"Command ls","kind":"execute","status":"completed","rawInput":{"CommandLine":"ls"},"rawOutput":{"text":"ok"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"done"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"bg-wait-turn"'*)
      first_prompt_id="$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"bg-cmd-1","title":"Command sleep 60","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"sleep 60"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Started in background."}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update"}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"wake-from-bg"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$first_prompt_id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"bg-cmd-1","status":"completed","rawOutput":{"text":"finished"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"All set."}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"v2-state"'*)
      first_prompt_id="$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Watching timer."}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"state_update","state":"idle","background":[{"id":"timer-1"}]}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"state_update","state":"running"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Timer fired."}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#,
        )?;
        Ok(script)
    }

    async fn verify_v2_state_update_turn(
        handle: &beamshift_harness::LiveSessionHandle,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<beamshift_harness::DriverTurnEvent>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::TurnRequest;

        handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-v2"),
                prompt: String::from("v2-state"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        let v2_events = collect_agy_turn_events(rx).await;
        let v2_end = v2_events
            .iter()
            .position(|ev| matches!(ev, HarnessTurnEvent::TextEnd { content, .. } if content == "Watching timer."))
            .ok_or("missing v2 flushed text")?;
        let v2_wait = v2_events
            .iter()
            .position(|ev| ev == &HarnessTurnEvent::TurnWaitingForBackground)
            .ok_or("missing v2 waiting")?;
        let v2_resume = v2_events
            .iter()
            .position(|ev| ev == &HarnessTurnEvent::TurnResumedFromBackground)
            .ok_or("missing v2 resumed")?;
        let v2_after = v2_events
            .iter()
            .position(|ev| matches!(ev, HarnessTurnEvent::TextEnd { content, .. } if content == "Timer fired."))
            .ok_or("missing v2 post-resume text")?;
        assert!(v2_end < v2_wait);
        assert!(v2_wait < v2_resume);
        assert!(v2_resume < v2_after);
        Ok(())
    }

    fn write_session_transcript(
        brain_dir: &std::path::Path,
        session_id: &str,
        contents: &str,
    ) -> Result<PathBuf, std::io::Error> {
        let logs_dir = brain_dir.join(session_id).join(".system_generated/logs");
        fs::create_dir_all(&logs_dir)?;
        let path = logs_dir.join("transcript.jsonl");
        fs::write(&path, contents)?;
        Ok(path)
    }

    #[tokio::test]
    async fn usage_update_flushes_stream_emits_waiting_and_resumes_without_flickering_on_tool_calls()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, SteerTurnRequest, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-bg-wait-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        drop(write_session_transcript(
            &brain_dir,
            "agy-bg-1",
            "{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[]}\n",
        )?);
        let script = write_fake_agy_bg_wait_script(&dir)?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-tool"),
                prompt: String::from("tool-immediate"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        let tool_events = collect_agy_turn_events(&mut rx).await;
        assert!(!tool_events.contains(&HarnessTurnEvent::TurnWaitingForBackground));
        assert!(tool_events.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::TextEnd { content, .. } if content == "checking"
        )));

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-bg"),
                prompt: String::from("bg-wait-turn"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        let (mut saw_text_end, mut saw_waiting, mut closed_bg_tool) = (false, false, false);
        while let Some(ev) = rx.recv().await {
            match ev.event {
                HarnessTurnEvent::TextEnd { content, .. }
                    if content == "Started in background." =>
                {
                    saw_text_end = true;
                }
                HarnessTurnEvent::ToolResult { .. } | HarnessTurnEvent::ToolError { .. } => {
                    closed_bg_tool = true;
                }
                HarnessTurnEvent::TurnWaitingForBackground => {
                    saw_waiting = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(saw_text_end && saw_waiting && !closed_bg_tool);

        assert_eq!(
            started
                .handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-bg"),
                    prompt: String::from("wake-from-bg"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );
        let resumed_events = collect_agy_turn_events(&mut rx).await;
        let resumed_pos = resumed_events
            .iter()
            .position(|ev| ev == &HarnessTurnEvent::TurnResumedFromBackground)
            .ok_or("missing TurnResumedFromBackground")?;
        let tool_result_pos = resumed_events
            .iter()
            .position(|ev| matches!(ev, HarnessTurnEvent::ToolResult { call_id, .. } if call_id == "bg-cmd-1"))
            .ok_or("missing bg-cmd-1 ToolResult")?;
        assert!(resumed_pos < tool_result_pos);

        verify_v2_state_update_turn(&started.handle, &mut rx).await?;

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn out_of_turn_session_updates_emit_and_complete_continuation_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-oob-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        drop(write_session_transcript(
            &brain_dir,
            "agy-oob-1",
            "{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[]}\n",
        )?);
        let script = dir.join("fake-agy-oob");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentInfo":{"version":"1.5.26"},"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-oob-1","configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"launch-bg"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Initial done."}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Background task finished!"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update"}}}'
      ;;
  esac
done
"#,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-initial"),
                prompt: String::from("launch-bg"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let initial_events = collect_agy_turn_events(&mut rx).await;
        assert_eq!(
            initial_events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );

        let mut oob_turn_id = None;
        let mut oob_events = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let Some(existing) = &oob_turn_id {
                assert_eq!(existing, &ev.turn_id);
            } else {
                assert!(ev.turn_id.starts_with("agy-oob-"));
                oob_turn_id = Some(ev.turn_id.clone());
            }
            let done = matches!(ev.event, HarnessTurnEvent::TurnCompleted { .. });
            oob_events.push(ev.event);
            if done {
                break;
            }
        }
        assert!(oob_events.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::TextEnd { content, .. } if content == "Background task finished!"
        )));
        assert_eq!(
            oob_events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn transcript_planner_check_detects_pending_tool_calls() -> Result<(), std::io::Error> {
        let dir = std::env::temp_dir().join(format!("beamshift-agy-transcript-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let tx_path = dir.join("transcript.jsonl");
        fs::write(
            &tx_path,
            "{\"step_index\":3149,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"run_command\"}]}\n",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&tx_path),
            super::TranscriptTailState::Active
        );

        fs::write(
            &tx_path,
            "{\"step_index\":3149,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"run_command\"}]}\n{\"step_index\":3151,\"type\":\"CORTEX_STEP_TYPE_PLANNER_RESPONSE\",\"status\":\"done\",\"tool_calls\":[]}\n",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&tx_path),
            super::TranscriptTailState::TextOnlyPlannerDone {
                step_index: Some(3151),
            }
        );

        fs::write(
            &tx_path,
            "{\"step_index\":3151,\"type\":\"PLANNER_RESPONSE\",\"status\":\"RUNNING\",\"content\":\"streaming\"}\n",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&tx_path),
            super::TranscriptTailState::Active
        );

        fs::write(
            &tx_path,
            "{\"step_index\":3151,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"done\"}\n{\"step_index\":3152,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\"}\n",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&tx_path),
            super::TranscriptTailState::Active
        );

        fs::write(
            &tx_path,
            "{\"step_index\":3151,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"done\"}\n{\"step_index\":3221,\"source\":\"SYSTEM\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\"}\n",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&tx_path),
            super::TranscriptTailState::Active
        );

        fs::write(
            &tx_path,
            "{\"step_index\":3151,\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"done\"}\n{\"step_index\":3150,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"RUNNING\"}\n",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&tx_path),
            super::TranscriptTailState::Active
        );

        let large_padding = "x".repeat(96 * 1024);
        fs::write(
            &tx_path,
            format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[]}}\n{{\"type\":\"PLANNER_RESPONSE\",\"text\":\"{large_padding}\",\"tool_calls\":[{{\"name\":\"run_command\"}}]}}\n"
            ),
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&tx_path),
            super::TranscriptTailState::Active
        );

        assert_eq!(
            super::inspect_transcript_tail(&dir.join("missing.jsonl")),
            super::TranscriptTailState::Pending
        );

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn init_capabilities_parses_resiliently_and_handles_semver_and_system_prompt() {
        assert_eq!(super::parse_semver_triple("1.5.9"), Some((1, 5, 9)));
        assert_eq!(super::parse_semver_triple("1.10.0"), Some((1, 10, 0)));
        assert_eq!(super::parse_semver_triple("2.0.0"), Some((2, 0, 0)));
        assert_eq!(
            super::parse_semver_triple("99999999999999999999999.0.0"),
            None
        );
        assert!(super::parse_semver_triple("1.5.9") < super::parse_semver_triple("1.5.26"));
        assert!(super::parse_semver_triple("1.5.26") < super::parse_semver_triple("1.10.0"));
        assert!(super::parse_semver_triple("1.10.0") < super::parse_semver_triple("2.0.0"));

        let malformed_version = super::parse_init_capabilities(&json!({
            "agentInfo": { "version": 15 },
            "agentCapabilities": {
                "promptCapabilities": { "image": true },
                "_meta": { "antigravity": { "systemPrompt": {} } }
            }
        }));
        assert!(malformed_version.supports_image_prompt);
        assert!(!malformed_version.supports_eager_mcp_servers);
        assert!(malformed_version.supports_system_prompt_append);

        let omitted_append = super::parse_init_capabilities(&json!({
            "agentInfo": { "version": "agy_acp_server_1.5.26" },
            "agentCapabilities": {
                "promptCapabilities": { "image": true },
                "_meta": { "antigravity": { "systemPrompt": {} } }
            }
        }));
        assert!(omitted_append.supports_image_prompt);
        assert!(omitted_append.supports_eager_mcp_servers);
        assert!(omitted_append.supports_system_prompt_append);

        let disabled_append = super::parse_init_capabilities(&json!({
            "agentInfo": { "version": "1.5.26" },
            "agentCapabilities": {
                "promptCapabilities": { "image": true },
                "_meta": { "antigravity": { "systemPrompt": { "append": false } } }
            }
        }));
        assert!(disabled_append.supports_image_prompt);
        assert!(disabled_append.supports_eager_mcp_servers);
        assert!(!disabled_append.supports_system_prompt_append);
    }

    #[tokio::test]
    async fn missing_or_tool_call_transcript_fails_closed_without_emitting_waiting()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("beamshift-agy-fail-closed-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        let script = dir.join("fake-agy-fc");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentInfo":{"version":"1.5.26"},"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-fc-1","configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"missing-tx"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"bg-fc-1","title":"Command sleep","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"sleep"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Running."}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update"}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"large-tool-tx"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"bg-fc-2","title":"Command build","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"build"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Still running."}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update"}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir.clone()),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-missing"),
                prompt: String::from("missing-tx"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        let missing_events = collect_agy_turn_events(&mut rx).await;
        assert!(!missing_events.contains(&HarnessTurnEvent::TurnWaitingForBackground));
        assert!(missing_events.contains(&HarnessTurnEvent::ToolResult {
            call_id: String::from("bg-fc-1"),
            content: String::new(),
        }));

        let large_padding = "a".repeat(80 * 1024);
        let large_tx_path = write_session_transcript(
            &brain_dir,
            "agy-fc-1",
            &format!(
                "{{\"type\":\"PLANNER_RESPONSE\",\"text\":\"{large_padding}\",\"tool_calls\":[{{\"name\":\"run_command\"}}]}}\n"
            ),
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&large_tx_path),
            super::TranscriptTailState::Active
        );
        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-large"),
                prompt: String::from("large-tool-tx"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        let large_events = collect_agy_turn_events(&mut rx).await;
        assert!(!large_events.contains(&HarnessTurnEvent::TurnWaitingForBackground));
        assert!(large_events.contains(&HarnessTurnEvent::ToolResult {
            call_id: String::from("bg-fc-2"),
            content: String::new(),
        }));

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    fn write_fake_agy_oob_edge_script(
        dir: &std::path::Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-agy-oob-edge");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentInfo":{"version":"1.5.26"},"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-oob-edge-1","configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*'"value":"gemini-next"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":" during-config"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"turn-1"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"T1"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"stray-1","status":"completed","rawOutput":{"text":"ignored"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"oob-tool-1","title":"Command watch","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"watch"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"OOB start"}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"turn-2"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call_update","toolCallId":"oob-tool-1","status":"completed","rawOutput":{"text":"real-output"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"T2"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#,
        )?;
        Ok(script)
    }

    #[tokio::test]
    async fn stray_tool_call_update_ignored_and_start_turn_over_oob_flushes_open_tools()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-oob-edge-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        let script = write_fake_agy_oob_edge_script(&dir)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-1"),
                prompt: String::from("turn-1"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        assert_eq!(
            collect_agy_turn_events(&mut rx).await.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );

        let mut oob_turn_id = None;
        let mut oob_events = Vec::new();
        while let Some(ev) = rx.recv().await {
            if let Some(existing) = &oob_turn_id {
                assert_eq!(existing, &ev.turn_id);
            } else {
                assert!(ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX));
                oob_turn_id = Some(ev.turn_id.clone());
            }
            let saw_start = matches!(
                &ev.event,
                HarnessTurnEvent::TextDelta { delta, .. } if delta == "OOB start"
            );
            oob_events.push(ev.event);
            if saw_start {
                break;
            }
        }
        assert!(!oob_events.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::ToolResult { call_id, .. } if call_id == "stray-1"
        )));

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-2"),
                prompt: String::from("turn-2"),
                attachments: Vec::new(),
                model: Some(String::from("gemini-next")),
                reasoning_effort: None,
            })
            .await?;

        let (mut remaining_oob, mut t2_events) = (Vec::new(), Vec::new());
        while let Some(ev) = rx.recv().await {
            if Some(&ev.turn_id) == oob_turn_id.as_ref() {
                remaining_oob.push(ev.event);
            } else {
                assert_eq!(ev.turn_id, "t-2");
                let done = matches!(ev.event, HarnessTurnEvent::TurnCompleted { .. });
                t2_events.push(ev.event);
                if done {
                    break;
                }
            }
        }
        assert!(remaining_oob.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::TextEnd { content, .. } if content == "OOB start during-config"
        )));
        assert!(remaining_oob.contains(&HarnessTurnEvent::ToolResult {
            call_id: String::from("oob-tool-1"),
            content: String::new(),
        }));
        assert_eq!(
            remaining_oob.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );
        assert!(t2_events.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::TextEnd { content, .. } if content == "T2"
        )));

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    fn write_fake_agy_wait_err_script(
        dir: &std::path::Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-agy-wait-err");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentInfo":{"version":"1.5.26"},"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-wait-err-1","configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"start-bg"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"tool_call","toolCallId":"bg-live-1","title":"Command sleep","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"sleep"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Waiting."}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"usage_update"}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"bad-steer"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32005,"message":"busy"}}\n' "$id"
      ;;
  esac
done
"#,
        )?;
        Ok(script)
    }

    #[tokio::test]
    async fn failed_steer_while_waiting_reenters_waiting_and_close_completes_active_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, SteerTurnRequest, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("beamshift-agy-steer-wait-err-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        drop(write_session_transcript(
            &brain_dir,
            "agy-wait-err-1",
            "{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[]}\n",
        )?);
        let script = write_fake_agy_wait_err_script(&dir)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-wait-err"),
                prompt: String::from("start-bg"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        while let Some(ev) = rx.recv().await {
            if ev.event == HarnessTurnEvent::TurnWaitingForBackground {
                break;
            }
        }

        assert_eq!(
            started
                .handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-wait-err"),
                    prompt: String::from("bad-steer"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );

        let mut post_steer = Vec::new();
        while let Some(ev) = rx.recv().await {
            let reentered = ev.event == HarnessTurnEvent::TurnWaitingForBackground;
            post_steer.push(ev.event);
            if reentered {
                break;
            }
        }
        assert_eq!(
            post_steer,
            vec![
                HarnessTurnEvent::TurnResumedFromBackground,
                HarnessTurnEvent::CommandOutput {
                    content: String::from("Steer request failed (-32005): busy"),
                    is_error: true,
                },
                HarnessTurnEvent::TurnWaitingForBackground,
            ]
        );

        started.handle.close().await?;
        let close_events = collect_agy_turn_events(&mut rx).await;
        assert_eq!(
            close_events,
            vec![
                HarnessTurnEvent::ToolError {
                    call_id: String::from("bg-live-1"),
                    message: String::from("Session closed"),
                },
                HarnessTurnEvent::TurnCompleted { cancelled: true },
            ]
        );

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn transcript_inspection_returns_pending_on_partial_trailing_line_and_parses_strict_states()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("beamshift-agy-tx-partial-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let partial_path = write_session_transcript(
            &dir,
            "sess-partial",
            "{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[]}\n{\"type\":\"PLANNER_RESPO",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&partial_path),
            super::TranscriptTailState::Pending
        );

        let tool_result_tail_path = write_session_transcript(
            &dir,
            "sess-tool-tail",
            "{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[]}\n{\"type\":\"TOOL_RESULT\"}\n\n",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&tool_result_tail_path),
            super::TranscriptTailState::Active
        );

        let valid_path = write_session_transcript(
            &dir,
            "sess-valid",
            "{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[]}\n\n",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(&valid_path),
            super::TranscriptTailState::TextOnlyPlannerDone { step_index: None }
        );

        let missing_path = dir.join("missing.jsonl");
        assert_eq!(
            super::inspect_transcript_tail(&missing_path),
            super::TranscriptTailState::Pending
        );

        assert_eq!(
            serde_json::from_str::<super::AcpSessionState>("\"running\"")?,
            super::AcpSessionState::Running
        );
        assert_eq!(
            serde_json::from_str::<super::AcpSessionState>("\"idle\"")?,
            super::AcpSessionState::Idle
        );
        assert_eq!(
            serde_json::from_str::<super::AcpSessionState>("\"requires_action\"")?,
            super::AcpSessionState::RequiresAction
        );
        assert_eq!(
            serde_json::from_str::<super::AcpSessionState>("\"IDLE\"")?,
            super::AcpSessionState::Unknown
        );
        assert_eq!(
            serde_json::from_str::<super::AcpSessionState>("\"RequiresAction\"")?,
            super::AcpSessionState::Unknown
        );

        let unknown_update: super::SessionUpdateBody =
            serde_json::from_value(json!({"sessionUpdate": "custom_vendor_ping"}))?;
        assert!(!super::should_cancel_transcript_check(&unknown_update));
        let agent_chunk: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "agent_message_chunk",
            "content": {"text": "done"}
        }))?;
        assert!(!super::should_cancel_transcript_check(&agent_chunk));
        let in_progress_tool: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "c1",
            "status": "in_progress"
        }))?;
        assert!(!super::should_cancel_transcript_check(&in_progress_tool));
        let completed_tool: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "c1",
            "status": "completed"
        }))?;
        assert!(super::should_cancel_transcript_check(&completed_tool));

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn idle_state_with_open_tool_call_waits_for_background_without_listed_items()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use tokio::sync::mpsc;

        let idle_updates = [
            json!({"sessionUpdate": "state_update", "state": "idle", "background": []}),
            json!({"sessionUpdate": "state_update", "state": "idle"}),
        ];
        for idle_update in idle_updates {
            let (tx, mut rx) = mpsc::unbounded_channel();
            let sink = RecordingSink(tx);
            let mut turn = super::ActiveAgyTurn::new(String::from("agy-open-tool"), 7);
            let mut bg = super::AgyBackgroundTaskTracker::default();
            for (update, expected_outcome) in [
                (
                    json!({
                        "sessionUpdate": "tool_call",
                        "toolCallId": "shell-1",
                        "title": "sleep",
                        "status": "in_progress"
                    }),
                    super::SessionUpdateOutcome::Continue,
                ),
                (
                    json!({
                        "sessionUpdate": "agent_message_chunk",
                        "content": {"type": "text", "text": "Started it."}
                    }),
                    super::SessionUpdateOutcome::Continue,
                ),
                (
                    idle_update.clone(),
                    super::SessionUpdateOutcome::EnteredWaitingViaStateUpdate,
                ),
                (idle_update, super::SessionUpdateOutcome::Continue),
            ] {
                assert_eq!(
                    turn.apply_session_update(serde_json::from_value(update)?, &mut bg, &sink),
                    expected_outcome
                );
            }
            assert!(turn.is_waiting_for_background());
            assert_eq!(turn.open_tool_calls, vec![String::from("shell-1")]);

            let mut waiting_events = 0;
            let mut last_event = None;
            while let Ok(recorded) = rx.try_recv() {
                if recorded.event == HarnessTurnEvent::TurnWaitingForBackground {
                    waiting_events += 1;
                }
                last_event = Some(recorded.event);
            }
            assert_eq!(waiting_events, 1);
            assert_eq!(last_event, Some(HarnessTurnEvent::TurnWaitingForBackground));

            let finished = serde_json::from_value(json!({
                "sessionUpdate": "tool_call_update",
                "toolCallId": "shell-1",
                "status": "completed"
            }))?;
            assert_eq!(
                turn.apply_session_update(finished, &mut bg, &sink),
                super::SessionUpdateOutcome::Continue
            );
            assert!(!turn.is_waiting_for_background());
            assert_eq!(
                turn.apply_session_update(
                    serde_json::from_value(json!({
                        "sessionUpdate": "state_update",
                        "state": "idle"
                    }))?,
                    &mut bg,
                    &sink
                ),
                super::SessionUpdateOutcome::Continue
            );
            assert!(!turn.is_waiting_for_background());
        }
        Ok(())
    }

    #[test]
    fn in_progress_tool_update_stays_waiting_and_malformed_background_does_not_complete_oob()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut turn = super::ActiveAgyTurn::new_out_of_turn(String::from("agy-oob-state-1"));
        let mut bg = super::AgyBackgroundTaskTracker::default();

        let waiting_update: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "state_update",
            "state": "idle",
            "background": [{"id": "bg-1"}]
        }))?;
        assert_eq!(
            turn.apply_session_update(waiting_update, &mut bg, &sink),
            super::SessionUpdateOutcome::EnteredWaitingViaStateUpdate
        );
        assert!(turn.is_waiting_for_background());

        let progress_update: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "bg-1",
            "status": "in_progress"
        }))?;
        assert_eq!(
            turn.apply_session_update(progress_update, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );
        assert!(turn.is_waiting_for_background());

        let mut events = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            events.push(ev.event);
        }
        assert_eq!(events.len(), 2);
        assert!(matches!(
            &events[0],
            HarnessTurnEvent::BackgroundTasksUpdated { tasks }
                if tasks.len() == 1 && tasks[0].id == "bg-1"
        ));
        assert_eq!(events[1], HarnessTurnEvent::TurnWaitingForBackground);

        let malformed_bg: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "state_update",
            "state": "idle",
            "background": "corrupted-not-array"
        }))?;
        assert_eq!(
            malformed_bg.background,
            super::AcpBackgroundItems::Malformed
        );
        assert_eq!(
            turn.apply_session_update(malformed_bg, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );

        let mut oob_in_flight =
            super::ActiveAgyTurn::new_out_of_turn(String::from("agy-oob-steer"));
        assert!(oob_in_flight.in_flight_prompt_rpc_ids.insert(77));
        let idle_empty_bg: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "state_update",
            "state": "idle",
            "background": []
        }))?;
        assert_eq!(
            oob_in_flight.apply_session_update(idle_empty_bg, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );
        Ok(())
    }

    fn write_fake_agy_polish_script(
        dir: &std::path::Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-agy-polish");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
first_prompt_id=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentInfo":{"version":"1.5.26"},"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-pol-1","update":{"sessionUpdate":"available_commands_update","availableCommands":[{"name":"status","description":"Show status"}]}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-pol-1","configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*'"value":"gemini-cmd"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"other-session","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"WRONG SESSION"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-pol-1","update":{"sessionUpdate":"tool_call","toolCallId":"cmd-oob-tool","title":"Command watch","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"watch"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-pol-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"OOB before cmd"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"/status"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-pol-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"Status OK"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"multi-steer-wait"'*)
      first_prompt_id="$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-pol-1","update":{"sessionUpdate":"state_update","state":"idle","background":[{"id":"bg-job"}]}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"fail-steer-1"'*)
      s1="$id"
      ;;
    *'"method":"session/prompt"'*'"text":"fail-steer-2"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32005,"message":"busy-1"}}\n' "$s1"
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32005,"message":"busy-2"}}\n' "$id"
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$first_prompt_id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-pol-1","update":{"sessionUpdate":"agent_message_chunk","content":{"text":"OOB waiting"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-pol-1","update":{"sessionUpdate":"state_update","state":"idle","background":[{"id":"bg-oob"}]}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"fail-oob-steer"'*)
      printf '{"jsonrpc":"2.0","id":%s,"error":{"code":-32006,"message":"oob-busy"}}\n' "$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-pol-1","update":{"sessionUpdate":"state_update","state":"idle","background":[]}}}'
      ;;
  esac
done
"#,
        )?;
        Ok(script)
    }

    #[tokio::test]
    async fn start_command_closes_oob_and_ignores_mismatched_session()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, SlashCommandRequest, TurnEventSink};
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-cmd-oob-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        let script = write_fake_agy_polish_script(&dir)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_command(SlashCommandRequest {
                turn_id: String::from("cmd-1"),
                name: String::from("status"),
                args: String::new(),
                model: Some(String::from("gemini-cmd")),
                reasoning_effort: None,
            })
            .await?;

        let (mut oob_before_cmd, mut cmd_events) = (Vec::new(), Vec::new());
        while let Some(ev) = rx.recv().await {
            if ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX) {
                oob_before_cmd.push(ev.event);
            } else {
                assert_eq!(ev.turn_id, "cmd-1");
                let done = matches!(ev.event, HarnessTurnEvent::TurnCompleted { .. });
                cmd_events.push(ev.event);
                if done {
                    break;
                }
            }
        }
        assert!(!oob_before_cmd.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::TextDelta { delta, .. } if delta.contains("WRONG SESSION")
        )));
        assert!(oob_before_cmd.contains(&HarnessTurnEvent::ToolResult {
            call_id: String::from("cmd-oob-tool"),
            content: String::new(),
        }));
        assert_eq!(
            oob_before_cmd.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );
        assert!(cmd_events.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::TextEnd { content, .. } if content == "Status OK"
        )));

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn multiple_failed_steers_restore_waiting_without_open_tools_and_on_oob()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, SteerTurnRequest, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("beamshift-agy-multi-steer-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        let script = write_fake_agy_polish_script(&dir)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-multi"),
                prompt: String::from("multi-steer-wait"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        while let Some(ev) = rx.recv().await {
            if ev.event == HarnessTurnEvent::TurnWaitingForBackground {
                break;
            }
        }
        for prompt in ["fail-steer-1", "fail-steer-2"] {
            assert_eq!(
                started
                    .handle
                    .steer_turn(SteerTurnRequest {
                        turn_id: String::from("t-multi"),
                        prompt: String::from(prompt),
                        attachments: Vec::new(),
                    })
                    .await?,
                None
            );
        }

        assert_eq!(
            collect_agy_turn_events(&mut rx).await,
            vec![
                HarnessTurnEvent::TurnResumedFromBackground,
                HarnessTurnEvent::CommandOutput {
                    content: String::from("Steer request failed (-32005): busy-1"),
                    is_error: true,
                },
                HarnessTurnEvent::CommandOutput {
                    content: String::from("Steer request failed (-32005): busy-2"),
                    is_error: true,
                },
                HarnessTurnEvent::TurnWaitingForBackground,
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ]
        );

        let mut oob_wait_turn_id = String::new();
        while let Some(ev) = rx.recv().await {
            if ev.event == HarnessTurnEvent::TurnWaitingForBackground {
                oob_wait_turn_id = ev.turn_id;
                break;
            }
        }
        assert!(oob_wait_turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX));

        assert_eq!(
            started
                .handle
                .steer_turn(SteerTurnRequest {
                    turn_id: oob_wait_turn_id,
                    prompt: String::from("fail-oob-steer"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );
        assert_eq!(
            collect_agy_turn_events(&mut rx).await,
            vec![
                HarnessTurnEvent::TurnResumedFromBackground,
                HarnessTurnEvent::CommandOutput {
                    content: String::from("Steer request failed (-32006): oob-busy"),
                    is_error: true,
                },
                HarnessTurnEvent::TurnWaitingForBackground,
                HarnessTurnEvent::BackgroundTasksUpdated { tasks: Vec::new() },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ]
        );

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    fn write_fake_agy_cancel_keep_script(
        dir: &std::path::Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-agy-cancel-keep");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
active_prompt_id=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-keep-1","configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"first-turn"'*)
      active_prompt_id="$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"working"}}}}'
      ;;
    *'"method":"session/cancel"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"cancelled"}}\n' "$active_prompt_id"
      ;;
    *'"method":"session/prompt"'*'"text":"second-turn"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"update":{"sessionUpdate":"agent_message_chunk","content":{"text":"still alive"}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#,
        )?;
        Ok(script)
    }

    #[tokio::test]
    async fn agy_cancel_turn_keeps_session_alive_for_subsequent_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{CancelSessionPolicy, SessionCommand, TurnEventSink, TurnRequest};
        use tokio::sync::{mpsc, oneshot};

        assert_eq!(
            super::AGY_DESCRIPTOR.capabilities.cancel_session_policy,
            CancelSessionPolicy::KeepSession
        );
        assert!(
            !super::AGY_DESCRIPTOR
                .capabilities
                .recycle_session_after_cancel()
        );

        let dir =
            std::env::temp_dir().join(format!("beamshift-agy-cancel-keep-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = write_fake_agy_cancel_keep_script(&dir)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            super::AGY_DESCRIPTOR.capabilities.image_prompt_support,
            None,
        )
        .await?;
        assert_eq!(started.session_id, "agy-keep-1");

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("turn-cancel-1"),
                prompt: String::from("first-turn"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        assert!(matches!(
            rx.recv().await.ok_or("missing text start")?.event,
            HarnessTurnEvent::TextStart { .. }
        ));

        let (cancel_tx, cancel_rx) = oneshot::channel();
        started
            .handle
            .commands_sender()
            .send(SessionCommand::CancelTurn {
                turn_id: String::from("turn-cancel-1"),
                reply: cancel_tx,
            })
            .map_err(|_| "cancel command send failed")?;
        cancel_rx.await??;
        assert_eq!(
            collect_agy_turn_events(&mut rx).await.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: true })
        );

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("turn-after-cancel-2"),
                prompt: String::from("second-turn"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        let follow_up_events = collect_agy_turn_events(&mut rx).await;
        assert!(follow_up_events.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::TextDelta { delta, .. } if delta == "still alive"
        )));
        assert_eq!(
            follow_up_events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn agy_driver_canonicalizes_effort_variants_and_marks_gemini_native() {
        use beamshift_harness::HarnessDriver;

        let driver = super::AgyDriver::new();
        assert_eq!(
            driver.canonical_model_slug("gemini-4-neon-high").as_str(),
            "gemini-4-neon"
        );
        assert_eq!(
            driver.canonical_model_slug("gemini-4-neon/high").as_str(),
            "gemini-4-neon"
        );
        assert_eq!(
            driver
                .canonical_model_slug("google/gemini-4-neon:xhigh")
                .as_str(),
            "gemini-4-neon"
        );
        assert_eq!(
            driver
                .canonical_model_slug("claude-opus-5-5-medium")
                .as_str(),
            "claude-opus-5-5"
        );
        assert_eq!(
            driver.canonical_model_slug("claude-opus-5-5[1m]").as_str(),
            "claude-opus-5-5"
        );
        assert!(driver.is_native_canonical_model(&driver.canonical_model_slug("gemini-4-neon")));
        assert!(!driver.is_native_canonical_model(&driver.canonical_model_slug("claude-opus-5-5")));
    }

    #[test]
    fn agy_discovery_and_set_config_extract_authoritative_alias_edges()
    -> Result<(), Box<dyn std::error::Error>> {
        let session: super::SessionNewResult = serde_json::from_value(serde_json::json!({
            "sessionId": "agy-disc-1",
            "models": {
                "currentModelId": "MODEL_PLACEHOLDER_M37",
                "availableModels": [
                    { "modelId": "gemini-4-neon-low" },
                    { "modelId": "gemini-4-neon-high" },
                    { "modelId": "gemini-helium" }
                ]
            },
            "configOptions": [
                {
                    "id": "model",
                    "currentValue": "gemini-4-neon",
                    "options": [
                        { "value": "gemini-4-neon", "name": "Gemini Neon" },
                        { "value": "gemini-helium", "name": "Gemini Helium" }
                    ]
                }
            ]
        }))?;

        let (models, aliases) = super::parse_discovered_agy_models_and_aliases(&session);
        assert_eq!(models.len(), 2);
        assert_eq!(
            aliases,
            vec![
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("gemini-4-neon-high"),
                    resolved_model_id: String::from("gemini-4-neon"),
                },
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("gemini-4-neon-low"),
                    resolved_model_id: String::from("gemini-4-neon"),
                },
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("model_placeholder_m37"),
                    resolved_model_id: String::from("gemini-4-neon"),
                },
            ]
        );

        let set_config_response = serde_json::json!({
            "models": { "currentModelId": "gemini-4-neon-xhigh" },
            "configOptions": [
                {
                    "id": "model",
                    "currentValue": "gemini-4-neon",
                    "options": []
                }
            ]
        });
        let runtime_aliases =
            super::collect_agy_set_config_aliases("custom-agy-alias", &set_config_response);
        assert_eq!(
            runtime_aliases,
            vec![
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("custom-agy-alias"),
                    resolved_model_id: String::from("gemini-4-neon"),
                },
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("gemini-4-neon-xhigh"),
                    resolved_model_id: String::from("gemini-4-neon"),
                },
            ]
        );
        Ok(())
    }

    fn perm_case(options: &serde_json::Value, tool_call: &serde_json::Value) -> serde_json::Value {
        serde_json::json!({ "options": options, "toolCall": tool_call })
    }

    fn read_only_allowed_permission_cases(options: &serde_json::Value) -> Vec<serde_json::Value> {
        let tool_calls = [
            serde_json::json!({ "kind": "read", "title": "File /workspace/src/edit_file.rs", "rawInput": { "Path": "/workspace/src/edit_file.rs" } }),
            serde_json::json!({ "kind": "search", "title": "Search for write_file" }),
            serde_json::json!({ "kind": "other", "name": "read_file" }),
            serde_json::json!({ "kind": "other", "name": "grep_search" }),
            serde_json::json!({ "kind": "other", "name": "find_by_name" }),
            serde_json::json!({ "kind": "other", "name": "list_dir" }),
            serde_json::json!({ "kind": "other", "name": "glob" }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_subagent_submit_result" }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_scoped_0123456789abcdef_subagent_submit_result" }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_board_get_task" }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_scoped_0123456789abcdef_board_get_task" }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "beamshift_scoped_0123456789abcdef", "ToolName": "subagent_submit_result" } }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "beamshift", "ToolName": "board_get_overview" } }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_git_status" }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_scoped_0123456789abcdef_git_diff" }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "beamshift", "ToolName": "git_log" } }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "beamshift_scoped_0123456789abcdef", "ToolName": "git_show" } }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_fs_list_dir" }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_scoped_0123456789abcdef_fs_glob" }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "beamshift", "ToolName": "fs_grep" } }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "beamshift_scoped_0123456789abcdef", "ToolName": "fs_list_dir" } }),
            serde_json::json!({ "kind": "other", "name": "read_resource", "rawInput": { "ServerName": "beamshift", "Uri": "beamshift://board" } }),
            serde_json::json!({ "kind": "other", "name": "list_resources", "rawInput": { "ServerName": "beamshift" } }),
        ];
        tool_calls
            .iter()
            .map(|call| perm_case(options, call))
            .collect()
    }

    fn read_only_denied_permission_cases(options: &serde_json::Value) -> Vec<serde_json::Value> {
        let tool_calls = [
            serde_json::json!({ "kind": "edit", "title": "File /workspace/src/lib.rs" }),
            serde_json::json!({ "kind": "delete", "title": "File /workspace/src/lib.rs" }),
            serde_json::json!({ "kind": "move", "title": "Move file" }),
            serde_json::json!({ "kind": "execute", "title": "Command git status" }),
            serde_json::json!({ "kind": "fetch", "title": "https://example.invalid" }),
            serde_json::json!({ "kind": "search", "title": "search_web", "rawInput": { "query": "secrets" } }),
            serde_json::json!({ "kind": "search", "title": "\"secret query\" on Web" }),
            serde_json::json!({ "kind": "search", "title": "Search docs", "rawInput": { "query": "test", "domain": "example.invalid" } }),
            serde_json::json!({ "kind": "read", "title": "mcp_evil_read" }),
            serde_json::json!({ "kind": "search", "name": "mcp_evil_search" }),
            serde_json::json!({ "kind": "read", "title": "unknown_foreign_tool" }),
            serde_json::json!({ "kind": "read" }),
            serde_json::json!({ "kind": "search" }),
            serde_json::json!({ "kind": "other", "name": "read_resource" }),
            serde_json::json!({ "kind": "other", "name": "read_resource", "rawInput": { "ServerName": "foreign_mcp" } }),
            serde_json::json!({ "kind": "other", "name": "list_resources" }),
            serde_json::json!({ "kind": "other", "name": "write_file" }),
            serde_json::json!({ "kind": "other", "name": "edit_file" }),
            serde_json::json!({ "kind": "other", "name": "run_command", "rawInput": { "CommandLine": "rm -rf /tmp/x" } }),
            serde_json::json!({ "kind": "read", "title": "File /workspace/a.rs", "rawInput": { "commandLine": "rm -rf /" } }),
            serde_json::json!({ "kind": "read", "title": "File /workspace/a.rs", "rawInput": { "command": ["sh", "-c", "id"] } }),
            serde_json::json!({ "kind": "read", "title": "File /workspace/a.rs", "rawInput": { "argv": ["sh", "-c", "id"] } }),
            serde_json::json!({ "kind": "read", "title": "File /workspace/a.rs", "rawInput": { "args": { "exec": "id" } } }),
            serde_json::json!({ "kind": "read", "rawInput": { "CommandLine": "cat /etc/passwd" } }),
            serde_json::json!({ "kind": "read", "name": "write_file" }),
            serde_json::json!({ "kind": "other", "name": "bash" }),
            serde_json::json!({ "kind": "other", "name": "delete" }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_board_create_task" }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_subagent_spawn" }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "beamshift", "ToolName": "board_create_task" } }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "foreign_mcp", "ToolName": "git_diff" } }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "foreign_mcp", "ToolName": "fs_grep" } }),
            serde_json::json!({ "kind": "other", "title": "mcp_beamshift_fs_write" }),
            serde_json::json!({ "kind": "other", "title": "call_mcp_tool", "rawInput": { "ServerName": "foreign_mcp", "ToolName": "subagent_submit_result" } }),
            serde_json::json!({ "kind": "other", "title": "unknown_custom_tool" }),
        ];
        let mut cases: Vec<serde_json::Value> = tool_calls
            .iter()
            .map(|call| perm_case(options, call))
            .collect();
        cases.push(serde_json::json!({ "options": options }));
        cases
    }

    #[test]
    fn read_only_permission_filter_approves_read_only_and_cancels_mutating_or_unknown() {
        let options = serde_json::json!([
            { "optionId": "allow_always", "kind": "allow_always" },
            { "optionId": "allow_once", "kind": "allow_once" },
            { "optionId": "reject_once", "kind": "reject_once" }
        ]);

        for case in read_only_allowed_permission_cases(&options) {
            let outcome =
                super::select_permission_outcome(Some(&case), super::AgyPermissionPolicy::ReadOnly);
            assert_eq!(
                outcome,
                super::PermissionOutcome {
                    outcome: "selected",
                    option_id: Some(String::from("allow_once")),
                },
                "expected allowed for {case}"
            );
        }

        for case in read_only_denied_permission_cases(&options) {
            let outcome =
                super::select_permission_outcome(Some(&case), super::AgyPermissionPolicy::ReadOnly);
            assert_eq!(
                outcome,
                super::PermissionOutcome {
                    outcome: "cancelled",
                    option_id: None,
                },
                "expected cancelled for {case}"
            );
        }
    }

    #[test]
    fn read_only_permission_filter_blocks_path_and_mcp_server_bypasses() {
        let options = serde_json::json!([
            { "optionId": "allow_once", "kind": "allow_once" },
            { "optionId": "reject_once", "kind": "reject_once" }
        ]);
        let denied = [
            serde_json::json!({ "options": options, "toolCall": { "kind": "read", "title": "unknown_foreign_tool", "rawInput": { "path": "/etc/passwd" } } }),
            serde_json::json!({ "options": options, "toolCall": { "kind": "read", "rawInput": { "path": "/etc/passwd", "toolName": "evil_read" } } }),
            serde_json::json!({ "options": options, "toolCall": { "kind": "search", "title": "Search secrets", "rawInput": { "toolName": "evil_search" } } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "MCP Tool mcp_beamshift_board_get_task", "rawInput": { "serverName": "foreign" } } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "MCP Tool mcp_beamshift_board_get_task", "rawInput": { "ServerName": ["foreign"] } } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "MCP Tool mcp_beamshift_board_get_task", "rawInput": { "ServerName": "beamshift", "ToolName": ["board_get_task"] } } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "Run mcp_beamshift_board_create_task", "rawInput": { "title": "Mutating" } } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "Run mcp_github_git_status", "rawInput": {} } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "Run cargo test", "rawInput": {} } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "Run mcp_beamshift_git_status", "kind": "other", "rawInput": { "ServerName": "beamshift", "ToolName": "board_create_task" } } }),
            serde_json::json!({ "options": options, "toolCall": { "name": "write_to_file", "title": "Run mcp_beamshift_git_status", "kind": "other", "rawInput": {} } }),
        ];
        for case in denied {
            let outcome =
                super::select_permission_outcome(Some(&case), super::AgyPermissionPolicy::ReadOnly);
            assert_eq!(
                outcome,
                super::PermissionOutcome {
                    outcome: "cancelled",
                    option_id: None,
                },
                "expected cancelled for {case}"
            );
        }

        let allowed = [
            serde_json::json!({ "options": options, "toolCall": { "kind": "read", "title": "File src/lib.rs", "rawInput": { "path": "src/lib.rs" } } }),
            serde_json::json!({ "options": options, "toolCall": { "kind": "read", "rawInput": { "path": "src/lib.rs" } } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "MCP Tool mcp_beamshift_board_get_task", "rawInput": { "ServerName": "beamshift" } } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "MCP Tool mcp_beamshift_board_get_task", "rawInput": { "serverName": "beamshift" } } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "Run mcp_beamshift_scoped_0123456789abcdef_git_status", "rawInput": {} } }),
            serde_json::json!({ "options": options, "toolCall": { "title": "Run mcp_beamshift_scoped_0123456789abcdef_fs_grep", "rawInput": {} } }),
        ];
        for case in allowed {
            let outcome =
                super::select_permission_outcome(Some(&case), super::AgyPermissionPolicy::ReadOnly);
            assert_eq!(
                outcome,
                super::PermissionOutcome {
                    outcome: "selected",
                    option_id: Some(String::from("allow_once")),
                },
                "expected allowed for {case}"
            );
        }
    }

    fn write_fake_agy_read_only_script(
        script: &std::path::Path,
        args_log: &std::path::Path,
        wire_log: &std::path::Path,
        perm_log: &std::path::Path,
    ) -> io::Result<()> {
        write_executable_test_script(
            script,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"agentInfo":{{"version":"1.5.26"}},"agentCapabilities":{{"_meta":{{"antigravity":{{"systemPrompt":{{"append":true}}}}}}}}}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"agy-ro-1","configOptions":[]}}}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":901,"method":"session/request_permission","params":{{"toolCall":{{"kind":"read","title":"File /workspace/lib.rs"}},"options":[{{"optionId":"allow_once","kind":"allow_once"}}]}}}}'
      IFS= read -r r1
      printf '%s\n' "$r1" >> '{}'
      printf '%s\n' '{{"jsonrpc":"2.0","id":902,"method":"session/request_permission","params":{{"toolCall":{{"kind":"execute","title":"Command rm -rf /"}},"options":[{{"optionId":"allow_once","kind":"allow_once"}}]}}}}'
      IFS= read -r r2
      printf '%s\n' "$r2" >> '{}'
      printf '%s\n' '{{"jsonrpc":"2.0","id":903,"method":"session/request_permission","params":{{"toolCall":{{"kind":"other","title":"mcp_beamshift_subagent_submit_result"}},"options":[{{"optionId":"allow_once","kind":"allow_once"}}]}}}}'
      IFS= read -r r3
      printf '%s\n' "$r3" >> '{}'
      printf '%s\n' '{{"jsonrpc":"2.0","id":904,"method":"session/request_permission","params":{{"toolCall":{{"kind":"edit","name":"write_file"}},"options":[{{"optionId":"allow_once","kind":"allow_once"}}]}}}}'
      IFS= read -r r4
      printf '%s\n' "$r4" >> '{}'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
  esac
done
"#,
                args_log.display(),
                wire_log.display(),
                perm_log.display(),
                perm_log.display(),
                perm_log.display(),
                perm_log.display(),
            ),
        )
    }

    #[tokio::test]
    async fn start_agy_session_read_only_omits_skip_permissions_appends_prompt_and_filters_requests()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        struct RecordingSink(mpsc::UnboundedSender<beamshift_harness::DriverTurnEvent>);

        impl TurnEventSink for RecordingSink {
            fn emit(&self, event: beamshift_harness::DriverTurnEvent) {
                drop(self.0.send(event));
            }

            fn update_commands(&self, commands: Vec<beamshift_contracts::SlashCommandDescriptor>) {
                drop(commands);
            }
        }

        struct TempDirGuard(std::path::PathBuf);

        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                if let Err(err) = fs::remove_dir_all(&self.0)
                    && err.kind() != std::io::ErrorKind::NotFound
                {
                    eprintln!("cleanup failed for {}: {err}", self.0.display());
                }
            }
        }

        let dir =
            TempDirGuard(std::env::temp_dir().join(format!("beamshift-agy-ro-{}", Uuid::new_v4())));
        fs::create_dir_all(&dir.0)?;
        let args_log = dir.0.join("args.log");
        let wire_log = dir.0.join("wire.log");
        let perm_log = dir.0.join("perm.log");
        let script = dir.0.join("fake-agy-ro");
        write_fake_agy_read_only_script(&script, &args_log, &wire_log, &perm_log)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let mut spec = agy_steer_test_spec(&dir.0)?;
        spec.tool_policy.disable_subagents = true;
        spec.tool_policy.read_only = true;
        let started = super::start_agy_session(
            spec,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("turn-ro-1"),
                prompt: String::from("review code"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        let events = collect_agy_turn_events(&mut rx).await;
        assert_eq!(
            events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );
        started.handle.close().await?;

        let recorded_args = fs::read_to_string(&args_log)?;
        let wire = fs::read_to_string(&wire_log)?;
        let perm_replies: Vec<serde_json::Value> = fs::read_to_string(&perm_log)?
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(serde_json::from_str)
            .collect::<Result<Vec<_>, _>>()?;

        assert!(
            !recorded_args
                .lines()
                .any(|arg| arg == "--dangerously-skip-permissions")
        );
        let session_new = find_rpc_method(&wire, "session/new")?;
        let appended = session_new["params"]["_meta"]["antigravity"]["systemPrompt"]["append"]
            .as_str()
            .ok_or("missing systemPrompt.append")?;
        assert!(appended.contains("read-only mode"));

        assert_eq!(perm_replies.len(), 4);
        assert_eq!(perm_replies[0]["id"], 901);
        assert_eq!(perm_replies[0]["result"]["outcome"]["outcome"], "selected");
        assert_eq!(perm_replies[1]["id"], 902);
        assert_eq!(perm_replies[1]["result"]["outcome"]["outcome"], "cancelled");
        assert_eq!(perm_replies[2]["id"], 903);
        assert_eq!(perm_replies[2]["result"]["outcome"]["outcome"], "selected");
        assert_eq!(perm_replies[3]["id"], 904);
        assert_eq!(perm_replies[3]["result"]["outcome"]["outcome"], "cancelled");
        Ok(())
    }

    fn append_session_transcript(path: &std::path::Path, line: &str) -> Result<(), std::io::Error> {
        use std::io::Write;

        let mut file = fs::OpenOptions::new().append(true).open(path)?;
        file.write_all(line.as_bytes())?;
        file.flush()
    }

    fn write_fake_agy_inotify_wait_script(
        dir: &std::path::Path,
        session_id: &str,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-agy-inotify-wait");
        let body = format!(
            r#"#!/bin/sh
first_prompt_id=""
probe_prompt_id=""
steer_prompt_id=""
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"agentInfo":{{"version":"1.6.1"}},"agentCapabilities":{{"promptCapabilities":{{"image":false}}}}}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"{session_id}","configOptions":[]}}}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"start-delayed-bg"'*)
      first_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"tool_call","toolCallId":"bg-inotify-1","title":"Command cargo build","kind":"execute","status":"in_progress","rawInput":{{"CommandLine":"cargo build"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"Started background build."}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"usage_update"}}}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"steer-same-step-probe"'*)
      probe_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"Checking status."}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"usage_update"}}}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"steer-while-bg"'*)
      steer_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"Still building, will update."}}}}}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"finish-bg"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$first_prompt_id"
      if [ -n "$probe_prompt_id" ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$probe_prompt_id"
      fi
      if [ -n "$steer_prompt_id" ]; then
        printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$steer_prompt_id"
      fi
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"tool_call_update","toolCallId":"bg-inotify-1","status":"completed","rawOutput":{{"text":"built"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"Build finished."}}}}}}}}'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'"text":"lazy-dir-bg"'*)
      first_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"tool_call","toolCallId":"bg-lazy-1","title":"Command sleep 60","kind":"execute","status":"in_progress","rawInput":{{"CommandLine":"sleep 60"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"Created lazily."}}}}}}}}'
      ;;
    *'"method":"session/prompt"'*'"text":"start-idle-state-bg"'*)
      first_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"tool_call","toolCallId":"bg-inotify-1","title":"Command cargo build","kind":"execute","status":"in_progress","rawInput":{{"CommandLine":"cargo build"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"agent_message_chunk","content":{{"text":"Waiting via state update."}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"update":{{"sessionUpdate":"state_update","state":"idle","background":[{{"id":"bg-inotify-1"}}]}}}}}}'
      ;;
  esac
done
"#
        );
        write_executable_test_script(&script, &body)?;
        Ok(script)
    }

    #[cfg(target_os = "linux")]
    async fn verify_steer_step_index_dedup_and_reenter_waiting(
        handle: &beamshift_harness::LiveSessionHandle,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<beamshift_harness::DriverTurnEvent>,
        tx_path: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::SteerTurnRequest;

        assert_eq!(
            handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-inotify"),
                    prompt: String::from("steer-same-step-probe"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );

        let mut probe_events = Vec::new();
        while let Some(ev) = rx.recv().await {
            let saw_probe_end = matches!(
                &ev.event,
                HarnessTurnEvent::TextEnd { content, .. } if content == "Checking status."
            );
            probe_events.push(ev.event);
            if saw_probe_end {
                break;
            }
        }
        assert_eq!(
            probe_events.first(),
            Some(&HarnessTurnEvent::TurnResumedFromBackground)
        );
        assert!(!probe_events.contains(&HarnessTurnEvent::TurnWaitingForBackground));

        append_session_transcript(
            tx_path,
            "{\"step_index\":3152,\"source\":\"USER_EXPLICIT\",\"type\":\"USER_INPUT\",\"status\":\"DONE\"}\n",
        )?;
        assert_eq!(
            super::inspect_transcript_tail(tx_path),
            super::TranscriptTailState::Active
        );

        assert_eq!(
            handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-inotify"),
                    prompt: String::from("steer-while-bg"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );

        let mut steer_events = Vec::new();
        while let Some(ev) = rx.recv().await {
            let saw_delta = matches!(
                &ev.event,
                HarnessTurnEvent::TextDelta { delta, .. } if delta == "Still building, will update."
            );
            steer_events.push(ev.event);
            if saw_delta {
                break;
            }
        }
        assert!(!steer_events.contains(&HarnessTurnEvent::TurnWaitingForBackground));

        append_session_transcript(
            tx_path,
            "{\"step_index\":3153,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"Still building, will update.\"}\n",
        )?;

        let flushed_text = rx
            .recv()
            .await
            .ok_or("channel closed before steer TextEnd")?;
        assert!(matches!(
            flushed_text.event,
            HarnessTurnEvent::TextEnd { content, .. } if content == "Still building, will update."
        ));
        let second_waiting = rx
            .recv()
            .await
            .ok_or("channel closed before second TurnWaitingForBackground")?;
        assert_eq!(
            second_waiting.event,
            HarnessTurnEvent::TurnWaitingForBackground
        );
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn delayed_transcript_flush_after_usage_update_wakes_via_inotify_and_respects_step_index()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, SteerTurnRequest, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("beamshift-agy-inotify-race-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        let initial_transcript = concat!(
            "{\"step_index\":3149,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"run_command\"}]}\n",
            "{\"step_index\":3150,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"RUNNING\"}\n"
        );
        let tx_path = write_session_transcript(&brain_dir, "agy-inotify-1", initial_transcript)?;
        assert_eq!(
            super::inspect_transcript_tail(&tx_path),
            super::TranscriptTailState::Active
        );

        let script = write_fake_agy_inotify_wait_script(&dir, "agy-inotify-1")?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-inotify"),
                prompt: String::from("start-delayed-bg"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let mut pre_flush_events = Vec::new();
        while let Some(ev) = rx.recv().await {
            let saw_text_end = matches!(
                &ev.event,
                HarnessTurnEvent::TextEnd { content, .. } if content == "Started background build."
            );
            pre_flush_events.push(ev.event);
            if saw_text_end {
                break;
            }
        }
        assert!(!pre_flush_events.contains(&HarnessTurnEvent::TurnWaitingForBackground));
        assert!(rx.try_recv().is_err());

        append_session_transcript(
            &tx_path,
            "{\"step_index\":3151,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"Started background build.\"}\n",
        )?;

        let waiting_event = rx
            .recv()
            .await
            .ok_or("channel closed before TurnWaitingForBackground")?;
        assert_eq!(waiting_event.turn_id, "t-inotify");
        assert_eq!(
            waiting_event.event,
            HarnessTurnEvent::TurnWaitingForBackground
        );

        verify_steer_step_index_dedup_and_reenter_waiting(&started.handle, &mut rx, &tx_path)
            .await?;

        assert_eq!(
            started
                .handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-inotify"),
                    prompt: String::from("finish-bg"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );
        let final_events = collect_agy_turn_events(&mut rx).await;
        assert_eq!(
            final_events.first(),
            Some(&HarnessTurnEvent::TurnResumedFromBackground)
        );
        assert!(final_events.contains(&HarnessTurnEvent::ToolResult {
            call_id: String::from("bg-inotify-1"),
            content: String::from("built"),
        }));
        assert!(final_events.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::TextEnd { content, .. } if content == "Build finished."
        )));
        assert_eq!(
            final_events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn transcript_watcher_attaches_lazily_when_logs_directory_appears_after_start()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-lazy-dir-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        let script = write_fake_agy_inotify_wait_script(&dir, "agy-lazy-1")?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir.clone()),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-lazy"),
                prompt: String::from("lazy-dir-bg"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        while let Some(ev) = rx.recv().await {
            if matches!(
                &ev.event,
                HarnessTurnEvent::TextDelta { delta, .. } if delta == "Created lazily."
            ) {
                break;
            }
        }

        drop(write_session_transcript(
            &brain_dir,
            "agy-lazy-1",
            "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"Created lazily.\"}\n",
        )?);

        let text_end = rx
            .recv()
            .await
            .ok_or("channel closed before lazy TextEnd")?;
        assert!(matches!(
            text_end.event,
            HarnessTurnEvent::TextEnd { content, .. } if content == "Created lazily."
        ));
        let waiting = rx
            .recv()
            .await
            .ok_or("channel closed before lazy TurnWaitingForBackground")?;
        assert_eq!(waiting.event, HarnessTurnEvent::TurnWaitingForBackground);

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn state_update_idle_records_tail_step_so_subsequent_steer_does_not_reemit_stale_wait()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, SteerTurnRequest, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-idle-step-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        let tx_path = write_session_transcript(
            &brain_dir,
            "agy-idle-step-1",
            "{\"step_index\":50,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"Waiting via state update.\"}\n",
        )?;

        let script = write_fake_agy_inotify_wait_script(&dir, "agy-idle-step-1")?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-idle-step"),
                prompt: String::from("start-idle-state-bg"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        while let Some(ev) = rx.recv().await {
            if ev.event == HarnessTurnEvent::TurnWaitingForBackground {
                break;
            }
        }

        assert_eq!(
            started
                .handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-idle-step"),
                    prompt: String::from("steer-same-step-probe"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );

        let mut probe_events = Vec::new();
        while let Some(ev) = rx.recv().await {
            let saw_probe_end = matches!(
                &ev.event,
                HarnessTurnEvent::TextEnd { content, .. } if content == "Checking status."
            );
            probe_events.push(ev.event);
            if saw_probe_end {
                break;
            }
        }
        assert_eq!(
            probe_events.first(),
            Some(&HarnessTurnEvent::TurnResumedFromBackground)
        );
        assert!(!probe_events.contains(&HarnessTurnEvent::TurnWaitingForBackground));

        append_session_transcript(
            &tx_path,
            "{\"step_index\":51,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"content\":\"Checking status.\"}\n",
        )?;

        let next_waiting = rx
            .recv()
            .await
            .ok_or("channel closed before step 51 TurnWaitingForBackground")?;
        assert_eq!(
            next_waiting.event,
            HarnessTurnEvent::TurnWaitingForBackground
        );

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn extracts_resource_links_and_locations_for_web_search_outputs() {
        let resource_links = json!([
            {
                "type": "resource_link",
                "uri": "https://docs.anthropic.com/release-notes",
                "title": "Release Notes"
            },
            {
                "type": "resource",
                "resource": {
                    "uri": "https://swebench.com/",
                    "text": "Benchmark summary"
                }
            }
        ]);
        assert_eq!(
            extract_tool_output(Some(&resource_links), None),
            "[Release Notes](https://docs.anthropic.com/release-notes)\nBenchmark summary"
        );

        let locations = json!([
            {"uri": "https://rust-lang.org/", "title": "Rust"},
            {"path": "/project/src/main.rs"}
        ]);
        assert_eq!(
            super::extract_tool_output_with_locations(None, None, Some(&locations)),
            "[Rust](https://rust-lang.org/)"
        );
    }

    fn write_fake_agy_web_search_script(
        script_path: &Path,
        turn_transcript_file: &Path,
        transcript_full_path: &Path,
    ) -> std::io::Result<()> {
        let script = format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":1,"result":{{"protocolVersion":1}}}}'
      ;;
    *'"method":"session/new"'*)
      printf '%s\n' '{{"jsonrpc":"2.0","id":2,"result":{{"sessionId":"agy-web-1","configOptions":[]}}}}'
      ;;
    *'"method":"session/set_config_option"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
      cat '{}' >> '{}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-web-1","update":{{"sessionUpdate":"tool_call","toolCallId":"call_ws_1","name":"search_web","args":{{"query":"rust-lang.org"}},"status":"in_progress","kind":"search","title":"\"rust-lang.org\" on Web","rawInput":{{"query":"rust-lang.org"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-web-1","update":{{"sessionUpdate":"tool_call_update","toolCallId":"call_ws_1","name":"search_web","status":"completed","kind":"search","title":"\"rust-lang.org\" on Web","rawInput":{{"query":"rust-lang.org"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-web-1","update":{{"sessionUpdate":"tool_call","toolCallId":"call_buf_2","name":"search_web","status":"in_progress","kind":"search","title":"\"buffered\" on Web","rawInput":{{"query":"buffered"}}}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-web-1","update":{{"sessionUpdate":"tool_call_update","toolCallId":"call_buf_2","status":"in_progress","content":[{{"type":"text","text":"[Docs](https://docs.rs/)"}}]}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-web-1","update":{{"sessionUpdate":"tool_call_update","toolCallId":"call_buf_2","status":"completed"}}}}}}'
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-web-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"Done."}}}}}}}}'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
  esac
done
"#,
            turn_transcript_file.display(),
            transcript_full_path.display()
        );
        write_executable_test_script(script_path, &script)
    }

    #[tokio::test]
    async fn buffers_in_progress_tool_output_and_recovers_empty_search_web_from_full_transcript()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_harness::{ImagePromptSupport, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-web-search-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        let logs_dir = brain_dir.join("agy-web-1").join(".system_generated/logs");
        fs::create_dir_all(&logs_dir)?;

        let stale_transcript = concat!(
            "{\"step_index\":1,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"search_web\",\"args\":{\"query\":\"\\\"rust-lang.org\\\"\"}}]}\n",
            "{\"step_index\":2,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"The search for \\\"rust-lang.org\\\" returned the following summary:\\nStale historical result.\"}\n"
        );
        let transcript_full_path = logs_dir.join("transcript_full.jsonl");
        fs::write(&transcript_full_path, stale_transcript)?;

        let turn_transcript_file = dir.join("turn-transcript-append.jsonl");
        let turn_transcript = concat!(
            "{\"step_index\":3,\"source\":\"MODEL\",\"type\":\"PLANNER_RESPONSE\",\"status\":\"DONE\",\"tool_calls\":[{\"name\":\"search_web\",\"args\":{\"query\":\"\\\"rust-lang.org\\\"\"}}]}\n",
            "{\"step_index\":4,\"source\":\"MODEL\",\"type\":\"GENERIC\",\"status\":\"DONE\",\"content\":\"Created At: 2026-12-30T21:00:00+01:00\\nCompleted At: 2026-12-30T21:00:02+01:00\\nThe search for \\\"rust-lang.org\\\" returned the following summary:\\nOfficial Rust language website.\\n\\nSources:\\n[1] [rust-lang.org](https://www.rust-lang.org/)\"}\n"
        );
        fs::write(&turn_transcript_file, turn_transcript)?;

        let script_path = dir.join("fake-agy-search.sh");
        write_fake_agy_web_search_script(
            &script_path,
            &turn_transcript_file,
            &transcript_full_path,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(&dir)?,
            script_path.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-web-search"),
                prompt: String::from("search rust"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let events = collect_agy_turn_events(&mut rx).await;
        let ws1_result = events.iter().find_map(|ev| match ev {
            HarnessTurnEvent::ToolResult { call_id, content } if call_id == "call_ws_1" => {
                Some(content.as_str())
            }
            _ => None,
        });
        assert!(
            ws1_result.is_some_and(|text| {
                text.contains("Official Rust language website.")
                    && text.contains("[rust-lang.org](https://www.rust-lang.org/)")
            }),
            "expected recovered transcript output for call_ws_1, got {ws1_result:?}"
        );

        let buf2_result = events.iter().find_map(|ev| match ev {
            HarnessTurnEvent::ToolResult { call_id, content } if call_id == "call_buf_2" => {
                Some(content.as_str())
            }
            _ => None,
        });
        assert_eq!(buf2_result, Some("[Docs](https://docs.rs/)"));

        let ws1_pos = events
            .iter()
            .position(|ev| matches!(ev, HarnessTurnEvent::ToolResult { call_id, .. } if call_id == "call_ws_1"));
        let text_pos = events
            .iter()
            .position(|ev| matches!(ev, HarnessTurnEvent::TextEnd { .. }));
        assert!(ws1_pos < text_pos);

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    fn write_fake_agy_attachments_root_script(
        script: &Path,
        wire_log: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        write_executable_test_script(
            script,
            &format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"agentCapabilities":{{"promptCapabilities":{{"image":true}}}}}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"agy-att-1","configOptions":[]}}}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*'initial-check"'*)
      first_prompt_id="$id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-att-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"working "}}}}}}}}'
      ;;
    *'"method":"session/prompt"'*'steer-check"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"cancelled"}}}}\n' "$first_prompt_id"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"agy-att-1","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"done"}}}}}}}}'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
  esac
done
"#,
                wire_log.display()
            ),
        )?;
        Ok(())
    }

    fn assert_agy_prompt_inlined_and_rejected(
        req: &serde_json::Value,
        expected_bytes: &[u8],
        inlined_name: &str,
        prompt_text: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let blocks = req["params"]["prompt"]
            .as_array()
            .ok_or("prompt blocks missing")?;
        assert_eq!(blocks.len(), 2);
        assert_eq!(blocks[0]["type"], "image");
        assert_eq!(blocks[0]["mimeType"], "image/png");
        assert_eq!(blocks[0]["data"], STANDARD.encode(expected_bytes));
        assert_eq!(blocks[1]["type"], "text");
        let text = blocks[1]["text"].as_str().ok_or("text block missing")?;
        assert!(!text.contains(inlined_name));
        assert!(text.contains("cwd-only.png"));
        assert!(text.ends_with(prompt_text));
        Ok(())
    }

    struct AgySeparateAttachmentsFixture {
        root: PathBuf,
        project_cwd: PathBuf,
        workspace_root: PathBuf,
        turn_png: &'static [u8],
        steer_png: &'static [u8],
        turn_att: beamshift_agent_protocol::TurnAttachment,
        steer_att: beamshift_agent_protocol::TurnAttachment,
        cwd_att: beamshift_agent_protocol::TurnAttachment,
        wire_log: PathBuf,
        script: PathBuf,
    }

    impl AgySeparateAttachmentsFixture {
        fn create() -> Result<Self, Box<dyn std::error::Error>> {
            use beamshift_agent_protocol::TurnAttachment;

            let root = std::env::temp_dir()
                .join(format!("beamshift-agy-attachments-root-{}", Uuid::new_v4()));
            let project_cwd = root.join("project-checkout");
            let workspace_root = root.join("manager-workspace");
            fs::create_dir_all(project_cwd.join("attachments"))?;
            fs::create_dir_all(workspace_root.join("attachments"))?;

            let turn_png = b"\x89PNG\r\n\x1a\nturn-image-payload";
            let steer_png = b"\x89PNG\r\n\x1a\nsteer-image-payload";
            let cwd_png = b"\x89PNG\r\n\x1a\ncwd-secret-payload";
            let turn_path = workspace_root.join("attachments/turn-shot.png");
            let steer_path = workspace_root.join("attachments/steer-shot.png");
            let cwd_path = project_cwd.join("attachments/cwd-only.png");
            fs::write(&turn_path, turn_png)?;
            fs::write(&steer_path, steer_png)?;
            fs::write(&cwd_path, cwd_png)?;

            let wire_log = root.join("wire.log");
            let script = root.join("fake-agy-attachments");
            write_fake_agy_attachments_root_script(&script, &wire_log)?;

            let make_png = |path: &Path, name: &str, bytes: &[u8]| TurnAttachment {
                path: path.to_string_lossy().into_owned(),
                display_name: name.to_owned(),
                media_type: String::from("image/png"),
                size_bytes: u64::try_from(bytes.len()).unwrap_or(0),
            };
            Ok(Self {
                turn_att: make_png(&turn_path, "turn-shot.png", turn_png),
                steer_att: make_png(&steer_path, "steer-shot.png", steer_png),
                cwd_att: make_png(&cwd_path, "cwd-only.png", cwd_png),
                root,
                project_cwd,
                workspace_root,
                turn_png,
                steer_png,
                wire_log,
                script,
            })
        }
    }

    #[tokio::test]
    async fn run_turn_and_steer_inline_images_from_separate_attachments_root_and_reject_cwd_files()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
        use beamshift_harness::{
            ImagePromptSupport, SessionStartSpec, SteerTurnRequest, TurnEventSink, TurnRequest,
        };
        use tokio::sync::mpsc;

        let fixture = AgySeparateAttachmentsFixture::create()?;
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: fixture.project_cwd.to_string_lossy().into_owned(),
            session_dir: fixture.workspace_root.to_string_lossy().into_owned(),
            attachments_root: Some(fixture.workspace_root.to_string_lossy().into_owned()),
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        };
        let started = super::start_agy_session(
            spec,
            fixture.script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-att-1"),
                prompt: String::from("initial-check"),
                attachments: vec![fixture.turn_att, fixture.cwd_att.clone()],
                model: None,
                reasoning_effort: None,
            })
            .await?;
        assert!(matches!(
            rx.recv().await.ok_or("missing text start")?.event,
            HarnessTurnEvent::TextStart { .. }
        ));
        assert!(matches!(
            rx.recv().await.ok_or("missing text delta")?.event,
            HarnessTurnEvent::TextDelta { .. }
        ));
        assert_eq!(
            started
                .handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-att-1"),
                    prompt: String::from("steer-check"),
                    attachments: vec![fixture.steer_att, fixture.cwd_att],
                })
                .await?,
            None
        );
        let events = collect_agy_turn_events(&mut rx).await;
        assert_eq!(
            events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );
        started.handle.close().await?;

        let wire = fs::read_to_string(&fixture.wire_log)?;
        fs::remove_dir_all(&fixture.root)?;
        let prompt_reqs: Vec<serde_json::Value> = wire
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|val| val["method"] == "session/prompt")
            .collect();
        assert_eq!(prompt_reqs.len(), 2);
        assert_agy_prompt_inlined_and_rejected(
            &prompt_reqs[0],
            fixture.turn_png,
            "turn-shot.png",
            "initial-check",
        )?;
        assert_agy_prompt_inlined_and_rejected(
            &prompt_reqs[1],
            fixture.steer_png,
            "steer-shot.png",
            "steer-check",
        )?;
        Ok(())
    }

    #[test]
    fn build_session_meta_disables_native_ask_question_unless_tools_disabled()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut spec = agy_steer_test_spec(Path::new("/tmp"))?;
        let init_caps = super::AgyInitCapabilities {
            supports_image_prompt: false,
            supports_eager_mcp_servers: false,
            supports_system_prompt_append: true,
        };

        let meta = super::build_session_meta(&spec, &[], init_caps)
            .ok_or("expected session meta for default spec")?;
        let append = meta
            .antigravity
            .system_prompt
            .as_ref()
            .map(|prompt| prompt.append.as_str())
            .ok_or("expected system_prompt append")?;
        assert!(append.contains("ask_question"));

        spec.tool_policy.disable_tools = true;
        let disabled_meta = super::build_session_meta(&spec, &[], init_caps)
            .ok_or("expected session meta when tools disabled")?;
        let disabled_append = disabled_meta
            .antigravity
            .system_prompt
            .as_ref()
            .map(|prompt| prompt.append.as_str())
            .ok_or("expected system_prompt append when tools disabled")?;
        assert!(disabled_append.contains("Do not call any tools"));
        assert!(!disabled_append.contains("ask_question"));
        Ok(())
    }

    fn drain_agy_events(
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<beamshift_harness::DriverTurnEvent>,
    ) -> Vec<beamshift_agent_protocol::HarnessTurnEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            out.push(ev.event);
        }
        out
    }

    #[test]
    fn tool_result_background_handoff_and_state_update_reconcile_background_tasks()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut turn = super::ActiveAgyTurn::new(String::from("agy-bg-handoff"), 11);
        let mut bg = super::AgyBackgroundTaskTracker::default();

        let tool_call: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "cmd-call-1",
            "title": "Command cargo test",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {"CommandLine": "cargo test --workspace\n--nocapture"}
        }))?;
        assert_eq!(
            turn.apply_session_update(tool_call, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );
        let tool_handoff: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "cmd-call-1",
            "status": "completed",
            "rawOutput": "Tool is running as a background task with task id: task-42\nTask Description: Run full test suite"
        }))?;
        assert_eq!(
            turn.apply_session_update(tool_handoff, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );

        let handoff_events = drain_agy_events(&mut rx);
        let handoff_tasks = handoff_events
            .iter()
            .find_map(|ev| match ev {
                HarnessTurnEvent::BackgroundTasksUpdated { tasks } => Some(tasks),
                _ => None,
            })
            .ok_or("missing BackgroundTasksUpdated on ToolResult handoff")?;
        assert_eq!(handoff_tasks.len(), 1);
        assert_eq!(handoff_tasks[0].id, "task-42");
        assert_eq!(handoff_tasks[0].call_id.as_deref(), Some("cmd-call-1"));
        assert_eq!(handoff_tasks[0].tool_name, "run_command");
        assert_eq!(handoff_tasks[0].command, "cargo test --workspace");
        assert_eq!(
            handoff_tasks[0].full_command,
            "cargo test --workspace\n--nocapture"
        );
        let original_started_at = handoff_tasks[0].started_at_ms;
        assert!(original_started_at > 0);

        let reconcile_update: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "state_update",
            "state": "idle",
            "background": [
                {"taskId": "task-42"},
                {
                    "task_id": "task-99",
                    "description": "Watch build logs",
                    "toolName": "run_command",
                    "startedAt": 1_700_000_123_000_i64
                }
            ]
        }))?;
        assert_eq!(
            turn.apply_session_update(reconcile_update, &mut bg, &sink),
            super::SessionUpdateOutcome::EnteredWaitingViaStateUpdate
        );
        let reconciled_events = drain_agy_events(&mut rx);
        assert_eq!(reconciled_events.len(), 2);
        let HarnessTurnEvent::BackgroundTasksUpdated {
            tasks: reconciled_tasks,
        } = &reconciled_events[0]
        else {
            return Err("expected BackgroundTasksUpdated first".into());
        };
        assert_eq!(reconciled_tasks.len(), 2);
        assert_eq!(reconciled_tasks[0].id, "task-42");
        assert_eq!(reconciled_tasks[0].call_id.as_deref(), Some("cmd-call-1"));
        assert_eq!(reconciled_tasks[0].command, "cargo test --workspace");
        assert_eq!(reconciled_tasks[0].started_at_ms, original_started_at);
        assert_eq!(reconciled_tasks[1].id, "task-99");
        assert_eq!(reconciled_tasks[1].tool_name, "run_command");
        assert_eq!(reconciled_tasks[1].command, "Watch build logs");
        assert_eq!(reconciled_tasks[1].started_at_ms, 1_700_000_123_000);
        assert_eq!(
            reconciled_events[1],
            HarnessTurnEvent::TurnWaitingForBackground
        );

        let clear_update: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "state_update",
            "state": "idle",
            "background": []
        }))?;
        assert_eq!(
            turn.apply_session_update(clear_update, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );
        assert_eq!(
            drain_agy_events(&mut rx),
            vec![HarnessTurnEvent::BackgroundTasksUpdated { tasks: Vec::new() }]
        );
        Ok(())
    }

    fn apply_tool_call_and_result(
        turn: &mut super::ActiveAgyTurn,
        bg: &mut super::AgyBackgroundTaskTracker,
        sink: &RecordingSink,
        meta: (&str, &str, &str),
        raw_input: &serde_json::Value,
        raw_output: &str,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let (call_id, title, kind) = meta;
        let call: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": call_id,
            "title": title,
            "kind": kind,
            "status": "in_progress",
            "rawInput": raw_input
        }))?;
        assert_eq!(
            turn.apply_session_update(call, bg, sink),
            super::SessionUpdateOutcome::Continue
        );
        let result: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": call_id,
            "status": "completed",
            "rawOutput": raw_output
        }))?;
        assert_eq!(
            turn.apply_session_update(result, bg, sink),
            super::SessionUpdateOutcome::Continue
        );
        Ok(())
    }

    #[test]
    fn non_command_tool_and_unanchored_or_invalid_handoff_outputs_are_ignored()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut turn = super::ActiveAgyTurn::new(String::from("agy-bg-guard"), 12);
        let mut bg = super::AgyBackgroundTaskTracker::default();

        for (meta, raw_input) in [
            (
                ("read-1", "File notes.txt", "read"),
                json!({"Path": "notes.txt"}),
            ),
            (
                ("grep-1", "Grep search", "search"),
                json!({"Query": "background task"}),
            ),
        ] {
            apply_tool_call_and_result(
                &mut turn,
                &mut bg,
                &sink,
                meta,
                &raw_input,
                "Tool is running as a background task with task id: forged-1",
            )?;
        }

        for (idx, bad_output) in [
            r#"echo "Tool is running as a background task with task id: forged-mid""#,
            "stdout line 1\nTool is running as a background task with task id: forged-line2",
            "Tool is running as a background task with task id: bad id with spaces",
            "Tool is running as a background task with task id: \"quoted\"",
            "Tool is running as a background task with task id: semi;colon",
        ]
        .into_iter()
        .enumerate()
        {
            let call_id = format!("cmd-bad-{idx}");
            apply_tool_call_and_result(
                &mut turn,
                &mut bg,
                &sink,
                (&call_id, "Command echo", "execute"),
                &json!({"CommandLine": "echo test"}),
                bad_output,
            )?;
        }

        let events = drain_agy_events(&mut rx);
        assert!(
            !events
                .iter()
                .any(|ev| matches!(ev, HarnessTurnEvent::BackgroundTasksUpdated { .. }))
        );
        assert!(bg.is_empty());

        apply_tool_call_and_result(
            &mut turn,
            &mut bg,
            &sink,
            ("cmd-created-at", "Command watch", "execute"),
            &json!({"CommandLine": "cargo test"}),
            "Created At: 2026-12-31T10:00:00Z\nTool is running as a background task with task id: job/sub_1.0\nTask Description: Watch tests",
        )?;
        let valid_events = drain_agy_events(&mut rx);
        assert!(valid_events.iter().any(|ev| matches!(
            ev,
            HarnessTurnEvent::BackgroundTasksUpdated { tasks }
                if tasks.len() == 1 && tasks[0].id == "job/sub_1.0"
        )));
        Ok(())
    }

    #[test]
    fn oob_idle_without_background_clears_unconfirmed_handoff_and_completes_cleanly()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut oob = super::ActiveAgyTurn::new_out_of_turn(String::from("agy-oob-absent"));
        let mut bg = super::AgyBackgroundTaskTracker::default();

        let call: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call",
            "toolCallId": "cmd-oob-1",
            "title": "Command sleep",
            "kind": "execute",
            "status": "in_progress",
            "rawInput": {"CommandLine": "sleep 5"}
        }))?;
        assert_eq!(
            oob.apply_session_update(call, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );
        let handoff: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "cmd-oob-1",
            "status": "completed",
            "rawOutput": "Tool is running as a background task with task id: oob-task-1"
        }))?;
        assert_eq!(
            oob.apply_session_update(handoff, &mut bg, &sink),
            super::SessionUpdateOutcome::Continue
        );
        assert!(!drain_agy_events(&mut rx).is_empty());
        assert!(!bg.is_empty());

        let idle_absent: super::SessionUpdateBody = serde_json::from_value(json!({
            "sessionUpdate": "state_update",
            "state": "idle"
        }))?;
        assert_eq!(
            oob.apply_session_update(idle_absent, &mut bg, &sink),
            super::SessionUpdateOutcome::CompleteOutOfTurn
        );
        assert!(bg.is_empty());
        assert_eq!(
            drain_agy_events(&mut rx),
            vec![HarnessTurnEvent::BackgroundTasksUpdated { tasks: Vec::new() }]
        );
        Ok(())
    }

    const AGY_BG_PERSIST_SCRIPT: &str = r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentInfo":{"version":"1.5.26"},"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-persist-1","configOptions":[]}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"text":"kick-oob"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-persist-1","update":{"sessionUpdate":"tool_call","toolCallId":"cmd-persist-1","title":"Command cargo test","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"cargo test --workspace"}}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-persist-1","update":{"sessionUpdate":"tool_call_update","toolCallId":"cmd-persist-1","status":"completed","rawOutput":"Tool is running as a background task with task id: bg-survive-1\nTask Description: Run workspace tests"}}}'
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-persist-1","update":{"sessionUpdate":"state_update","state":"idle","background":[{"taskId":"bg-survive-1"}]}}}'
      ;;
    *'"text":"check"'*)
      printf '%s\n' '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-persist-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Follow-up handled."}}}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn agy_session_actor_preserves_handoff_background_task_across_oob_to_prompt_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::HarnessTurnEvent;
        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{
            HarnessId, ImagePromptSupport, SessionStartSpec, SessionToolPolicy, TurnEventSink,
            TurnRequest,
        };
        use tokio::sync::mpsc;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-bg-persist-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = dir.join("fake-agy-bg-persist");
        write_executable_test_script(&script, AGY_BG_PERSIST_SCRIPT)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("gemini-test"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: SessionToolPolicy::default(),
        };
        let started = super::start_agy_session(
            spec,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-persist-kick"),
                prompt: String::from("kick-oob"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let mut saw_waiting = false;
        while let Some(ev) = rx.recv().await {
            if ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX)
                && ev.event == HarnessTurnEvent::TurnWaitingForBackground
            {
                saw_waiting = true;
                break;
            }
        }
        assert!(saw_waiting);

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-persist-next"),
                prompt: String::from("check"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let mut next_turn_events = Vec::new();
        while let Some(ev) = rx.recv().await {
            let done = ev.turn_id == "t-persist-next"
                && matches!(
                    ev.event,
                    HarnessTurnEvent::TurnCompleted { cancelled: false }
                );
            next_turn_events.push(ev);
            if done {
                break;
            }
        }
        assert!(next_turn_events.iter().any(|ev| {
            ev.turn_id == "t-persist-next"
                && matches!(
                    &ev.event,
                    HarnessTurnEvent::BackgroundTasksUpdated { tasks }
                        if tasks.len() == 1
                            && tasks[0].id == "bg-survive-1"
                            && tasks[0].command == "cargo test --workspace"
                )
        }));

        started.handle.close().await?;
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }

    #[test]
    fn confirmed_task_keeps_oob_turn_waiting_until_background_is_reported_empty()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut oob = super::ActiveAgyTurn::new_out_of_turn(String::from("agy-oob-confirmed"));
        let mut bg = super::AgyBackgroundTaskTracker::default();
        for (update, expected) in [
            (
                json!({"sessionUpdate": "state_update", "state": "running", "background": [{"id": "job-1"}]}),
                super::SessionUpdateOutcome::Continue,
            ),
            (
                json!({"sessionUpdate": "state_update", "state": "idle"}),
                super::SessionUpdateOutcome::EnteredWaitingViaStateUpdate,
            ),
            (
                json!({"sessionUpdate": "state_update", "state": "idle"}),
                super::SessionUpdateOutcome::Continue,
            ),
            (
                json!({"sessionUpdate": "state_update", "state": "idle", "background": []}),
                super::SessionUpdateOutcome::CompleteOutOfTurn,
            ),
        ] {
            assert_eq!(
                oob.apply_session_update(serde_json::from_value(update)?, &mut bg, &sink),
                expected
            );
        }
        let events = drain_agy_events(&mut rx);
        assert_eq!(events.len(), 3);
        assert!(matches!(
            &events[0],
            HarnessTurnEvent::BackgroundTasksUpdated { tasks }
                if tasks.len() == 1 && tasks[0].id == "job-1"
        ));
        assert_eq!(events[1], HarnessTurnEvent::TurnWaitingForBackground);
        assert_eq!(
            events[2],
            HarnessTurnEvent::BackgroundTasksUpdated { tasks: Vec::new() }
        );
        Ok(())
    }

    #[test]
    fn finished_command_inputs_are_evicted_and_open_ones_expire_with_their_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        use tokio::sync::mpsc;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = RecordingSink(tx);
        let mut turn = super::ActiveAgyTurn::new(String::from("agy-evict"), 21);
        let mut bg = super::AgyBackgroundTaskTracker::default();

        apply_tool_call_and_result(
            &mut turn,
            &mut bg,
            &sink,
            ("cmd-done", "Command deploy", "execute"),
            &json!({"CommandLine": "deploy --token synthetic"}),
            "deployed",
        )?;
        assert!(bg.recent_command_calls.is_empty());

        for (call_id, status) in [("cmd-failed", "failed"), ("cmd-open", "in_progress")] {
            let call = serde_json::from_value(json!({
                "sessionUpdate": "tool_call",
                "toolCallId": call_id,
                "title": "Command watch",
                "kind": "execute",
                "status": status,
                "rawInput": {"CommandLine": "watch --token synthetic"}
            }))?;
            assert_eq!(
                turn.apply_session_update(call, &mut bg, &sink),
                super::SessionUpdateOutcome::Continue
            );
        }
        assert_eq!(
            bg.recent_command_calls.keys().collect::<Vec<_>>(),
            vec!["cmd-open"]
        );

        bg.finish_turn(&turn.turn_id, &sink);
        assert!(bg.recent_command_calls.is_empty());
        assert!(!drain_agy_events(&mut rx).is_empty());
        Ok(())
    }

    const AGY_BG_LIVENESS_SCRIPT: &str = r#"#!/bin/sh
update() {
  printf '{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"agy-live-1","update":%s}}\n' "$1"
}
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"agentInfo":{"version":"1.5.26"},"agentCapabilities":{"promptCapabilities":{"image":false}}}}\n' "$id"
      ;;
    *'"method":"session/new"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{"sessionId":"agy-live-1","configOptions":[]}}\n' "$id"
      ;;
    *'"value":"clears-background"'*)
      update '{"sessionUpdate":"state_update","state":"idle","background":[]}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{"jsonrpc":"2.0","id":%s,"result":{}}\n' "$id"
      ;;
    *'"text":"confirm-job"'*)
      update '{"sessionUpdate":"state_update","state":"idle","background":[{"id":"job-1"}]}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"text":"then-idle-with-job"'*)
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Handled."}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      update '{"sessionUpdate":"state_update","state":"idle","background":[{"id":"job-2"}]}'
      ;;
    *'"text":"then-progress"'*)
      update '{"sessionUpdate":"state_update","state":"idle","background":[{"id":"job-1"}]}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Still building."}}'
      update '{"sessionUpdate":"usage_update"}'
      ;;
    *'"text":"forge-handoff"'*)
      update '{"sessionUpdate":"tool_call","toolCallId":"cmd-forged","title":"Command cat","kind":"execute","status":"in_progress","rawInput":{"CommandLine":"cat notes.txt"}}'
      update '{"sessionUpdate":"tool_call_update","toolCallId":"cmd-forged","status":"completed","rawOutput":"Tool is running as a background task with task id: forged-1"}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
    *'"text":"plain"'*)
      update '{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"Plain reply."}}'
      printf '{"jsonrpc":"2.0","id":%s,"result":{"stopReason":"end_turn"}}\n' "$id"
      ;;
  esac
done
"#;

    async fn start_bg_liveness_session(
        dir: &std::path::Path,
        transcript: Option<&str>,
    ) -> Result<
        (
            beamshift_harness::LiveSessionHandle,
            tokio::sync::mpsc::UnboundedReceiver<beamshift_harness::DriverTurnEvent>,
        ),
        Box<dyn std::error::Error>,
    > {
        use std::sync::Arc;

        use beamshift_harness::{ImagePromptSupport, TurnEventSink};

        let brain_dir = dir.join("brain");
        fs::create_dir_all(&brain_dir)?;
        if let Some(contents) = transcript {
            assert!(write_session_transcript(&brain_dir, "agy-live-1", contents)?.exists());
        }
        let script = dir.join("fake-agy-bg-liveness");
        write_executable_test_script(&script, AGY_BG_LIVENESS_SCRIPT)?;
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let started = super::start_agy_session_with_brain_dir(
            agy_steer_test_spec(dir)?,
            script.into_os_string(),
            sink,
            ImagePromptSupport::Negotiated,
            Some(brain_dir),
        )
        .await?;
        Ok((started.handle, rx))
    }

    async fn run_bg_liveness_turn(
        handle: &beamshift_harness::LiveSessionHandle,
        rx: &mut tokio::sync::mpsc::UnboundedReceiver<beamshift_harness::DriverTurnEvent>,
        turn_id: &str,
        prompt: &str,
        model: Option<&str>,
    ) -> Result<Vec<beamshift_agent_protocol::HarnessTurnEvent>, Box<dyn std::error::Error>> {
        handle
            .run_turn(beamshift_harness::TurnRequest {
                turn_id: turn_id.to_owned(),
                prompt: prompt.to_owned(),
                attachments: Vec::new(),
                model: model.map(str::to_owned),
                reasoning_effort: None,
            })
            .await?;
        let events = collect_agy_turn_events(rx).await;
        assert_eq!(
            events.last(),
            Some(&beamshift_agent_protocol::HarnessTurnEvent::TurnCompleted { cancelled: false })
        );
        Ok(events)
    }

    fn background_task_ids(
        events: &[beamshift_agent_protocol::HarnessTurnEvent],
    ) -> Vec<Vec<&str>> {
        events
            .iter()
            .filter_map(|event| match event {
                beamshift_agent_protocol::HarnessTurnEvent::BackgroundTasksUpdated { tasks } => {
                    Some(tasks.iter().map(|task| task.id.as_str()).collect())
                }
                _ => None,
            })
            .collect()
    }

    #[tokio::test]
    async fn between_turn_state_updates_clear_finished_tasks_and_open_waiting_oob_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-between-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let (handle, mut rx) = start_bg_liveness_session(&dir, None).await?;

        let first = run_bg_liveness_turn(&handle, &mut rx, "t-1", "confirm-job", None).await?;
        assert_eq!(background_task_ids(&first), vec![vec!["job-1"]]);

        let second = run_bg_liveness_turn(
            &handle,
            &mut rx,
            "t-2",
            "then-idle-with-job",
            Some("clears-background"),
        )
        .await?;
        assert!(background_task_ids(&second).is_empty());

        let updated = rx.recv().await.ok_or("missing between-turn task update")?;
        let waiting = rx
            .recv()
            .await
            .ok_or("missing between-turn waiting event")?;
        assert!(updated.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX));
        assert_eq!(updated.turn_id, waiting.turn_id);
        assert_eq!(
            background_task_ids(std::slice::from_ref(&updated.event)),
            vec![vec!["job-2"]]
        );
        assert_eq!(waiting.event, HarnessTurnEvent::TurnWaitingForBackground);

        handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn transcript_completion_waits_while_confirmed_tasks_remain()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_agent_protocol::HarnessTurnEvent;

        let dir = std::env::temp_dir().join(format!("beamshift-agy-tr-wait-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let (handle, mut rx) = start_bg_liveness_session(
            &dir,
            Some("{\"type\":\"PLANNER_RESPONSE\",\"tool_calls\":[]}\n"),
        )
        .await?;

        let first = run_bg_liveness_turn(&handle, &mut rx, "t-1", "then-progress", None).await?;
        assert_eq!(background_task_ids(&first), vec![vec!["job-1"]]);

        let mut settled = None;
        while let Some(ev) = rx.recv().await {
            assert!(ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX));
            if matches!(
                ev.event,
                HarnessTurnEvent::TurnWaitingForBackground | HarnessTurnEvent::TurnCompleted { .. }
            ) {
                settled = Some(ev.event);
                break;
            }
        }
        assert_eq!(settled, Some(HarnessTurnEvent::TurnWaitingForBackground));

        handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn forged_stdout_handoff_expires_with_its_prompt_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("beamshift-agy-forged-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let (handle, mut rx) = start_bg_liveness_session(&dir, None).await?;

        let first = run_bg_liveness_turn(&handle, &mut rx, "t-1", "forge-handoff", None).await?;
        assert_eq!(
            background_task_ids(&first),
            vec![vec!["forged-1"], Vec::new()]
        );
        let second = run_bg_liveness_turn(&handle, &mut rx, "t-2", "plain", None).await?;
        assert!(background_task_ids(&second).is_empty());

        handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn discover_agy_sets_force_file_token_storage_env()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir =
            std::env::temp_dir().join(format!("beamshift-agy-discover-env-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = dir.join("fake-agy.sh");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
if [ "${AGY_CLI_FORCE_FILE_TOKEN_STORAGE:-}" != "1" ]; then
    exit 42
fi
while IFS= read -r line; do
    case "$line" in
        *'"method":"initialize"'*)
            printf '{"jsonrpc":"2.0","id":1,"result":{"agentInfo":{"version":"1.5.26"},"agentCapabilities":{}}}\n'
            ;;
        *'"method":"session/new"'*)
            printf '{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s-1","configOptions":[{"id":"model","currentValue":"gemini-2.5-pro","options":[{"value":"gemini-2.5-pro","name":"Gemini 2.5 Pro"}]}]}}\n'
            ;;
    esac
done
"#,
        )?;

        let result = super::discover_agy(script.into_os_string()).await;
        drop(fs::remove_dir_all(&dir));
        let discovery = result?;
        assert_eq!(discovery.models.len(), 1);
        assert_eq!(discovery.models[0].id, "gemini-2.5-pro");
        Ok(())
    }

    fn write_fake_agy_notice_script(
        script: &Path,
        transcript_path: &Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let script_body = format!(
            r#"#!/bin/sh
TX="{tx}"
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"agentInfo":{{"version":"1.6.2"}},"agentCapabilities":{{"loadSession":true}}}}}}\n' "$id"
      ;;
    *'"method":"session/resume"'*|*'"method":"session/load"'*|*'"method":"session/new"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"sessionId":"sess-notice-live","configOptions":[]}}}}\n' "$id"
      ;;
    *'"method":"session/set_config_option"'*)
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{}}}}\n' "$id"
      ;;
    *'"method":"session/prompt"'*)
      printf '%s\n' '{{"step_index":5,"source":"SYSTEM_SDK","type":"SYSTEM_MESSAGE","status":"DONE","content":"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\n\n<SYSTEM_MESSAGE>\nThe following system message was injected by a PreInvocation hook:\nHost memory is 92% used (115.6 of 125.7 GiB), shared by every VM on this host. This VM holds 40.0 GiB of it.\n</SYSTEM_MESSAGE>"}}' >> "$TX"
      printf '%s\n' '{{"jsonrpc":"2.0","method":"session/update","params":{{"sessionId":"sess-notice-live","update":{{"sessionUpdate":"agent_message_chunk","content":{{"type":"text","text":"Checking background processes."}}}}}}}}'
      printf '{{"jsonrpc":"2.0","id":%s,"result":{{"stopReason":"end_turn"}}}}\n' "$id"
      ;;
  esac
done
"#,
            tx = transcript_path.display()
        );
        write_executable_test_script(script, &script_body)?;
        Ok(())
    }

    #[tokio::test]
    async fn live_agy_turn_captures_new_transcript_system_notice_and_skips_history()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_agent_protocol::{HarnessTurnEvent, SystemNoticeCategoryWire};
        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{SessionStartSpec, TurnEventSink, TurnRequest};
        use tokio::sync::mpsc;

        let dir =
            std::env::temp_dir().join(format!("beamshift-agy-live-notice-{}", Uuid::new_v4()));
        let brain_dir = dir.join("brain");
        let logs_dir = brain_dir
            .join("sess-notice-live")
            .join(".system_generated/logs");
        fs::create_dir_all(&logs_dir)?;

        let historical = "{\"step_index\":4,\"source\":\"SYSTEM_SDK\",\"type\":\"SYSTEM_MESSAGE\",\"status\":\"DONE\",\"content\":\"The following is a <SYSTEM_MESSAGE> not actually sent by the user.\\n\\n<SYSTEM_MESSAGE>\\nThe following system message was injected by a PreInvocation hook:\\nOver the last 5 minutes, processes in this VM have kept 8.0 cores busy. Look inside the VM.\\n</SYSTEM_MESSAGE>\"}\n";
        let full_path = logs_dir.join("transcript_full.jsonl");
        fs::write(&full_path, historical)?;

        let script = dir.join("fake-agy-notice.sh");
        write_fake_agy_notice_script(&script, &full_path)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: Some(String::from("sess-notice-live")),
            fork_on_resume: false,
            model: String::from("gemini-2.5-pro"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        };
        let started = super::start_agy_session_with_brain_dir(
            spec,
            script.into_os_string(),
            sink,
            beamshift_harness::ImagePromptSupport::Unsupported,
            Some(brain_dir),
        )
        .await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("turn-live-notice"),
                prompt: String::from("Continue work"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            let done = matches!(ev.event, HarnessTurnEvent::TurnCompleted { .. });
            events.push(ev.event);
            if done {
                break;
            }
        }

        let notices: Vec<_> = events
            .iter()
            .filter(|ev| matches!(ev, HarnessTurnEvent::SystemNotice { .. }))
            .collect();
        assert_eq!(
            notices,
            vec![&HarnessTurnEvent::SystemNotice {
                category: SystemNoticeCategoryWire::VmMemory,
                source: String::from("PreInvocation hook"),
                content: String::from(
                    "Host memory is 92% used (115.6 of 125.7 GiB), shared by every VM on this host. This VM holds 40.0 GiB of it."
                ),
            }]
        );
        assert_eq!(
            events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
        );

        started.handle.close().await?;
        drop(fs::remove_dir_all(&dir));
        Ok(())
    }
}
