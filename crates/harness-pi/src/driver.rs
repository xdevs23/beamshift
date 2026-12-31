// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::PathBuf;
use std::sync::Arc;

use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel, SlashCommandDescriptor};
#[cfg(feature = "terminal-session-import")]
use beamshift_harness::TerminalSessionStore;
use beamshift_harness::{
    BEAMSHIFT_MCP_SERVER_NAME, BoxFuture, CancelSessionPolicy, ChildProcess, CompactSupport,
    DriverError, DriverTurnEvent, ForkSupport, HarnessAuthCheckTarget, HarnessAuthSpec,
    HarnessAuthStatus, HarnessCapabilities, HarnessDescriptor, HarnessDiscovery, HarnessDriver,
    HarnessEntrypoint, HarnessManifest, HarnessModel, HarnessModelAlias, ImagePromptSupport,
    LiveSessionHandle, PreparedTurnAttachments, READ_ONLY_BEAMSHIFT_MCP_TOOLS, SessionCommand,
    SessionStartSpec, SlashCommandRequest, StartedSession, SteerTurnRequest, TurnEventSink,
    TurnRequest, apply_beamshift_mcp_config_env, classify_system_notice, compose_turn_text,
    finalize_model_aliases, format_slash_command_prompt, is_standalone_vm_resource_report,
    is_vm_resource_notice, normalize_slash_commands, normalize_wire_model_id,
    pick_preferred_effort, prepare_turn_attachments, record_model_alias, reply_oneshot,
    resolve_harness_program, validate_advertised_command,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::{mpsc, oneshot};
use tracing::{debug, warn};

use crate::auth::{PI_AUTH_SPEC, check_pi_auth, pi_login_args_for};
#[cfg(feature = "terminal-session-import")]
use crate::terminal_sessions::PI_TERMINAL_SESSION_STORE;

const PI_ENTRYPOINTS: &[HarnessEntrypoint] = &[HarnessEntrypoint {
    id: "pi",
    label: "Pi",
    flag: "--entrypoint pi",
    package_name: None,
}];

pub const PI_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    id: "pi",
    display_name: "Pi",
    short_label: "PI",
    vendor: None,
    package_name: "pi-coding-agent",
    binary_name: "pi",
    mcp_config_env_var: None,
    mcp_schema_path_prefix: None,
    terminal_entrypoints: PI_ENTRYPOINTS,
    accent_css_var: "--live",
    sort_order: 10,
    capabilities: HarnessCapabilities {
        fork: ForkSupport::Entry {
            session_dir_copy: true,
        },
        compact: CompactSupport::InPlace {
            accepts_instructions: true,
        },
        native_session_resume: true,
        image_prompt_support: ImagePromptSupport::Always,
        loads_guest_vm_prompt_natively: false,
        supports_mid_turn_steer: true,
        cancel_session_policy: CancelSessionPolicy::KeepSession,
    },
};

const PI_THINKING_LEVELS: &[(&str, ReasoningEffortLevel)] = &[
    ("off", ReasoningEffortLevel::None),
    ("minimal", ReasoningEffortLevel::Minimal),
    ("low", ReasoningEffortLevel::Low),
    ("medium", ReasoningEffortLevel::Medium),
    ("high", ReasoningEffortLevel::High),
    ("xhigh", ReasoningEffortLevel::XHigh),
    ("max", ReasoningEffortLevel::Maximum),
];

#[derive(Debug, Clone, Copy)]
pub struct PiDriver;

impl PiDriver {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl HarnessDriver for PiDriver {
    fn descriptor(&self) -> &'static HarnessDescriptor {
        &PI_DESCRIPTOR
    }

    fn auth_spec(&self) -> Option<HarnessAuthSpec> {
        Some(PI_AUTH_SPEC)
    }

    fn canonical_model_slug(&self, wire_model_id: &str) -> beamshift_harness::CanonicalModelSlug {
        let lowered = beamshift_harness::normalize_wire_model_id(wire_model_id);
        if lowered.starts_with('~') {
            return beamshift_harness::CanonicalModelSlug::new(lowered);
        }
        let leaf = beamshift_harness::strip_provider_prefix(&lowered);
        let without_effort = beamshift_harness::strip_colon_effort_suffix(leaf);
        let without_ctx = beamshift_harness::strip_context_window_suffix(without_effort);
        let normalized = beamshift_harness::normalize_claude_slug_version(without_ctx);
        let without_date = beamshift_harness::strip_claude_date_suffix(&normalized);
        beamshift_harness::CanonicalModelSlug::new(without_date)
    }

    fn login_args_for(&self, provider: Option<&str>) -> Option<Vec<String>> {
        pi_login_args_for(provider)
    }

    fn check_auth_with_command<'a>(
        &'a self,
        program: &'a OsStr,
        prefix_args: &'a [OsString],
        target: HarnessAuthCheckTarget<'a>,
    ) -> BoxFuture<'a, HarnessAuthStatus> {
        Box::pin(check_pi_auth(program, prefix_args, target))
    }

    fn discover(
        &self,
        manifest: &HarnessManifest,
    ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
        let program = resolve_harness_program(self.descriptor(), manifest);
        Box::pin(discover_pi(program))
    }

    fn start_session(
        &self,
        spec: SessionStartSpec,
        manifest: &HarnessManifest,
        events: Arc<dyn TurnEventSink>,
    ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
        let program = resolve_harness_program(self.descriptor(), manifest);
        let allow_inline_images = matches!(
            self.descriptor().capabilities.image_prompt_support,
            ImagePromptSupport::Always
        );
        Box::pin(start_pi_session(spec, program, events, allow_inline_images))
    }

    #[cfg(feature = "terminal-session-import")]
    fn terminal_session_store(&self) -> Option<&dyn TerminalSessionStore> {
        Some(&PI_TERMINAL_SESSION_STORE)
    }
}

