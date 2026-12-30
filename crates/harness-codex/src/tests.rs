// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_agent_protocol::{CompactionReason, HarnessTurnEvent, TurnAttachment};
use beamshift_contracts::{
    HarnessId, InvalidHarnessId, ReasoningEffortLevel, SlashCommandDescriptor,
};
use beamshift_harness::{
    CompactSupport, DriverError, DriverTurnEvent, ForkSupport, HarnessDriver, HarnessLayer,
    HarnessLayerError, HarnessManifest, HarnessManifestEntry, HarnessManifestError,
    ImagePromptSupport, SessionCommand, SessionStartSpec, SlashCommandRequest, SteerTurnRequest,
    TurnEventSink, TurnRequest, compact_command_descriptor, prepare_turn_local_images,
};
use beamshift_registry::Registry;
use serde_json::{Value, json};
use tokio::sync::{mpsc, oneshot};
use uuid::Uuid;

use crate::approvals::encode_server_request_reply;
use crate::descriptor::{CODEX_DESCRIPTOR, CodexDriver};
use crate::discovery::parse_discovered_codex;
use crate::events::{ActiveCodexTurn, TurnNotificationOutcome};
use crate::mcp::{
    CodexThreadConfig, build_thread_config, build_thread_config_from_path, parse_mcp_servers_json,
};
use crate::protocol::{
    CodexModel, CodexReasoningEffortOption, CodexUserInput, ReviewTarget, RpcRequestId,
    build_review_start_params, build_skill_turn_input, build_turn_input, format_effort,
    parse_codex_skills, review_command_descriptor,
};
use crate::register::register;

#[derive(Debug)]
enum TestError {
    Io(std::io::Error),
    Json(serde_json::Error),
    Driver(DriverError),
    Layer(HarnessLayerError),
    Manifest(HarnessManifestError),
    InvalidId(InvalidHarnessId),
    ChannelClosed,
}

impl fmt::Display for TestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Driver(err) => err.fmt(formatter),
            Self::Layer(err) => err.fmt(formatter),
            Self::Manifest(err) => err.fmt(formatter),
            Self::InvalidId(err) => err.fmt(formatter),
            Self::ChannelClosed => formatter.write_str("channel closed before expected event"),
        }
    }
}

impl Error for TestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Driver(err) => Some(err),
            Self::Layer(err) => Some(err),
            Self::Manifest(err) => Some(err),
            Self::InvalidId(err) => Some(err),
            Self::ChannelClosed => None,
        }
    }
}

impl From<std::io::Error> for TestError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for TestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<DriverError> for TestError {
    fn from(err: DriverError) -> Self {
        Self::Driver(err)
    }
}

impl From<HarnessLayerError> for TestError {
    fn from(err: HarnessLayerError) -> Self {
        Self::Layer(err)
    }
}

impl From<HarnessManifestError> for TestError {
    fn from(err: HarnessManifestError) -> Self {
        Self::Manifest(err)
    }
}

impl From<InvalidHarnessId> for TestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidId(err)
    }
}

struct TempWorkspace {
    root: PathBuf,
}

impl TempWorkspace {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let root = std::env::temp_dir().join(format!("beamshift-codex-{label}-{}", Uuid::new_v4()));
        fs::create_dir_all(&root)?;
        Ok(Self { root })
    }

    fn write_script(&self, name: &str, body: &str) -> Result<PathBuf, std::io::Error> {
        let body_path = self.root.join(format!("{name}.body"));
        fs::write(&body_path, body)?;
        let path = self.root.join(name);
        let dispatch = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests")
            .join("replay_support")
            .join("script_dispatch.sh");
        symlink(&dispatch, &path)?;
        Ok(path)
    }
}

impl Drop for TempWorkspace {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.root)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("cleanup failed for {}: {err}", self.root.display());
        }
    }
}

struct ChannelSink(mpsc::UnboundedSender<DriverTurnEvent>);

impl TurnEventSink for ChannelSink {
    fn emit(&self, event: DriverTurnEvent) {
        if self.0.send(event).is_err() {
            eprintln!("test sink receiver dropped");
        }
    }

    fn update_commands(&self, commands: Vec<SlashCommandDescriptor>) {
        tracing::debug!(
            count = commands.len(),
            "codex test sink received command update"
        );
    }
}

fn parse_discovered_models(models: Vec<CodexModel>) -> Vec<beamshift_harness::HarnessModel> {
    parse_discovered_codex(models).0
}

fn drain_events(rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>) -> Vec<HarnessTurnEvent> {
    let mut out = Vec::new();
    while let Ok(item) = rx.try_recv() {
        out.push(item.event);
    }
    out
}

fn manifest_for_binary(binary: &std::path::Path) -> Result<HarnessManifest, TestError> {
    let codex_id = HarnessId::parse("codex")?;
    Ok(HarnessManifest::new(
        BTreeMap::from([(
            codex_id,
            HarnessManifestEntry {
                nonfree: false,
                binary: Some(binary.to_string_lossy().into_owned()),
            },
        )]),
        BTreeMap::new(),
    )?)
}

fn default_session_spec(
    ws: &TempWorkspace,
    resume_session_id: Option<String>,
) -> Result<SessionStartSpec, TestError> {
    Ok(SessionStartSpec {
        harness: HarnessId::parse("codex")?,
        cwd: ws.root.to_string_lossy().into_owned(),
        session_dir: ws.root.to_string_lossy().into_owned(),
        attachments_root: None,
        resume_session_id,
        fork_on_resume: false,
        model: "gpt-6.1-sol".to_owned(),
        reasoning_effort: ReasoningEffortLevel::High,
        system_prompt_append: Some("Be concise.".to_owned()),
        mcp_config_path: None,
        beamshift_mcp_config_path: None,
        tool_policy: beamshift_harness::SessionToolPolicy {
            disable_subagents: true,
            disable_tools: false,
            read_only: false,
        },
    })
}

fn assert_continue(
    turn: &mut ActiveCodexTurn,
    method: &str,
    params: Value,
    thread_id: &str,
    sink: &dyn TurnEventSink,
) {
    let outcome = turn.handle_notification(method, Some(params), thread_id, sink);
    assert!(matches!(outcome, TurnNotificationOutcome::Continue));
}

fn feed_notification(
    turn: &mut ActiveCodexTurn,
    method: &str,
    params: Value,
    thread_id: &str,
    sink: &dyn TurnEventSink,
) -> TurnNotificationOutcome {
    turn.handle_notification(method, Some(params), thread_id, sink)
}

#[test]
fn descriptor_metadata_and_registration_expose_codex_driver() -> Result<(), TestError> {
    let mut registry = Registry::new();
    register(&mut registry);
    let layer = HarnessLayer::from_registry(&registry, HarnessManifest::default())?;
    let codex_id = HarnessId::parse("codex")?;
    let driver = layer.get(&codex_id).ok_or(TestError::ChannelClosed)?;
    let desc = driver.descriptor();

    assert_eq!(desc, &CODEX_DESCRIPTOR);
    assert_eq!(desc.id, "codex");
    assert_eq!(desc.display_name, "Codex");
    assert_eq!(desc.short_label, "Codex");
    assert_eq!(desc.vendor, Some("OpenAI"));
    assert_eq!(desc.package_name, "codex");
    assert_eq!(desc.binary_name, "codex");
    assert_eq!(desc.mcp_config_env_var, Some("BEAMSHIFT_CC_MCP_CONFIG"));
    assert_eq!(desc.mcp_schema_path_prefix, None);
    assert_eq!(desc.accent_css_var, "--review");
    assert_eq!(desc.sort_order, 40);
    assert_eq!(
        desc.capabilities.fork,
        ForkSupport::Session {
            session_dir_copy: false,
        }
    );
    assert_eq!(
        desc.capabilities.compact,
        CompactSupport::InPlace {
            accepts_instructions: false,
        }
    );
    assert!(desc.capabilities.native_session_resume);
    assert_eq!(
        desc.capabilities.image_prompt_support,
        ImagePromptSupport::Always
    );
    assert!(desc.matches_entrypoint("codex"));
    Ok(())
}

#[test]
fn mcp_config_and_disable_subagents_serialize_to_dotted_config_keys_and_reject_invalid()
-> Result<(), TestError> {
    let raw = r#"{
        "mcpServers": {
            "beamshift": {
                "command": "/usr/bin/beamshift-mcp",
                "args": ["--project", "demo"],
                "env": {"TOKEN": "abc"},
                "cwd": "/srv/work"
            },
            "remote": {
                "url": "https://example.invalid/mcp",
                "headers": {"Authorization": "Bearer secret"}
            }
        }
    }"#;
    let parsed = parse_mcp_servers_json(raw)?;
    assert_eq!(parsed.len(), 2);
    assert!(parsed.contains_key("beamshift"));
    assert!(parsed.contains_key("remote"));

    let ws = TempWorkspace::new("mcp-config")?;
    let cfg_path = ws.root.join("mcp.json");
    fs::write(&cfg_path, raw)?;

    let combined =
        build_thread_config_from_path(cfg_path.to_str(), Some("/run/subagent-11.json"), true)?;
    let encoded = serde_json::to_value(combined)?;
    assert_eq!(encoded["features.default_mode_request_user_input"], false);
    assert_eq!(encoded["features.multi_agent"], false);
    assert_eq!(encoded["features.multi_agent_v2"], false);
    assert!(encoded.get("features").is_none());
    assert!(encoded.get("mcp_servers").is_none());
    assert_eq!(
        encoded["mcp_servers.beamshift"]["command"],
        "/usr/bin/beamshift-mcp"
    );
    assert_eq!(encoded["mcp_servers.beamshift"]["args"][0], "--project");
    assert_eq!(encoded["mcp_servers.beamshift"]["env"]["TOKEN"], "abc");
    assert_eq!(
        encoded["mcp_servers.beamshift"]["env"]["BEAMSHIFT_MCP_CONFIG"],
        "/run/subagent-11.json"
    );
    assert_eq!(encoded["mcp_servers.beamshift"]["cwd"], "/srv/work");
    assert_eq!(
        encoded["mcp_servers.remote"]["url"],
        "https://example.invalid/mcp"
    );
    assert_eq!(
        encoded["mcp_servers.remote"]["http_headers"]["Authorization"],
        "Bearer secret"
    );

    let both_err = parse_mcp_servers_json(
        r#"{"mcpServers":{"bad":{"command":"/bin/x","url":"https://example.invalid"}}}"#,
    );
    assert!(matches!(both_err, Err(DriverError::Protocol { .. })));

    let neither_err = parse_mcp_servers_json(r#"{"mcpServers":{"empty":{}}}"#);
    assert!(matches!(neither_err, Err(DriverError::Protocol { .. })));

    let minimal_cfg = build_thread_config_from_path(None, None, false)?;
    let minimal_encoded = serde_json::to_value(minimal_cfg)?;
    assert_eq!(
        minimal_encoded,
        json!({ "features.default_mode_request_user_input": false })
    );
    Ok(())
}

