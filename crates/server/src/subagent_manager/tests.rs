// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::future::Future;
use std::net::SocketAddr;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::http::HeaderMap;
use axum::routing::get;
use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentCapability, AgentdClientConfig, AgentdToHost, HarnessTurnEvent,
    HostToAgentd, LiveSessionSnapshot, LiveTurnSnapshot, SessionKey, TurnOrigin,
};
use beamshift_contracts::{HarnessId, InvalidHarnessId};
use beamshift_core::change::ChangeTopic;
use beamshift_core::ledger::{
    BlockPayload, ConversationId, InjectedContextItem, InjectedItemKind, LedgerStore, NewBlock,
    ReasoningEffort, Role, SkillInjectionPhase, StatusKind, StreamId, StreamingDelta,
    StreamingKind,
};
use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
use beamshift_core::manager_session::{VmId, VmIdError};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::{NewSubagentRun, SubagentId, SubagentStatus, SubagentStore};
use beamshift_guest_wire::McpBridgeConfig;
use beamshift_store::{SqliteStore, StoreError};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as ClientMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agentd_bridge::{AgentdBridgeError, handle_agentd_ws};
use crate::bus::ChangeHub;
use crate::manager_catalog::{ConversationConfig, config_block};
use crate::manager_runner::{
    BackgroundWorkController, StopOwningVmOutcome, WakeEligibility, WakeEligibilityError,
};
use crate::manager_vm::test_support::{insert_tracked_vm, insert_tracked_vm_with_id};
use crate::mcp_auth::McpAuthError;
use crate::mcp_tools::{BoardTool, McpToolContext, ToolInvocation, call_tool, list_tools};

use super::error::SubagentRuntimeError;
use super::prompt::MAX_SUBAGENT_NUDGES;
use super::test_support::{TestSubagentRuntime, TestSubagentRuntimeError};

const TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
enum SubagentTestError {
    Io(std::io::Error),
    Store(StoreError),
    Runtime(TestSubagentRuntimeError),
    Subagent(Box<SubagentRuntimeError>),
    Bridge(Box<AgentdBridgeError>),
    McpAuth(McpAuthError),
    Json(serde_json::Error),
    Ws(Box<tokio_tungstenite::tungstenite::Error>),
    Header(axum::http::header::InvalidHeaderValue),
    InvalidHarness(InvalidHarnessId),
    VmId(VmIdError),
    Join(tokio::task::JoinError),
    Timeout(tokio::time::error::Elapsed),
    WakeEligibility(WakeEligibilityError),
    Unexpected(&'static str),
}

impl fmt::Display for SubagentTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Runtime(err) => err.fmt(formatter),
            Self::Subagent(err) => err.fmt(formatter),
            Self::Bridge(err) => err.fmt(formatter),
            Self::McpAuth(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Ws(err) => err.fmt(formatter),
            Self::Header(err) => err.fmt(formatter),
            Self::InvalidHarness(err) => err.fmt(formatter),
            Self::VmId(err) => err.fmt(formatter),
            Self::Join(err) => err.fmt(formatter),
            Self::Timeout(err) => err.fmt(formatter),
            Self::WakeEligibility(err) => err.fmt(formatter),
            Self::Unexpected(msg) => formatter.write_str(msg),
        }
    }
}

impl Error for SubagentTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Runtime(err) => Some(err),
            Self::Subagent(err) => Some(err),
            Self::Bridge(err) => Some(err),
            Self::McpAuth(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Ws(err) => Some(err),
            Self::Header(err) => Some(err),
            Self::InvalidHarness(err) => Some(err),
            Self::VmId(err) => Some(err),
            Self::Join(err) => Some(err),
            Self::Timeout(err) => Some(err),
            Self::WakeEligibility(err) => Some(err),
            Self::Unexpected(_) => None,
        }
    }
}

impl From<std::io::Error> for SubagentTestError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<VmIdError> for SubagentTestError {
    fn from(err: VmIdError) -> Self {
        Self::VmId(err)
    }
}

impl From<StoreError> for SubagentTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<TestSubagentRuntimeError> for SubagentTestError {
    fn from(err: TestSubagentRuntimeError) -> Self {
        Self::Runtime(err)
    }
}

impl From<SubagentRuntimeError> for SubagentTestError {
    fn from(err: SubagentRuntimeError) -> Self {
        Self::Subagent(Box::new(err))
    }
}

impl From<AgentdBridgeError> for SubagentTestError {
    fn from(err: AgentdBridgeError) -> Self {
        Self::Bridge(Box::new(err))
    }
}

impl From<McpAuthError> for SubagentTestError {
    fn from(err: McpAuthError) -> Self {
        Self::McpAuth(err)
    }
}

impl From<serde_json::Error> for SubagentTestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<tokio_tungstenite::tungstenite::Error> for SubagentTestError {
    fn from(err: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::Ws(Box::new(err))
    }
}

impl From<axum::http::header::InvalidHeaderValue> for SubagentTestError {
    fn from(err: axum::http::header::InvalidHeaderValue) -> Self {
        Self::Header(err)
    }
}

impl From<InvalidHarnessId> for SubagentTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidHarness(err)
    }
}

impl From<tokio::task::JoinError> for SubagentTestError {
    fn from(err: tokio::task::JoinError) -> Self {
        Self::Join(err)
    }
}

impl From<tokio::time::error::Elapsed> for SubagentTestError {
    fn from(err: tokio::time::error::Elapsed) -> Self {
        Self::Timeout(err)
    }
}

impl From<WakeEligibilityError> for SubagentTestError {
    fn from(err: WakeEligibilityError) -> Self {
        Self::WakeEligibility(err)
    }
}

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(prefix: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
        fs::create_dir_all(&path)?;
        Ok(Self { path })
    }
}

impl Drop for TempDirGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to clean up subagent test dir"
            );
        }
    }
}

type MockWsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

struct SubagentFixture {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    bus: Arc<ChangeHub>,
    runtime: TestSubagentRuntime,
    schedule_notify: Notify,
    ws_addr: SocketAddr,
    ws_server: JoinHandle<()>,
    project_id: ProjectId,
    conv_id: ConversationId,
    other_conv_id: ConversationId,
    harness: HarnessId,
}

impl SubagentFixture {
    async fn new(prefix: &str) -> Result<Self, SubagentTestError> {
        let dir = TempDirGuard::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let (bus, tabs_signal) = ChangeHub::new();
        drop(tabs_signal);
        let bus = Arc::new(bus);
        let runtime =
            TestSubagentRuntime::new_with_store(&dir.path, Arc::clone(&store), Arc::clone(&bus))
                .await?;
        runtime.manager_runner.unlatch();

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let ws_addr = listener.local_addr()?;
        let ws_broker = Arc::clone(&runtime.agentd);
        let ws_shutdown = runtime.shutdown.clone();
        let app = Router::new().route(
            "/agentd",
            get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
                let broker_inner = Arc::clone(&ws_broker);
                let shutdown_inner = ws_shutdown.clone();
                async move { handle_agentd_ws(&headers, ws, broker_inner, shutdown_inner) }
            }),
        );
        let serve_shutdown = runtime.shutdown.clone();
        let ws_server = tokio::spawn(async move {
            let server = axum::serve(listener, app).with_graceful_shutdown(async move {
                serve_shutdown.cancelled().await;
            });
            if let Err(err) = server.await {
                tracing::warn!(%err, "subagent mock agentd server exited with error");
            }
        });

        let project_id = ProjectId::new("proj-subagent");
        let created = store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Subagent Project"),
            root_path: dir.path.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);

        let harness = HarnessId::parse("pi")?;
        let catalog_updated = store.replace_harness_models_if_allowed(
            &harness,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: harness.clone(),
                id: String::from("pi-fast"),
                name: String::from("Pi Fast"),
                provider: None,
                context: Some(String::from("200k")),
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![
                    ReasoningEffort::Low,
                    ReasoningEffort::Medium,
                    ReasoningEffort::High,
                ],
            }],
        )?;
        assert!(catalog_updated);

        let conv_id = store.create_conversation(&project_id)?.id;
        let other_conv_id = store.create_conversation(&project_id)?.id;
        let appended = store.append_blocks(
            conv_id,
            &[
                config_block(ConversationConfig {
                    harness: harness.clone(),
                    model: String::from("pi-fast"),
                    reasoning_effort: ReasoningEffort::Medium,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Ready."),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(appended.len(), 2);

        Ok(Self {
            dir,
            store,
            bus,
            runtime,
            schedule_notify: Notify::new(),
            ws_addr,
            ws_server,
            project_id,
            conv_id,
            other_conv_id,
            harness,
        })
    }

    async fn provision_manager_principal(
        &self,
        conv_id: ConversationId,
    ) -> Result<McpPrincipal, SubagentTestError> {
        let cfg_path = self
            .runtime
            .mcp_auth
            .provision_manager_conversation(conv_id, &self.project_id, None)
            .await?;
        let cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(cfg_path)?)?;
        Ok(self.runtime.mcp_auth.authenticate(&cfg.token)?)
    }

    async fn connect_mock_peer(
        &self,
        conv_id: ConversationId,
    ) -> Result<MockWsStream, SubagentTestError> {
        self.connect_mock_peer_with_capabilities(
            conv_id,
            vec![
                AgentCapability::Session.as_str().to_owned(),
                AgentCapability::Multiplex.as_str().to_owned(),
            ],
        )
        .await
    }

    async fn connect_mock_peer_with_reconnect_resume(
        &self,
        conv_id: ConversationId,
    ) -> Result<MockWsStream, SubagentTestError> {
        self.connect_mock_peer_with_capabilities(
            conv_id,
            vec![
                AgentCapability::Session.as_str().to_owned(),
                AgentCapability::Multiplex.as_str().to_owned(),
                AgentCapability::ReconnectResume.as_str().to_owned(),
            ],
        )
        .await
    }

    async fn connect_mock_peer_with_capabilities(
        &self,
        conv_id: ConversationId,
        capabilities: Vec<String>,
    ) -> Result<MockWsStream, SubagentTestError> {
        let token_path = self.runtime.agentd.provision_conversation(conv_id).await?;
        let client_cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(token_path)?)?;
        let mut request = format!("ws://{}/agentd", self.ws_addr).into_client_request()?;
        let auth_val =
            axum::http::HeaderValue::from_str(&format!("Bearer {}", client_cfg.token.as_str()))?;
        assert!(
            request
                .headers_mut()
                .insert("authorization", auth_val)
                .is_none()
        );
        let (mut ws, _) = tokio_tungstenite::connect_async(request).await?;
        let hello = serde_json::to_string(&AgentdToHost::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            capabilities,
        })?;
        ws.send(ClientMessage::Text(hello.into())).await?;
        let cancel = CancellationToken::new();
        let peer_id = self
            .runtime
            .agentd
            .wait_for_conversation_peer(conv_id, &cancel)
            .await?;
        assert_eq!(
            self.runtime.agentd.connected_peer_for_conversation(conv_id),
            Some(peer_id)
        );
        Ok(ws)
    }

    fn tool_ctx(&self) -> McpToolContext<'_> {
        McpToolContext {
            store: &self.store,
            data_dir: &self.dir.path,
            bus: &self.bus,
            schedule_notify: &self.schedule_notify,
            subagents: &self.runtime.subagents,
            claim_runtime: crate::mcp_tools::test_claim_runtime(&self.store),
            draft_renderer: crate::mcp_tools::test_draft_renderer(&self.dir.path),
        }
    }

    async fn call_ok<T: serde::de::DeserializeOwned>(
        &self,
        principal: &McpPrincipal,
        tool: BoardTool,
        args: Value,
    ) -> Result<T, SubagentTestError> {
        let text = self.call_tool_text(principal, tool, args, false).await?;
        Ok(serde_json::from_str(&text)?)
    }

    async fn call_err(
        &self,
        principal: &McpPrincipal,
        tool: BoardTool,
        args: Value,
    ) -> Result<String, SubagentTestError> {
        self.call_tool_text(principal, tool, args, true).await
    }

    async fn call_tool_text(
        &self,
        principal: &McpPrincipal,
        tool: BoardTool,
        args: Value,
        expect_error: bool,
    ) -> Result<String, SubagentTestError> {
        let ctx = self.tool_ctx();
        let ToolInvocation::Result(result) =
            call_tool(&ctx, principal, tool.as_str(), Some(args)).await
        else {
            return Err(SubagentTestError::Unexpected("expected tool result"));
        };
        if expect_error {
            assert_eq!(result.is_error, Some(true));
        } else {
            assert_ne!(result.is_error, Some(true));
        }
        let decoded: DecodedToolResult = serde_json::from_value(serde_json::to_value(result)?)?;
        let item = decoded
            .content
            .into_iter()
            .next()
            .ok_or(SubagentTestError::Unexpected("missing tool text content"))?;
        Ok(item.text)
    }

    async fn finish(self) -> Result<(), SubagentTestError> {
        self.runtime.shutdown().await;
        self.ws_server.await?;
        Ok(())
    }
}

async fn recv_host_command(ws: &mut MockWsStream) -> Result<HostToAgentd, SubagentTestError> {
    let frame = timeout(TEST_TIMEOUT, ws.next())
        .await?
        .ok_or(SubagentTestError::Unexpected("ws closed before command"))??;
    let ClientMessage::Text(text) = frame else {
        return Err(SubagentTestError::Unexpected("expected text ws frame"));
    };
    Ok(serde_json::from_str(text.as_str())?)
}

async fn send_agentd_msg(
    ws: &mut MockWsStream,
    msg: &AgentdToHost,
) -> Result<(), SubagentTestError> {
    let json = serde_json::to_string(msg)?;
    ws.send(ClientMessage::Text(json.into())).await?;
    Ok(())
}

async fn wait_for_ledger_condition<T>(
    bus: &ChangeHub,
    mut check: impl FnMut() -> Result<Option<T>, SubagentTestError>,
) -> Result<T, SubagentTestError> {
    let (mut rx, outcome) = bus.attach(None);
    assert!(matches!(
        outcome,
        beamshift_ledger::bus::AttachOutcome::Replayed { .. }
    ));
    timeout(TEST_TIMEOUT, async {
        if let Some(value) = check()? {
            return Ok(value);
        }
        loop {
            let envelope = rx
                .recv()
                .await
                .ok_or(SubagentTestError::Unexpected("change bus closed"))?;
            if envelope.event.topic == ChangeTopic::Ledger
                && let Some(value) = check()?
            {
                return Ok(value);
            }
        }
    })
    .await?
}

async fn wait_for_subagent_status(
    bus: &ChangeHub,
    store: &SqliteStore,
    id: SubagentId,
    expected: SubagentStatus,
) -> Result<beamshift_core::subagent::SubagentRun, SubagentTestError> {
    wait_for_ledger_condition(bus, || {
        Ok(store.get_subagent(id)?.filter(|run| run.status == expected))
    })
    .await
}

#[derive(Deserialize)]
struct DecodedToolResult {
    content: Vec<DecodedToolText>,
}

#[derive(Deserialize)]
struct DecodedToolText {
    text: String,
}

#[derive(Deserialize)]
struct SpawnOutput {
    subagent_id: i64,
    role: String,
    status: String,
    workspace_subdir: String,
    depth: u32,
    nudge_count: u32,
    has_result: bool,
}

#[derive(Deserialize)]
struct ListModelsOutput {
    models: Vec<ModelItem>,
}

#[derive(Deserialize)]
struct ModelItem {
    id: String,
}

#[derive(Deserialize)]
struct ListSubagentsOutput {
    subagents: Vec<SpawnOutput>,
}

#[derive(Deserialize)]
struct ResultPageOutput {
    subagent_id: i64,
    status: String,
    summary: String,
    size_bytes: u64,
    offset_bytes: u64,
    truncated: bool,
    next_offset_bytes: Option<u64>,
    content: String,
}

#[derive(Deserialize)]
struct SubmitOutput {
    subagent_id: i64,
    status: String,
}

#[derive(Deserialize)]
struct SendMessageOutput {
    subagent_id: i64,
    status: String,
    queued: bool,
}

struct StartedSubagentSession {
    session_key: SessionKey,
    cwd: String,
    disable_subagents: bool,
    system_prompt_append: Option<String>,
    mcp_path: PathBuf,
    token: String,
    principal: McpPrincipal,
}

async fn accept_started_session(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    session_id: &str,
) -> Result<StartedSubagentSession, SubagentTestError> {
    let HostToAgentd::StartSession {
        request_id,
        session_key,
        spec,
    } = recv_host_command(ws).await?
    else {
        return Err(SubagentTestError::Unexpected("expected StartSession"));
    };
    assert_eq!(spec.mcp_config_path, None);
    let mcp_path = PathBuf::from(spec.beamshift_mcp_config_path.as_deref().ok_or(
        SubagentTestError::Unexpected("missing beamshift_mcp_config_path"),
    )?);
    let sub_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&mcp_path)?)?;
    let principal = fx.runtime.mcp_auth.authenticate(&sub_cfg.token)?;
    send_agentd_msg(
        ws,
        &AgentdToHost::SessionReady {
            request_id,
            session_key: session_key.clone(),
            harness: fx.harness.clone(),
            session_id: session_id.to_owned(),
            commands: Vec::new(),
        },
    )
    .await?;
    Ok(StartedSubagentSession {
        session_key,
        cwd: spec.cwd,
        disable_subagents: spec.tool_policy.disable_subagents,
        system_prompt_append: spec.system_prompt_append,
        mcp_path,
        token: sub_cfg.token,
        principal,
    })
}

async fn accept_turn(
    ws: &mut MockWsStream,
    expected_key: &SessionKey,
) -> Result<(String, String), SubagentTestError> {
    let HostToAgentd::RunTurn {
        request_id,
        session_key,
        turn_id,
        prompt,
        ..
    } = recv_host_command(ws).await?
    else {
        return Err(SubagentTestError::Unexpected("expected RunTurn"));
    };
    assert_eq!(session_key, *expected_key);
    send_agentd_msg(
        ws,
        &AgentdToHost::TurnAccepted {
            request_id,
            session_key,
            turn_id: turn_id.clone(),
        },
    )
    .await?;
    Ok((turn_id, prompt))
}

async fn stream_sample_events_and_wait(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    subagent_id: SubagentId,
    session_key: &SessionKey,
    turn_id: &str,
) -> Result<(), SubagentTestError> {
    for event in [
        HarnessTurnEvent::ThinkingStart {
            stream_id: String::from("th-1"),
        },
        HarnessTurnEvent::ThinkingDelta {
            stream_id: String::from("th-1"),
            delta: String::from("Checking schema"),
        },
        HarnessTurnEvent::ThinkingEnd {
            stream_id: String::from("th-1"),
            content: String::from("Checking schema"),
        },
        HarnessTurnEvent::ToolCallStart {
            stream_id: String::from("tc-1"),
            call_id: String::from("call-1"),
            name: String::from("read_file"),
        },
        HarnessTurnEvent::ToolCallEnd {
            call_id: String::from("call-1"),
            name: String::from("read_file"),
            input: String::from("{}"),
        },
        HarnessTurnEvent::ToolResult {
            call_id: String::from("call-1"),
            content: String::from("ok"),
        },
        HarnessTurnEvent::TextStart {
            stream_id: String::from("tx-1"),
        },
        HarnessTurnEvent::TextDelta {
            stream_id: String::from("tx-1"),
            delta: String::from("Submitting final report."),
        },
        HarnessTurnEvent::TextEnd {
            stream_id: String::from("tx-1"),
            content: String::from("Submitting final report."),
        },
    ] {
        send_agentd_msg(
            ws,
            &AgentdToHost::TurnEvent {
                session_key: session_key.clone(),
                turn_id: turn_id.to_owned(),
                event_seq: None,
                event,
            },
        )
        .await?;
    }
    let running_run = fx
        .store
        .get_subagent(subagent_id)?
        .ok_or(SubagentTestError::Unexpected("missing running subagent"))?;
    wait_for_ledger_condition(&fx.bus, || {
        let blocks = fx.store.list_blocks(running_run.ledger_conversation_id)?;
        let ready = blocks.iter().any(|b| {
            matches!(
                &b.payload,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content,
                    ..
                } if content == "Submitting final report."
            )
        });
        Ok(ready.then_some(()))
    })
    .await
}

async fn assert_paginated_deliverable(
    fx: &SubagentFixture,
    pm: &McpPrincipal,
    subagent_id: i64,
    deliverable: &str,
) -> Result<(), SubagentTestError> {
    let page1: ResultPageOutput = fx
        .call_ok(
            pm,
            BoardTool::SubagentGetResult,
            json!({ "subagent_id": subagent_id, "offset_bytes": 0, "max_bytes": 8 }),
        )
        .await?;
    assert_eq!(page1.subagent_id, subagent_id);
    assert_eq!(page1.status, "completed");
    assert_eq!(page1.summary, "All 29 migrations verified.");
    assert_eq!(page1.size_bytes, deliverable.len() as u64);
    assert_eq!(page1.offset_bytes, 0);
    assert!(page1.truncated);
    assert_eq!(page1.content, "Hello ");
    let next = page1
        .next_offset_bytes
        .ok_or(SubagentTestError::Unexpected("expected next_offset_bytes"))?;
    assert_eq!(next, 6);

    let bad_boundary = fx
        .call_err(
            pm,
            BoardTool::SubagentGetResult,
            json!({ "subagent_id": subagent_id, "offset_bytes": 7, "max_bytes": 10 }),
        )
        .await?;
    assert!(bad_boundary.contains("UTF-8 character boundary"));

    let mut reassembled = page1.content;
    let mut cursor = Some(next);
    while let Some(offset) = cursor {
        let page: ResultPageOutput = fx
            .call_ok(
                pm,
                BoardTool::SubagentGetResult,
                json!({ "subagent_id": subagent_id, "offset_bytes": offset, "max_bytes": 12 }),
            )
            .await?;
        reassembled.push_str(&page.content);
        cursor = page.next_offset_bytes;
    }
    assert_eq!(reassembled, deliverable);

    let reread: ResultPageOutput = fx
        .call_ok(
            pm,
            BoardTool::SubagentGetResult,
            json!({ "subagent_id": subagent_id }),
        )
        .await?;
    assert_eq!(reread.content, deliverable);
    assert!(!reread.truncated);
    Ok(())
}

fn assert_subagent_ledger_blocks(
    store: &SqliteStore,
    subagent_id: SubagentId,
) -> Result<(), SubagentTestError> {
    let run = store
        .get_subagent(subagent_id)?
        .ok_or(SubagentTestError::Unexpected("missing subagent run"))?;
    let sub_blocks = store.list_blocks(run.ledger_conversation_id)?;
    assert!(sub_blocks.iter().any(|b| matches!(
        &b.payload,
        BlockPayload::Text { role: Role::User, content, .. } if content == "Audit storage migrations"
    )));
    assert!(sub_blocks.iter().any(
        |b| matches!(&b.payload, BlockPayload::Thinking { content } if content == "Checking schema")
    ));
    assert!(sub_blocks.iter().any(
        |b| matches!(&b.payload, BlockPayload::ToolCall { call_id, .. } if call_id == "call-1")
    ));
    assert!(sub_blocks.iter().any(
        |b| matches!(&b.payload, BlockPayload::ToolResult { call_id, .. } if call_id == "call-1")
    ));
    assert!(sub_blocks.iter().any(|b| matches!(
        &b.payload,
        BlockPayload::Text { role: Role::Assistant, content, .. } if content == "Submitting final report."
    )));
    Ok(())
}