#[derive(Serialize)]
struct SimpleRpcCommand {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct SetModelCommand {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    provider: String,
    model_id: String,
}

#[derive(Serialize)]
struct SetThinkingCommand {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    level: &'static str,
}

#[derive(Serialize)]
struct PromptCommand {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    message: String,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    images: Vec<PiImageContent>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PiImageContent {
    #[serde(rename = "type")]
    kind: &'static str,
    data: String,
    mime_type: String,
}

fn build_message_command(
    kind: &'static str,
    id: String,
    prompt: &str,
    prepared: PreparedTurnAttachments,
) -> PromptCommand {
    let message = compose_turn_text(prompt, &prepared);
    let images = prepared
        .images
        .into_iter()
        .map(|img| PiImageContent {
            kind: "image",
            data: img.data_base64,
            mime_type: img.media_type,
        })
        .collect();
    PromptCommand {
        id,
        kind,
        message,
        images,
    }
}

fn build_prompt_command(
    id: String,
    prompt: &str,
    prepared: PreparedTurnAttachments,
) -> PromptCommand {
    build_message_command("prompt", id, prompt, prepared)
}

fn build_steer_command(
    id: String,
    prompt: &str,
    prepared: PreparedTurnAttachments,
) -> PromptCommand {
    build_message_command("steer", id, prompt, prepared)
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ForkCommand {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    entry_id: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct CompactCommand {
    id: String,
    #[serde(rename = "type")]
    kind: &'static str,
    #[serde(skip_serializing_if = "Option::is_none")]
    custom_instructions: Option<String>,
}

#[derive(Serialize)]
struct ExtensionUiCancelResponse {
    #[serde(rename = "type")]
    kind: &'static str,
    id: String,
    cancelled: bool,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiIncoming {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    success: Option<bool>,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    data: Option<Value>,
    #[serde(default)]
    method: Option<String>,
    #[serde(default)]
    message: Option<Value>,
    #[serde(default)]
    notify_type: Option<String>,
    #[serde(default)]
    assistant_message_event: Option<PiAssistantEvent>,
    #[serde(default)]
    tool_call_id: Option<String>,
    #[serde(default)]
    tool_name: Option<String>,
    #[serde(default)]
    args: Option<Value>,
    #[serde(default)]
    result: Option<Value>,
    #[serde(default)]
    is_error: Option<bool>,
    #[serde(default)]
    aborted: Option<bool>,
    #[serde(default)]
    reason: Option<String>,
    #[serde(default)]
    error_message: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiAssistantEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    content_index: Option<usize>,
    #[serde(default)]
    delta: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    tool_call: Option<PiToolCallPayload>,
    #[serde(default)]
    partial: Option<PiPartialMessage>,
}

#[derive(Deserialize)]
struct PiPartialMessage {
    #[serde(default)]
    content: Vec<PiPartialBlock>,
    #[serde(default)]
    provider: Option<String>,
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct PiPartialBlock {
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
}

#[derive(Deserialize)]
struct PiToolCallPayload {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    arguments: Option<Value>,
}

#[derive(Deserialize)]
struct PiAvailableModelsData {
    #[serde(default)]
    models: Vec<PiModelEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiModelEntry {
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    provider: String,
    #[serde(default)]
    reasoning: bool,
    #[serde(default)]
    context_window: u64,
    #[serde(default)]
    thinking_level_map: Option<BTreeMap<String, Option<String>>>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiStateModel {
    #[serde(default)]
    id: String,
    #[serde(default)]
    provider: String,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum PiReportedModel {
    Object(PiStateModel),
    Id(String),
}

impl PiReportedModel {
    fn provider_and_id(&self) -> (Option<&str>, Option<&str>) {
        match self {
            Self::Object(model) => (
                non_empty_trimmed(&model.provider),
                non_empty_trimmed(&model.id),
            ),
            Self::Id(id) => (None, non_empty_trimmed(id)),
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiStateData {
    #[serde(default)]
    session_id: String,
    #[serde(default)]
    model: Option<PiReportedModel>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiForkOrCloneData {
    #[serde(default)]
    session_id: Option<String>,
}

#[derive(Deserialize)]
struct PiCompactData {
    #[serde(default)]
    summary: String,
}

#[derive(Deserialize)]
struct PiPromptResponseData {
    #[serde(default)]
    disposition: Option<String>,
}

#[derive(Deserialize)]
struct PiCommandsData {
    #[serde(default)]
    commands: Vec<PiCommandEntry>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiCommandEntry {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    argument_hint: Option<String>,
}

struct PiRpcIdAllocator {
    next: u64,
}

impl PiRpcIdAllocator {
    const fn new() -> Self {
        Self { next: 1 }
    }

    fn next(&mut self, prefix: &'static str) -> String {
        let id = self.next;
        self.next += 1;
        format!("{prefix}-{id}")
    }
}

fn parse_pi_commands(data: Option<Value>) -> Result<Vec<SlashCommandDescriptor>, DriverError> {
    let parsed: PiCommandsData = match data {
        Some(value) => {
            serde_json::from_value(value).map_err(|source| DriverError::Deserialize { source })?
        }
        None => PiCommandsData {
            commands: Vec::new(),
        },
    };
    Ok(normalize_slash_commands(
        parsed
            .commands
            .into_iter()
            .map(|entry| SlashCommandDescriptor {
                name: entry.name,
                description: entry.description,
                argument_hint: entry.argument_hint,
            }),
        PI_DESCRIPTOR.capabilities.compact,
    ))
}

async fn query_pi_commands(
    child: &mut ChildProcess,
    rpc_ids: &mut PiRpcIdAllocator,
) -> Result<Vec<SlashCommandDescriptor>, DriverError> {
    let request_id = rpc_ids.next("commands");
    let request = SimpleRpcCommand {
        id: request_id.clone(),
        kind: "get_commands",
    };
    child.send_json(&request)?;
    let data = wait_pi_response(child, &request_id).await?;
    parse_pi_commands(data)
}

const fn pi_thinking_level(level: ReasoningEffortLevel) -> &'static str {
    match level {
        ReasoningEffortLevel::None | ReasoningEffortLevel::Unknown => "off",
        ReasoningEffortLevel::Minimal => "minimal",
        ReasoningEffortLevel::Low => "low",
        ReasoningEffortLevel::Medium => "medium",
        ReasoningEffortLevel::High => "high",
        ReasoningEffortLevel::XHigh => "xhigh",
        ReasoningEffortLevel::Maximum => "max",
    }
}

fn format_context_window(context_window: u64) -> Option<String> {
    if context_window == 0 {
        return None;
    }
    if context_window >= 1_000_000 {
        if context_window.is_multiple_of(1_048_576) {
            return Some(format!("{}M", context_window / 1_048_576));
        }
        if context_window.is_multiple_of(1_000_000) {
            return Some(format!("{}M", context_window / 1_000_000));
        }
        let tenths = (context_window + 50_000) / 100_000;
        if tenths.is_multiple_of(10) {
            return Some(format!("{}M", tenths / 10));
        }
        return Some(format!("{}.{}M", tenths / 10, tenths % 10));
    }
    if context_window >= 1_000 {
        if context_window.is_multiple_of(1_024) {
            return Some(format!("{}K", context_window / 1_024));
        }
        return Some(format!("{}K", (context_window + 500) / 1_000));
    }
    Some(context_window.to_string())
}

fn derive_pi_efforts(entry: &PiModelEntry) -> (Vec<ReasoningEffortLevel>, ReasoningEffortLevel) {
    if !entry.reasoning {
        return (vec![ReasoningEffortLevel::None], ReasoningEffortLevel::None);
    }
    let mut supported = Vec::with_capacity(PI_THINKING_LEVELS.len());
    for &(key, level) in PI_THINKING_LEVELS {
        let excluded = entry
            .thinking_level_map
            .as_ref()
            .and_then(|map| map.get(key))
            .is_some_and(Option::is_none);
        if !excluded {
            supported.push(level);
        }
    }
    if supported.is_empty() {
        supported.push(ReasoningEffortLevel::None);
    }
    let default_effort = pick_preferred_effort(&supported, None);
    (supported, default_effort)
}

fn cancel_interactive_pi_ui_request<'a>(
    child: &ChildProcess,
    incoming: &'a PiIncoming,
) -> Option<&'a str> {
    let method = incoming.method.as_deref()?;
    if !matches!(method, "select" | "confirm" | "input" | "editor") {
        return None;
    }
    if let Some(req_id) = incoming.id.clone() {
        let reply = ExtensionUiCancelResponse {
            kind: "extension_ui_response",
            id: req_id,
            cancelled: true,
        };
        if let Err(err) = child.send_json(&reply) {
            warn!(error = %err, "failed to cancel interactive pi extension_ui_request");
        }
    }
    Some(method)
}

async fn wait_pi_response(
    child: &mut ChildProcess,
    request_id: &str,
) -> Result<Option<Value>, DriverError> {
    loop {
        let Some(line_result) = child.recv_line().await else {
            return Err(DriverError::Protocol {
                message: format!("pi closed stdout while waiting for response {request_id}"),
            });
        };
        let line = line_result?;
        if line.trim().is_empty() {
            continue;
        }
        let incoming: PiIncoming =
            serde_json::from_str(&line).map_err(|source| DriverError::Deserialize { source })?;
        if incoming.kind == "extension_ui_request" {
            if let Some(method) = cancel_interactive_pi_ui_request(child, &incoming) {
                debug!(
                    method,
                    request_id,
                    "auto-cancelled interactive pi extension UI request while awaiting response"
                );
            }
            continue;
        }
        if incoming.kind == "response" && incoming.id.as_deref() == Some(request_id) {
            if incoming.success == Some(false) {
                let message = incoming
                    .error
                    .unwrap_or_else(|| format!("pi command {request_id} failed"));
                return Err(DriverError::Protocol { message });
            }
            return Ok(incoming.data);
        }
    }
}

fn is_pi_rolling_alias(provider: Option<&str>, model_id: &str) -> bool {
    let lowered_id = normalize_wire_model_id(model_id);
    provider.is_some_and(|raw| raw.trim().starts_with('~'))
        || lowered_id.starts_with('~')
        || matches!(lowered_id.as_str(), "latest" | "default" | "auto")
        || lowered_id.ends_with("-latest")
        || lowered_id.ends_with(":latest")
        || lowered_id.ends_with("/latest")
}

fn parse_pi_discovered_models(
    entries: Vec<PiModelEntry>,
) -> (Vec<HarnessModel>, Vec<HarnessModelAlias>) {
    let mut aliases = BTreeMap::new();
    let models = entries
        .into_iter()
        .map(|entry| {
            let (supported_efforts, default_effort) = derive_pi_efforts(&entry);
            let provider = non_empty_trimmed(&entry.provider).map(str::to_owned);
            let trimmed_id = non_empty_trimmed(&entry.id);
            let full_id = match provider.as_deref() {
                Some(provider) => format!("{provider}/{}", entry.id),
                None => entry.id.clone(),
            };
            if let (Some(provider_ref), Some(concrete_id)) = (provider.as_deref(), trimmed_id)
                && !is_pi_rolling_alias(Some(provider_ref), concrete_id)
            {
                record_model_alias(&mut aliases, &full_id, concrete_id);
            }
            let name = if entry.name.is_empty() {
                entry.id
            } else {
                entry.name
            };
            let context = format_context_window(entry.context_window);
            HarnessModel {
                id: full_id,
                name,
                provider,
                context,
                default_effort,
                supported_efforts,
            }
        })
        .collect();
    (models, finalize_model_aliases(aliases))
}

fn collect_pi_runtime_aliases(
    requested_model: &str,
    provider: Option<&str>,
    model_id: Option<&str>,
) -> Vec<HarnessModelAlias> {
    let Some(concrete_id) = model_id.and_then(non_empty_trimmed) else {
        return Vec::new();
    };
    let provider = provider.and_then(non_empty_trimmed);
    if is_pi_rolling_alias(provider, concrete_id) {
        return Vec::new();
    }
    let concrete_wire = match provider {
        Some(provider) => format!("{provider}/{concrete_id}"),
        None => concrete_id.to_owned(),
    };
    let mut aliases = BTreeMap::new();
    if let Some(requested) = non_empty_trimmed(requested_model) {
        record_model_alias(&mut aliases, requested, &concrete_wire);
    }
    if provider.is_some() {
        record_model_alias(&mut aliases, &concrete_wire, concrete_id);
    }
    finalize_model_aliases(aliases)
}

fn non_empty_trimmed(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

async fn discover_pi(program: OsString) -> Result<HarnessDiscovery, DriverError> {
    let mut command = Command::new(program);
    let configured = command.args([
        "--mode",
        "rpc",
        "--no-session",
        "--no-tools",
        "--no-skills",
        "--no-prompt-templates",
        "--no-themes",
        "--no-mcp",
    ]);
    let mut child = ChildProcess::spawn(PI_DESCRIPTOR.binary_name, configured, PI_DESCRIPTOR.id)?;
    let mut rpc_ids = PiRpcIdAllocator::new();

    let req_id = rpc_ids.next("discover");
    let request = SimpleRpcCommand {
        id: req_id.clone(),
        kind: "get_available_models",
    };
    if let Err(err) = child.send_json(&request) {
        child.terminate().await;
        return Err(err);
    }

    let response = wait_pi_response(&mut child, &req_id).await;
    let data = match response {
        Ok(data) => data,
        Err(err) => {
            child.terminate().await;
            return Err(err);
        }
    };
    let commands = match query_pi_commands(&mut child, &mut rpc_ids).await {
        Ok(commands) => Some(commands),
        Err(err) => {
            warn!(
                error = %err,
                "pi get_commands failed during discovery; preserving cached catalog commands"
            );
            None
        }
    };
    child.terminate().await;

    let parsed: PiAvailableModelsData = match data {
        Some(value) => {
            serde_json::from_value(value).map_err(|source| DriverError::Deserialize { source })?
        }
        None => PiAvailableModelsData { models: Vec::new() },
    };

    let (models, model_aliases) = parse_pi_discovered_models(parsed.models);
    Ok(HarnessDiscovery {
        models,
        commands,
        model_aliases,
    })
}

const PI_EXCLUDED_QUESTION_TOOLS: &str = "ask_question,ask_user_question,AskUserQuestion,question";

fn build_pi_read_only_tools_arg() -> String {
    let mut tools = vec![
        String::from("read"),
        String::from("grep"),
        String::from("find"),
        String::from("ls"),
    ];
    for tool in READ_ONLY_BEAMSHIFT_MCP_TOOLS {
        tools.push(format!("mcp__{BEAMSHIFT_MCP_SERVER_NAME}__{tool}"));
    }
    tools.join(",")
}

fn build_pi_session_args(spec: &SessionStartSpec) -> Vec<String> {
    let approval_flag = if spec.tool_policy.read_only && !spec.tool_policy.disable_tools {
        "--no-approve"
    } else {
        "--approve"
    };
    let mut args = vec![
        "--mode".to_owned(),
        "rpc".to_owned(),
        approval_flag.to_owned(),
        "--no-skills".to_owned(),
        "--no-prompt-templates".to_owned(),
        "--no-themes".to_owned(),
    ];
    if !spec.session_dir.is_empty() {
        args.push("--session-dir".to_owned());
        args.push(spec.session_dir.clone());
    } else if spec.tool_policy.read_only {
        args.push("--no-session".to_owned());
    }
    if !spec.model.is_empty() {
        args.push("--model".to_owned());
        args.push(spec.model.clone());
    }
    args.push("--thinking".to_owned());
    args.push(pi_thinking_level(spec.reasoning_effort).to_owned());
    if let Some(resume_id) = &spec.resume_session_id {
        args.push("--session".to_owned());
        args.push(resume_id.clone());
    }
    if spec.tool_policy.disable_tools {
        args.extend([
            "--no-tools".to_owned(),
            "--no-extensions".to_owned(),
            "--no-mcp".to_owned(),
        ]);
    } else if spec.tool_policy.read_only {
        args.extend([
            "--tools".to_owned(),
            build_pi_read_only_tools_arg(),
            "--exclude-tools".to_owned(),
            PI_EXCLUDED_QUESTION_TOOLS.to_owned(),
            "--no-extensions".to_owned(),
            "-e".to_owned(),
            "builtin:mcp".to_owned(),
        ]);
    } else {
        args.extend([
            "--exclude-tools".to_owned(),
            PI_EXCLUDED_QUESTION_TOOLS.to_owned(),
        ]);
    }
    let mut prompt_parts = Vec::new();
    if let Some(append) = &spec.system_prompt_append
        && !append.trim().is_empty()
    {
        prompt_parts.push(append.trim().to_owned());
    }
    if spec.tool_policy.disable_tools {
        prompt_parts.push("Do not call any tools or run commands.".to_owned());
    }
    if spec.tool_policy.disable_subagents {
        prompt_parts.push(
            "Do not use native harness subagent, swarm, or workflow tools or extensions (such as `subagent`, `run_workflow`, or `swarm`). When delegating work to subagents, use only the Beamshift MCP `subagent_*` tools if they are available in your session."
                .to_owned(),
        );
    }
    if !prompt_parts.is_empty() {
        args.push("--append-system-prompt".to_owned());
        args.push(prompt_parts.join("\n\n"));
    }
    args
}

async fn query_pi_initial_state(
    child: &mut ChildProcess,
    rpc_ids: &mut PiRpcIdAllocator,
) -> Result<PiStateData, DriverError> {
    let state_id = rpc_ids.next("state");
    let state_req = SimpleRpcCommand {
        id: state_id.clone(),
        kind: "get_state",
    };
    if let Err(err) = child.send_json(&state_req) {
        child.terminate().await;
        return Err(err);
    }
    let state_data = match wait_pi_response(child, &state_id).await {
        Ok(data) => data,
        Err(err) => {
            child.terminate().await;
            return Err(err);
        }
    };
    match state_data {
        Some(value) => {
            serde_json::from_value(value).map_err(|source| DriverError::Deserialize { source })
        }
        None => Ok(PiStateData {
            session_id: String::new(),
            model: None,
        }),
    }
}

async fn start_pi_session(
    spec: SessionStartSpec,
    program: OsString,
    events: Arc<dyn TurnEventSink>,
    allow_inline_images: bool,
) -> Result<StartedSession, DriverError> {
    let attachments_root = spec.attachments_root_path().to_path_buf();
    let mut command = Command::new(program);
    let args = build_pi_session_args(&spec);
    let configured = command.args(args).current_dir(&spec.cwd);
    let beamshift_mcp = spec.effective_beamshift_mcp_config_path()?;
    let configured = apply_beamshift_mcp_config_env(configured, beamshift_mcp)?;
    let mut child = ChildProcess::spawn(PI_DESCRIPTOR.binary_name, configured, PI_DESCRIPTOR.id)?;
    let mut rpc_ids = PiRpcIdAllocator::new();
    let parsed_state = query_pi_initial_state(&mut child, &mut rpc_ids).await?;
    if let Some(reported) = parsed_state.model.as_ref() {
        let (provider, model_id) = reported.provider_and_id();
        let startup_aliases = collect_pi_runtime_aliases(&spec.model, provider, model_id);
        if !startup_aliases.is_empty() {
            events.record_model_aliases(startup_aliases);
        }
    }
    let should_fork = spec.fork_on_resume && spec.resume_session_id.is_some();
    let mut session_id = if !parsed_state.session_id.is_empty() {
        parsed_state.session_id
    } else if let Some(resume_id) = spec.resume_session_id {
        resume_id
    } else {
        child.terminate().await;
        return Err(DriverError::Protocol {
            message: "pi get_state response did not contain sessionId".to_owned(),
        });
    };

    if should_fork {
        match fork_or_clone_pi_session(&mut child, &mut rpc_ids, None).await {
            Ok(Some(cloned_id)) if cloned_id != session_id => session_id = cloned_id,
            Ok(_) => {
                child.terminate().await;
                return Err(DriverError::Protocol {
                    message: "pi clone did not produce a new session id for fork_on_resume"
                        .to_owned(),
                });
            }
            Err(err) => {
                child.terminate().await;
                return Err(err);
            }
        }
    }

    let commands = if spec.tool_policy.disable_tools {
        normalize_slash_commands(Vec::new(), PI_DESCRIPTOR.capabilities.compact)
    } else {
        match query_pi_commands(&mut child, &mut rpc_ids).await {
            Ok(commands) => commands,
            Err(err) => {
                warn!(
                    error = %err,
                    "pi get_commands failed during session startup; defaulting to built-in commands"
                );
                normalize_slash_commands(Vec::new(), PI_DESCRIPTOR.capabilities.compact)
            }
        }
    };

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let actor = PiSessionActor {
        child,
        events,
        harness: spec.harness,
        attachments_root,
        session_id: session_id.clone(),
        known_commands: commands.clone(),
        allow_inline_images,
        current_model: spec.model,
        current_effort: spec.reasoning_effort,
        rpc_ids,
        active_turn: None,
        orphaned_steers: Vec::new(),
        last_reported_model_alias: None,
    };
    let task = tokio::spawn(actor.run(cmd_rx));
    Ok(StartedSession {
        session_id,
        commands,
        handle: LiveSessionHandle::new(cmd_tx, task),
    })
}

async fn fork_or_clone_pi_session(
    child: &mut ChildProcess,
    rpc_ids: &mut PiRpcIdAllocator,
    target_entry_id: Option<String>,
) -> Result<Option<String>, DriverError> {
    let req_id = rpc_ids.next("fork");
    if let Some(entry_id) = target_entry_id {
        let cmd = ForkCommand {
            id: req_id.clone(),
            kind: "fork",
            entry_id,
        };
        child.send_json(&cmd)?;
    } else {
        let cmd = SimpleRpcCommand {
            id: req_id.clone(),
            kind: "clone",
        };
        child.send_json(&cmd)?;
    }
    let data = wait_pi_response(child, &req_id).await?;
    let cloned_sid = data
        .and_then(|val| serde_json::from_value::<PiForkOrCloneData>(val).ok())
        .and_then(|res| res.session_id)
        .filter(|sid| !sid.is_empty());
    if cloned_sid.is_some() {
        return Ok(cloned_sid);
    }
    let post_state_id = rpc_ids.next("state");
    let post_state_req = SimpleRpcCommand {
        id: post_state_id.clone(),
        kind: "get_state",
    };
    child.send_json(&post_state_req)?;
    let post_state_data = wait_pi_response(child, &post_state_id).await?;
    let state: PiStateData = match post_state_data {
        Some(val) => {
            serde_json::from_value(val).map_err(|source| DriverError::Deserialize { source })?
        }
        None => PiStateData {
            session_id: String::new(),
            model: None,
        },
    };
    Ok((!state.session_id.is_empty()).then_some(state.session_id))
}

fn emit_turn_event(events: &dyn TurnEventSink, turn_id: &str, event: HarnessTurnEvent) {
    events.emit(DriverTurnEvent {
        turn_id: turn_id.to_owned(),
        event,
    });
}

struct ActivePiToolCall {
    stream_id: String,
    call_id: String,
    name: String,
}

struct OpenPiStream {
    stream_id: String,
    content: String,
}

type PendingPiSteer = (String, oneshot::Sender<Result<Option<u64>, DriverError>>);

fn fail_pi_steers_closed(steers: &mut Vec<PendingPiSteer>) {
    for (_, reply) in steers.drain(..) {
        reply_oneshot(reply, Err(DriverError::SessionClosed));
    }
}

fn finish_pi_steer_response(
    steers: &mut Vec<PendingPiSteer>,
    incoming: &PiIncoming,
    on_accepted: impl FnOnce() -> Option<u64>,
) -> bool {
    let Some(resp_id) = incoming.id.as_deref() else {
        return false;
    };
    let Some(pos) = steers.iter().position(|(rpc_id, _)| rpc_id == resp_id) else {
        return false;
    };
    let (_, reply) = steers.swap_remove(pos);
    if incoming.success == Some(false) {
        let message = incoming
            .error
            .clone()
            .unwrap_or_else(|| "pi steer command failed".to_owned());
        let lower = message.to_ascii_lowercase();
        let err = if lower.contains("not streaming") || lower.contains("no active") {
            DriverError::NoActiveTurn
        } else {
            DriverError::Protocol { message }
        };
        reply_oneshot(reply, Err(err));
    } else {
        let flushed_seq = on_accepted();
        reply_oneshot(reply, Ok(flushed_seq));
    }
    true
}

#[derive(Clone, Copy)]
enum PiStreamKind {
    Text,
    Thinking,
}

impl PiStreamKind {
    const fn label(self) -> &'static str {
        match self {
            Self::Text => "text",
            Self::Thinking => "thinking",
        }
    }

    fn is_non_empty(self, content: &str) -> bool {
        match self {
            Self::Text => !content.is_empty(),
            Self::Thinking => !content.trim().is_empty(),
        }
    }

    fn start_event(self, stream_id: String) -> HarnessTurnEvent {
        match self {
            Self::Text => HarnessTurnEvent::TextStart { stream_id },
            Self::Thinking => HarnessTurnEvent::ThinkingStart { stream_id },
        }
    }

    fn delta_event(self, stream_id: String, delta: String) -> HarnessTurnEvent {
        match self {
            Self::Text => HarnessTurnEvent::TextDelta { stream_id, delta },
            Self::Thinking => HarnessTurnEvent::ThinkingDelta { stream_id, delta },
        }
    }

    fn end_event(self, stream_id: String, content: String) -> HarnessTurnEvent {
        match self {
            Self::Text => HarnessTurnEvent::TextEnd { stream_id, content },
            Self::Thinking => HarnessTurnEvent::ThinkingEnd { stream_id, content },
        }
    }
}

struct PiStreamBucket {
    open: BTreeMap<usize, OpenPiStream>,
    flushed_prefixes: BTreeMap<usize, String>,
}

impl PiStreamBucket {
    const fn new() -> Self {
        Self {
            open: BTreeMap::new(),
            flushed_prefixes: BTreeMap::new(),
        }
    }

    fn flush_for_steer(&mut self, turn_id: &str, kind: PiStreamKind, events: &dyn TurnEventSink) {
        let indices: Vec<usize> = self
            .open
            .iter()
            .filter(|&(_, open)| kind.is_non_empty(&open.content))
            .map(|(&idx, _)| idx)
            .collect();
        for index in indices {
            if let Some(open) = self.open.remove(&index) {
                self.flushed_prefixes
                    .entry(index)
                    .or_default()
                    .push_str(&open.content);
                emit_turn_event(
                    events,
                    turn_id,
                    kind.end_event(open.stream_id, open.content),
                );
            }
        }
    }

    fn flush_all(&mut self, turn_id: &str, kind: PiStreamKind, events: &dyn TurnEventSink) {
        for (_, open) in std::mem::take(&mut self.open) {
            if kind.is_non_empty(&open.content) {
                emit_turn_event(
                    events,
                    turn_id,
                    kind.end_event(open.stream_id, open.content),
                );
            }
        }
        self.flushed_prefixes.clear();
    }
}

struct ActivePiTurn {
    turn_id: String,
    prompt_rpc_id: String,
    cancel_requested: bool,
    text_streams: PiStreamBucket,
    thinking_streams: PiStreamBucket,
    steer_epoch: u64,
    post_steer_stream_seq: u64,
    tool_calls: BTreeMap<usize, ActivePiToolCall>,
    emitted_tool_ends: Vec<String>,
    pending_steers: Vec<PendingPiSteer>,
}

impl ActivePiTurn {
    fn new(turn_id: String, prompt_rpc_id: String) -> Self {
        Self {
            turn_id,
            prompt_rpc_id,
            cancel_requested: false,
            text_streams: PiStreamBucket::new(),
            thinking_streams: PiStreamBucket::new(),
            steer_epoch: 0,
            post_steer_stream_seq: 0,
            tool_calls: BTreeMap::new(),
            emitted_tool_ends: Vec::new(),
            pending_steers: Vec::new(),
        }
    }

    fn alloc_stream_id(&mut self, kind: PiStreamKind, index: usize) -> String {
        let label = kind.label();
        if self.steer_epoch == 0 {
            format!("{}-{label}-{index}", self.turn_id)
        } else {
            self.post_steer_stream_seq = self.post_steer_stream_seq.saturating_add(1);
            format!(
                "{}-{label}-{index}-s{}",
                self.turn_id, self.post_steer_stream_seq
            )
        }
    }

    fn bucket_mut(&mut self, kind: PiStreamKind) -> &mut PiStreamBucket {
        match kind {
            PiStreamKind::Text => &mut self.text_streams,
            PiStreamKind::Thinking => &mut self.thinking_streams,
        }
    }

    fn on_stream_start(&mut self, kind: PiStreamKind, index: usize, events: &dyn TurnEventSink) {
        let previous = {
            let bucket = self.bucket_mut(kind);
            drop(bucket.flushed_prefixes.remove(&index));
            bucket.open.remove(&index)
        };
        if let Some(prev) = previous
            && kind.is_non_empty(&prev.content)
        {
            emit_turn_event(
                events,
                &self.turn_id,
                kind.end_event(prev.stream_id, prev.content),
            );
        }
        let stream_id = self.alloc_stream_id(kind, index);
        let replaced = self.bucket_mut(kind).open.insert(
            index,
            OpenPiStream {
                stream_id: stream_id.clone(),
                content: String::new(),
            },
        );
        debug_assert!(replaced.is_none());
        emit_turn_event(events, &self.turn_id, kind.start_event(stream_id));
    }

    fn on_stream_delta(
        &mut self,
        kind: PiStreamKind,
        index: usize,
        delta: String,
        events: &dyn TurnEventSink,
    ) {
        let existing_stream_id = self.bucket_mut(kind).open.get_mut(&index).map(|open| {
            open.content.push_str(&delta);
            open.stream_id.clone()
        });
        let stream_id = if let Some(stream_id) = existing_stream_id {
            stream_id
        } else {
            if delta.is_empty() {
                return;
            }
            let stream_id = self.alloc_stream_id(kind, index);
            emit_turn_event(events, &self.turn_id, kind.start_event(stream_id.clone()));
            let replaced = self.bucket_mut(kind).open.insert(
                index,
                OpenPiStream {
                    stream_id: stream_id.clone(),
                    content: delta.clone(),
                },
            );
            debug_assert!(replaced.is_none());
            stream_id
        };
        emit_turn_event(events, &self.turn_id, kind.delta_event(stream_id, delta));
    }

    fn on_stream_end(
        &mut self,
        kind: PiStreamKind,
        index: usize,
        content: String,
        events: &dyn TurnEventSink,
    ) {
        let (prior, flushed_prefix) = {
            let bucket = self.bucket_mut(kind);
            (
                bucket.open.remove(&index),
                bucket.flushed_prefixes.remove(&index),
            )
        };
        if let Some(prefix) = flushed_prefix {
            let stripped = content.strip_prefix(&prefix);
            if let Some(open) = prior {
                let final_content = match stripped {
                    Some(rem) if kind.is_non_empty(rem) => rem.to_owned(),
                    _ => open.content,
                };
                emit_turn_event(
                    events,
                    &self.turn_id,
                    kind.end_event(open.stream_id, final_content),
                );
            } else if let Some(rem) = stripped
                && kind.is_non_empty(rem)
            {
                let stream_id = self.alloc_stream_id(kind, index);
                emit_turn_event(events, &self.turn_id, kind.start_event(stream_id.clone()));
                emit_turn_event(
                    events,
                    &self.turn_id,
                    kind.end_event(stream_id, rem.to_owned()),
                );
            }
        } else {
            let stream_id = match prior {
                Some(open) => open.stream_id,
                None => self.alloc_stream_id(kind, index),
            };
            emit_turn_event(events, &self.turn_id, kind.end_event(stream_id, content));
        }
    }

    fn flush_streams_for_steer(&mut self, events: &dyn TurnEventSink) {
        self.thinking_streams
            .flush_for_steer(&self.turn_id, PiStreamKind::Thinking, events);
        self.text_streams
            .flush_for_steer(&self.turn_id, PiStreamKind::Text, events);
        self.steer_epoch = self.steer_epoch.saturating_add(1);
    }

    fn flush_all_open_streams(&mut self, events: &dyn TurnEventSink) {
        self.thinking_streams
            .flush_all(&self.turn_id, PiStreamKind::Thinking, events);
        self.text_streams
            .flush_all(&self.turn_id, PiStreamKind::Text, events);
    }
}

struct PiSessionActor {
    child: ChildProcess,
    events: Arc<dyn TurnEventSink>,
    harness: HarnessId,
    attachments_root: PathBuf,
    session_id: String,
    known_commands: Vec<SlashCommandDescriptor>,
    allow_inline_images: bool,
    current_model: String,
    current_effort: ReasoningEffortLevel,
    rpc_ids: PiRpcIdAllocator,
    active_turn: Option<ActivePiTurn>,
    orphaned_steers: Vec<PendingPiSteer>,
    last_reported_model_alias: Option<(String, String)>,
}

impl PiSessionActor {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<SessionCommand>) {
        loop {
            tokio::select! {
                cmd = commands.recv() => {
                    let Some(cmd) = cmd else {
                        fail_pi_steers_closed(&mut self.orphaned_steers);
                        if let Some(mut turn) = self.active_turn.take() {
                            fail_pi_steers_closed(&mut turn.pending_steers);
                        }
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
                            self.fail_active_turn("pi process exited unexpectedly".to_owned());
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
                self.steer_turn(request, reply).await;
                false
            }
            SessionCommand::ForkSession {
                target_entry_id,
                reply,
                ..
            } => {
                let outcome = self.fork_session(target_entry_id).await;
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
                fail_pi_steers_closed(&mut self.orphaned_steers);
                if let Some(mut turn) = self.active_turn.take() {
                    fail_pi_steers_closed(&mut turn.pending_steers);
                }
                self.child.terminate().await;
                reply_oneshot(reply, Ok(()));
                true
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
            let (provider, model_id) = split_provider_model(&model)?;
            let req_id = self.alloc_rpc_id("model");
            let cmd = SetModelCommand {
                id: req_id.clone(),
                kind: "set_model",
                provider: provider.to_owned(),
                model_id: model_id.to_owned(),
            };
            self.child.send_json(&cmd)?;
            let response = wait_pi_response(&mut self.child, &req_id).await?;
            debug!(?response, "pi model updated");
            if let Some(reported) =
                response.and_then(|value| serde_json::from_value::<PiReportedModel>(value).ok())
            {
                let (provider, model_id) = reported.provider_and_id();
                self.observe_runtime_model(&model, provider, model_id);
            }
            self.current_model = model;
        }
        if let Some(effort) = reasoning_effort
            && effort != self.current_effort
        {
            let req_id = self.alloc_rpc_id("thinking");
            let cmd = SetThinkingCommand {
                id: req_id.clone(),
                kind: "set_thinking_level",
                level: pi_thinking_level(effort),
            };
            self.child.send_json(&cmd)?;
            let response = wait_pi_response(&mut self.child, &req_id).await?;
            debug!(?response, "pi thinking level updated");
            self.current_effort = effort;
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
            &self.attachments_root,
            &request.attachments,
            self.allow_inline_images,
        )
        .await;
        let prompt_rpc_id = self.alloc_rpc_id("prompt");
        let cmd = build_prompt_command(prompt_rpc_id.clone(), &request.prompt, prepared);
        self.child.send_json(&cmd)?;
        self.active_turn = Some(ActivePiTurn::new(request.turn_id, prompt_rpc_id));
        Ok(())
    }

    async fn steer_turn(
        &mut self,
        request: SteerTurnRequest,
        reply: oneshot::Sender<Result<Option<u64>, DriverError>>,
    ) {
        let can_steer = self
            .active_turn
            .as_ref()
            .is_some_and(|turn| turn.turn_id == request.turn_id && !turn.cancel_requested);
        if !can_steer {
            reply_oneshot(reply, Err(DriverError::NoActiveTurn));
            return;
        }
        let prepared = prepare_turn_attachments(
            &self.attachments_root,
            &request.attachments,
            self.allow_inline_images,
        )
        .await;
        let still_steerable = self
            .active_turn
            .as_ref()
            .is_some_and(|turn| turn.turn_id == request.turn_id && !turn.cancel_requested);
        if !still_steerable {
            reply_oneshot(reply, Err(DriverError::NoActiveTurn));
            return;
        }
        let steer_rpc_id = self.alloc_rpc_id("steer");
        let cmd = build_steer_command(steer_rpc_id.clone(), &request.prompt, prepared);
        if let Err(err) = self.child.send_json(&cmd) {
            reply_oneshot(reply, Err(err));
            return;
        }
        if let Some(turn) = self.active_turn.as_mut() {
            turn.pending_steers.push((steer_rpc_id, reply));
        }
    }

    async fn start_command(&mut self, request: SlashCommandRequest) -> Result<(), DriverError> {
        if self.active_turn.is_some() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        let command_name =
            validate_advertised_command(&self.harness, &request.name, &self.known_commands)?;
        self.apply_model_and_effort(request.model, request.reasoning_effort)
            .await?;
        let prompt_rpc_id = self.alloc_rpc_id("prompt");
        let message = format_slash_command_prompt(&command_name, &request.args);
        let cmd = PromptCommand {
            id: prompt_rpc_id.clone(),
            kind: "prompt",
            message,
            images: Vec::new(),
        };
        self.child.send_json(&cmd)?;
        self.active_turn = Some(ActivePiTurn::new(request.turn_id, prompt_rpc_id));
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
        let req_id = self.alloc_rpc_id("abort");
        let cmd = SimpleRpcCommand {
            id: req_id,
            kind: "abort",
        };
        self.child.send_json(&cmd)
    }

    async fn fork_session(
        &mut self,
        target_entry_id: Option<String>,
    ) -> Result<String, DriverError> {
        if self.active_turn.is_some() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        let new_session_id =
            fork_or_clone_pi_session(&mut self.child, &mut self.rpc_ids, target_entry_id)
                .await?
                .unwrap_or_else(|| self.session_id.clone());
        self.session_id.clone_from(&new_session_id);
        Ok(new_session_id)
    }

    async fn compact_session(
        &mut self,
        instructions: Option<String>,
    ) -> Result<String, DriverError> {
        if self.active_turn.is_some() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        let req_id = self.alloc_rpc_id("compact");
        let cmd = CompactCommand {
            id: req_id.clone(),
            kind: "compact",
            custom_instructions: instructions.filter(|text| !text.trim().is_empty()),
        };
        self.child.send_json(&cmd)?;
        let data = wait_pi_response(&mut self.child, &req_id).await?;
        let parsed: PiCompactData = match data {
            Some(val) => {
                serde_json::from_value(val).map_err(|source| DriverError::Deserialize { source })?
            }
            None => PiCompactData {
                summary: String::new(),
            },
        };
        Ok(parsed.summary)
    }

    fn handle_stdout_line(&mut self, line: &str) {
        let incoming: PiIncoming = match serde_json::from_str(line) {
            Ok(msg) => msg,
            Err(err) => {
                warn!(error = %err, "failed to parse pi rpc line");
                return;
            }
        };
        match incoming.kind.as_str() {
            "response" => {
                if finish_pi_steer_response(&mut self.orphaned_steers, &incoming, || None) {
                    return;
                }
                let events = self.events.as_ref();
                if self.active_turn.as_mut().is_some_and(|turn| {
                    let mut pending = std::mem::take(&mut turn.pending_steers);
                    let handled = finish_pi_steer_response(&mut pending, &incoming, || {
                        turn.flush_streams_for_steer(events);
                        events.current_event_seq(&turn.turn_id)
                    });
                    turn.pending_steers = pending;
                    handled
                }) {
                    return;
                }
                handle_pi_prompt_response(
                    &incoming,
                    &mut self.active_turn,
                    &mut self.orphaned_steers,
                    self.events.as_ref(),
                );
            }
            "extension_ui_request" => {
                self.handle_extension_ui_request(&incoming);
            }
            "message_update" => {
                if let Some(event) = incoming.assistant_message_event {
                    self.handle_assistant_event(event);
                }
            }
            "message_end" => {
                emit_pi_custom_message_notice(
                    &incoming,
                    self.active_turn.as_ref(),
                    self.events.as_ref(),
                );
            }
            "tool_execution_start" => {
                self.handle_tool_execution_start(
                    incoming.tool_call_id,
                    incoming.tool_name,
                    incoming.args,
                );
            }
            "tool_execution_end" => {
                self.handle_tool_execution_end(
                    incoming.tool_call_id,
                    incoming.result,
                    incoming.is_error,
                );
            }
            "compaction_end" => {
                emit_pi_compaction_event(
                    &incoming,
                    self.active_turn.as_ref(),
                    self.events.as_ref(),
                );
            }
            "agent_settled" => {
                if let Some(mut turn) = self.active_turn.take() {
                    turn.flush_all_open_streams(self.events.as_ref());
                    self.orphaned_steers.append(&mut turn.pending_steers);
                    let cancelled = turn.cancel_requested || incoming.aborted == Some(true);
                    emit_turn_event(
                        self.events.as_ref(),
                        &turn.turn_id,
                        HarnessTurnEvent::TurnCompleted { cancelled },
                    );
                }
            }
            _ => {}
        }
    }

    fn handle_extension_ui_request(&self, incoming: &PiIncoming) {
        let Some(method) = incoming.method.as_deref() else {
            return;
        };
        if method == "notify" {
            emit_pi_extension_notify(incoming, self.active_turn.as_ref(), self.events.as_ref());
            return;
        }
        if let Some(interactive_method) = cancel_interactive_pi_ui_request(&self.child, incoming)
            && let Some(turn) = &self.active_turn
        {
            emit_turn_event(
                self.events.as_ref(),
                &turn.turn_id,
                HarnessTurnEvent::CommandOutput {
                    content: format!(
                        "Interactive prompt ({interactive_method}) is not supported in headless mode."
                    ),
                    is_error: true,
                },
            );
        }
    }

    fn observe_runtime_model(
        &mut self,
        requested_model: &str,
        provider: Option<&str>,
        model_id: Option<&str>,
    ) {
        let aliases = collect_pi_runtime_aliases(requested_model, provider, model_id);
        if aliases.is_empty() {
            return;
        }
        let key = (
            aliases[0].wire_alias.clone(),
            aliases[0].resolved_model_id.clone(),
        );
        if self.last_reported_model_alias.as_ref() == Some(&key) {
            return;
        }
        self.last_reported_model_alias = Some(key);
        self.events.record_model_aliases(aliases);
    }

    fn handle_assistant_event(&mut self, event: PiAssistantEvent) {
        if let Some(partial) = event.partial.as_ref()
            && partial.model.is_some()
        {
            let requested = self.current_model.clone();
            let provider = partial.provider.clone();
            let model = partial.model.clone();
            self.observe_runtime_model(&requested, provider.as_deref(), model.as_deref());
        }
        let index = event.content_index.unwrap_or(0);
        match event.kind.as_str() {
            "text_start" | "text_delta" | "text_end" | "thinking_start" | "thinking_delta"
            | "thinking_end" => self.handle_text_or_thinking_event(index, event),
            "toolcall_start" | "toolcall_delta" | "toolcall_end" => {
                self.handle_toolcall_event(index, event);
            }
            _ => {}
        }
    }

    fn handle_text_or_thinking_event(&mut self, index: usize, event: PiAssistantEvent) {
        let Some(turn) = &mut self.active_turn else {
            return;
        };
        let events = self.events.as_ref();
        match event.kind.as_str() {
            "text_start" => turn.on_stream_start(PiStreamKind::Text, index, events),
            "text_delta" => turn.on_stream_delta(
                PiStreamKind::Text,
                index,
                event.delta.unwrap_or_default(),
                events,
            ),
            "text_end" => turn.on_stream_end(
                PiStreamKind::Text,
                index,
                event.content.unwrap_or_default(),
                events,
            ),
            "thinking_start" => turn.on_stream_start(PiStreamKind::Thinking, index, events),
            "thinking_delta" => turn.on_stream_delta(
                PiStreamKind::Thinking,
                index,
                event.delta.unwrap_or_default(),
                events,
            ),
            "thinking_end" => turn.on_stream_end(
                PiStreamKind::Thinking,
                index,
                event.content.unwrap_or_default(),
                events,
            ),
            _ => {}
        }
    }

    fn handle_toolcall_event(&mut self, index: usize, event: PiAssistantEvent) {
        match event.kind.as_str() {
            "toolcall_start" => self.handle_toolcall_start(index, &event),
            "toolcall_delta" => self.handle_toolcall_delta(index, event),
            "toolcall_end" => self.handle_toolcall_end(index, event),
            _ => {}
        }
    }

    fn handle_toolcall_start(&mut self, index: usize, event: &PiAssistantEvent) {
        let Some(turn) = &mut self.active_turn else {
            return;
        };
        let partial_block = event
            .partial
            .as_ref()
            .and_then(|partial| partial.content.get(index));
        let call_id = event
            .tool_call
            .as_ref()
            .map(|tc| tc.id.clone())
            .filter(|id| !id.is_empty())
            .or_else(|| partial_block.and_then(|blk| blk.id.clone()))
            .unwrap_or_else(|| format!("{}-call-{index}", turn.turn_id));
        let name = event
            .tool_call
            .as_ref()
            .map(|tc| tc.name.clone())
            .filter(|name| !name.is_empty())
            .or_else(|| partial_block.and_then(|blk| blk.name.clone()))
            .unwrap_or_else(|| "tool".to_owned());
        let stream_id = format!("{}-tool-{index}", turn.turn_id);
        emit_turn_event(
            self.events.as_ref(),
            &turn.turn_id,
            HarnessTurnEvent::ToolCallStart {
                stream_id: stream_id.clone(),
                call_id: call_id.clone(),
                name: name.clone(),
            },
        );
        if let Some(previous) = turn.tool_calls.insert(
            index,
            ActivePiToolCall {
                stream_id,
                call_id,
                name,
            },
        ) {
            debug!(call_id = %previous.call_id, "replaced active pi tool call entry");
        }
    }

    fn handle_toolcall_delta(&mut self, index: usize, event: PiAssistantEvent) {
        let Some(turn) = &self.active_turn else {
            return;
        };
        let (stream_id, call_id) = match turn.tool_calls.get(&index) {
            Some(entry) => (entry.stream_id.clone(), entry.call_id.clone()),
            None => (
                format!("{}-tool-{index}", turn.turn_id),
                format!("{}-call-{index}", turn.turn_id),
            ),
        };
        emit_turn_event(
            self.events.as_ref(),
            &turn.turn_id,
            HarnessTurnEvent::ToolCallDelta {
                stream_id,
                call_id,
                delta: event.delta.unwrap_or_default(),
            },
        );
    }

    fn handle_toolcall_end(&mut self, index: usize, event: PiAssistantEvent) {
        let Some(turn) = &mut self.active_turn else {
            return;
        };
        let tracked = turn.tool_calls.remove(&index);
        let (call_id, name, input) = if let Some(tc) = event.tool_call {
            let input = tc
                .arguments
                .map(|val| serde_json::to_string(&val).unwrap_or_default())
                .unwrap_or_default();
            let call_id = if tc.id.is_empty() {
                tracked.as_ref().map_or_else(
                    || format!("{}-call-{index}", turn.turn_id),
                    |t| t.call_id.clone(),
                )
            } else {
                tc.id
            };
            let name = if tc.name.is_empty() {
                tracked.map_or_else(|| "tool".to_owned(), |t| t.name)
            } else {
                tc.name
            };
            (call_id, name, input)
        } else if let Some(entry) = tracked {
            (entry.call_id, entry.name, String::new())
        } else {
            return;
        };
        turn.emitted_tool_ends.push(call_id.clone());
        emit_turn_event(
            self.events.as_ref(),
            &turn.turn_id,
            HarnessTurnEvent::ToolCallEnd {
                call_id,
                name,
                input,
            },
        );
    }

    fn handle_tool_execution_start(
        &mut self,
        tool_call_id: Option<String>,
        tool_name: Option<String>,
        args: Option<Value>,
    ) {
        let Some(turn) = &mut self.active_turn else {
            return;
        };
        let Some(call_id) = tool_call_id else {
            return;
        };
        if turn.emitted_tool_ends.contains(&call_id) {
            return;
        }
        let name = tool_name.unwrap_or_else(|| "tool".to_owned());
        let input = args
            .map(|val| serde_json::to_string(&val).unwrap_or_default())
            .unwrap_or_default();
        turn.emitted_tool_ends.push(call_id.clone());
        emit_turn_event(
            self.events.as_ref(),
            &turn.turn_id,
            HarnessTurnEvent::ToolCallEnd {
                call_id,
                name,
                input,
            },
        );
    }

    fn handle_tool_execution_end(
        &mut self,
        tool_call_id: Option<String>,
        result: Option<Value>,
        is_error: Option<bool>,
    ) {
        let Some(turn) = &self.active_turn else {
            return;
        };
        let Some(call_id) = tool_call_id else {
            return;
        };
        let text = extract_pi_tool_result(result);
        let event = if is_error == Some(true) {
            HarnessTurnEvent::ToolError {
                call_id,
                message: text,
            }
        } else {
            HarnessTurnEvent::ToolResult {
                call_id,
                content: text,
            }
        };
        emit_turn_event(self.events.as_ref(), &turn.turn_id, event);
    }

    fn fail_active_turn(&mut self, message: String) {
        fail_pi_steers_closed(&mut self.orphaned_steers);
        if let Some(mut turn) = self.active_turn.take() {
            turn.flush_all_open_streams(self.events.as_ref());
            fail_pi_steers_closed(&mut turn.pending_steers);
            emit_turn_event(
                self.events.as_ref(),
                &turn.turn_id,
                HarnessTurnEvent::TurnFailed { message },
            );
        }
    }

    fn alloc_rpc_id(&mut self, prefix: &'static str) -> String {
        self.rpc_ids.next(prefix)
    }
}

fn handle_pi_prompt_response(
    incoming: &PiIncoming,
    active_turn: &mut Option<ActivePiTurn>,
    orphaned_steers: &mut Vec<PendingPiSteer>,
    events: &dyn TurnEventSink,
) {
    let matches_prompt = active_turn
        .as_ref()
        .is_some_and(|turn| incoming.id.as_deref() == Some(turn.prompt_rpc_id.as_str()));
    if !matches_prompt {
        return;
    }
    if incoming.success == Some(false) {
        if let Some(mut turn) = active_turn.take() {
            orphaned_steers.append(&mut turn.pending_steers);
            let message = incoming
                .error
                .clone()
                .unwrap_or_else(|| "pi prompt command failed".to_owned());
            emit_turn_event(
                events,
                &turn.turn_id,
                HarnessTurnEvent::TurnFailed { message },
            );
        }
        return;
    }
    let handled_immediately = incoming
        .data
        .as_ref()
        .and_then(|val| serde_json::from_value::<PiPromptResponseData>(val.clone()).ok())
        .and_then(|data| data.disposition)
        .as_deref()
        == Some("handled");
    if handled_immediately && let Some(mut turn) = active_turn.take() {
        orphaned_steers.append(&mut turn.pending_steers);
        emit_turn_event(
            events,
            &turn.turn_id,
            HarnessTurnEvent::TurnCompleted {
                cancelled: turn.cancel_requested,
            },
        );
    }
}

fn emit_pi_extension_notify(
    incoming: &PiIncoming,
    active_turn: Option<&ActivePiTurn>,
    events: &dyn TurnEventSink,
) {
    let Some(turn) = active_turn else {
        return;
    };
    let Some(message) = incoming
        .message
        .as_ref()
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|text| !text.is_empty())
    else {
        return;
    };
    if is_standalone_vm_resource_report(message) {
        let category = classify_system_notice(message);
        if is_vm_resource_notice(category) {
            emit_turn_event(
                events,
                &turn.turn_id,
                HarnessTurnEvent::SystemNotice {
                    category,
                    source: String::from("pi-extension"),
                    content: message.to_owned(),
                },
            );
            return;
        }
    }
    let is_error = incoming.notify_type.as_deref() == Some("error");
    emit_turn_event(
        events,
        &turn.turn_id,
        HarnessTurnEvent::CommandOutput {
            content: message.to_owned(),
            is_error,
        },
    );
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PiMessageEndPayload {
    #[serde(default)]
    role: Option<String>,
    #[serde(default)]
    custom_type: Option<String>,
    #[serde(default)]
    content: Option<Value>,
}

fn extract_pi_custom_message_text(value: &Value) -> Option<String> {
    if let Some(text) = value.as_str() {
        let trimmed = text.trim();
        return (!trimmed.is_empty()).then(|| trimmed.to_owned());
    }
    if let Ok(parts) = serde_json::from_value::<Vec<PiToolResultPart>>(value.clone()) {
        let joined: Vec<&str> = parts
            .iter()
            .filter_map(|part| part.text.as_deref())
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .collect();
        if !joined.is_empty() {
            return Some(joined.join("\n"));
        }
    }
    None
}

fn emit_pi_custom_message_notice(
    incoming: &PiIncoming,
    active_turn: Option<&ActivePiTurn>,
    events: &dyn TurnEventSink,
) {
    let Some(turn) = active_turn else {
        return;
    };
    let Some(raw_message) = incoming.message.as_ref() else {
        return;
    };
    let Ok(payload) = serde_json::from_value::<PiMessageEndPayload>(raw_message.clone()) else {
        return;
    };
    if payload.role.as_deref() != Some("custom") {
        return;
    }
    if payload
        .custom_type
        .as_deref()
        .map(str::trim)
        .is_some_and(|custom_type| custom_type == "beamshift-board")
    {
        return;
    }
    let Some(content) = payload
        .content
        .as_ref()
        .and_then(extract_pi_custom_message_text)
    else {
        return;
    };
    if !is_standalone_vm_resource_report(&content) {
        return;
    }
    let category = classify_system_notice(&content);
    if !is_vm_resource_notice(category) {
        return;
    }
    let source = payload
        .custom_type
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("pi-extension")
        .to_owned();
    emit_turn_event(
        events,
        &turn.turn_id,
        HarnessTurnEvent::SystemNotice {
            category,
            source,
            content,
        },
    );
}

fn split_provider_model(model: &str) -> Result<(&str, &str), DriverError> {
    let Some((provider, model_id)) = model.split_once('/') else {
        return Err(DriverError::Protocol {
            message: format!("pi model must be formatted as provider/model_id: {model}"),
        });
    };
    if provider.is_empty() || model_id.is_empty() {
        return Err(DriverError::Protocol {
            message: format!("pi model must have non-empty provider and id: {model}"),
        });
    }
    Ok((provider, model_id))
}

#[derive(Deserialize)]
struct PiToolResultObject {
    #[serde(default)]
    content: Vec<PiToolResultPart>,
}

#[derive(Deserialize)]
struct PiToolResultPart {
    #[serde(default)]
    text: Option<String>,
}

fn extract_pi_tool_result(result: Option<Value>) -> String {
    let Some(value) = result else {
        return String::new();
    };
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Ok(obj) = serde_json::from_value::<PiToolResultObject>(value.clone()) {
        let parts: Vec<String> = obj
            .content
            .into_iter()
            .filter_map(|part| part.text)
            .collect();
        if !parts.is_empty() {
            return parts.join("\n");
        }
    }
    serde_json::to_string(&value).unwrap_or_default()
}

fn parse_pi_compaction_reason(incoming: &PiIncoming) -> Option<CompactionReason> {
    if incoming.kind != "compaction_end" {
        return None;
    }
    let has_result = incoming.result.as_ref().is_some_and(|val| !val.is_null());
    let aborted = incoming.aborted == Some(true);
    let has_error_message = incoming
        .error_message
        .as_deref()
        .is_some_and(|msg| !msg.trim().is_empty());
    let has_error = incoming
        .error
        .as_deref()
        .is_some_and(|msg| !msg.trim().is_empty());
    if !has_result || aborted || has_error_message || has_error {
        return None;
    }
    Some(match incoming.reason.as_deref() {
        Some("manual") => CompactionReason::Manual,
        Some("threshold" | "overflow") => CompactionReason::Automatic,
        _ => CompactionReason::Unknown,
    })
}

fn emit_pi_compaction_event(
    incoming: &PiIncoming,
    active_turn: Option<&ActivePiTurn>,
    events: &dyn TurnEventSink,
) {
    if let Some(reason) = parse_pi_compaction_reason(incoming)
        && let Some(turn) = active_turn
    {
        emit_turn_event(
            events,
            &turn.turn_id,
            HarnessTurnEvent::ContextCompacted { reason },
        );
    }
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
    use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent, TurnAttachment};
    use beamshift_contracts::{HarnessId, SlashCommandDescriptor};
    use beamshift_harness::{
        DriverError, DriverTurnEvent, MAX_INLINE_IMAGE_BYTES, TurnEventSink,
        compact_command_descriptor, prepare_turn_attachments, validate_advertised_command,
    };
    use serde_json::json;
    use tokio::sync::mpsc;
    use uuid::Uuid;

    use super::{
        ActivePiTurn, PiIncoming, PiRpcIdAllocator, build_prompt_command, emit_pi_compaction_event,
        emit_pi_extension_notify, handle_pi_prompt_response, parse_pi_commands,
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

    struct ChannelSink(mpsc::UnboundedSender<DriverTurnEvent>);

    impl TurnEventSink for ChannelSink {
        fn emit(&self, event: DriverTurnEvent) {
            assert!(self.0.send(event).is_ok());
        }

        fn update_commands(&self, commands: Vec<SlashCommandDescriptor>) {
            tracing::debug!(
                count = commands.len(),
                "pi test sink received command update"
            );
        }
    }

    fn new_turn() -> ActivePiTurn {
        ActivePiTurn::new(String::from("turn-1"), String::from("prompt-2"))
    }

    fn drain_turn_events(
        rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
    ) -> Vec<HarnessTurnEvent> {
        let mut out = Vec::new();
        while let Ok(msg) = rx.try_recv() {
            out.push(msg.event);
        }
        out
    }

    struct WireTestWorkspace {
        cwd: PathBuf,
        png_bytes: Vec<u8>,
        png_att: TurnAttachment,
        fallback_atts: Vec<TurnAttachment>,
    }

    impl WireTestWorkspace {
        fn create() -> Result<Self, std::io::Error> {
            let cwd = std::env::temp_dir().join(format!("beamshift-pi-wire-{}", Uuid::new_v4()));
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
    fn compaction_end_replays_real_pi_payloads_and_filters_failures()
    -> Result<(), serde_json::Error> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let active_turn = Some(new_turn());

        for ignored in [
            r#"{"type":"compaction_end","reason":"threshold","aborted":true,"willRetry":false}"#,
            r#"{"type":"compaction_end","reason":"threshold","result":null,"aborted":false,"willRetry":false}"#,
            r#"{"type":"compaction_end","reason":"overflow","aborted":false,"errorMessage":"token limit","willRetry":false}"#,
            r#"{"type":"compaction_end","reason":"manual","result":{"summary":"x"},"aborted":false,"error":"failed"}"#,
            r#"{"type":"auto_compaction_end","aborted":false,"result":{"summary":"legacy"}}"#,
            r#"{"type":"compaction","result":{"summary":"legacy"}}"#,
        ] {
            let incoming: PiIncoming = serde_json::from_str(ignored)?;
            emit_pi_compaction_event(&incoming, active_turn.as_ref(), &sink);
        }
        assert!(drain_turn_events(&mut rx).is_empty());

        for emitted in [
            r#"{"type":"compaction_end","reason":"threshold","result":{"summary":"Summary of conversation","firstKeptEntryId":"abc123","tokensBefore":150000,"estimatedTokensAfter":32000,"details":{}},"aborted":false,"willRetry":false}"#,
            r#"{"type":"compaction_end","reason":"overflow","result":{"summary":"Recovered overflow","firstKeptEntryId":"def456","tokensBefore":180000},"aborted":false,"willRetry":true}"#,
            r#"{"type":"compaction_end","reason":"manual","result":{"summary":"User compacted","firstKeptEntryId":"ghi789"},"aborted":false,"willRetry":false}"#,
            r#"{"type":"compaction_end","result":{"summary":"No reason field"},"aborted":false,"willRetry":false}"#,
        ] {
            let incoming: PiIncoming = serde_json::from_str(emitted)?;
            emit_pi_compaction_event(&incoming, active_turn.as_ref(), &sink);
        }

        assert_eq!(
            drain_turn_events(&mut rx),
            vec![
                HarnessTurnEvent::ContextCompacted {
                    reason: CompactionReason::Automatic,
                },
                HarnessTurnEvent::ContextCompacted {
                    reason: CompactionReason::Automatic,
                },
                HarnessTurnEvent::ContextCompacted {
                    reason: CompactionReason::Manual,
                },
                HarnessTurnEvent::ContextCompacted {
                    reason: CompactionReason::Unknown,
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn compaction_end_without_active_turn_emits_nothing() -> Result<(), serde_json::Error> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let incoming: PiIncoming = serde_json::from_str(
            r#"{"type":"compaction_end","reason":"threshold","result":{"summary":"condensed"},"aborted":false,"willRetry":false}"#,
        )?;
        emit_pi_compaction_event(&incoming, None, &sink);
        assert!(drain_turn_events(&mut rx).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn prompt_command_serializes_multimodal_images_and_fallbacks_cleanly()
    -> Result<(), std::io::Error> {
        let ws = WireTestWorkspace::create()?;
        let prepared_img =
            prepare_turn_attachments(&ws.cwd, std::slice::from_ref(&ws.png_att), true).await;
        let with_text = serde_json::to_value(build_prompt_command(
            String::from("p-1"),
            "check screenshot",
            prepared_img.clone(),
        ))
        .map_err(std::io::Error::other)?;
        assert_eq!(with_text["type"], "prompt");
        assert_eq!(with_text["message"], "check screenshot");
        assert_eq!(with_text["images"].as_array().map(Vec::len), Some(1));
        assert_eq!(with_text["images"][0]["type"], "image");
        assert_eq!(with_text["images"][0]["mimeType"], "image/png");
        assert_eq!(
            with_text["images"][0]["data"],
            STANDARD.encode(&ws.png_bytes)
        );

        let image_only =
            serde_json::to_value(build_prompt_command(String::from("p-2"), "", prepared_img))
                .map_err(std::io::Error::other)?;
        assert_eq!(image_only["message"], "");
        assert_eq!(image_only["images"].as_array().map(Vec::len), Some(1));

        let prepared_fallback = prepare_turn_attachments(&ws.cwd, &ws.fallback_atts, true).await;
        let fallback_json = serde_json::to_value(build_prompt_command(
            String::from("p-3"),
            "",
            prepared_fallback,
        ))
        .map_err(std::io::Error::other)?;
        assert!(fallback_json.get("images").is_none());
        let msg = fallback_json["message"].as_str().unwrap_or("");
        assert!(msg.contains("spec.pdf"));
        assert!(msg.contains("link.png"));
        assert!(msg.contains("huge.png"));
        Ok(())
    }

    #[test]
    fn parses_get_commands_and_rejects_unknown_pi_commands()
    -> Result<(), Box<dyn std::error::Error>> {
        let data = json!({
            "commands": [
                {
                    "name": "fix-tests",
                    "description": "Fix failing tests",
                    "source": "prompt"
                },
                {
                    "name": "skill:deploy",
                    "description": "Deploy service",
                    "source": "skill"
                }
            ]
        });
        let commands = parse_pi_commands(Some(data))?;
        assert_eq!(
            commands,
            vec![
                compact_command_descriptor(true),
                SlashCommandDescriptor {
                    name: String::from("fix-tests"),
                    description: String::from("Fix failing tests"),
                    argument_hint: None,
                },
                SlashCommandDescriptor {
                    name: String::from("skill:deploy"),
                    description: String::from("Deploy service"),
                    argument_hint: None,
                },
            ]
        );

        let harness = HarnessId::parse("pi")?;
        assert_eq!(
            validate_advertised_command(&harness, "/fix-tests", &commands).ok(),
            Some(String::from("fix-tests"))
        );
        assert!(matches!(
            validate_advertised_command(&harness, "nope", &commands),
            Err(DriverError::CommandUnsupported { command, .. }) if command == "nope"
        ));

        let mut ids = PiRpcIdAllocator::new();
        assert_eq!(ids.next("state"), "state-1");
        assert_eq!(ids.next("commands"), "commands-2");
        assert_eq!(ids.next("prompt"), "prompt-3");
        Ok(())
    }

    #[test]
    fn handles_non_agent_extension_command_disposition_and_notify_output()
    -> Result<(), serde_json::Error> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let mut active_turn = Some(new_turn());

        let notify: PiIncoming = serde_json::from_str(
            r#"{"type":"extension_ui_request","id":"ui-1","method":"notify","message":"Session stats: 3 turns","notifyType":"info"}"#,
        )?;
        emit_pi_extension_notify(&notify, active_turn.as_ref(), &sink);

        let response: PiIncoming = serde_json::from_str(
            r#"{"type":"response","id":"prompt-2","command":"prompt","success":true,"data":{"disposition":"handled"}}"#,
        )?;
        let mut orphaned_steers = Vec::new();
        handle_pi_prompt_response(&response, &mut active_turn, &mut orphaned_steers, &sink);

        assert!(active_turn.is_none());
        assert_eq!(
            drain_turn_events(&mut rx),
            vec![
                HarnessTurnEvent::CommandOutput {
                    content: String::from("Session stats: 3 turns"),
                    is_error: false,
                },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ]
        );
        Ok(())
    }

    #[test]
    fn captures_pi_vm_resource_notices_from_notify_and_custom_messages()
    -> Result<(), serde_json::Error> {
        use super::emit_pi_custom_message_notice;
        use beamshift_agent_protocol::SystemNoticeCategoryWire;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let active_turn = Some(new_turn());

        let vm_notify: PiIncoming = serde_json::from_str(
            r#"{"type":"extension_ui_request","id":"ui-2","method":"notify","message":"Host memory is 89% used (111.8 of 125.7 GiB), and this VM holds the most of it (42.0 GiB).","notifyType":"warning"}"#,
        )?;
        emit_pi_extension_notify(&vm_notify, active_turn.as_ref(), &sink);

        let custom_storage: PiIncoming = serde_json::from_str(
            r#"{"type":"message_end","message":{"role":"custom","customType":"vm-host-reports","content":"The disk of this VM (/nix/.rw-store) is almost full: 2.0 of 250.9 GiB left."}}"#,
        )?;
        emit_pi_custom_message_notice(&custom_storage, active_turn.as_ref(), &sink);

        let custom_board: PiIncoming = serde_json::from_str(
            r#"{"type":"message_end","message":{"role":"custom","customType":"beamshift-board","content":"Host memory is 91% used — task title quoting VM report"}}"#,
        )?;
        emit_pi_custom_message_notice(&custom_board, active_turn.as_ref(), &sink);

        let custom_prose: PiIncoming = serde_json::from_str(
            r#"{"type":"message_end","message":{"role":"custom","customType":"other-ext","content":"Note: earlier Host memory is 91% used in another run"}}"#,
        )?;
        emit_pi_custom_message_notice(&custom_prose, active_turn.as_ref(), &sink);

        assert_eq!(
            drain_turn_events(&mut rx),
            vec![
                HarnessTurnEvent::SystemNotice {
                    category: SystemNoticeCategoryWire::VmMemory,
                    source: String::from("pi-extension"),
                    content: String::from(
                        "Host memory is 89% used (111.8 of 125.7 GiB), and this VM holds the most of it (42.0 GiB)."
                    ),
                },
                HarnessTurnEvent::SystemNotice {
                    category: SystemNoticeCategoryWire::VmStorage,
                    source: String::from("vm-host-reports"),
                    content: String::from(
                        "The disk of this VM (/nix/.rw-store) is almost full: 2.0 of 250.9 GiB left."
                    ),
                },
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn pi_discovery_cancels_startup_extension_ui_and_preserves_none_on_command_failure()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("beamshift-pi-disc-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = dir.join("fake-pi");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_available_models"'*)
      printf '%s\n' '{"type":"extension_ui_request","id":"ui-startup","method":"confirm","message":"Continue?"}'
      IFS= read -r cancel_reply
      case "$cancel_reply" in
        *'"type":"extension_ui_response"'*'"id":"ui-startup"'*'"cancelled":true'*)
          printf '%s\n' '{"type":"response","id":"discover-1","success":true,"data":{"models":[{"id":"m1","name":"Model 1","provider":"demo","reasoning":false,"contextWindow":128000}]}}'
          ;;
      esac
      ;;
    *'"type":"get_commands"'*)
      printf '%s\n' '{"type":"response","id":"commands-2","success":false,"error":"commands failed"}'
      ;;
  esac
done
"#,
        )?;

        let discovery = super::discover_pi(script.into_os_string()).await?;
        assert_eq!(discovery.models.len(), 1);
        assert_eq!(discovery.models[0].id, "demo/m1");
        assert_eq!(discovery.models[0].provider.as_deref(), Some("demo"));
        assert_eq!(discovery.commands, None);

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn pi_discovery_populates_trimmed_provider_and_omits_blank_provider()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("beamshift-pi-provider-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = dir.join("fake-pi");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_available_models"'*)
      printf '%s\n' '{"type":"response","id":"discover-1","success":true,"data":{"models":[{"id":"minimax/minimax-m2.5","name":"MiniMax M2.5","provider":" openrouter ","reasoning":true,"contextWindow":1000000},{"id":"MiniMax-M2.5","name":"MiniMax M2.5","provider":"minimax","reasoning":true,"contextWindow":1000000},{"id":"local-empty","name":"Local Empty","provider":"","reasoning":false,"contextWindow":64000},{"id":"local-blank","name":"Local Blank","provider":"   ","reasoning":false,"contextWindow":64000}]}}'
      ;;
    *'"type":"get_commands"'*)
      printf '%s\n' '{"type":"response","id":"commands-2","success":true,"data":{"commands":[]}}'
      ;;
  esac
done
"#,
        )?;

        let discovery = super::discover_pi(script.into_os_string()).await?;
        assert_eq!(discovery.models.len(), 4);
        assert_eq!(discovery.models[0].id, "openrouter/minimax/minimax-m2.5");
        assert_eq!(discovery.models[0].provider.as_deref(), Some("openrouter"));
        assert_eq!(discovery.models[1].id, "minimax/MiniMax-M2.5");
        assert_eq!(discovery.models[1].provider.as_deref(), Some("minimax"));
        assert_eq!(discovery.models[2].id, "local-empty");
        assert_eq!(discovery.models[2].provider, None);
        assert_eq!(discovery.models[3].id, "local-blank");
        assert_eq!(discovery.models[3].provider, None);

        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[tokio::test]
    async fn pi_active_turn_interactive_extension_ui_emits_error_command_output()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{SessionStartSpec, SlashCommandRequest};

        let dir = std::env::temp_dir().join(format!("beamshift-pi-ui-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = dir.join("fake-pi");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{"type":"response","id":"state-1","success":true,"data":{"sessionId":"pi-sess-1"}}'
      ;;
    *'"type":"get_commands"'*)
      printf '%s\n' '{"type":"response","id":"commands-2","success":true,"data":{"commands":[{"name":"wizard","description":"Run wizard"}]}}'
      ;;
    *'"type":"prompt"'*)
      printf '%s\n' '{"type":"extension_ui_request","id":"ui-select-1","method":"select","message":"Pick one"}'
      IFS= read -r cancel_reply
      case "$cancel_reply" in
        *'"type":"extension_ui_response"'*'"id":"ui-select-1"'*'"cancelled":true'*)
          printf '%s\n' '{"type":"response","id":"prompt-3","command":"prompt","success":true,"data":{"disposition":"handled"}}'
          ;;
      esac
      ;;
  esac
done
"#,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("pi")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("demo/m1"),
            reasoning_effort: ReasoningEffortLevel::None,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        };
        let started = super::start_pi_session(spec, script.into_os_string(), sink, false).await?;
        started
            .handle
            .run_command(SlashCommandRequest {
                turn_id: String::from("t-ui"),
                name: String::from("wizard"),
                args: String::new(),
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
        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;

        assert_eq!(
            events,
            vec![
                HarnessTurnEvent::CommandOutput {
                    content: String::from(
                        "Interactive prompt (select) is not supported in headless mode."
                    ),
                    is_error: true,
                },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn start_pi_session_forbids_native_subagents_and_propagates_beamshift_mcp_env()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::SessionStartSpec;

        let dir = std::env::temp_dir().join(format!("beamshift-pi-env-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let args_log = dir.join("args.log");
        let env_log = dir.join("env.log");
        let subagent_creds = dir.join("subagent-12.json");
        fs::write(
            &subagent_creds,
            r#"{"url":"http://127.0.0.1/mcp","token":"p"}"#,
        )?;

        let script = dir.join("fake-pi");
        write_executable_test_script(
            &script,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
printf '%s' "$BEAMSHIFT_MCP_CONFIG" > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{{"type":"response","id":"state-1","success":true,"data":{{"sessionId":"pi-env-1"}}}}'
      ;;
    *'"type":"get_commands"'*)
      printf '%s\n' '{{"type":"response","id":"commands-2","success":true,"data":{{"commands":[]}}}}'
      ;;
  esac
done
"#,
                args_log.display(),
                env_log.display()
            ),
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("pi")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("demo/m1"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: Some(subagent_creds.to_string_lossy().into_owned()),
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: true,
                disable_tools: false,
                read_only: false,
            },
        };
        let started = super::start_pi_session(spec, script.into_os_string(), sink, false).await?;
        started.handle.close().await?;
        assert!(rx.try_recv().is_err());

        let recorded_args = fs::read_to_string(&args_log)?;
        let recorded_env = fs::read_to_string(&env_log)?;
        fs::remove_dir_all(&dir)?;

        assert_eq!(recorded_env.as_str(), subagent_creds.to_string_lossy());
        assert!(recorded_args.lines().any(|line| line == "--no-skills"));
        assert!(
            recorded_args
                .lines()
                .any(|line| line == "--no-prompt-templates")
        );
        assert!(recorded_args.lines().any(|line| line == "--no-themes"));
        assert!(recorded_args.contains("--append-system-prompt"));
        assert!(recorded_args.contains("run_workflow"));
        assert!(recorded_args.contains("subagent_*"));
        assert!(!recorded_args.contains("complete all work directly"));
        Ok(())
    }

    #[tokio::test]
    async fn start_pi_session_clones_on_fork_on_resume_and_fails_if_no_new_session_id()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::SessionStartSpec;

        let dir = std::env::temp_dir().join(format!("beamshift-pi-fork-resume-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;

        let ok_script = dir.join("fake-pi-clone-ok");
        write_executable_test_script(
            &ok_script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{"type":"response","id":"state-1","success":true,"data":{"sessionId":"pi-orig-1"}}'
      ;;
    *'"type":"clone"'*)
      printf '%s\n' '{"type":"response","id":"fork-2","success":true,"data":{"sessionId":"pi-cloned-2"}}'
      ;;
    *'"type":"get_commands"'*)
      printf '%s\n' '{"type":"response","id":"commands-3","success":true,"data":{"commands":[]}}'
      ;;
  esac
done
"#,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("pi")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: Some(String::from("pi-orig-1")),
            fork_on_resume: true,
            model: String::from("demo/m1"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        };
        let started =
            super::start_pi_session(spec.clone(), ok_script.into_os_string(), sink, false).await?;
        assert_eq!(started.session_id, "pi-cloned-2");
        started.handle.close().await?;
        assert!(rx.try_recv().is_err());

        let stale_script = dir.join("fake-pi-clone-stale");
        write_executable_test_script(
            &stale_script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
      printf '{"type":"response","id":"%s","success":true,"data":{"sessionId":"pi-orig-1"}}\n' "$id"
      ;;
    *'"type":"clone"'*)
      printf '%s\n' '{"type":"response","id":"fork-2","success":true,"data":{}}'
      ;;
  esac
done
"#,
        )?;

        let (tx2, mut rx2) = mpsc::unbounded_channel();
        let sink2: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx2));
        let err = super::start_pi_session(spec, stale_script.into_os_string(), sink2, false).await;
        assert!(rx2.try_recv().is_err());
        fs::remove_dir_all(&dir)?;
        assert!(matches!(err, Err(DriverError::Protocol { .. })));
        Ok(())
    }

    fn write_fake_pi_steer_script(
        dir: &std::path::Path,
        wire_log: &std::path::Path,
    ) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-pi-steer");
        write_executable_test_script(
            &script,
            &format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{{"type":"response","id":"%s","success":true,"data":{{"sessionId":"pi-steer-1"}}}}\n' "$id"
      ;;
    *'"type":"get_commands"'*)
      printf '{{"type":"response","id":"%s","success":true,"data":{{"commands":[]}}}}\n' "$id"
      ;;
    *'"type":"prompt"'*)
      printf '{{"type":"response","id":"%s","success":true,"data":{{"disposition":"started"}}}}\n' "$id"
      printf '%s\n' '{{"type":"message_update","assistantMessageEvent":{{"type":"text_start","contentIndex":0}}}}'
      printf '%s\n' '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","contentIndex":0,"delta":"working "}}}}'
      ;;
    *'"type":"steer"'*'"message":"late-ack"'*)
      printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
      printf '{{"type":"response","id":"%s","success":true,"data":{{"disposition":"queued"}}}}\n' "$id"
      ;;
    *'"type":"steer"'*)
      printf '%s\n' '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","contentIndex":0,"delta":"interleaved "}}}}'
      printf '{{"type":"response","id":"%s","success":true,"data":{{"disposition":"queued"}}}}\n' "$id"
      printf '%s\n' '{{"type":"message_update","assistantMessageEvent":{{"type":"text_delta","contentIndex":0,"delta":"steered"}}}}'
      printf '%s\n' '{{"type":"message_update","assistantMessageEvent":{{"type":"text_end","contentIndex":0,"content":"working interleaved steered"}}}}'
      printf '%s\n' '{{"type":"agent_settled","aborted":false}}'
      ;;
    *'"type":"abort"'*)
      printf '%s\n' '{{"type":"agent_settled","aborted":true}}'
      ;;
  esac
done
"#,
                wire_log.display()
            ),
        )?;
        Ok(script)
    }

    fn assert_pi_steer_split_events(events: &[HarnessTurnEvent]) {
        assert_eq!(
            events,
            &[
                HarnessTurnEvent::TextDelta {
                    stream_id: String::from("t-1-text-0"),
                    delta: String::from("interleaved "),
                },
                HarnessTurnEvent::TextEnd {
                    stream_id: String::from("t-1-text-0"),
                    content: String::from("working interleaved "),
                },
                HarnessTurnEvent::TextStart {
                    stream_id: String::from("t-1-text-0-s1"),
                },
                HarnessTurnEvent::TextDelta {
                    stream_id: String::from("t-1-text-0-s1"),
                    delta: String::from("steered"),
                },
                HarnessTurnEvent::TextEnd {
                    stream_id: String::from("t-1-text-0-s1"),
                    content: String::from("steered"),
                },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ]
        );
    }

    fn write_fake_pi_steer_flush_script(
        dir: &std::path::Path,
    ) -> Result<std::path::PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-pi-steer-flush");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"type":"get_state"'*)
      printf '{"type":"response","id":"%s","success":true,"data":{"sessionId":"pi-flush-1"}}\n' "$id"
      ;;
    *'"type":"get_commands"'*)
      printf '{"type":"response","id":"%s","success":true,"data":{"commands":[]}}\n' "$id"
      ;;
    *'"type":"prompt"'*)
      printf '{"type":"response","id":"%s","success":true,"data":{"disposition":"started"}}\n' "$id"
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"thinking_start","contentIndex":0}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"thinking_delta","contentIndex":0,"delta":"plan A"}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_start","contentIndex":1}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":1,"delta":"draft A"}}'
      ;;
    *'"type":"steer"'*)
      printf '{"type":"response","id":"%s","success":true,"data":{"disposition":"queued"}}\n' "$id"
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"thinking_end","contentIndex":0,"content":"plan A"}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_end","contentIndex":1,"content":"draft A"}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_start","contentIndex":0}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_delta","contentIndex":0,"delta":"after steer"}}'
      printf '%s\n' '{"type":"message_update","assistantMessageEvent":{"type":"text_end","contentIndex":0,"content":"after steer"}}'
      printf '%s\n' '{"type":"agent_settled","aborted":false}'
      ;;
  esac
done
"#,
        )?;
        Ok(script)
    }

    #[tokio::test]
    async fn steer_turn_sends_pi_steer_rpc_without_ending_turn_and_rejects_idle()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{SessionStartSpec, SteerTurnRequest, TurnRequest};

        let dir = std::env::temp_dir().join(format!("beamshift-pi-steer-{}", Uuid::new_v4()));
        let att_dir = dir.join("attachments");
        fs::create_dir_all(&att_dir)?;
        let wire_log = dir.join("wire.log");
        let img_path = att_dir.join("pic.png");
        fs::write(&img_path, b"\x89PNG\r\n\x1a\npayload")?;
        let script = write_fake_pi_steer_script(&dir, &wire_log)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("pi")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("demo/m1"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        };
        let started = super::start_pi_session(spec, script.into_os_string(), sink, true).await?;

        let idle_err = started
            .handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-1"),
                prompt: String::from("too early"),
                attachments: Vec::new(),
            })
            .await;
        assert!(matches!(idle_err, Err(DriverError::NoActiveTurn)));

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-1"),
                prompt: String::from("go"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let start_ev = rx.recv().await.ok_or("missing text start")?;
        assert!(matches!(start_ev.event, HarnessTurnEvent::TextStart { .. }));
        let delta_ev = rx.recv().await.ok_or("missing initial text delta")?;
        assert_eq!(
            delta_ev.event,
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("t-1-text-0"),
                delta: String::from("working "),
            }
        );

        let wrong_turn = started
            .handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-wrong"),
                prompt: String::from("nope"),
                attachments: Vec::new(),
            })
            .await;
        assert!(matches!(wrong_turn, Err(DriverError::NoActiveTurn)));

        assert_eq!(
            started
                .handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-1"),
                    prompt: String::from("adjust plan"),
                    attachments: vec![TurnAttachment {
                        path: img_path.display().to_string(),
                        display_name: String::from("pic.png"),
                        media_type: String::from("image/png"),
                        size_bytes: 8,
                    }],
                })
                .await?,
            None
        );

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            let done = matches!(ev.event, HarnessTurnEvent::TurnCompleted { .. });
            events.push(ev.event);
            if done {
                break;
            }
        }
        assert_pi_steer_split_events(&events);

        verify_pi_late_ack_and_cancel_blocks_steer(&started.handle, &mut rx).await?;

        started.handle.close().await?;
        let wire = fs::read_to_string(&wire_log)?;
        fs::remove_dir_all(&dir)?;
        assert!(wire.contains(r#""type":"steer""#));
        assert!(wire.contains(r#""message":"adjust plan""#));
        assert!(wire.contains(r#""mimeType":"image/png""#));
        assert!(!wire.contains("must-not-steer-after-cancel"));
        Ok(())
    }

    async fn verify_pi_late_ack_and_cancel_blocks_steer(
        handle: &beamshift_harness::LiveSessionHandle,
        rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_harness::{SessionCommand, SteerTurnRequest, TurnRequest};
        use tokio::sync::oneshot;

        handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-late"),
                prompt: String::from("go"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        assert!(matches!(
            rx.recv().await.ok_or("missing late text start")?.event,
            HarnessTurnEvent::TextStart { .. }
        ));
        assert_eq!(
            handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-late"),
                    prompt: String::from("late-ack"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );
        while let Some(ev) = rx.recv().await {
            if matches!(
                ev.event,
                HarnessTurnEvent::TurnCompleted { cancelled: false }
            ) {
                break;
            }
        }

        handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-cancel"),
                prompt: String::from("go"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        assert!(matches!(
            rx.recv().await.ok_or("missing cancel text start")?.event,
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
        let blocked = handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-cancel"),
                prompt: String::from("must-not-steer-after-cancel"),
                attachments: Vec::new(),
            })
            .await;
        assert!(matches!(blocked, Err(DriverError::NoActiveTurn)));
        while let Some(ev) = rx.recv().await {
            if matches!(
                ev.event,
                HarnessTurnEvent::TurnCompleted { cancelled: true }
            ) {
                break;
            }
        }
        Ok(())
    }

    #[tokio::test]
    async fn steer_turn_flushes_open_text_and_thinking_without_duplicating_pi_end_events()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{SessionStartSpec, SteerTurnRequest, TurnRequest};

        let dir = std::env::temp_dir().join(format!("beamshift-pi-steer-flush-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = write_fake_pi_steer_flush_script(&dir)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("pi")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("demo/m1"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        };
        let started = super::start_pi_session(spec, script.into_os_string(), sink, true).await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-flush"),
                prompt: String::from("go"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        for expected in [
            HarnessTurnEvent::ThinkingStart {
                stream_id: String::from("t-flush-thinking-0"),
            },
            HarnessTurnEvent::ThinkingDelta {
                stream_id: String::from("t-flush-thinking-0"),
                delta: String::from("plan A"),
            },
            HarnessTurnEvent::TextStart {
                stream_id: String::from("t-flush-text-1"),
            },
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("t-flush-text-1"),
                delta: String::from("draft A"),
            },
        ] {
            assert_eq!(
                rx.recv().await.ok_or("missing pre-steer event")?.event,
                expected
            );
        }

        let flushed_seq = started
            .handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-flush"),
                prompt: String::from("pivot"),
                attachments: Vec::new(),
            })
            .await?;
        assert_eq!(flushed_seq, None);

        let mut events = Vec::new();
        while let Some(ev) = rx.recv().await {
            let done = matches!(ev.event, HarnessTurnEvent::TurnCompleted { .. });
            events.push(ev.event);
            if done {
                break;
            }
        }
        assert_eq!(
            events,
            vec![
                HarnessTurnEvent::ThinkingEnd {
                    stream_id: String::from("t-flush-thinking-0"),
                    content: String::from("plan A"),
                },
                HarnessTurnEvent::TextEnd {
                    stream_id: String::from("t-flush-text-1"),
                    content: String::from("draft A"),
                },
                HarnessTurnEvent::TextStart {
                    stream_id: String::from("t-flush-text-0-s1"),
                },
                HarnessTurnEvent::TextDelta {
                    stream_id: String::from("t-flush-text-0-s1"),
                    delta: String::from("after steer"),
                },
                HarnessTurnEvent::TextEnd {
                    stream_id: String::from("t-flush-text-0-s1"),
                    content: String::from("after steer"),
                },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ]
        );

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn pi_driver_strips_provider_prefixes_and_stays_non_native() {
        use beamshift_harness::HarnessDriver;

        let driver = super::PiDriver::new();
        assert_eq!(
            driver
                .canonical_model_slug("openrouter/anthropic/claude-opus-5.5")
                .as_str(),
            "claude-opus-5-5"
        );
        assert_eq!(
            driver
                .canonical_model_slug("openrouter/anthropic/claude-opus-5.5[1m]:high")
                .as_str(),
            "claude-opus-5-5"
        );
        assert_eq!(
            driver.canonical_model_slug("minimax/MiniMax-M4").as_str(),
            "minimax-m4"
        );
        assert_eq!(
            driver.canonical_model_slug("openai/gpt-5:free").as_str(),
            "gpt-5:free"
        );
        assert_eq!(
            driver
                .canonical_model_slug("~google/gemini-neon-latest")
                .as_str(),
            "~google/gemini-neon-latest"
        );
        assert!(!driver.is_native_canonical_model(&driver.canonical_model_slug("claude-opus-5-5")));
    }

    #[test]
    fn pi_discovery_emits_concrete_provider_edges_and_skips_rolling_aliases()
    -> Result<(), Box<dyn std::error::Error>> {
        let entries: Vec<super::PiModelEntry> = serde_json::from_value(serde_json::json!([
            {
                "id": "gemini-4-argon",
                "name": "Gemini 4 Argon",
                "provider": "google",
                "reasoning": true,
                "contextWindow": 1_000_000
            },
            {
                "id": "anthropic/claude-opus-5.5",
                "name": "Claude Opus 5.5",
                "provider": "openrouter",
                "reasoning": true,
                "contextWindow": 1_000_000
            },
            {
                "id": "gemini-neon-latest",
                "name": "Gemini Neon Latest",
                "provider": "~google",
                "reasoning": true,
                "contextWindow": 1_000_000
            },
            {
                "id": "gemini-neon-latest",
                "name": "Gemini Neon Rolling",
                "provider": "google",
                "reasoning": true,
                "contextWindow": 1_000_000
            }
        ]))?;

        let (models, aliases) = super::parse_pi_discovered_models(entries);
        assert_eq!(models.len(), 4);
        assert_eq!(
            aliases,
            vec![
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("google/gemini-4-argon"),
                    resolved_model_id: String::from("gemini-4-argon"),
                },
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("openrouter/anthropic/claude-opus-5.5"),
                    resolved_model_id: String::from("anthropic/claude-opus-5.5"),
                },
            ]
        );

        let runtime = super::collect_pi_runtime_aliases(
            "~google/gemini-neon-latest",
            Some("google"),
            Some("gemini-4-neon"),
        );
        assert_eq!(
            runtime,
            vec![
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("google/gemini-4-neon"),
                    resolved_model_id: String::from("gemini-4-neon"),
                },
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("~google/gemini-neon-latest"),
                    resolved_model_id: String::from("google/gemini-4-neon"),
                },
            ]
        );

        let unresolved_runtime = super::collect_pi_runtime_aliases(
            "~google/gemini-neon-latest",
            Some("~google"),
            Some("gemini-neon-latest"),
        );
        assert!(unresolved_runtime.is_empty());
        Ok(())
    }

    #[test]
    fn build_pi_session_args_restricts_tools_in_read_only_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::SessionStartSpec;

        let read_only_spec = SessionStartSpec {
            harness: HarnessId::parse("pi")?,
            cwd: String::from("/workspace"),
            session_dir: String::from("/sessions"),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("demo/m1"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: Some(String::from("/run/subagent-1.json")),
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: true,
                disable_tools: false,
                read_only: true,
            },
        };
        let args = super::build_pi_session_args(&read_only_spec);
        let tools_idx = args
            .iter()
            .position(|arg| arg == "--tools")
            .ok_or("missing --tools")?;
        let tools_val = args
            .get(tools_idx + 1)
            .map(String::as_str)
            .ok_or("missing --tools value")?;
        assert_eq!(tools_val, super::build_pi_read_only_tools_arg());
        for expected in [
            "read",
            "grep",
            "find",
            "ls",
            "mcp__beamshift__git_status",
            "mcp__beamshift__git_diff",
            "mcp__beamshift__git_log",
            "mcp__beamshift__git_show",
            "mcp__beamshift__subagent_submit_result",
        ] {
            assert!(
                tools_val.split(',').any(|entry| entry == expected),
                "expected {expected} in pi read-only --tools"
            );
        }
        assert!(!tools_val.contains("mcp__beamshift__*"));
        assert!(
            !tools_val
                .split(',')
                .any(|entry| entry == "bash" || entry == "edit" || entry == "write")
        );
        assert!(
            !tools_val
                .split(',')
                .any(|entry| entry == "mcp__beamshift__board_create_task")
        );
        assert!(args.iter().any(|arg| arg == "--no-approve"));
        assert!(!args.iter().any(|arg| arg == "--approve"));
        assert!(args.iter().any(|arg| arg == "--no-extensions"));
        let ext_idx = args
            .iter()
            .position(|arg| arg == "-e")
            .ok_or("missing -e builtin:mcp")?;
        assert_eq!(
            args.get(ext_idx + 1).map(String::as_str),
            Some("builtin:mcp")
        );
        let exclude_idx = args
            .iter()
            .position(|arg| arg == "--exclude-tools")
            .ok_or("missing --exclude-tools")?;
        assert_eq!(
            args.get(exclude_idx + 1).map(String::as_str),
            Some(super::PI_EXCLUDED_QUESTION_TOOLS)
        );
        assert!(!args.iter().any(|arg| arg == "--no-tools"));
        assert!(!args.iter().any(|arg| arg == "--no-mcp"));
        assert!(!args.iter().any(|arg| arg == "--no-session"));

        let mut empty_session_dir_spec = read_only_spec.clone();
        empty_session_dir_spec.session_dir = String::new();
        let empty_session_args = super::build_pi_session_args(&empty_session_dir_spec);
        assert!(empty_session_args.iter().any(|arg| arg == "--no-session"));
        assert!(!empty_session_args.iter().any(|arg| arg == "--session-dir"));

        let mut disabled_spec = read_only_spec;
        disabled_spec.tool_policy.disable_tools = true;
        let disabled_args = super::build_pi_session_args(&disabled_spec);
        assert!(disabled_args.iter().any(|arg| arg == "--no-tools"));
        assert!(disabled_args.iter().any(|arg| arg == "--no-mcp"));
        assert!(!disabled_args.iter().any(|arg| arg == "--tools"));
        assert!(!disabled_args.iter().any(|arg| arg == "--exclude-tools"));
        assert!(!disabled_args.iter().any(|arg| arg == "builtin:mcp"));
        Ok(())
    }

    #[test]
    fn build_pi_session_args_excludes_question_tools_in_writable_mode()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::SessionStartSpec;

        let spec = SessionStartSpec {
            harness: HarnessId::parse("pi")?,
            cwd: String::from("/workspace"),
            session_dir: String::from("/sessions"),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("demo/m1"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        };
        let args = super::build_pi_session_args(&spec);
        let exclude_idx = args
            .iter()
            .position(|arg| arg == "--exclude-tools")
            .ok_or("missing --exclude-tools in writable mode")?;
        assert_eq!(
            args.get(exclude_idx + 1).map(String::as_str),
            Some(super::PI_EXCLUDED_QUESTION_TOOLS)
        );
        Ok(())
    }

    #[tokio::test]
    async fn start_pi_session_read_only_hardens_flags_and_preserves_beamshift_mcp_config()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::SessionStartSpec;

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
            TempDirGuard(std::env::temp_dir().join(format!("beamshift-pi-ro-{}", Uuid::new_v4())));
        fs::create_dir_all(&dir.0)?;
        let args_log = dir.0.join("args.log");
        let env_log = dir.0.join("env.log");
        let subagent_creds = dir.0.join("subagent-ro.json");
        fs::write(
            &subagent_creds,
            r#"{"url":"http://127.0.0.1/mcp","token":"ro"}"#,
        )?;

        let script = dir.0.join("fake-pi-ro");
        write_executable_test_script(
            &script,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
printf '%s' "$BEAMSHIFT_MCP_CONFIG" > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"type":"get_state"'*)
      printf '%s\n' '{{"type":"response","id":"state-1","success":true,"data":{{"sessionId":"pi-ro-1"}}}}'
      ;;
    *'"type":"get_commands"'*)
      printf '%s\n' '{{"type":"response","id":"commands-2","success":true,"data":{{"commands":[]}}}}'
      ;;
  esac
done
"#,
                args_log.display(),
                env_log.display()
            ),
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("pi")?,
            cwd: dir.0.to_string_lossy().into_owned(),
            session_dir: dir.0.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("demo/m1"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: Some(subagent_creds.to_string_lossy().into_owned()),
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: true,
                disable_tools: false,
                read_only: true,
            },
        };
        let started = super::start_pi_session(spec, script.into_os_string(), sink, false).await?;
        started.handle.close().await?;
        assert!(rx.try_recv().is_err());

        let recorded_args: Vec<String> = fs::read_to_string(&args_log)?
            .lines()
            .map(str::to_owned)
            .collect();
        let recorded_env = fs::read_to_string(&env_log)?;

        assert!(recorded_args.iter().any(|arg| arg == "--no-approve"));
        assert!(!recorded_args.iter().any(|arg| arg == "--approve"));
        assert!(recorded_args.iter().any(|arg| arg == "--no-extensions"));
        let ext_idx = recorded_args
            .iter()
            .position(|arg| arg == "-e")
            .ok_or("missing -e builtin:mcp")?;
        assert_eq!(
            recorded_args.get(ext_idx + 1).map(String::as_str),
            Some("builtin:mcp")
        );
        let tools_idx = recorded_args
            .iter()
            .position(|arg| arg == "--tools")
            .ok_or("missing --tools")?;
        assert_eq!(
            recorded_args.get(tools_idx + 1).map(String::as_str),
            Some(super::build_pi_read_only_tools_arg().as_str())
        );
        assert_eq!(recorded_env.as_str(), subagent_creds.to_string_lossy());
        Ok(())
    }
}