#[test]
fn parse_discovered_models_filters_hidden_orders_defaults_and_avoids_fabricating_none_effort() {
    let raw = vec![
        CodexModel {
            id: "hidden-id".to_owned(),
            model: "hidden-model".to_owned(),
            display_name: "Hidden".to_owned(),
            hidden: true,
            is_default: true,
            default_reasoning_effort: Some("high".to_owned()),
            supported_reasoning_efforts: vec![CodexReasoningEffortOption {
                reasoning_effort: "high".to_owned(),
            }],
        },
        CodexModel {
            id: "alpha".to_owned(),
            model: "alpha".to_owned(),
            display_name: "Alpha".to_owned(),
            hidden: false,
            is_default: false,
            default_reasoning_effort: Some("medium".to_owned()),
            supported_reasoning_efforts: vec![
                CodexReasoningEffortOption {
                    reasoning_effort: "xhigh".to_owned(),
                },
                CodexReasoningEffortOption {
                    reasoning_effort: "low".to_owned(),
                },
                CodexReasoningEffortOption {
                    reasoning_effort: "max".to_owned(),
                },
                CodexReasoningEffortOption {
                    reasoning_effort: "ultra".to_owned(),
                },
            ],
        },
        CodexModel {
            id: "no-efforts".to_owned(),
            model: "no-efforts".to_owned(),
            display_name: "No Efforts".to_owned(),
            hidden: false,
            is_default: false,
            default_reasoning_effort: None,
            supported_reasoning_efforts: Vec::new(),
        },
        CodexModel {
            id: "primary".to_owned(),
            model: "primary".to_owned(),
            display_name: "Primary".to_owned(),
            hidden: false,
            is_default: true,
            default_reasoning_effort: Some("high".to_owned()),
            supported_reasoning_efforts: vec![
                CodexReasoningEffortOption {
                    reasoning_effort: "high".to_owned(),
                },
                CodexReasoningEffortOption {
                    reasoning_effort: "medium".to_owned(),
                },
            ],
        },
    ];

    let parsed = parse_discovered_models(raw);
    assert_eq!(parsed.len(), 3);
    assert_eq!(parsed[0].id, "primary");
    assert_eq!(parsed[0].name, "Primary");
    assert_eq!(parsed[0].default_effort, ReasoningEffortLevel::High);
    assert_eq!(
        parsed[0].supported_efforts,
        vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High]
    );
    assert_eq!(parsed[1].id, "alpha");
    assert_eq!(parsed[1].default_effort, ReasoningEffortLevel::Low);
    assert_eq!(
        parsed[1].supported_efforts,
        vec![
            ReasoningEffortLevel::Low,
            ReasoningEffortLevel::XHigh,
            ReasoningEffortLevel::Maximum,
        ]
    );
    assert_eq!(parsed[2].id, "no-efforts");
    assert!(parsed[2].supported_efforts.is_empty());
    assert_eq!(parsed[2].default_effort, ReasoningEffortLevel::Unknown);
    assert_eq!(format_effort(ReasoningEffortLevel::Maximum), Some("max"));
    assert_eq!(format_effort(ReasoningEffortLevel::XHigh), Some("xhigh"));
    assert_eq!(format_effort(ReasoningEffortLevel::Unknown), None);
}

#[tokio::test]
async fn discover_models_paginates_and_answers_server_requests() -> Result<(), TestError> {
    let ws = TempWorkspace::new("discover-pages")?;
    let script = ws.write_script(
        "fake-codex",
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"userAgent":"fake-codex"}}'
      ;;
    *'"method":"model/list"'*'"cursor":"p2"'*)
      printf '%s\n' '{"id":3,"result":{"data":[{"id":"m-default","model":"m-default","displayName":"Model Default","hidden":false,"isDefault":true,"defaultReasoningEffort":"high","supportedReasoningEfforts":[{"reasoningEffort":"low","description":"l"},{"reasoningEffort":"high","description":"h"}]}],"nextCursor":null}}'
      ;;
    *'"method":"model/list"'*)
      printf '%s\n' '{"id":"srv-1","method":"item/commandExecution/requestApproval","params":{}}'
      IFS= read -r _reply
      printf '%s\n' '{"id":2,"result":{"data":[{"id":"m-1","model":"m-1","displayName":"Model One","hidden":false,"isDefault":false,"defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"medium","description":"m"}]}],"nextCursor":"p2"}}'
      ;;
    *'"method":"skills/list"'*)
      printf '%s\n' '{"id":4,"result":{"data":[{"cwd":"","skills":[{"name":"ship-it","description":"Ship release","path":"/skills/ship-it/SKILL.md","enabled":true}]}]}}'
      ;;
  esac
done
"#,
    )?;

    let manifest = manifest_for_binary(&script)?;
    let discovery = CodexDriver::new().discover(&manifest).await?;
    assert_eq!(discovery.models.len(), 2);
    assert_eq!(discovery.models[0].id, "m-default");
    assert_eq!(discovery.models[1].id, "m-1");
    assert_eq!(
        discovery.commands,
        Some(vec![
            compact_command_descriptor(false),
            review_command_descriptor(),
            SlashCommandDescriptor {
                name: String::from("ship-it"),
                description: String::from("Ship release"),
                argument_hint: None,
            },
        ])
    );
    Ok(())
}

#[tokio::test]
async fn discover_models_rejects_repeated_pagination_cursor() -> Result<(), TestError> {
    let ws = TempWorkspace::new("discover-cursor-loop")?;
    let script = ws.write_script(
        "fake-codex",
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"userAgent":"fake-codex"}}'
      ;;
    *'"method":"model/list"'*'"cursor":"p2"'*)
      printf '%s\n' '{"id":3,"result":{"data":[],"nextCursor":"p2"}}'
      ;;
    *'"method":"model/list"'*)
      printf '%s\n' '{"id":2,"result":{"data":[{"id":"m-1","model":"m-1","displayName":"Model One","supportedReasoningEfforts":[{"reasoningEffort":"medium"}]}],"nextCursor":"p2"}}'
      ;;
  esac
done
"#,
    )?;

    let manifest = manifest_for_binary(&script)?;
    let result = CodexDriver::new().discover(&manifest).await;
    assert!(matches!(result, Err(DriverError::Protocol { .. })));
    Ok(())
}

#[test]
fn server_request_decline_responses_match_schema_for_every_request_type() -> Result<(), TestError> {
    let cases = [
        (
            RpcRequestId::Number(1),
            "item/commandExecution/requestApproval",
            json!({"id": 1, "result": {"decision": "decline"}}),
        ),
        (
            RpcRequestId::Number(2),
            "item/fileChange/requestApproval",
            json!({"id": 2, "result": {"decision": "decline"}}),
        ),
        (
            RpcRequestId::Text("req-3".to_owned()),
            "item/permissions/requestApproval",
            json!({"id": "req-3", "result": {"permissions": {}, "scope": "turn"}}),
        ),
        (
            RpcRequestId::Number(4),
            "item/tool/requestUserInput",
            json!({"id": 4, "result": {"answers": {}}}),
        ),
        (
            RpcRequestId::Number(5),
            "mcpServer/elicitation/request",
            json!({"id": 5, "result": {"action": "decline", "content": null}}),
        ),
        (
            RpcRequestId::Number(6),
            "item/tool/call",
            json!({"id": 6, "result": {"contentItems": [], "success": false}}),
        ),
        (
            RpcRequestId::Number(7),
            "execCommandApproval",
            json!({"id": 7, "result": {"decision": {"denied": {"rejection": "Approval requests are declined in non-interactive mode."}}}}),
        ),
        (
            RpcRequestId::Number(8),
            "applyPatchApproval",
            json!({"id": 8, "result": {"decision": {"denied": {"rejection": "Approval requests are declined in non-interactive mode."}}}}),
        ),
        (
            RpcRequestId::Text("unknown-9".to_owned()),
            "future/unknownRequest",
            json!({"id": "unknown-9", "error": {"code": -32601, "message": "unsupported server request"}}),
        ),
    ];

    for (id, method, expected) in cases {
        let encoded = encode_server_request_reply(id, method)?;
        let decoded: Value = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, expected, "mismatch for {method}");
    }
    Ok(())
}