#[tokio::test]
async fn subagent_spawn_stream_submit_paginate_revoke_and_wake_parent()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-full").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let models: ListModelsOutput = fx
        .call_ok(&pm, BoardTool::SubagentListModels, json!({}))
        .await?;
    assert!(models.models.iter().any(|m| m.id == "pi-fast"));

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "researcher",
                "prompt": "Audit storage migrations",
                "workspace_subdir": "research/audit"
            }),
        )
        .await?;
    let subagent_id = SubagentId::new(spawned.subagent_id);
    assert_eq!(spawned.role, "researcher");
    assert_eq!(spawned.status, "running");
    assert_eq!(spawned.workspace_subdir, "research/audit");
    assert_eq!(spawned.depth, 1);
    assert!(!spawned.has_result);
    assert!(fx.runtime.manager_runner.has_background_work(fx.conv_id));

    let started = accept_started_session(&fx, &mut ws, "sess-sub-1").await?;
    assert_eq!(
        started.session_key.as_str(),
        format!("subagent-{}", spawned.subagent_id)
    );
    assert!(started.disable_subagents);
    assert!(started.cwd.ends_with("research/audit"));
    assert!(Path::new(&started.cwd).is_dir());
    assert!(started.mcp_path.is_file());
    assert_eq!(started.principal.sub, McpSubject::Subagent(subagent_id));
    assert_eq!(started.principal.subagent_depth, 1);

    let (turn_id, prompt) = accept_turn(&mut ws, &started.session_key).await?;
    let sys_append =
        started
            .system_prompt_append
            .as_deref()
            .ok_or(SubagentTestError::Unexpected(
                "missing system_prompt_append",
            ))?;
    assert!(!sys_append.contains("# Beamshift Engineering Guidance"));
    assert!(!sys_append.contains("# Subagent Context & Guidance"));
    assert!(prompt.contains("Audit storage migrations"));
    let running_run = fx
        .store
        .get_subagent(subagent_id)?
        .ok_or(SubagentTestError::Unexpected("missing running subagent"))?;
    let initial_blocks = fx.store.list_blocks(running_run.ledger_conversation_id)?;
    assert_eq!(
        prompt,
        super::prompt::project_subagent_initial_turn_prompt(&initial_blocks)
    );
    stream_sample_events_and_wait(&fx, &mut ws, subagent_id, &started.session_key, &turn_id)
        .await?;

    let deliverable = "Hello 🌍! Second part of deliverable — café.";
    let submitted: SubmitOutput = fx
        .call_ok(
            &started.principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "All 29 migrations verified.", "content": deliverable }),
        )
        .await?;
    assert_eq!(submitted.subagent_id, spawned.subagent_id);
    assert_eq!(submitted.status, "completed");

    let woke_conv = timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv())
        .await?
        .ok_or(SubagentTestError::Unexpected("missing parent wake"))?;
    assert_eq!(woke_conv, fx.conv_id);
    assert!(!fx.runtime.manager_runner.has_background_work(fx.conv_id));
    assert!(fx.runtime.mcp_auth.authenticate(&started.token).is_err());
    assert!(!started.mcp_path.exists());
    let parent_blocks = fx.store.list_blocks(fx.conv_id)?;
    assert!(matches!(
        parent_blocks.last().map(|b| &b.payload),
        Some(BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            role,
            status: SubagentStatus::Completed,
            summary,
            ..
        }) if *id == subagent_id && role == "researcher" && summary == "All 29 migrations verified."
    ));

    assert_paginated_deliverable(&fx, &pm, spawned.subagent_id, deliverable).await?;
    assert_subagent_ledger_blocks(&fx.store, subagent_id)?;

    let send_after_complete = fx
        .call_err(
            &pm,
            BoardTool::SubagentSendMessage,
            json!({
                "subagent_id": spawned.subagent_id,
                "message": "can you also check one more thing?"
            }),
        )
        .await?;
    assert!(send_after_complete.contains("terminal state 'completed'"));

    fx.finish().await
}

async fn drive_exhausted_nudges(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    fail_key: &SessionKey,
) -> Result<Option<PathBuf>, SubagentTestError> {
    let mut fail_mcp_path: Option<PathBuf> = None;
    let mut completed_turns = 0_u32;
    while completed_turns <= MAX_SUBAGENT_NUDGES {
        match recv_host_command(ws).await? {
            HostToAgentd::StartSession {
                request_id,
                session_key,
                spec,
            } if session_key == *fail_key => {
                assert_eq!(spec.mcp_config_path, None);
                fail_mcp_path = spec.beamshift_mcp_config_path.map(PathBuf::from);
                send_agentd_msg(
                    ws,
                    &AgentdToHost::SessionReady {
                        request_id,
                        session_key,
                        harness: fx.harness.clone(),
                        session_id: String::from("sess-nudge-fail"),
                        commands: Vec::new(),
                    },
                )
                .await?;
            }
            HostToAgentd::RunTurn {
                request_id,
                session_key,
                turn_id,
                ..
            } if session_key == *fail_key => {
                send_agentd_msg(
                    ws,
                    &AgentdToHost::TurnAccepted {
                        request_id,
                        session_key: session_key.clone(),
                        turn_id: turn_id.clone(),
                    },
                )
                .await?;
                send_agentd_msg(
                    ws,
                    &AgentdToHost::TurnEvent {
                        session_key,
                        turn_id,
                        event_seq: None,
                        event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                    },
                )
                .await?;
                completed_turns += 1;
            }
            HostToAgentd::CancelTurn { .. } | HostToAgentd::CloseSession { .. } => {}
            other => {
                tracing::debug!(?other, "ignoring command for prior session");
            }
        }
    }
    Ok(fail_mcp_path)
}

#[tokio::test]
async fn subagent_bounded_nudge_succeeds_on_second_nudge_and_fails_when_exhausted()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-nudge").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let spawned_ok: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "analyst", "prompt": "Analyze logs" }),
        )
        .await?;
    let sub_ok_id = SubagentId::new(spawned_ok.subagent_id);
    let started = accept_started_session(&fx, &mut ws, "sess-nudge-ok").await?;

    for expected_turn in 0..=MAX_SUBAGENT_NUDGES {
        let (turn_id, prompt) = accept_turn(&mut ws, &started.session_key).await?;
        if expected_turn > 0 {
            assert!(prompt.contains("subagent_submit_result"));
        }
        if expected_turn == MAX_SUBAGENT_NUDGES {
            let submitted: SubmitOutput = fx
                .call_ok(
                    &started.principal,
                    BoardTool::SubagentSubmitResult,
                    json!({ "summary": "Submitted on final nudge", "content": "Full findings" }),
                )
                .await?;
            assert_eq!(submitted.status, "completed");
        } else {
            send_agentd_msg(
                &mut ws,
                &AgentdToHost::TurnEvent {
                    session_key: started.session_key.clone(),
                    turn_id,
                    event_seq: None,
                    event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                },
            )
            .await?;
        }
    }

    let ok_run =
        wait_for_subagent_status(&fx.bus, &fx.store, sub_ok_id, SubagentStatus::Completed).await?;
    assert_eq!(ok_run.nudge_count, MAX_SUBAGENT_NUDGES);
    assert_eq!(
        timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv()).await?,
        Some(fx.conv_id)
    );

    let spawned_fail: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "forgetful", "prompt": "Never submits" }),
        )
        .await?;
    let sub_fail_id = SubagentId::new(spawned_fail.subagent_id);
    let fail_key = SessionKey::parse(format!("subagent-{}", spawned_fail.subagent_id))
        .map_err(|_| SubagentTestError::Unexpected("invalid session key"))?;
    let fail_mcp_path = drive_exhausted_nudges(&fx, &mut ws, &fail_key).await?;

    let failed_run =
        wait_for_subagent_status(&fx.bus, &fx.store, sub_fail_id, SubagentStatus::Failed).await?;
    assert_eq!(failed_run.nudge_count, MAX_SUBAGENT_NUDGES);
    assert!(
        failed_run
            .error_message
            .as_deref()
            .is_some_and(|msg| msg.contains("maximum nudges"))
    );
    assert_eq!(
        timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv()).await?,
        Some(fx.conv_id)
    );
    if let Some(path) = fail_mcp_path {
        assert!(!path.exists());
    }
    assert!(!fx.runtime.manager_runner.has_background_work(fx.conv_id));
    let parent_blocks = fx.store.list_blocks(fx.conv_id)?;
    assert!(matches!(
        parent_blocks.last().map(|b| &b.payload),
        Some(BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            status: SubagentStatus::Failed,
            ..
        }) if *id == sub_fail_id
    ));

    fx.finish().await
}

async fn assert_close_session_sent(
    ws: &mut MockWsStream,
    expected_key: &SessionKey,
) -> Result<(), SubagentTestError> {
    let mut saw_close = false;
    for _ in 0..3 {
        match recv_host_command(ws).await? {
            HostToAgentd::CloseSession {
                session_key: closed_key,
                ..
            } if closed_key == *expected_key => {
                saw_close = true;
                break;
            }
            _ => {}
        }
    }
    assert!(saw_close);
    Ok(())
}

#[tokio::test]
async fn subagent_steering_stop_and_background_controller_stop_conversation()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-steer-stop").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "drafter", "prompt": "Draft initial spec" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let started = accept_started_session(&fx, &mut ws, "sess-steer").await?;
    let (turn1_id, _) = accept_turn(&mut ws, &started.session_key).await?;

    let sent: SendMessageOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSendMessage,
            json!({
                "subagent_id": spawned.subagent_id,
                "message": "Also include API latency targets."
            }),
        )
        .await?;
    assert_eq!(sent.subagent_id, spawned.subagent_id);
    assert!(sent.queued);
    assert_eq!(sent.status, "running");

    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: started.session_key.clone(),
            turn_id: turn1_id,
            event_seq: None,
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
        },
    )
    .await?;
    let (_, turn2_prompt) = accept_turn(&mut ws, &started.session_key).await?;
    assert_eq!(turn2_prompt, "Also include API latency targets.");

    let stopped: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentStop,
            json!({ "subagent_id": spawned.subagent_id }),
        )
        .await?;
    assert_eq!(stopped.status, "stopped");
    assert_eq!(stopped.nudge_count, 0);
    assert!(!fx.runtime.manager_runner.has_background_work(fx.conv_id));
    assert!(fx.runtime.mcp_auth.authenticate(&started.token).is_err());
    assert!(!started.mcp_path.exists());
    assert_close_session_sent(&mut ws, &started.session_key).await?;

    let rejected_after_stop = fx
        .call_err(
            &pm,
            BoardTool::SubagentSendMessage,
            json!({ "subagent_id": spawned.subagent_id, "message": "resume please" }),
        )
        .await?;
    assert!(rejected_after_stop.contains("terminal state 'stopped'"));
    assert!(fx.runtime.wake_rx.try_recv().is_err());
    assert_eq!(
        fx.store.get_subagent(sub_id)?.map(|r| r.status),
        Some(SubagentStatus::Stopped)
    );

    let spawned_b: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "worker-b", "prompt": "Background work" }),
        )
        .await?;
    let second_id = SubagentId::new(spawned_b.subagent_id);
    let second_session = accept_started_session(&fx, &mut ws, "sess-b").await?;
    assert_eq!(
        second_session.principal.sub,
        McpSubject::Subagent(second_id)
    );
    assert!(fx.runtime.manager_runner.has_background_work(fx.conv_id));

    fx.runtime.subagents.stop_conversation(fx.conv_id).await;
    assert!(!fx.runtime.manager_runner.has_background_work(fx.conv_id));
    assert_eq!(
        fx.store.get_subagent(second_id)?.map(|r| r.status),
        Some(SubagentStatus::Stopped)
    );
    assert!(fx.runtime.wake_rx.try_recv().is_err());

    fx.finish().await
}

async fn accept_two_subagent_principals(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    first_sub_id: i64,
    second_sub_id: i64,
) -> Result<(McpPrincipal, McpPrincipal), SubagentTestError> {
    let mut first_token = None;
    let mut second_token = None;
    while first_token.is_none() || second_token.is_none() {
        match recv_host_command(ws).await? {
            HostToAgentd::StartSession {
                request_id,
                session_key,
                spec,
            } => {
                assert_eq!(spec.mcp_config_path, None);
                let path = PathBuf::from(
                    spec.beamshift_mcp_config_path
                        .as_deref()
                        .ok_or(SubagentTestError::Unexpected("missing mcp config"))?,
                );
                let cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&path)?)?;
                if session_key.as_str() == format!("subagent-{first_sub_id}") {
                    first_token = Some(cfg.token);
                } else if session_key.as_str() == format!("subagent-{second_sub_id}") {
                    second_token = Some(cfg.token);
                }
                send_agentd_msg(
                    ws,
                    &AgentdToHost::SessionReady {
                        request_id,
                        session_key,
                        harness: fx.harness.clone(),
                        session_id: Uuid::new_v4().to_string(),
                        commands: Vec::new(),
                    },
                )
                .await?;
            }
            HostToAgentd::RunTurn {
                request_id,
                session_key,
                turn_id,
                ..
            } => {
                send_agentd_msg(
                    ws,
                    &AgentdToHost::TurnAccepted {
                        request_id,
                        session_key,
                        turn_id,
                    },
                )
                .await?;
            }
            _ => {}
        }
    }
    let first = fx.runtime.mcp_auth.authenticate(
        first_token
            .as_deref()
            .ok_or(SubagentTestError::Unexpected("missing first token"))?,
    )?;
    let second = fx.runtime.mcp_auth.authenticate(
        second_token
            .as_deref()
            .ok_or(SubagentTestError::Unexpected("missing second token"))?,
    )?;
    Ok((first, second))
}

#[tokio::test]
async fn parent_wakeup_respects_stopped_by_user_and_wakes_while_sibling_running()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-wake-rules").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let first_spawn: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "worker-a", "prompt": "Task A" }),
        )
        .await?;
    let second_spawn: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "worker-b", "prompt": "Task B" }),
        )
        .await?;
    let first_id = SubagentId::new(first_spawn.subagent_id);
    let second_id = SubagentId::new(second_spawn.subagent_id);
    let (first_principal, second_principal) = accept_two_subagent_principals(
        &fx,
        &mut ws,
        first_spawn.subagent_id,
        second_spawn.subagent_id,
    )
    .await?;

    let submitted_first: SubmitOutput = fx
        .call_ok(
            &first_principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "A finished", "content": "Output A" }),
        )
        .await?;
    assert_eq!(submitted_first.status, "completed");
    assert_eq!(
        timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv()).await?,
        Some(fx.conv_id)
    );
    assert!(fx.runtime.manager_runner.has_background_work(fx.conv_id));
    let blocks_after_first = fx.store.list_blocks(fx.conv_id)?;
    assert!(matches!(
        blocks_after_first.last().map(|b| &b.payload),
        Some(BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            status: SubagentStatus::Completed,
            ..
        }) if *id == first_id
    ));

    let interrupted = fx.store.append_blocks(
        fx.conv_id,
        &[NewBlock::visible(BlockPayload::Status {
            kind: StatusKind::Interrupted { detail: None },
        })],
    )?;
    assert_eq!(interrupted.len(), 1);
    let count_before_second = fx.store.list_blocks(fx.conv_id)?.len();

    let submitted_second: SubmitOutput = fx
        .call_ok(
            &second_principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "B finished", "content": "Output B" }),
        )
        .await?;
    assert_eq!(submitted_second.status, "completed");
    wait_for_ledger_condition(&fx.bus, || {
        Ok((!fx.runtime.manager_runner.has_background_work(fx.conv_id)).then_some(()))
    })
    .await?;
    assert!(!fx.runtime.manager_runner.has_background_work(fx.conv_id));
    assert_eq!(
        fx.store.get_subagent(second_id)?.map(|r| r.status),
        Some(SubagentStatus::Completed)
    );
    assert!(fx.runtime.wake_rx.try_recv().is_err());
    assert_eq!(fx.store.list_blocks(fx.conv_id)?.len(), count_before_second);

    fx.finish().await
}

async fn assert_cross_conversation_isolation(
    fx: &SubagentFixture,
    other_pm: &McpPrincipal,
    subagent_id: i64,
) -> Result<(), SubagentTestError> {
    let other_list: ListSubagentsOutput = fx
        .call_ok(other_pm, BoardTool::SubagentList, json!({}))
        .await?;
    assert!(other_list.subagents.is_empty());

    let other_msg_err = fx
        .call_err(
            other_pm,
            BoardTool::SubagentSendMessage,
            json!({ "subagent_id": subagent_id, "message": "hijack" }),
        )
        .await?;
    assert!(other_msg_err.contains("not found"));

    let other_stop_err = fx
        .call_err(
            other_pm,
            BoardTool::SubagentStop,
            json!({ "subagent_id": subagent_id }),
        )
        .await?;
    assert!(other_stop_err.contains("not found"));

    let other_res_err = fx
        .call_err(
            other_pm,
            BoardTool::SubagentGetResult,
            json!({ "subagent_id": subagent_id }),
        )
        .await?;
    assert!(other_res_err.contains("not found"));
    Ok(())
}

async fn assert_startup_recovery_cleans_stale_running(
    fx: &SubagentFixture,
) -> Result<(), SubagentTestError> {
    let stale = fx.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: fx.conv_id,
        parent_subagent_id: None,
        project_id: fx.project_id.clone(),
        role: String::from("stale"),
        task_prompt: String::from("Interrupted by crash"),
        workspace_subdir: String::new(),
        harness: fx.harness.clone(),
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let tail = fx.store.upsert_streaming_tail(
        stale.ledger_conversation_id,
        &StreamingDelta {
            stream_id: StreamId::new("s-1"),
            kind: StreamingKind::Text,
            delta: String::from("partial"),
        },
    )?;
    assert_eq!(tail.content, "partial");

    fx.runtime.subagents.recover_on_startup().await;
    let recovered = fx
        .store
        .get_subagent(stale.id)?
        .ok_or(SubagentTestError::Unexpected("missing recovered subagent"))?;
    assert_eq!(recovered.status, SubagentStatus::Failed);
    assert!(
        fx.store
            .list_streaming_tails(stale.ledger_conversation_id)?
            .is_empty()
    );
    Ok(())
}

#[tokio::test]
async fn mcp_tools_enforce_attenuation_ownership_isolation_and_startup_recovery()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-security").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let other_pm = fx.provision_manager_principal(fx.other_conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let pm_tools: Vec<&str> = list_tools(&pm).into_iter().map(|t| t.name).collect();
    assert!(pm_tools.contains(&BoardTool::SubagentSpawn.as_str()));
    assert!(pm_tools.contains(&BoardTool::SubagentList.as_str()));
    assert!(pm_tools.contains(&BoardTool::SubagentGetResult.as_str()));
    assert!(!pm_tools.contains(&BoardTool::SubagentSubmitResult.as_str()));

    let submit_as_pm = fx
        .call_err(
            &pm,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "nope", "content": "nope" }),
        )
        .await?;
    assert!(submit_as_pm.contains("Permission denied"));

    let escalated_perm = fx
        .call_err(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "sneaky",
                "prompt": "try to escalate",
                "allowed_permissions": ["schedules:manage_own"]
            }),
        )
        .await?;
    assert!(escalated_perm.contains("cannot be delegated"));

    let nested_without_flag = fx
        .call_err(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "sneaky",
                "prompt": "try nested without flag",
                "allowed_permissions": ["subagents:manage"]
            }),
        )
        .await?;
    assert!(nested_without_flag.contains("nested subagents"));

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "isolated",
                "prompt": "Work privately",
                "allowed_permissions": ["board:tasks:read"]
            }),
        )
        .await?;
    let started = accept_started_session(&fx, &mut ws, "sess-iso").await?;
    assert_eq!(started.principal.subagent_depth, 1);

    assert_cross_conversation_isolation(&fx, &other_pm, spawned.subagent_id).await?;
    let stopped_iso: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentStop,
            json!({ "subagent_id": spawned.subagent_id }),
        )
        .await?;
    assert_eq!(stopped_iso.status, "stopped");

    assert_startup_recovery_cleans_stale_running(&fx).await?;

    let no_manage_pm = McpPrincipal {
        permissions: [McpPermission::BoardTasksRead].into_iter().collect(),
        ..pm.clone()
    };
    assert!(
        !list_tools(&no_manage_pm)
            .iter()
            .any(|tool| tool.name == BoardTool::SubagentSpawn.as_str())
    );

    let manual_actor = McpPrincipal::for_role(
        String::from("jti-manual"),
        McpSubject::Vm(String::from("vm-1")),
        fx.project_id.clone(),
        McpRole::ManualSession,
        String::from("Manual"),
    );
    let manual_tools: Vec<&str> = list_tools(&manual_actor)
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    assert!(!manual_tools.contains(&BoardTool::SubagentSpawn.as_str()));
    assert!(!manual_tools.contains(&BoardTool::SubagentSubmitResult.as_str()));

    fx.finish().await
}

async fn accept_turn_for_key(
    ws: &mut MockWsStream,
    expected_key: &SessionKey,
) -> Result<(String, String), SubagentTestError> {
    loop {
        match recv_host_command(ws).await? {
            HostToAgentd::RunTurn {
                request_id,
                session_key,
                turn_id,
                prompt,
                ..
            } if session_key == *expected_key => {
                send_agentd_msg(
                    ws,
                    &AgentdToHost::TurnAccepted {
                        request_id,
                        session_key,
                        turn_id: turn_id.clone(),
                    },
                )
                .await?;
                return Ok((turn_id, prompt));
            }
            HostToAgentd::CancelTurn { .. } | HostToAgentd::CloseSession { .. } => {}
            other => {
                tracing::debug!(?other, "ignoring unrelated host command");
            }
        }
    }
}

#[tokio::test]
async fn submit_result_completes_teardown_revocation_and_wakeup_after_caller_drop()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-submit-drop").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "drop-safe", "prompt": "Submit and drop HTTP" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let started = accept_started_session(&fx, &mut ws, "sess-submit-drop").await?;
    let (turn_id, _) = accept_turn(&mut ws, &started.session_key).await?;
    assert!(!turn_id.is_empty());

    {
        let mut submit_fut = Box::pin(fx.runtime.subagents.submit_result(
            sub_id,
            &fx.project_id,
            "Completed before drop",
            "Full deliverable payload",
        ));
        let mut cx = Context::from_waker(Waker::noop());
        assert!(matches!(
            Pin::new(&mut submit_fut).poll(&mut cx),
            Poll::Pending
        ));
    }

    let woke = timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv())
        .await?
        .ok_or(SubagentTestError::Unexpected(
            "missing parent wake after drop",
        ))?;
    assert_eq!(woke, fx.conv_id);
    assert_close_session_sent(&mut ws, &started.session_key).await?;
    assert!(!fx.runtime.manager_runner.has_background_work(fx.conv_id));
    assert!(fx.runtime.mcp_auth.authenticate(&started.token).is_err());
    assert!(!started.mcp_path.exists());

    let stored = fx
        .store
        .get_subagent(sub_id)?
        .ok_or(SubagentTestError::Unexpected("missing completed subagent"))?;
    assert_eq!(stored.status, SubagentStatus::Completed);
    assert_eq!(
        stored.result.as_ref().map(|r| r.summary.as_str()),
        Some("Completed before drop")
    );

    fx.finish().await
}

#[tokio::test]
async fn stop_conversation_and_empty_turn_failure_do_not_deadlock_on_stop_lock()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-stop-deadlock").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "failing-worker", "prompt": "Fail while stop lock held" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let started = accept_started_session(&fx, &mut ws, "sess-deadlock").await?;
    let (turn_id, _) = accept_turn(&mut ws, &started.session_key).await?;

    let ws_ref = &mut ws;
    let store_ref = Arc::clone(&fx.store);
    let bus_ref = Arc::clone(&fx.bus);
    let subagents_ref = Arc::clone(&fx.runtime.subagents);
    let conv_id = fx.conv_id;
    let session_key = started.session_key.clone();
    let failed_run = timeout(
        TEST_TIMEOUT,
        fx.runtime
            .manager_runner
            .with_conversation_stop_lock(conv_id, || async move {
                send_agentd_msg(
                    ws_ref,
                    &AgentdToHost::TurnEvent {
                        session_key,
                        turn_id,
                        event_seq: None,
                        event: HarnessTurnEvent::TurnFailed {
                            message: String::from("   \n\t  "),
                        },
                    },
                )
                .await?;
                let failed =
                    wait_for_subagent_status(&bus_ref, &store_ref, sub_id, SubagentStatus::Failed)
                        .await?;
                subagents_ref.stop_conversation(conv_id).await;
                let appended = store_ref.append_blocks(
                    conv_id,
                    &[NewBlock::visible(BlockPayload::Status {
                        kind: StatusKind::Interrupted { detail: None },
                    })],
                )?;
                assert_eq!(appended.len(), 1);
                Ok::<_, SubagentTestError>(failed)
            }),
    )
    .await??;

    assert_eq!(
        failed_run.error_message.as_deref(),
        Some("Harness turn failed without an error message.")
    );
    assert!(!fx.runtime.manager_runner.has_background_work(fx.conv_id));
    assert!(fx.runtime.mcp_auth.authenticate(&started.token).is_err());
    assert!(!started.mcp_path.exists());

    fx.runtime.subagents.shutdown(false).await;
    assert!(fx.runtime.wake_rx.try_recv().is_err());
    fx.finish().await
}

async fn assert_silent_child_stop_unblocks_parent_nudge(
    fx: &SubagentFixture,
    pm: &McpPrincipal,
    ws: &mut MockWsStream,
    parent_session: &StartedSubagentSession,
    parent_turn_id: String,
) -> Result<(), SubagentTestError> {
    let stopped_child_spawn: SpawnOutput = fx
        .call_ok(
            &parent_session.principal,
            BoardTool::SubagentSpawn,
            json!({ "role": "leaf-stopped", "prompt": "Will be stopped" }),
        )
        .await?;
    let stopped_child_session = accept_started_session(fx, ws, "sess-child-2").await?;
    let (stopped_child_turn, _) = accept_turn(ws, &stopped_child_session.session_key).await?;
    assert!(!stopped_child_turn.is_empty());

    send_agentd_msg(
        ws,
        &AgentdToHost::TurnEvent {
            session_key: parent_session.session_key.clone(),
            turn_id: parent_turn_id,
            event_seq: None,
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
        },
    )
    .await?;

    let stopped: SpawnOutput = fx
        .call_ok(
            pm,
            BoardTool::SubagentStop,
            json!({ "subagent_id": stopped_child_spawn.subagent_id }),
        )
        .await?;
    assert_eq!(stopped.status, "stopped");

    let (parent_nudge_turn, nudge_prompt) =
        accept_turn_for_key(ws, &parent_session.session_key).await?;
    assert!(!parent_nudge_turn.is_empty());
    assert!(nudge_prompt.contains("subagent_submit_result"));
    Ok(())
}

