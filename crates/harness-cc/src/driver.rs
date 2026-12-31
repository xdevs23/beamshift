// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap};
use std::ffi::{OsStr, OsString};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_agent_protocol::{
    CompactionReason, HarnessBackgroundTask, HarnessTurnEvent, SystemNoticeCategoryWire,
};
use beamshift_contracts::{ReasoningEffortLevel, SlashCommandDescriptor, first_non_empty_line};
#[cfg(feature = "terminal-session-import")]
use beamshift_harness::TerminalSessionStore;
use beamshift_harness::{
    BEAMSHIFT_MCP_BINARY_NAME, BEAMSHIFT_MCP_CONFIG_ENV_VAR, BEAMSHIFT_MCP_SERVER_NAME, BoxFuture,
    CancelSessionPolicy, ChildProcess, CompactSupport, DriverError, DriverTurnEvent, ForkSupport,
    HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus, HarnessCapabilities,
    HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessEntrypoint, HarnessManifest,
    HarnessModel, HarnessModelAlias, ImagePromptSupport, LiveSessionHandle,
    PreparedTurnAttachments, READ_ONLY_BEAMSHIFT_MCP_TOOLS, SessionCommand, SessionStartSpec,
    SlashCommandRequest, StartedSession, SteerTurnRequest, TurnEventSink, TurnRequest,
    apply_beamshift_mcp_config_env, classify_system_notice, compose_turn_text,
    finalize_model_aliases, format_slash_command_prompt, is_standalone_vm_resource_report,
    is_vm_resource_notice, normalize_slash_commands, normalize_wire_model_id, parse_effort_token,
    pick_preferred_effort, prepare_turn_attachments, record_model_alias, reply_oneshot,
    resolve_harness_program, resolve_mcp_config_path, sort_and_dedup_efforts,
    validate_advertised_command,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::{debug, warn};
use uuid::Uuid;

const OUT_OF_TURN_ID_PREFIX: &str = "cc-oob-";

use crate::auth::{CC_AUTH_SPEC, check_cc_auth};
#[cfg(feature = "terminal-session-import")]
use crate::terminal_sessions::CLAUDE_TERMINAL_SESSION_STORE;

const CC_ENTRYPOINTS: &[HarnessEntrypoint] = &[HarnessEntrypoint {
    id: "cc",
    label: "Claude Code",
    flag: "--entrypoint cc",
    package_name: None,
}];

pub const CC_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    id: "cc",
    display_name: "Claude Code",
    short_label: "CC",
    vendor: Some("Anthropic"),
    package_name: "claude-code",
    binary_name: "claude",
    mcp_config_env_var: Some("BEAMSHIFT_CC_MCP_CONFIG"),
    mcp_schema_path_prefix: None,
    terminal_entrypoints: CC_ENTRYPOINTS,
    accent_css_var: "--brand",
    sort_order: 20,
    capabilities: HarnessCapabilities {
        fork: ForkSupport::Session {
            session_dir_copy: false,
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

#[derive(Debug, Clone, Copy)]
pub struct CcDriver;

impl CcDriver {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self
    }
}

impl HarnessDriver for CcDriver {
    fn descriptor(&self) -> &'static HarnessDescriptor {
        &CC_DESCRIPTOR
    }

    fn auth_spec(&self) -> Option<HarnessAuthSpec> {
        Some(CC_AUTH_SPEC)
    }

    fn canonical_model_slug(&self, wire_model_id: &str) -> beamshift_harness::CanonicalModelSlug {
        let lowered = beamshift_harness::normalize_wire_model_id(wire_model_id);
        let without_ctx = beamshift_harness::strip_context_window_suffix(&lowered);
        let leaf = beamshift_harness::strip_provider_prefix(without_ctx);
        let normalized = beamshift_harness::normalize_claude_slug_version(leaf);
        let without_date = beamshift_harness::strip_claude_date_suffix(&normalized);
        beamshift_harness::CanonicalModelSlug::new(without_date)
    }

    fn is_native_canonical_model(
        &self,
        canonical_slug: &beamshift_harness::CanonicalModelSlug,
    ) -> bool {
        canonical_slug.as_str().starts_with("claude-")
    }

    fn check_auth_with_command<'a>(
        &'a self,
        program: &'a OsStr,
        prefix_args: &'a [OsString],
        _target: HarnessAuthCheckTarget<'a>,
    ) -> BoxFuture<'a, HarnessAuthStatus> {
        Box::pin(check_cc_auth(program, prefix_args))
    }

    fn discover(
        &self,
        manifest: &HarnessManifest,
    ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
        let program = resolve_harness_program(self.descriptor(), manifest);
        Box::pin(discover_claude(program))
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
        Box::pin(start_claude_session(
            spec,
            program,
            events,
            allow_inline_images,
        ))
    }

    #[cfg(feature = "terminal-session-import")]
    fn terminal_session_store(&self) -> Option<&dyn TerminalSessionStore> {
        Some(&CLAUDE_TERMINAL_SESSION_STORE)
    }
}

#[derive(Serialize)]
struct ControlRequestOut<R> {
    #[serde(rename = "type")]
    kind: &'static str,
    request_id: String,
    request: R,
}

#[derive(Serialize)]
struct InitializeControlBody {
    subtype: &'static str,
}

#[derive(Serialize)]
struct SetModelControlBody {
    subtype: &'static str,
    model: String,
}

#[derive(Serialize)]
struct InterruptControlBody {
    subtype: &'static str,
}

#[derive(Serialize)]
struct UserMessageOut {
    #[serde(rename = "type")]
    kind: &'static str,
    message: UserMessagePayload,
}

#[derive(Serialize)]
struct UserMessagePayload {
    role: &'static str,
    content: Vec<UserContentBlock>,
}

#[derive(Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum UserContentBlock {
    Text { text: String },
    Image { source: ClaudeImageSource },
}

#[derive(Serialize)]
struct ClaudeImageSource {
    #[serde(rename = "type")]
    kind: &'static str,
    media_type: String,
    data: String,
}

fn build_user_message(prompt: &str, prepared: PreparedTurnAttachments) -> UserMessageOut {
    let text = compose_turn_text(prompt, &prepared);
    let mut content = Vec::with_capacity(prepared.images.len() + 1);
    for img in prepared.images {
        content.push(UserContentBlock::Image {
            source: ClaudeImageSource {
                kind: "base64",
                media_type: img.media_type,
                data: img.data_base64,
            },
        });
    }
    if !text.is_empty() || content.is_empty() {
        content.push(UserContentBlock::Text { text });
    }
    UserMessageOut {
        kind: "user",
        message: UserMessagePayload {
            role: "user",
            content,
        },
    }
}

#[derive(Deserialize)]
struct ClaudeIncoming {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    subtype: Option<String>,
    #[serde(default)]
    session_id: Option<String>,
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    response: Option<ControlResponseEnvelope>,
    #[serde(default)]
    event: Option<ClaudeStreamEvent>,
    #[serde(default)]
    message: Option<ClaudeMessageBody>,
    #[serde(default, rename = "isSynthetic")]
    is_synthetic: bool,
    #[serde(default, rename = "isReplay")]
    is_replay: bool,
    #[serde(default)]
    is_error: Option<bool>,
    #[serde(default)]
    result: Option<String>,
    #[serde(default)]
    errors: Vec<String>,
    #[serde(default)]
    queued_turn_count: Option<u64>,
    #[serde(default)]
    compact_metadata: Option<ClaudeCompactMetadata>,
    #[serde(default)]
    task_id: Option<String>,
    #[serde(default)]
    tool_use_id: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    task_type: Option<String>,
    #[serde(default)]
    status: Option<String>,
    #[serde(default)]
    last_tool_name: Option<String>,
    #[serde(default)]
    content: Option<String>,
    #[serde(default)]
    hook_name: Option<String>,
    #[serde(default)]
    hook_event: Option<String>,
    #[serde(default)]
    stdout: Option<String>,
    #[serde(default)]
    output: Option<String>,
    #[serde(default, alias = "additionalContext")]
    additional_context: Option<String>,
    #[serde(default, alias = "systemMessage")]
    system_message: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeCompactMetadata {
    #[serde(default)]
    trigger: Option<String>,
}

#[derive(Deserialize)]
struct ControlResponseEnvelope {
    #[serde(default)]
    subtype: String,
    #[serde(default)]
    request_id: String,
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    response: Option<ControlResponsePayload>,
}

#[derive(Deserialize)]
struct ControlResponsePayload {
    #[serde(default)]
    models: Vec<ClaudeModelInfo>,
    #[serde(default)]
    commands: Vec<ClaudeCommandInfo>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeCommandInfo {
    name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    argument_hint: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeModelInfo {
    value: String,
    #[serde(default, rename = "resolvedModel")]
    resolved_model: Option<String>,
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    description: String,
    #[serde(default)]
    supports_effort: bool,
    #[serde(default)]
    supported_effort_levels: Vec<String>,
    #[serde(default)]
    supports_thinking_off: bool,
}

#[derive(Deserialize)]
struct ClaudeStreamMessageMeta {
    #[serde(default)]
    model: Option<String>,
}

#[derive(Deserialize)]
struct ClaudeStreamEvent {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    index: Option<usize>,
    #[serde(default)]
    content_block: Option<ClaudeContentBlock>,
    #[serde(default)]
    delta: Option<ClaudeDelta>,
    #[serde(default)]
    message: Option<ClaudeStreamMessageMeta>,
}

#[derive(Deserialize)]
struct ClaudeContentBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    id: Option<String>,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    input: Option<Value>,
}

#[derive(Deserialize)]
struct ClaudeDelta {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    thinking: Option<String>,
    #[serde(default)]
    partial_json: Option<String>,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum ClaudeMessageContent {
    Text(String),
    Blocks(Vec<ClaudeMessageBlock>),
}

impl Default for ClaudeMessageContent {
    fn default() -> Self {
        Self::Blocks(Vec::new())
    }
}

impl ClaudeMessageContent {
    fn into_blocks(self) -> Vec<ClaudeMessageBlock> {
        match self {
            Self::Text(_) => Vec::new(),
            Self::Blocks(blocks) => blocks,
        }
    }