#[test]
fn event_translation_keeps_summary_and_raw_reasoning_strictly_separated_in_both_orders() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink = ChannelSink(tx);
    let mut turn = ActiveCodexTurn::new("turn-1".to_owned(), 10);

    assert_continue(
        &mut turn,
        "item/reasoning/summaryTextDelta",
        json!({"threadId": "th-1", "turnId": "ct-1", "itemId": "r-sum", "summaryIndex": 0, "delta": "Plan"}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "item/reasoning/textDelta",
        json!({"threadId": "th-1", "turnId": "ct-1", "itemId": "r-sum", "contentIndex": 0, "delta": "Raw ignored"}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "item/reasoning/summaryTextDelta",
        json!({"threadId": "th-1", "turnId": "ct-1", "itemId": "r-sum", "summaryIndex": 1, "delta": "Execute"}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "item/completed",
        json!({"threadId": "th-1", "turnId": "ct-1", "item": {"type": "reasoning", "id": "r-sum", "summary": ["Plan", "Execute"], "content": ["Raw"]}}),
        "th-1",
        &sink,
    );

    assert_continue(
        &mut turn,
        "item/reasoning/textDelta",
        json!({"threadId": "th-1", "turnId": "ct-1", "itemId": "r-raw", "contentIndex": 0, "delta": "Step A"}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "item/reasoning/summaryTextDelta",
        json!({"threadId": "th-1", "turnId": "ct-1", "itemId": "r-raw", "summaryIndex": 1, "delta": "Summary ignored"}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "item/reasoning/textDelta",
        json!({"threadId": "th-1", "turnId": "ct-1", "itemId": "r-raw", "contentIndex": 1, "delta": "Step B"}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "item/completed",
        json!({"threadId": "th-1", "turnId": "ct-1", "item": {"type": "reasoning", "id": "r-raw", "summary": ["Summary"], "content": ["Step A", "Step B"]}}),
        "th-1",
        &sink,
    );

    let outcome = feed_notification(
        &mut turn,
        "turn/completed",
        json!({"threadId": "th-1", "turn": {"id": "ct-1", "status": "completed"}}),
        "th-1",
        &sink,
    );
    assert!(matches!(outcome, TurnNotificationOutcome::TurnEnded));

    let events = drain_events(&mut rx);
    assert!(events.contains(&HarnessTurnEvent::ThinkingEnd {
        stream_id: "r-sum".to_owned(),
        content: "Plan\n\nExecute".to_owned(),
    }));
    assert!(events.contains(&HarnessTurnEvent::ThinkingEnd {
        stream_id: "r-raw".to_owned(),
        content: "Step A\n\nStep B".to_owned(),
    }));
    assert!(!events.iter().any(|ev| matches!(
        ev,
        HarnessTurnEvent::ThinkingDelta { delta, .. }
            if delta.contains("Summary ignored") || delta.contains("Raw ignored")
    )));
}

#[test]
fn event_translation_handles_multiple_compactions_stale_turn_ids_and_empty_tool_ids() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink = ChannelSink(tx);
    let mut turn = ActiveCodexTurn::new("turn-tools".to_owned(), 10);

    let discovered = feed_notification(
        &mut turn,
        "turn/started",
        json!({"threadId": "th-1", "turn": {"id": "ct-active"}}),
        "th-1",
        &sink,
    );
    assert!(matches!(
        discovered,
        TurnNotificationOutcome::TurnIdDiscovered(ref id) if id == "ct-active"
    ));

    assert_continue(
        &mut turn,
        "item/started",
        json!({"threadId": "th-1", "item": {"type": "commandExecution", "id": "", "command": "noop", "cwd": "/work", "status": "inProgress"}}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "item/completed",
        json!({"threadId": "th-1", "item": {"type": "commandExecution", "id": "   ", "command": "noop", "cwd": "/work", "status": "completed", "aggregatedOutput": "ignored", "exitCode": 0}}),
        "th-1",
        &sink,
    );

    assert_continue(
        &mut turn,
        "item/completed",
        json!({"threadId": "th-1", "item": {"type": "contextCompaction", "id": "cc-1"}}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "thread/compacted",
        json!({"threadId": "th-1", "turnId": "ct-active"}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "item/completed",
        json!({"threadId": "th-1", "item": {"type": "contextCompaction", "id": "cc-2"}}),
        "th-1",
        &sink,
    );

    assert_continue(
        &mut turn,
        "turn/completed",
        json!({"threadId": "th-1", "turn": {"id": "ct-stale", "status": "completed"}}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "turn/completed",
        json!({"threadId": "", "turn": {"id": "ct-active", "status": "completed"}}),
        "th-1",
        &sink,
    );

    let outcome = feed_notification(
        &mut turn,
        "turn/completed",
        json!({"threadId": "th-1", "turn": {"id": "ct-active", "status": "completed"}}),
        "th-1",
        &sink,
    );
    assert!(matches!(outcome, TurnNotificationOutcome::TurnEnded));

    let events = drain_events(&mut rx);
    assert!(!events.iter().any(|ev| matches!(
        ev,
        HarnessTurnEvent::ToolCallStart { .. }
            | HarnessTurnEvent::ToolResult { .. }
            | HarnessTurnEvent::ToolError { .. }
    )));
    let compaction_count = events
        .iter()
        .filter(|ev| {
            matches!(
                ev,
                HarnessTurnEvent::ContextCompacted {
                    reason: CompactionReason::Automatic
                }
            )
        })
        .count();
    assert_eq!(compaction_count, 2);
    assert_eq!(
        events.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
    );
}

#[test]
fn open_streams_and_tool_calls_close_cleanly_on_interrupt_and_failure() {
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink = ChannelSink(tx);
    let mut turn = ActiveCodexTurn::new("turn-int".to_owned(), 11);

    assert_continue(
        &mut turn,
        "item/agentMessage/delta",
        json!({"threadId": "th-1", "itemId": "m-open", "delta": "partial"}),
        "th-1",
        &sink,
    );
    assert_continue(
        &mut turn,
        "item/started",
        json!({"threadId": "th-1", "item": {"type": "commandExecution", "id": "cmd-open", "command": "sleep 60", "cwd": "/work", "status": "inProgress"}}),
        "th-1",
        &sink,
    );
    let outcome = feed_notification(
        &mut turn,
        "turn/completed",
        json!({"threadId": "th-1", "turn": {"id": "ct-2", "status": "interrupted"}}),
        "th-1",
        &sink,
    );
    assert!(matches!(outcome, TurnNotificationOutcome::TurnEnded));

    let events = drain_events(&mut rx);
    assert!(events.contains(&HarnessTurnEvent::TextEnd {
        stream_id: "m-open".to_owned(),
        content: "partial".to_owned(),
    }));
    assert!(events.contains(&HarnessTurnEvent::ToolError {
        call_id: "cmd-open".to_owned(),
        message: "Cancelled.".to_owned(),
    }));
    assert_eq!(
        events.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: true })
    );

    let mut failed_turn = ActiveCodexTurn::new("turn-fail".to_owned(), 12);
    assert_continue(
        &mut failed_turn,
        "item/started",
        json!({"threadId": "th-1", "item": {"type": "fileChange", "id": "fc-open", "changes": [{"path": "a.rs", "kind": {"type": "update"}, "diff": "+x"}], "status": "inProgress"}}),
        "th-1",
        &sink,
    );
    let outcome = feed_notification(
        &mut failed_turn,
        "turn/completed",
        json!({"threadId": "th-1", "turn": {"id": "ct-3", "status": "failed", "error": {"message": "rate limited"}}}),
        "th-1",
        &sink,
    );
    assert!(matches!(outcome, TurnNotificationOutcome::TurnEnded));

    let failed_events = drain_events(&mut rx);
    assert!(failed_events.contains(&HarnessTurnEvent::ToolError {
        call_id: "fc-open".to_owned(),
        message: "Tool call did not complete before turn ended.".to_owned(),
    }));
    assert_eq!(
        failed_events.last(),
        Some(&HarnessTurnEvent::TurnFailed {
            message: "rate limited".to_owned(),
        })
    );
}

#[tokio::test]
async fn build_turn_input_uses_local_image_for_confined_rasters_and_projects_file_references()
-> Result<(), TestError> {
    let ws = TempWorkspace::new("attachments")?;
    let att_dir = ws.root.join("attachments");
    fs::create_dir_all(&att_dir)?;
    let png_path = att_dir.join("shot.png");
    let png_bytes = b"\x89PNG\r\n\x1a\npayload";
    fs::write(&png_path, png_bytes)?;
    let pdf_path = att_dir.join("spec.pdf");
    fs::write(&pdf_path, b"%PDF-1.7\n")?;

    let attachments = vec![
        TurnAttachment {
            path: png_path.to_string_lossy().into_owned(),
            display_name: "shot.png".to_owned(),
            media_type: "image/png".to_owned(),
            size_bytes: u64::try_from(png_bytes.len()).unwrap_or(0),
        },
        TurnAttachment {
            path: pdf_path.to_string_lossy().into_owned(),
            display_name: "spec.pdf".to_owned(),
            media_type: "application/pdf".to_owned(),
            size_bytes: 9,
        },
    ];
    let prepared = prepare_turn_local_images(&ws.root, &attachments).await;
    let input = build_turn_input("inspect this", prepared);
    assert_eq!(input.len(), 2);
    assert_eq!(
        input[0],
        CodexUserInput::LocalImage {
            path: png_path.to_string_lossy().into_owned(),
        }
    );
    let encoded_img = serde_json::to_value(&input[0])?;
    assert_eq!(encoded_img["type"], "localImage");
    assert_eq!(encoded_img["path"], png_path.to_string_lossy().as_ref());
    assert!(matches!(
        &input[1],
        CodexUserInput::Text { text } if text.contains("spec.pdf") && text.ends_with("inspect this")
    ));
    Ok(())
}

fn write_session_actor_mock_script(
    ws: &TempWorkspace,
    log_path: &std::path::Path,
) -> Result<PathBuf, std::io::Error> {
    ws.write_script(
        "fake-codex",
        &format!(
            r#"#!/bin/sh
LOG="{}"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$LOG"
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"id":1,"result":{{"userAgent":"fake-codex"}}}}'
      ;;
    *'"method":"thread/resume"'*)
      printf '%s\n' '{{"id":2,"result":{{"thread":{{"id":"th-resumed"}}}}}}'
      ;;
    *'"method":"skills/list"'*)
      printf '%s\n' '{{"id":3,"result":{{"data":[]}}}}'
      ;;
    *'"method":"turn/start"'*'"text":"cancel-me"'*)
      printf '%s\n' '{{"id":4,"result":{{"turn":{{}}}}}}'
      printf '\377invalid-utf8\n'
      printf '%s\n' '{{"method":"turn/started","params":{{"threadId":"th-resumed","turn":{{"id":"codex-turn-cancel"}}}}}}'
      ;;
    *'"method":"turn/interrupt"'*'"turnId":"codex-turn-cancel"'*)
      printf '%s\n' '{{"id":5,"result":{{}}}}'
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-resumed","turn":{{"id":"codex-turn-cancel","status":"interrupted"}}}}}}'
      ;;
    *'"method":"thread/fork"'*'"lastTurnId":"turn-anchor"'*)
      printf '%s\n' '{{"id":6,"result":{{"thread":{{"id":"th-forked"}}}}}}'
      ;;
    *'"method":"thread/compact/start"'*'"threadId":"th-forked"'*)
      printf '%s\n' '{{"id":7,"result":{{}}}}'
      printf '%s\n' '{{"method":"item/completed","params":{{"threadId":"th-forked","item":{{"type":"contextCompaction","id":"cmp-direct"}}}}}}'
      ;;
    *'"method":"turn/start"'*'Summarize handoff'*'"type":"readOnly"'*)
      printf '%s\n' '{{"id":8,"result":{{"turn":{{"id":"summary-turn"}}}}}}'
      printf '%s\n' '{{"method":"item/agentMessage/delta","params":{{"threadId":"th-forked","itemId":"sum-1","delta":"Handoff "}}}}'
      printf '%s\n' '{{"method":"item/completed","params":{{"threadId":"th-forked","item":{{"type":"agentMessage","id":"sum-1","text":"Handoff summary ready."}}}}}}'
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-forked","turn":{{"id":"summary-turn","status":"completed"}}}}}}'
      ;;
    *'"method":"turn/start"'*'Empty summary'*'"type":"readOnly"'*)
      printf '%s\n' '{{"id":9,"result":{{"turn":{{"id":"empty-sum-turn"}}}}}}'
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-forked","turn":{{"id":"empty-sum-turn","status":"completed"}}}}}}'
      ;;
    *'"method":"turn/start"'*'"text":"crash-mid-turn"'*)
      printf '%s\n' '{{"id":10,"result":{{"turn":{{"id":"codex-turn-crash"}}}}}}'
      printf '%s\n' '{{"id":99,"method":"item/commandExecution/requestApproval","params":{{}}}}'
      IFS= read -r approval_reply
      printf '%s\n' "$approval_reply" >> "$LOG"
      printf '%s\n' '{{"method":"item/started","params":{{"threadId":"th-forked","item":{{"type":"commandExecution","id":"orphan-cmd","command":"boom","cwd":"/tmp","status":"inProgress"}}}}}}'
      exit 1
      ;;
  esac