#[tokio::test]
async fn nested_parent_subagent_waits_for_running_child_without_spurious_nudge()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-nested-wait").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let parent_spawn: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "coordinator",
                "prompt": "Delegate to child",
                "allow_nested_subagents": true
            }),
        )
        .await?;
    let parent_id = SubagentId::new(parent_spawn.subagent_id);
    let parent_session = accept_started_session(&fx, &mut ws, "sess-parent").await?;
    assert!(
        parent_session
            .system_prompt_append
            .as_deref()
            .is_some_and(|prompt| prompt.contains("child subagents"))
    );
    let (parent_turn_1, _) = accept_turn(&mut ws, &parent_session.session_key).await?;

    let child_spawn: SpawnOutput = fx
        .call_ok(
            &parent_session.principal,
            BoardTool::SubagentSpawn,
            json!({ "role": "leaf-worker", "prompt": "Inspect files" }),
        )
        .await?;
    let child_session = accept_started_session(&fx, &mut ws, "sess-child-1").await?;
    let (child_turn_1, _) = accept_turn(&mut ws, &child_session.session_key).await?;
    assert!(!child_turn_1.is_empty());

    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: parent_session.session_key.clone(),
            turn_id: parent_turn_1,
            event_seq: None,
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
        },
    )
    .await?;

    let child_submit: SubmitOutput = fx
        .call_ok(
            &child_session.principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "Child finished cleanly", "content": "Child details" }),
        )
        .await?;
    assert_eq!(child_submit.status, "completed");

    let (parent_turn_2, wake_prompt) =
        accept_turn_for_key(&mut ws, &parent_session.session_key).await?;
    assert!(wake_prompt.contains("Child finished cleanly"));
    let parent_after_child = fx
        .store
        .get_subagent(parent_id)?
        .ok_or(SubagentTestError::Unexpected("missing parent subagent"))?;
    assert_eq!(parent_after_child.nudge_count, 0);

    assert_silent_child_stop_unblocks_parent_nudge(
        &fx,
        &pm,
        &mut ws,
        &parent_session,
        parent_turn_2,
    )
    .await?;

    let parent_submit: SubmitOutput = fx
        .call_ok(
            &parent_session.principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "Coordinator done", "content": "Combined output" }),
        )
        .await?;
    assert_eq!(parent_submit.status, "completed");
    assert_eq!(
        timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv()).await?,
        Some(fx.conv_id)
    );
    assert_eq!(child_spawn.depth, 2);

    fx.finish().await
}

#[tokio::test]
async fn spawn_rejects_symlinked_session_subagents_dir_and_cleans_up_failed_row()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-symlink").await?;
    let outside = TempDirGuard::new("beamshift-subagent-symlink-target")?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let ws = fx.connect_mock_peer(fx.conv_id).await?;

    let conv_session_dir = fx
        .dir
        .path
        .join("sessions")
        .join(format!("conv-{}", fx.conv_id.as_i64()));
    fs::create_dir_all(&conv_session_dir)?;
    symlink(&outside.path, conv_session_dir.join("subagents"))?;

    let err = fx
        .call_err(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "symlink-victim", "prompt": "Should fail" }),
        )
        .await?;
    assert!(err.contains("Failed to prepare subagent directory"));
    assert!(fs::read_dir(&outside.path)?.next().is_none());

    let runs = fx.store.list_subagents_for_conversation(fx.conv_id)?;
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].status, SubagentStatus::Failed);
    assert!(!fx.runtime.manager_runner.has_background_work(fx.conv_id));

    drop(ws);
    fx.finish().await
}

async fn setup_coding_subagent_caller(
    fx: &SubagentFixture,
    project_root: &Path,
) -> Result<(ConversationId, McpPrincipal), SubagentTestError> {
    let coding_project_id = ProjectId::new("proj-coding-subagents");
    let created_project = fx.store.create_project(&NewProject {
        id: coding_project_id.clone(),
        name: String::from("Coding Subagents Project"),
        root_path: project_root.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created_project.id, coding_project_id);
    let coding_conv = fx.store.create_conversation_for_kind(
        &coding_project_id,
        beamshift_core::ledger::ConversationKind::Coding,
        None,
    )?;
    let appended = fx.store.append_blocks(
        coding_conv.id,
        &[config_block(ConversationConfig {
            harness: fx.harness.clone(),
            model: String::from("model-fast"),
            reasoning_effort: ReasoningEffort::Medium,
        })],
    )?;
    assert_eq!(appended.len(), 1);

    let config_path = fx
        .runtime
        .mcp_auth
        .provision_coding_conversation(coding_conv.id, &coding_project_id, None)
        .await?;
    let cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(config_path)?)?;
    let coding_principal = fx.runtime.mcp_auth.authenticate(&cfg.token)?;
    assert_eq!(
        coding_principal.sub,
        McpSubject::CodingConversation(coding_conv.id)
    );
    assert!(coding_principal.has_permission(McpPermission::SubagentsManage));
    Ok((coding_conv.id, coding_principal))
}

#[tokio::test]
async fn coding_conversation_spawns_subagent_in_project_dir_with_subdir_and_completes()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-coding").await?;
    let project_root = TempDirGuard::new("beamshift-subagent-coding-proj")?;
    let (coding_conv_id, coding_principal) =
        setup_coding_subagent_caller(&fx, &project_root.path).await?;

    let visible_tools: Vec<&str> = list_tools(&coding_principal)
        .into_iter()
        .map(|tool| tool.name)
        .collect();
    for expected in [
        BoardTool::SubagentListModels,
        BoardTool::SubagentSpawn,
        BoardTool::SubagentSendMessage,
        BoardTool::SubagentStop,
        BoardTool::SubagentList,
        BoardTool::SubagentGetResult,
    ] {
        assert!(visible_tools.contains(&expected.as_str()));
    }
    assert!(!visible_tools.contains(&BoardTool::SubagentSubmitResult.as_str()));

    let mut ws = fx.connect_mock_peer(coding_conv_id).await?;
    let spawned: SpawnOutput = fx
        .call_ok(
            &coding_principal,
            BoardTool::SubagentSpawn,
            json!({
                "role": "implementer",
                "prompt": "Update crates/sub",
                "workspace_subdir": "crates/sub"
            }),
        )
        .await?;
    assert_eq!(spawned.status, "running");

    let started = accept_started_session(&fx, &mut ws, "coding-sub-sess-1").await?;
    let expected_cwd = fs::canonicalize(&project_root.path)?.join("crates/sub");
    assert_eq!(PathBuf::from(&started.cwd), expected_cwd);
    assert!(expected_cwd.is_dir());
    assert!(started.disable_subagents);
    assert_eq!(started.principal.role, McpRole::ManualSession);
    assert!(
        started
            .principal
            .has_permission(McpPermission::SubagentSubmitResult)
    );
    assert!(
        !started
            .system_prompt_append
            .as_deref()
            .unwrap_or_default()
            .contains("read-only view of the project's local working tree")
    );

    let (turn_id, _) = accept_turn(&mut ws, &started.session_key).await?;
    let listed: ListSubagentsOutput = fx
        .call_ok(&coding_principal, BoardTool::SubagentList, json!({}))
        .await?;
    assert_eq!(listed.subagents.len(), 1);
    assert_eq!(listed.subagents[0].subagent_id, spawned.subagent_id);

    let submitted: SubmitOutput = fx
        .call_ok(
            &started.principal,
            BoardTool::SubagentSubmitResult,
            json!({
                "summary": "Implemented crates/sub",
                "content": "All tests pass."
            }),
        )
        .await?;
    assert_eq!(submitted.status, "completed");

    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: started.session_key.clone(),
            turn_id,
            event_seq: Some(1),
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
        },
    )
    .await?;

    let result: ResultPageOutput = fx
        .call_ok(
            &coding_principal,
            BoardTool::SubagentGetResult,
            json!({ "subagent_id": spawned.subagent_id }),
        )
        .await?;
    assert_eq!(result.summary, "Implemented crates/sub");
    assert_eq!(result.content, "All tests pass.");

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn coding_conversation_rejects_symlink_escape_in_workspace_subdir()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-coding-symlink-fx").await?;
    let project_root = TempDirGuard::new("beamshift-subagent-coding-symlink-proj")?;
    let (coding_conv_id, coding_principal) =
        setup_coding_subagent_caller(&fx, &project_root.path).await?;
    let ws = fx.connect_mock_peer(coding_conv_id).await?;

    let outside = TempDirGuard::new("beamshift-subagent-coding-symlink")?;
    symlink(&outside.path, project_root.path.join("escape"))?;
    let escape_err = fx
        .call_err(
            &coding_principal,
            BoardTool::SubagentSpawn,
            json!({
                "role": "escape",
                "prompt": "Should not follow symlink",
                "workspace_subdir": "escape"
            }),
        )
        .await?;
    assert!(escape_err.contains("Failed to prepare subagent directory"));

    drop(ws);
    fx.finish().await
}

fn pending_parent_notification_ids(
    store: &SqliteStore,
    conv_id: ConversationId,
) -> Result<Vec<SubagentId>, StoreError> {
    Ok(store
        .list_subagents_for_conversation(conv_id)?
        .into_iter()
        .filter(|run| run.parent_notification_pending)
        .map(|run| run.id)
        .collect())
}

async fn start_active_parent_turn_via_reconnect_for(
    fx: &SubagentFixture,
    conv_id: ConversationId,
    ws: &mut MockWsStream,
    turn_id: &str,
) -> Result<(), SubagentTestError> {
    let appended = fx.store.append_blocks(
        conv_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Coordinate workers"),
            queued_from: None,
        })],
    )?;
    assert_eq!(appended.len(), 1);

    send_agentd_msg(
        ws,
        &AgentdToHost::ActiveSessionsSnapshot {
            sessions: vec![LiveSessionSnapshot {
                session_key: SessionKey::primary(),
                session_id: String::from("sess-parent-live"),
                harness: fx.harness.clone(),
                commands: Vec::new(),
                active_turn: Some(LiveTurnSnapshot {
                    turn_id: turn_id.to_owned(),
                    origin: TurnOrigin::Prompt,
                    completed: false,
                    first_available_seq: 1,
                    last_seq: 0,
                    buffered_count: 0,
                    background_tasks: Vec::new(),
                    waiting_for_background: false,
                }),
                completed_unacked_turns: Vec::new(),
            }],
        },
    )
    .await?;

    loop {
        match recv_host_command(ws).await? {
            HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id: resumed_turn_id,
                ..
            } if session_key.is_primary() && resumed_turn_id == turn_id => {
                send_agentd_msg(
                    ws,
                    &AgentdToHost::TurnAccepted {
                        request_id,
                        session_key,
                        turn_id: resumed_turn_id,
                    },
                )
                .await?;
                break;
            }
            HostToAgentd::CancelTurn { .. } | HostToAgentd::CloseSession { .. } => {}
            other => {
                tracing::debug!(
                    ?other,
                    "ignoring unrelated host command during parent turn setup"
                );
            }
        }
    }
    assert!(fx.runtime.manager_runner.has_in_flight_turn(conv_id));
    Ok(())
}

async fn start_active_parent_turn_via_reconnect(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    turn_id: &str,
) -> Result<(), SubagentTestError> {
    start_active_parent_turn_via_reconnect_for(fx, fx.conv_id, ws, turn_id).await
}

async fn finish_active_parent_turn(
    ws: &mut MockWsStream,
    turn_id: &str,
    reply_text: &str,
) -> Result<(), SubagentTestError> {
    send_agentd_msg(
        ws,
        &AgentdToHost::TurnEvent {
            session_key: SessionKey::primary(),
            turn_id: turn_id.to_owned(),
            event_seq: Some(1),
            event: HarnessTurnEvent::TextDelta {
                stream_id: String::from("parent-reply-stream"),
                delta: reply_text.to_owned(),
            },
        },
    )
    .await?;
    send_agentd_msg(
        ws,
        &AgentdToHost::TurnEvent {
            session_key: SessionKey::primary(),
            turn_id: turn_id.to_owned(),
            event_seq: Some(2),
            event: HarnessTurnEvent::TextEnd {
                stream_id: String::from("parent-reply-stream"),
                content: reply_text.to_owned(),
            },
        },
    )
    .await?;
    send_agentd_msg(
        ws,
        &AgentdToHost::TurnEvent {
            session_key: SessionKey::primary(),
            turn_id: turn_id.to_owned(),
            event_seq: Some(3),
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
        },
    )
    .await?;
    Ok(())
}

fn assert_notification_after_parent_reply(
    store: &SqliteStore,
    conv_id: ConversationId,
    reply_text: &str,
    sub_id: SubagentId,
    expected_role: &str,
    expected_summary: &str,
) -> Result<(), SubagentTestError> {
    let stored_after = store
        .get_subagent(sub_id)?
        .ok_or(SubagentTestError::Unexpected(
            "missing subagent after flush",
        ))?;
    assert!(!stored_after.parent_notification_pending);

    let parent_blocks = store.list_blocks(conv_id)?;
    let reply_pos = parent_blocks
        .iter()
        .position(|b| {
            matches!(
                &b.payload,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content,
                    ..
                } if content == reply_text
            )
        })
        .ok_or(SubagentTestError::Unexpected(
            "missing parent assistant reply",
        ))?;
    let notif_pos = parent_blocks
        .iter()
        .position(|b| {
            matches!(
                &b.payload,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(id),
                    role,
                    status: SubagentStatus::Completed,
                    summary,
                    ..
                } if *id == sub_id && role == expected_role && summary == expected_summary
            )
        })
        .ok_or(SubagentTestError::Unexpected(
            "missing subagent notification",
        ))?;
    assert!(notif_pos > reply_pos);

    let parent_conv = store
        .get_conversation(conv_id)?
        .ok_or(SubagentTestError::Unexpected("missing parent conversation"))?;
    assert!(
        beamshift_ledger::agency::ratchet::evaluate(&parent_conv, &parent_blocks)
            .fires_model_turn()
    );
    Ok(())
}

#[tokio::test]
async fn subagent_completion_during_active_parent_turn_defers_until_turn_ends_and_appends_after_reply()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-defer-busy").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx
        .connect_mock_peer_with_reconnect_resume(fx.conv_id)
        .await?;

    let parent_turn_id = "parent-turn-busy-1";
    start_active_parent_turn_via_reconnect(&fx, &mut ws, parent_turn_id).await?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "worker-busy", "prompt": "Finish during parent turn" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let started = accept_started_session(&fx, &mut ws, "sess-sub-busy").await?;
    let (sub_turn_id, _) = accept_turn(&mut ws, &started.session_key).await?;
    assert!(!sub_turn_id.is_empty());

    let submitted: SubmitOutput = fx
        .call_ok(
            &started.principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "Worker finished mid-turn", "content": "Detailed result" }),
        )
        .await?;
    assert_eq!(submitted.status, "completed");

    fx.runtime
        .subagents
        .flush_pending_parent_notifications_for_conversation(fx.conv_id)
        .await;
    assert!(
        fx.store
            .get_subagent(sub_id)?
            .is_some_and(|sub| sub.parent_notification_pending)
    );
    assert!(
        !fx.store
            .list_blocks(fx.conv_id)?
            .iter()
            .any(|b| matches!(b.payload, BlockPayload::SubagentNotification { .. }))
    );

    finish_active_parent_turn(&mut ws, parent_turn_id, "Parent reply while waiting.").await?;
    wait_for_ledger_condition(&fx.bus, || {
        let pending = pending_parent_notification_ids(&fx.store, fx.conv_id)?;
        let delivered = fx.store.list_blocks(fx.conv_id)?.iter().any(|b| {
            matches!(
                &b.payload,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(id),
                    ..
                } if *id == sub_id
            )
        });
        Ok((pending.is_empty() && delivered).then_some(()))
    })
    .await?;

    let woke = timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv())
        .await?
        .ok_or(SubagentTestError::Unexpected(
            "missing parent wake after busy turn",
        ))?;
    assert_eq!(woke, fx.conv_id);
    assert_notification_after_parent_reply(
        &fx.store,
        fx.conv_id,
        "Parent reply while waiting.",
        sub_id,
        "worker-busy",
        "Worker finished mid-turn",
    )?;

    drop(ws);
    fx.finish().await
}

fn assert_ordered_notifications_after_reply(
    store: &SqliteStore,
    conv_id: ConversationId,
    reply_text: &str,
    expected_ids: &[SubagentId],
) -> Result<(), SubagentTestError> {
    let parent_blocks = store.list_blocks(conv_id)?;
    let reply_pos = parent_blocks
        .iter()
        .position(|b| {
            matches!(
                &b.payload,
                BlockPayload::Text {
                    role: Role::Assistant,
                    content,
                    ..
                } if content == reply_text
            )
        })
        .ok_or(SubagentTestError::Unexpected("missing parent reply"))?;
    let notif_positions: Vec<(usize, SubagentId)> = parent_blocks
        .iter()
        .enumerate()
        .filter_map(|(idx, block)| match block.payload {
            BlockPayload::SubagentNotification {
                subagent_id: Some(id),
                ..
            } => Some((idx, id)),
            _ => None,
        })
        .collect();
    assert_eq!(notif_positions.len(), expected_ids.len());
    let mut prev_pos = reply_pos;
    for (&(pos, id), &expected_id) in notif_positions.iter().zip(expected_ids) {
        assert!(pos > prev_pos);
        assert_eq!(id, expected_id);
        prev_pos = pos;
    }
    Ok(())
}

#[tokio::test]
async fn multiple_subagents_finishing_during_busy_parent_turn_flush_in_order_with_single_wake()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-multi-busy").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx
        .connect_mock_peer_with_reconnect_resume(fx.conv_id)
        .await?;

    let parent_turn_id = "parent-turn-multi-1";
    start_active_parent_turn_via_reconnect(&fx, &mut ws, parent_turn_id).await?;

    let first_spawn: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "worker-one", "prompt": "Work 1" }),
        )
        .await?;
    let second_spawn: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "worker-two", "prompt": "Work 2" }),
        )
        .await?;
    let first_id = SubagentId::new(first_spawn.subagent_id);
    let second_id = SubagentId::new(second_spawn.subagent_id);
    let (first_principal, second_principal) = accept_two_subagent_principals(
        &fx,
        &mut ws,
        first_spawn.subagent_id,
        second_spawn.subagent_id,
    )
    .await?;

    let submitted_first: SubmitOutput = fx
        .call_ok(
            &first_principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "First done", "content": "Output 1" }),
        )
        .await?;
    assert_eq!(submitted_first.status, "completed");
    let submitted_second: SubmitOutput = fx
        .call_ok(
            &second_principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "Second done", "content": "Output 2" }),
        )
        .await?;
    assert_eq!(submitted_second.status, "completed");

    fx.runtime
        .subagents
        .flush_pending_parent_notifications_for_conversation(fx.conv_id)
        .await;
    let pending_ids = pending_parent_notification_ids(&fx.store, fx.conv_id)?;
    assert_eq!(pending_ids, vec![first_id, second_id]);

    finish_active_parent_turn(&mut ws, parent_turn_id, "Parent finished first turn.").await?;
    wait_for_ledger_condition(&fx.bus, || {
        let pending = pending_parent_notification_ids(&fx.store, fx.conv_id)?;
        let notif_count = fx
            .store
            .list_blocks(fx.conv_id)?
            .iter()
            .filter(|b| matches!(b.payload, BlockPayload::SubagentNotification { .. }))
            .count();
        Ok((pending.is_empty() && notif_count == 2).then_some(()))
    })
    .await?;

    assert_ordered_notifications_after_reply(
        &fx.store,
        fx.conv_id,
        "Parent finished first turn.",
        &[first_id, second_id],
    )?;

    let mut wakes = vec![
        timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv())
            .await?
            .ok_or(SubagentTestError::Unexpected("missing parent wake"))?,
    ];
    while let Ok(extra) = fx.runtime.wake_rx.try_recv() {
        wakes.push(extra);
    }
    assert!(wakes.iter().all(|&id| id == fx.conv_id));
    assert!(wakes.len() <= 2);

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn pending_parent_notification_survives_restart_and_flushes_on_fresh_subagent_manager()
-> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-restart-survive")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new("proj-restart");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Restart Project"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);

    let conv_id = store.create_conversation(&project_id)?.id;
    let tail = store.upsert_streaming_tail(
        conv_id,
        &StreamingDelta {
            stream_id: StreamId::new("parent-in-flight"),
            kind: StreamingKind::Text,
            delta: String::from("in progress"),
        },
    )?;
    assert_eq!(tail.conversation_id, conv_id);

    let run = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: conv_id,
        parent_subagent_id: None,
        project_id: project_id.clone(),
        role: String::from("survivor"),
        task_prompt: String::from("Complete before restart"),
        workspace_subdir: String::new(),
        harness: HarnessId::parse("pi")?,
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let completed = store.complete_subagent(run.id, "Survived restart", "Full report")?;
    assert!(completed.parent_notification_pending);

    let (bus1, tabs1) = ChangeHub::new();
    drop(tabs1);
    let runtime1 =
        TestSubagentRuntime::new_with_store(&dir.path, Arc::clone(&store), Arc::new(bus1)).await?;
    runtime1.manager_runner.unlatch();
    runtime1
        .subagents
        .flush_pending_parent_notifications_for_conversation(conv_id)
        .await;
    assert!(
        store
            .get_subagent(run.id)?
            .is_some_and(|sub| sub.parent_notification_pending)
    );
    assert!(store.list_blocks(conv_id)?.is_empty());
    runtime1.shutdown().await;

    assert!(
        store
            .get_subagent(run.id)?
            .is_some_and(|sub| sub.parent_notification_pending)
    );
    store.clear_streaming_tails(conv_id)?;

    let (bus2, tabs2) = ChangeHub::new();
    drop(tabs2);
    let mut runtime2 =
        TestSubagentRuntime::new_with_store(&dir.path, Arc::clone(&store), Arc::new(bus2)).await?;
    runtime2
        .subagents
        .flush_pending_parent_notifications_for_conversation(conv_id)
        .await;
    assert!(
        store
            .get_subagent(run.id)?
            .is_some_and(|sub| sub.parent_notification_pending)
    );

    runtime2.manager_runner.unlatch();
    let woke = timeout(TEST_TIMEOUT, runtime2.wake_rx.recv())
        .await?
        .ok_or(SubagentTestError::Unexpected("missing wake after restart"))?;
    assert_eq!(woke, conv_id);
    assert!(
        store
            .get_subagent(run.id)?
            .is_some_and(|sub| !sub.parent_notification_pending)
    );
    let blocks = store.list_blocks(conv_id)?;
    assert!(matches!(
        blocks.last().map(|b| &b.payload),
        Some(BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            role,
            status: SubagentStatus::Completed,
            summary,
            ..
        }) if *id == run.id && role == "survivor" && summary == "Survived restart"
    ));

    runtime2.shutdown().await;
    Ok(())
}

fn create_completed_direct_subagent(
    fx: &SubagentFixture,
    conv_id: ConversationId,
    role: &str,
    summary: &str,
) -> Result<SubagentId, SubagentTestError> {
    let run = fx.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: conv_id,
        parent_subagent_id: None,
        project_id: fx.project_id.clone(),
        role: role.to_owned(),
        task_prompt: format!("Work for {role}"),
        workspace_subdir: String::new(),
        harness: fx.harness.clone(),
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let completed = fx
        .store
        .complete_subagent(run.id, summary, "Detailed body")?;
    assert!(completed.parent_notification_pending);
    Ok(run.id)
}