    fn into_text(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Blocks(blocks) => blocks
                .into_iter()
                .filter(|block| block.kind == "text")
                .filter_map(|block| block.text)
                .collect::<Vec<_>>()
                .join("\n"),
        }
    }
}

#[derive(Deserialize)]
struct ClaudeMessageBody {
    #[serde(default)]
    model: Option<String>,
    #[serde(default)]
    content: ClaudeMessageContent,
}

#[derive(Deserialize)]
struct ClaudeMessageBlock {
    #[serde(rename = "type")]
    kind: String,
    #[serde(default)]
    text: Option<String>,
    #[serde(default)]
    tool_use_id: Option<String>,
    #[serde(default)]
    content: Option<Value>,
    #[serde(default)]
    is_error: Option<bool>,
}

const fn claude_effort_arg(level: ReasoningEffortLevel) -> Option<&'static str> {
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

fn parse_claude_commands(commands: Vec<ClaudeCommandInfo>) -> Vec<SlashCommandDescriptor> {
    normalize_slash_commands(
        commands.into_iter().map(|entry| SlashCommandDescriptor {
            name: entry.name,
            description: entry.description,
            argument_hint: entry.argument_hint,
        }),
        CC_DESCRIPTOR.capabilities.compact,
    )
}

async fn discover_claude(program: OsString) -> Result<HarnessDiscovery, DriverError> {
    let mut command = Command::new(program);
    let configured = command.args([
        "-p",
        "--input-format",
        "stream-json",
        "--output-format",
        "stream-json",
        "--verbose",
        "--no-session-persistence",
    ]);
    let mut child = ChildProcess::spawn(CC_DESCRIPTOR.binary_name, configured, CC_DESCRIPTOR.id)?;

    let init_id = "init-1".to_owned();
    let request = ControlRequestOut {
        kind: "control_request",
        request_id: init_id.clone(),
        request: InitializeControlBody {
            subtype: "initialize",
        },
    };
    if let Err(err) = child.send_json(&request) {
        child.terminate().await;
        return Err(err);
    }

    let response = wait_control_response(&mut child, &init_id, None).await;
    child.terminate().await;
    let outcome = response?;

    let (raw_models, raw_commands) = match outcome.payload {
        Some(data) => (data.models, data.commands),
        None => (Vec::new(), Vec::new()),
    };
    let (models, model_aliases) = parse_claude_discovery(raw_models);
    let commands = parse_claude_commands(raw_commands);
    Ok(HarnessDiscovery {
        models,
        commands: Some(commands),
        model_aliases,
    })
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaudeDisplayNameQuality {
    SlugFallback,
    DefaultAliasVersionedName,
    AliasVersionedName,
    DirectDisplayName,
}

impl ClaudeDisplayNameQuality {
    const fn rank(self) -> u8 {
        match self {
            Self::SlugFallback => 0,
            Self::DefaultAliasVersionedName => 1,
            Self::AliasVersionedName => 2,
            Self::DirectDisplayName => 3,
        }
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ClaudeEntryKind {
    Direct,
    Alias,
    DefaultAlias,
}

struct DiscoveredClaudeModel {
    order: usize,
    id: String,
    name: String,
    name_quality: ClaudeDisplayNameQuality,
    is_default: bool,
    supports_effort: bool,
    supports_thinking_off: bool,
    explicit_efforts: Vec<ReasoningEffortLevel>,
}

impl DiscoveredClaudeModel {
    fn absorb(
        &mut self,
        name: String,
        name_quality: ClaudeDisplayNameQuality,
        is_default: bool,
        info: &ClaudeModelInfo,
    ) {
        if name_quality.rank() > self.name_quality.rank() {
            self.name = name;
            self.name_quality = name_quality;
        }
        self.is_default |= is_default;
        self.supports_effort |= info.supports_effort;
        self.supports_thinking_off |= info.supports_thinking_off;
        if info.supports_effort {
            for raw_level in &info.supported_effort_levels {
                if let Some(level) = parse_effort_token(raw_level) {
                    self.explicit_efforts.push(level);
                }
            }
        }
    }
}

fn non_empty_trimmed(raw: &str) -> Option<&str> {
    let trimmed = raw.trim();
    (!trimmed.is_empty()).then_some(trimmed)
}

fn is_versioned_name_for_slug(candidate: &str, slug: &str) -> bool {
    if !candidate
        .as_bytes()
        .first()
        .is_some_and(u8::is_ascii_alphanumeric)
    {
        return false;
    }
    if !candidate.bytes().any(|byte| byte.is_ascii_digit()) {
        return false;
    }
    let Some(first_alpha_token) = candidate
        .split(|ch: char| !ch.is_ascii_alphanumeric())
        .find(|token| token.bytes().any(|byte| byte.is_ascii_alphabetic()))
    else {
        return false;
    };
    slug.split(|ch: char| !ch.is_ascii_alphanumeric())
        .filter(|token| !token.is_empty())
        .any(|token| token.eq_ignore_ascii_case(first_alpha_token))
}

fn resolve_claude_display_name(
    id: &str,
    kind: ClaudeEntryKind,
    display_name: &str,
    description: &str,
) -> (String, ClaudeDisplayNameQuality) {
    let trimmed_display = non_empty_trimmed(display_name);
    let alias_quality = match kind {
        ClaudeEntryKind::Direct => {
            return match trimmed_display {
                Some(name) if name != id => {
                    (name.to_owned(), ClaudeDisplayNameQuality::DirectDisplayName)
                }
                Some(_) | None => (id.to_owned(), ClaudeDisplayNameQuality::SlugFallback),
            };
        }
        ClaudeEntryKind::DefaultAlias => ClaudeDisplayNameQuality::DefaultAliasVersionedName,
        ClaudeEntryKind::Alias => ClaudeDisplayNameQuality::AliasVersionedName,
    };

    if let Some((prefix, _)) = description.split_once('·')
        && let Some(candidate) = non_empty_trimmed(prefix)
        && is_versioned_name_for_slug(candidate, id)
    {
        return (candidate.to_owned(), alias_quality);
    }

    if let Some(candidate) = trimmed_display
        && is_versioned_name_for_slug(candidate, id)
    {
        return (candidate.to_owned(), alias_quality);
    }

    (id.to_owned(), ClaudeDisplayNameQuality::SlugFallback)
}

fn parse_claude_discovery(
    raw_models: Vec<ClaudeModelInfo>,
) -> (Vec<HarnessModel>, Vec<HarnessModelAlias>) {
    let mut discovered_by_id: BTreeMap<String, DiscoveredClaudeModel> = BTreeMap::new();
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    let mut next_order = 0usize;

    for info in raw_models {
        let trimmed_value = non_empty_trimmed(&info.value);
        let trimmed_resolved = info.resolved_model.as_deref().and_then(non_empty_trimmed);
        if let (Some(wire_alias), Some(resolved_model)) = (trimmed_value, trimmed_resolved) {
            record_model_alias(&mut aliases, wire_alias, resolved_model);
        }
        let Some(canonical_id) = trimmed_resolved.or(trimmed_value) else {
            continue;
        };
        let is_default = trimmed_value.is_some_and(|val| val.eq_ignore_ascii_case("default"));
        let kind = if trimmed_resolved.is_some() && trimmed_value != Some(canonical_id) {
            if is_default {
                ClaudeEntryKind::DefaultAlias
            } else {
                ClaudeEntryKind::Alias
            }
        } else {
            ClaudeEntryKind::Direct
        };
        let (name, name_quality) =
            resolve_claude_display_name(canonical_id, kind, &info.display_name, &info.description);

        let entry = discovered_by_id
            .entry(canonical_id.to_owned())
            .or_insert_with(|| {
                let order = next_order;
                next_order += 1;
                DiscoveredClaudeModel {
                    order,
                    id: canonical_id.to_owned(),
                    name: canonical_id.to_owned(),
                    name_quality: ClaudeDisplayNameQuality::SlugFallback,
                    is_default: false,
                    supports_effort: false,
                    supports_thinking_off: false,
                    explicit_efforts: Vec::new(),
                }
            });
        entry.absorb(name, name_quality, is_default, &info);
    }

    let mut discovered: Vec<DiscoveredClaudeModel> = discovered_by_id.into_values().collect();
    discovered.sort_by_key(|entry| (!entry.is_default, entry.order));
    let models = discovered.into_iter().map(finalize_claude_model).collect();
    (models, finalize_model_aliases(aliases))
}

fn collect_claude_init_aliases(
    raw_models: &[ClaudeModelInfo],
    requested_model: &str,
    init_model: Option<&str>,
) -> Vec<HarnessModelAlias> {
    let mut aliases: BTreeMap<String, String> = BTreeMap::new();
    for info in raw_models {
        if let (Some(wire_alias), Some(resolved_model)) = (
            non_empty_trimmed(&info.value),
            info.resolved_model.as_deref().and_then(non_empty_trimmed),
        ) {
            record_model_alias(&mut aliases, wire_alias, resolved_model);
        }
    }
    if let (Some(requested), Some(resolved)) = (
        non_empty_trimmed(requested_model),
        init_model.and_then(non_empty_trimmed),
    ) {
        record_model_alias(&mut aliases, requested, resolved);
    }
    finalize_model_aliases(aliases)
}

fn finalize_claude_model(entry: DiscoveredClaudeModel) -> HarnessModel {
    let mut supported_efforts = entry.explicit_efforts;
    if entry.supports_thinking_off || !entry.supports_effort {
        supported_efforts.push(ReasoningEffortLevel::None);
    }
    if supported_efforts.is_empty() {
        supported_efforts.push(ReasoningEffortLevel::None);
    } else {
        sort_and_dedup_efforts(&mut supported_efforts);
    }
    let default_effort = pick_preferred_effort(&supported_efforts, None);
    HarnessModel {
        id: entry.id,
        name: entry.name,
        provider: None,
        context: None,
        default_effort,
        supported_efforts,
    }
}

struct WaitControlOutcome {
    payload: Option<ControlResponsePayload>,
    session_id: Option<String>,
    init_model: Option<String>,
}

async fn wait_control_response(
    child: &mut ChildProcess,
    request_id: &str,
    mut background_tasks: Option<&mut ClaudeBackgroundTaskTracker>,
) -> Result<WaitControlOutcome, DriverError> {
    let mut seen_session_id = None;
    let mut seen_init_model = None;
    loop {
        let Some(line_result) = child.recv_line().await else {
            return Err(DriverError::Protocol {
                message: format!(
                    "claude closed stdout while waiting for control_response {request_id}"
                ),
            });
        };
        let line = line_result?;
        if line.trim().is_empty() {
            continue;
        }
        let incoming: ClaudeIncoming =
            serde_json::from_str(&line).map_err(|source| DriverError::Deserialize { source })?;
        if let Some(sid) = incoming.session_id.clone() {
            seen_session_id = Some(sid);
        }
        if incoming.kind == "system" {
            if incoming.subtype.as_deref() == Some("init")
                && let Some(model) = incoming.model.as_deref().and_then(non_empty_trimmed)
            {
                seen_init_model = Some(model.to_owned());
            }
            if let Some(tracker) = background_tasks.as_deref_mut()
                && tracker.observe_system_event(&incoming)
            {
                debug!(
                    active_background_tasks = tracker.len(),
                    "updated claude background tasks while waiting for control_response"
                );
            }
        }
        if incoming.kind == "control_response"
            && let Some(envelope) = incoming.response
            && envelope.request_id == request_id
        {
            if envelope.subtype == "error" {
                let message = envelope
                    .error
                    .unwrap_or_else(|| "claude control request failed".to_owned());
                return Err(DriverError::Protocol { message });
            }
            return Ok(WaitControlOutcome {
                payload: envelope.response,
                session_id: seen_session_id,
                init_model: seen_init_model,
            });
        }
    }
}

const CLAUDE_SUBAGENT_TOOLS: &[&str] = &["Agent", "Task", "TeamCreate", "SendMessage"];
const CLAUDE_READ_ONLY_DISALLOWED_TOOLS: &[&str] = &["Edit", "Write", "NotebookEdit", "Bash"];
const CLAUDE_INTERACTIVE_QUESTION_TOOLS: &[&str] = &["AskUserQuestion"];

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct ClaudeMcpConfigOut<'a> {
    mcp_servers: BTreeMap<&'static str, ClaudeMcpServerOut<'a>>,
}

#[derive(Serialize)]
struct ClaudeMcpServerOut<'a> {
    command: &'static str,
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    env: BTreeMap<&'static str, &'a str>,
}

fn build_read_only_claude_allowed_tools() -> String {
    let mut allowed = vec![
        String::from("Read"),
        String::from("Glob"),
        String::from("Grep"),
    ];
    for tool in READ_ONLY_BEAMSHIFT_MCP_TOOLS {
        allowed.push(format!("mcp__{BEAMSHIFT_MCP_SERVER_NAME}__{tool}"));
    }
    allowed.join(",")
}

fn build_read_only_claude_mcp_config(
    beamshift_mcp: Option<&str>,
) -> Result<Option<String>, DriverError> {
    let env = if let Some(cred_path) = beamshift_mcp {
        BTreeMap::from([(BEAMSHIFT_MCP_CONFIG_ENV_VAR, cred_path)])
    } else if resolve_mcp_config_path(None, CC_DESCRIPTOR.mcp_config_env_var).is_some() {
        BTreeMap::new()
    } else {
        return Ok(None);
    };
    let config = ClaudeMcpConfigOut {
        mcp_servers: BTreeMap::from([(
            BEAMSHIFT_MCP_SERVER_NAME,
            ClaudeMcpServerOut {
                command: BEAMSHIFT_MCP_BINARY_NAME,
                env,
            },
        )]),
    };
    serde_json::to_string(&config)
        .map(Some)
        .map_err(|source| DriverError::Serialize { source })
}

fn append_claude_disallowed_tools(args: &mut Vec<String>, spec: &SessionStartSpec) {
    if spec.tool_policy.disable_tools {
        return;
    }
    let mut disallowed = Vec::new();
    if spec.tool_policy.read_only {
        disallowed.extend_from_slice(CLAUDE_READ_ONLY_DISALLOWED_TOOLS);
        disallowed.extend_from_slice(CLAUDE_SUBAGENT_TOOLS);
    } else if spec.tool_policy.disable_subagents {
        disallowed.extend_from_slice(CLAUDE_SUBAGENT_TOOLS);
    }
    disallowed.extend_from_slice(CLAUDE_INTERACTIVE_QUESTION_TOOLS);
    args.push("--disallowedTools".to_owned());
    args.extend(disallowed.into_iter().map(str::to_owned));
}

fn spawn_claude_live(
    program: &OsStr,
    spec: &SessionStartSpec,
    initial_session_id: Option<&str>,
    fork_session: bool,
) -> Result<ChildProcess, DriverError> {
    let mut command = Command::new(program);
    let restricted = spec.tool_policy.read_only || spec.tool_policy.disable_tools;
    let setting_sources = if restricted {
        "user"
    } else {
        "user,project,local"
    };
    let mut args = vec![
        "-p".to_owned(),
        "--input-format".to_owned(),
        "stream-json".to_owned(),
        "--output-format".to_owned(),
        "stream-json".to_owned(),
        "--include-partial-messages".to_owned(),
        "--thinking-display".to_owned(),
        "summarized".to_owned(),
        "--verbose".to_owned(),
        "--dangerously-skip-permissions".to_owned(),
        "--permission-mode".to_owned(),
        "bypassPermissions".to_owned(),
        "--setting-sources".to_owned(),
        setting_sources.to_owned(),
    ];
    args.push("--settings".to_owned());
    if restricted {
        args.push(r#"{"disableAllHooks":true,"autoMemoryEnabled":false}"#.to_owned());
        args.push("--disable-slash-commands".to_owned());
    } else {
        args.push(r#"{"autoMemoryEnabled":false}"#.to_owned());
        args.push("--include-hook-events".to_owned());
    }
    if !spec.model.is_empty() {
        args.push("--model".to_owned());
        args.push(spec.model.clone());
    }
    if let Some(effort) = claude_effort_arg(spec.reasoning_effort) {
        args.push("--effort".to_owned());
        args.push(effort.to_owned());
    }
    let beamshift_mcp = spec.effective_beamshift_mcp_config_path()?;
    if spec.tool_policy.disable_tools {
        args.push("--tools".to_owned());
        args.push(String::new());
        args.push("--strict-mcp-config".to_owned());
    } else if spec.tool_policy.read_only {
        args.push("--tools".to_owned());
        args.push("Read,Glob,Grep".to_owned());
        args.push("--allowedTools".to_owned());
        args.push(build_read_only_claude_allowed_tools());
        args.push("--strict-mcp-config".to_owned());
        if let Some(mcp_json) = build_read_only_claude_mcp_config(beamshift_mcp)? {
            args.push("--mcp-config".to_owned());
            args.push(mcp_json);
        }
    } else if let Some(mcp_path) = resolve_mcp_config_path(
        spec.mcp_config_path.as_deref(),
        CC_DESCRIPTOR.mcp_config_env_var,
    ) {
        args.push("--mcp-config".to_owned());
        args.push(mcp_path);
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
    if !prompt_parts.is_empty() {
        args.push("--append-system-prompt".to_owned());
        args.push(prompt_parts.join("\n\n"));
    }
    append_claude_disallowed_tools(&mut args, spec);
    if let Some(resume_id) = &spec.resume_session_id {
        args.push("--resume".to_owned());
        args.push(resume_id.clone());
        if fork_session {
            args.push("--fork-session".to_owned());
        }
    } else if let Some(session_id) = initial_session_id {
        args.push("--session-id".to_owned());
        args.push(session_id.to_owned());
    }
    let configured = command
        .args(args)
        .current_dir(&spec.cwd)
        .env("CLAUDE_CODE_DISABLE_AUTO_MEMORY", "1");
    let configured = apply_beamshift_mcp_config_env(configured, beamshift_mcp)?;
    ChildProcess::spawn(CC_DESCRIPTOR.binary_name, configured, CC_DESCRIPTOR.id)
}

async fn start_claude_session(
    spec: SessionStartSpec,
    program: OsString,
    events: Arc<dyn TurnEventSink>,
    allow_inline_images: bool,
) -> Result<StartedSession, DriverError> {
    let generated_session_id = spec
        .resume_session_id
        .is_none()
        .then(|| Uuid::new_v4().to_string());
    let mut child = spawn_claude_live(
        &program,
        &spec,
        generated_session_id.as_deref(),
        spec.fork_on_resume,
    )?;
    let init_id = "init-1".to_owned();
    let request = ControlRequestOut {
        kind: "control_request",
        request_id: init_id.clone(),
        request: InitializeControlBody {
            subtype: "initialize",
        },
    };
    if let Err(err) = child.send_json(&request) {
        child.terminate().await;
        return Err(err);
    }

    let outcome = match wait_control_response(&mut child, &init_id, None).await {
        Ok(res) => res,
        Err(err) => {
            child.terminate().await;
            return Err(err);
        }
    };
    let (init_models, init_commands) = match outcome.payload {
        Some(data) => (data.models, data.commands),
        None => (Vec::new(), Vec::new()),
    };
    let startup_aliases =
        collect_claude_init_aliases(&init_models, &spec.model, outcome.init_model.as_deref());
    if !startup_aliases.is_empty() {
        events.record_model_aliases(startup_aliases);
    }
    let commands = parse_claude_commands(init_commands);

    let session_id = outcome
        .session_id
        .filter(|sid| !sid.is_empty())
        .or_else(|| spec.resume_session_id.clone())
        .or(generated_session_id)
        .ok_or_else(|| DriverError::Protocol {
            message: "claude session did not yield a session id".to_owned(),
        })?;

    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let actor = ClaudeSessionActor {
        child,
        program,
        events,
        spec,
        session_id: session_id.clone(),
        known_commands: commands.clone(),
        allow_inline_images,
        next_control_id: 2,
        active_turn: None,
        last_reported_model_alias: None,
        background_tasks: ClaudeBackgroundTaskTracker::default(),
        skip_next_synthetic_user_for_notices: false,
    };
    let task = tokio::spawn(actor.run(cmd_rx));
    Ok(StartedSession {
        session_id,
        commands,
        handle: LiveSessionHandle::new(cmd_tx, task),
    })
}

enum OpenBlock {
    Text {
        stream_id: String,
        content: String,
    },
    Thinking {
        stream_id: String,
        content: String,
    },
    ToolCall {
        stream_id: String,
        call_id: String,
        name: String,
        input: String,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BackgroundWaitState {
    Foreground,
    Waiting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ClaudeTurnOrigin {
    Prompt,
    OutOfTurn,
}

#[derive(Default, Deserialize)]
struct ClaudeToolCommandInput {
    #[serde(default, alias = "CommandLine", alias = "Command", alias = "Cmd")]
    command: Option<String>,
    #[serde(default)]
    cmd: Option<String>,
    #[serde(default)]
    description: Option<String>,
    #[serde(default)]
    prompt: Option<String>,
}

impl ClaudeToolCommandInput {
    fn from_recorded(recorded: Option<&(String, String)>) -> Self {
        recorded
            .and_then(|(_, raw)| serde_json::from_str(raw).ok())
            .unwrap_or_default()
    }

    fn explicit_command(&self) -> Option<&str> {
        self.command
            .as_deref()
            .or(self.cmd.as_deref())
            .and_then(non_empty_trimmed)
            .or_else(|| {
                self.description
                    .as_deref()
                    .or(self.prompt.as_deref())
                    .and_then(non_empty_trimmed)
            })
    }
}

fn current_unix_millis() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .ok()
        .and_then(|dur| i64::try_from(dur.as_millis()).ok())
        .unwrap_or(0)
}

fn map_claude_task_type(task_type: Option<&str>) -> Option<&str> {
    let raw = task_type.and_then(non_empty_trimmed)?;
    match raw {
        "local_bash" | "bash" => Some("Bash"),
        "local_agent" | "agent" | "remote_agent" => Some("Agent"),
        other => Some(other),
    }
}

struct TrackedClaudeBackgroundTask {
    task: HarnessBackgroundTask,
    has_explicit_tool_name: bool,
    has_explicit_command: bool,
}

#[derive(Default)]
struct ClaudeBackgroundTaskTracker {
    tasks: BTreeMap<String, TrackedClaudeBackgroundTask>,
    recent_tool_calls: HashMap<String, (String, String)>,
}

impl ClaudeBackgroundTaskTracker {
    fn is_empty(&self) -> bool {
        self.tasks.is_empty()
    }

    fn len(&self) -> usize {
        self.tasks.len()
    }

    fn snapshot(&self) -> Vec<HarnessBackgroundTask> {
        self.tasks
            .values()
            .map(|tracked| tracked.task.clone())
            .collect()
    }

    fn clear_all(&mut self) {
        self.tasks.clear();
        self.recent_tool_calls.clear();
    }

    fn clear_tasks(&mut self) {
        self.tasks.clear();
    }

    fn clear_recent_tool_calls(&mut self) {
        self.recent_tool_calls.clear();
    }

    fn observe_system_event(&mut self, incoming: &ClaudeIncoming) -> bool {
        match incoming.subtype.as_deref() {
            Some("task_started") => {
                let Some(task_id) = incoming.task_id.as_deref().and_then(non_empty_trimmed) else {
                    return false;
                };
                let tracked =
                    build_claude_background_task(task_id, incoming, &self.recent_tool_calls);
                let replaced = self.tasks.insert(task_id.to_owned(), tracked);
                debug!(
                    task_id,
                    replaced = replaced.is_some(),
                    "recorded claude background task start"
                );
                true
            }
            Some("task_progress") => self.apply_task_progress(incoming),
            Some("task_notification") => {
                let Some(task_id) = incoming.task_id.as_deref().and_then(non_empty_trimmed) else {
                    return false;
                };
                let removed = self.tasks.remove(task_id).is_some();
                debug!(
                    task_id,
                    status = incoming.status.as_deref(),
                    removed,
                    "processed claude background task notification"
                );
                removed
            }
            _ => false,
        }
    }

    fn apply_task_progress(&mut self, incoming: &ClaudeIncoming) -> bool {
        let Some(task_id) = incoming.task_id.as_deref().and_then(non_empty_trimmed) else {
            return false;
        };
        if let Some(existing) = self.tasks.get_mut(task_id) {
            let mut changed = false;
            if existing.task.call_id.is_none()
                && let Some(call_id) = incoming.tool_use_id.as_deref().and_then(non_empty_trimmed)
            {
                existing.task.call_id = Some(call_id.to_owned());
                changed = true;
            }
            let recorded = existing
                .task
                .call_id
                .as_deref()
                .and_then(|id| self.recent_tool_calls.get(id));
            if !existing.has_explicit_tool_name
                && let Some(better_tool) = recorded
                    .and_then(|(name, _)| non_empty_trimmed(name))
                    .or_else(|| map_claude_task_type(incoming.task_type.as_deref()))
                    .or_else(|| {
                        incoming
                            .last_tool_name
                            .as_deref()
                            .and_then(non_empty_trimmed)
                    })
            {
                better_tool.clone_into(&mut existing.task.tool_name);
                existing.has_explicit_tool_name = true;
                changed = true;
            }
            if !existing.has_explicit_command {
                let parsed_input = ClaudeToolCommandInput::from_recorded(recorded);
                let explicit_command = parsed_input
                    .explicit_command()
                    .or_else(|| incoming.description.as_deref().and_then(non_empty_trimmed));
                if let Some(desc) = explicit_command {
                    desc.clone_into(&mut existing.task.full_command);
                    first_non_empty_line(desc)
                        .unwrap_or(desc)
                        .clone_into(&mut existing.task.command);
                    existing.has_explicit_command = true;
                    changed = true;
                }
            }
            return changed;
        }
        let tracked = build_claude_background_task(task_id, incoming, &self.recent_tool_calls);
        drop(self.tasks.insert(task_id.to_owned(), tracked));
        true
    }
}

fn build_claude_background_task(
    task_id: &str,
    incoming: &ClaudeIncoming,
    recent_tool_calls: &HashMap<String, (String, String)>,
) -> TrackedClaudeBackgroundTask {
    let call_id = incoming
        .tool_use_id
        .as_deref()
        .and_then(non_empty_trimmed)
        .map(str::to_owned);
    let recorded = call_id.as_deref().and_then(|id| recent_tool_calls.get(id));
    let parsed_input = ClaudeToolCommandInput::from_recorded(recorded);
    let mapped_type = map_claude_task_type(incoming.task_type.as_deref());
    let explicit_tool_name = recorded
        .and_then(|(name, _)| non_empty_trimmed(name))
        .or(mapped_type)
        .or_else(|| {
            incoming
                .last_tool_name
                .as_deref()
                .and_then(non_empty_trimmed)
        });
    let has_explicit_tool_name = explicit_tool_name.is_some();
    let tool_name = explicit_tool_name.unwrap_or("Task").to_owned();
    let explicit_command = parsed_input
        .explicit_command()
        .or_else(|| incoming.description.as_deref().and_then(non_empty_trimmed));
    let has_explicit_command = explicit_command.is_some();
    let full_command = explicit_command
        .or(mapped_type)
        .unwrap_or(task_id)
        .to_owned();
    let command = first_non_empty_line(&full_command)
        .unwrap_or(&full_command)
        .to_owned();
    TrackedClaudeBackgroundTask {
        task: HarnessBackgroundTask {
            id: task_id.to_owned(),
            call_id,
            tool_name,
            command,
            full_command,
            started_at_ms: current_unix_millis(),
        },
        has_explicit_tool_name,
        has_explicit_command,
    }
}

struct ActiveClaudeTurn {
    turn_id: String,
    cancel_requested: bool,
    open_blocks: BTreeMap<usize, OpenBlock>,
    saw_stream_events: bool,
    steer_epoch: u64,
    background_wait: BackgroundWaitState,
    origin: ClaudeTurnOrigin,
}

impl ActiveClaudeTurn {
    fn new(turn_id: String) -> Self {
        Self {
            turn_id,
            cancel_requested: false,
            open_blocks: BTreeMap::new(),
            saw_stream_events: false,
            steer_epoch: 0,
            background_wait: BackgroundWaitState::Foreground,
            origin: ClaudeTurnOrigin::Prompt,
        }
    }

    fn new_out_of_turn(turn_id: String, background_wait: BackgroundWaitState) -> Self {
        Self {
            turn_id,
            cancel_requested: false,
            open_blocks: BTreeMap::new(),
            saw_stream_events: false,
            steer_epoch: 0,
            background_wait,
            origin: ClaudeTurnOrigin::OutOfTurn,
        }
    }

    const fn is_waiting_for_background(&self) -> bool {
        matches!(self.background_wait, BackgroundWaitState::Waiting)
    }

    const fn is_out_of_turn(&self) -> bool {
        matches!(self.origin, ClaudeTurnOrigin::OutOfTurn)
    }

    fn resume_from_background_if_waiting(&mut self, events: &dyn TurnEventSink) {
        if self.is_waiting_for_background() {
            self.background_wait = BackgroundWaitState::Foreground;
            emit_turn_event(
                events,
                &self.turn_id,
                HarnessTurnEvent::TurnResumedFromBackground,
            );
        }
    }

    fn stream_id(&self, kind: &str, index: usize) -> String {
        if self.steer_epoch == 0 {
            format!("{}-{kind}-{index}", self.turn_id)
        } else {
            format!("{}-{kind}-{index}-s{}", self.turn_id, self.steer_epoch)
        }
    }

    fn flush_all(
        &mut self,
        events: &dyn TurnEventSink,
        recent_tool_calls: &mut HashMap<String, (String, String)>,
    ) {
        let blocks = std::mem::take(&mut self.open_blocks);
        for (_, block) in blocks {
            emit_block_end(&self.turn_id, block, events, recent_tool_calls);
        }
    }

    fn flush_streams_for_steer(
        &mut self,
        events: &dyn TurnEventSink,
        recent_tool_calls: &mut HashMap<String, (String, String)>,
    ) {
        let flush_indices: Vec<usize> = self
            .open_blocks
            .iter()
            .filter_map(|(&index, block)| match block {
                OpenBlock::Text { content, .. } if !content.is_empty() => Some(index),
                OpenBlock::Thinking { content, .. } if !content.trim().is_empty() => Some(index),
                OpenBlock::Text { .. }
                | OpenBlock::Thinking { .. }
                | OpenBlock::ToolCall { .. } => None,
            })
            .collect();
        for index in flush_indices {
            if let Some(block) = self.open_blocks.remove(&index) {
                emit_block_end(&self.turn_id, block, events, recent_tool_calls);
            }
        }
        self.steer_epoch = self.steer_epoch.saturating_add(1);
    }

    fn handle_stream_event(
        &mut self,
        event: ClaudeStreamEvent,
        events: &dyn TurnEventSink,
        recent_tool_calls: &mut HashMap<String, (String, String)>,
    ) {
        let index = event.index.unwrap_or(0);
        self.saw_stream_events = true;
        match event.kind.as_str() {
            "content_block_start" => {
                if let Some(block) = event.content_block {
                    self.handle_content_block_start(index, block, events, recent_tool_calls);
                }
            }
            "content_block_delta" => {
                if let Some(delta) = event.delta {
                    self.handle_content_block_delta(index, delta, events);
                }
            }
            "content_block_stop" => {
                if let Some(block) = self.open_blocks.remove(&index) {
                    emit_block_end(&self.turn_id, block, events, recent_tool_calls);
                }
            }
            _ => {}
        }
    }

    fn handle_content_block_start(
        &mut self,
        index: usize,
        block: ClaudeContentBlock,
        events: &dyn TurnEventSink,
        recent_tool_calls: &mut HashMap<String, (String, String)>,
    ) {
        let open = match block.kind.as_str() {
            "text" => {
                let stream_id = self.stream_id("text", index);
                let initial = block.text.unwrap_or_default();
                emit_turn_event(
                    events,
                    &self.turn_id,
                    HarnessTurnEvent::TextStart {
                        stream_id: stream_id.clone(),
                    },
                );
                if !initial.is_empty() {
                    emit_turn_event(
                        events,
                        &self.turn_id,
                        HarnessTurnEvent::TextDelta {
                            stream_id: stream_id.clone(),
                            delta: initial.clone(),
                        },
                    );
                }
                OpenBlock::Text {
                    stream_id,
                    content: initial,
                }
            }
            "thinking" => {
                let stream_id = self.stream_id("thinking", index);
                let initial = block.thinking.unwrap_or_default();
                let open = OpenBlock::Thinking {
                    stream_id,
                    content: String::new(),
                };
                if let Some(previous) = self.open_blocks.insert(index, open) {
                    emit_block_end(&self.turn_id, previous, events, recent_tool_calls);
                }
                self.append_thinking_delta(index, &initial, events);
                return;
            }
            "tool_use" => {
                let stream_id = format!("{}-tool-{index}", self.turn_id);
                let call_id = block
                    .id
                    .unwrap_or_else(|| format!("{}-call-{index}", self.turn_id));
                let name = block.name.unwrap_or_else(|| "tool".to_owned());
                let input = block
                    .input
                    .and_then(|val| {
                        (!val.as_object().is_some_and(serde_json::Map::is_empty))
                            .then(|| serde_json::to_string(&val).ok())
                            .flatten()
                    })
                    .unwrap_or_default();
                emit_turn_event(
                    events,
                    &self.turn_id,
                    HarnessTurnEvent::ToolCallStart {
                        stream_id: stream_id.clone(),
                        call_id: call_id.clone(),
                        name: name.clone(),
                    },
                );
                OpenBlock::ToolCall {
                    stream_id,
                    call_id,
                    name,
                    input,
                }
            }
            _ => return,
        };
        if let Some(previous) = self.open_blocks.insert(index, open) {
            emit_block_end(&self.turn_id, previous, events, recent_tool_calls);
        }
    }

    fn handle_content_block_delta(
        &mut self,
        index: usize,
        delta: ClaudeDelta,
        events: &dyn TurnEventSink,
    ) {
        if delta.kind == "thinking_delta" {
            if let Some(thinking) = delta.thinking {
                if !self.open_blocks.contains_key(&index) {
                    let stream_id = self.stream_id("thinking", index);
                    let inserted = self.open_blocks.insert(
                        index,
                        OpenBlock::Thinking {
                            stream_id,
                            content: String::new(),
                        },
                    );
                    debug_assert!(inserted.is_none());
                }
                self.append_thinking_delta(index, &thinking, events);
            }
            return;
        }
        if delta.kind == "text_delta" && !self.open_blocks.contains_key(&index) {
            if let Some(text) = delta.text
                && !text.is_empty()
            {
                let stream_id = self.stream_id("text", index);
                emit_turn_event(
                    events,
                    &self.turn_id,
                    HarnessTurnEvent::TextStart {
                        stream_id: stream_id.clone(),
                    },
                );
                emit_turn_event(
                    events,
                    &self.turn_id,
                    HarnessTurnEvent::TextDelta {
                        stream_id: stream_id.clone(),
                        delta: text.clone(),
                    },
                );
                let inserted = self.open_blocks.insert(
                    index,
                    OpenBlock::Text {
                        stream_id,
                        content: text,
                    },
                );
                debug_assert!(inserted.is_none());
            }
            return;
        }
        let Some(open_block) = self.open_blocks.get_mut(&index) else {
            return;
        };
        match (open_block, delta.kind.as_str()) {
            (OpenBlock::Text { stream_id, content }, "text_delta") => {
                if let Some(text) = delta.text {
                    content.push_str(&text);
                    emit_turn_event(
                        events,
                        &self.turn_id,
                        HarnessTurnEvent::TextDelta {
                            stream_id: stream_id.clone(),
                            delta: text,
                        },
                    );
                }
            }
            (
                OpenBlock::ToolCall {
                    stream_id,
                    call_id,
                    input,
                    ..
                },
                "input_json_delta",
            ) => {
                if let Some(partial) = delta.partial_json {
                    input.push_str(&partial);
                    emit_turn_event(
                        events,
                        &self.turn_id,
                        HarnessTurnEvent::ToolCallDelta {
                            stream_id: stream_id.clone(),
                            call_id: call_id.clone(),
                            delta: partial,
                        },
                    );
                }
            }
            _ => {}
        }
    }

    fn append_thinking_delta(&mut self, index: usize, delta: &str, events: &dyn TurnEventSink) {
        if delta.is_empty() {
            return;
        }
        let Some(OpenBlock::Thinking { stream_id, content }) = self.open_blocks.get_mut(&index)
        else {
            return;
        };
        let was_visible = !content.trim().is_empty();
        content.push_str(delta);
        let is_visible = !content.trim().is_empty();
        if !was_visible && is_visible {
            emit_turn_event(
                events,
                &self.turn_id,
                HarnessTurnEvent::ThinkingStart {
                    stream_id: stream_id.clone(),
                },
            );
            emit_turn_event(
                events,
                &self.turn_id,
                HarnessTurnEvent::ThinkingDelta {
                    stream_id: stream_id.clone(),
                    delta: content.clone(),
                },
            );
        } else if was_visible {
            emit_turn_event(
                events,
                &self.turn_id,
                HarnessTurnEvent::ThinkingDelta {
                    stream_id: stream_id.clone(),
                    delta: delta.to_owned(),
                },
            );
        }
    }
}

fn emit_turn_event(events: &dyn TurnEventSink, turn_id: &str, event: HarnessTurnEvent) {
    events.emit(DriverTurnEvent {
        turn_id: turn_id.to_owned(),
        event,
    });
}

fn emit_block_end(
    turn_id: &str,
    block: OpenBlock,
    events: &dyn TurnEventSink,
    recent_tool_calls: &mut HashMap<String, (String, String)>,
) {
    let event = match block {
        OpenBlock::Text { stream_id, content } => HarnessTurnEvent::TextEnd { stream_id, content },
        OpenBlock::Thinking { stream_id, content } => {
            if content.trim().is_empty() {
                return;
            }
            HarnessTurnEvent::ThinkingEnd { stream_id, content }
        }
        OpenBlock::ToolCall {
            call_id,
            name,
            input,
            ..
        } => {
            drop(recent_tool_calls.insert(call_id.clone(), (name.clone(), input.clone())));
            HarnessTurnEvent::ToolCallEnd {
                call_id,
                name,
                input,
            }
        }
    };
    emit_turn_event(events, turn_id, event);
}

struct ClaudeSessionActor {
    child: ChildProcess,
    program: OsString,
    events: Arc<dyn TurnEventSink>,
    spec: SessionStartSpec,
    session_id: String,
    known_commands: Vec<SlashCommandDescriptor>,
    allow_inline_images: bool,
    next_control_id: u64,
    active_turn: Option<ActiveClaudeTurn>,
    last_reported_model_alias: Option<(String, String)>,
    background_tasks: ClaudeBackgroundTaskTracker,
    skip_next_synthetic_user_for_notices: bool,
}

impl ClaudeSessionActor {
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
                            self.fail_active_turn("claude process exited unexpectedly".to_owned());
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
                self.background_tasks.clear_all();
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
        requested_turn_id: &str,
    ) -> Result<(), DriverError> {
        let turn_id = self
            .active_turn
            .as_ref()
            .map_or(requested_turn_id, |turn| turn.turn_id.as_str())
            .to_owned();
        let next_model = model.filter(|value| !value.is_empty() && value != &self.spec.model);
        if let Some(effort) = reasoning_effort
            && effort != self.spec.reasoning_effort
        {
            let mut resumed_spec = self.spec.clone();
            resumed_spec.reasoning_effort = effort;
            if let Some(model) = next_model {
                resumed_spec.model = model;
            }
            resumed_spec.resume_session_id = Some(self.session_id.clone());
            self.restart_with_spec(resumed_spec, false, Some(&turn_id))
                .await?;
        } else if let Some(model) = next_model {
            let req_id = self.alloc_control_id();
            let control = ControlRequestOut {
                kind: "control_request",
                request_id: req_id.clone(),
                request: SetModelControlBody {
                    subtype: "set_model",
                    model: model.clone(),
                },
            };
            self.child.send_json(&control)?;
            let outcome =
                wait_control_response(&mut self.child, &req_id, Some(&mut self.background_tasks))
                    .await?;
            if let Some(sid) = outcome.session_id {
                self.update_session_id(sid, Some(&turn_id));
            }
            self.spec.model = model;
            self.observe_runtime_model(outcome.init_model.as_deref());
        }
        Ok(())
    }

    fn finish_oob_turn(&mut self) {
        if self
            .active_turn
            .as_ref()
            .is_some_and(ActiveClaudeTurn::is_out_of_turn)
            && let Some(mut turn) = self.active_turn.take()
        {
            turn.flush_all(
                self.events.as_ref(),
                &mut self.background_tasks.recent_tool_calls,
            );
            emit_turn_event(
                self.events.as_ref(),
                &turn.turn_id,
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            );
        }
    }

    fn ensure_turn_can_start(&self) -> Result<(), DriverError> {
        if self
            .active_turn
            .as_ref()
            .is_none_or(|turn| turn.is_out_of_turn() && turn.is_waiting_for_background())
        {
            Ok(())
        } else {
            Err(DriverError::TurnAlreadyRunning)
        }
    }

    fn hand_off_to_prompt_turn(
        &mut self,
        turn_id: String,
        user_msg: &UserMessageOut,
    ) -> Result<(), DriverError> {
        self.child.send_json(user_msg)?;
        self.finish_oob_turn();
        if !self.background_tasks.is_empty() {
            self.emit_background_tasks_updated(&turn_id);
        }
        self.active_turn = Some(ActiveClaudeTurn::new(turn_id));
        Ok(())
    }

    fn reconcile_waiting_oob_turn(&mut self) {
        let Some(turn_id) = self.active_turn.as_ref().map(|turn| turn.turn_id.clone()) else {
            if !self.background_tasks.is_empty() {
                self.open_waiting_oob_turn();
            }
            return;
        };
        self.emit_background_tasks_updated(&turn_id);
        if self.background_tasks.is_empty() {
            self.finish_oob_turn();
            self.background_tasks.clear_recent_tool_calls();
        }
    }

    fn emit_background_tasks_updated(&self, turn_id: &str) {
        let tasks = self.background_tasks.snapshot();
        emit_turn_event(
            self.events.as_ref(),
            turn_id,
            HarnessTurnEvent::BackgroundTasksUpdated { tasks },
        );
    }

    fn open_waiting_oob_turn(&mut self) {
        let oob_id = format!("{OUT_OF_TURN_ID_PREFIX}{}", Uuid::new_v4());
        self.active_turn = Some(ActiveClaudeTurn::new_out_of_turn(
            oob_id.clone(),
            BackgroundWaitState::Waiting,
        ));
        self.emit_background_tasks_updated(&oob_id);
        emit_turn_event(
            self.events.as_ref(),
            &oob_id,
            HarnessTurnEvent::TurnWaitingForBackground,
        );
    }

    fn ensure_foreground_turn(&mut self) {
        if let Some(turn) = self.active_turn.as_mut() {
            turn.resume_from_background_if_waiting(self.events.as_ref());
            return;
        }
        let turn_id = format!("{OUT_OF_TURN_ID_PREFIX}{}", Uuid::new_v4());
        self.active_turn = Some(ActiveClaudeTurn::new_out_of_turn(
            turn_id.clone(),
            BackgroundWaitState::Foreground,
        ));
        if !self.background_tasks.is_empty() {
            self.emit_background_tasks_updated(&turn_id);
        }
    }

    async fn start_turn(&mut self, request: TurnRequest) -> Result<(), DriverError> {
        self.ensure_turn_can_start()?;
        let outcome = self.dispatch_turn(request).await;
        if outcome.is_err() {
            self.reconcile_waiting_oob_turn();
        }
        outcome
    }

    async fn dispatch_turn(&mut self, request: TurnRequest) -> Result<(), DriverError> {
        self.apply_model_and_effort(request.model, request.reasoning_effort, &request.turn_id)
            .await?;

        let prepared = prepare_turn_attachments(
            self.spec.attachments_root_path(),
            &request.attachments,
            self.allow_inline_images,
        )
        .await;
        let user_msg = build_user_message(&request.prompt, prepared);
        self.hand_off_to_prompt_turn(request.turn_id, &user_msg)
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
            self.spec.attachments_root_path(),
            &request.attachments,
            self.allow_inline_images,
        )
        .await;
        if self
            .active_turn
            .as_ref()
            .is_none_or(|turn| turn.turn_id != request.turn_id || turn.cancel_requested)
        {
            return Err(DriverError::NoActiveTurn);
        }
        let user_msg = build_user_message(&request.prompt, prepared);
        self.child.send_json(&user_msg)?;
        let flushed_seq = if let Some(turn) = self.active_turn.as_mut() {
            turn.flush_streams_for_steer(
                self.events.as_ref(),
                &mut self.background_tasks.recent_tool_calls,
            );
            turn.resume_from_background_if_waiting(self.events.as_ref());
            self.events.current_event_seq(&turn.turn_id)
        } else {
            None
        };
        Ok(flushed_seq)
    }

    async fn start_command(&mut self, request: SlashCommandRequest) -> Result<(), DriverError> {
        self.ensure_turn_can_start()?;
        let command_name =
            validate_advertised_command(&self.spec.harness, &request.name, &self.known_commands)?;
        let outcome = self.dispatch_command(&command_name, request).await;
        if outcome.is_err() {
            self.reconcile_waiting_oob_turn();
        }
        outcome
    }

    async fn dispatch_command(
        &mut self,
        command_name: &str,
        request: SlashCommandRequest,
    ) -> Result<(), DriverError> {
        self.apply_model_and_effort(request.model, request.reasoning_effort, &request.turn_id)
            .await?;
        let text = format_slash_command_prompt(command_name, &request.args);
        let user_msg = UserMessageOut {
            kind: "user",
            message: UserMessagePayload {
                role: "user",
                content: vec![UserContentBlock::Text { text }],
            },
        };
        self.hand_off_to_prompt_turn(request.turn_id, &user_msg)
    }

    fn cancel_turn(&mut self, turn_id: &str) -> Result<(), DriverError> {
        let Some(turn) = &mut self.active_turn else {
            return Ok(());
        };
        if turn.turn_id != turn_id {
            return Ok(());
        }
        let was_waiting = turn.is_waiting_for_background();
        let already_cancelled = turn.cancel_requested;
        turn.cancel_requested = true;
        let req_id = self.alloc_control_id();
        let control = ControlRequestOut {
            kind: "control_request",
            request_id: req_id,
            request: InterruptControlBody {
                subtype: "interrupt",
            },
        };
        if was_waiting {
            if let Err(err) = self.child.send_json(&control) {
                warn!(
                    error = %err,
                    "claude interrupt control_request failed while waiting for background"
                );
            }
            if let Some(mut waiting_turn) = self.active_turn.take() {
                waiting_turn.flush_all(
                    self.events.as_ref(),
                    &mut self.background_tasks.recent_tool_calls,
                );
                if !self.background_tasks.is_empty() {
                    self.background_tasks.clear_tasks();
                    self.emit_background_tasks_updated(&waiting_turn.turn_id);
                }
                self.background_tasks.clear_recent_tool_calls();
                emit_turn_event(
                    self.events.as_ref(),
                    &waiting_turn.turn_id,
                    HarnessTurnEvent::TurnCompleted { cancelled: true },
                );
            }
            return Ok(());
        }
        if let Err(err) = self.child.send_json(&control) {
            warn!(error = %err, "claude interrupt control_request failed; sending SIGINT");
            self.child.send_sigint()?;
            return Ok(());
        }
        if already_cancelled {
            self.child.send_sigint()?;
        }
        Ok(())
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
                harness: self.spec.harness.clone(),
                reason: "forking at a specific entry id is not supported",
            });
        }
        let resume_id = if source_session_id.is_empty() {
            self.session_id.clone()
        } else {
            source_session_id
        };
        let mut forked_spec = self.spec.clone();
        forked_spec.resume_session_id = Some(resume_id);
        self.restart_with_spec(forked_spec, true, None).await?;
        Ok(self.session_id.clone())
    }

    async fn restart_with_spec(
        &mut self,
        next_spec: SessionStartSpec,
        fork_session: bool,
        turn_id: Option<&str>,
    ) -> Result<(), DriverError> {
        let mut new_child = spawn_claude_live(&self.program, &next_spec, None, fork_session)?;
        let req_id = self.alloc_control_id();
        let control = ControlRequestOut {
            kind: "control_request",
            request_id: req_id.clone(),
            request: InitializeControlBody {
                subtype: "initialize",
            },
        };
        if let Err(err) = new_child.send_json(&control) {
            new_child.terminate().await;
            return Err(err);
        }
        let outcome = match wait_control_response(&mut new_child, &req_id, None).await {
            Ok(res) => res,
            Err(err) => {
                new_child.terminate().await;
                return Err(err);
            }
        };
        let mut old_child = std::mem::replace(&mut self.child, new_child);
        old_child.terminate().await;
        self.background_tasks.clear_all();
        self.spec = next_spec;
        let (init_models, init_commands) = match outcome.payload {
            Some(data) => (data.models, data.commands),
            None => (Vec::new(), Vec::new()),
        };
        let startup_aliases = collect_claude_init_aliases(
            &init_models,
            &self.spec.model,
            outcome.init_model.as_deref(),
        );
        if !startup_aliases.is_empty() {
            self.events.record_model_aliases(startup_aliases);
        }
        let updated_commands = parse_claude_commands(init_commands);
        if updated_commands != self.known_commands {
            self.known_commands.clone_from(&updated_commands);
            self.events.update_commands(updated_commands);
        }
        if let Some(sid) = outcome.session_id {
            self.update_session_id(sid, turn_id);
        }
        Ok(())
    }

    fn update_session_id(&mut self, sid: String, turn_id: Option<&str>) {
        if sid.is_empty() || sid == self.session_id {
            return;
        }
        self.session_id.clone_from(&sid);
        if let Some(tid) = turn_id {
            emit_turn_event(
                self.events.as_ref(),
                tid,
                HarnessTurnEvent::SessionUpdated { session_id: sid },
            );
        }
    }

    async fn compact_session(
        &mut self,
        instructions: Option<String>,
    ) -> Result<String, DriverError> {
        if self.active_turn.is_some() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        let prompt = match instructions {
            Some(extra) if !extra.trim().is_empty() => format!("/compact {}", extra.trim()),
            _ => "/compact".to_owned(),
        };
        let user_msg = UserMessageOut {
            kind: "user",
            message: UserMessagePayload {
                role: "user",
                content: vec![UserContentBlock::Text { text: prompt }],
            },
        };
        self.child.send_json(&user_msg)?;

        let mut saw_compact_boundary = false;
        let mut compact_summary = String::new();
        let mut streamed_summary = String::new();
        loop {
            let Some(line_result) = self.child.recv_line().await else {
                return Err(DriverError::Protocol {
                    message: "claude closed stdout during compact".to_owned(),
                });
            };
            let line = line_result?;
            if line.trim().is_empty() {
                continue;
            }
            let incoming: ClaudeIncoming = match serde_json::from_str(&line) {
                Ok(msg) => msg,
                Err(err) => {
                    warn!(error = %err, "ignoring non-json claude stdout line during compact");
                    continue;
                }
            };
            if let Some(sid) = incoming.session_id.clone() {
                self.update_session_id(sid, None);
            }
            if incoming.kind == "system" {
                if self.background_tasks.observe_system_event(&incoming) {
                    debug!(
                        active_background_tasks = self.background_tasks.len(),
                        "updated claude background tasks during compact"
                    );
                }
                if incoming.subtype.as_deref() == Some("compact_boundary") {
                    saw_compact_boundary = true;
                }
            } else if saw_compact_boundary
                && incoming.kind == "user"
                && incoming.is_synthetic
                && !incoming.is_replay
                && let Some(message) = incoming.message
            {
                let text = message.content.into_text();
                if !text.trim().is_empty() && !text.contains("<local-command-stdout>") {
                    compact_summary = text;
                }
            } else if saw_compact_boundary
                && incoming.kind == "stream_event"
                && let Some(event) = incoming.event
                && event.kind == "content_block_delta"
                && let Some(delta) = event.delta
                && let Some(text) = delta.text
            {
                streamed_summary.push_str(&text);
            } else if incoming.kind == "result" {
                if incoming.is_error == Some(true) {
                    let message = incoming
                        .result
                        .filter(|msg| !msg.is_empty())
                        .or_else(|| {
                            (!incoming.errors.is_empty()).then(|| incoming.errors.join("; "))
                        })
                        .unwrap_or_else(|| "claude compact failed".to_owned());
                    return Err(DriverError::Protocol { message });
                }
                if !compact_summary.trim().is_empty() {
                    return Ok(compact_summary);
                }
                if !streamed_summary.trim().is_empty() {
                    return Ok(streamed_summary);
                }
                return Err(DriverError::Protocol {
                    message: "claude compact did not produce a summary".to_owned(),
                });
            }
        }
    }

    fn handle_system_event(&mut self, incoming: &ClaudeIncoming) {
        match incoming.subtype.as_deref() {
            Some("init") => {
                self.observe_runtime_model(incoming.model.as_deref());
            }
            Some("task_started") => {
                if self.background_tasks.observe_system_event(incoming) {
                    if let Some(turn_id) = self.active_turn.as_ref().map(|t| t.turn_id.clone()) {
                        self.emit_background_tasks_updated(&turn_id);
                    } else {
                        self.open_waiting_oob_turn();
                    }
                }
            }
            Some("task_progress") => {
                if self.background_tasks.observe_system_event(incoming)
                    && let Some(turn_id) = self.active_turn.as_ref().map(|t| t.turn_id.clone())
                {
                    self.emit_background_tasks_updated(&turn_id);
                }
            }
            Some("task_notification") => {
                let removed = self.background_tasks.observe_system_event(incoming);
                if removed
                    && let Some(turn_id) = self.active_turn.as_ref().map(|t| t.turn_id.clone())
                {
                    self.emit_background_tasks_updated(&turn_id);
                }
                if self.background_tasks.is_empty()
                    && self
                        .active_turn
                        .as_ref()
                        .is_some_and(ActiveClaudeTurn::is_waiting_for_background)
                    && let Some(mut turn) = self.active_turn.take()
                {
                    turn.flush_all(
                        self.events.as_ref(),
                        &mut self.background_tasks.recent_tool_calls,
                    );
                    self.background_tasks.clear_recent_tool_calls();
                    emit_turn_event(
                        self.events.as_ref(),
                        &turn.turn_id,
                        HarnessTurnEvent::TurnCompleted { cancelled: false },
                    );
                }
            }
            Some("hook_response") => {
                emit_claude_hook_response_notice(
                    incoming,
                    self.active_turn.as_ref(),
                    self.events.as_ref(),
                );
            }
            _ => {
                if incoming.subtype.as_deref() == Some("compact_boundary") {
                    self.skip_next_synthetic_user_for_notices = true;
                }
                emit_claude_compaction_event(
                    incoming,
                    self.active_turn.as_mut(),
                    self.events.as_ref(),
                    &mut self.background_tasks.recent_tool_calls,
                );
            }
        }
    }

    fn handle_stdout_line(&mut self, line: &str) {
        let mut incoming: ClaudeIncoming = match serde_json::from_str(line) {
            Ok(msg) => msg,
            Err(err) => {
                warn!(error = %err, "failed to parse claude stream-json line");
                return;
            }
        };

        if let Some(sid) = incoming.session_id.take() {
            let active_turn_id = self.active_turn.as_ref().map(|turn| turn.turn_id.clone());
            self.update_session_id(sid, active_turn_id.as_deref());
        }

        match incoming.kind.as_str() {
            "system" => {
                self.handle_system_event(&incoming);
            }
            "stream_event" => {
                if let Some(event) = incoming.event {
                    if event.kind == "message_start" {
                        let resolved = event
                            .message
                            .as_ref()
                            .and_then(|meta| meta.model.as_deref());
                        self.observe_runtime_model(resolved);
                    }
                    self.ensure_foreground_turn();
                    self.handle_stream_event(event);
                }
            }
            "user" => {
                if let Some(message) = incoming.message {
                    let skip_vm_notice =
                        if incoming.is_synthetic && self.skip_next_synthetic_user_for_notices {
                            self.skip_next_synthetic_user_for_notices = false;
                            true
                        } else {
                            false
                        };
                    if is_substantive_claude_user_message(
                        &message,
                        incoming.is_replay,
                        skip_vm_notice,
                    ) {
                        self.ensure_foreground_turn();
                    }
                    self.handle_user_message(message, incoming.is_replay, skip_vm_notice);
                }
            }
            "assistant" => {
                if let Some(message) = incoming.message {
                    self.observe_runtime_model(message.model.as_deref());
                    let is_placeholder = message
                        .model
                        .as_deref()
                        .and_then(non_empty_trimmed)
                        .is_some_and(beamshift_contracts::is_placeholder_model_id);
                    if !is_placeholder {
                        self.ensure_foreground_turn();
                    }
                    self.handle_assistant_fallback(message);
                }
            }
            "result" => {
                self.handle_result(
                    incoming.subtype.as_deref(),
                    incoming.is_error,
                    incoming.result,
                    &incoming.errors,
                    incoming.queued_turn_count,
                );
            }
            _ => {}
        }
    }

    fn handle_stream_event(&mut self, event: ClaudeStreamEvent) {
        if let Some(turn) = &mut self.active_turn {
            turn.handle_stream_event(
                event,
                self.events.as_ref(),
                &mut self.background_tasks.recent_tool_calls,
            );
        }
    }

    fn handle_user_message(
        &mut self,
        message: ClaudeMessageBody,
        is_replay: bool,
        skip_vm_notice: bool,
    ) {
        let Some(turn) = &self.active_turn else {
            return;
        };
        emit_claude_user_message_events(
            message,
            is_replay,
            skip_vm_notice,
            &turn.turn_id,
            self.events.as_ref(),
        );
    }

    fn handle_assistant_fallback(&mut self, message: ClaudeMessageBody) {
        let Some(turn) = &self.active_turn else {
            return;
        };
        if turn.saw_stream_events {
            return;
        }
        if message
            .model
            .as_deref()
            .and_then(non_empty_trimmed)
            .is_some_and(beamshift_contracts::is_placeholder_model_id)
        {
            return;
        }
        for (idx, block) in message.content.into_blocks().into_iter().enumerate() {
            if block.kind == "text"
                && let Some(text) = block.text
            {
                let stream_id = turn.stream_id("text", idx);
                emit_turn_event(
                    self.events.as_ref(),
                    &turn.turn_id,
                    HarnessTurnEvent::TextStart {
                        stream_id: stream_id.clone(),
                    },
                );
                emit_turn_event(
                    self.events.as_ref(),
                    &turn.turn_id,
                    HarnessTurnEvent::TextDelta {
                        stream_id: stream_id.clone(),
                        delta: text.clone(),
                    },
                );
                emit_turn_event(
                    self.events.as_ref(),
                    &turn.turn_id,
                    HarnessTurnEvent::TextEnd {
                        stream_id,
                        content: text,
                    },
                );
            }
        }
    }

    fn handle_result(
        &mut self,
        subtype: Option<&str>,
        is_error: Option<bool>,
        result: Option<String>,
        errors: &[String],
        queued_turn_count: Option<u64>,
    ) {
        let Some(turn) = self.active_turn.as_mut() else {
            return;
        };
        let cancelled = turn.cancel_requested || subtype == Some("interrupted");
        if is_error != Some(true) && !cancelled && queued_turn_count.unwrap_or(0) > 0 {
            turn.flush_all(
                self.events.as_ref(),
                &mut self.background_tasks.recent_tool_calls,
            );
            turn.saw_stream_events = false;
            return;
        }
        if is_error != Some(true) && !cancelled && !self.background_tasks.is_empty() {
            turn.flush_all(
                self.events.as_ref(),
                &mut self.background_tasks.recent_tool_calls,
            );
            turn.saw_stream_events = false;
            if !turn.is_waiting_for_background() {
                turn.background_wait = BackgroundWaitState::Waiting;
                emit_turn_event(
                    self.events.as_ref(),
                    &turn.turn_id,
                    HarnessTurnEvent::TurnWaitingForBackground,
                );
            }
            return;
        }
        if cancelled && !self.background_tasks.is_empty() {
            self.background_tasks.clear_tasks();
            let turn_id = turn.turn_id.clone();
            self.emit_background_tasks_updated(&turn_id);
        }
        let Some(mut turn) = self.active_turn.take() else {
            return;
        };
        turn.flush_all(
            self.events.as_ref(),
            &mut self.background_tasks.recent_tool_calls,
        );
        if self.background_tasks.is_empty() {
            self.background_tasks.clear_recent_tool_calls();
        }
        let is_error_result = is_error == Some(true) && !cancelled;
        let event = if is_error_result {
            let message = result
                .filter(|msg| !msg.is_empty())
                .or_else(|| (!errors.is_empty()).then(|| errors.join("; ")))
                .unwrap_or_else(|| "claude turn failed".to_owned());
            HarnessTurnEvent::TurnFailed { message }
        } else {
            HarnessTurnEvent::TurnCompleted { cancelled }
        };
        emit_turn_event(self.events.as_ref(), &turn.turn_id, event);
        if is_error_result && !self.background_tasks.is_empty() {
            self.open_waiting_oob_turn();
        }
    }

    fn fail_active_turn(&mut self, message: String) {
        if let Some(mut turn) = self.active_turn.take() {
            turn.flush_all(
                self.events.as_ref(),
                &mut self.background_tasks.recent_tool_calls,
            );
            if !self.background_tasks.is_empty() {
                self.background_tasks.clear_tasks();
                self.emit_background_tasks_updated(&turn.turn_id);
            }
            self.background_tasks.clear_recent_tool_calls();
            emit_turn_event(
                self.events.as_ref(),
                &turn.turn_id,
                HarnessTurnEvent::TurnFailed { message },
            );
        } else {
            self.background_tasks.clear_all();
        }
    }

    fn observe_runtime_model(&mut self, resolved_model: Option<&str>) {
        let Some(resolved) = resolved_model.and_then(non_empty_trimmed) else {
            return;
        };
        if beamshift_contracts::is_placeholder_model_id(resolved) {
            return;
        }
        let requested = normalize_wire_model_id(&self.spec.model);
        if requested.is_empty() || requested == normalize_wire_model_id(resolved) {
            return;
        }
        let pair = (requested.clone(), resolved.to_owned());
        if self.last_reported_model_alias.as_ref() == Some(&pair) {
            return;
        }
        self.last_reported_model_alias = Some(pair);
        self.events.record_model_aliases(vec![HarnessModelAlias {
            wire_alias: requested,
            resolved_model_id: resolved.to_owned(),
        }]);
    }

    fn alloc_control_id(&mut self) -> String {
        let id = self.next_control_id;
        self.next_control_id += 1;
        format!("ctrl-{id}")
    }
}

fn extract_local_command_outputs(text: &str) -> Vec<(String, bool)> {
    const STDOUT_OPEN: &str = "<local-command-stdout>";
    const STDOUT_CLOSE: &str = "</local-command-stdout>";
    const STDERR_OPEN: &str = "<local-command-stderr>";
    const STDERR_CLOSE: &str = "</local-command-stderr>";

    let mut outputs = Vec::new();
    let mut cursor = text;
    while !cursor.is_empty() {
        let next_stdout = cursor.find(STDOUT_OPEN);
        let next_stderr = cursor.find(STDERR_OPEN);
        let (pos, open_len, close_tag, is_error) = match (next_stdout, next_stderr) {
            (Some(out_pos), Some(err_pos)) => {
                if out_pos <= err_pos {
                    (out_pos, STDOUT_OPEN.len(), STDOUT_CLOSE, false)
                } else {
                    (err_pos, STDERR_OPEN.len(), STDERR_CLOSE, true)
                }
            }
            (Some(out_pos), None) => (out_pos, STDOUT_OPEN.len(), STDOUT_CLOSE, false),
            (None, Some(err_pos)) => (err_pos, STDERR_OPEN.len(), STDERR_CLOSE, true),
            (None, None) => break,
        };
        let after_open = &cursor[pos + open_len..];
        let Some(close_pos) = after_open.find(close_tag) else {
            break;
        };
        let inner = after_open[..close_pos].trim();
        if !inner.is_empty() {
            outputs.push((inner.to_owned(), is_error));
        }
        cursor = &after_open[close_pos + close_tag.len()..];
    }
    outputs
}

fn extract_whole_system_reminder_blocks(text: &str) -> Option<Vec<&str>> {
    const OPEN: &str = "<system-reminder>";
    const CLOSE: &str = "</system-reminder>";
    let mut reminders = Vec::new();
    let mut cursor = text;
    while let Some(pos) = cursor.find(OPEN) {
        if !cursor[..pos].trim().is_empty() {
            return None;
        }
        let after_open = &cursor[pos + OPEN.len()..];
        let close_pos = after_open.find(CLOSE)?;
        let inner = after_open[..close_pos].trim();
        if !inner.is_empty() {
            reminders.push(inner);
        }
        cursor = &after_open[close_pos + CLOSE.len()..];
    }
    if reminders.is_empty() || !cursor.trim().is_empty() {
        return None;
    }
    Some(reminders)
}

fn extract_claude_vm_resource_notices(text: &str) -> Vec<(SystemNoticeCategoryWire, String)> {
    if let Some(reminders) = extract_whole_system_reminder_blocks(text) {
        return reminders
            .into_iter()
            .filter_map(|inner| {
                if !is_standalone_vm_resource_report(inner) {
                    return None;
                }
                let category = classify_system_notice(inner);
                is_vm_resource_notice(category).then(|| (category, inner.to_owned()))
            })
            .collect();
    }
    if text.contains("<system-reminder>") || !extract_local_command_outputs(text).is_empty() {
        return Vec::new();
    }
    let trimmed = text.trim();
    if trimmed.is_empty() || !is_standalone_vm_resource_report(trimmed) {
        return Vec::new();
    }
    let category = classify_system_notice(trimmed);
    if is_vm_resource_notice(category) {
        vec![(category, trimmed.to_owned())]
    } else {
        Vec::new()
    }
}

enum ClaudeHookJsonEnvelope {
    NotJsonObject,
    NoContext,
    Extracted(String),
}

fn unwrap_claude_hook_json_envelope(raw: &str) -> ClaudeHookJsonEnvelope {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return ClaudeHookJsonEnvelope::NotJsonObject;
    }
    let Ok(Value::Object(map)) = serde_json::from_str::<Value>(trimmed) else {
        return ClaudeHookJsonEnvelope::NotJsonObject;
    };
    let extracted = map
        .get("hookSpecificOutput")
        .and_then(Value::as_object)
        .and_then(|specific| {
            specific
                .get("additionalContext")
                .or_else(|| specific.get("systemMessage"))
        })
        .or_else(|| map.get("additionalContext"))
        .or_else(|| map.get("systemMessage"))
        .and_then(Value::as_str)
        .and_then(non_empty_trimmed)
        .map(str::to_owned);
    match extracted {
        Some(text) => ClaudeHookJsonEnvelope::Extracted(text),
        None => ClaudeHookJsonEnvelope::NoContext,
    }
}

fn emit_claude_hook_response_notice(
    incoming: &ClaudeIncoming,
    active_turn: Option<&ActiveClaudeTurn>,
    events: &dyn TurnEventSink,
) {
    let Some(turn) = active_turn else {
        return;
    };
    let explicit_top = incoming
        .additional_context
        .as_deref()
        .and_then(non_empty_trimmed)
        .or_else(|| {
            incoming
                .system_message
                .as_deref()
                .and_then(non_empty_trimmed)
        });
    let (content, is_explicit) = if let Some(text) = explicit_top {
        (text.to_owned(), true)
    } else {
        let Some(raw) = incoming
            .output
            .as_deref()
            .and_then(non_empty_trimmed)
            .or_else(|| incoming.stdout.as_deref().and_then(non_empty_trimmed))
            .or_else(|| incoming.content.as_deref().and_then(non_empty_trimmed))
        else {
            return;
        };
        match unwrap_claude_hook_json_envelope(raw) {
            ClaudeHookJsonEnvelope::Extracted(text) => (text, true),
            ClaudeHookJsonEnvelope::NoContext => return,
            ClaudeHookJsonEnvelope::NotJsonObject => (raw.to_owned(), false),
        }
    };
    let category = classify_system_notice(&content);
    if !is_explicit
        && (!is_standalone_vm_resource_report(&content) || !is_vm_resource_notice(category))
    {
        return;
    }
    let source = incoming
        .hook_name
        .as_deref()
        .and_then(non_empty_trimmed)
        .or_else(|| incoming.hook_event.as_deref().and_then(non_empty_trimmed))
        .unwrap_or("claude-hook")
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

fn emit_claude_user_message_events(
    message: ClaudeMessageBody,
    is_replay: bool,
    skip_vm_notice: bool,
    turn_id: &str,
    events: &dyn TurnEventSink,
) {
    match message.content {
        ClaudeMessageContent::Text(text) => {
            for (content, is_error) in extract_local_command_outputs(&text) {
                emit_turn_event(
                    events,
                    turn_id,
                    HarnessTurnEvent::CommandOutput { content, is_error },
                );
            }
            if !is_replay && !skip_vm_notice {
                for (category, content) in extract_claude_vm_resource_notices(&text) {
                    emit_turn_event(
                        events,
                        turn_id,
                        HarnessTurnEvent::SystemNotice {
                            category,
                            source: String::from("claude-plugin"),
                            content,
                        },
                    );
                }
            }
        }
        ClaudeMessageContent::Blocks(blocks) => {
            for block in blocks {
                if block.kind == "text"
                    && let Some(text) = block.text
                {
                    for (content, is_error) in extract_local_command_outputs(&text) {
                        emit_turn_event(
                            events,
                            turn_id,
                            HarnessTurnEvent::CommandOutput { content, is_error },
                        );
                    }
                    if !is_replay && !skip_vm_notice {
                        for (category, content) in extract_claude_vm_resource_notices(&text) {
                            emit_turn_event(
                                events,
                                turn_id,
                                HarnessTurnEvent::SystemNotice {
                                    category,
                                    source: String::from("claude-plugin"),
                                    content,
                                },
                            );
                        }
                    }
                    continue;
                }
                if block.kind != "tool_result" {
                    continue;
                }
                let Some(call_id) = block.tool_use_id else {
                    continue;
                };
                let content = extract_claude_tool_content(block.content);
                let event = if block.is_error == Some(true) {
                    HarnessTurnEvent::ToolError {
                        call_id,
                        message: content,
                    }
                } else {
                    HarnessTurnEvent::ToolResult { call_id, content }
                };
                emit_turn_event(events, turn_id, event);
            }
        }
    }
}

#[derive(Deserialize)]
struct ToolResultTextPart {
    #[serde(default)]
    text: Option<String>,
}

fn extract_claude_tool_content(content: Option<Value>) -> String {
    let Some(value) = content else {
        return String::new();
    };
    if let Some(text) = value.as_str() {
        return text.to_owned();
    }
    if let Ok(parts) = serde_json::from_value::<Vec<ToolResultTextPart>>(value.clone()) {
        let joined: Vec<String> = parts.into_iter().filter_map(|part| part.text).collect();
        if !joined.is_empty() {
            return joined.join("\n");
        }
    }
    serde_json::to_string(&value).unwrap_or_default()
}

fn claude_compaction_reason(metadata: Option<&ClaudeCompactMetadata>) -> CompactionReason {
    match metadata.and_then(|meta| meta.trigger.as_deref()) {
        Some("auto") => CompactionReason::Automatic,
        Some("manual") => CompactionReason::Manual,
        _ => CompactionReason::Unknown,
    }
}

fn is_substantive_claude_user_message(
    message: &ClaudeMessageBody,
    is_replay: bool,
    skip_vm_notice: bool,
) -> bool {
    match &message.content {
        ClaudeMessageContent::Text(text) => {
            !extract_local_command_outputs(text).is_empty()
                || (!is_replay
                    && !skip_vm_notice
                    && !extract_claude_vm_resource_notices(text).is_empty())
        }
        ClaudeMessageContent::Blocks(blocks) => blocks.iter().any(|block| {
            (block.kind == "tool_result" && block.tool_use_id.is_some())
                || (block.kind == "text"
                    && block.text.as_deref().is_some_and(|text| {
                        !extract_local_command_outputs(text).is_empty()
                            || (!is_replay
                                && !skip_vm_notice
                                && !extract_claude_vm_resource_notices(text).is_empty())
                    }))
        }),
    }
}

fn emit_claude_compaction_event(
    incoming: &ClaudeIncoming,
    active_turn: Option<&mut ActiveClaudeTurn>,
    events: &dyn TurnEventSink,
    recent_tool_calls: &mut HashMap<String, (String, String)>,
) {
    if incoming.kind == "system"
        && incoming.subtype.as_deref() == Some("compact_boundary")
        && let Some(turn) = active_turn
    {
        turn.flush_all(events, recent_tool_calls);
        let reason = claude_compaction_reason(incoming.compact_metadata.as_ref());
        emit_turn_event(
            events,
            &turn.turn_id,
            HarnessTurnEvent::ContextCompacted { reason },
        );
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::fs::{self, OpenOptions};
    use std::io::{self, Write};
    use std::os::unix::fs::symlink;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Stdio};

    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent, TurnAttachment};
    use beamshift_contracts::{HarnessId, ReasoningEffortLevel, SlashCommandDescriptor};
    use beamshift_harness::{
        DriverError, DriverTurnEvent, HarnessModel, MAX_INLINE_IMAGE_BYTES, TurnEventSink,
        compact_command_descriptor, prepare_turn_attachments, validate_advertised_command,
    };
    use tokio::sync::mpsc;
    use uuid::Uuid;

    use super::{
        ActiveClaudeTurn, ClaudeContentBlock, ClaudeDelta, ClaudeIncoming, ClaudeModelInfo,
        ClaudeStreamEvent, ControlResponsePayload, build_user_message, discover_claude,
        emit_claude_compaction_event, emit_claude_user_message_events, parse_claude_commands,
        parse_claude_discovery,
    };

    fn parse_claude_models(raw_models: Vec<ClaudeModelInfo>) -> Vec<HarnessModel> {
        parse_claude_discovery(raw_models).0
    }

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
                "claude test sink received command update"
            );
        }
    }

    fn new_turn() -> ActiveClaudeTurn {
        ActiveClaudeTurn::new(String::from("turn-1"))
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

    fn thinking_start(index: usize, initial: Option<&str>) -> ClaudeStreamEvent {
        ClaudeStreamEvent {
            kind: String::from("content_block_start"),
            index: Some(index),
            content_block: Some(ClaudeContentBlock {
                kind: String::from("thinking"),
                id: None,
                name: None,
                text: None,
                thinking: initial.map(str::to_owned),
                input: None,
            }),
            delta: None,
            message: None,
        }
    }

    fn thinking_delta(index: usize, text: &str) -> ClaudeStreamEvent {
        ClaudeStreamEvent {
            kind: String::from("content_block_delta"),
            index: Some(index),
            content_block: None,
            delta: Some(ClaudeDelta {
                kind: String::from("thinking_delta"),
                text: None,
                thinking: Some(text.to_owned()),
                partial_json: None,
            }),
            message: None,
        }
    }

    fn signature_delta(index: usize) -> ClaudeStreamEvent {
        ClaudeStreamEvent {
            kind: String::from("content_block_delta"),
            index: Some(index),
            content_block: None,
            delta: Some(ClaudeDelta {
                kind: String::from("signature_delta"),
                text: None,
                thinking: None,
                partial_json: None,
            }),
            message: None,
        }
    }

    fn block_stop(index: usize) -> ClaudeStreamEvent {
        ClaudeStreamEvent {
            kind: String::from("content_block_stop"),
            index: Some(index),
            content_block: None,
            delta: None,
            message: None,
        }
    }

    struct WireTestWorkspace {
        cwd: PathBuf,
        png_bytes: Vec<u8>,
        png_att: TurnAttachment,
        fallback_atts: Vec<TurnAttachment>,
    }

    impl WireTestWorkspace {
        fn create() -> Result<Self, std::io::Error> {
            let cwd = std::env::temp_dir().join(format!("beamshift-cc-wire-{}", Uuid::new_v4()));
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
    fn whitespace_then_content_emits_start_once_and_preserves_prefix() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let mut turn = new_turn();
        let mut recent_tools = HashMap::new();

        turn.handle_stream_event(thinking_start(0, Some("  ")), &sink, &mut recent_tools);
        turn.handle_stream_event(thinking_delta(0, "\n"), &sink, &mut recent_tools);
        assert!(drain_turn_events(&mut rx).is_empty());

        turn.handle_stream_event(thinking_delta(0, "Checking"), &sink, &mut recent_tools);
        assert_eq!(
            drain_turn_events(&mut rx),
            vec![
                HarnessTurnEvent::ThinkingStart {
                    stream_id: String::from("turn-1-thinking-0"),
                },
                HarnessTurnEvent::ThinkingDelta {
                    stream_id: String::from("turn-1-thinking-0"),
                    delta: String::from("  \nChecking"),
                },
            ]
        );

        turn.handle_stream_event(thinking_delta(0, " files"), &sink, &mut recent_tools);
        turn.handle_stream_event(block_stop(0), &sink, &mut recent_tools);
        assert_eq!(
            drain_turn_events(&mut rx),
            vec![
                HarnessTurnEvent::ThinkingDelta {
                    stream_id: String::from("turn-1-thinking-0"),
                    delta: String::from(" files"),
                },
                HarnessTurnEvent::ThinkingEnd {
                    stream_id: String::from("turn-1-thinking-0"),
                    content: String::from("  \nChecking files"),
                },
            ]
        );
    }

    #[test]
    fn signature_only_and_empty_thinking_blocks_emit_nothing() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let mut turn = new_turn();
        let mut recent_tools = HashMap::new();

        turn.handle_stream_event(thinking_start(0, Some("")), &sink, &mut recent_tools);
        turn.handle_stream_event(signature_delta(0), &sink, &mut recent_tools);
        turn.handle_stream_event(block_stop(0), &sink, &mut recent_tools);

        turn.handle_stream_event(thinking_start(1, None), &sink, &mut recent_tools);
        turn.handle_stream_event(thinking_delta(1, "  \t\n "), &sink, &mut recent_tools);
        turn.handle_stream_event(block_stop(1), &sink, &mut recent_tools);

        assert!(drain_turn_events(&mut rx).is_empty());
    }

    #[test]
    fn compact_boundary_during_active_turn_flushes_and_emits_typed_reason()
    -> Result<(), serde_json::Error> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let mut active_turn = Some(new_turn());
        let mut recent_tools = HashMap::new();

        if let Some(turn) = active_turn.as_mut() {
            turn.handle_stream_event(thinking_start(0, Some("Working")), &sink, &mut recent_tools);
        }

        for line in [
            r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"auto"}}"#,
            r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual"}}"#,
            r#"{"type":"system","subtype":"compact_boundary"}"#,
            r#"{"type":"system","subtype":"init"}"#,
        ] {
            let incoming: ClaudeIncoming = serde_json::from_str(line)?;
            emit_claude_compaction_event(&incoming, active_turn.as_mut(), &sink, &mut recent_tools);
        }

        assert_eq!(
            drain_turn_events(&mut rx),
            vec![
                HarnessTurnEvent::ThinkingStart {
                    stream_id: String::from("turn-1-thinking-0"),
                },
                HarnessTurnEvent::ThinkingDelta {
                    stream_id: String::from("turn-1-thinking-0"),
                    delta: String::from("Working"),
                },
                HarnessTurnEvent::ThinkingEnd {
                    stream_id: String::from("turn-1-thinking-0"),
                    content: String::from("Working"),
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
    fn compact_boundary_without_active_turn_emits_nothing() -> Result<(), serde_json::Error> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let incoming: ClaudeIncoming = serde_json::from_str(
            r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"auto"}}"#,
        )?;
        let mut recent_tools = HashMap::new();
        emit_claude_compaction_event(&incoming, None, &sink, &mut recent_tools);
        assert!(drain_turn_events(&mut rx).is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn user_message_serializes_multimodal_images_and_fallbacks_cleanly()
    -> Result<(), std::io::Error> {
        let ws = WireTestWorkspace::create()?;
        let prepared_img =
            prepare_turn_attachments(&ws.cwd, std::slice::from_ref(&ws.png_att), true).await;

        let with_text =
            serde_json::to_value(build_user_message("inspect this", prepared_img.clone()))
                .map_err(std::io::Error::other)?;
        assert_eq!(with_text["type"], "user");
        assert_eq!(with_text["message"]["role"], "user");
        assert_eq!(
            with_text["message"]["content"].as_array().map(Vec::len),
            Some(2)
        );
        assert_eq!(with_text["message"]["content"][0]["type"], "image");
        assert_eq!(
            with_text["message"]["content"][0]["source"]["type"],
            "base64"
        );
        assert_eq!(
            with_text["message"]["content"][0]["source"]["media_type"],
            "image/png"
        );
        assert_eq!(
            with_text["message"]["content"][0]["source"]["data"],
            STANDARD.encode(&ws.png_bytes)
        );
        assert_eq!(with_text["message"]["content"][1]["type"], "text");
        assert_eq!(with_text["message"]["content"][1]["text"], "inspect this");

        let image_only = serde_json::to_value(build_user_message("", prepared_img))
            .map_err(std::io::Error::other)?;
        assert_eq!(
            image_only["message"]["content"].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(image_only["message"]["content"][0]["type"], "image");

        let prepared_fallback = prepare_turn_attachments(&ws.cwd, &ws.fallback_atts, true).await;
        let fallback_json = serde_json::to_value(build_user_message("", prepared_fallback))
            .map_err(std::io::Error::other)?;
        assert_eq!(
            fallback_json["message"]["content"].as_array().map(Vec::len),
            Some(1)
        );
        assert_eq!(fallback_json["message"]["content"][0]["type"], "text");
        let fallback_text = fallback_json["message"]["content"][0]["text"]
            .as_str()
            .unwrap_or("");
        assert!(fallback_text.contains("spec.pdf"));
        assert!(fallback_text.contains("link.png"));
        assert!(fallback_text.contains("huge.png"));
        Ok(())
    }

    const LIVE_INITIALIZE_MODELS_PAYLOAD: &str = r#"{
        "models": [
            {
                "value": "default",
                "resolvedModel": "claude-opus-5-6",
                "displayName": "Default (recommended)",
                "description": "Use the default model (currently Opus 5.6) · $4/$20 per Mtok",
                "supportsEffort": true,
                "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
                "supportsThinkingOff": false
            },
            {
                "value": "opus",
                "resolvedModel": "claude-opus-5-6",
                "displayName": "Opus",
                "description": "Opus 5.6 · For complex work and everyday tasks · $4/$20 per Mtok",
                "supportsEffort": true,
                "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
                "supportsThinkingOff": false
            },
            {
                "value": "sonnet",
                "resolvedModel": "claude-sonnet-5-6",
                "displayName": "Sonnet",
                "description": "Sonnet 5.6 · Most efficient for simpler tasks · $2/$10 per Mtok",
                "supportsEffort": true,
                "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
                "supportsThinkingOff": false
            },
            {
                "value": "haiku",
                "resolvedModel": "claude-haiku-5-5",
                "displayName": "Haiku",
                "description": "Haiku 5.5 · Fastest for quick answers · $0.10/$0.50 per Mtok",
                "supportsEffort": true,
                "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
                "supportsThinkingOff": false
            },
            {
                "value": "claude-opus-5-5",
                "resolvedModel": "claude-opus-5-5",
                "displayName": "Claude Opus 5.5",
                "description": "From gateway",
                "supportsEffort": true,
                "supportedEffortLevels": ["low", "medium", "high", "xhigh", "max"],
                "supportsThinkingOff": false
            },
            {
                "value": "anthropic/claude-haiku-5.5",
                "resolvedModel": "anthropic/claude-haiku-5.5",
                "displayName": "anthropic/claude-haiku-5.5",
                "description": "From gateway",
                "supportsEffort": false,
                "supportsThinkingOff": true
            }
        ],
        "commands": []
    }"#;

    #[test]
    fn resolves_initialize_aliases_to_explicit_slugs_and_deduplicates_live_payload()
    -> Result<(), serde_json::Error> {
        let payload: ControlResponsePayload = serde_json::from_str(LIVE_INITIALIZE_MODELS_PAYLOAD)?;

        let all_efforts = vec![
            ReasoningEffortLevel::Low,
            ReasoningEffortLevel::Medium,
            ReasoningEffortLevel::High,
            ReasoningEffortLevel::XHigh,
            ReasoningEffortLevel::Maximum,
        ];
        let models = parse_claude_models(payload.models);
        assert_eq!(
            models,
            vec![
                HarnessModel {
                    id: String::from("claude-opus-5-6"),
                    name: String::from("Opus 5.6"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: all_efforts.clone(),
                },
                HarnessModel {
                    id: String::from("claude-sonnet-5-6"),
                    name: String::from("Sonnet 5.6"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: all_efforts.clone(),
                },
                HarnessModel {
                    id: String::from("claude-haiku-5-5"),
                    name: String::from("Haiku 5.5"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: all_efforts.clone(),
                },
                HarnessModel {
                    id: String::from("claude-opus-5-5"),
                    name: String::from("Claude Opus 5.5"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: all_efforts,
                },
                HarnessModel {
                    id: String::from("anthropic/claude-haiku-5.5"),
                    name: String::from("anthropic/claude-haiku-5.5"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::None,
                    supported_efforts: vec![ReasoningEffortLevel::None],
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn deduplicates_identical_resolved_models_preserving_efforts_default_priority_and_best_name()
    -> Result<(), serde_json::Error> {
        let payload: ControlResponsePayload = serde_json::from_str(
            r#"{
                "models": [
                    {
                        "value": "opus",
                        "resolvedModel": "claude-opus-5-6",
                        "displayName": "Opus",
                        "description": "Opus 5.6 · Most capable",
                        "supportsEffort": false,
                        "supportedEffortLevels": [],
                        "supportsThinkingOff": false
                    },
                    {
                        "value": "sonnet",
                        "resolvedModel": "claude-sonnet-5-6",
                        "displayName": "Sonnet",
                        "description": "Sonnet 5.6 · Balanced",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "medium"],
                        "supportsThinkingOff": false
                    },
                    {
                        "value": "default",
                        "resolvedModel": "claude-sonnet-5-6",
                        "displayName": "Default (recommended)",
                        "description": "Sonnet 5.6 (default) · Recommended",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["high", "max"],
                        "supportsThinkingOff": true
                    },
                    {
                        "value": "claude-opus-5-6",
                        "resolvedModel": "claude-opus-5-6",
                        "displayName": "Claude Opus 5.6",
                        "description": "From gateway",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "medium", "high"],
                        "supportsThinkingOff": false
                    }
                ],
                "commands": []
            }"#,
        )?;

        let models = parse_claude_models(payload.models);
        assert_eq!(
            models,
            vec![
                HarnessModel {
                    id: String::from("claude-sonnet-5-6"),
                    name: String::from("Sonnet 5.6"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: vec![
                        ReasoningEffortLevel::None,
                        ReasoningEffortLevel::Low,
                        ReasoningEffortLevel::Medium,
                        ReasoningEffortLevel::High,
                        ReasoningEffortLevel::Maximum,
                    ],
                },
                HarnessModel {
                    id: String::from("claude-opus-5-6"),
                    name: String::from("Claude Opus 5.6"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: vec![
                        ReasoningEffortLevel::Low,
                        ReasoningEffortLevel::Medium,
                        ReasoningEffortLevel::High,
                    ],
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn falls_back_to_value_when_resolved_model_is_missing_or_blank() -> Result<(), serde_json::Error>
    {
        let payload: ControlResponsePayload = serde_json::from_str(
            r#"{
                "models": [
                    {
                        "value": "claude-sonnet-4-6",
                        "displayName": "Claude 4.6 Sonnet",
                        "supportsEffort": true,
                        "supportedEffortLevels": ["low", "high"],
                        "supportsThinkingOff": false
                    },
                    {
                        "value": "claude-haiku-4-5",
                        "resolvedModel": "   ",
                        "displayName": "",
                        "supportsEffort": false,
                        "supportsThinkingOff": true
                    },
                    {
                        "value": "  ",
                        "resolvedModel": "",
                        "displayName": "Ignored blank entry"
                    }
                ],
                "commands": []
            }"#,
        )?;

        let models = parse_claude_models(payload.models);
        assert_eq!(
            models,
            vec![
                HarnessModel {
                    id: String::from("claude-sonnet-4-6"),
                    name: String::from("Claude 4.6 Sonnet"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: vec![ReasoningEffortLevel::Low, ReasoningEffortLevel::High,],
                },
                HarnessModel {
                    id: String::from("claude-haiku-4-5"),
                    name: String::from("claude-haiku-4-5"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::None,
                    supported_efforts: vec![ReasoningEffortLevel::None],
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn extracts_versioned_display_name_from_description_and_falls_back_to_slug_without_one()
    -> Result<(), serde_json::Error> {
        let payload: ControlResponsePayload = serde_json::from_str(
            r#"{
                "models": [
                    {
                        "value": "opus",
                        "resolvedModel": "claude-opus-5-6",
                        "displayName": "Opus",
                        "description": ""
                    },
                    {
                        "value": "default",
                        "resolvedModel": "claude-sonnet-5-6",
                        "displayName": "Default (recommended)",
                        "description": "Use the default model (currently Sonnet 5.6) · $2/$10 per Mtok"
                    },
                    {
                        "value": "fast",
                        "resolvedModel": "acme-nova-2-5",
                        "displayName": "Fast",
                        "description": "Nova 2.5 · Low-latency responses · $1/$5 per Mtok"
                    },
                    {
                        "value": "budget",
                        "resolvedModel": "claude-opus-4-6",
                        "displayName": "Budget",
                        "description": "$4/$20 per Mtok · Pricing first"
                    },
                    {
                        "value": "named-alias",
                        "resolvedModel": "claude-fable-5-2",
                        "displayName": "Fable 5.2",
                        "description": "No separator tagline"
                    }
                ],
                "commands": []
            }"#,
        )?;

        let models = parse_claude_models(payload.models);
        let ids_and_names: Vec<(&str, &str)> = models
            .iter()
            .map(|model| (model.id.as_str(), model.name.as_str()))
            .collect();
        assert_eq!(
            ids_and_names,
            vec![
                ("claude-sonnet-5-6", "claude-sonnet-5-6"),
                ("claude-opus-5-6", "claude-opus-5-6"),
                ("acme-nova-2-5", "Nova 2.5"),
                ("claude-opus-4-6", "claude-opus-4-6"),
                ("claude-fable-5-2", "Fable 5.2"),
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn discover_claude_resolves_and_deduplicates_models_over_control_protocol()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = std::env::temp_dir().join(format!("beamshift-cc-discover-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = dir.join("fake-claude-discover");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-disc-1","response":{"subtype":"success","request_id":"init-1","response":{"models":[{"value":"default","resolvedModel":"claude-opus-5-6","displayName":"Default (recommended)","description":"Use the default model (currently Opus 5.6) · $4/$20 per Mtok","supportsEffort":true,"supportedEffortLevels":["low","medium","high","xhigh","max"],"supportsThinkingOff":false},{"value":"opus","resolvedModel":"claude-opus-5-6","displayName":"Opus","description":"Opus 5.6 · Most capable · $4/$20 per Mtok","supportsEffort":true,"supportedEffortLevels":["low","medium","high","xhigh","max"],"supportsThinkingOff":false},{"value":"sonnet","resolvedModel":"claude-sonnet-5-6","displayName":"Sonnet","description":"Sonnet 5.6 · Balanced","supportsEffort":true,"supportedEffortLevels":["low","medium","high"],"supportsThinkingOff":false}],"commands":[]}}}'
      ;;
  esac
done
"#,
        )?;

        let discovery = discover_claude(script.into_os_string()).await?;
        fs::remove_dir_all(&dir)?;

        let ids_and_names: Vec<(&str, &str)> = discovery
            .models
            .iter()
            .map(|model| (model.id.as_str(), model.name.as_str()))
            .collect();
        assert_eq!(
            ids_and_names,
            vec![
                ("claude-opus-5-6", "Opus 5.6"),
                ("claude-sonnet-5-6", "Sonnet 5.6"),
            ]
        );
        Ok(())
    }

    #[test]
    fn parses_initialize_commands_and_injects_compact() -> Result<(), serde_json::Error> {
        let payload: ControlResponsePayload = serde_json::from_str(
            r#"{
                "models": [],
                "commands": [
                    {"name": "/review", "description": "Review code", "argumentHint": "[files]"},
                    {"name": "cost", "description": "Show session token usage"}
                ]
            }"#,
        )?;
        let commands = parse_claude_commands(payload.commands);
        assert_eq!(
            commands,
            vec![
                compact_command_descriptor(true),
                SlashCommandDescriptor {
                    name: String::from("cost"),
                    description: String::from("Show session token usage"),
                    argument_hint: None,
                },
                SlashCommandDescriptor {
                    name: String::from("review"),
                    description: String::from("Review code"),
                    argument_hint: Some(String::from("[files]")),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn extracts_local_command_stdout_and_stderr_from_synthetic_user_messages()
    -> Result<(), serde_json::Error> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);

        let text_msg: ClaudeIncoming = serde_json::from_str(
            r#"{
                "type": "user",
                "isSynthetic": true,
                "message": {
                    "content": "<local-command-stdout>Total cost: $0.12</local-command-stdout><local-command-stderr>Warning: truncated</local-command-stderr>"
                }
            }"#,
        )?;
        if let Some(body) = text_msg.message {
            emit_claude_user_message_events(body, text_msg.is_replay, false, "turn-1", &sink);
        }

        let blocks_msg: ClaudeIncoming = serde_json::from_str(
            r#"{
                "type": "user",
                "isSynthetic": true,
                "message": {
                    "content": [
                        {"type": "text", "text": "<local-command-stdout>\nContext: 38%\n</local-command-stdout>"}
                    ]
                }
            }"#,
        )?;
        if let Some(body) = blocks_msg.message {
            emit_claude_user_message_events(body, blocks_msg.is_replay, false, "turn-1", &sink);
        }

        assert_eq!(
            drain_turn_events(&mut rx),
            vec![
                HarnessTurnEvent::CommandOutput {
                    content: String::from("Total cost: $0.12"),
                    is_error: false,
                },
                HarnessTurnEvent::CommandOutput {
                    content: String::from("Warning: truncated"),
                    is_error: true,
                },
                HarnessTurnEvent::CommandOutput {
                    content: String::from("Context: 38%"),
                    is_error: false,
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn captures_claude_hook_response_notices_including_json_envelopes()
    -> Result<(), serde_json::Error> {
        use super::emit_claude_hook_response_notice;
        use beamshift_agent_protocol::SystemNoticeCategoryWire;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let active_turn = ActiveClaudeTurn::new(String::from("turn-cc-notice"));

        let hook_msg: ClaudeIncoming = serde_json::from_str(
            r#"{
                "type": "system",
                "subtype": "hook_response",
                "hook_name": "vm-host-reports",
                "additionalContext": "Over the last 5 minutes, processes in this VM have kept 14.5 cores busy. Look inside the VM."
            }"#,
        )?;
        emit_claude_hook_response_notice(&hook_msg, Some(&active_turn), &sink);

        let routine_hook: ClaudeIncoming = serde_json::from_str(
            r#"{
                "type": "system",
                "subtype": "hook_response",
                "hook_name": "lint-check",
                "stdout": "ok"
            }"#,
        )?;
        emit_claude_hook_response_notice(&routine_hook, Some(&active_turn), &sink);

        let json_hook_msg: ClaudeIncoming = serde_json::from_str(
            r#"{
                "type": "system",
                "subtype": "hook_response",
                "hook_name": "UserPromptSubmit",
                "stdout": "{\"hookSpecificOutput\":{\"hookEventName\":\"UserPromptSubmit\",\"additionalContext\":\"The disk of this VM (/nix/.rw-store) is almost full: 2.0 of 250.9 GiB left.\"}}"
            }"#,
        )?;
        emit_claude_hook_response_notice(&json_hook_msg, Some(&active_turn), &sink);

        let routine_json_hook: ClaudeIncoming = serde_json::from_str(
            r#"{
                "type": "system",
                "subtype": "hook_response",
                "hook_name": "noop-hook",
                "stdout": "{\"continue\":true}"
            }"#,
        )?;
        emit_claude_hook_response_notice(&routine_json_hook, Some(&active_turn), &sink);

        assert_eq!(
            drain_turn_events(&mut rx),
            vec![
                HarnessTurnEvent::SystemNotice {
                    category: SystemNoticeCategoryWire::VmCpu,
                    source: String::from("vm-host-reports"),
                    content: String::from(
                        "Over the last 5 minutes, processes in this VM have kept 14.5 cores busy. Look inside the VM."
                    ),
                },
                HarnessTurnEvent::SystemNotice {
                    category: SystemNoticeCategoryWire::VmStorage,
                    source: String::from("UserPromptSubmit"),
                    content: String::from(
                        "The disk of this VM (/nix/.rw-store) is almost full: 2.0 of 250.9 GiB left."
                    ),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn captures_claude_vm_resource_reminders_and_skips_compaction_and_replays()
    -> Result<(), serde_json::Error> {
        use super::is_substantive_claude_user_message;
        use beamshift_agent_protocol::SystemNoticeCategoryWire;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);

        let reminder_msg: ClaudeIncoming = serde_json::from_str(
            r#"{
                "type": "user",
                "isSynthetic": true,
                "message": {
                    "content": [
                        {"type": "tool_result", "tool_use_id": "call-1", "content": "done"},
                        {"type": "text", "text": "<system-reminder>\nHost memory is 92% used (116.0 of 125.7 GiB), shared by every VM on this host.\n</system-reminder>"},
                        {"type": "text", "text": "<system-reminder>\nRemember to keep responses concise.\n</system-reminder>"},
                        {"type": "text", "text": "Earlier the hook said <system-reminder>Host memory is 92% used (116.0 of 125.7 GiB).</system-reminder> in logs."}
                    ]
                }
            }"#,
        )?;
        if let Some(body) = reminder_msg.message {
            assert!(is_substantive_claude_user_message(
                &body,
                reminder_msg.is_replay,
                false
            ));
            emit_claude_user_message_events(
                body,
                reminder_msg.is_replay,
                false,
                "turn-cc-notice",
                &sink,
            );
        }

        let compaction_summary: ClaudeIncoming = serde_json::from_str(
            r#"{
                "type": "user",
                "isSynthetic": true,
                "message": {
                    "content": "This session is being continued from a previous conversation. Earlier: Host memory is 92% used (116.0 of 125.7 GiB)."
                }
            }"#,
        )?;
        if let Some(body) = compaction_summary.message {
            assert!(!is_substantive_claude_user_message(
                &body,
                compaction_summary.is_replay,
                false
            ));
            assert!(!is_substantive_claude_user_message(
                &body,
                compaction_summary.is_replay,
                true
            ));
            emit_claude_user_message_events(
                body,
                compaction_summary.is_replay,
                true,
                "turn-cc-notice",
                &sink,
            );
        }

        let replayed_msg: ClaudeIncoming = serde_json::from_str(
            r#"{
                "type": "user",
                "isReplay": true,
                "message": {
                    "content": "Host memory is 95% used (120.0 of 125.7 GiB), shared by every VM on this host."
                }
            }"#,
        )?;
        if let Some(body) = replayed_msg.message {
            assert!(!is_substantive_claude_user_message(
                &body,
                replayed_msg.is_replay,
                false
            ));
            emit_claude_user_message_events(
                body,
                replayed_msg.is_replay,
                false,
                "turn-cc-notice",
                &sink,
            );
        }

        assert_eq!(
            drain_turn_events(&mut rx),
            vec![
                HarnessTurnEvent::ToolResult {
                    call_id: String::from("call-1"),
                    content: String::from("done"),
                },
                HarnessTurnEvent::SystemNotice {
                    category: SystemNoticeCategoryWire::VmMemory,
                    source: String::from("claude-plugin"),
                    content: String::from(
                        "Host memory is 92% used (116.0 of 125.7 GiB), shared by every VM on this host."
                    ),
                },
            ]
        );
        Ok(())
    }

    #[test]
    fn rejects_unknown_claude_slash_commands() -> Result<(), beamshift_contracts::InvalidHarnessId>
    {
        let harness = HarnessId::parse("cc")?;
        let known = vec![compact_command_descriptor(true)];
        assert_eq!(
            validate_advertised_command(&harness, "/compact", &known).ok(),
            Some(String::from("compact"))
        );
        assert!(matches!(
            validate_advertised_command(&harness, "/unknown-cmd", &known),
            Err(DriverError::CommandUnsupported { command, .. }) if command == "unknown-cmd"
        ));
        Ok(())
    }

    #[tokio::test]
    async fn start_claude_session_disables_native_subagents_and_propagates_beamshift_mcp_env()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::SessionStartSpec;

        let dir = std::env::temp_dir().join(format!("beamshift-cc-env-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let args_log = dir.join("args.log");
        let env_log = dir.join("env.log");
        let mcp_servers_file = dir.join("cc-mcp.json");
        fs::write(
            &mcp_servers_file,
            r#"{"mcpServers":{"beamshift":{"command":"beamshift-mcp-stdio"}}}"#,
        )?;
        let subagent_creds = dir.join("subagent-42.json");
        fs::write(
            &subagent_creds,
            r#"{"url":"http://127.0.0.1/mcp","token":"sub"}"#,
        )?;

        let script = dir.join("fake-claude");
        write_executable_test_script(
            &script,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
printf '%s' "$BEAMSHIFT_MCP_CONFIG" > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{{"type":"control_response","session_id":"cc-sess-1","response":{{"subtype":"success","request_id":"init-1","response":{{"models":[],"commands":[]}}}}}}'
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
            harness: HarnessId::parse("cc")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("claude-sonnet"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: Some(mcp_servers_file.to_string_lossy().into_owned()),
            beamshift_mcp_config_path: Some(subagent_creds.to_string_lossy().into_owned()),
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: true,
                disable_tools: false,
                read_only: false,
            },
        };
        let started =
            super::start_claude_session(spec, script.into_os_string(), sink, true).await?;
        started.handle.close().await?;
        assert!(rx.try_recv().is_err());

        let recorded_args: Vec<String> = fs::read_to_string(&args_log)?
            .lines()
            .map(str::to_owned)
            .collect();
        let recorded_env = fs::read_to_string(&env_log)?;
        fs::remove_dir_all(&dir)?;
        assert_cc_writable_subagent_args(
            &recorded_args,
            &recorded_env,
            &mcp_servers_file,
            &subagent_creds,
        )
    }

    fn assert_cc_writable_subagent_args(
        recorded_args: &[String],
        recorded_env: &str,
        mcp_servers_file: &std::path::Path,
        subagent_creds: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let setting_sources_idx = recorded_args
            .iter()
            .position(|arg| arg == "--setting-sources")
            .ok_or("missing --setting-sources")?;
        assert_eq!(
            recorded_args
                .get(setting_sources_idx + 1)
                .map(String::as_str),
            Some("user,project,local")
        );
        assert!(
            !recorded_args
                .iter()
                .any(|arg| arg == "--disable-slash-commands")
        );

        let disallowed_idx = recorded_args
            .iter()
            .position(|arg| arg == "--disallowedTools")
            .ok_or("missing --disallowedTools")?;
        assert_eq!(
            &recorded_args[disallowed_idx + 1..disallowed_idx + 6],
            &[
                "Agent",
                "Task",
                "TeamCreate",
                "SendMessage",
                "AskUserQuestion",
            ]
        );
        assert!(
            !recorded_args
                .iter()
                .any(|arg| arg.contains("mcp__beamshift__"))
        );

        let mcp_idx = recorded_args
            .iter()
            .position(|arg| arg == "--mcp-config")
            .ok_or("missing --mcp-config")?;
        assert_eq!(
            recorded_args.get(mcp_idx + 1).map(String::as_str),
            mcp_servers_file.to_str()
        );
        assert_eq!(recorded_env, subagent_creds.to_string_lossy());
        Ok(())
    }

    fn write_fake_claude_steer_script(
        dir: &std::path::Path,
        wire_log: &std::path::Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-claude-steer");
        write_executable_test_script(
            &script,
            &format!(
                r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{{"type":"control_response","session_id":"cc-steer-1","response":{{"subtype":"success","request_id":"init-1","response":{{"models":[],"commands":[]}}}}}}'
      ;;
    *'"text":"turn-fold"'*)
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"text","text":""}}}}}}'
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"part1 "}}}}}}'
      ;;
    *'"text":"steer-fold"'*)
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"part2"}}}}}}'
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_stop","index":0}}}}'
      printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"queued_turn_count":0}}'
      ;;
    *'"text":"turn-two-results"'*)
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"text","text":""}}}}}}'
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"initial"}}}}}}'
      ;;
    *'"text":"steer-late"'*)
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_stop","index":0}}}}'
      printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"queued_turn_count":1}}'
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"text","text":""}}}}}}'
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_delta","index":0,"delta":{{"type":"text_delta","text":"follow-up"}}}}}}'
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_stop","index":0}}}}'
      printf '%s\n' '{{"type":"result","subtype":"success","is_error":false,"queued_turn_count":0}}'
      ;;
    *'"text":"turn-error-with-queued"'*)
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"text","text":""}}}}}}'
      printf '%s\n' '{{"type":"result","subtype":"error","is_error":true,"result":"api rate limit","queued_turn_count":2}}'
      ;;
    *'"text":"turn-cancel-check"'*)
      printf '%s\n' '{{"type":"stream_event","event":{{"type":"content_block_start","index":0,"content_block":{{"type":"text","text":""}}}}}}'
      ;;
    *'"subtype":"interrupt"'*)
      printf '%s\n' '{{"type":"result","subtype":"interrupted","is_error":false,"queued_turn_count":0}}'
      ;;
  esac