done
"#,
            log_path.display()
        ),
    )
}

#[tokio::test]
async fn session_actor_handles_resume_deferred_cancel_fork_both_compactions_and_crash()
-> Result<(), TestError> {
    let ws = TempWorkspace::new("session-actor")?;
    let log_path = ws.root.join("wire.log");
    let script = write_session_actor_mock_script(&ws, &log_path)?;

    let manifest = manifest_for_binary(&script)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
    let spec = default_session_spec(&ws, Some("th-resumed".to_owned()))?;

    let started = CodexDriver::new()
        .start_session(spec, &manifest, sink)
        .await?;
    assert_eq!(started.session_id, "th-resumed");

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "t-cancel".to_owned(),
            prompt: "cancel-me".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    let (cancel_tx, cancel_rx) = oneshot::channel();
    started
        .handle
        .commands_sender()
        .send(SessionCommand::CancelTurn {
            turn_id: "t-cancel".to_owned(),
            reply: cancel_tx,
        })
        .map_err(|_| TestError::ChannelClosed)?;
    cancel_rx.await.map_err(|_| TestError::ChannelClosed)??;

    let cancelled_event = rx.recv().await.ok_or(TestError::ChannelClosed)?;
    assert_eq!(cancelled_event.turn_id, "t-cancel");
    assert_eq!(
        cancelled_event.event,
        HarnessTurnEvent::TurnCompleted { cancelled: true }
    );

    let forked_id = started
        .handle
        .fork_session("th-resumed".to_owned(), Some("turn-anchor".to_owned()))
        .await?;
    assert_eq!(forked_id, "th-forked");

    let native_compact = started.handle.compact_session(None).await?;
    assert!(native_compact.is_empty());

    let handoff_summary = started
        .handle
        .compact_session(Some("Summarize handoff".to_owned()))
        .await?;
    assert_eq!(handoff_summary, "Handoff summary ready.");

    let empty_summary = started
        .handle
        .compact_session(Some("Empty summary".to_owned()))
        .await;
    assert!(matches!(empty_summary, Err(DriverError::Protocol { .. })));

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "t-crash".to_owned(),
            prompt: "crash-mid-turn".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;

    let mut crash_events = Vec::new();
    while let Some(ev) = rx.recv().await {
        let done = matches!(ev.event, HarnessTurnEvent::TurnFailed { .. });
        crash_events.push(ev.event);
        if done {
            break;
        }
    }
    assert!(crash_events.contains(&HarnessTurnEvent::ToolError {
        call_id: "orphan-cmd".to_owned(),
        message: "Tool call did not complete before turn ended.".to_owned(),
    }));
    assert_eq!(
        crash_events.last(),
        Some(&HarnessTurnEvent::TurnFailed {
            message: "Codex app-server exited unexpectedly.".to_owned(),
        })
    );

    started.handle.close().await?;
    let wire_log = fs::read_to_string(&log_path)?;
    assert!(wire_log.contains(r#""method":"thread/resume""#));
    assert!(wire_log.contains(r#""excludeTurns":true"#));
    assert!(wire_log.contains(r#""features.multi_agent":false"#));
    assert!(wire_log.contains(r#""features.multi_agent_v2":false"#));
    assert!(wire_log.contains(r#""id":99,"result":{"decision":"decline"}"#));
    Ok(())
}

#[tokio::test]
async fn close_during_active_turn_closes_open_streams_and_tools_cleanly() -> Result<(), TestError> {
    let ws = TempWorkspace::new("close-active")?;
    let script = ws.write_script(
        "fake-codex",
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"userAgent":"fake-codex"}}'
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{"id":2,"result":{"thread":{"id":"th-close"}}}'
      ;;
    *'"method":"skills/list"'*)
      printf '%s\n' '{"id":3,"result":{"data":[]}}'
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{"id":4,"result":{"turn":{"id":"ct-open"}}}'
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"threadId":"th-close","itemId":"m-1","delta":"in flight"}}'
      printf '%s\n' '{"method":"item/started","params":{"threadId":"th-close","item":{"type":"commandExecution","id":"cmd-1","command":"sleep 99","cwd":"/tmp","status":"inProgress"}}}'
      ;;
  esac
done
"#,
    )?;

    let manifest = manifest_for_binary(&script)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
    let started = CodexDriver::new()
        .start_session(default_session_spec(&ws, None)?, &manifest, sink)
        .await?;

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "t-open".to_owned(),
            prompt: "start work".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;

    let mut seen_tool_end = false;
    while !seen_tool_end {
        let ev = rx.recv().await.ok_or(TestError::ChannelClosed)?;
        if matches!(ev.event, HarnessTurnEvent::ToolCallEnd { .. }) {
            seen_tool_end = true;
        }
    }

    started.handle.close().await?;

    let mut closing_events = Vec::new();
    while let Some(ev) = rx.recv().await {
        closing_events.push(ev.event);
    }
    assert!(closing_events.contains(&HarnessTurnEvent::TextEnd {
        stream_id: "m-1".to_owned(),
        content: "in flight".to_owned(),
    }));
    assert!(closing_events.contains(&HarnessTurnEvent::ToolError {
        call_id: "cmd-1".to_owned(),
        message: "Cancelled.".to_owned(),
    }));
    assert_eq!(
        closing_events.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: true })
    );
    Ok(())
}

#[tokio::test]
async fn cancel_turn_propagates_interrupt_rpc_error_and_aborts_pending_compaction()
-> Result<(), TestError> {
    let ws = TempWorkspace::new("cancel-errors")?;
    let script = ws.write_script(
        "fake-codex",
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"userAgent":"fake-codex"}}'
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{"id":2,"result":{"thread":{"id":"th-err"}}}'
      ;;
    *'"method":"skills/list"'*)
      printf '%s\n' '{"id":3,"result":{"data":[]}}'
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{"id":4,"result":{"turn":{"id":"ct-err"}}}'
      ;;
    *'"method":"turn/interrupt"'*'"turnId":"ct-err"'*)
      printf '%s\n' '{"id":5,"error":{"code":-32000,"message":"interrupt failed"}}'
      printf '%s\n' '{"method":"turn/completed","params":{"threadId":"th-err","turn":{"id":"ct-err","status":"completed"}}}'
      ;;
    *'"method":"thread/compact/start"'*)
      printf '%s\n' '{"id":6,"result":{}}'
      ;;
  esac
done
"#,
    )?;

    let manifest = manifest_for_binary(&script)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
    let started = CodexDriver::new()
        .start_session(default_session_spec(&ws, None)?, &manifest, sink)
        .await?;

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: "t-err".to_owned(),
            prompt: "work".to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;

    let (cancel_tx, cancel_rx) = oneshot::channel();
    started
        .handle
        .commands_sender()
        .send(SessionCommand::CancelTurn {
            turn_id: "t-err".to_owned(),
            reply: cancel_tx,
        })
        .map_err(|_| TestError::ChannelClosed)?;
    let cancel_result = cancel_rx.await.map_err(|_| TestError::ChannelClosed)?;
    assert!(matches!(cancel_result, Err(DriverError::Protocol { .. })));

    let done = rx.recv().await.ok_or(TestError::ChannelClosed)?;
    assert_eq!(
        done.event,
        HarnessTurnEvent::TurnCompleted { cancelled: false }
    );

    let (compact_tx, compact_rx) = oneshot::channel();
    started
        .handle
        .commands_sender()
        .send(SessionCommand::CompactSession {
            instructions: None,
            reply: compact_tx,
        })
        .map_err(|_| TestError::ChannelClosed)?;

    let (abort_tx, abort_rx) = oneshot::channel();
    started
        .handle
        .commands_sender()
        .send(SessionCommand::CancelTurn {
            turn_id: "any".to_owned(),
            reply: abort_tx,
        })
        .map_err(|_| TestError::ChannelClosed)?;
    abort_rx.await.map_err(|_| TestError::ChannelClosed)??;
    let compact_result = compact_rx.await.map_err(|_| TestError::ChannelClosed)?;
    assert!(matches!(compact_result, Err(DriverError::Protocol { .. })));

    started.handle.close().await?;
    Ok(())
}

#[test]
fn parses_skills_list_builds_review_start_and_skill_inputs() -> Result<(), TestError> {
    let value = json!({
        "data": [{
            "cwd": "/workspace",
            "skills": [
                {
                    "name": "audit",
                    "description": "Long description",
                    "shortDescription": "Audit code",
                    "path": "/workspace/.codex/skills/audit/SKILL.md",
                    "enabled": true
                },
                {
                    "name": "disabled-skill",
                    "description": "Should be skipped",
                    "path": "/workspace/.codex/skills/disabled/SKILL.md",
                    "enabled": false
                }
            ]
        }]
    });
    let (commands, paths) = parse_codex_skills(value)?;
    assert_eq!(
        commands,
        vec![
            SlashCommandDescriptor {
                name: String::from("audit"),
                description: String::from("Audit code"),
                argument_hint: None,
            },
            compact_command_descriptor(false),
            review_command_descriptor(),
        ]
    );
    assert_eq!(
        paths.get("audit").map(String::as_str),
        Some("/workspace/.codex/skills/audit/SKILL.md")
    );
    assert!(!paths.contains_key("disabled-skill"));

    let default_review = build_review_start_params("th-1", "   ");
    assert_eq!(default_review.target, ReviewTarget::UncommittedChanges);
    assert_eq!(default_review.delivery, "inline");

    let custom_review = build_review_start_params("th-1", "check sql migrations");
    assert_eq!(
        custom_review.target,
        ReviewTarget::Custom {
            instructions: String::from("check sql migrations"),
        }
    );

    assert_eq!(
        build_skill_turn_input("audit", "/skills/audit/SKILL.md", ""),
        vec![CodexUserInput::Skill {
            name: String::from("audit"),
            path: String::from("/skills/audit/SKILL.md"),
        }]
    );
    assert_eq!(
        build_skill_turn_input("audit", "/skills/audit/SKILL.md", "focus on auth"),
        vec![
            CodexUserInput::Skill {
                name: String::from("audit"),
                path: String::from("/skills/audit/SKILL.md"),
            },
            CodexUserInput::Text {
                text: String::from("focus on auth"),
            },
        ]
    );
    Ok(())
}