async fn assert_explicit_user_stop_discards_pending(
    fx: &mut SubagentFixture,
) -> Result<(), SubagentTestError> {
    let tail = fx.store.upsert_streaming_tail(
        fx.conv_id,
        &StreamingDelta {
            stream_id: StreamId::new("explicit-stop-busy"),
            kind: StreamingKind::Text,
            delta: String::from("streaming before user stop"),
        },
    )?;
    assert_eq!(tail.conversation_id, fx.conv_id);
    let stopped_sub_id = create_completed_direct_subagent(
        fx,
        fx.conv_id,
        "discarded-worker",
        "Should discard on explicit stop",
    )?;

    let store_for_commit = Arc::clone(&fx.store);
    let conv_id = fx.conv_id;
    let appended = fx
        .runtime
        .manager_runner
        .stop_conversations_and_commit(&[conv_id], || async move {
            store_for_commit.append_blocks(
                conv_id,
                &[NewBlock::visible(BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                })],
            )
        })
        .await?;
    assert_eq!(appended.len(), 1);

    assert!(
        fx.store
            .get_subagent(stopped_sub_id)?
            .is_some_and(|sub| !sub.parent_notification_pending)
    );
    assert!(
        !fx.store
            .list_blocks(fx.conv_id)?
            .iter()
            .any(|b| matches!(b.payload, BlockPayload::SubagentNotification { .. }))
    );
    assert!(fx.runtime.wake_rx.try_recv().is_err());

    let resumed = fx.store.append_blocks(
        fx.conv_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Resume after explicit stop"),
            queued_from: None,
        })],
    )?;
    assert_eq!(resumed.len(), 1);
    fx.runtime
        .subagents
        .flush_pending_parent_notifications_for_conversation(fx.conv_id)
        .await;
    assert!(
        !fx.store
            .list_blocks(fx.conv_id)?
            .iter()
            .any(|b| matches!(b.payload, BlockPayload::SubagentNotification { .. }))
    );
    assert!(fx.runtime.wake_rx.try_recv().is_err());
    Ok(())
}

async fn assert_delivered_subagent_notification(
    fx: &mut SubagentFixture,
    conv_id: ConversationId,
    expected_sub_id: SubagentId,
    expected_role: &str,
    expected_summary: &str,
) -> Result<(), SubagentTestError> {
    let woke = timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv())
        .await?
        .ok_or(SubagentTestError::Unexpected("missing parent wake"))?;
    assert_eq!(woke, conv_id);
    assert!(
        fx.store
            .get_subagent(expected_sub_id)?
            .is_some_and(|sub| !sub.parent_notification_pending)
    );
    assert!(matches!(
        fx.store.list_blocks(conv_id)?.last().map(|b| &b.payload),
        Some(BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            role,
            status: SubagentStatus::Completed,
            summary,
            ..
        }) if *id == expected_sub_id && role == expected_role && summary == expected_summary
    ));
    Ok(())
}

async fn assert_vm_eviction_preserves_and_delivers_on_resume(
    fx: &mut SubagentFixture,
) -> Result<(), SubagentTestError> {
    let prompt_ids = fx.store.append_blocks(
        fx.other_conv_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Inspect workspace before eviction"),
            queued_from: None,
        })],
    )?;
    assert_eq!(prompt_ids.len(), 1);
    let tail = fx.store.upsert_streaming_tail(
        fx.other_conv_id,
        &StreamingDelta {
            stream_id: StreamId::new("evict-busy"),
            kind: StreamingKind::Text,
            delta: String::from("still streaming"),
        },
    )?;
    assert_eq!(tail.conversation_id, fx.other_conv_id);
    insert_tracked_vm_with_id(
        &fx.runtime.manager_vms,
        fx.other_conv_id,
        VmId::parse("vm-evict-preserve")?,
        true,
    )
    .await;
    fx.runtime.manager_runner.wake(fx.other_conv_id);
    let queued_wake = timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv())
        .await?
        .ok_or(SubagentTestError::Unexpected("missing setup wake"))?;
    assert_eq!(queued_wake, fx.other_conv_id);

    let evicted_sub_id = create_completed_direct_subagent(
        fx,
        fx.other_conv_id,
        "eviction-survivor",
        "Must survive eviction",
    )?;

    let (outcome, _) = fx
        .runtime
        .manager_runner
        .stop_owning_vm(fx.other_conv_id, "vm-evict-preserve", None)
        .await;
    assert_eq!(outcome, StopOwningVmOutcome::Stopped);
    assert!(matches!(
        fx.store
            .list_blocks(fx.other_conv_id)?
            .last()
            .map(|b| &b.payload),
        Some(BlockPayload::Status {
            kind: StatusKind::Interrupted { .. }
        })
    ));
    assert_eq!(
        fx.runtime
            .manager_runner
            .can_deliver_subagent_notification(fx.other_conv_id)
            .await?,
        WakeEligibility::StoppedByUser
    );

    fx.runtime
        .subagents
        .flush_pending_parent_notifications_for_conversation(fx.other_conv_id)
        .await;
    assert!(
        fx.store
            .get_subagent(evicted_sub_id)?
            .is_some_and(|sub| sub.parent_notification_pending)
    );
    assert!(
        !fx.store
            .list_blocks(fx.other_conv_id)?
            .iter()
            .any(|b| matches!(b.payload, BlockPayload::SubagentNotification { .. }))
    );
    assert!(fx.runtime.wake_rx.try_recv().is_err());

    let resumed = fx.store.append_blocks(
        fx.other_conv_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Continue after VM eviction"),
            queued_from: None,
        })],
    )?;
    assert_eq!(resumed.len(), 1);
    fx.runtime.subagents.on_conversation_idle(fx.other_conv_id);
    assert_delivered_subagent_notification(
        fx,
        fx.other_conv_id,
        evicted_sub_id,
        "eviction-survivor",
        "Must survive eviction",
    )
    .await
}

async fn assert_consent_revocation_preserves_and_delivers(
    fx: &mut SubagentFixture,
) -> Result<(), SubagentTestError> {
    let consent_conv_id = fx.store.create_conversation(&fx.project_id)?.id;
    let mut ws = fx
        .connect_mock_peer_with_reconnect_resume(consent_conv_id)
        .await?;
    start_active_parent_turn_via_reconnect_for(
        fx,
        consent_conv_id,
        &mut ws,
        "parent-turn-consent-revoke-1",
    )
    .await?;
    insert_tracked_vm(&fx.runtime.manager_vms, consent_conv_id, true).await;

    let consent_sub_id = create_completed_direct_subagent(
        fx,
        consent_conv_id,
        "consent-survivor",
        "Must survive consent revocation",
    )?;
    fx.runtime
        .subagents
        .flush_pending_parent_notifications_for_conversation(consent_conv_id)
        .await;
    assert!(
        fx.store
            .get_subagent(consent_sub_id)?
            .is_some_and(|sub| sub.parent_notification_pending)
    );

    fx.runtime
        .manager_runner
        .cancel_turns_for_harness(&fx.harness)
        .await;

    let woke = timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv())
        .await?
        .ok_or(SubagentTestError::Unexpected(
            "missing wake after consent revocation",
        ))?;
    assert_eq!(woke, consent_conv_id);
    assert!(
        fx.store
            .get_subagent(consent_sub_id)?
            .is_some_and(|sub| !sub.parent_notification_pending)
    );
    assert!(matches!(
        fx.store.list_blocks(consent_conv_id)?.last().map(|b| &b.payload),
        Some(BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            role,
            status: SubagentStatus::Completed,
            summary,
            ..
        }) if *id == consent_sub_id
            && role == "consent-survivor"
            && summary == "Must survive consent revocation"
    ));

    drop(ws);
    Ok(())
}

#[tokio::test]
async fn stopped_parent_discards_pending_notifications_while_vm_eviction_preserves_them()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-discard-vs-evict").await?;
    assert_explicit_user_stop_discards_pending(&mut fx).await?;
    assert_vm_eviction_preserves_and_delivers_on_resume(&mut fx).await?;
    assert_consent_revocation_preserves_and_delivers(&mut fx).await?;
    fx.finish().await
}

#[tokio::test]
async fn orphaned_child_subagent_falls_back_to_parent_conversation_notification()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-orphan-child").await?;
    let parent_sub = fx.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: fx.conv_id,
        parent_subagent_id: None,
        project_id: fx.project_id.clone(),
        role: String::from("lead-worker"),
        task_prompt: String::from("Spawn child worker"),
        workspace_subdir: String::new(),
        harness: fx.harness.clone(),
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let child_sub = fx.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: fx.conv_id,
        parent_subagent_id: Some(parent_sub.id),
        project_id: fx.project_id.clone(),
        role: String::from("orphan-child"),
        task_prompt: String::from("Finish after parent ends"),
        workspace_subdir: String::new(),
        harness: fx.harness.clone(),
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 2,
        review_link: None,
        invocation: None,
    })?;

    assert!(
        fx.store
            .complete_subagent(parent_sub.id, "Parent done", "Parent output")?
            .parent_notification_pending
    );
    assert_eq!(
        fx.store
            .discard_pending_parent_notifications(fx.conv_id, &[parent_sub.id])?,
        1
    );

    let completed_child = fx
        .runtime
        .subagents
        .submit_result(
            child_sub.id,
            &fx.project_id,
            "Orphaned child finished",
            "Child deliverable",
        )
        .await?;
    assert_eq!(completed_child.status, SubagentStatus::Completed);

    let woke = timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv())
        .await?
        .ok_or(SubagentTestError::Unexpected(
            "missing parent wake for orphaned child",
        ))?;
    assert_eq!(woke, fx.conv_id);
    assert!(
        fx.store
            .get_subagent(child_sub.id)?
            .is_some_and(|sub| !sub.parent_notification_pending)
    );
    assert!(matches!(
        fx.store.list_blocks(fx.conv_id)?.last().map(|b| &b.payload),
        Some(BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            role,
            status: SubagentStatus::Completed,
            summary,
            ..
        }) if *id == child_sub.id
            && role == "orphan-child"
            && summary == "Orphaned child finished"
    ));

    fx.finish().await
}

async fn assert_surviving_subagent_completion_buffered_until_resume(
    fx: &mut SubagentFixture,
    sub_id: SubagentId,
    session_key: &SessionKey,
    ws: &mut MockWsStream,
) -> Result<(), SubagentTestError> {
    let completed = fx
        .runtime
        .subagents
        .submit_result(
            sub_id,
            &fx.project_id,
            "Completed while orchestrator stopped",
            "Full deliverable preserved",
        )
        .await?;
    assert_eq!(completed.status, SubagentStatus::Completed);
    assert_close_session_sent(ws, session_key).await?;

    fx.runtime
        .subagents
        .flush_pending_parent_notifications_for_conversation(fx.conv_id)
        .await;
    assert!(!fx.runtime.manager_runner.has_background_work(fx.conv_id));
    assert_eq!(
        crate::manager_vm::test_support::is_vm_busy(&fx.runtime.manager_vms, fx.conv_id).await,
        Some(false)
    );
    let stored = fx
        .store
        .get_subagent(sub_id)?
        .ok_or(SubagentTestError::Unexpected("missing completed subagent"))?;
    assert_eq!(stored.status, SubagentStatus::Completed);
    let result = stored
        .result
        .as_ref()
        .ok_or(SubagentTestError::Unexpected("missing subagent result"))?;
    assert_eq!(result.summary, "Completed while orchestrator stopped");
    assert_eq!(result.content, "Full deliverable preserved");
    assert!(stored.parent_notification_pending);
    assert!(
        !fx.store
            .list_blocks(fx.conv_id)?
            .iter()
            .any(|b| matches!(b.payload, BlockPayload::SubagentNotification { .. }))
    );
    assert!(fx.runtime.wake_rx.try_recv().is_err());

    let resumed = fx.store.append_blocks(
        fx.conv_id,
        &[NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("Resume orchestrator after subagent finished"),
            queued_from: None,
        })],
    )?;
    assert_eq!(resumed.len(), 1);
    fx.runtime.subagents.on_conversation_idle(fx.conv_id);
    assert_delivered_subagent_notification(
        fx,
        fx.conv_id,
        sub_id,
        "surviving-worker",
        "Completed while orchestrator stopped",
    )
    .await
}

#[tokio::test]
async fn stop_turn_and_commit_preserves_running_subagent_and_buffers_completion_until_resume()
-> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-stop-turn-preserve").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    insert_tracked_vm(&fx.runtime.manager_vms, fx.conv_id, true).await;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "surviving-worker", "prompt": "Finish work after parent turn stops" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let started = accept_started_session(&fx, &mut ws, "sess-survive-stop").await?;
    let (_turn_id, _) = accept_turn(&mut ws, &started.session_key).await?;
    assert!(fx.runtime.manager_runner.has_background_work(fx.conv_id));

    let tail = fx.store.upsert_streaming_tail(
        fx.conv_id,
        &StreamingDelta {
            stream_id: StreamId::new("stop-turn-only-stream"),
            kind: StreamingKind::Text,
            delta: String::from("orchestrator partial"),
        },
    )?;
    assert_eq!(tail.conversation_id, fx.conv_id);

    let store_for_stop = Arc::clone(&fx.store);
    let conv_id = fx.conv_id;
    let appended = fx
        .runtime
        .manager_runner
        .stop_turn_and_commit(conv_id, || async move {
            store_for_stop.append_blocks(
                conv_id,
                &[NewBlock::visible(BlockPayload::Status {
                    kind: StatusKind::Interrupted { detail: None },
                })],
            )
        })
        .await?;
    assert_eq!(appended.len(), 1);

    assert!(fx.store.list_streaming_tails(fx.conv_id)?.is_empty());
    assert!(!fx.runtime.manager_runner.is_turn_running(fx.conv_id));
    assert!(fx.runtime.manager_runner.has_background_work(fx.conv_id));
    assert!(fx.runtime.manager_runner.is_busy(fx.conv_id));
    assert_eq!(
        crate::manager_vm::test_support::is_vm_busy(&fx.runtime.manager_vms, fx.conv_id).await,
        Some(true)
    );
    assert_eq!(
        fx.store.get_subagent(sub_id)?.map(|run| run.status),
        Some(SubagentStatus::Running)
    );
    assert_eq!(
        fx.runtime
            .manager_runner
            .can_deliver_subagent_notification(fx.conv_id)
            .await?,
        WakeEligibility::StoppedByUser
    );

    assert_surviving_subagent_completion_buffered_until_resume(
        &mut fx,
        sub_id,
        &started.session_key,
        &mut ws,
    )
    .await?;

    fx.finish().await
}

fn seed_subagent_model_curation_fixture(
    store: &SqliteStore,
    pi: &HarnessId,
) -> Result<(), SubagentTestError> {
    use beamshift_core::model_curation::{
        CustomModelEntrySpec, DiscoveredModelOverrideSpec, ModelCurationStore,
    };

    assert!(store.replace_harness_models_if_allowed(
        pi,
        CatalogWriteGate::Unconditional,
        &[
            CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-default"),
                name: String::from("Pi Default"),
                provider: Some(String::from("pi-cloud")),
                context: Some(String::from("200K")),
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
            },
            CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-disabled"),
                name: String::from("Pi Disabled"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![ReasoningEffort::High],
            },
        ],
    )?);

    let disabled_cfg = store.upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
        harness: pi.clone(),
        model_id: String::from("pi-disabled"),
        enabled: Some(false),
        display_name: None,
    })?;
    assert!(disabled_cfg.is_explicitly_disabled(pi, "pi-disabled"));
    let renamed_cfg = store.upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
        harness: pi.clone(),
        model_id: String::from("pi-default"),
        enabled: Some(true),
        display_name: Some(String::from("Pi Renamed")),
    })?;
    assert!(renamed_cfg.is_discovered_enabled(pi, "pi-default"));
    let custom_cfg = store.upsert_custom_model_entry(&CustomModelEntrySpec {
        harness: pi.clone(),
        model_id: String::from("custom/worker-model"),
        enabled: true,
        display_name: Some(String::from("Worker Custom")),
        provider: Some(String::from("openrouter")),
        context: Some(String::from("1M")),
        default_effort: ReasoningEffort::High,
        supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
    })?;
    assert!(custom_cfg.find_entry(pi, "custom/worker-model").is_some());
    Ok(())
}

#[tokio::test]
async fn subagent_list_models_and_spawn_respect_model_curation_and_allowlist()
-> Result<(), SubagentTestError> {
    use beamshift_core::model_curation::ModelCurationStore;
    use beamshift_core::subagent::SubagentAttenuation;

    let fx = SubagentFixture::new("beamshift-subagent-model-curation").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let pi = HarnessId::parse("pi")?;
    seed_subagent_model_curation_fixture(&fx.store, &pi)?;

    let listed = fx
        .runtime
        .subagents
        .list_models(&pm)
        .await
        .map_err(|err| SubagentTestError::Subagent(Box::new(err)))?;
    let model_ids: Vec<&str> = listed.iter().map(|m| m.slug.as_str()).collect();
    assert_eq!(model_ids, vec!["pi-default", "worker-model"]);
    assert_eq!(listed[0].name, "Pi Renamed");
    assert_eq!(listed[1].name, "Worker Custom");

    let disabled_err = fx
        .runtime
        .subagents
        .spawn_subagent(
            &pm,
            super::SpawnSubagentRequest {
                role: String::from("blocked-model-worker"),
                skill_role: None,
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Should be rejected"),
                model: Some(String::from("pi-disabled")),
                reasoning_effort: None,
                workspace_subdir: String::new(),
                attenuation: SubagentAttenuation::default(),
                read_only: false,
                review_link: None,
                skip_default_skills: false,
                extra_context_items: Vec::new(),
                invocation_capture: None,
            },
        )
        .await;
    assert!(matches!(
        disabled_err,
        Err(SubagentRuntimeError::ConfigSelection {
            source: crate::manager_catalog::CatalogSelectionError::ModelNotAllowed,
        })
    ));

    let appended = fx.store.append_blocks(
        fx.conv_id,
        &[NewBlock::hidden(BlockPayload::ConversationConfig {
            harness: pi.as_str().to_owned(),
            model: String::from("pi-disabled"),
            reasoning_effort: ReasoningEffort::High,
        })],
    )?;
    assert_eq!(appended.len(), 1);
    let fallback_cfg = fx
        .runtime
        .subagents
        .resolve_subagent_config(fx.conv_id, None, None, None)
        .await
        .map_err(|err| SubagentTestError::Subagent(Box::new(err)))?;
    assert_eq!(fallback_cfg.config.harness, pi);
    assert_eq!(fallback_cfg.config.model, "pi-default");

    let strict_cfg = fx.store.set_model_curation_enforce_allowlist(true)?;
    assert!(strict_cfg.enforce_allowlist);
    let unlisted_err = fx
        .runtime
        .subagents
        .spawn_subagent(
            &pm,
            super::SpawnSubagentRequest {
                role: String::from("unlisted-slug-worker"),
                skill_role: None,
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Should be rejected under allowlist"),
                model: Some(String::from("unlisted-slug")),
                reasoning_effort: None,
                workspace_subdir: String::new(),
                attenuation: SubagentAttenuation::default(),
                read_only: false,
                review_link: None,
                skip_default_skills: false,
                extra_context_items: Vec::new(),
                invocation_capture: None,
            },
        )
        .await;
    assert!(matches!(
        unlisted_err,
        Err(SubagentRuntimeError::ConfigSelection {
            source: crate::manager_catalog::CatalogSelectionError::ModelNotAllowed,
        })
    ));

    fx.finish().await
}

#[tokio::test]
async fn subagent_spawn_prefers_consent_error_over_allowlist() -> Result<(), SubagentTestError> {
    use beamshift_core::model_curation::ModelCurationStore;

    let fx = SubagentFixture::new("beamshift-subagent-consent-allowlist").await?;
    let cc = HarnessId::parse("cc")?;
    assert!(fx.store.replace_harness_models_if_allowed(
        &cc,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: cc.clone(),
            id: String::from("claude-opus-4-6"),
            name: String::from("Claude Opus 4.6"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::High,
            supported_efforts: vec![ReasoningEffort::High],
        }],
    )?);
    let strict_cfg = fx.store.set_model_curation_enforce_allowlist(true)?;
    assert!(strict_cfg.enforce_allowlist);

    let consent_err = fx
        .runtime
        .subagents
        .resolve_subagent_config(fx.conv_id, Some("claude-opus-4-6"), None, None)
        .await;
    assert!(matches!(
        consent_err,
        Err(SubagentRuntimeError::HarnessConsentRequired)
    ));

    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mcp_consent_err = fx
        .call_err(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "reviewer",
                "prompt": "Try unconsented model via MCP",
                "model": "claude-opus-4-6"
            }),
        )
        .await?;
    assert!(!mcp_consent_err.contains("Claude Code"));
    assert!(!mcp_consent_err.contains("(cc)"));

    fx.finish().await
}

#[tokio::test]
async fn startup_recovery_notifies_and_wakes_idle_parent_for_interrupted_subagents()
-> Result<(), SubagentTestError> {
    let dir = TempDirGuard::new("beamshift-subagent-restart-wake")?;
    let store = Arc::new(SqliteStore::open(&dir.path)?);
    let project_id = ProjectId::new("proj-restart-wake");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Restart Wake"),
        root_path: dir.path.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    let conv = store.create_conversation(&project_id)?;

    let first = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: conv.id,
        parent_subagent_id: None,
        project_id: project_id.clone(),
        role: String::from("worker-a"),
        task_prompt: String::from("Interrupted task A"),
        workspace_subdir: String::new(),
        harness: HarnessId::parse("pi")?,
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let second = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: conv.id,
        parent_subagent_id: None,
        project_id: project_id.clone(),
        role: String::from("worker-b"),
        task_prompt: String::from("Interrupted task B"),
        workspace_subdir: String::new(),
        harness: HarnessId::parse("pi")?,
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;
    let nested_child = store.create_subagent(&NewSubagentRun {
        parent_conversation_id: conv.id,
        parent_subagent_id: Some(first.id),
        project_id: project_id.clone(),
        role: String::from("nested-worker"),
        task_prompt: String::from("Interrupted nested task"),
        workspace_subdir: String::new(),
        harness: HarnessId::parse("pi")?,
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 2,
        review_link: None,
        invocation: None,
    })?;

    let (bus, tabs) = ChangeHub::new();
    drop(tabs);
    let mut runtime =
        TestSubagentRuntime::new_with_store(&dir.path, Arc::clone(&store), Arc::new(bus)).await?;

    runtime.subagents.recover_on_startup().await;

    let first_after = store
        .get_subagent(first.id)?
        .ok_or(SubagentTestError::Unexpected("missing first subagent"))?;
    let second_after = store
        .get_subagent(second.id)?
        .ok_or(SubagentTestError::Unexpected("missing second subagent"))?;
    let child_after = store
        .get_subagent(nested_child.id)?
        .ok_or(SubagentTestError::Unexpected("missing nested subagent"))?;
    assert_eq!(first_after.status, SubagentStatus::Failed);
    assert_eq!(second_after.status, SubagentStatus::Failed);
    assert_eq!(child_after.status, SubagentStatus::Failed);
    assert!(first_after.parent_notification_pending);
    assert!(second_after.parent_notification_pending);
    assert!(!child_after.parent_notification_pending);
    assert!(runtime.wake_rx.try_recv().is_err());

    runtime.manager_runner.unlatch();

    let woke = timeout(TEST_TIMEOUT, runtime.wake_rx.recv()).await?.ok_or(
        SubagentTestError::Unexpected("missing parent wake after restart recovery"),
    )?;
    assert_eq!(woke, conv.id);

    let blocks = store.list_blocks(conv.id)?;
    let notified_ids: Vec<SubagentId> = blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::SubagentNotification {
                subagent_id: Some(id),
                status: SubagentStatus::Failed,
                summary,
                ..
            } if summary == "Interrupted by server restart." => Some(*id),
            _ => None,
        })
        .collect();
    assert_eq!(notified_ids, vec![first.id, second.id]);

    runtime.shutdown().await;
    Ok(())
}

#[tokio::test]
async fn dead_adopted_vm_failure_notifies_and_wakes_idle_parent() -> Result<(), SubagentTestError> {
    let mut fx = SubagentFixture::new("beamshift-subagent-dead-vm-wake").await?;
    let run = fx.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: fx.conv_id,
        parent_subagent_id: None,
        project_id: fx.project_id.clone(),
        role: String::from("dead-vm-worker"),
        task_prompt: String::from("Interrupted when adopted VM died"),
        workspace_subdir: String::new(),
        harness: fx.harness.clone(),
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: None,
        invocation: None,
    })?;

    fx.runtime
        .subagents
        .fail_running_for_dead_adopted_vm(fx.conv_id)
        .await;

    let woke = timeout(TEST_TIMEOUT, fx.runtime.wake_rx.recv())
        .await?
        .ok_or(SubagentTestError::Unexpected(
            "missing parent wake after dead adopted VM",
        ))?;
    assert_eq!(woke, fx.conv_id);

    let blocks = fx.store.list_blocks(fx.conv_id)?;
    assert!(blocks.iter().any(|block| matches!(
        &block.payload,
        BlockPayload::SubagentNotification {
            subagent_id: Some(id),
            status: SubagentStatus::Failed,
            summary,
            ..
        } if *id == run.id && summary == "Interrupted by server restart."
    )));

    fx.finish().await
}