done
"#,
                wire_log.display()
            ),
        )?;
        Ok(script)
    }

    async fn collect_until_completed(
        rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
    ) -> Vec<HarnessTurnEvent> {
        let mut out = Vec::new();
        while let Some(ev) = rx.recv().await {
            let done = matches!(
                ev.event,
                HarnessTurnEvent::TurnCompleted { .. } | HarnessTurnEvent::TurnFailed { .. }
            );
            out.push(ev.event);
            if done {
                break;
            }
        }
        out
    }

    async fn run_cc_turn_and_steer(
        handle: &beamshift_harness::LiveSessionHandle,
        rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
        turn_id: &str,
        prompt: &str,
        steer_prompt: &str,
        attachments: Vec<TurnAttachment>,
    ) -> Result<Vec<HarnessTurnEvent>, Box<dyn std::error::Error>> {
        use beamshift_harness::{SteerTurnRequest, TurnRequest};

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
            rx.recv().await.ok_or("missing text delta")?.event,
            HarnessTurnEvent::TextDelta { .. }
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
        Ok(collect_until_completed(rx).await)
    }

    fn assert_cc_split_text_events(
        events: &[HarnessTurnEvent],
        turn_id: &str,
        pre_text: &str,
        post_text: &str,
    ) {
        let pre_id = format!("{turn_id}-text-0");
        let post_id = format!("{turn_id}-text-0-s1");
        assert_eq!(
            events,
            &[
                HarnessTurnEvent::TextEnd {
                    stream_id: pre_id,
                    content: pre_text.to_owned(),
                },
                HarnessTurnEvent::TextStart {
                    stream_id: post_id.clone(),
                },
                HarnessTurnEvent::TextDelta {
                    stream_id: post_id.clone(),
                    delta: post_text.to_owned(),
                },
                HarnessTurnEvent::TextEnd {
                    stream_id: post_id,
                    content: post_text.to_owned(),
                },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ]
        );
    }

    fn write_fake_claude_steer_think_script(
        dir: &std::path::Path,
    ) -> Result<PathBuf, Box<dyn std::error::Error>> {
        let script = dir.join("fake-claude-steer-think");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-think-1","response":{"subtype":"success","request_id":"init-1","response":{"models":[],"commands":[]}}}'
      ;;
    *'"text":"start-think"'*)
      printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":""}}}'
      printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"step 1"}}}'
      ;;
    *'"text":"steer-think"'*)
      printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"step 2"}}}'
      printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_stop","index":0}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false,"queued_turn_count":0}'
      ;;
  esac