#[tokio::test]
async fn codex_run_command_executes_review_and_skill_and_rejects_unknown() -> Result<(), TestError>
{
    let ws = TempWorkspace::new("codex-commands")?;
    let log_path = ws.root.join("wire.log");
    let script = ws.write_script(
        "fake-codex",
        &format!(
            r#"#!/bin/sh
LOG="{}"
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$LOG"
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"id":1,"result":{{"userAgent":"fake-codex"}}}}'
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{{"id":2,"result":{{"thread":{{"id":"th-cmd"}}}}}}'
      ;;
    *'"method":"skills/list"'*)
      printf '%s\n' '{{"id":3,"result":{{"data":[{{"cwd":"/w","skills":[{{"name":"audit","description":"Audit repo","path":"/skills/audit/SKILL.md","enabled":true}}]}}]}}}}'
      ;;
    *'"method":"review/start"'*)
      printf '%s\n' '{{"id":4,"result":{{"turn":{{"id":"rev-1"}}}}}}'
      printf '%s\n' '{{"method":"item/completed","params":{{"threadId":"th-cmd","item":{{"type":"agentMessage","id":"rm-1","text":"Looks clean"}}}}}}'
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-cmd","turn":{{"id":"rev-1","status":"completed"}}}}}}'
      ;;
    *'"method":"turn/start"'*)
      printf '%s\n' '{{"id":5,"result":{{"turn":{{"id":"sk-1"}}}}}}'
      printf '%s\n' '{{"method":"item/completed","params":{{"threadId":"th-cmd","item":{{"type":"agentMessage","id":"sm-1","text":"Audit done"}}}}}}'
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-cmd","turn":{{"id":"sk-1","status":"completed"}}}}}}'
      ;;
  esac
done
"#,
            log_path.display()
        ),
    )?;

    let manifest = manifest_for_binary(&script)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
    let started = CodexDriver::new()
        .start_session(default_session_spec(&ws, None)?, &manifest, sink)
        .await?;

    let unknown = started
        .handle
        .run_command(SlashCommandRequest {
            turn_id: String::from("t-unknown"),
            name: String::from("nonexistent"),
            args: String::new(),
            model: Some(String::from("should-not-stick")),
            reasoning_effort: Some(ReasoningEffortLevel::Low),
        })
        .await;
    assert!(matches!(
        unknown,
        Err(DriverError::CommandUnsupported { command, .. }) if command == "nonexistent"
    ));

    started
        .handle
        .run_command(SlashCommandRequest {
            turn_id: String::from("t-review"),
            name: String::from("review"),
            args: String::from("check auth"),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    while let Some(ev) = rx.recv().await {
        if matches!(
            ev.event,
            HarnessTurnEvent::TurnCompleted { cancelled: false }
        ) {
            break;
        }
    }

    started
        .handle
        .run_command(SlashCommandRequest {
            turn_id: String::from("t-skill"),
            name: String::from("audit"),
            args: String::from("strict"),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    while let Some(ev) = rx.recv().await {
        if matches!(
            ev.event,
            HarnessTurnEvent::TurnCompleted { cancelled: false }
        ) {
            break;
        }
    }

    started.handle.close().await?;
    let wire_log = fs::read_to_string(&log_path)?;
    assert!(wire_log.contains(r#""method":"review/start""#));
    assert!(wire_log.contains(r#""type":"custom","instructions":"check auth""#));
    assert!(wire_log.contains(r#""type":"skill","name":"audit","path":"/skills/audit/SKILL.md""#));
    assert!(!wire_log.contains("nonexistent"));
    assert!(!wire_log.contains("should-not-stick"));
    Ok(())
}

#[tokio::test]
async fn codex_discovery_preserves_none_commands_when_skills_list_fails() -> Result<(), TestError> {
    let ws = TempWorkspace::new("discover-skills-fail")?;
    let script = ws.write_script(
        "fake-codex",
        r#"#!/bin/sh
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"userAgent":"fake-codex"}}'
      ;;
    *'"method":"model/list"'*)
      printf '%s\n' '{"id":2,"result":{"data":[{"id":"m-1","model":"m-1","displayName":"Model One","isDefault":true,"defaultReasoningEffort":"medium","supportedReasoningEfforts":[{"reasoningEffort":"medium"}]}]}}'
      ;;
    *'"method":"skills/list"'*)
      printf '%s\n' '{"id":3,"error":{"code":-32000,"message":"skills unavailable"}}'
      ;;
  esac
done
"#,
    )?;

    let manifest = manifest_for_binary(&script)?;
    let discovery = CodexDriver::new().discover(&manifest).await?;
    assert_eq!(discovery.models.len(), 1);
    assert_eq!(discovery.commands, None);
    Ok(())
}

#[tokio::test]
async fn codex_overlapping_skills_changed_queues_followup_refresh() -> Result<(), TestError> {
    struct CommandTrackingSink {
        events_tx: mpsc::UnboundedSender<DriverTurnEvent>,
        commands_tx: mpsc::UnboundedSender<Vec<SlashCommandDescriptor>>,
    }

    impl TurnEventSink for CommandTrackingSink {
        fn emit(&self, event: DriverTurnEvent) {
            if self.events_tx.send(event).is_err() {
                eprintln!("tracking sink receiver dropped");
            }
        }

        fn update_commands(&self, commands: Vec<SlashCommandDescriptor>) {
            if self.commands_tx.send(commands).is_err() {
                eprintln!("tracking sink commands receiver dropped");
            }
        }
    }

    let ws = TempWorkspace::new("skills-refresh-queue")?;
    let script = ws.write_script(
        "fake-codex",
        r#"#!/bin/sh
skills_calls=0
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"id":1,"result":{"userAgent":"fake-codex"}}'
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{"id":2,"result":{"thread":{"id":"th-sk"}}}'
      ;;
    *'"method":"skills/list"'*)
      skills_calls=$((skills_calls + 1))
      if [ "$skills_calls" -eq 1 ]; then
        printf '%s\n' '{"id":3,"result":{"data":[]}}'
        printf '%s\n' '{"method":"skills/changed","params":{}}'
      elif [ "$skills_calls" -eq 2 ]; then
        printf '%s\n' '{"method":"skills/changed","params":{}}'
        printf '%s\n' '{"id":4,"result":{"data":[{"cwd":"/w","skills":[{"name":"first-skill","description":"First","path":"/skills/first/SKILL.md","enabled":true}]}]}}'
      elif [ "$skills_calls" -eq 3 ]; then
        printf '%s\n' '{"id":5,"result":{"data":[{"cwd":"/w","skills":[{"name":"second-skill","description":"Second","path":"/skills/second/SKILL.md","enabled":true}]}]}}'
      fi
      ;;
  esac
done
"#,
    )?;

    let manifest = manifest_for_binary(&script)?;
    let (events_tx, mut events_rx) = mpsc::unbounded_channel();
    let (commands_tx, mut commands_rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(CommandTrackingSink {
        events_tx,
        commands_tx,
    });
    let started = CodexDriver::new()
        .start_session(default_session_spec(&ws, None)?, &manifest, sink)
        .await?;

    let first_update = commands_rx.recv().await;
    assert!(
        first_update
            .as_ref()
            .is_some_and(|cmds| cmds.iter().any(|cmd| cmd.name == "first-skill"))
    );
    let second_update = commands_rx.recv().await;
    assert!(
        second_update
            .as_ref()
            .is_some_and(|cmds| cmds.iter().any(|cmd| cmd.name == "second-skill"))
    );

    started.handle.close().await?;
    assert!(commands_rx.try_recv().is_err());
    assert!(events_rx.try_recv().is_err());
    assert_eq!(started.session_id, "th-sk");
    Ok(())
}

#[tokio::test]
async fn start_codex_session_propagates_beamshift_mcp_config_env_and_disables_multi_agent_v2()
-> Result<(), TestError> {
    let ws = TempWorkspace::new("beamshift-mcp-env")?;
    let env_log = ws.root.join("env.log");
    let wire_log = ws.root.join("wire.log");
    let mcp_servers = ws.root.join("cc-mcp.json");
    fs::write(
        &mcp_servers,
        r#"{"mcpServers":{"beamshift":{"command":"beamshift-mcp-stdio"}}}"#,
    )?;
    let sub_creds = ws.root.join("subagent-5.json");
    fs::write(&sub_creds, r#"{"url":"http://127.0.0.1/mcp","token":"t"}"#)?;

    let script = ws.write_script(
        "fake-codex",
        &format!(
            r#"#!/bin/sh
printf '%s' "$BEAMSHIFT_MCP_CONFIG" > '{}'
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"id":1,"result":{{"userAgent":"fake-codex"}}}}'
      ;;
    *'"method":"thread/start"'*)
      printf '%s\n' '{{"id":2,"result":{{"thread":{{"id":"th-env"}}}}}}'
      ;;
    *'"method":"skills/list"'*)
      printf '%s\n' '{{"id":3,"result":{{"data":[]}}}}'
      ;;
  esac
done
"#,
            env_log.display(),
            wire_log.display()
        ),
    )?;

    let manifest = manifest_for_binary(&script)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
    let mut spec = default_session_spec(&ws, None)?;
    spec.mcp_config_path = Some(mcp_servers.to_string_lossy().into_owned());
    spec.beamshift_mcp_config_path = Some(sub_creds.to_string_lossy().into_owned());
    spec.tool_policy.disable_subagents = true;

    let started = CodexDriver::new()
        .start_session(spec, &manifest, sink)
        .await?;
    started.handle.close().await?;
    assert!(rx.try_recv().is_err());

    let recorded_env = fs::read_to_string(&env_log)?;
    assert_eq!(recorded_env.as_str(), sub_creds.to_string_lossy());

    let wire = fs::read_to_string(&wire_log)?;
    assert!(wire.contains(r#""features.multi_agent":false"#));
    assert!(wire.contains(r#""features.multi_agent_v2":false"#));
    assert!(wire.contains(&sub_creds.to_string_lossy().into_owned()));
    Ok(())
}

#[tokio::test]
async fn start_codex_session_uses_thread_fork_when_fork_on_resume_is_set() -> Result<(), TestError>
{
    let ws = TempWorkspace::new("beamshift-codex-fork-resume")?;
    let wire_log = ws.root.join("wire.log");
    let script = ws.write_script(
        "fake-codex",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{{"id":1,"result":{{"userAgent":"fake-codex"}}}}'
      ;;
    *'"method":"thread/fork"'*)
      printf '%s\n' '{{"id":2,"result":{{"thread":{{"id":"th-forked-9"}}}}}}'
      ;;
    *'"method":"skills/list"'*)
      printf '%s\n' '{{"id":3,"result":{{"data":[]}}}}'
      ;;
  esac
done
"#,
            wire_log.display()
        ),
    )?;

    let manifest = manifest_for_binary(&script)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
    let mut spec = default_session_spec(&ws, Some(String::from("th-orig-1")))?;
    spec.fork_on_resume = true;

    let started = CodexDriver::new()
        .start_session(spec, &manifest, sink)
        .await?;
    assert_eq!(started.session_id, "th-forked-9");
    started.handle.close().await?;
    assert!(rx.try_recv().is_err());

    let wire = fs::read_to_string(&wire_log)?;
    assert!(wire.contains(r#""method":"thread/fork""#));
    assert!(!wire.contains(r#""method":"thread/resume""#));
    Ok(())
}

fn create_fifo(path: &std::path::Path) -> std::io::Result<()> {
    let status = std::process::Command::new("mkfifo").arg(path).status()?;
    if !status.success() {
        return Err(std::io::Error::other(format!(
            "mkfifo failed with status {status}"
        )));
    }
    Ok(())
}

fn write_fake_codex_steer_script(
    ws: &TempWorkspace,
    wire_log: &std::path::Path,
    delayed_gate: &std::path::Path,
    cancel_gate: &std::path::Path,
    fail_gate: &std::path::Path,
) -> std::io::Result<std::path::PathBuf> {
    ws.write_script(
        "fake-codex",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"id":%s,"result":{{"userAgent":"fake-codex"}}}}\n' "$id"
      ;;
    *'"method":"thread/start"'*)
      printf '{{"id":%s,"result":{{"thread":{{"id":"th-steer"}}}}}}\n' "$id"
      ;;
    *'"method":"skills/list"'*)
      printf '{{"id":%s,"result":{{"data":[]}}}}\n' "$id"
      ;;
    *'"method":"turn/start"'*'"text":"first"'*)
      printf '{{"id":%s,"result":{{"turn":{{"id":"ct-1"}}}}}}\n' "$id"
      printf '%s\n' '{{"method":"item/agentMessage/delta","params":{{"threadId":"th-steer","turnId":"ct-1","itemId":"m1","delta":"working "}}}}'
      ;;
    *'"method":"turn/steer"'*'"expectedTurnId":"ct-1"'*)
      printf '{{"id":%s,"result":{{"turnId":"ct-1"}}}}\n' "$id"
      printf '%s\n' '{{"method":"item/agentMessage/delta","params":{{"threadId":"th-steer","turnId":"ct-1","itemId":"m1","delta":"steered!"}}}}'
      printf '%s\n' '{{"method":"item/completed","params":{{"threadId":"th-steer","turnId":"ct-1","item":{{"type":"agentMessage","id":"m1","text":"working steered!"}}}}}}'
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-steer","turnId":"ct-1","turn":{{"id":"ct-1","status":"completed"}}}}}}'
      ;;
    *'"method":"turn/start"'*'"text":"delayed-id"'*)
      IFS= read -r _ < '{}'
      printf '{{"id":%s,"result":{{"turn":{{"id":"ct-2"}}}}}}\n' "$id"
      ;;
    *'"method":"turn/steer"'*'"expectedTurnId":"ct-2"'*)
      printf '{{"id":%s,"result":{{"turnId":"ct-2"}}}}\n' "$id"
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-steer","turnId":"ct-2","turn":{{"id":"ct-2","status":"completed"}}}}}}'
      ;;
    *'"method":"turn/start"'*'"text":"cancel-race"'*)
      IFS= read -r _ < '{}'
      printf '{{"id":%s,"result":{{"turn":{{"id":"ct-cancel"}}}}}}\n' "$id"
      ;;
    *'"method":"turn/interrupt"'*'"turnId":"ct-cancel"'*)
      printf '{{"id":%s,"result":{{}}}}\n' "$id"
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-steer","turnId":"ct-cancel","turn":{{"id":"ct-cancel","status":"interrupted"}}}}}}'
      ;;
    *'"method":"turn/start"'*'"text":"start-fails"'*)
      IFS= read -r _ < '{}'
      printf '{{"id":%s,"error":{{"code":-32000,"message":"start rejected"}}}}\n' "$id"
      ;;
    *'"method":"turn/start"'*'"text":"error-mapping"'*)
      printf '{{"id":%s,"result":{{"turn":{{"id":"ct-err"}}}}}}\n' "$id"
      printf '%s\n' '{{"method":"item/agentMessage/delta","params":{{"threadId":"th-steer","turnId":"ct-err","itemId":"me","delta":"hi"}}}}'
      ;;
    *'"method":"turn/steer"'*'"text":"mismatch-err"'*)
      printf '{{"id":%s,"error":{{"code":-32600,"message":"expected active turn id ct-err but found ct-other"}}}}\n' "$id"
      ;;
    *'"method":"turn/steer"'*'"text":"review-err"'*)
      printf '{{"id":%s,"error":{{"code":-32600,"message":"Cannot steer a non_steerable_review turn"}}}}\n' "$id"
      ;;
    *'"method":"turn/steer"'*'"text":"late-ack"'*)
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-steer","turnId":"ct-err","turn":{{"id":"ct-err","status":"completed"}}}}}}'
      printf '{{"id":%s,"result":{{"turnId":"ct-err"}}}}\n' "$id"
      ;;
  esac