#[tokio::test]
async fn subagent_mcp_tools_expose_only_canonical_slugs_and_resolve_via_identity_graph()
-> Result<(), SubagentTestError> {
    use beamshift_core::harness_consent::HarnessConsentStore;

    let fx = SubagentFixture::new("beamshift-subagent-canonical-slugs").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let ws = fx.connect_mock_peer(fx.conv_id).await?;

    let pi = HarnessId::parse("pi")?;
    let cc = HarnessId::parse("cc")?;
    assert!(fx.store.set_stored_harness_consent(&cc, true)?);
    assert!(fx.store.replace_harness_models_if_allowed(
        &pi,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: pi.clone(),
            id: String::from("openrouter/anthropic/claude-opus-5.5"),
            name: String::from("Opus 5.5 (OR)"),
            provider: Some(String::from("openrouter")),
            context: Some(String::from("1M")),
            default_effort: ReasoningEffort::High,
            supported_efforts: vec![ReasoningEffort::High],
        }],
    )?);
    assert!(fx.store.replace_harness_models_if_allowed(
        &cc,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: cc.clone(),
            id: String::from("claude-opus-5-5[1m]"),
            name: String::from("Opus 5.5"),
            provider: None,
            context: None,
            default_effort: ReasoningEffort::High,
            supported_efforts: vec![ReasoningEffort::High],
        }],
    )?);

    let list_raw: serde_json::Value = fx
        .call_ok(&pm, BoardTool::SubagentListModels, json!({}))
        .await?;
    assert!(list_raw.get("harnesses").is_none());
    let models = list_raw["models"]
        .as_array()
        .ok_or(SubagentTestError::Unexpected("expected models array"))?;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0]["id"], "claude-opus-5-5");
    assert!(models[0].get("context").is_none());
    assert!(models[0].get("harness").is_none());
    assert!(models[0].get("provider").is_none());
    let guidance = list_raw["model_guidance"]
        .as_array()
        .ok_or(SubagentTestError::Unexpected("expected model_guidance"))?;
    assert_eq!(guidance.len(), 1);
    assert_eq!(guidance[0]["id"], "claude-opus");
    assert!(guidance[0].get("title").is_none());
    assert!(guidance[0].get("description").is_none());

    let harness_err = fx
        .call_err(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "reviewer",
                "prompt": "Check harness rejection",
                "harness": "cc",
                "model": "claude-opus-5-5"
            }),
        )
        .await?;
    assert!(harness_err.contains("unknown field"));

    let spawn_raw: serde_json::Value = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "reviewer",
                "prompt": "Inspect canonical spawn",
                "model": "claude-opus-5-5"
            }),
        )
        .await?;
    assert_eq!(spawn_raw["model"], "claude-opus-5-5");
    assert!(spawn_raw.get("harness").is_none());
    assert!(
        spawn_raw["model_guidance"]
            .as_array()
            .is_some_and(|items| items.iter().any(|item| item["id"] == "claude-opus"))
    );
    let spawned_id = SubagentId::new(
        spawn_raw["subagent_id"]
            .as_i64()
            .ok_or(SubagentTestError::Unexpected("missing subagent_id"))?,
    );
    let stored = fx
        .store
        .get_subagent(spawned_id)?
        .ok_or(SubagentTestError::Unexpected("missing stored subagent"))?;
    assert_eq!(stored.harness, cc);
    assert_eq!(stored.model, "claude-opus-5-5[1m]");

    drop(ws);
    fx.finish().await
}

fn catalog_model_entry(harness: &HarnessId, id: &str, name: &str) -> CatalogModel {
    CatalogModel {
        harness: harness.clone(),
        id: id.to_owned(),
        name: name.to_owned(),
        provider: None,
        context: Some(String::from("200k")),
        default_effort: ReasoningEffort::Medium,
        supported_efforts: vec![
            ReasoningEffort::Low,
            ReasoningEffort::Medium,
            ReasoningEffort::High,
        ],
    }
}

async fn recv_start_session_spec(
    ws: &mut MockWsStream,
) -> Result<
    (
        String,
        SessionKey,
        beamshift_agent_protocol::StartSessionSpec,
    ),
    SubagentTestError,
> {
    loop {
        match recv_host_command(ws).await? {
            HostToAgentd::StartSession {
                request_id,
                session_key,
                spec,
            } => return Ok((request_id, session_key, spec)),
            HostToAgentd::CloseSession { .. }
            | HostToAgentd::AckTurnEvents { .. }
            | HostToAgentd::CancelTurn { .. } => {}
            _ => return Err(SubagentTestError::Unexpected("expected StartSession")),
        }
    }
}

async fn recv_run_turn_with_model(
    ws: &mut MockWsStream,
    expected_key: &SessionKey,
) -> Result<(String, String, Option<String>), SubagentTestError> {
    loop {
        match recv_host_command(ws).await? {
            HostToAgentd::RunTurn {
                request_id,
                session_key,
                turn_id,
                prompt,
                model,
                ..
            } if session_key == *expected_key => {
                send_agentd_msg(
                    ws,
                    &AgentdToHost::TurnAccepted {
                        request_id,
                        session_key,
                        turn_id: turn_id.clone(),
                    },
                )
                .await?;
                return Ok((turn_id, prompt, model));
            }
            HostToAgentd::CloseSession { .. }
            | HostToAgentd::AckTurnEvents { .. }
            | HostToAgentd::CancelTurn { .. } => {}
            _ => return Err(SubagentTestError::Unexpected("expected RunTurn")),
        }
    }
}

fn authenticate_spec_mcp_principal(
    fx: &SubagentFixture,
    spec: &beamshift_agent_protocol::StartSessionSpec,
) -> Result<McpPrincipal, SubagentTestError> {
    let mcp_path = PathBuf::from(spec.beamshift_mcp_config_path.as_deref().ok_or(
        SubagentTestError::Unexpected("missing beamshift_mcp_config_path"),
    )?);
    let sub_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&mcp_path)?)?;
    Ok(fx.runtime.mcp_auth.authenticate(&sub_cfg.token)?)
}

fn seed_fallback_implementer_models(fx: &SubagentFixture) -> Result<(), SubagentTestError> {
    use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};

    assert!(fx.store.replace_harness_models_if_allowed(
        &fx.harness,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model_entry(&fx.harness, "pi-fast", "Pi Fast"),
            catalog_model_entry(&fx.harness, "pi-primary", "Pi Primary"),
            catalog_model_entry(&fx.harness, "pi-backup", "Pi Backup"),
        ],
    )?);
    fx.store.set_model_role_default(
        ModelRole::Implementer,
        &[
            RoleModelEntry::Specific {
                harness: fx.harness.clone(),
                model_id: String::from("pi-primary"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::Specific {
                harness: fx.harness.clone(),
                model_id: String::from("pi-backup"),
                reasoning_effort: ReasoningEffort::Medium,
            },
        ],
    )?;
    Ok(())
}

fn assert_sealed_prefix_and_subagent_start_injection<'a>(
    blocks: &'a [beamshift_core::ledger::Block],
    system_prompt: &str,
) -> Result<&'a [InjectedContextItem], SubagentTestError> {
    let Some(first_block) = blocks.first() else {
        return Err(SubagentTestError::Unexpected(
            "missing Block 1 SystemPrompt",
        ));
    };
    assert!(!first_block.frontend_visible);
    assert!(matches!(
        &first_block.payload,
        BlockPayload::SystemPrompt { content } if content == system_prompt
    ));
    blocks
        .iter()
        .find_map(|block| match &block.payload {
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items,
            } => {
                assert!(block.frontend_visible);
                Some(items.as_slice())
            }
            _ => None,
        })
        .ok_or(SubagentTestError::Unexpected(
            "missing visible SubagentStart SkillInjection block",
        ))
}

async fn assert_reviewer_principal_is_read_only(
    fx: &SubagentFixture,
    spec: &beamshift_agent_protocol::StartSessionSpec,
) -> Result<(), SubagentTestError> {
    let reviewer_principal = authenticate_spec_mcp_principal(fx, spec)?;
    assert!(reviewer_principal.has_permission(McpPermission::BoardTasksRead));
    assert!(reviewer_principal.has_permission(McpPermission::SubagentSubmitResult));
    assert!(!reviewer_principal.has_permission(McpPermission::BoardTasksCreate));
    assert!(!reviewer_principal.has_permission(McpPermission::BoardCommentsCreate));
    assert!(!reviewer_principal.has_permission(McpPermission::SubagentsManage));

    let spawn_denied = fx
        .call_err(
            &reviewer_principal,
            BoardTool::SubagentSpawn,
            json!({ "role": "child", "prompt": "Should fail" }),
        )
        .await?;
    assert!(spawn_denied.contains("Permission denied"));
    let create_denied = fx
        .call_err(
            &reviewer_principal,
            BoardTool::CreateTask,
            json!({ "title": "Should fail" }),
        )
        .await?;
    assert!(create_denied.contains("Permission denied"));
    Ok(())
}

async fn ready_session_and_accept_initial_prompt(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    request_id: String,
    session_key: &SessionKey,
    session_id: &str,
) -> Result<String, SubagentTestError> {
    send_agentd_msg(
        ws,
        &AgentdToHost::SessionReady {
            request_id,
            session_key: session_key.clone(),
            harness: fx.harness.clone(),
            session_id: session_id.to_owned(),
            commands: Vec::new(),
        },
    )
    .await?;
    let (_, initial_prompt) = accept_turn(ws, session_key).await?;
    Ok(initial_prompt)
}

fn assert_injected_item(
    items: &[InjectedContextItem],
    kind: InjectedItemKind,
    id: &str,
    expected_content: &str,
) {
    assert!(
        items
            .iter()
            .any(|item| item.kind == kind && item.id == id && item.content == expected_content)
    );
}

fn seed_reviewer_role_model(fx: &SubagentFixture) -> Result<(), SubagentTestError> {
    use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};

    assert!(fx.store.replace_harness_models_if_allowed(
        &fx.harness,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model_entry(&fx.harness, "pi-fast", "Pi Fast"),
            catalog_model_entry(&fx.harness, "pi-reviewer", "Pi Reviewer"),
        ],
    )?);
    fx.store.set_model_role_default(
        ModelRole::CodeReviewer,
        &[RoleModelEntry::Specific {
            harness: fx.harness.clone(),
            model_id: String::from("pi-reviewer"),
            reasoning_effort: ReasoningEffort::High,
        }],
    )?;
    Ok(())
}

#[tokio::test]
async fn reviewer_subagent_enforces_read_only_and_uses_code_reviewer_role_chain()
-> Result<(), SubagentTestError> {
    use beamshift_contracts::ReasoningEffortLevel;
    use beamshift_core::subagent::SubagentAttenuation;

    let fx = SubagentFixture::new("beamshift-subagent-reviewer-ro").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_reviewer_role_model(&fx)?;

    let run = fx
        .runtime
        .subagents
        .spawn_subagent(
            &pm,
            super::SpawnSubagentRequest {
                role: String::from("reviewer"),
                skill_role: None,
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Audit this diff for races"),
                model: None,
                reasoning_effort: None,
                workspace_subdir: String::new(),
                attenuation: SubagentAttenuation {
                    allow_nested_subagents: true,
                    allowed_permissions: Some(
                        [
                            McpPermission::BoardTasksRead,
                            McpPermission::BoardTasksCreate,
                            McpPermission::BoardCommentsCreate,
                            McpPermission::SubagentsManage,
                        ]
                        .into_iter()
                        .collect(),
                    ),
                    ..SubagentAttenuation::default()
                },
                read_only: false,
                skip_default_skills: false,
                extra_context_items: vec![InjectedContextItem {
                    id: String::from("concurrency-audit"),
                    title: String::from("Concurrency Audit"),
                    kind: InjectedItemKind::ReviewLens,
                    content: String::from("Focus on concurrency hazards."),
                }],
                review_link: None,
                invocation_capture: None,
            },
        )
        .await?;
    assert_eq!(
        (&run.harness, run.model.as_str(), run.reasoning_effort),
        (&fx.harness, "pi-reviewer", ReasoningEffort::High)
    );

    let (start_req_id, session_key, spec) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(spec.model, "pi-reviewer");
    assert_eq!(spec.reasoning_effort, ReasoningEffortLevel::High);
    assert!(spec.tool_policy.disable_subagents && spec.tool_policy.read_only);
    let system_prompt =
        spec.system_prompt_append
            .as_deref()
            .ok_or(SubagentTestError::Unexpected(
                "missing system_prompt_append",
            ))?;
    assert!(system_prompt.contains("strict read-only mode"));
    for forbidden in [
        beamshift_skills::review_protocol(),
        "Focus on concurrency hazards.",
        "# Beamshift Engineering Guidance",
    ] {
        assert!(!system_prompt.contains(forbidden));
    }

    let sub_blocks = fx.store.list_blocks(run.ledger_conversation_id)?;
    let injected = assert_sealed_prefix_and_subagent_start_injection(&sub_blocks, system_prompt)?;
    assert_injected_item(
        injected,
        InjectedItemKind::ReviewProtocol,
        "review-protocol",
        beamshift_skills::review_protocol(),
    );
    assert_injected_item(
        injected,
        InjectedItemKind::ReviewLens,
        "concurrency-audit",
        "Focus on concurrency hazards.",
    );

    let initial_prompt = ready_session_and_accept_initial_prompt(
        &fx,
        &mut ws,
        start_req_id,
        &session_key,
        "sess-reviewer-ro",
    )
    .await?;
    assert_eq!(
        initial_prompt,
        super::prompt::project_subagent_initial_turn_prompt(&sub_blocks)
    );
    assert_reviewer_principal_is_read_only(&fx, &spec).await?;

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn reviewer_subagent_default_permissions_strip_all_mutating_mcp_permissions()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-reviewer-perms").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let mcp_spawn: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "reviewer",
                "prompt": "Audit with default permissions",
                "allow_nested_subagents": true
            }),
        )
        .await?;
    assert!(mcp_spawn.subagent_id > 0);

    let (_, _, mcp_spec) = recv_start_session_spec(&mut ws).await?;
    let default_reviewer = authenticate_spec_mcp_principal(&fx, &mcp_spec)?;
    for allowed in [
        McpPermission::BoardTasksRead,
        McpPermission::BoardMilestonesRead,
        McpPermission::BoardCommentsRead,
        McpPermission::BoardEvidenceRead,
        McpPermission::BoardRequestsRead,
        McpPermission::BoardDraftsRead,
        McpPermission::SubagentSubmitResult,
        McpPermission::GitRead,
    ] {
        assert!(default_reviewer.has_permission(allowed));
    }
    for forbidden in [
        McpPermission::BoardTasksCreate,
        McpPermission::BoardTasksEditFields,
        McpPermission::BoardTasksMoveStatus,
        McpPermission::BoardTasksSetTrack,
        McpPermission::BoardTasksClaim,
        McpPermission::BoardMilestonesWrite,
        McpPermission::BoardCommentsCreate,
        McpPermission::BoardCommentsReply,
        McpPermission::BoardEvidenceWrite,
        McpPermission::BoardRequestsCreate,
        McpPermission::BoardDraftsWrite,
        McpPermission::BoardSnippetsWrite,
        McpPermission::SchedulesManageOwn,
        McpPermission::SubagentsManage,
    ] {
        assert!(!default_reviewer.has_permission(forbidden));
    }

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn predefined_subagent_roles_resolve_configured_model_role_chains()
-> Result<(), SubagentTestError> {
    use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};

    let fx = SubagentFixture::new("beamshift-subagent-role-chains").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    assert!(fx.store.replace_harness_models_if_allowed(
        &fx.harness,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model_entry(&fx.harness, "pi-fast", "Pi Fast"),
            catalog_model_entry(&fx.harness, "pi-impl", "Pi Impl"),
            catalog_model_entry(&fx.harness, "pi-low-level", "Pi Low Level"),
            catalog_model_entry(&fx.harness, "pi-security", "Pi Security"),
            catalog_model_entry(&fx.harness, "pi-design", "Pi Design"),
            catalog_model_entry(&fx.harness, "pi-copy", "Pi Copy"),
            catalog_model_entry(&fx.harness, "pi-quick", "Pi Quick"),
        ],
    )?);
    let seeded_parent = fx.store.append_blocks(
        fx.conv_id,
        &[config_block(ConversationConfig {
            harness: fx.harness.clone(),
            model: String::from("pi-fast"),
            reasoning_effort: ReasoningEffort::Medium,
        })],
    )?;
    assert_eq!(seeded_parent.len(), 1);

    let role_cases = [
        (
            ModelRole::Implementer,
            "implementer",
            "pi-impl",
            ReasoningEffort::High,
        ),
        (
            ModelRole::LowLevelEngineering,
            "low_level_engineering",
            "pi-low-level",
            ReasoningEffort::High,
        ),
        (
            ModelRole::Security,
            "security",
            "pi-security",
            ReasoningEffort::High,
        ),
        (
            ModelRole::Designer,
            "designer",
            "pi-design",
            ReasoningEffort::Medium,
        ),
        (
            ModelRole::Copywriter,
            "copywriter",
            "pi-copy",
            ReasoningEffort::Low,
        ),
        (
            ModelRole::QuickMechanical,
            "quick_mechanical",
            "pi-quick",
            ReasoningEffort::Low,
        ),
    ];
    for (model_role, role_name, expected_model, expected_effort) in role_cases {
        fx.store.set_model_role_default(
            model_role,
            &[RoleModelEntry::Specific {
                harness: fx.harness.clone(),
                model_id: expected_model.to_owned(),
                reasoning_effort: expected_effort,
            }],
        )?;
        assert_role_spawn_model(
            &fx,
            &pm,
            &mut ws,
            role_name,
            expected_model,
            expected_effort,
        )
        .await?;
    }
    assert_role_spawn_model(
        &fx,
        &pm,
        &mut ws,
        "scratch",
        "pi-fast",
        ReasoningEffort::Medium,
    )
    .await?;

    drop(ws);
    fx.finish().await
}

fn seed_security_routing_roles(fx: &SubagentFixture) -> Result<(), SubagentTestError> {
    use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};

    assert!(fx.store.replace_harness_models_if_allowed(
        &fx.harness,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model_entry(&fx.harness, "pi-fast", "Pi Fast"),
            catalog_model_entry(&fx.harness, "pi-impl", "Pi Impl"),
            catalog_model_entry(&fx.harness, "pi-reviewer", "Pi Reviewer"),
            catalog_model_entry(&fx.harness, "pi-security", "Pi Security"),
            catalog_model_entry(&fx.harness, "pi-explicit", "Pi Explicit"),
        ],
    )?);
    let seeded_parent = fx.store.append_blocks(
        fx.conv_id,
        &[config_block(ConversationConfig {
            harness: fx.harness.clone(),
            model: String::from("pi-fast"),
            reasoning_effort: ReasoningEffort::Medium,
        })],
    )?;
    assert_eq!(seeded_parent.len(), 1);

    for (role, model_id, reasoning_effort) in [
        (ModelRole::Implementer, "pi-impl", ReasoningEffort::Medium),
        (
            ModelRole::CodeReviewer,
            "pi-reviewer",
            ReasoningEffort::Medium,
        ),
        (ModelRole::Security, "pi-security", ReasoningEffort::High),
    ] {
        fx.store.set_model_role_default(
            role,
            &[RoleModelEntry::Specific {
                harness: fx.harness.clone(),
                model_id: model_id.to_owned(),
                reasoning_effort,
            }],
        )?;
    }
    Ok(())
}

#[tokio::test]
async fn security_scoped_subagents_route_to_security_role_and_preserve_read_only_and_overrides()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-security-routing").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_security_routing_roles(&fx)?;

    let cases = [
        (
            json!({
                "role": "audit-oauth",
                "skill_role": "security",
                "prompt": "Harden OAuth state token checks"
            }),
            "pi-security",
            ReasoningEffort::High,
            false,
            true,
        ),
        (
            json!({
                "role": "auth-fix",
                "skill_role": "implementer",
                "actions": ["security_and_privacy"],
                "prompt": "Tighten session cookie flags"
            }),
            "pi-security",
            ReasoningEffort::High,
            false,
            true,
        ),
        (
            json!({
                "role": "security-reviewer-r2",
                "prompt": "Audit permission checks read-only"
            }),
            "pi-security",
            ReasoningEffort::High,
            true,
            true,
        ),
        (
            json!({
                "role": "impl-security-settings-ui",
                "skill_role": "implementer",
                "prompt": "Update settings page spacing"
            }),
            "pi-impl",
            ReasoningEffort::Medium,
            false,
            false,
        ),
        (
            json!({
                "role": "security",
                "model": "pi-explicit",
                "prompt": "Run audit on explicit model"
            }),
            "pi-explicit",
            ReasoningEffort::Medium,
            false,
            true,
        ),
    ];

    for (args, expected_model, expected_effort, expected_read_only, expects_security_skill) in cases
    {
        let spawned: SpawnOutput = fx.call_ok(&pm, BoardTool::SubagentSpawn, args).await?;
        let stored = fx
            .store
            .get_subagent(SubagentId::new(spawned.subagent_id))?
            .ok_or(SubagentTestError::Unexpected("missing stored security run"))?;
        assert_eq!(stored.model, expected_model);
        assert_eq!(stored.reasoning_effort, expected_effort);

        let (_, _, spec) = recv_start_session_spec(&mut ws).await?;
        assert_eq!(spec.model, expected_model);
        assert_eq!(spec.tool_policy.read_only, expected_read_only);

        let blocks = fx.store.list_blocks(stored.ledger_conversation_id)?;
        let has_security_skill = blocks.iter().any(|block| {
            matches!(
                &block.payload,
                BlockPayload::SkillInjection {
                    phase: SkillInjectionPhase::SubagentStart,
                    items,
                } if items.iter().any(|item| item.id == "security-and-privacy")
            )
        });
        assert_eq!(has_security_skill, expects_security_skill);
    }

    drop(ws);
    fx.finish().await
}

fn seed_low_level_fallback_role(fx: &SubagentFixture) -> Result<(), SubagentTestError> {
    use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};

    let disabled_harness = HarnessId::parse("cc")?;
    assert!(fx.store.replace_harness_models_if_allowed(
        &fx.harness,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model_entry(&fx.harness, "pi-fast", "Pi Fast"),
            catalog_model_entry(&fx.harness, "pi-systems-backup", "Pi Systems Backup"),
        ],
    )?);
    let seeded_parent = fx.store.append_blocks(
        fx.conv_id,
        &[config_block(ConversationConfig {
            harness: fx.harness.clone(),
            model: String::from("pi-fast"),
            reasoning_effort: ReasoningEffort::Medium,
        })],
    )?;
    assert_eq!(seeded_parent.len(), 1);
    fx.store.set_model_role_default(
        ModelRole::LowLevelEngineering,
        &[
            RoleModelEntry::Specific {
                harness: disabled_harness,
                model_id: String::from("claude-unconsented"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::Specific {
                harness: fx.harness.clone(),
                model_id: String::from("pi-systems-backup"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;
    Ok(())
}

#[tokio::test]
async fn low_level_engineering_subagent_routes_with_fallback_excludes_architecture_skill_and_injects_scope_prompt()
-> Result<(), SubagentTestError> {
    use beamshift_core::model_roles::ModelRole;
    use beamshift_core::subagent_invocation::SubagentModelSource;

    let fx = SubagentFixture::new("beamshift-subagent-low-level-routing").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_low_level_fallback_role(&fx)?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "low-level-wire-codec",
                "skill_role": "low_level_engineering",
                "prompt": "Implement the framing codec byte parser within the existing Codec trait"
            }),
        )
        .await?;
    let subagent_id = SubagentId::new(spawned.subagent_id);
    let stored = fx
        .store
        .get_subagent(subagent_id)?
        .ok_or(SubagentTestError::Unexpected(
            "missing stored low-level run",
        ))?;
    assert_eq!(stored.model, "pi-systems-backup");
    assert_eq!(stored.reasoning_effort, ReasoningEffort::High);

    let invocation =
        fx.store
            .get_subagent_invocation(subagent_id)?
            .ok_or(SubagentTestError::Unexpected(
                "missing stored low-level invocation",
            ))?;
    assert_eq!(
        invocation.model_source,
        SubagentModelSource::RoleDefault(ModelRole::LowLevelEngineering)
    );
    assert_eq!(invocation.skill_role, "low_level_engineering");

    let (_, _, spec) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(spec.model, "pi-systems-backup");
    assert!(!spec.tool_policy.read_only);
    let system_prompt =
        spec.system_prompt_append
            .as_deref()
            .ok_or(SubagentTestError::Unexpected(
                "missing system_prompt_append",
            ))?;
    assert!(
        system_prompt.contains("Focus strictly on implementing the specified low-level details")
    );
    assert!(system_prompt.contains("Do not redesign architecture"));

    let blocks = fx.store.list_blocks(stored.ledger_conversation_id)?;
    let injected_ids: Vec<&str> = blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items,
            } => Some(items.iter().map(|item| item.id.as_str())),
            _ => None,
        })
        .flatten()
        .collect();
    assert!(injected_ids.contains(&"writing-code"));
    assert!(injected_ids.contains(&"handling-errors"));
    assert!(!injected_ids.contains(&"designing-architecture"));
    assert!(!injected_ids.contains(&"hollow-lattice"));

    drop(ws);
    fx.finish().await
}