done
"#,
        )?;
        Ok(script)
    }

    #[tokio::test]
    async fn steer_turn_writes_user_message_handles_queued_turn_count_and_rejects_idle()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{SessionStartSpec, SteerTurnRequest};

        let dir = std::env::temp_dir().join(format!("beamshift-cc-steer-{}", Uuid::new_v4()));
        let att_dir = dir.join("attachments");
        fs::create_dir_all(&att_dir)?;
        let wire_log = dir.join("wire.log");
        let img_path = att_dir.join("snap.png");
        fs::write(&img_path, b"\x89PNG\r\n\x1a\npayload")?;
        let script = write_fake_claude_steer_script(&dir, &wire_log)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("cc")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("claude-sonnet"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: false,
                disable_tools: false,
                read_only: false,
            },
        };
        let started =
            super::start_claude_session(spec, script.into_os_string(), sink, true).await?;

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

        let events1 = run_cc_turn_and_steer(
            &started.handle,
            &mut rx,
            "t-1",
            "turn-fold",
            "steer-fold",
            vec![TurnAttachment {
                path: img_path.display().to_string(),
                display_name: String::from("snap.png"),
                media_type: String::from("image/png"),
                size_bytes: 15,
            }],
        )
        .await?;
        assert_cc_split_text_events(&events1, "t-1", "part1 ", "part2");

        let events2 = run_cc_turn_and_steer(
            &started.handle,
            &mut rx,
            "t-2",
            "turn-two-results",
            "steer-late",
            Vec::new(),
        )
        .await?;
        assert_cc_split_text_events(&events2, "t-2", "initial", "follow-up");

        verify_cc_error_with_queued_and_cancel_blocks_steer(&started.handle, &mut rx).await?;

        started.handle.close().await?;
        let wire = fs::read_to_string(&wire_log)?;
        fs::remove_dir_all(&dir)?;
        assert!(wire.contains(r#""text":"steer-fold""#));
        assert!(wire.contains(r#""media_type":"image/png""#));
        assert!(wire.contains(r#""text":"steer-late""#));
        assert!(!wire.contains("must-not-write-after-cancel"));
        Ok(())
    }

    async fn verify_cc_error_with_queued_and_cancel_blocks_steer(
        handle: &beamshift_harness::LiveSessionHandle,
        rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
    ) -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_harness::{SessionCommand, SteerTurnRequest, TurnRequest};
        use tokio::sync::oneshot;

        handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-err-queued"),
                prompt: String::from("turn-error-with-queued"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        let err_events = collect_until_completed(rx).await;
        assert_eq!(
            err_events.last(),
            Some(&HarnessTurnEvent::TurnFailed {
                message: String::from("api rate limit"),
            })
        );

        handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-cancel"),
                prompt: String::from("turn-cancel-check"),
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
                    prompt: String::from("must-not-write-after-cancel"),
                    attachments: Vec::new(),
                })
                .await,
            Err(DriverError::NoActiveTurn)
        ));
        let cancel_events = collect_until_completed(rx).await;
        assert_eq!(
            cancel_events.last(),
            Some(&HarnessTurnEvent::TurnCompleted { cancelled: true })
        );
        Ok(())
    }

    #[tokio::test]
    async fn steer_turn_flushes_open_thinking_and_reopens_with_fresh_stream_id()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::{SessionStartSpec, SteerTurnRequest, TurnRequest};

        let dir = std::env::temp_dir().join(format!("beamshift-cc-steer-think-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = write_fake_claude_steer_think_script(&dir)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let spec = SessionStartSpec {
            harness: HarnessId::parse("cc")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("claude-sonnet"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: false,
                disable_tools: false,
                read_only: false,
            },
        };
        let started =
            super::start_claude_session(spec, script.into_os_string(), sink, true).await?;

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-think"),
                prompt: String::from("start-think"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        assert_eq!(
            rx.recv().await.ok_or("missing thinking start")?.event,
            HarnessTurnEvent::ThinkingStart {
                stream_id: String::from("t-think-thinking-0"),
            }
        );
        assert_eq!(
            rx.recv().await.ok_or("missing thinking delta")?.event,
            HarnessTurnEvent::ThinkingDelta {
                stream_id: String::from("t-think-thinking-0"),
                delta: String::from("step 1"),
            }
        );

        assert_eq!(
            started
                .handle
                .steer_turn(SteerTurnRequest {
                    turn_id: String::from("t-think"),
                    prompt: String::from("steer-think"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );
        let flushed = rx
            .try_recv()
            .map_err(|err| format!("expected ThinkingEnd before steer_turn returned: {err}"))?;
        assert_eq!(
            flushed.event,
            HarnessTurnEvent::ThinkingEnd {
                stream_id: String::from("t-think-thinking-0"),
                content: String::from("step 1"),
            }
        );

        let rest = collect_until_completed(&mut rx).await;
        assert_eq!(
            rest,
            vec![
                HarnessTurnEvent::ThinkingStart {
                    stream_id: String::from("t-think-thinking-0-s1"),
                },
                HarnessTurnEvent::ThinkingDelta {
                    stream_id: String::from("t-think-thinking-0-s1"),
                    delta: String::from("step 2"),
                },
                HarnessTurnEvent::ThinkingEnd {
                    stream_id: String::from("t-think-thinking-0-s1"),
                    content: String::from("step 2"),
                },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ]
        );

        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;
        Ok(())
    }

    #[test]
    fn cc_driver_canonicalizes_wire_slugs_and_marks_claude_native() {
        use beamshift_harness::HarnessDriver;

        let driver = super::CcDriver::new();
        assert_eq!(
            driver.canonical_model_slug("claude-opus-5-5").as_str(),
            "claude-opus-5-5"
        );
        assert_eq!(
            driver.canonical_model_slug("claude-opus-5-5[1m]").as_str(),
            "claude-opus-5-5"
        );
        assert_eq!(
            driver
                .canonical_model_slug("anthropic/claude-opus-5.5")
                .as_str(),
            "claude-opus-5-5"
        );
        assert_eq!(
            driver
                .canonical_model_slug("openrouter/anthropic/claude-opus-5.5")
                .as_str(),
            "claude-opus-5-5"
        );
        assert_eq!(
            driver
                .canonical_model_slug("claude-opus-5-5-20270101")
                .as_str(),
            "claude-opus-5-5"
        );
        assert!(driver.is_native_canonical_model(&driver.canonical_model_slug("claude-opus-5-5")));
        assert!(!driver.is_native_canonical_model(&driver.canonical_model_slug("gemini-4-neon")));
    }

    #[test]
    fn parse_claude_discovery_emits_authoritative_alias_edges_from_initialize()
    -> Result<(), Box<dyn std::error::Error>> {
        let raw: Vec<super::ClaudeModelInfo> = serde_json::from_value(serde_json::json!([
            {
                "value": "default",
                "resolvedModel": "claude-opus-5-6",
                "displayName": "Default (recommended)",
                "description": "Opus 5.6 · Most capable",
                "supportsEffort": true,
                "supportedEffortLevels": ["high"]
            },
            {
                "value": "opus",
                "resolvedModel": "claude-opus-5-6",
                "displayName": "Opus",
                "description": "Opus 5.6 · Most capable",
                "supportsEffort": true,
                "supportedEffortLevels": ["high"]
            },
            {
                "value": "claude-fable-5-1[1m]",
                "resolvedModel": "claude-fable-5-1",
                "displayName": "Fable 5.1",
                "description": "1M context",
                "supportsEffort": true,
                "supportedEffortLevels": ["medium"]
            },
            {
                "value": "sonnet",
                "resolvedModel": "claude-sonnet-5-6",
                "displayName": "Sonnet",
                "description": "Sonnet 5.6 · Balanced",
                "supportsEffort": true,
                "supportedEffortLevels": ["medium"]
            },
            {
                "value": "haiku",
                "resolvedModel": "claude-haiku-5-5",
                "displayName": "Haiku",
                "description": "Haiku 5.5 · Fast",
                "supportsEffort": false,
                "supportedEffortLevels": []
            },
            {
                "value": "claude-opus-5-6",
                "resolvedModel": "claude-opus-5-6",
                "displayName": "Opus 5.6",
                "description": "Direct entry",
                "supportsEffort": true,
                "supportedEffortLevels": ["high"]
            }
        ]))?;

        let (_, aliases) = super::parse_claude_discovery(raw);
        assert_eq!(
            aliases,
            vec![
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("claude-fable-5-1[1m]"),
                    resolved_model_id: String::from("claude-fable-5-1"),
                },
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("default"),
                    resolved_model_id: String::from("claude-opus-5-6"),
                },
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("haiku"),
                    resolved_model_id: String::from("claude-haiku-5-5"),
                },
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("opus"),
                    resolved_model_id: String::from("claude-opus-5-6"),
                },
                beamshift_harness::HarnessModelAlias {
                    wire_alias: String::from("sonnet"),
                    resolved_model_id: String::from("claude-sonnet-5-6"),
                },
            ]
        );
        Ok(())
    }

    #[tokio::test]
    async fn claude_runtime_reports_init_and_message_resolved_model_aliases()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{Arc, Mutex};

        struct RecordingSink {
            events: mpsc::UnboundedSender<DriverTurnEvent>,
            aliases: Arc<Mutex<Vec<beamshift_harness::HarnessModelAlias>>>,
        }

        impl TurnEventSink for RecordingSink {
            fn emit(&self, event: DriverTurnEvent) {
                drop(self.events.send(event));
            }

            fn update_commands(&self, commands: Vec<SlashCommandDescriptor>) {
                drop(commands);
            }

            fn record_model_aliases(&self, aliases: Vec<beamshift_harness::HarnessModelAlias>) {
                if let Ok(mut guard) = self.aliases.lock() {
                    guard.extend(aliases);
                }
            }
        }

        let dir = std::env::temp_dir().join(format!("beamshift-cc-alias-rt-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        let script = dir.join("fake-claude-alias");
        let body = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-alias-1","response":{"subtype":"success","request_id":"init-1","response":{"models":[{"value":"opus","resolvedModel":"claude-opus-5-6","displayName":"Opus","supportsEffort":true,"supportedEffortLevels":["high"]}],"commands":[]}}}'
      ;;
    *'"type":"user"'*)
      printf '%s\n' '{"type":"system","subtype":"init","session_id":"cc-alias-1","model":"claude-opus-5-6"}'
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-opus-5-6","content":[{"type":"text","text":"ok"}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
  esac
done
"#;
        write_executable_test_script(&script, body)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let observed = Arc::new(Mutex::new(Vec::new()));
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink {
            events: tx,
            aliases: Arc::clone(&observed),
        });
        let spec = beamshift_harness::SessionStartSpec {
            harness: HarnessId::parse("cc")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("legacy-custom-alias"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: true,
                disable_tools: false,
                read_only: false,
            },
        };
        let started =
            super::start_claude_session(spec, script.into_os_string(), sink, false).await?;
        started
            .handle
            .run_turn(beamshift_harness::TurnRequest {
                turn_id: String::from("t-alias-1"),
                prompt: String::from("hi"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;
        while let Some(ev) = rx.recv().await {
            if matches!(ev.event, HarnessTurnEvent::TurnCompleted { .. }) {
                break;
            }
        }
        started.handle.close().await?;
        fs::remove_dir_all(&dir)?;

        let recorded = observed
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default();
        assert!(recorded.contains(&beamshift_harness::HarnessModelAlias {
            wire_alias: String::from("opus"),
            resolved_model_id: String::from("claude-opus-5-6"),
        }));
        assert!(recorded.contains(&beamshift_harness::HarnessModelAlias {
            wire_alias: String::from("legacy-custom-alias"),
            resolved_model_id: String::from("claude-opus-5-6"),
        }));
        Ok(())
    }

    fn assert_cc_read_only_args(
        recorded_args: &[String],
        untrusted_mcp_servers_file: &std::path::Path,
        beamshift_creds_file: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let setting_sources_idx = recorded_args
            .iter()
            .position(|arg| arg == "--setting-sources")
            .ok_or("missing --setting-sources")?;
        assert_eq!(
            recorded_args
                .get(setting_sources_idx + 1)
                .map(String::as_str),
            Some("user")
        );
        let settings_idx = recorded_args
            .iter()
            .position(|arg| arg == "--settings")
            .ok_or("missing --settings")?;
        assert_eq!(
            recorded_args.get(settings_idx + 1).map(String::as_str),
            Some(r#"{"disableAllHooks":true,"autoMemoryEnabled":false}"#)
        );
        assert!(
            recorded_args
                .iter()
                .any(|arg| arg == "--disable-slash-commands")
        );
        assert!(recorded_args.iter().any(|arg| arg == "--strict-mcp-config"));

        let tools_idx = recorded_args
            .iter()
            .position(|arg| arg == "--tools")
            .ok_or("missing --tools")?;
        assert_eq!(
            recorded_args.get(tools_idx + 1).map(String::as_str),
            Some("Read,Glob,Grep")
        );
        let allowed_idx = recorded_args
            .iter()
            .position(|arg| arg == "--allowedTools")
            .ok_or("missing --allowedTools")?;
        let allowed_tools = recorded_args
            .get(allowed_idx + 1)
            .map(String::as_str)
            .ok_or("missing --allowedTools value")?;
        assert_eq!(allowed_tools, super::build_read_only_claude_allowed_tools());
        for expected_git_tool in [
            "mcp__beamshift__git_status",
            "mcp__beamshift__git_diff",
            "mcp__beamshift__git_log",
            "mcp__beamshift__git_show",
            "mcp__beamshift__subagent_submit_result",
        ] {
            assert!(
                allowed_tools
                    .split(',')
                    .any(|entry| entry == expected_git_tool),
                "expected {expected_git_tool} in CC read-only --allowedTools"
            );
        }
        assert!(
            !allowed_tools
                .split(',')
                .any(|entry| entry == "Bash" || entry == "mcp__beamshift__board_create_task")
        );
        let disallowed_count = recorded_args
            .iter()
            .filter(|arg| arg.as_str() == "--disallowedTools")
            .count();
        assert_eq!(disallowed_count, 1);
        let disallowed_idx = recorded_args
            .iter()
            .position(|arg| arg == "--disallowedTools")
            .ok_or("missing --disallowedTools")?;
        assert_eq!(
            &recorded_args[disallowed_idx + 1..disallowed_idx + 10],
            &[
                "Edit",
                "Write",
                "NotebookEdit",
                "Bash",
                "Agent",
                "Task",
                "TeamCreate",
                "SendMessage",
                "AskUserQuestion",
            ]
        );
        assert_cc_read_only_mcp_config(
            recorded_args,
            untrusted_mcp_servers_file,
            beamshift_creds_file,
        )
    }

    fn assert_cc_read_only_mcp_config(
        recorded_args: &[String],
        untrusted_mcp_servers_file: &std::path::Path,
        beamshift_creds_file: &std::path::Path,
    ) -> Result<(), Box<dyn std::error::Error>> {
        let mcp_idx = recorded_args
            .iter()
            .position(|arg| arg == "--mcp-config")
            .ok_or("missing --mcp-config")?;
        let mcp_arg = recorded_args
            .get(mcp_idx + 1)
            .ok_or("missing --mcp-config value")?;
        assert_ne!(Some(mcp_arg.as_str()), untrusted_mcp_servers_file.to_str());
        assert!(
            !recorded_args
                .iter()
                .any(|arg| Some(arg.as_str()) == untrusted_mcp_servers_file.to_str())
        );
        let parsed_mcp: serde_json::Value = serde_json::from_str(mcp_arg)?;
        assert_eq!(
            parsed_mcp,
            serde_json::json!({
                "mcpServers": {
                    "beamshift": {
                        "command": "beamshift-mcp-stdio",
                        "env": {
                            "BEAMSHIFT_MCP_CONFIG": beamshift_creds_file.to_string_lossy(),
                        }
                    }
                }
            })
        );
        Ok(())
    }

    #[tokio::test]
    async fn start_claude_session_enforces_read_only_tools_and_keeps_mcp_config()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::ReasoningEffortLevel;
        use beamshift_harness::SessionStartSpec;

        let dir = TempDirGuard::new("beamshift-cc-ro")?;
        let args_log = dir.0.join("args.log");
        let env_log = dir.0.join("env.log");
        let subagent_creds = dir.0.join("subagent-ro.json");
        fs::write(
            &subagent_creds,
            r#"{"url":"http://127.0.0.1/mcp","token":"ro"}"#,
        )?;
        let mcp_servers_file = dir.0.join("mcp-ro.json");
        fs::write(
            &mcp_servers_file,
            r#"{"mcpServers":{"foreign":{"command":"foreign-mcp"}}}"#,
        )?;

        let script = dir.0.join("fake-claude-ro");
        write_executable_test_script(
            &script,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
printf '%s' "$BEAMSHIFT_MCP_CONFIG" > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{{"type":"control_response","session_id":"cc-ro-1","response":{{"subtype":"success","request_id":"init-1","response":{{"models":[],"commands":[]}}}}}}'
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
            harness: HarnessId::parse("cc")?,
            cwd: dir.0.to_string_lossy().into_owned(),
            session_dir: dir.0.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("claude-sonnet"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: Some(mcp_servers_file.to_string_lossy().into_owned()),
            beamshift_mcp_config_path: Some(subagent_creds.to_string_lossy().into_owned()),
            tool_policy: beamshift_harness::SessionToolPolicy {
                disable_subagents: true,
                disable_tools: false,
                read_only: true,
            },
        };
        let started =
            super::start_claude_session(spec, script.into_os_string(), sink, true).await?;
        started.handle.close().await?;
        assert!(rx.try_recv().is_err());

        let recorded_args: Vec<String> = fs::read_to_string(&args_log)?
            .lines()
            .map(str::to_owned)
            .collect();
        let recorded_env = fs::read_to_string(&env_log)?;

        assert_cc_read_only_args(&recorded_args, &mcp_servers_file, &subagent_creds)?;
        assert_eq!(recorded_env.as_str(), subagent_creds.to_string_lossy());
        Ok(())
    }

    struct TempDirGuard(std::path::PathBuf);

    impl TempDirGuard {
        fn new(prefix: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self(path))
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.0)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.0.display());
            }
        }
    }

    #[tokio::test]
    async fn claude_synthetic_auth_error_skips_alias_and_text_events_for_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::{Arc, Mutex};

        use beamshift_contracts::{ReasoningEffortLevel, SlashCommandDescriptor};
        use beamshift_harness::{
            DriverTurnEvent, HarnessModelAlias, SessionStartSpec, TurnRequest,
        };

        struct RecordingSink {
            tx: mpsc::UnboundedSender<DriverTurnEvent>,
            aliases: Arc<Mutex<Vec<HarnessModelAlias>>>,
        }

        impl TurnEventSink for RecordingSink {
            fn emit(&self, event: DriverTurnEvent) {
                drop(self.tx.send(event));
            }

            fn update_commands(&self, _commands: Vec<SlashCommandDescriptor>) {}

            fn record_model_aliases(&self, aliases: Vec<HarnessModelAlias>) {
                if let Ok(mut guard) = self.aliases.lock() {
                    guard.extend(aliases);
                }
            }
        }

        let dir = TempDirGuard::new("beamshift-cc-synthetic")?;
        let script = dir.0.join("fake-claude-synthetic");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"system","subtype":"init","session_id":"cc-syn-1","model":"<synthetic>"}'
      printf '%s\n' '{"type":"control_response","session_id":"cc-syn-1","response":{"subtype":"success","request_id":"init-1","response":{"models":[],"commands":[]}}}'
      ;;
    *'"type":"user"'*)
      printf '%s\n' '{"type":"assistant","message":{"model":"<synthetic>","content":[{"type":"text","text":"Failed to authenticate: OAuth session expired and could not be refreshed"}]}}'
      printf '%s\n' '{"type":"result","subtype":"error","is_error":true,"result":"Failed to authenticate: OAuth session expired and could not be refreshed"}'
      ;;
  esac