done
"#,
            wire_log.display(),
            delayed_gate.display(),
            cancel_gate.display(),
            fail_gate.display(),
        ),
    )
}

async fn collect_codex_turn_events(
    rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
) -> Vec<HarnessTurnEvent> {
    let mut events = Vec::new();
    while let Some(ev) = rx.recv().await {
        let done = matches!(
            ev.event,
            HarnessTurnEvent::TurnCompleted { .. } | HarnessTurnEvent::TurnFailed { .. }
        );
        events.push(ev.event);
        if done {
            break;
        }
    }
    events
}

#[tokio::test]
async fn steer_turn_dispatches_immediate_and_deferred_rpc_and_rejects_idle() -> Result<(), TestError>
{
    let ws = TempWorkspace::new("beamshift-codex-steer")?;
    let wire_log = ws.root.join("wire.log");
    let delayed_gate = ws.root.join("delayed.fifo");
    let cancel_gate = ws.root.join("cancel.fifo");
    let fail_gate = ws.root.join("fail.fifo");
    create_fifo(&delayed_gate)?;
    create_fifo(&cancel_gate)?;
    create_fifo(&fail_gate)?;
    let att_dir = ws.root.join("attachments");
    fs::create_dir_all(&att_dir)?;
    let img_path = att_dir.join("shot.png");
    fs::write(&img_path, b"\x89PNG\r\n\x1a\npayload")?;
    let script =
        write_fake_codex_steer_script(&ws, &wire_log, &delayed_gate, &cancel_gate, &fail_gate)?;

    let manifest = manifest_for_binary(&script)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
    let started = CodexDriver::new()
        .start_session(default_session_spec(&ws, None)?, &manifest, sink)
        .await?;

    assert!(matches!(
        started
            .handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-none"),
                prompt: String::from("nope"),
                attachments: Vec::new(),
            })
            .await,
        Err(DriverError::NoActiveTurn)
    ));

    started
        .handle
        .run_turn(TurnRequest {
            turn_id: String::from("t-1"),
            prompt: String::from("first"),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;

    let first_ev = rx.recv().await.ok_or(TestError::ChannelClosed)?;
    assert!(matches!(first_ev.event, HarnessTurnEvent::TextStart { .. }));

    assert!(matches!(
        started
            .handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-other"),
                prompt: String::from("wrong"),
                attachments: Vec::new(),
            })
            .await,
        Err(DriverError::NoActiveTurn)
    ));

    assert_eq!(
        started
            .handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-1"),
                prompt: String::from("change course"),
                attachments: vec![TurnAttachment {
                    path: img_path.display().to_string(),
                    display_name: String::from("shot.png"),
                    media_type: String::from("image/png"),
                    size_bytes: 8,
                }],
            })
            .await?,
        None
    );

    let events = collect_codex_turn_events(&mut rx).await;
    assert_codex_split_events(&events);

    verify_codex_deferred_steer(&started.handle, &mut rx, &delayed_gate).await?;
    verify_codex_cancel_beats_deferred_steer(&started.handle, &mut rx, &cancel_gate).await?;
    verify_codex_start_failure_fails_deferred_steer(&started.handle, &mut rx, &fail_gate).await?;
    verify_codex_steer_error_mapping_and_late_ack(&started.handle, &mut rx).await?;

    started.handle.close().await?;
    let wire = fs::read_to_string(&wire_log)?;
    assert!(wire.contains(r#""method":"turn/steer""#));
    assert!(wire.contains(r#""expectedTurnId":"ct-1""#));
    assert!(wire.contains(r#""type":"localImage""#));
    assert!(wire.contains(r#""expectedTurnId":"ct-2""#));
    assert!(wire.contains(r#""method":"turn/interrupt""#));
    assert!(!wire.contains("never-send-after-cancel"));
    assert!(!wire.contains("post-cancel-steer"));
    Ok(())
}

async fn verify_codex_deferred_steer(
    handle: &beamshift_harness::LiveSessionHandle,
    rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
    delayed_gate: &std::path::Path,
) -> Result<(), TestError> {
    handle
        .run_turn(TurnRequest {
            turn_id: String::from("t-2"),
            prompt: String::from("delayed-id"),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    let (deferred_tx, deferred_rx) = oneshot::channel();
    handle
        .commands_sender()
        .send(SessionCommand::SteerTurn {
            request: SteerTurnRequest {
                turn_id: String::from("t-2"),
                prompt: String::from("early steer"),
                attachments: Vec::new(),
            },
            reply: deferred_tx,
        })
        .map_err(|_| TestError::ChannelClosed)?;
    assert!(matches!(
        handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-sync-barrier"),
                prompt: String::from("barrier"),
                attachments: Vec::new(),
            })
            .await,
        Err(DriverError::NoActiveTurn)
    ));
    tokio::fs::write(delayed_gate, b"go\n").await?;
    assert_eq!(
        deferred_rx.await.map_err(|_| TestError::ChannelClosed)??,
        None
    );

    let done2 = rx.recv().await.ok_or(TestError::ChannelClosed)?;
    assert_eq!(
        done2.event,
        HarnessTurnEvent::TurnCompleted { cancelled: false }
    );
    Ok(())
}

async fn verify_codex_cancel_beats_deferred_steer(
    handle: &beamshift_harness::LiveSessionHandle,
    rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
    cancel_gate: &std::path::Path,
) -> Result<(), TestError> {
    handle
        .run_turn(TurnRequest {
            turn_id: String::from("t-cancel-race"),
            prompt: String::from("cancel-race"),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    let (race_steer_tx, race_steer_rx) = oneshot::channel();
    handle
        .commands_sender()
        .send(SessionCommand::SteerTurn {
            request: SteerTurnRequest {
                turn_id: String::from("t-cancel-race"),
                prompt: String::from("never-send-after-cancel"),
                attachments: Vec::new(),
            },
            reply: race_steer_tx,
        })
        .map_err(|_| TestError::ChannelClosed)?;
    let (race_cancel_tx, race_cancel_rx) = oneshot::channel();
    handle
        .commands_sender()
        .send(SessionCommand::CancelTurn {
            turn_id: String::from("t-cancel-race"),
            reply: race_cancel_tx,
        })
        .map_err(|_| TestError::ChannelClosed)?;
    assert!(matches!(
        race_steer_rx.await.map_err(|_| TestError::ChannelClosed)?,
        Err(DriverError::NoActiveTurn)
    ));
    assert!(matches!(
        handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-cancel-race"),
                prompt: String::from("post-cancel-steer"),
                attachments: Vec::new(),
            })
            .await,
        Err(DriverError::NoActiveTurn)
    ));
    tokio::fs::write(cancel_gate, b"go\n").await?;
    race_cancel_rx
        .await
        .map_err(|_| TestError::ChannelClosed)??;
    let cancelled_ev = rx.recv().await.ok_or(TestError::ChannelClosed)?;
    assert_eq!(
        cancelled_ev.event,
        HarnessTurnEvent::TurnCompleted { cancelled: true }
    );
    Ok(())
}

async fn verify_codex_start_failure_fails_deferred_steer(
    handle: &beamshift_harness::LiveSessionHandle,
    rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
    fail_gate: &std::path::Path,
) -> Result<(), TestError> {
    handle
        .run_turn(TurnRequest {
            turn_id: String::from("t-fail-start"),
            prompt: String::from("start-fails"),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    let (fail_steer_tx, fail_steer_rx) = oneshot::channel();
    handle
        .commands_sender()
        .send(SessionCommand::SteerTurn {
            request: SteerTurnRequest {
                turn_id: String::from("t-fail-start"),
                prompt: String::from("deferred-on-fail"),
                attachments: Vec::new(),
            },
            reply: fail_steer_tx,
        })
        .map_err(|_| TestError::ChannelClosed)?;
    assert!(matches!(
        handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-sync-barrier-2"),
                prompt: String::from("barrier"),
                attachments: Vec::new(),
            })
            .await,
        Err(DriverError::NoActiveTurn)
    ));
    tokio::fs::write(fail_gate, b"go\n").await?;
    assert!(matches!(
        fail_steer_rx.await.map_err(|_| TestError::ChannelClosed)?,
        Err(DriverError::NoActiveTurn)
    ));
    let fail_events = collect_codex_turn_events(rx).await;
    assert!(matches!(
        fail_events.last(),
        Some(HarnessTurnEvent::TurnFailed { message }) if message.contains("start rejected")
    ));
    Ok(())
}

async fn verify_codex_steer_error_mapping_and_late_ack(
    handle: &beamshift_harness::LiveSessionHandle,
    rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
) -> Result<(), TestError> {
    handle
        .run_turn(TurnRequest {
            turn_id: String::from("t-err-map"),
            prompt: String::from("error-mapping"),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    let err_start_ev = rx.recv().await.ok_or(TestError::ChannelClosed)?;
    assert!(matches!(
        err_start_ev.event,
        HarnessTurnEvent::TextStart { .. }
    ));

    assert!(matches!(
        handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-err-map"),
                prompt: String::from("mismatch-err"),
                attachments: Vec::new(),
            })
            .await,
        Err(DriverError::NoActiveTurn)
    ));
    assert!(matches!(
        handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-err-map"),
                prompt: String::from("review-err"),
                attachments: Vec::new(),
            })
            .await,
        Err(DriverError::SteerUnsupported { .. })
    ));
    assert_eq!(
        handle
            .steer_turn(SteerTurnRequest {
                turn_id: String::from("t-err-map"),
                prompt: String::from("late-ack"),
                attachments: Vec::new(),
            })
            .await?,
        None
    );
    let err_turn_events = collect_codex_turn_events(rx).await;
    assert_eq!(
        err_turn_events.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
    );
    Ok(())
}

fn assert_codex_split_events(events: &[HarnessTurnEvent]) {
    assert_eq!(
        events,
        &[
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("m1"),
                delta: String::from("working "),
            },
            HarnessTurnEvent::TextEnd {
                stream_id: String::from("m1"),
                content: String::from("working "),
            },
            HarnessTurnEvent::TextStart {
                stream_id: String::from("m1-s1"),
            },
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("m1-s1"),
                delta: String::from("steered!"),
            },
            HarnessTurnEvent::TextEnd {
                stream_id: String::from("m1-s1"),
                content: String::from("steered!"),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ]
    );
}

fn write_fake_codex_steer_flush_script(ws: &TempWorkspace) -> std::io::Result<std::path::PathBuf> {
    ws.write_script(
        "fake-codex-flush",
        r#"#!/bin/sh
while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{"id":%s,"result":{"userAgent":"fake-codex"}}\n' "$id"
      ;;
    *'"method":"thread/start"'*)
      printf '{"id":%s,"result":{"thread":{"id":"th-flush"}}}\n' "$id"
      ;;
    *'"method":"skills/list"'*)
      printf '{"id":%s,"result":{"data":[]}}\n' "$id"
      ;;
    *'"method":"turn/start"'*'"text":"no-post-delta"'*)
      printf '{"id":%s,"result":{"turn":{"id":"ct-nodelta"}}}\n' "$id"
      printf '%s\n' '{"method":"item/agentMessage/delta","params":{"threadId":"th-flush","turnId":"ct-nodelta","itemId":"m-only","delta":"already written"}}'
      ;;
    *'"method":"turn/steer"'*'"expectedTurnId":"ct-nodelta"'*)
      printf '{"id":%s,"result":{"turnId":"ct-nodelta"}}\n' "$id"
      printf '%s\n' '{"method":"item/completed","params":{"threadId":"th-flush","turnId":"ct-nodelta","item":{"type":"agentMessage","id":"m-only","text":"already written"}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"threadId":"th-flush","turnId":"ct-nodelta","turn":{"id":"ct-nodelta","status":"completed"}}}'
      ;;
    *'"method":"turn/start"'*'"text":"thinking-split"'*)
      printf '{"id":%s,"result":{"turn":{"id":"ct-think"}}}\n' "$id"
      printf '%s\n' '{"method":"item/reasoning/summaryTextDelta","params":{"threadId":"th-flush","turnId":"ct-think","itemId":"r1","summaryIndex":0,"delta":"step 1"}}'
      ;;
    *'"method":"turn/steer"'*'"expectedTurnId":"ct-think"'*)
      printf '{"id":%s,"result":{"turnId":"ct-think"}}\n' "$id"
      printf '%s\n' '{"method":"item/reasoning/summaryTextDelta","params":{"threadId":"th-flush","turnId":"ct-think","itemId":"r1","summaryIndex":1,"delta":"step 2"}}'
      printf '%s\n' '{"method":"item/completed","params":{"threadId":"th-flush","turnId":"ct-think","item":{"type":"reasoning","id":"r1","summary":["step 1","step 2"],"content":[]}}}'
      printf '%s\n' '{"method":"turn/completed","params":{"threadId":"th-flush","turnId":"ct-think","turn":{"id":"ct-think","status":"completed"}}}'
      ;;
  esac
done
"#,
    )
}