async fn assert_role_spawn_model(
    fx: &SubagentFixture,
    principal: &McpPrincipal,
    ws: &mut MockWsStream,
    role_name: &str,
    expected_model: &str,
    expected_effort: ReasoningEffort,
) -> Result<(), SubagentTestError> {
    let spawned: SpawnOutput = fx
        .call_ok(
            principal,
            BoardTool::SubagentSpawn,
            json!({ "role": role_name, "prompt": format!("Execute {role_name} task") }),
        )
        .await?;
    let stored = fx
        .store
        .get_subagent(SubagentId::new(spawned.subagent_id))?
        .ok_or(SubagentTestError::Unexpected("missing stored role run"))?;
    assert_eq!(stored.harness, fx.harness);
    assert_eq!(stored.model, expected_model);
    assert_eq!(stored.reasoning_effort, expected_effort);
    let (_, _, spec) = recv_start_session_spec(ws).await?;
    assert_eq!(spec.model, expected_model);
    assert!(!spec.tool_policy.read_only);
    Ok(())
}

#[tokio::test]
async fn predefined_subagent_roles_fail_closed_on_consent_and_allowlist()
-> Result<(), SubagentTestError> {
    use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};
    use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};

    let fx = SubagentFixture::new("beamshift-subagent-role-fail-closed").await?;
    let cc = HarnessId::parse("cc")?;
    assert!(fx.store.replace_harness_models_if_allowed(
        &fx.harness,
        CatalogWriteGate::Unconditional,
        &[catalog_model_entry(&fx.harness, "pi-fast", "Pi Fast")],
    )?);
    assert!(fx.store.replace_harness_models_if_allowed(
        &cc,
        CatalogWriteGate::Unconditional,
        &[catalog_model_entry(&cc, "model-blocked", "Blocked Model")],
    )?);

    fx.store.set_model_role_default(
        ModelRole::Designer,
        &[RoleModelEntry::Specific {
            harness: cc.clone(),
            model_id: String::from("model-blocked"),
            reasoning_effort: ReasoningEffort::High,
        }],
    )?;
    let consent_err = fx
        .runtime
        .subagents
        .resolve_subagent_config(fx.conv_id, None, None, Some(ModelRole::Designer))
        .await;
    assert!(matches!(
        consent_err,
        Err(SubagentRuntimeError::HarnessConsentRequired)
    ));

    let strict_cfg = fx.store.set_model_curation_enforce_allowlist(true)?;
    assert!(strict_cfg.enforce_allowlist);
    fx.store.set_model_role_default(
        ModelRole::Copywriter,
        &[RoleModelEntry::Specific {
            harness: fx.harness.clone(),
            model_id: String::from("not-in-allowlist"),
            reasoning_effort: ReasoningEffort::Medium,
        }],
    )?;
    let empty_err = fx
        .runtime
        .subagents
        .resolve_subagent_config(fx.conv_id, None, None, Some(ModelRole::Copywriter))
        .await;
    assert!(matches!(
        empty_err,
        Err(SubagentRuntimeError::ConfigSelection {
            source: crate::manager_catalog::CatalogSelectionError::AllowlistEmpty,
        })
    ));
    let updated = fx
        .store
        .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
            harness: fx.harness.clone(),
            model_id: String::from("pi-fast"),
            enabled: Some(true),
            display_name: None,
        })?;
    assert!(updated.enforce_allowlist);
    let allowlist_err = fx
        .runtime
        .subagents
        .resolve_subagent_config(fx.conv_id, None, None, Some(ModelRole::Copywriter))
        .await;
    assert!(matches!(
        allowlist_err,
        Err(SubagentRuntimeError::ConfigSelection {
            source: crate::manager_catalog::CatalogSelectionError::ModelNotAllowed,
        })
    ));

    fx.finish().await
}

#[tokio::test]
async fn subagent_role_chain_fallback_advances_on_unrecoverable_turn_failure()
-> Result<(), SubagentTestError> {
    use beamshift_contracts::ReasoningEffortLevel;

    let fx = SubagentFixture::new("beamshift-subagent-fallback-turn").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_fallback_implementer_models(&fx)?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "implementer", "prompt": "Implement fallback test A" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let (req1, key1, spec1) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(spec1.model, "pi-primary");
    assert_eq!(spec1.reasoning_effort, ReasoningEffortLevel::High);
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: req1,
            session_key: key1.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-fb-a1"),
            commands: Vec::new(),
        },
    )
    .await?;

    let (turn1, prompt1, model1) = recv_run_turn_with_model(&mut ws, &key1).await?;
    assert!(prompt1.contains("Implement fallback test A"));
    assert_eq!(model1.as_deref(), Some("pi-primary"));
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: key1.clone(),
            turn_id: turn1,
            event_seq: None,
            event: HarnessTurnEvent::TurnFailed {
                message: String::from("HTTP 401 Unauthorized: invalid API key"),
            },
        },
    )
    .await?;

    let (req2, key2, spec2) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(key2, key1);
    assert_eq!(spec2.model, "pi-backup");
    assert_eq!(spec2.reasoning_effort, ReasoningEffortLevel::Medium);
    assert_eq!(spec2.system_prompt_append, spec1.system_prompt_append);
    let principal = authenticate_spec_mcp_principal(&fx, &spec2)?;
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: req2,
            session_key: key2.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-fb-a2"),
            commands: Vec::new(),
        },
    )
    .await?;

    let (_, prompt2, model2) = recv_run_turn_with_model(&mut ws, &key2).await?;
    assert_eq!(prompt2, prompt1);
    assert!(prompt2.contains("Implement fallback test A"));
    assert_eq!(model2.as_deref(), Some("pi-backup"));
    let submitted: SubmitOutput = fx
        .call_ok(
            &principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "Completed on backup", "content": "Backup result" }),
        )
        .await?;
    assert_eq!(submitted.status, "completed");
    let completed =
        wait_for_subagent_status(&fx.bus, &fx.store, sub_id, SubagentStatus::Completed).await?;
    assert_eq!(completed.harness, fx.harness);
    assert_eq!(completed.model, "pi-backup");
    assert_eq!(completed.reasoning_effort, ReasoningEffort::Medium);
    let ledger_blocks = fx.store.list_blocks(completed.ledger_conversation_id)?;
    assert!(ledger_blocks.iter().any(|block| matches!(
        &block.payload,
        BlockPayload::ConversationConfig { model, .. } if model == "pi-backup"
    )));

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn subagent_role_chain_fallback_advances_on_unrecoverable_session_start_failure()
-> Result<(), SubagentTestError> {
    use beamshift_agent_protocol::AgentErrorCode;

    let fx = SubagentFixture::new("beamshift-subagent-fallback-start").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_fallback_implementer_models(&fx)?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "implementer", "prompt": "Implement fallback test B" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let (start_req1, key1, start_spec1) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(start_spec1.model, "pi-primary");
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::CommandError {
            request_id: start_req1,
            code: AgentErrorCode::HarnessUnavailable,
            message: String::from("primary harness binary missing"),
        },
    )
    .await?;

    let (start_req2, key2, start_spec2) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(key2, key1);
    assert_eq!(start_spec2.model, "pi-backup");
    let principal = authenticate_spec_mcp_principal(&fx, &start_spec2)?;
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: start_req2,
            session_key: key2.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-fb-b2"),
            commands: Vec::new(),
        },
    )
    .await?;
    let (_, _, model2) = recv_run_turn_with_model(&mut ws, &key2).await?;
    assert_eq!(model2.as_deref(), Some("pi-backup"));
    let submitted: SubmitOutput = fx
        .call_ok(
            &principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "Recovered start failure", "content": "Backup start result" }),
        )
        .await?;
    assert_eq!(submitted.status, "completed");
    let completed =
        wait_for_subagent_status(&fx.bus, &fx.store, sub_id, SubagentStatus::Completed).await?;
    assert_eq!(completed.status, SubagentStatus::Completed);
    assert_eq!(completed.harness, fx.harness);
    assert_eq!(completed.model, "pi-backup");
    assert_eq!(completed.reasoning_effort, ReasoningEffort::Medium);

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn subagent_role_chain_does_not_fallback_on_transient_errors() -> Result<(), SubagentTestError>
{
    let fx = SubagentFixture::new("beamshift-subagent-no-transient-fb").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_fallback_implementer_models(&fx)?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "implementer", "prompt": "Hit transient 429" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let (req1, key1, spec1) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(spec1.model, "pi-primary");
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: req1,
            session_key: key1.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-transient"),
            commands: Vec::new(),
        },
    )
    .await?;

    let (turn1, _, model1) = recv_run_turn_with_model(&mut ws, &key1).await?;
    assert_eq!(model1.as_deref(), Some("pi-primary"));
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: key1.clone(),
            turn_id: turn1,
            event_seq: None,
            event: HarnessTurnEvent::TurnFailed {
                message: String::from("HTTP 429 Too Many Requests: rate limit exceeded"),
            },
        },
    )
    .await?;

    let failed =
        wait_for_subagent_status(&fx.bus, &fx.store, sub_id, SubagentStatus::Failed).await?;
    assert!(
        failed
            .error_message
            .as_deref()
            .is_some_and(|msg| msg.contains("429"))
    );
    let ledger_blocks = fx.store.list_blocks(failed.ledger_conversation_id)?;
    assert!(!ledger_blocks.iter().any(|block| matches!(
        &block.payload,
        BlockPayload::ConversationConfig { model, .. } if model == "pi-backup"
    )));

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn subagent_role_chain_blocks_fallback_after_tool_call_side_effects()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-no-fb-tool").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_fallback_implementer_models(&fx)?;

    let tool_spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "implementer", "prompt": "Mutate then fail" }),
        )
        .await?;
    let tool_sub_id = SubagentId::new(tool_spawned.subagent_id);
    let (req1, key1, spec1) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(spec1.model, "pi-primary");
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: req1,
            session_key: key1.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-se-tool"),
            commands: Vec::new(),
        },
    )
    .await?;
    let (turn1, _, _) = recv_run_turn_with_model(&mut ws, &key1).await?;
    for event in [
        HarnessTurnEvent::ToolCallStart {
            stream_id: String::from("tc-1"),
            call_id: String::from("call-1"),
            name: String::from("edit_file"),
        },
        HarnessTurnEvent::ToolCallEnd {
            call_id: String::from("call-1"),
            name: String::from("edit_file"),
            input: String::from("{\"path\":\"src/lib.rs\"}"),
        },
        HarnessTurnEvent::TurnFailed {
            message: String::from("HTTP 401 Unauthorized: invalid API key"),
        },
    ] {
        send_agentd_msg(
            &mut ws,
            &AgentdToHost::TurnEvent {
                session_key: key1.clone(),
                turn_id: turn1.clone(),
                event_seq: None,
                event,
            },
        )
        .await?;
    }

    let tool_failed =
        wait_for_subagent_status(&fx.bus, &fx.store, tool_sub_id, SubagentStatus::Failed).await?;
    assert_eq!(tool_failed.model, "pi-primary");
    assert_eq!(tool_failed.reasoning_effort, ReasoningEffort::High);

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn subagent_role_chain_blocks_fallback_after_committed_assistant_output()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-no-fb-text").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_fallback_implementer_models(&fx)?;

    let text_spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "implementer", "prompt": "Commit assistant text then fail" }),
        )
        .await?;
    let text_sub_id = SubagentId::new(text_spawned.subagent_id);
    let (req2, key2, spec2) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(spec2.model, "pi-primary");
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: req2,
            session_key: key2.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-se-text"),
            commands: Vec::new(),
        },
    )
    .await?;
    let (turn2, _, _) = recv_run_turn_with_model(&mut ws, &key2).await?;
    for event in [
        HarnessTurnEvent::TextStart {
            stream_id: String::from("txt-1"),
        },
        HarnessTurnEvent::TextEnd {
            stream_id: String::from("txt-1"),
            content: String::from("Partial committed output"),
        },
        HarnessTurnEvent::TurnFailed {
            message: String::from("blocked by cyber safeguard"),
        },
    ] {
        send_agentd_msg(
            &mut ws,
            &AgentdToHost::TurnEvent {
                session_key: key2.clone(),
                turn_id: turn2.clone(),
                event_seq: None,
                event,
            },
        )
        .await?;
    }

    let text_failed =
        wait_for_subagent_status(&fx.bus, &fx.store, text_sub_id, SubagentStatus::Failed).await?;
    assert_eq!(text_failed.model, "pi-primary");
    assert_eq!(text_failed.reasoning_effort, ReasoningEffort::High);

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn subagent_role_chain_blocks_fallback_when_child_subagent_is_active()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-no-fb-child").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_fallback_implementer_models(&fx)?;

    let parent_spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "implementer",
                "prompt": "Spawn child then fail",
                "allow_nested_subagents": true
            }),
        )
        .await?;
    let parent_id = SubagentId::new(parent_spawned.subagent_id);
    let (parent_req, parent_key, parent_spec) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(parent_spec.model, "pi-primary");
    let parent_principal = authenticate_spec_mcp_principal(&fx, &parent_spec)?;
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: parent_req,
            session_key: parent_key.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-parent-child"),
            commands: Vec::new(),
        },
    )
    .await?;
    let (parent_turn, _, _) = recv_run_turn_with_model(&mut ws, &parent_key).await?;

    let child_spawned: SpawnOutput = fx
        .call_ok(
            &parent_principal,
            BoardTool::SubagentSpawn,
            json!({ "role": "scratch", "prompt": "Child work" }),
        )
        .await?;
    assert!(child_spawned.subagent_id > 0);
    let (_, _, child_spec) = recv_start_session_spec(&mut ws).await?;
    assert!(child_spec.tool_policy.disable_subagents);

    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: parent_key,
            turn_id: parent_turn,
            event_seq: None,
            event: HarnessTurnEvent::TurnFailed {
                message: String::from("HTTP 401 Unauthorized: invalid API key"),
            },
        },
    )
    .await?;

    let parent_failed =
        wait_for_subagent_status(&fx.bus, &fx.store, parent_id, SubagentStatus::Failed).await?;
    assert_eq!(parent_failed.model, "pi-primary");

    drop(ws);
    fx.finish().await
}

fn seed_live_revalidation_fallback_models(
    fx: &SubagentFixture,
) -> Result<HarnessId, SubagentTestError> {
    use beamshift_core::harness_consent::HarnessConsentStore;
    use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};

    let cc = HarnessId::parse("cc")?;
    assert!(fx.store.set_stored_harness_consent(&cc, true)?);
    assert!(fx.store.replace_harness_models_if_allowed(
        &fx.harness,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model_entry(&fx.harness, "pi-primary", "Pi Primary"),
            catalog_model_entry(&fx.harness, "pi-disabled-mid", "Pi Disabled Mid"),
            catalog_model_entry(&fx.harness, "pi-final", "Pi Final"),
        ],
    )?);
    assert!(fx.store.replace_harness_models_if_allowed(
        &cc,
        CatalogWriteGate::Unconditional,
        &[catalog_model_entry(&cc, "cc-revoked", "CC Revoked")],
    )?);
    fx.store.set_model_role_default(
        ModelRole::Implementer,
        &[
            RoleModelEntry::Specific {
                harness: fx.harness.clone(),
                model_id: String::from("pi-primary"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::Specific {
                harness: cc.clone(),
                model_id: String::from("cc-revoked"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::Specific {
                harness: fx.harness.clone(),
                model_id: String::from("pi-disabled-mid"),
                reasoning_effort: ReasoningEffort::Medium,
            },
            RoleModelEntry::Specific {
                harness: fx.harness.clone(),
                model_id: String::from("pi-final"),
                reasoning_effort: ReasoningEffort::Low,
            },
        ],
    )?;
    Ok(cc)
}

#[tokio::test]
async fn subagent_role_chain_fallback_revalidates_live_consent_and_curation()
-> Result<(), SubagentTestError> {
    use beamshift_core::harness_consent::HarnessConsentStore;
    use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};

    let fx = SubagentFixture::new("beamshift-subagent-live-consent-fb").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    let cc = seed_live_revalidation_fallback_models(&fx)?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "implementer", "prompt": "Test live fallback skip" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let (req1, key1, spec1) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(spec1.model, "pi-primary");
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: req1,
            session_key: key1.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-live-1"),
            commands: Vec::new(),
        },
    )
    .await?;
    let (turn1, _, _) = recv_run_turn_with_model(&mut ws, &key1).await?;

    assert!(!fx.store.set_stored_harness_consent(&cc, false)?);
    let curation = fx
        .store
        .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
            harness: fx.harness.clone(),
            model_id: String::from("pi-disabled-mid"),
            enabled: Some(false),
            display_name: None,
        })?;
    assert!(curation.is_explicitly_disabled(&fx.harness, "pi-disabled-mid"));

    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: key1.clone(),
            turn_id: turn1,
            event_seq: None,
            event: HarnessTurnEvent::TurnFailed {
                message: String::from("HTTP 401 Unauthorized: invalid API key"),
            },
        },
    )
    .await?;

    let (req2, key2, spec2) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(key2, key1);
    assert_eq!(spec2.harness, fx.harness);
    assert_eq!(spec2.model, "pi-final");
    let principal = authenticate_spec_mcp_principal(&fx, &spec2)?;
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: req2,
            session_key: key2.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-live-2"),
            commands: Vec::new(),
        },
    )
    .await?;
    let (_, _, model2) = recv_run_turn_with_model(&mut ws, &key2).await?;
    assert_eq!(model2.as_deref(), Some("pi-final"));

    let submitted: SubmitOutput = fx
        .call_ok(
            &principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "Completed on final", "content": "Final result" }),
        )
        .await?;
    assert_eq!(submitted.status, "completed");
    let completed =
        wait_for_subagent_status(&fx.bus, &fx.store, sub_id, SubagentStatus::Completed).await?;
    assert_eq!(completed.harness, fx.harness);
    assert_eq!(completed.model, "pi-final");
    assert_eq!(completed.reasoning_effort, ReasoningEffort::Low);

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn subagent_initial_attempt_honors_detach_signal_without_failing()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-initial-detach").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "implementer", "prompt": "Detach during start_session" }),
        )
        .await?;
    let sub_id = SubagentId::new(spawned.subagent_id);
    let (_, start_key, _) = recv_start_session_spec(&mut ws).await?;
    assert_eq!(start_key.as_str(), format!("subagent-{}", sub_id.as_i64()));

    fx.runtime.subagents.begin_detach_for_shutdown();
    fx.runtime.subagents.shutdown(true).await;

    let stored = fx
        .store
        .get_subagent(sub_id)?
        .ok_or(SubagentTestError::Unexpected("missing detached subagent"))?;
    assert_eq!(stored.status, SubagentStatus::Running);
    assert!(stored.error_message.is_none());

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn reviewer_skip_default_skills_omits_default_skills_and_review_protocol()
-> Result<(), SubagentTestError> {
    use beamshift_core::subagent::SubagentAttenuation;

    let fx = SubagentFixture::new("beamshift-subagent-skip-skills").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let run = fx
        .runtime
        .subagents
        .spawn_subagent(
            &pm,
            super::SpawnSubagentRequest {
                role: String::from("code-review-correctness"),
                skill_role: Some(beamshift_skills::SkillRole::Reviewer),
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Audit lens"),
                model: None,
                reasoning_effort: None,
                workspace_subdir: String::new(),
                attenuation: SubagentAttenuation::default(),
                read_only: true,
                review_link: None,
                skip_default_skills: true,
                extra_context_items: vec![InjectedContextItem {
                    id: String::from("custom-lens"),
                    title: String::from("Custom Lens"),
                    kind: InjectedItemKind::ReviewLens,
                    content: String::from("Custom lens instructions"),
                }],
                invocation_capture: None,
            },
        )
        .await?;
    assert_eq!(run.status, SubagentStatus::Running);

    let (start_req_id, session_key, spec) = recv_start_session_spec(&mut ws).await?;
    assert!(spec.tool_policy.read_only);
    let system_prompt =
        spec.system_prompt_append
            .as_deref()
            .ok_or(SubagentTestError::Unexpected(
                "missing system_prompt_append",
            ))?;
    assert!(!system_prompt.contains("Custom lens instructions"));
    assert!(!system_prompt.contains(beamshift_skills::review_protocol()));
    assert!(!system_prompt.contains("# Beamshift Engineering Guidance"));

    let blocks = fx.store.list_blocks(run.ledger_conversation_id)?;
    let injected = blocks
        .iter()
        .find_map(|block| match &block.payload {
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items,
            } => {
                assert!(block.frontend_visible);
                Some(items)
            }
            _ => None,
        })
        .ok_or(SubagentTestError::Unexpected(
            "expected SkillInjection block for custom lens",
        ))?;
    assert_eq!(injected.len(), 1);
    assert_eq!(injected[0].kind, InjectedItemKind::ReviewLens);
    assert_eq!(injected[0].id, "custom-lens");
    assert_eq!(injected[0].content, "Custom lens instructions");

    send_agentd_msg(
        &mut ws,
        &AgentdToHost::SessionReady {
            request_id: start_req_id,
            session_key: session_key.clone(),
            harness: fx.harness.clone(),
            session_id: String::from("sess-skip-skills"),
            commands: Vec::new(),
        },
    )
    .await?;
    let (_, initial_prompt) = accept_turn(&mut ws, &session_key).await?;
    assert!(initial_prompt.contains("Custom lens instructions"));
    assert!(initial_prompt.contains("Audit lens"));
    assert!(!initial_prompt.contains(beamshift_skills::review_protocol()));

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn read_only_coding_subagent_rejects_missing_subdir_without_creating_it()
-> Result<(), SubagentTestError> {
    use beamshift_core::subagent::{SubagentAttenuation, SubagentValidationError};

    let fx = SubagentFixture::new("beamshift-subagent-ro-coding-no-mkdir").await?;
    let project_root = TempDirGuard::new("beamshift-subagent-ro-coding-proj")?;
    let existing_subdir = project_root.path.join("existing/sub");
    fs::create_dir_all(&existing_subdir)?;
    let (coding_conv_id, coding_principal) =
        setup_coding_subagent_caller(&fx, &project_root.path).await?;
    let mut coding_ws = fx.connect_mock_peer(coding_conv_id).await?;

    let missing_err = fx
        .runtime
        .subagents
        .spawn_subagent(
            &coding_principal,
            super::SpawnSubagentRequest {
                role: String::from("reviewer"),
                skill_role: Some(beamshift_skills::SkillRole::Reviewer),
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Review missing subdir"),
                model: None,
                reasoning_effort: None,
                workspace_subdir: String::from("does/not/exist"),
                attenuation: SubagentAttenuation::default(),
                read_only: true,
                review_link: None,
                skip_default_skills: false,
                extra_context_items: Vec::new(),
                invocation_capture: None,
            },
        )
        .await;
    assert!(matches!(
        missing_err,
        Err(SubagentRuntimeError::Validation(
            SubagentValidationError::InvalidWorkspaceSubdir { ref raw }
        )) if raw == "does/not/exist"
    ));
    assert!(!project_root.path.join("does").exists());

    let ok_coding = fx
        .runtime
        .subagents
        .spawn_subagent(
            &coding_principal,
            super::SpawnSubagentRequest {
                role: String::from("reviewer"),
                skill_role: Some(beamshift_skills::SkillRole::Reviewer),
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Review existing subdir"),
                model: None,
                reasoning_effort: None,
                workspace_subdir: String::from("existing/sub"),
                attenuation: SubagentAttenuation::default(),
                read_only: true,
                review_link: None,
                skip_default_skills: false,
                extra_context_items: Vec::new(),
                invocation_capture: None,
            },
        )
        .await?;
    assert_eq!(ok_coding.workspace_subdir, "existing/sub");
    let (_, _, coding_spec) = recv_start_session_spec(&mut coding_ws).await?;
    assert!(coding_spec.tool_policy.read_only);
    assert_eq!(
        PathBuf::from(&coding_spec.cwd),
        fs::canonicalize(&existing_subdir)?
    );

    drop(coding_ws);
    fx.finish().await
}

