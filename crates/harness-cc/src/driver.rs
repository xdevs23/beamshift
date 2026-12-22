// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::sync::Arc;

use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent};
use beamshift_contracts::{ReasoningEffortLevel, SlashCommandDescriptor};
#[cfg(feature = "terminal-session-import")]
use beamshift_harness::TerminalSessionStore;
use beamshift_harness::{
    BoxFuture, CancelSessionPolicy, ChildProcess, CompactSupport, DriverError, DriverTurnEvent,
    ForkSupport, HarnessCapabilities, HarnessDescriptor, HarnessDiscovery, HarnessDriver,
    HarnessEntrypoint, HarnessManifest, HarnessModel, ImagePromptSupport, LiveSessionHandle,
    PreparedTurnAttachments, SessionCommand, SessionStartSpec, SlashCommandRequest, StartedSession,
    SteerTurnRequest, TurnEventSink, TurnRequest, apply_beamshift_mcp_config_env,
    compose_turn_text, format_slash_command_prompt, normalize_slash_commands, parse_effort_token,
    pick_preferred_effort, prepare_turn_attachments, reply_oneshot, resolve_harness_program,
    resolve_mcp_config_path, sort_and_dedup_efforts, validate_advertised_command,
};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use tokio::process::Command;
use tokio::sync::mpsc;
use tracing::warn;
use uuid::Uuid;

#[cfg(feature = "terminal-session-import")]
use crate::terminal_sessions::CLAUDE_TERMINAL_SESSION_STORE;

const CC_ENTRYPOINTS: &[HarnessEntrypoint] = &[
    HarnessEntrypoint {
        id: "cc",
        label: "Claude Code",
        flag: "--entrypoint cc",
        package_name: None,
    },
    HarnessEntrypoint {
        id: "10x",
        label: "Claude Code 10x",
        flag: "--entrypoint 10x",
        package_name: Some("claude-code-10x"),
    },
];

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
    #[serde(default)]
    display_name: String,
    #[serde(default)]
    supports_effort: bool,
    #[serde(default)]
    supported_effort_levels: Vec<String>,
    #[serde(default)]
    supports_thinking_off: bool,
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

    let response = wait_control_response(&mut child, &init_id).await;
    child.terminate().await;
    let (payload, _) = response?;

    let (raw_models, raw_commands) = match payload {
        Some(data) => (data.models, data.commands),
        None => (Vec::new(), Vec::new()),
    };
    let models = raw_models.into_iter().map(map_claude_model).collect();
    let commands = parse_claude_commands(raw_commands);
    Ok(HarnessDiscovery {
        models,
        commands: Some(commands),
    })
}

fn map_claude_model(info: ClaudeModelInfo) -> HarnessModel {
    let mut supported_efforts = Vec::new();
    if info.supports_effort {
        for raw_level in &info.supported_effort_levels {
            if let Some(level) = parse_effort_token(raw_level) {
                supported_efforts.push(level);
            }
        }
    }
    if info.supports_thinking_off || !info.supports_effort {
        supported_efforts.push(ReasoningEffortLevel::None);
    }
    if supported_efforts.is_empty() {
        supported_efforts.push(ReasoningEffortLevel::None);
    } else {
        sort_and_dedup_efforts(&mut supported_efforts);
    }
    let default_effort = pick_preferred_effort(&supported_efforts, None);
    let name = if info.display_name.is_empty() {
        info.value.clone()
    } else {
        info.display_name
    };
    HarnessModel {
        id: info.value,
        name,
        context: None,
        default_effort,
        supported_efforts,
    }
}

async fn wait_control_response(
    child: &mut ChildProcess,
    request_id: &str,
) -> Result<(Option<ControlResponsePayload>, Option<String>), DriverError> {
    let mut seen_session_id = None;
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
        if let Some(sid) = incoming.session_id {
            seen_session_id = Some(sid);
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
            return Ok((envelope.response, seen_session_id));
        }
    }
}