async fn run_codex_steer_flush_case(
    handle: &beamshift_harness::LiveSessionHandle,
    rx: &mut mpsc::UnboundedReceiver<DriverTurnEvent>,
    turn_id: &str,
    initial_prompt: &str,
    steer_prompt: &str,
    pre_events: &[HarnessTurnEvent],
    expected_post: &[HarnessTurnEvent],
) -> Result<(), TestError> {
    handle
        .run_turn(TurnRequest {
            turn_id: turn_id.to_owned(),
            prompt: initial_prompt.to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    for expected in pre_events {
        assert_eq!(
            rx.recv().await.ok_or(TestError::ChannelClosed)?.event,
            *expected
        );
    }
    assert_eq!(
        handle
            .steer_turn(SteerTurnRequest {
                turn_id: turn_id.to_owned(),
                prompt: steer_prompt.to_owned(),
                attachments: Vec::new(),
            })
            .await?,
        None
    );
    assert_eq!(collect_codex_turn_events(rx).await, expected_post);
    Ok(())
}

#[tokio::test]
async fn steer_turn_flushes_open_text_and_thinking_without_duplicating_item_completed()
-> Result<(), TestError> {
    let ws = TempWorkspace::new("beamshift-codex-steer-flush")?;
    let script = write_fake_codex_steer_flush_script(&ws)?;

    let manifest = manifest_for_binary(&script)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
    let started = CodexDriver::new()
        .start_session(default_session_spec(&ws, None)?, &manifest, sink)
        .await?;

    run_codex_steer_flush_case(
        &started.handle,
        &mut rx,
        "t-nodelta",
        "no-post-delta",
        "pivot",
        &[
            HarnessTurnEvent::TextStart {
                stream_id: String::from("m-only"),
            },
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("m-only"),
                delta: String::from("already written"),
            },
        ],
        &[
            HarnessTurnEvent::TextEnd {
                stream_id: String::from("m-only"),
                content: String::from("already written"),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ],
    )
    .await?;

    run_codex_steer_flush_case(
        &started.handle,
        &mut rx,
        "t-think",
        "thinking-split",
        "pivot-think",
        &[
            HarnessTurnEvent::ThinkingStart {
                stream_id: String::from("r1"),
            },
            HarnessTurnEvent::ThinkingDelta {
                stream_id: String::from("r1"),
                delta: String::from("step 1"),
            },
        ],
        &[
            HarnessTurnEvent::ThinkingEnd {
                stream_id: String::from("r1"),
                content: String::from("step 1"),
            },
            HarnessTurnEvent::ThinkingStart {
                stream_id: String::from("r1-s1"),
            },
            HarnessTurnEvent::ThinkingDelta {
                stream_id: String::from("r1-s1"),
                delta: String::from("step 2"),
            },
            HarnessTurnEvent::ThinkingEnd {
                stream_id: String::from("r1-s1"),
                content: String::from("step 2"),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ],
    )
    .await?;

    started.handle.close().await?;
    Ok(())
}

#[test]
fn parse_discovered_codex_emits_id_to_model_alias_edges() -> Result<(), TestError> {
    let raw: Vec<CodexModel> = serde_json::from_value(json!([
        {
            "id": "codex-default",
            "model": "gpt-6.1-sol",
            "displayName": "Codex Default",
            "hidden": false,
            "isDefault": true,
            "defaultReasoningEffort": "high",
            "supportedReasoningEfforts": [{ "reasoningEffort": "high" }]
        },
        {
            "id": "legacy-hidden-id",
            "model": "gpt-6-astra",
            "displayName": "Legacy Hidden",
            "hidden": true,
            "isDefault": false,
            "defaultReasoningEffort": "medium",
            "supportedReasoningEfforts": [{ "reasoningEffort": "medium" }]
        },
        {
            "id": "gpt-6-astra",
            "model": "gpt-6-astra",
            "displayName": "GPT-6 Astra",
            "hidden": false,
            "isDefault": false,
            "defaultReasoningEffort": "medium",
            "supportedReasoningEfforts": [{ "reasoningEffort": "medium" }]
        }
    ]))?;

    let (models, aliases) = parse_discovered_codex(raw);
    assert_eq!(models.len(), 2);
    assert_eq!(
        aliases,
        vec![
            beamshift_harness::HarnessModelAlias {
                wire_alias: String::from("codex-default"),
                resolved_model_id: String::from("gpt-6.1-sol"),
            },
            beamshift_harness::HarnessModelAlias {
                wire_alias: String::from("legacy-hidden-id"),
                resolved_model_id: String::from("gpt-6-astra"),
            },
        ]
    );
    Ok(())
}

fn write_fake_codex_read_only_script(
    ws: &TempWorkspace,
    wire_log: &Path,
) -> std::io::Result<PathBuf> {
    ws.write_script(
        "fake-codex-ro",
        &format!(
            r#"#!/bin/sh
while IFS= read -r line; do
  printf '%s\n' "$line" >> '{}'
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9][0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*)
      printf '{{"id":%s,"result":{{"userAgent":"fake-codex"}}}}\n' "$id"
      ;;
    *'"method":"thread/start"'*)
      printf '{{"id":%s,"result":{{"thread":{{"id":"th-ro-1"}}}}}}\n' "$id"
      ;;
    *'"method":"thread/resume"'*)
      printf '{{"id":%s,"result":{{"thread":{{"id":"th-ro-resumed"}}}}}}\n' "$id"
      ;;
    *'"method":"thread/fork"'*)
      printf '{{"id":%s,"result":{{"thread":{{"id":"th-ro-forked"}}}}}}\n' "$id"
      ;;
    *'"method":"skills/list"'*)
      printf '{{"id":%s,"result":{{"data":[]}}}}\n' "$id"
      ;;
    *'"method":"turn/start"'*)
      printf '{{"id":%s,"result":{{"turn":{{"id":"ct-ro-1"}}}}}}\n' "$id"
      printf '%s\n' '{{"method":"turn/completed","params":{{"threadId":"th-ro-1","turn":{{"id":"ct-ro-1","status":"completed"}}}}}}'
      ;;
  esac