done
"#,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let observed_aliases = Arc::new(Mutex::new(Vec::new()));
        let sink: Arc<dyn TurnEventSink> = Arc::new(RecordingSink {
            tx,
            aliases: Arc::clone(&observed_aliases),
        });
        let spec = SessionStartSpec {
            harness: HarnessId::parse("cc")?,
            cwd: dir.0.to_string_lossy().into_owned(),
            session_dir: dir.0.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("opus"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        };
        let started =
            super::start_claude_session(spec, script.into_os_string(), sink, true).await?;
        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-syn-1"),
                prompt: String::from("review"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let received = rx.recv().await.ok_or("expected TurnFailed event")?;
        assert_eq!(received.turn_id, "t-syn-1");
        assert!(matches!(
            received.event,
            HarnessTurnEvent::TurnFailed { ref message } if message.contains("OAuth session expired")
        ));
        assert!(rx.try_recv().is_err());
        started.handle.close().await?;

        let aliases = observed_aliases
            .lock()
            .map_err(|_| "alias mutex poisoned")?
            .clone();
        assert!(aliases.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn start_claude_session_default_mode_disallows_ask_user_question()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_contracts::{ReasoningEffortLevel, SlashCommandDescriptor};
        use beamshift_harness::{DriverTurnEvent, SessionStartSpec, TurnEventSink};

        struct NoopSink;

        impl TurnEventSink for NoopSink {
            fn emit(&self, _event: DriverTurnEvent) {}

            fn update_commands(&self, _commands: Vec<SlashCommandDescriptor>) {}
        }

        struct TempDirGuard(PathBuf);

        impl Drop for TempDirGuard {
            fn drop(&mut self) {
                if std::fs::remove_dir_all(&self.0).is_err() {}
            }
        }

        let dir = TempDirGuard(
            std::env::temp_dir().join(format!("beamshift-cc-no-ask-{}", Uuid::new_v4())),
        );
        std::fs::create_dir_all(&dir.0)?;
        let args_log = dir.0.join("args.log");
        let env_log = dir.0.join("env.log");
        let script = dir.0.join("fake-claude");
        write_executable_test_script(
            &script,
            &format!(
                r#"#!/bin/sh
printf '%s\n' "$@" > '{}'
printf '%s' "${{CLAUDE_CODE_DISABLE_AUTO_MEMORY:-}}" > '{}'
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{{"type":"control_response","session_id":"cc-no-ask-1","response":{{"subtype":"success","request_id":"init-1","response":{{"models":[],"commands":[]}}}}}}'
      ;;
  esac
done
"#,
                args_log.display(),
                env_log.display(),
            ),
        )?;

        let sink: Arc<dyn TurnEventSink> = Arc::new(NoopSink);
        let spec = SessionStartSpec {
            harness: HarnessId::parse("cc")?,
            cwd: dir.0.to_string_lossy().into_owned(),
            session_dir: dir.0.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("opus"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        };
        let started =
            super::start_claude_session(spec, script.into_os_string(), sink, true).await?;
        started.handle.close().await?;

        let recorded_args: Vec<String> = std::fs::read_to_string(&args_log)?
            .lines()
            .map(str::to_owned)
            .collect();
        let disallowed_idx = recorded_args
            .iter()
            .position(|arg| arg == "--disallowedTools")
            .ok_or("missing --disallowedTools")?;
        assert_eq!(
            recorded_args.get(disallowed_idx + 1).map(String::as_str),
            Some("AskUserQuestion")
        );
        let settings_idx = recorded_args
            .iter()
            .position(|arg| arg == "--settings")
            .ok_or("missing --settings")?;
        assert_eq!(
            recorded_args.get(settings_idx + 1).map(String::as_str),
            Some(r#"{"autoMemoryEnabled":false}"#)
        );
        assert_eq!(std::fs::read_to_string(&env_log)?, "1");
        Ok(())
    }

    fn bg_test_spec(
        dir: &Path,
    ) -> Result<beamshift_harness::SessionStartSpec, Box<dyn std::error::Error>> {
        Ok(beamshift_harness::SessionStartSpec {
            harness: HarnessId::parse("cc")?,
            cwd: dir.to_string_lossy().into_owned(),
            session_dir: dir.to_string_lossy().into_owned(),
            attachments_root: None,
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("claude-sonnet-4-6"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: beamshift_harness::SessionToolPolicy::default(),
        })
    }

    async fn recv_until_event(
        rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
        predicate: impl Fn(&DriverTurnEvent) -> bool,
    ) -> Result<Vec<DriverTurnEvent>, &'static str> {
        let mut collected = Vec::new();
        while let Some(ev) = rx.recv().await {
            let matched = predicate(&ev);
            collected.push(ev);
            if matched {
                return Ok(collected);
            }
        }
        Err("channel closed before expected claude turn event")
    }

    #[tokio::test]
    async fn claude_background_task_waits_supports_steer_and_enriches_from_bash_tool_use()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_harness::{SteerTurnRequest, TurnRequest};
        use std::sync::Arc;

        let dir = TempDirGuard::new("beamshift-cc-bg-steer")?;
        let script = dir.0.join("fake-claude-bg-steer");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-bg-1","response":{"subtype":"success","request_id":"init-1","response":{"models":[],"commands":[]}}}'
      ;;
    *'"text":"start-bg"'*)
      printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_start","index":0,"content_block":{"type":"tool_use","id":"toolu_bash_1","name":"Bash","input":{}}}}'
      printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_delta","index":0,"delta":{"type":"input_json_delta","partial_json":"{\"command\":\"cargo test --workspace\",\"run_in_background\":true}"}}}'
      printf '%s\n' '{"type":"stream_event","event":{"type":"content_block_stop","index":0}}'
      printf '%s\n' '{"type":"system","subtype":"task_started","task_id":"b1","tool_use_id":"toolu_bash_1","description":"Run workspace tests","task_type":"local_bash"}'
      printf '%s\n' '{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_bash_1","content":"Command running in background with ID: b1"}]}}'
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-sonnet-4-6","content":[{"type":"text","text":"Started tests in background."}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
    *'"text":"check-status"'*)
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-sonnet-4-6","content":[{"type":"text","text":"Still running tests."}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
  esac