#[tokio::test]
async fn read_only_manager_subagent_keeps_workspace_root_without_creating_subdir()
-> Result<(), SubagentTestError> {
    use beamshift_core::subagent::SubagentAttenuation;

    let fx = SubagentFixture::new("beamshift-subagent-ro-pm-no-mkdir").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut pm_ws = fx.connect_mock_peer(fx.conv_id).await?;
    let ok_pm = fx
        .runtime
        .subagents
        .spawn_subagent(
            &pm,
            super::SpawnSubagentRequest {
                role: String::from("reviewer"),
                skill_role: Some(beamshift_skills::SkillRole::Reviewer),
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Review from manager"),
                model: None,
                reasoning_effort: None,
                workspace_subdir: String::from("never-created/nested"),
                attenuation: SubagentAttenuation::default(),
                read_only: true,
                review_link: None,
                skip_default_skills: false,
                extra_context_items: Vec::new(),
                invocation_capture: None,
            },
        )
        .await?;
    assert_eq!(ok_pm.workspace_subdir, "never-created/nested");
    let (_, _, pm_spec) = recv_start_session_spec(&mut pm_ws).await?;
    assert!(pm_spec.tool_policy.read_only);
    assert!(!pm_spec.cwd.ends_with("never-created/nested"));
    assert!(!PathBuf::from(&pm_spec.cwd).join("never-created").exists());

    drop(pm_ws);
    fx.finish().await
}

fn assert_model_not_allowed(
    outcome: &Result<super::ResolvedSubagentModelPlan, SubagentRuntimeError>,
    context: &str,
) {
    assert!(
        matches!(
            outcome,
            Err(SubagentRuntimeError::ConfigSelection {
                source: crate::manager_catalog::CatalogSelectionError::ModelNotAllowed,
            })
        ),
        "expected {context} to be rejected as ModelNotAllowed"
    );
}

#[tokio::test]
async fn subagent_blocks_disabled_model_across_sibling_aliases_and_variants()
-> Result<(), SubagentTestError> {
    use beamshift_core::harness_consent::HarnessConsentStore;
    use beamshift_core::manager_catalog::HarnessModelAliasRecord;
    use beamshift_core::model_curation::{DiscoveredModelOverrideSpec, ModelCurationStore};
    use beamshift_core::model_roles::ModelRole;

    let fx = SubagentFixture::new("beamshift-subagent-disabled-alias").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let cc = HarnessId::parse("cc")?;
    assert!(fx.store.set_stored_harness_consent(&cc, true)?);
    assert!(fx.store.replace_harness_models_if_allowed(
        &cc,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model_entry(&cc, "claude-opus-5-6", "Claude Opus 5.6"),
            catalog_model_entry(&cc, "claude-opus-5-6[1m]", "Claude Opus 5.6 1M"),
            catalog_model_entry(&cc, "opus", "Opus"),
        ],
    )?);
    assert!(fx.store.upsert_harness_model_aliases_if_allowed(
        &cc,
        CatalogWriteGate::Unconditional,
        &[HarnessModelAliasRecord {
            harness: cc.clone(),
            wire_alias: String::from("opus"),
            resolved_model_id: String::from("claude-opus-5-6"),
        }],
    )?);
    let curation = fx
        .store
        .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
            harness: cc.clone(),
            model_id: String::from("claude-opus-5-6"),
            enabled: Some(false),
            display_name: None,
        })?;
    assert!(curation.is_explicitly_disabled(&cc, "claude-opus-5-6"));

    let listed = fx.runtime.subagents.list_models(&pm).await?;
    let listed_slugs: Vec<&str> = listed.iter().map(|m| m.slug.as_str()).collect();
    assert!(!listed_slugs.contains(&"claude-opus-5-6"));
    assert!(!listed_slugs.contains(&"opus"));

    for blocked in ["claude-opus-5-6", "opus", "claude-opus-5-6[1m]"] {
        let explicit_err = fx
            .runtime
            .subagents
            .resolve_subagent_config(fx.conv_id, Some(blocked), None, None)
            .await;
        assert_model_not_allowed(&explicit_err, blocked);
    }

    for inherited in ["opus", "claude-opus-5-6[1m]"] {
        let appended = fx.store.append_blocks(
            fx.conv_id,
            &[NewBlock::hidden(BlockPayload::ConversationConfig {
                harness: cc.as_str().to_owned(),
                model: inherited.to_owned(),
                reasoning_effort: ReasoningEffort::High,
            })],
        )?;
        assert_eq!(appended.len(), 1);
        let default_err = fx
            .runtime
            .subagents
            .resolve_subagent_config(fx.conv_id, None, None, None)
            .await;
        assert_model_not_allowed(&default_err, inherited);
        let role_err = fx
            .runtime
            .subagents
            .resolve_subagent_config(fx.conv_id, None, None, Some(ModelRole::CodeReviewer))
            .await;
        assert_model_not_allowed(&role_err, inherited);
    }

    fx.finish().await
}

fn sample_sealed_prefix_extra_items() -> Vec<InjectedContextItem> {
    vec![
        InjectedContextItem {
            id: String::from("lens-safety"),
            title: String::from("Safety Lens"),
            kind: InjectedItemKind::ReviewLens,
            content: String::from("Inspect every invariant boundary."),
        },
        InjectedContextItem {
            id: String::from("author-watchpoint"),
            title: String::from("author-watchpoint"),
            kind: InjectedItemKind::ModelGuidance,
            content: String::from("Verify error paths are not silently dropped."),
        },
    ]
}

fn assert_sealed_prefix_ledger_and_prompt(
    blocks: &[beamshift_core::ledger::Block],
    sys_prompt: &str,
    initial_prompt: &str,
) -> Result<(), SubagentTestError> {
    assert!(sys_prompt.contains("strict read-only mode"));
    for forbidden in [
        "writing-rust",
        beamshift_skills::review_protocol(),
        "Inspect every invariant boundary.",
        "Verify error paths are not silently dropped.",
        "# Beamshift Engineering Guidance",
        "# Subagent Context & Guidance",
    ] {
        assert!(!sys_prompt.contains(forbidden));
    }

    let items = assert_sealed_prefix_and_subagent_start_injection(blocks, sys_prompt)?;
    assert!(
        items
            .iter()
            .any(|item| item.kind == InjectedItemKind::Skill && item.id == "writing-rust")
    );
    assert_injected_item(
        items,
        InjectedItemKind::ReviewProtocol,
        "review-protocol",
        beamshift_skills::review_protocol(),
    );
    assert_injected_item(
        items,
        InjectedItemKind::ReviewLens,
        "lens-safety",
        "Inspect every invariant boundary.",
    );
    assert_injected_item(
        items,
        InjectedItemKind::ModelGuidance,
        "author-watchpoint",
        "Verify error paths are not silently dropped.",
    );
    assert_eq!(
        initial_prompt,
        super::prompt::project_subagent_initial_turn_prompt(blocks)
    );
    for expected in [
        "# Subagent Context & Guidance",
        "writing-rust",
        beamshift_skills::review_protocol(),
        "Inspect every invariant boundary.",
        "Verify error paths are not silently dropped.",
    ] {
        assert!(initial_prompt.contains(expected));
    }
    assert!(initial_prompt.ends_with("Review src/lib.rs for safety"));
    Ok(())
}

#[tokio::test]
async fn subagent_sealed_system_prefix_excludes_skills_and_projects_initial_turn_from_ledger()
-> Result<(), SubagentTestError> {
    use beamshift_core::subagent::SubagentAttenuation;

    let fx = SubagentFixture::new("beamshift-subagent-sealed-prefix").await?;
    let project_root = TempDirGuard::new("beamshift-subagent-sealed-proj")?;
    fs::create_dir_all(project_root.path.join("src"))?;
    fs::write(project_root.path.join("src/lib.rs"), "pub fn check() {}\n")?;
    let (coding_conv_id, coding_principal) =
        setup_coding_subagent_caller(&fx, &project_root.path).await?;
    let mut ws = fx.connect_mock_peer(coding_conv_id).await?;

    let run = fx
        .runtime
        .subagents
        .spawn_subagent(
            &coding_principal,
            super::SpawnSubagentRequest {
                role: String::from("reviewer"),
                skill_role: Some(beamshift_skills::SkillRole::Reviewer),
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Review src/lib.rs for safety"),
                model: None,
                reasoning_effort: None,
                workspace_subdir: String::new(),
                attenuation: SubagentAttenuation::default(),
                read_only: true,
                review_link: None,
                skip_default_skills: false,
                extra_context_items: sample_sealed_prefix_extra_items(),
                invocation_capture: None,
            },
        )
        .await?;

    let (start_req, session_key, spec) = recv_start_session_spec(&mut ws).await?;
    let sys_prompt = spec
        .system_prompt_append
        .as_deref()
        .ok_or(SubagentTestError::Unexpected(
            "missing system_prompt_append",
        ))?;
    let blocks = fx.store.list_blocks(run.ledger_conversation_id)?;
    let initial_prompt = ready_session_and_accept_initial_prompt(
        &fx,
        &mut ws,
        start_req,
        &session_key,
        "sess-sealed-prefix",
    )
    .await?;
    assert_sealed_prefix_ledger_and_prompt(&blocks, sys_prompt, &initial_prompt)?;

    drop(ws);
    fx.finish().await
}

async fn spawn_nested_opus_child(
    fx: &SubagentFixture,
    parent_principal: &McpPrincipal,
    ws: &mut MockWsStream,
    role: &str,
    prompt: &str,
    session_id: &str,
) -> Result<(SubagentId, StartedSubagentSession), SubagentTestError> {
    let spawned: SpawnOutput = fx
        .call_ok(
            parent_principal,
            BoardTool::SubagentSpawn,
            json!({
                "role": role,
                "prompt": prompt,
                "model": "claude-opus-5-5"
            }),
        )
        .await?;
    let session = accept_started_session(fx, ws, session_id).await?;
    let (turn_id, _) = accept_turn(ws, &session.session_key).await?;
    assert!(!turn_id.is_empty());
    Ok((SubagentId::new(spawned.subagent_id), session))
}

fn assert_parent_subagent_child_ledger_state(
    blocks: &[beamshift_core::ledger::Block],
    expected_child_id: SubagentId,
    expected_summary: &str,
    expected_guidance_blocks: usize,
) {
    assert!(blocks.iter().any(|block| {
        block.frontend_visible
            && matches!(
                &block.payload,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(id),
                    summary,
                    ..
                } if *id == expected_child_id && summary == expected_summary
            )
    }));
    let guidance_blocks = blocks
        .iter()
        .filter(|block| {
            block.frontend_visible
                && matches!(
                    &block.payload,
                    BlockPayload::SkillInjection {
                        phase: SkillInjectionPhase::ModelGuidance,
                        items,
                    } if items.iter().any(|item| {
                        item.kind == InjectedItemKind::ModelGuidance && item.id == "claude-opus"
                    })
                )
        })
        .count();
    assert_eq!(guidance_blocks, expected_guidance_blocks);
    let user_text_count = blocks
        .iter()
        .filter(|block| {
            matches!(
                block.payload,
                BlockPayload::Text {
                    role: Role::User,
                    ..
                }
            )
        })
        .count();
    assert_eq!(user_text_count, 1);
}

async fn complete_turn_and_submit_child(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    parent_key: &SessionKey,
    parent_turn_id: String,
    child_principal: &McpPrincipal,
    summary: &str,
    content: &str,
) -> Result<(String, String), SubagentTestError> {
    send_agentd_msg(
        ws,
        &AgentdToHost::TurnEvent {
            session_key: parent_key.clone(),
            turn_id: parent_turn_id,
            event_seq: None,
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
        },
    )
    .await?;
    let submitted: SubmitOutput = fx
        .call_ok(
            child_principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": summary, "content": content }),
        )
        .await?;
    assert_eq!(submitted.status, "completed");
    accept_turn_for_key(ws, parent_key).await
}

#[tokio::test]
async fn nested_child_completion_persists_notification_and_deduplicates_model_guidance_in_parent_ledger()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-nested-guidance").await?;
    assert!(fx.store.replace_harness_models_if_allowed(
        &fx.harness,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model_entry(&fx.harness, "pi-fast", "Pi Fast"),
            catalog_model_entry(&fx.harness, "claude-opus-5-5", "Claude Opus 5.5"),
        ],
    )?);

    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let parent_spawn: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "coordinator",
                "prompt": "Coordinate two opus workers",
                "allow_nested_subagents": true
            }),
        )
        .await?;
    let parent_run = fx
        .store
        .get_subagent(SubagentId::new(parent_spawn.subagent_id))?
        .ok_or(SubagentTestError::Unexpected("missing parent subagent"))?;
    let parent_session = accept_started_session(&fx, &mut ws, "sess-nested-parent").await?;
    let (parent_turn_1, _) = accept_turn(&mut ws, &parent_session.session_key).await?;

    let (child_1_id, child_1_session) = spawn_nested_opus_child(
        &fx,
        &parent_session.principal,
        &mut ws,
        "worker-1",
        "First opus audit",
        "sess-nested-child-1",
    )
    .await?;
    let (child_2_id, child_2_session) = spawn_nested_opus_child(
        &fx,
        &parent_session.principal,
        &mut ws,
        "worker-2",
        "Second opus audit",
        "sess-nested-child-2",
    )
    .await?;

    let (parent_turn_2, wake_prompt_1) = complete_turn_and_submit_child(
        &fx,
        &mut ws,
        &parent_session.session_key,
        parent_turn_1,
        &child_1_session.principal,
        "First child complete",
        "Child 1 findings",
    )
    .await?;
    assert!(wake_prompt_1.contains("First child complete"));
    assert!(wake_prompt_1.contains("# Model Guidance"));
    assert!(wake_prompt_1.contains("## claude-opus"));
    let parent_blocks_first = fx.store.list_blocks(parent_run.ledger_conversation_id)?;
    assert_parent_subagent_child_ledger_state(
        &parent_blocks_first,
        child_1_id,
        "First child complete",
        1,
    );

    let (_, wake_prompt_2) = complete_turn_and_submit_child(
        &fx,
        &mut ws,
        &parent_session.session_key,
        parent_turn_2,
        &child_2_session.principal,
        "Second child complete",
        "Child 2 findings",
    )
    .await?;
    assert!(wake_prompt_2.contains("Second child complete"));
    assert!(!wake_prompt_2.contains("# Model Guidance"));
    assert!(!wake_prompt_2.contains("## claude-opus"));
    let parent_blocks_second = fx.store.list_blocks(parent_run.ledger_conversation_id)?;
    assert_parent_subagent_child_ledger_state(
        &parent_blocks_second,
        child_2_id,
        "Second child complete",
        1,
    );

    drop(ws);
    fx.finish().await
}

async fn accept_resume_turn_for_key(
    ws: &mut MockWsStream,
    expected_key: &SessionKey,
    expected_turn_id: &str,
    expected_after_seq: u64,
) -> Result<(), SubagentTestError> {
    loop {
        match recv_host_command(ws).await? {
            HostToAgentd::ResumeTurnStream {
                request_id,
                session_key,
                turn_id,
                after_seq,
            } if session_key == *expected_key => {
                assert_eq!(turn_id, expected_turn_id);
                assert_eq!(after_seq, expected_after_seq);
                send_agentd_msg(
                    ws,
                    &AgentdToHost::TurnAccepted {
                        request_id,
                        session_key,
                        turn_id,
                    },
                )
                .await?;
                return Ok(());
            }
            HostToAgentd::AckTurnEvents { .. } | HostToAgentd::CloseSession { .. } => {}
            other => {
                tracing::debug!(
                    ?other,
                    "ignoring unrelated host command while waiting for ResumeTurnStream"
                );
            }
        }
    }
}

async fn emit_inflight_tool_call_and_commit_child(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    parent_session: &StartedSubagentSession,
    parent_ledger_conv_id: ConversationId,
    parent_turn_1: &str,
    child_id: SubagentId,
    child_principal: &McpPrincipal,
) -> Result<beamshift_core::ledger::BlockId, SubagentTestError> {
    for (seq, event) in [
        (
            None,
            HarnessTurnEvent::ToolCallStart {
                stream_id: String::from("tc-mid"),
                call_id: String::from("call-mid-reattach"),
                name: String::from("read_file"),
            },
        ),
        (
            Some(1),
            HarnessTurnEvent::ToolCallEnd {
                call_id: String::from("call-mid-reattach"),
                name: String::from("read_file"),
                input: String::from("{}"),
            },
        ),
    ] {
        send_agentd_msg(
            ws,
            &AgentdToHost::TurnEvent {
                session_key: parent_session.session_key.clone(),
                turn_id: parent_turn_1.to_owned(),
                event_seq: seq,
                event,
            },
        )
        .await?;
    }
    let tool_call_block_id = wait_for_ledger_condition(&fx.bus, || {
        let blocks = fx.store.list_blocks(parent_ledger_conv_id)?;
        Ok(blocks.iter().find_map(|block| match &block.payload {
            BlockPayload::ToolCall { call_id, .. } if call_id == "call-mid-reattach" => {
                Some(block.id)
            }
            _ => None,
        }))
    })
    .await?;

    let submitted: SubmitOutput = fx
        .call_ok(
            child_principal,
            BoardTool::SubagentSubmitResult,
            json!({ "summary": "Mid-turn child complete", "content": "Child details" }),
        )
        .await?;
    assert_eq!(submitted.status, "completed");
    wait_for_ledger_condition(&fx.bus, || {
        let blocks = fx.store.list_blocks(parent_ledger_conv_id)?;
        let committed = blocks.iter().any(|block| {
            matches!(
                &block.payload,
                BlockPayload::SubagentNotification {
                    subagent_id: Some(id),
                    summary,
                    ..
                } if *id == child_id && summary == "Mid-turn child complete"
            )
        });
        Ok(committed.then_some(()))
    })
    .await?;
    Ok(tool_call_block_id)
}

async fn finish_reattached_turn_and_verify(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    session_key: &SessionKey,
    parent_id: SubagentId,
    parent_ledger_conv_id: ConversationId,
    parent_turn_1: &str,
    tool_call_block_id: beamshift_core::ledger::BlockId,
) -> Result<(), SubagentTestError> {
    accept_resume_turn_for_key(ws, session_key, parent_turn_1, 1).await?;
    for (seq, event) in [
        (
            2,
            HarnessTurnEvent::ToolResult {
                call_id: String::from("call-mid-reattach"),
                content: String::from("mid-turn result ok"),
            },
        ),
        (3, HarnessTurnEvent::TurnCompleted { cancelled: false }),
    ] {
        send_agentd_msg(
            ws,
            &AgentdToHost::TurnEvent {
                session_key: session_key.clone(),
                turn_id: parent_turn_1.to_owned(),
                event_seq: Some(seq),
                event,
            },
        )
        .await?;
    }

    let (_, wake_prompt) = accept_turn_for_key(ws, session_key).await?;
    assert!(wake_prompt.contains("Mid-turn child complete"));
    assert!(wake_prompt.contains("# Model Guidance"));
    assert!(wake_prompt.contains("## claude-opus"));

    let blocks_after = fx.store.list_blocks(parent_ledger_conv_id)?;
    assert!(blocks_after.iter().any(|block| {
        matches!(
            &block.payload,
            BlockPayload::ToolResult {
                call_id,
                source_block_id,
                content,
                ..
            } if call_id == "call-mid-reattach"
                && *source_block_id == tool_call_block_id
                && content == "mid-turn result ok"
        )
    }));
    let refreshed_parent =
        fx.store
            .get_subagent(parent_id)?
            .ok_or(SubagentTestError::Unexpected(
                "missing parent after reattach",
            ))?;
    assert_eq!(refreshed_parent.nudge_count, 0);
    Ok(())
}

fn build_reattached_manager(
    fx: &SubagentFixture,
    shutdown: CancellationToken,
) -> Arc<super::SubagentManager> {
    super::SubagentManager::new(super::SubagentManagerConfig {
        store: Arc::clone(&fx.store),
        harnesses: Arc::clone(&fx.runtime.subagents.harnesses),
        bus: Arc::clone(&fx.bus),
        agentd: Arc::clone(&fx.runtime.agentd),
        mcp_auth: Arc::clone(&fx.runtime.mcp_auth),
        manager_vms: Arc::clone(&fx.runtime.manager_vms),
        manager_runner: Arc::clone(&fx.runtime.manager_runner),
        shutdown,
    })
}

fn live_active_turn_snapshot(
    fx: &SubagentFixture,
    session_key: &SessionKey,
    session_id: &str,
    turn_id: &str,
    last_seq: u64,
) -> LiveSessionSnapshot {
    LiveSessionSnapshot {
        session_key: session_key.clone(),
        session_id: session_id.to_owned(),
        harness: fx.harness.clone(),
        commands: Vec::new(),
        active_turn: Some(LiveTurnSnapshot {
            turn_id: turn_id.to_owned(),
            origin: TurnOrigin::Prompt,
            completed: false,
            first_available_seq: 1,
            last_seq,
            buffered_count: 0,
            background_tasks: Vec::new(),
            waiting_for_background: false,
        }),
        completed_unacked_turns: Vec::new(),
    }
}

#[tokio::test]
async fn reattached_parent_subagent_preserves_inflight_tool_call_and_delivers_committed_child_notification()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-reattach-midturn").await?;
    assert!(fx.store.replace_harness_models_if_allowed(
        &fx.harness,
        CatalogWriteGate::Unconditional,
        &[
            catalog_model_entry(&fx.harness, "pi-fast", "Pi Fast"),
            catalog_model_entry(&fx.harness, "claude-opus-5-5", "Claude Opus 5.5"),
        ],
    )?);

    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx
        .connect_mock_peer_with_reconnect_resume(fx.conv_id)
        .await?;
    let peer_id = fx
        .runtime
        .agentd
        .connected_peer_for_conversation(fx.conv_id)
        .ok_or(SubagentTestError::Unexpected("missing connected peer"))?;

    let parent_spawn: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "coordinator",
                "prompt": "Run tool and await child",
                "allow_nested_subagents": true
            }),
        )
        .await?;
    let parent_id = SubagentId::new(parent_spawn.subagent_id);
    let parent_run = fx
        .store
        .get_subagent(parent_id)?
        .ok_or(SubagentTestError::Unexpected("missing parent subagent"))?;
    let parent_session = accept_started_session(&fx, &mut ws, "sess-reattach-parent").await?;
    let (parent_turn_1, _) = accept_turn(&mut ws, &parent_session.session_key).await?;
    let (child_id, child_session) = spawn_nested_opus_child(
        &fx,
        &parent_session.principal,
        &mut ws,
        "worker-opus",
        "Check invariants",
        "sess-reattach-child",
    )
    .await?;
    let tool_call_block_id = emit_inflight_tool_call_and_commit_child(
        &fx,
        &mut ws,
        &parent_session,
        parent_run.ledger_conversation_id,
        &parent_turn_1,
        child_id,
        &child_session.principal,
    )
    .await?;

    fx.runtime.subagents.begin_detach_for_shutdown();
    fx.runtime.subagents.shutdown(true).await;

    let reattached_shutdown = CancellationToken::new();
    let reattached = build_reattached_manager(&fx, reattached_shutdown.clone());
    let snapshot = live_active_turn_snapshot(
        &fx,
        &parent_session.session_key,
        "sess-reattach-parent",
        &parent_turn_1,
        1,
    );
    reattached
        .handle_peer_reconnected(fx.conv_id, peer_id, vec![snapshot])
        .await;

    finish_reattached_turn_and_verify(
        &fx,
        &mut ws,
        &parent_session.session_key,
        parent_id,
        parent_run.ledger_conversation_id,
        &parent_turn_1,
        tool_call_block_id,
    )
    .await?;

    reattached_shutdown.cancel();
    reattached.shutdown(false).await;
    drop(ws);
    fx.finish().await
}

fn assert_reinjected_start_prompt_and_ledger(
    store: &SqliteStore,
    ledger_conv_id: ConversationId,
    prompt: &str,
    expected_tail: &str,
    expected_start_count: usize,
    original_items: &[InjectedContextItem],
) -> Result<(), SubagentTestError> {
    for expected in [
        "# Subagent Context & Guidance",
        "writing-rust",
        beamshift_skills::review_protocol(),
        "Inspect every invariant boundary.",
        "Verify error paths are not silently dropped.",
        expected_tail,
    ] {
        assert!(prompt.contains(expected));
    }
    let blocks = store.list_blocks(ledger_conv_id)?;
    let start_blocks: Vec<&[InjectedContextItem]> = blocks
        .iter()
        .filter_map(|block| match &block.payload {
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items,
            } if block.frontend_visible => Some(items.as_slice()),
            _ => None,
        })
        .collect();
    assert_eq!(start_blocks.len(), expected_start_count);
    assert_eq!(start_blocks.last().copied(), Some(original_items));
    Ok(())
}