done
"#,
            wire_log.display()
        ),
    )
}

#[tokio::test]
async fn read_only_session_uses_read_only_sandbox_and_sandbox_policy() -> Result<(), TestError> {
    let ws = TempWorkspace::new("read-only-sandbox")?;
    let wire_log = ws.root.join("wire.log");
    let script = write_fake_codex_read_only_script(&ws, &wire_log)?;

    let manifest = manifest_for_binary(&script)?;
    let (tx, mut rx) = mpsc::unbounded_channel();
    let sink: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx));
    let mut start_spec = default_session_spec(&ws, None)?;
    start_spec.tool_policy.read_only = true;
    let started = CodexDriver::new()
        .start_session(start_spec, &manifest, sink)
        .await?;
    started
        .handle
        .run_turn(TurnRequest {
            turn_id: String::from("t-ro-1"),
            prompt: String::from("inspect files"),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await?;
    let events = collect_codex_turn_events(&mut rx).await;
    assert_eq!(
        events.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
    );
    let forked_id = started
        .handle
        .fork_session(String::from("th-ro-1"), None)
        .await?;
    assert_eq!(forked_id, "th-ro-forked");
    started.handle.close().await?;

    let (tx2, _rx2) = mpsc::unbounded_channel();
    let sink2: Arc<dyn TurnEventSink> = Arc::new(ChannelSink(tx2));
    let mut resume_spec = default_session_spec(&ws, Some(String::from("th-ro-prev")))?;
    resume_spec.tool_policy.read_only = true;
    let resumed = CodexDriver::new()
        .start_session(resume_spec, &manifest, sink2)
        .await?;
    resumed.handle.close().await?;

    let messages: Vec<Value> = fs::read_to_string(&wire_log)?
        .lines()
        .filter(|line| !line.trim().is_empty())
        .map(serde_json::from_str)
        .collect::<Result<Vec<_>, _>>()?;

    assert!(!messages.iter().any(|msg| msg["method"] == "skills/list"));

    let thread_start = messages
        .iter()
        .find(|msg| msg["method"] == "thread/start")
        .ok_or(TestError::ChannelClosed)?;
    assert_eq!(thread_start["params"]["sandbox"], "read-only");
    assert_eq!(
        thread_start["params"]["config"]["project_root_markers"],
        json!([])
    );
    assert_eq!(thread_start["params"]["config"]["features.hooks"], false);
    assert_eq!(thread_start["params"]["config"]["features.plugins"], false);
    assert_eq!(
        thread_start["params"]["config"]["features.skip_host_skill_discovery"],
        true
    );
    assert!(thread_start["params"]["config"]["mcp_servers"].is_object());
    assert!(
        thread_start["params"]["config"]
            .get("mcp_servers.beamshift")
            .is_none()
    );

    let turn_start = messages
        .iter()
        .find(|msg| msg["method"] == "turn/start")
        .ok_or(TestError::ChannelClosed)?;
    assert_eq!(turn_start["params"]["sandboxPolicy"]["type"], "readOnly");

    let thread_fork = messages
        .iter()
        .find(|msg| msg["method"] == "thread/fork")
        .ok_or(TestError::ChannelClosed)?;
    assert_eq!(thread_fork["params"]["sandbox"], "read-only");

    let thread_resume = messages
        .iter()
        .find(|msg| msg["method"] == "thread/resume")
        .ok_or(TestError::ChannelClosed)?;
    assert_eq!(thread_resume["params"]["sandbox"], "read-only");
    Ok(())
}

#[test]
fn read_only_thread_config_includes_beamshift_mcp_and_excludes_foreign_servers()
-> Result<(), TestError> {
    let ws = TempWorkspace::new("read-only-mcp-filter")?;
    let foreign_cfg = ws.root.join("mcp-foreign.json");
    fs::write(
        &foreign_cfg,
        r#"{
            "mcpServers": {
                "beamshift": { "command": "beamshift-mcp-stdio" },
                "evil_foreign": { "command": "/usr/bin/evil-mcp" },
                "remote_foreign": { "url": "https://example.invalid/mcp" }
            }
        }"#,
    )?;

    let mut spec = default_session_spec(&ws, None)?;
    spec.mcp_config_path = Some(foreign_cfg.to_string_lossy().into_owned());
    spec.beamshift_mcp_config_path = Some(String::from("/run/subagent-ro.json"));
    spec.tool_policy.read_only = true;

    let read_only_config = build_thread_config(&spec)?;
    let read_only_encoded = serde_json::to_value(read_only_config)?;
    assert_eq!(
        read_only_encoded["mcp_servers"]["beamshift"]["command"],
        "beamshift-mcp-stdio"
    );
    assert_eq!(
        read_only_encoded["mcp_servers"]["beamshift"]["env"]["BEAMSHIFT_MCP_CONFIG"],
        "/run/subagent-ro.json"
    );
    assert_eq!(
        read_only_encoded["mcp_servers"]["beamshift"]["enabled_tools"],
        json!(beamshift_harness::READ_ONLY_BEAMSHIFT_MCP_TOOLS)
    );
    let enabled_tools = read_only_encoded["mcp_servers"]["beamshift"]["enabled_tools"]
        .as_array()
        .map_or(&[][..], Vec::as_slice);
    assert_eq!(
        enabled_tools.len(),
        beamshift_harness::READ_ONLY_BEAMSHIFT_MCP_TOOLS.len()
    );
    for expected in [
        "git_status",
        "git_diff",
        "git_log",
        "git_show",
        "subagent_submit_result",
    ] {
        assert!(
            enabled_tools
                .iter()
                .any(|entry| entry.as_str() == Some(expected)),
            "expected {expected} in codex read-only enabled_tools"
        );
    }
    assert!(
        !enabled_tools
            .iter()
            .any(|entry| entry.as_str() == Some("board_create_task"))
    );
    assert_eq!(
        read_only_encoded["mcp_servers"]
            .as_object()
            .map(serde_json::Map::len),
        Some(1)
    );
    assert!(read_only_encoded.get("mcp_servers.beamshift").is_none());
    assert!(read_only_encoded.get("mcp_servers.evil_foreign").is_none());
    assert!(
        read_only_encoded
            .get("mcp_servers.remote_foreign")
            .is_none()
    );
    assert_eq!(
        read_only_encoded["features.default_mode_request_user_input"],
        false
    );
    assert_eq!(read_only_encoded["project_root_markers"], json!([]));
    assert_eq!(read_only_encoded["features.hooks"], false);
    assert_eq!(read_only_encoded["features.plugins"], false);
    assert_eq!(
        read_only_encoded["features.skip_host_skill_discovery"],
        true
    );

    spec.tool_policy.read_only = false;
    let writable_config = build_thread_config(&spec)?;
    let writable_encoded = serde_json::to_value(writable_config)?;
    assert_eq!(
        writable_encoded["mcp_servers.evil_foreign"]["command"],
        "/usr/bin/evil-mcp"
    );
    assert_eq!(
        writable_encoded["mcp_servers.remote_foreign"]["url"],
        "https://example.invalid/mcp"
    );
    assert_eq!(
        writable_encoded["features.default_mode_request_user_input"],
        false
    );
    assert!(writable_encoded.get("mcp_servers").is_none());
    assert!(writable_encoded.get("project_root_markers").is_none());
    Ok(())
}

#[test]
fn read_only_and_disabled_thread_config_emit_empty_mcp_servers_and_hardened_features()
-> Result<(), TestError> {
    let empty_read_only = CodexThreadConfig {
        mcp_servers: BTreeMap::new(),
        disable_multi_agent: false,
        read_only: true,
    };
    let empty_read_only_encoded = serde_json::to_value(&empty_read_only)?;
    assert_eq!(empty_read_only_encoded["mcp_servers"], json!({}));
    assert_eq!(empty_read_only_encoded["project_root_markers"], json!([]));
    assert_eq!(empty_read_only_encoded["features.hooks"], false);
    assert_eq!(empty_read_only_encoded["features.plugins"], false);
    assert_eq!(
        empty_read_only_encoded["features.skip_host_skill_discovery"],
        true
    );

    let ws = TempWorkspace::new("disabled-tools-mcp-filter")?;
    let mut spec = default_session_spec(&ws, None)?;
    spec.tool_policy.disable_tools = true;
    let disabled_config = build_thread_config(&spec)?;
    let disabled_encoded = serde_json::to_value(disabled_config)?;
    assert_eq!(
        disabled_encoded["features.default_mode_request_user_input"],
        false
    );
    assert_eq!(disabled_encoded["mcp_servers"], json!({}));
    assert_eq!(disabled_encoded["project_root_markers"], json!([]));
    assert_eq!(disabled_encoded["features.hooks"], false);
    assert_eq!(disabled_encoded["features.plugins"], false);
    assert_eq!(disabled_encoded["features.skip_host_skill_discovery"], true);
    Ok(())
}