done
"#,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let started = super::start_claude_session(
            bg_test_spec(&dir.0)?,
            script.into_os_string(),
            sink,
            false,
        )
        .await?;
        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-bg-1"),
                prompt: String::from("start-bg"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let first_phase = recv_until_event(&mut rx, |ev| {
            ev.event == HarnessTurnEvent::TurnWaitingForBackground
        })
        .await?;
        assert!(first_phase.iter().all(|ev| ev.turn_id == "t-bg-1"
            && !matches!(ev.event, HarnessTurnEvent::TurnCompleted { .. })));
        let bg_tasks = first_phase
            .iter()
            .find_map(|ev| match &ev.event {
                HarnessTurnEvent::BackgroundTasksUpdated { tasks } => Some(tasks),
                _ => None,
            })
            .ok_or("missing BackgroundTasksUpdated")?;
        assert_eq!(bg_tasks.len(), 1);
        assert_eq!(bg_tasks[0].id, "b1");
        assert_eq!(bg_tasks[0].call_id.as_deref(), Some("toolu_bash_1"));
        assert_eq!(bg_tasks[0].tool_name, "Bash");
        assert_eq!(bg_tasks[0].command, "cargo test --workspace");
        assert_eq!(bg_tasks[0].full_command, "cargo test --workspace");
        assert!(bg_tasks[0].started_at_ms > 0);
        assert!(rx.try_recv().is_err());

        let flushed_seq = started
            .handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-bg-1"),
                prompt: String::from("check-status"),
                attachments: Vec::new(),
            })
            .await?;
        assert_eq!(flushed_seq, None);

        let steer_phase = recv_until_event(&mut rx, |ev| {
            ev.event == HarnessTurnEvent::TurnWaitingForBackground
        })
        .await?;
        assert_eq!(
            steer_phase.first().map(|ev| &ev.event),
            Some(&HarnessTurnEvent::TurnResumedFromBackground)
        );
        assert!(steer_phase.iter().any(|ev| matches!(
            &ev.event,
            HarnessTurnEvent::TextEnd { content, .. } if content == "Still running tests."
        )));
        assert!(
            !steer_phase
                .iter()
                .any(|ev| matches!(ev.event, HarnessTurnEvent::TurnCompleted { .. }))
        );

        started.handle.close().await?;
        Ok(())
    }

    const MULTI_BG_CLAUDE_SCRIPT: &str = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-bg-2","response":{"subtype":"success","request_id":"init-1","response":{"models":[],"commands":[]}}}'
      ;;
    *'"text":"run-two"'*)
      printf '%s\n' '{"type":"system","subtype":"task_started","task_id":"b1","description":"build server","task_type":"local_bash"}'
      printf '%s\n' '{"type":"system","subtype":"task_started","task_id":"b2","description":"review diff","task_type":"local_agent"}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      printf '%s\n' '{"type":"system","subtype":"task_notification","task_id":"b1","status":"completed"}'
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-sonnet-4-6","content":[{"type":"text","text":"b1 finished, still waiting on b2."}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      printf '%s\n' '{"type":"system","subtype":"task_notification","task_id":"b2","status":"completed"}'
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-sonnet-4-6","content":[{"type":"text","text":"All background tasks done."}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn claude_multiple_background_tasks_complete_and_stream_oob_continuation()
    -> Result<(), Box<dyn std::error::Error>> {
        use std::sync::Arc;

        use beamshift_harness::TurnRequest;

        let dir = TempDirGuard::new("beamshift-cc-bg-multi")?;
        let script = dir.0.join("fake-claude-bg-multi");
        write_executable_test_script(&script, MULTI_BG_CLAUDE_SCRIPT)?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let started = super::start_claude_session(
            bg_test_spec(&dir.0)?,
            script.into_os_string(),
            sink,
            false,
        )
        .await?;
        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-multi"),
                prompt: String::from("run-two"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let primary_events = recv_until_event(&mut rx, |ev| {
            ev.turn_id == "t-multi"
                && matches!(
                    ev.event,
                    HarnessTurnEvent::TurnCompleted { cancelled: false }
                )
        })
        .await?;
        let waiting_count = primary_events
            .iter()
            .filter(|ev| ev.event == HarnessTurnEvent::TurnWaitingForBackground)
            .count();
        assert_eq!(waiting_count, 2);
        assert!(
            primary_events
                .iter()
                .any(|ev| ev.event == HarnessTurnEvent::TurnResumedFromBackground)
        );
        let bg_snapshots: Vec<Vec<String>> = primary_events
            .iter()
            .filter_map(|ev| match &ev.event {
                HarnessTurnEvent::BackgroundTasksUpdated { tasks } => {
                    Some(tasks.iter().map(|task| task.id.clone()).collect())
                }
                _ => None,
            })
            .collect();
        assert_eq!(
            bg_snapshots,
            vec![
                vec![String::from("b1")],
                vec![String::from("b1"), String::from("b2")],
                vec![String::from("b2")],
                Vec::<String>::new(),
            ]
        );

        let oob_events = recv_until_event(&mut rx, |ev| {
            matches!(
                ev.event,
                HarnessTurnEvent::TurnCompleted { cancelled: false }
            )
        })
        .await?;
        let oob_turn_id = oob_events
            .first()
            .map(|ev| ev.turn_id.clone())
            .ok_or("missing oob turn events")?;
        assert!(oob_turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX));
        assert!(oob_events.iter().all(|ev| ev.turn_id == oob_turn_id));
        assert!(oob_events.iter().any(|ev| matches!(
            &ev.event,
            HarnessTurnEvent::TextEnd { content, .. } if content == "All background tasks done."
        )));

        started.handle.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn claude_cancel_while_waiting_for_background_clears_tasks_and_completes_immediately()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_harness::TurnRequest;
        use std::sync::Arc;

        let dir = TempDirGuard::new("beamshift-cc-bg-cancel")?;
        let script = dir.0.join("fake-claude-bg-cancel");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-bg-3","response":{"subtype":"success","request_id":"init-1","response":{"models":[],"commands":[]}}}'
      ;;
    *'"text":"wait-forever"'*)
      printf '%s\n' '{"type":"system","subtype":"task_started","task_id":"b-cancel","description":"sleep 999","task_type":"local_bash"}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
  esac