async fn send_compaction_and_wait_count(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    session_key: &SessionKey,
    turn_id: &str,
    ledger_conv_id: ConversationId,
    reason: beamshift_agent_protocol::CompactionReason,
    expected_count: usize,
) -> Result<(), SubagentTestError> {
    send_agentd_msg(
        ws,
        &AgentdToHost::TurnEvent {
            session_key: session_key.clone(),
            turn_id: turn_id.to_owned(),
            event_seq: None,
            event: HarnessTurnEvent::ContextCompacted { reason },
        },
    )
    .await?;
    wait_for_ledger_condition(&fx.bus, || {
        let count = fx
            .store
            .list_blocks(ledger_conv_id)?
            .iter()
            .filter(|block| {
                matches!(
                    block.payload,
                    BlockPayload::Status {
                        kind: StatusKind::Compacted { .. }
                    }
                )
            })
            .count();
        Ok((count == expected_count).then_some(()))
    })
    .await
}

async fn send_system_notice_and_wait(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    session_key: &SessionKey,
    turn_id: &str,
    ledger_conv_id: ConversationId,
) -> Result<(), SubagentTestError> {
    let expected = BlockPayload::SystemNotice {
        category: beamshift_core::ledger::SystemNoticeCategory::VmCpu,
        source: String::from("PreInvocation hook"),
        content: String::from("Over the last 5 minutes, processes kept 14.0 cores busy."),
    };
    send_agentd_msg(
        ws,
        &AgentdToHost::TurnEvent {
            session_key: session_key.clone(),
            turn_id: turn_id.to_owned(),
            event_seq: None,
            event: HarnessTurnEvent::SystemNotice {
                category: beamshift_agent_protocol::SystemNoticeCategoryWire::VmCpu,
                source: String::from("PreInvocation hook"),
                content: String::from("Over the last 5 minutes, processes kept 14.0 cores busy."),
            },
        },
    )
    .await?;
    wait_for_ledger_condition(&fx.bus, || {
        let found = fx
            .store
            .list_blocks(ledger_conv_id)?
            .into_iter()
            .any(|block| block.frontend_visible && block.payload == expected);
        Ok(found.then_some(()))
    })
    .await
}

async fn complete_turn_and_accept_next(
    ws: &mut MockWsStream,
    session_key: &SessionKey,
    turn_id: String,
) -> Result<(String, String), SubagentTestError> {
    send_agentd_msg(
        ws,
        &AgentdToHost::TurnEvent {
            session_key: session_key.clone(),
            turn_id,
            event_seq: None,
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
        },
    )
    .await?;
    accept_turn(ws, session_key).await
}

async fn send_steering_and_complete_turn(
    fx: &SubagentFixture,
    ws: &mut MockWsStream,
    principal: &McpPrincipal,
    subagent_id: SubagentId,
    session_key: &SessionKey,
    turn_id: String,
    message: &str,
) -> Result<(String, String), SubagentTestError> {
    let sent: SendMessageOutput = fx
        .call_ok(
            principal,
            BoardTool::SubagentSendMessage,
            json!({ "subagent_id": subagent_id.as_i64(), "message": message }),
        )
        .await?;
    assert!(sent.queued);
    complete_turn_and_accept_next(ws, session_key, turn_id).await
}

async fn spawn_reviewer_for_compaction_test(
    fx: &SubagentFixture,
    coding_principal: &McpPrincipal,
    ws: &mut MockWsStream,
) -> Result<
    (
        beamshift_core::subagent::SubagentRun,
        StartedSubagentSession,
        String,
        Vec<InjectedContextItem>,
    ),
    SubagentTestError,
> {
    use beamshift_core::subagent::SubagentAttenuation;

    let run = fx
        .runtime
        .subagents
        .spawn_subagent(
            coding_principal,
            super::SpawnSubagentRequest {
                role: String::from("reviewer"),
                skill_role: Some(beamshift_skills::SkillRole::Reviewer),
                actions: std::collections::BTreeSet::new(),
                prompt: String::from("Review src/lib.rs thoroughly"),
                model: None,
                reasoning_effort: None,
                workspace_subdir: String::new(),
                attenuation: SubagentAttenuation::default(),
                read_only: true,
                review_link: None,
                skip_default_skills: false,
                extra_context_items: sample_sealed_prefix_extra_items(),
                invocation_capture: None,
            },
        )
        .await?;
    let started = accept_started_session(fx, ws, "sess-compaction-reinject").await?;
    let (turn_1, _) = accept_turn(ws, &started.session_key).await?;
    let original_items = fx
        .store
        .list_blocks(run.ledger_conversation_id)?
        .into_iter()
        .find_map(|block| match block.payload {
            BlockPayload::SkillInjection {
                phase: SkillInjectionPhase::SubagentStart,
                items,
            } => Some(items),
            _ => None,
        })
        .ok_or(SubagentTestError::Unexpected(
            "missing initial SubagentStart injection block",
        ))?;
    Ok((run, started, turn_1, original_items))
}

#[tokio::test]
async fn subagent_reinjects_verbatim_start_context_after_compaction_on_nudge_and_steering()
-> Result<(), SubagentTestError> {
    use beamshift_agent_protocol::CompactionReason;

    let fx = SubagentFixture::new("beamshift-subagent-compaction-reinject").await?;
    let project_root = TempDirGuard::new("beamshift-subagent-compaction-proj")?;
    fs::create_dir_all(project_root.path.join("src"))?;
    fs::write(project_root.path.join("src/lib.rs"), "pub fn check() {}\n")?;
    let (coding_conv_id, coding_principal) =
        setup_coding_subagent_caller(&fx, &project_root.path).await?;
    let mut ws = fx.connect_mock_peer(coding_conv_id).await?;
    let (run, started, turn_1, original_items) =
        spawn_reviewer_for_compaction_test(&fx, &coding_principal, &mut ws).await?;

    send_compaction_and_wait_count(
        &fx,
        &mut ws,
        &started.session_key,
        &turn_1,
        run.ledger_conversation_id,
        CompactionReason::Automatic,
        1,
    )
    .await?;
    send_system_notice_and_wait(
        &fx,
        &mut ws,
        &started.session_key,
        &turn_1,
        run.ledger_conversation_id,
    )
    .await?;
    let (turn_2, nudge_prompt) =
        complete_turn_and_accept_next(&mut ws, &started.session_key, turn_1).await?;
    assert_reinjected_start_prompt_and_ledger(
        &fx.store,
        run.ledger_conversation_id,
        &nudge_prompt,
        "nudge 1/2",
        2,
        &original_items,
    )?;

    send_compaction_and_wait_count(
        &fx,
        &mut ws,
        &started.session_key,
        &turn_2,
        run.ledger_conversation_id,
        CompactionReason::Manual,
        2,
    )
    .await?;
    let (turn_3, steer_prompt) = send_steering_and_complete_turn(
        &fx,
        &mut ws,
        &coding_principal,
        run.id,
        &started.session_key,
        turn_2,
        "Inspect lock ordering.",
    )
    .await?;
    assert_reinjected_start_prompt_and_ledger(
        &fx.store,
        run.ledger_conversation_id,
        &steer_prompt,
        "Inspect lock ordering.",
        3,
        &original_items,
    )?;

    let (_, plain_prompt) = send_steering_and_complete_turn(
        &fx,
        &mut ws,
        &coding_principal,
        run.id,
        &started.session_key,
        turn_3,
        "Final check.",
    )
    .await?;
    assert_eq!(plain_prompt, "Final check.");
    assert_eq!(
        fx.store
            .list_blocks(run.ledger_conversation_id)?
            .iter()
            .filter(|block| matches!(
                block.payload,
                BlockPayload::SkillInjection {
                    phase: SkillInjectionPhase::SubagentStart,
                    ..
                }
            ))
            .count(),
        3
    );

    drop(ws);
    fx.finish().await
}

fn sample_review_lens_spawn_request(
    group_id: beamshift_core::code_review::ReviewGroupId,
    lens_id: &str,
    lens_title: &str,
) -> super::SpawnSubagentRequest {
    use beamshift_core::code_review::SubagentReviewLink;
    use beamshift_core::subagent::SubagentAttenuation;

    super::SpawnSubagentRequest {
        role: format!("code-review-{lens_id}"),
        skill_role: Some(beamshift_skills::SkillRole::Reviewer),
        actions: std::collections::BTreeSet::new(),
        prompt: format!("Inspect {lens_id}"),
        model: None,
        reasoning_effort: None,
        workspace_subdir: String::new(),
        attenuation: SubagentAttenuation::default(),
        read_only: true,
        skip_default_skills: true,
        extra_context_items: Vec::new(),
        review_link: Some(SubagentReviewLink {
            review_group_id: group_id,
            lens_id: lens_id.to_owned(),
            lens_title: lens_title.to_owned(),
        }),
        invocation_capture: None,
    }
}

#[tokio::test]
async fn stopping_review_group_blocks_concurrent_lens_spawn_and_registration()
-> Result<(), SubagentTestError> {
    use beamshift_core::code_review::{NewCodeReviewGroup, SubagentReviewLink};

    let fx = SubagentFixture::new("beamshift-subagent-stop-review-group").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;

    let group = fx.store.create_code_review_group(&NewCodeReviewGroup {
        project_id: fx.project_id.clone(),
        parent_conversation_id: fx.conv_id,
        base_ref: Some(String::from("main")),
        workspace_subdir: String::new(),
        board_task_key: None,
        touched_file_count: 2,
        is_rereview: false,
        skipped_lenses: Vec::new(),
    })?;

    let lens_one = fx
        .runtime
        .subagents
        .spawn_subagent(
            &pm,
            sample_review_lens_spawn_request(group.id, "correctness", "Correctness"),
        )
        .await?;
    let started_one = accept_started_session(&fx, &mut ws, "sess-review-stop-1").await?;
    let (turn_one, _) = accept_turn(&mut ws, &started_one.session_key).await?;
    assert!(!turn_one.is_empty());

    let guard = super::StoppingReviewGroupGuard::acquire(&fx.runtime.subagents.state, group.id);

    let spawn_err = fx
        .runtime
        .subagents
        .spawn_subagent(
            &pm,
            sample_review_lens_spawn_request(group.id, "architecture", "Architecture"),
        )
        .await;
    assert!(matches!(
        spawn_err,
        Err(SubagentRuntimeError::ReviewGroupStopping { id }) if id == group.id
    ));

    let in_flight_run = fx.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: fx.conv_id,
        parent_subagent_id: None,
        project_id: fx.project_id.clone(),
        role: String::from("code-review-quality"),
        task_prompt: String::from("Inspect quality"),
        workspace_subdir: String::new(),
        harness: fx.harness.clone(),
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffort::Medium,
        depth: 1,
        review_link: Some(SubagentReviewLink {
            review_group_id: group.id,
            lens_id: String::from("quality"),
            lens_title: String::from("Code Quality"),
        }),
        invocation: None,
    })?;
    let session_key = SessionKey::parse(format!("subagent-{}", in_flight_run.id.as_i64()))
        .map_err(|_| SubagentTestError::Unexpected("invalid session key"))?;
    let reg_err =
        fx.runtime
            .subagents
            .register_active_subagent(&in_flight_run, Uuid::new_v4(), &session_key);
    assert!(matches!(
        reg_err,
        Err(SubagentRuntimeError::ReviewGroupStopping { id }) if id == group.id
    ));

    guard.finish();

    let stopped = fx
        .runtime
        .subagents
        .stop_code_review_group_from_ui(&fx.project_id, fx.conv_id, group.id)
        .await?;
    assert!(stopped.iter().any(|run| run.id == lens_one.id));
    assert!(
        !beamshift_actor::lock_unpoison(&fx.runtime.subagents.state)
            .stopping_review_groups
            .contains_key(&group.id)
    );

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn subagent_waiting_for_background_cancels_turn_to_deliver_parent_steering()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-bg-wait-steer").await?;
    let project_root = TempDirGuard::new("beamshift-subagent-bg-wait-proj")?;
    fs::create_dir_all(project_root.path.join("src"))?;
    fs::write(project_root.path.join("src/lib.rs"), "pub fn check() {}\n")?;
    let (coding_conv_id, coding_principal) =
        setup_coding_subagent_caller(&fx, &project_root.path).await?;
    let mut ws = fx.connect_mock_peer(coding_conv_id).await?;
    let (run, started, turn_1, _) =
        spawn_reviewer_for_compaction_test(&fx, &coding_principal, &mut ws).await?;

    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: started.session_key.clone(),
            turn_id: turn_1.clone(),
            event_seq: Some(1),
            event: HarnessTurnEvent::TurnWaitingForBackground,
        },
    )
    .await?;

    let sent: SendMessageOutput = fx
        .call_ok(
            &coding_principal,
            BoardTool::SubagentSendMessage,
            json!({
                "subagent_id": run.id.as_i64(),
                "message": "Stop waiting and submit your result."
            }),
        )
        .await?;
    assert!(sent.queued);

    loop {
        match recv_host_command(&mut ws).await? {
            HostToAgentd::CancelTurn {
                session_key,
                turn_id,
                ..
            } if session_key == started.session_key && turn_id == turn_1 => break,
            HostToAgentd::AckTurnEvents { .. } => {}
            _ => {
                return Err(SubagentTestError::Unexpected(
                    "expected CancelTurn for background-waiting subagent",
                ));
            }
        }
    }

    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: started.session_key.clone(),
            turn_id: turn_1,
            event_seq: Some(2),
            event: HarnessTurnEvent::TurnCompleted { cancelled: true },
        },
    )
    .await?;

    let (_, steer_prompt) = accept_turn(&mut ws, &started.session_key).await?;
    assert_eq!(steer_prompt, "Stop waiting and submit your result.");

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn stale_steering_token_does_not_cancel_background_waiting_subagent_turn()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-bg-stale-token").await?;
    let project_root = TempDirGuard::new("beamshift-subagent-bg-stale-proj")?;
    fs::create_dir_all(project_root.path.join("src"))?;
    fs::write(project_root.path.join("src/lib.rs"), "pub fn check() {}\n")?;
    let (coding_conv_id, coding_principal) =
        setup_coding_subagent_caller(&fx, &project_root.path).await?;
    let mut ws = fx.connect_mock_peer(coding_conv_id).await?;
    let (run, started, turn_1, _) =
        spawn_reviewer_for_compaction_test(&fx, &coding_principal, &mut ws).await?;

    assert!(
        beamshift_actor::lock_unpoison(&fx.runtime.subagents.state)
            .active
            .get(&run.id)
            .is_some_and(|handle| {
                handle
                    .steering_tx
                    .send(super::SubagentSteering::LedgerPending)
                    .is_ok()
            })
    );
    for (seq, event) in [
        (1, HarnessTurnEvent::TurnWaitingForBackground),
        (2, HarnessTurnEvent::TurnResumedFromBackground),
        (3, HarnessTurnEvent::TurnCompleted { cancelled: false }),
    ] {
        send_agentd_msg(
            &mut ws,
            &AgentdToHost::TurnEvent {
                session_key: started.session_key.clone(),
                turn_id: turn_1.clone(),
                event_seq: Some(seq),
                event,
            },
        )
        .await?;
    }

    loop {
        match recv_host_command(&mut ws).await? {
            HostToAgentd::RunTurn { turn_id, .. } => {
                assert_ne!(turn_id, turn_1);
                break;
            }
            HostToAgentd::AckTurnEvents { .. } => {}
            _ => {
                return Err(SubagentTestError::Unexpected(
                    "stale steering token cancelled a background-waiting turn",
                ));
            }
        }
    }

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn reattached_background_waiting_subagent_delivers_steering_persisted_before_restart()
-> Result<(), SubagentTestError> {
    let fx = SubagentFixture::new("beamshift-subagent-bg-reattach-steer").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx
        .connect_mock_peer_with_reconnect_resume(fx.conv_id)
        .await?;
    let peer_id = fx
        .runtime
        .agentd
        .connected_peer_for_conversation(fx.conv_id)
        .ok_or(SubagentTestError::Unexpected("missing connected peer"))?;
    let spawned: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({ "role": "builder", "prompt": "Run the long build" }),
        )
        .await?;
    let run = fx
        .store
        .get_subagent(SubagentId::new(spawned.subagent_id))?
        .ok_or(SubagentTestError::Unexpected("missing subagent"))?;
    let session = accept_started_session(&fx, &mut ws, "sess-bg-reattach").await?;
    let (turn_1, _) = accept_turn(&mut ws, &session.session_key).await?;

    fx.runtime.subagents.begin_detach_for_shutdown();
    fx.runtime.subagents.shutdown(true).await;
    assert_eq!(
        fx.store
            .append_blocks(
                run.ledger_conversation_id,
                &[NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Stop waiting and report."),
                    queued_from: None,
                })],
            )?
            .len(),
        1
    );

    let reattached_shutdown = CancellationToken::new();
    let reattached = build_reattached_manager(&fx, reattached_shutdown.clone());
    let mut snapshot =
        live_active_turn_snapshot(&fx, &session.session_key, "sess-bg-reattach", &turn_1, 0);
    if let Some(turn) = snapshot.active_turn.as_mut() {
        turn.waiting_for_background = true;
    }
    reattached
        .handle_peer_reconnected(fx.conv_id, peer_id, vec![snapshot])
        .await;
    accept_resume_turn_for_key(&mut ws, &session.session_key, &turn_1, 0).await?;

    loop {
        match recv_host_command(&mut ws).await? {
            HostToAgentd::CancelTurn {
                session_key,
                turn_id,
                ..
            } if session_key == session.session_key && turn_id == turn_1 => break,
            HostToAgentd::AckTurnEvents { .. } => {}
            _ => {
                return Err(SubagentTestError::Unexpected(
                    "expected CancelTurn for reattached background-waiting subagent",
                ));
            }
        }
    }
    send_agentd_msg(
        &mut ws,
        &AgentdToHost::TurnEvent {
            session_key: session.session_key.clone(),
            turn_id: turn_1,
            event_seq: Some(1),
            event: HarnessTurnEvent::TurnCompleted { cancelled: true },
        },
    )
    .await?;
    let (_, steer_prompt) = accept_turn_for_key(&mut ws, &session.session_key).await?;
    assert_eq!(steer_prompt, "Stop waiting and report.");
    assert!(
        fx.store
            .get_subagent(run.id)?
            .is_some_and(|sub| sub.nudge_count == 0)
    );

    reattached_shutdown.cancel();
    reattached.shutdown(false).await;
    drop(ws);
    fx.finish().await
}

fn seed_invocation_provenance_catalog(fx: &SubagentFixture) -> Result<(), SubagentTestError> {
    use beamshift_core::model_roles::{ModelRole, ModelRolesStore, RoleModelEntry};

    let pi = fx.harness.clone();
    assert!(fx.store.replace_harness_models_if_allowed(
        &pi,
        CatalogWriteGate::Unconditional,
        &[
            CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-fast"),
                name: String::from("Pi Fast"),
                provider: None,
                context: Some(String::from("128k")),
                default_effort: ReasoningEffort::Medium,
                supported_efforts: vec![ReasoningEffort::Low, ReasoningEffort::Medium],
            },
            CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-high-only"),
                name: String::from("Pi High Only"),
                provider: None,
                context: Some(String::from("128k")),
                default_effort: ReasoningEffort::High,
                supported_efforts: vec![ReasoningEffort::High],
            },
        ],
    )?);
    fx.store.set_model_role_default(
        ModelRole::CodeReviewer,
        &[RoleModelEntry::Specific {
            harness: pi,
            model_id: String::from("pi-fast"),
            reasoning_effort: ReasoningEffort::Medium,
        }],
    )?;
    Ok(())
}

#[tokio::test]
async fn invocation_records_read_only_overrides_and_adjusted_effort()
-> Result<(), SubagentTestError> {
    use beamshift_core::mcp_auth::McpPermission;
    use beamshift_core::subagent_invocation::{ParameterProvenance, SubagentEffortSource};

    let fx = SubagentFixture::new("beamshift-invocation-ro-override").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_invocation_provenance_catalog(&fx)?;

    let reviewer_out: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "reviewer-audit",
                "skill_role": "reviewer",
                "prompt": "Audit read-only attenuation",
                "reasoning_effort": "xhigh",
                "allow_nested_subagents": true,
                "allowed_permissions": ["board:tasks:create", "git:read"]
            }),
        )
        .await?;
    let reviewer_id = SubagentId::new(reviewer_out.subagent_id);
    let reviewer_started = accept_started_session(&fx, &mut ws, "sess-ro-inv").await?;
    let (reviewer_turn, _) = accept_turn(&mut ws, &reviewer_started.session_key).await?;
    assert!(!reviewer_turn.is_empty());

    let reviewer_inv = fx
        .store
        .get_subagent_invocation(reviewer_id)?
        .ok_or(SubagentTestError::Unexpected("missing reviewer invocation"))?;
    assert!(reviewer_inv.read_only);
    assert!(!reviewer_inv.allow_nested_subagents);
    assert_eq!(
        reviewer_inv.allow_nested_subagents_provenance,
        ParameterProvenance::OverriddenReadOnly
    );
    assert_eq!(
        reviewer_inv.allowed_permissions,
        Some(std::collections::BTreeSet::from([McpPermission::GitRead]))
    );
    assert_eq!(
        reviewer_inv.allowed_permissions_provenance,
        ParameterProvenance::OverriddenReadOnly
    );
    assert_eq!(reviewer_inv.reasoning_effort, ReasoningEffort::Medium);
    assert_eq!(
        reviewer_inv.reasoning_effort_source,
        SubagentEffortSource::AdjustedForModel
    );
    assert_eq!(
        reviewer_inv.requested_reasoning_effort,
        Some(ReasoningEffort::XHigh)
    );

    drop(ws);
    fx.finish().await
}

#[tokio::test]
async fn invocation_records_effort_sources_and_inherited_scoped_task()
-> Result<(), SubagentTestError> {
    use beamshift_core::board::TaskId;
    use beamshift_core::subagent_invocation::{ParameterOrigin, SubagentEffortSource};

    let fx = SubagentFixture::new("beamshift-invocation-effort-scope").await?;
    let pm = fx.provision_manager_principal(fx.conv_id).await?;
    let mut ws = fx.connect_mock_peer(fx.conv_id).await?;
    seed_invocation_provenance_catalog(&fx)?;

    let model_default_out: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "worker-model-default",
                "prompt": "Check model default effort",
                "model": "pi-high-only"
            }),
        )
        .await?;
    let model_default_id = SubagentId::new(model_default_out.subagent_id);
    let md_started = accept_started_session(&fx, &mut ws, "sess-md-inv").await?;
    let (md_turn, _) = accept_turn(&mut ws, &md_started.session_key).await?;
    assert!(!md_turn.is_empty());
    let model_default_inv = fx
        .store
        .get_subagent_invocation(model_default_id)?
        .ok_or(SubagentTestError::Unexpected("missing model default inv"))?;
    assert_eq!(model_default_inv.reasoning_effort, ReasoningEffort::High);
    assert_eq!(
        model_default_inv.reasoning_effort_source,
        SubagentEffortSource::ModelDefault
    );
    assert_eq!(model_default_inv.requested_reasoning_effort, None);

    let parent_out: SpawnOutput = fx
        .call_ok(
            &pm,
            BoardTool::SubagentSpawn,
            json!({
                "role": "scoped-coordinator",
                "prompt": "Coordinate task 42",
                "allow_nested_subagents": true,
                "scoped_task_id": 42
            }),
        )
        .await?;
    let parent_id = SubagentId::new(parent_out.subagent_id);
    let parent_started = accept_started_session(&fx, &mut ws, "sess-scoped-parent").await?;
    let (parent_turn, _) = accept_turn(&mut ws, &parent_started.session_key).await?;
    assert!(!parent_turn.is_empty());
    let parent_inv = fx
        .store
        .get_subagent_invocation(parent_id)?
        .ok_or(SubagentTestError::Unexpected("missing parent invocation"))?;
    assert_eq!(parent_inv.scoped_task_id, Some(TaskId::new(42)));
    assert_eq!(parent_inv.scoped_task_id_origin, ParameterOrigin::Explicit);
    assert_eq!(
        parent_inv.reasoning_effort_source,
        SubagentEffortSource::InheritedFromParent
    );

    let child_out: SpawnOutput = fx
        .call_ok(
            &parent_started.principal,
            BoardTool::SubagentSpawn,
            json!({
                "role": "nested-leaf",
                "prompt": "Inherit parent scope"
            }),
        )
        .await?;
    let child_id = SubagentId::new(child_out.subagent_id);
    let child_started = accept_started_session(&fx, &mut ws, "sess-scoped-child").await?;
    let (child_turn, _) = accept_turn(&mut ws, &child_started.session_key).await?;
    assert!(!child_turn.is_empty());
    let child_inv = fx
        .store
        .get_subagent_invocation(child_id)?
        .ok_or(SubagentTestError::Unexpected("missing child invocation"))?;
    assert_eq!(child_inv.scoped_task_id, Some(TaskId::new(42)));
    assert_eq!(child_inv.scoped_task_id_origin, ParameterOrigin::Defaulted);

    drop(ws);
    fx.finish().await
}