fn spawn_claude_live(
    program: &OsStr,
    spec: &SessionStartSpec,
    initial_session_id: Option<&str>,
    fork_session: bool,
) -> Result<ChildProcess, DriverError> {
    let mut command = Command::new(program);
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
    ];
    if !spec.model.is_empty() {
        args.push("--model".to_owned());
        args.push(spec.model.clone());
    }
    if let Some(effort) = claude_effort_arg(spec.reasoning_effort) {
        args.push("--effort".to_owned());
        args.push(effort.to_owned());
    }
    if spec.disable_tools {
        args.push("--tools".to_owned());
        args.push(String::new());
        args.push("--strict-mcp-config".to_owned());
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
    if spec.disable_tools {
        prompt_parts.push("Do not call any tools or run commands.".to_owned());
    }
    if !prompt_parts.is_empty() {
        args.push("--append-system-prompt".to_owned());
        args.push(prompt_parts.join("\n\n"));
    }
    if spec.disable_subagents && !spec.disable_tools {
        args.push("--disallowedTools".to_owned());
        args.push("Agent".to_owned());
        args.push("Task".to_owned());
        args.push("TeamCreate".to_owned());
        args.push("SendMessage".to_owned());
    }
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
    let configured = command.args(args).current_dir(&spec.cwd);
    let beamshift_mcp = spec.effective_beamshift_mcp_config_path()?;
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

    let (init_payload, seen_session_id) = match wait_control_response(&mut child, &init_id).await {
        Ok(res) => res,
        Err(err) => {
            child.terminate().await;
            return Err(err);
        }
    };
    let commands =
        parse_claude_commands(init_payload.map(|data| data.commands).unwrap_or_default());

    let session_id = seen_session_id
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

struct ActiveClaudeTurn {
    turn_id: String,
    cancel_requested: bool,
    open_blocks: BTreeMap<usize, OpenBlock>,
    saw_stream_events: bool,
    steer_epoch: u64,
}

impl ActiveClaudeTurn {
    fn stream_id(&self, kind: &str, index: usize) -> String {
        if self.steer_epoch == 0 {
            format!("{}-{kind}-{index}", self.turn_id)
        } else {
            format!("{}-{kind}-{index}-s{}", self.turn_id, self.steer_epoch)
        }
    }

    fn flush_all(&mut self, events: &dyn TurnEventSink) {
        let blocks = std::mem::take(&mut self.open_blocks);
        for (_, block) in blocks {
            emit_block_end(&self.turn_id, block, events);
        }
    }

    fn flush_streams_for_steer(&mut self, events: &dyn TurnEventSink) {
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
                emit_block_end(&self.turn_id, block, events);
            }
        }
        self.steer_epoch = self.steer_epoch.saturating_add(1);
    }

    fn handle_stream_event(&mut self, event: ClaudeStreamEvent, events: &dyn TurnEventSink) {
        let index = event.index.unwrap_or(0);
        self.saw_stream_events = true;
        match event.kind.as_str() {
            "content_block_start" => {
                if let Some(block) = event.content_block {
                    self.handle_content_block_start(index, block, events);
                }
            }
            "content_block_delta" => {
                if let Some(delta) = event.delta {
                    self.handle_content_block_delta(index, delta, events);
                }
            }
            "content_block_stop" => {
                if let Some(block) = self.open_blocks.remove(&index) {
                    emit_block_end(&self.turn_id, block, events);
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
                    emit_block_end(&self.turn_id, previous, events);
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
            emit_block_end(&self.turn_id, previous, events);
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

fn emit_block_end(turn_id: &str, block: OpenBlock, events: &dyn TurnEventSink) {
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
        } => HarnessTurnEvent::ToolCallEnd {
            call_id,
            name,
            input,
        },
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
        turn_id: &str,
    ) -> Result<(), DriverError> {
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
            self.restart_with_spec(resumed_spec, false, Some(turn_id))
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
            let (_, seen_sid) = wait_control_response(&mut self.child, &req_id).await?;
            if let Some(sid) = seen_sid {
                self.update_session_id(sid, Some(turn_id));
            }
            self.spec.model = model;
        }
        Ok(())
    }

    async fn start_turn(&mut self, request: TurnRequest) -> Result<(), DriverError> {
        if self.active_turn.is_some() {
            return Err(DriverError::TurnAlreadyRunning);
        }
        self.apply_model_and_effort(request.model, request.reasoning_effort, &request.turn_id)
            .await?;

        let prepared = prepare_turn_attachments(
            Path::new(&self.spec.cwd),
            &request.attachments,
            self.allow_inline_images,
        )
        .await;
        let user_msg = build_user_message(&request.prompt, prepared);
        self.child.send_json(&user_msg)?;
        self.active_turn = Some(ActiveClaudeTurn {
            turn_id: request.turn_id,
            cancel_requested: false,
            open_blocks: BTreeMap::new(),
            saw_stream_events: false,
            steer_epoch: 0,
        });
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
            Path::new(&self.spec.cwd),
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
            turn.flush_streams_for_steer(self.events.as_ref());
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
            validate_advertised_command(&self.spec.harness, &request.name, &self.known_commands)?;
        self.apply_model_and_effort(request.model, request.reasoning_effort, &request.turn_id)
            .await?;
        let text = format_slash_command_prompt(&command_name, &request.args);
        let user_msg = UserMessageOut {
            kind: "user",
            message: UserMessagePayload {
                role: "user",
                content: vec![UserContentBlock::Text { text }],
            },
        };
        self.child.send_json(&user_msg)?;
        self.active_turn = Some(ActiveClaudeTurn {
            turn_id: request.turn_id,
            cancel_requested: false,
            open_blocks: BTreeMap::new(),
            saw_stream_events: false,
            steer_epoch: 0,
        });
        Ok(())
    }

    fn cancel_turn(&mut self, turn_id: &str) -> Result<(), DriverError> {
        let Some(turn) = &mut self.active_turn else {
            return Ok(());
        };
        if turn.turn_id != turn_id {
            return Ok(());
        }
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
        let (init_payload, seen_sid) = match wait_control_response(&mut new_child, &req_id).await {
            Ok(res) => res,
            Err(err) => {
                new_child.terminate().await;
                return Err(err);
            }
        };
        let mut old_child = std::mem::replace(&mut self.child, new_child);
        old_child.terminate().await;
        self.spec = next_spec;
        let updated_commands =
            parse_claude_commands(init_payload.map(|data| data.commands).unwrap_or_default());
        if updated_commands != self.known_commands {
            self.known_commands.clone_from(&updated_commands);
            self.events.update_commands(updated_commands);
        }
        if let Some(sid) = seen_sid {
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
            if let Some(sid) = incoming.session_id {
                self.update_session_id(sid, None);
            }
            if incoming.kind == "system" && incoming.subtype.as_deref() == Some("compact_boundary")
            {
                saw_compact_boundary = true;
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
                emit_claude_compaction_event(
                    &incoming,
                    self.active_turn.as_mut(),
                    self.events.as_ref(),
                );
            }
            "stream_event" => {
                if let Some(event) = incoming.event {
                    self.handle_stream_event(event);
                }
            }
            "user" => {
                if let Some(message) = incoming.message {
                    self.handle_user_message(message);
                }
            }
            "assistant" => {
                if let Some(message) = incoming.message {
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
            turn.handle_stream_event(event, self.events.as_ref());
        }
    }

    fn handle_user_message(&mut self, message: ClaudeMessageBody) {
        let Some(turn) = &self.active_turn else {
            return;
        };
        emit_claude_user_message_events(message, &turn.turn_id, self.events.as_ref());
    }

    fn handle_assistant_fallback(&mut self, message: ClaudeMessageBody) {
        let Some(turn) = &self.active_turn else {
            return;
        };
        if turn.saw_stream_events {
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
            turn.flush_all(self.events.as_ref());
            turn.saw_stream_events = false;
            return;
        }
        let Some(mut turn) = self.active_turn.take() else {
            return;
        };
        turn.flush_all(self.events.as_ref());
        let event = if is_error == Some(true) && !cancelled {
            let message = result
                .filter(|msg| !msg.is_empty())
                .or_else(|| (!errors.is_empty()).then(|| errors.join("; ")))
                .unwrap_or_else(|| "claude turn failed".to_owned());
            HarnessTurnEvent::TurnFailed { message }
        } else {
            HarnessTurnEvent::TurnCompleted { cancelled }
        };
        emit_turn_event(self.events.as_ref(), &turn.turn_id, event);
    }

    fn fail_active_turn(&mut self, message: String) {
        if let Some(mut turn) = self.active_turn.take() {
            turn.flush_all(self.events.as_ref());
            emit_turn_event(
                self.events.as_ref(),
                &turn.turn_id,
                HarnessTurnEvent::TurnFailed { message },
            );
        }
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

fn emit_claude_user_message_events(
    message: ClaudeMessageBody,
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

fn emit_claude_compaction_event(
    incoming: &ClaudeIncoming,
    active_turn: Option<&mut ActiveClaudeTurn>,
    events: &dyn TurnEventSink,
) {
    if incoming.kind == "system"
        && incoming.subtype.as_deref() == Some("compact_boundary")
        && let Some(turn) = active_turn
    {
        turn.flush_all(events);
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
    use std::collections::BTreeMap;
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
    use tokio::sync::mpsc;
    use uuid::Uuid;

    use super::{
        ActiveClaudeTurn, ClaudeContentBlock, ClaudeDelta, ClaudeIncoming, ClaudeStreamEvent,
        ControlResponsePayload, build_user_message, emit_claude_compaction_event,
        emit_claude_user_message_events, parse_claude_commands,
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
                "claude test sink received command update"
            );
        }
    }

    fn new_turn() -> ActiveClaudeTurn {
        ActiveClaudeTurn {
            turn_id: String::from("turn-1"),
            cancel_requested: false,
            open_blocks: BTreeMap::new(),
            saw_stream_events: false,
            steer_epoch: 0,
        }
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
        }
    }

    fn block_stop(index: usize) -> ClaudeStreamEvent {
        ClaudeStreamEvent {
            kind: String::from("content_block_stop"),
            index: Some(index),
            content_block: None,
            delta: None,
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

        turn.handle_stream_event(thinking_start(0, Some("  ")), &sink);
        turn.handle_stream_event(thinking_delta(0, "\n"), &sink);
        assert!(drain_turn_events(&mut rx).is_empty());

        turn.handle_stream_event(thinking_delta(0, "Checking"), &sink);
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

        turn.handle_stream_event(thinking_delta(0, " files"), &sink);
        turn.handle_stream_event(block_stop(0), &sink);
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

        turn.handle_stream_event(thinking_start(0, Some("")), &sink);
        turn.handle_stream_event(signature_delta(0), &sink);
        turn.handle_stream_event(block_stop(0), &sink);

        turn.handle_stream_event(thinking_start(1, None), &sink);
        turn.handle_stream_event(thinking_delta(1, "  \t\n "), &sink);
        turn.handle_stream_event(block_stop(1), &sink);

        assert!(drain_turn_events(&mut rx).is_empty());
    }

    #[test]
    fn compact_boundary_during_active_turn_flushes_and_emits_typed_reason()
    -> Result<(), serde_json::Error> {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let sink = ChannelSink(tx);
        let mut active_turn = Some(new_turn());

        if let Some(turn) = active_turn.as_mut() {
            turn.handle_stream_event(thinking_start(0, Some("Working")), &sink);
        }

        for line in [
            r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"auto"}}"#,
            r#"{"type":"system","subtype":"compact_boundary","compact_metadata":{"trigger":"manual"}}"#,
            r#"{"type":"system","subtype":"compact_boundary"}"#,
            r#"{"type":"system","subtype":"init"}"#,
        ] {
            let incoming: ClaudeIncoming = serde_json::from_str(line)?;
            emit_claude_compaction_event(&incoming, active_turn.as_mut(), &sink);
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
        emit_claude_compaction_event(&incoming, None, &sink);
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
            emit_claude_user_message_events(body, "turn-1", &sink);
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
            emit_claude_user_message_events(body, "turn-1", &sink);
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
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("claude-sonnet"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: Some(mcp_servers_file.to_string_lossy().into_owned()),
            beamshift_mcp_config_path: Some(subagent_creds.to_string_lossy().into_owned()),
            disable_subagents: true,
            disable_tools: false,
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

        let disallowed_idx = recorded_args
            .iter()
            .position(|arg| arg == "--disallowedTools")
            .ok_or("missing --disallowedTools")?;
        assert_eq!(
            &recorded_args[disallowed_idx + 1..disallowed_idx + 5],
            &["Agent", "Task", "TeamCreate", "SendMessage"]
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
        assert_eq!(recorded_env.as_str(), subagent_creds.to_string_lossy());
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
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("claude-sonnet"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            disable_subagents: false,
            disable_tools: false,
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
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("claude-sonnet"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            disable_subagents: false,
            disable_tools: false,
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
}