done
"#,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let started = super::start_claude_session(
            bg_test_spec(&dir.0)?,
            script.into_os_string(),
            sink,
            false,
        )
        .await?;
        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-cancel"),
                prompt: String::from("wait-forever"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        assert!(
            !recv_until_event(&mut rx, |ev| {
                ev.event == HarnessTurnEvent::TurnWaitingForBackground
            })
            .await?
            .is_empty()
        );

        let (cancel_tx, cancel_rx) = tokio::sync::oneshot::channel();
        started
            .handle
            .commands_sender()
            .send(beamshift_harness::SessionCommand::CancelTurn {
                turn_id: String::from("t-cancel"),
                reply: cancel_tx,
            })?;
        cancel_rx.await??;
        let cancel_events = recv_until_event(&mut rx, |ev| {
            matches!(
                ev.event,
                HarnessTurnEvent::TurnCompleted { cancelled: true }
            )
        })
        .await?;
        assert_eq!(
            cancel_events
                .into_iter()
                .map(|ev| ev.event)
                .collect::<Vec<_>>(),
            vec![
                HarnessTurnEvent::BackgroundTasksUpdated { tasks: Vec::new() },
                HarnessTurnEvent::TurnCompleted { cancelled: true },
            ]
        );

        started.handle.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn claude_set_model_control_response_processes_background_task_notification()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_harness::TurnRequest;
        use std::sync::Arc;

        let dir = TempDirGuard::new("beamshift-cc-set-model-bg")?;
        let script = dir.0.join("fake-claude-set-model-bg");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-sm-1","response":{"subtype":"success","request_id":"init-1","response":{"models":[],"commands":[]}}}'
      ;;
    *'"text":"kick-off"'*)
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      printf '%s\n' '{"type":"system","subtype":"task_started","task_id":"b-sm","description":"watch build","task_type":"local_bash"}'
      ;;
    *'"subtype":"set_model"'*)
      req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
      printf '%s\n' '{"type":"system","subtype":"task_notification","task_id":"b-sm","status":"completed"}'
      printf '{"type":"control_response","session_id":"cc-sm-1","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$req_id"
      ;;
    *'"text":"after-switch"'*)
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-opus-4-6","content":[{"type":"text","text":"Switched cleanly."}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
  esac
done
"#,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let started = super::start_claude_session(
            bg_test_spec(&dir.0)?,
            script.into_os_string(),
            sink,
            false,
        )
        .await?;
        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-1"),
                prompt: String::from("kick-off"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        assert!(
            !recv_until_event(&mut rx, |ev| {
                ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX)
                    && ev.event == HarnessTurnEvent::TurnWaitingForBackground
            })
            .await?
            .is_empty()
        );

        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-2"),
                prompt: String::from("after-switch"),
                attachments: Vec::new(),
                model: Some(String::from("claude-opus-4-6")),
                reasoning_effort: None,
            })
            .await?;

        let second_events = recv_until_event(&mut rx, |ev| {
            ev.turn_id == "t-2"
                && matches!(
                    ev.event,
                    HarnessTurnEvent::TurnCompleted { cancelled: false }
                )
        })
        .await?;
        assert!(second_events.iter().any(|ev| {
            ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX)
                && matches!(
                    ev.event,
                    HarnessTurnEvent::TurnCompleted { cancelled: false }
                )
        }));
        assert!(!second_events.iter().any(|ev| {
            ev.turn_id == "t-2"
                && matches!(
                    ev.event,
                    HarnessTurnEvent::BackgroundTasksUpdated { .. }
                        | HarnessTurnEvent::TurnWaitingForBackground
                )
        }));

        started.handle.close().await?;
        Ok(())
    }

    async fn start_bg_script_session(
        dir: &TempDirGuard,
        script_body: &str,
    ) -> Result<
        (
            beamshift_harness::LiveSessionHandle,
            mpsc::UnboundedReceiver<DriverTurnEvent>,
        ),
        Box<dyn std::error::Error>,
    > {
        let script = dir.0.join("fake-claude-bg-session");
        write_executable_test_script(&script, script_body)?;
        let (tx, rx) = mpsc::unbounded_channel();
        let sink: std::sync::Arc<dyn TurnEventSink> = std::sync::Arc::new(ChannelSink(tx));
        let started = super::start_claude_session(
            bg_test_spec(&dir.0)?,
            script.into_os_string(),
            sink,
            false,
        )
        .await?;
        Ok((started.handle, rx))
    }

    fn bg_turn_request(
        turn_id: &str,
        prompt: &str,
        model: Option<&str>,
    ) -> beamshift_harness::TurnRequest {
        beamshift_harness::TurnRequest {
            turn_id: turn_id.to_owned(),
            prompt: prompt.to_owned(),
            attachments: Vec::new(),
            model: model.map(str::to_owned),
            reasoning_effort: None,
        }
    }

    fn bg_command_request(
        turn_id: &str,
        model: Option<&str>,
    ) -> beamshift_harness::SlashCommandRequest {
        beamshift_harness::SlashCommandRequest {
            turn_id: turn_id.to_owned(),
            name: String::from("status"),
            args: String::new(),
            model: model.map(str::to_owned),
            reasoning_effort: None,
        }
    }

    async fn recv_waiting_oob_turn_id(
        rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
    ) -> Result<String, &'static str> {
        recv_until_event(rx, |ev| {
            ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX)
                && ev.event == HarnessTurnEvent::TurnWaitingForBackground
        })
        .await?
        .pop()
        .map(|ev| ev.turn_id)
        .ok_or("missing waiting oob turn")
    }

    fn carries_single_task(ev: &DriverTurnEvent, turn_id: &str, task_id: &str) -> bool {
        ev.turn_id == turn_id
            && matches!(
                &ev.event,
                HarnessTurnEvent::BackgroundTasksUpdated { tasks }
                    if tasks.len() == 1 && tasks[0].id == task_id
            )
    }

    fn is_clean_completion(ev: &DriverTurnEvent, turn_id: &str) -> bool {
        ev.turn_id == turn_id && ev.event == HarnessTurnEvent::TurnCompleted { cancelled: false }
    }

    const FOREGROUND_OOB_CLAUDE_SCRIPT: &str = r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-fg-1","response":{"subtype":"success","request_id":"init-1","response":{"models":[],"commands":[{"name":"status","description":"Show status"}]}}}'
      ;;
    *'"text":"kick-fg-oob"'*)
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      printf '%s\n' '{"type":"system","subtype":"task_started","task_id":"b-fg","description":"long build","task_type":"local_bash"}'
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-sonnet-4-6","content":[{"type":"text","text":"Progress update while still running."}]}}'
      ;;
    *'"text":"finish-oob"'*)
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-sonnet-4-6","content":[{"type":"text","text":"Oob run finished."}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
    *'"text":"next-prompt"'*)
      printf '%s\n' '{"type":"system","subtype":"task_notification","task_id":"b-fg","status":"completed"}'
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-sonnet-4-6","content":[{"type":"text","text":"Handled next prompt."}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn claude_foreground_oob_turn_rejects_new_turns_until_it_waits_then_hands_off_tasks()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDirGuard::new("beamshift-cc-fg-oob")?;
        let (handle, mut rx) = start_bg_script_session(&dir, FOREGROUND_OOB_CLAUDE_SCRIPT).await?;
        handle
            .run_turn(bg_turn_request("t-fg-1", "kick-fg-oob", None))
            .await?;
        let oob_id = recv_until_event(&mut rx, |ev| {
            matches!(
                &ev.event,
                HarnessTurnEvent::TextEnd { content, .. }
                    if content == "Progress update while still running."
            )
        })
        .await?
        .pop()
        .map(|ev| ev.turn_id)
        .ok_or("expected foreground oob turn id")?;
        assert!(oob_id.starts_with(super::OUT_OF_TURN_ID_PREFIX));

        assert!(matches!(
            handle
                .run_turn(bg_turn_request("t-early", "next-prompt", None))
                .await,
            Err(beamshift_harness::DriverError::TurnAlreadyRunning)
        ));
        assert!(matches!(
            handle
                .run_command(bg_command_request("c-early", None))
                .await,
            Err(beamshift_harness::DriverError::TurnAlreadyRunning)
        ));

        assert_eq!(
            handle
                .steer_turn(beamshift_harness::SteerTurnRequest {
                    turn_id: oob_id.clone(),
                    prompt: String::from("finish-oob"),
                    attachments: Vec::new(),
                })
                .await?,
            None
        );
        let oob_events = recv_until_event(&mut rx, |ev| {
            ev.event == HarnessTurnEvent::TurnWaitingForBackground
        })
        .await?;
        assert!(oob_events.iter().all(|ev| ev.turn_id == oob_id));
        assert!(oob_events.iter().any(|ev| matches!(
            &ev.event,
            HarnessTurnEvent::TextEnd { content, .. } if content == "Oob run finished."
        )));

        handle
            .run_turn(bg_turn_request("t-fg-2", "next-prompt", None))
            .await?;
        let events = recv_until_event(&mut rx, |ev| is_clean_completion(ev, "t-fg-2")).await?;
        assert!(is_clean_completion(&events[0], &oob_id));
        assert!(carries_single_task(&events[1], "t-fg-2", "b-fg"));
        assert!(events[1..].iter().all(|ev| ev.turn_id == "t-fg-2"));
        assert!(events.iter().any(|ev| matches!(
            &ev.event,
            HarnessTurnEvent::TextEnd { content, .. } if content == "Handled next prompt."
        )));

        handle.close().await?;
        Ok(())
    }

    const REJECTED_MODEL_CLAUDE_SCRIPT: &str = r#"#!/bin/sh
while IFS= read -r line; do
  req_id=$(printf '%s' "$line" | sed -n 's/.*"request_id":"\([^"]*\)".*/\1/p')
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-rm-1","response":{"subtype":"success","request_id":"init-1","response":{"models":[],"commands":[{"name":"status","description":"Show status"}]}}}'
      ;;
    *'"text":"kick-off"'*)
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      printf '%s\n' '{"type":"system","subtype":"task_started","task_id":"b-rm","description":"watch build","task_type":"local_bash"}'
      ;;
    *'"model":"rejected-after-finish"'*)
      printf '%s\n' '{"type":"system","subtype":"task_notification","task_id":"b-rm","status":"completed"}'
      printf '{"type":"control_response","session_id":"cc-rm-1","response":{"subtype":"error","request_id":"%s","error":"unknown model"}}\n' "$req_id"
      ;;
    *'"model":"rejected"'*)
      printf '{"type":"control_response","session_id":"cc-rm-2","response":{"subtype":"error","request_id":"%s","error":"unknown model"}}\n' "$req_id"
      ;;
    *'"subtype":"set_model"'*)
      printf '{"type":"control_response","session_id":"cc-rm-3","response":{"subtype":"success","request_id":"%s","response":{}}}\n' "$req_id"
      ;;
    *'"text":"/status"'*)
      printf '%s\n' '{"type":"assistant","message":{"model":"claude-opus-4-6","content":[{"type":"text","text":"Status OK."}]}}'
      printf '%s\n' '{"type":"result","subtype":"success","is_error":false}'
      ;;
  esac
done
"#;

    #[tokio::test]
    async fn claude_rejected_model_keeps_waiting_oob_turn_and_command_hands_off_its_tasks()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDirGuard::new("beamshift-cc-rejected-model")?;
        let (handle, mut rx) = start_bg_script_session(&dir, REJECTED_MODEL_CLAUDE_SCRIPT).await?;
        handle
            .run_turn(bg_turn_request("t-1", "kick-off", None))
            .await?;
        let oob_id = recv_waiting_oob_turn_id(&mut rx).await?;

        assert!(matches!(
            handle
                .run_turn(bg_turn_request("t-2", "never-sent", Some("rejected")))
                .await,
            Err(beamshift_harness::DriverError::Protocol { .. })
        ));
        assert!(matches!(
            handle
                .run_command(bg_command_request("c-1", Some("rejected")))
                .await,
            Err(beamshift_harness::DriverError::Protocol { .. })
        ));
        handle
            .run_command(bg_command_request("c-2", Some("claude-opus-4-6")))
            .await?;

        let events = recv_until_event(&mut rx, |ev| {
            ev.turn_id == "c-2" && ev.event == HarnessTurnEvent::TurnWaitingForBackground
        })
        .await?;
        let completed_at = events
            .iter()
            .position(|ev| is_clean_completion(ev, &oob_id))
            .ok_or("waiting oob turn never completed")?;
        let (before, after) = events.split_at(completed_at);
        assert!(before.iter().all(|ev| ev.turn_id == oob_id));
        assert_eq!(
            before
                .iter()
                .filter(|ev| carries_single_task(ev, &oob_id, "b-rm"))
                .count(),
            2
        );
        assert!(carries_single_task(&after[1], "c-2", "b-rm"));
        assert!(after[1..].iter().all(|ev| ev.turn_id == "c-2"));

        handle.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn claude_task_finishing_during_rejected_model_completes_waiting_oob_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        let dir = TempDirGuard::new("beamshift-cc-rejected-finish")?;
        let (handle, mut rx) = start_bg_script_session(&dir, REJECTED_MODEL_CLAUDE_SCRIPT).await?;
        handle
            .run_turn(bg_turn_request("t-1", "kick-off", None))
            .await?;
        let oob_id = recv_waiting_oob_turn_id(&mut rx).await?;

        assert!(
            handle
                .run_turn(bg_turn_request(
                    "t-2",
                    "never-sent",
                    Some("rejected-after-finish")
                ))
                .await
                .is_err()
        );
        let events = recv_until_event(&mut rx, |ev| is_clean_completion(ev, &oob_id)).await?;
        assert_eq!(
            events.into_iter().map(|ev| ev.event).collect::<Vec<_>>(),
            vec![
                HarnessTurnEvent::BackgroundTasksUpdated { tasks: Vec::new() },
                HarnessTurnEvent::TurnCompleted { cancelled: false },
            ]
        );

        handle.close().await?;
        Ok(())
    }

    #[tokio::test]
    async fn claude_error_result_with_active_background_task_hands_off_to_waiting_oob_turn()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_harness::TurnRequest;
        use std::sync::Arc;

        let dir = TempDirGuard::new("beamshift-cc-err-bg")?;
        let script = dir.0.join("fake-claude-err-bg");
        write_executable_test_script(
            &script,
            r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"subtype":"initialize"'*)
      printf '%s\n' '{"type":"control_response","session_id":"cc-err-bg-1","response":{"subtype":"success","request_id":"init-1","response":{"models":[],"commands":[]}}}'
      ;;
    *'"text":"fail-with-bg"'*)
      printf '%s\n' '{"type":"system","subtype":"task_started","task_id":"b-survive","description":"cargo build","task_type":"local_bash"}'
      printf '%s\n' '{"type":"result","subtype":"error","is_error":true,"result":"API overloaded"}'
      printf '%s\n' '{"type":"system","subtype":"task_notification","task_id":"b-survive","status":"completed"}'
      ;;
  esac
done
"#,
        )?;

        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
        let started = super::start_claude_session(
            bg_test_spec(&dir.0)?,
            script.into_os_string(),
            sink,
            false,
        )
        .await?;
        started
            .handle
            .run_turn(TurnRequest {
                turn_id: String::from("t-err-1"),
                prompt: String::from("fail-with-bg"),
                attachments: Vec::new(),
                model: None,
                reasoning_effort: None,
            })
            .await?;

        let events = recv_until_event(&mut rx, |ev| {
            ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX)
                && matches!(
                    ev.event,
                    HarnessTurnEvent::TurnCompleted { cancelled: false }
                )
        })
        .await?;

        let failed_pos = events
            .iter()
            .position(|ev| {
                ev.turn_id == "t-err-1"
                    && matches!(
                        &ev.event,
                        HarnessTurnEvent::TurnFailed { message } if message == "API overloaded"
                    )
            })
            .ok_or("expected TurnFailed on t-err-1")?;
        let oob_bg_pos = events
            .iter()
            .position(|ev| {
                ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX)
                    && matches!(
                        &ev.event,
                        HarnessTurnEvent::BackgroundTasksUpdated { tasks }
                            if tasks.len() == 1 && tasks[0].id == "b-survive"
                    )
            })
            .ok_or("expected BackgroundTasksUpdated on waiting oob turn")?;
        let oob_wait_pos = events
            .iter()
            .position(|ev| {
                ev.turn_id.starts_with(super::OUT_OF_TURN_ID_PREFIX)
                    && ev.event == HarnessTurnEvent::TurnWaitingForBackground
            })
            .ok_or("expected TurnWaitingForBackground on waiting oob turn")?;
        assert!(failed_pos < oob_bg_pos);
        assert!(oob_bg_pos < oob_wait_pos);

        started.handle.close().await?;
        Ok(())
    }

    #[test]
    fn claude_task_progress_preserves_explicit_task_tool_name_and_upgrades_fallback()
    -> Result<(), Box<dyn std::error::Error>> {
        let mut tracker = super::ClaudeBackgroundTaskTracker::default();
        drop(tracker.recent_tool_calls.insert(
            String::from("toolu_task_1"),
            (
                String::from("Task"),
                String::from(r#"{"description":"Audit module"}"#),
            ),
        ));

        let explicit_start: super::ClaudeIncoming = serde_json::from_value(serde_json::json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "t-explicit",
            "tool_use_id": "toolu_task_1",
            "description": "Audit module"
        }))?;
        assert!(tracker.observe_system_event(&explicit_start));

        let explicit_progress: super::ClaudeIncoming = serde_json::from_value(serde_json::json!({
            "type": "system",
            "subtype": "task_progress",
            "task_id": "t-explicit",
            "last_tool_name": "Read",
            "description": "Reading lib.rs"
        }))?;
        assert!(!tracker.observe_system_event(&explicit_progress));

        let fallback_start: super::ClaudeIncoming = serde_json::from_value(serde_json::json!({
            "type": "system",
            "subtype": "task_started",
            "task_id": "t-fallback"
        }))?;
        assert!(tracker.observe_system_event(&fallback_start));

        let fallback_progress: super::ClaudeIncoming = serde_json::from_value(serde_json::json!({
            "type": "system",
            "subtype": "task_progress",
            "task_id": "t-fallback",
            "last_tool_name": "Bash",
            "description": "Running cargo check"
        }))?;
        assert!(tracker.observe_system_event(&fallback_progress));

        let tasks = tracker.snapshot();
        assert_eq!(tasks.len(), 2);
        let explicit = tasks
            .iter()
            .find(|task| task.id == "t-explicit")
            .ok_or("missing t-explicit")?;
        assert_eq!(explicit.tool_name, "Task");
        assert_eq!(explicit.command, "Audit module");

        let fallback = tasks
            .iter()
            .find(|task| task.id == "t-fallback")
            .ok_or("missing t-fallback")?;
        assert_eq!(fallback.tool_name, "Bash");
        assert_eq!(fallback.command, "Running cargo check");
        Ok(())
    }
}
