// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::string::FromUtf8Error;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::http::{HeaderMap, StatusCode};
use axum::middleware;
use axum::routing::get;
use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentCapability, AgentdClientConfig, AgentdToHost, HostToAgentd,
    SessionKey,
};
use beamshift_contracts::{
    ApiErrorResponse, HarnessId, InvalidHarnessId, ManagerBlockPayloadDto, ManagerStreamKind,
    ManagerSubagentDetailResponse, ManagerSubagentListResponse, ManagerSubagentStatus,
    StopManagerSubagentResponse,
};
use beamshift_core::auth::{AuthStore, DEFAULT_TOKEN_TTL_SECS, SESSION_TTL_SECS};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    BlockPayload, BlockRef, ConversationId, LedgerStore, NewBlock, ReasoningEffort, RenderVersion,
    Role, StreamId, StreamingDelta, StreamingKind,
};
use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
use beamshift_core::mcp_auth::McpPrincipal;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::subagent::{
    NewSubagentRun, SubagentAttenuation, SubagentId, SubagentRun, SubagentStatus, SubagentStore,
};
use beamshift_guest_wire::McpBridgeConfig;
use beamshift_harness::HarnessLayerError;
use beamshift_ledger::bus::{AttachOutcome, PushEnvelope};
use beamshift_ledger::reactivity::{SCOPE, ScopeNotify};
use beamshift_store::{SqliteStore, StoreError};
use futures_util::{SinkExt, StreamExt};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::json;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as ClientMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use super::{SubagentApiState, routes};
use crate::agentd_bridge::{AgentdBridgeError, handle_agentd_ws};
use crate::auth::{BrowserAuthState, require_browser_auth};
use crate::bus::ChangeHub;
use crate::harness_policy::HarnessPolicy;
use crate::harness_policy::test_support::test_harness_policy;
use crate::manager_api::{ManagerApiError, load_conversation_response_for_kind};
use crate::manager_catalog::{ConversationConfig, config_block};
use crate::manager_records::blocks_to_dtos;
use crate::mcp_auth::McpAuthError;
use crate::mcp_tools::subagent::types::SubagentSummaryOutput;
use crate::subagent_manager::test_support::{TestSubagentRuntime, TestSubagentRuntimeError};
use crate::subagent_manager::{SpawnSubagentRequest, SubagentRuntimeError};
use beamshift_core::ledger::ConversationKind;

const LIVE_TEST_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
enum SubagentApiTestError {
    Io(std::io::Error),
    Store(StoreError),
    Json(serde_json::Error),
    Utf8(FromUtf8Error),
    HarnessLayer(HarnessLayerError),
    InvalidHarness(InvalidHarnessId),
    Runtime(TestSubagentRuntimeError),
    SubagentRuntime(Box<SubagentRuntimeError>),
    AgentdBridge(Box<AgentdBridgeError>),
    McpAuth(McpAuthError),
    Ws(Box<tokio_tungstenite::tungstenite::Error>),
    Header(axum::http::header::InvalidHeaderValue),
    Timeout(tokio::time::error::Elapsed),
    ManagerApi(ManagerApiError),
    Join(tokio::task::JoinError),
    Http(&'static str),
    MissingSessionGrant,
}

impl fmt::Display for SubagentApiTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Store(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Utf8(err) => err.fmt(formatter),
            Self::HarnessLayer(err) => err.fmt(formatter),
            Self::InvalidHarness(err) => err.fmt(formatter),
            Self::Runtime(err) => err.fmt(formatter),
            Self::SubagentRuntime(err) => err.fmt(formatter),
            Self::AgentdBridge(err) => err.fmt(formatter),
            Self::McpAuth(err) => err.fmt(formatter),
            Self::Ws(err) => err.fmt(formatter),
            Self::Header(err) => err.fmt(formatter),
            Self::Timeout(err) => err.fmt(formatter),
            Self::ManagerApi(err) => write!(formatter, "manager api error: {err:?}"),
            Self::Join(err) => err.fmt(formatter),
            Self::Http(message) => formatter.write_str(message),
            Self::MissingSessionGrant => formatter.write_str("expected redeemed session grant"),
        }
    }
}

impl Error for SubagentApiTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Utf8(err) => Some(err),
            Self::HarnessLayer(err) => Some(err),
            Self::InvalidHarness(err) => Some(err),
            Self::Runtime(err) => Some(err),
            Self::SubagentRuntime(err) => Some(err),
            Self::AgentdBridge(err) => Some(err),
            Self::McpAuth(err) => Some(err),
            Self::Ws(err) => Some(err),
            Self::Header(err) => Some(err),
            Self::Timeout(err) => Some(err),
            Self::Join(err) => Some(err),
            Self::ManagerApi(_) | Self::Http(_) | Self::MissingSessionGrant => None,
        }
    }
}

impl From<std::io::Error> for SubagentApiTestError {
    fn from(err: std::io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<StoreError> for SubagentApiTestError {
    fn from(err: StoreError) -> Self {
        Self::Store(err)
    }
}

impl From<serde_json::Error> for SubagentApiTestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<FromUtf8Error> for SubagentApiTestError {
    fn from(err: FromUtf8Error) -> Self {
        Self::Utf8(err)
    }
}

impl From<HarnessLayerError> for SubagentApiTestError {
    fn from(err: HarnessLayerError) -> Self {
        Self::HarnessLayer(err)
    }
}

impl From<InvalidHarnessId> for SubagentApiTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidHarness(err)
    }
}

impl From<TestSubagentRuntimeError> for SubagentApiTestError {
    fn from(err: TestSubagentRuntimeError) -> Self {
        Self::Runtime(err)
    }
}

impl From<ManagerApiError> for SubagentApiTestError {
    fn from(err: ManagerApiError) -> Self {
        Self::ManagerApi(err)
    }
}

impl From<tokio::task::JoinError> for SubagentApiTestError {
    fn from(err: tokio::task::JoinError) -> Self {
        Self::Join(err)
    }
}

impl From<SubagentRuntimeError> for SubagentApiTestError {
    fn from(err: SubagentRuntimeError) -> Self {
        Self::SubagentRuntime(Box::new(err))
    }
}

impl From<AgentdBridgeError> for SubagentApiTestError {
    fn from(err: AgentdBridgeError) -> Self {
        Self::AgentdBridge(Box::new(err))
    }
}

impl From<McpAuthError> for SubagentApiTestError {
    fn from(err: McpAuthError) -> Self {
        Self::McpAuth(err)
    }
}

impl From<tokio_tungstenite::tungstenite::Error> for SubagentApiTestError {
    fn from(err: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::Ws(Box::new(err))
    }
}

impl From<axum::http::header::InvalidHeaderValue> for SubagentApiTestError {
    fn from(err: axum::http::header::InvalidHeaderValue) -> Self {
        Self::Header(err)
    }
}

impl From<tokio::time::error::Elapsed> for SubagentApiTestError {
    fn from(err: tokio::time::error::Elapsed) -> Self {
        Self::Timeout(err)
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
        if let Err(err) = fs::remove_dir_all(&self.path) {
            tracing::warn!(
                path = %self.path.display(),
                %err,
                "failed to remove subagent api test directory"
            );
        }
    }
}

struct TestSubagentApiServer {
    dir: TempDirGuard,
    store: Arc<SqliteStore>,
    harnesses: Arc<HarnessPolicy>,
    runtime: TestSubagentRuntime,
    project_a: ProjectId,
    project_b: ProjectId,
    primary_chat: ConversationId,
    secondary_chat: ConversationId,
    foreign_chat: ConversationId,
    addr: SocketAddr,
    bus_rx: mpsc::Receiver<PushEnvelope<ChangeSignal>>,
    tabs_scope: Arc<ScopeNotify>,
    shutdown: CancellationToken,
    handle: JoinHandle<()>,
}

impl TestSubagentApiServer {
    async fn start(prefix: &str, enforce_auth: bool) -> Result<Self, SubagentApiTestError> {
        let dir = TempDirGuard::new(prefix)?;
        let store = Arc::new(SqliteStore::open(&dir.path)?);
        let harnesses = test_harness_policy()?;

        let project_a = create_project(&store, "proj-a", &dir.path.join("a"))?;
        let project_b = create_project(&store, "proj-b", &dir.path.join("b"))?;
        let primary_chat = store.create_conversation(&project_a)?.id;
        let secondary_chat = store.create_conversation(&project_a)?.id;
        let foreign_chat = store.create_conversation(&project_b)?.id;

        let (bus, tabs_signal) = ChangeHub::new();
        let tabs_scope = Arc::new(ScopeNotify::new());
        SCOPE
            .scope(Arc::clone(&tabs_scope), async {
                tabs_signal.react();
            })
            .await;
        let bus = Arc::new(bus);
        let (bus_rx, attach_outcome) = bus.attach(None);
        assert_eq!(attach_outcome, AttachOutcome::Replayed { count: 0 });

        let runtime =
            TestSubagentRuntime::new_with_store(&dir.path, Arc::clone(&store), Arc::clone(&bus))
                .await?;
        runtime.manager_runner.unlatch();

        let state = SubagentApiState {
            store: Arc::clone(&store),
            harnesses: Arc::clone(&harnesses),
            subagents: Arc::clone(&runtime.subagents),
        };
        let app = if enforce_auth {
            let auth_state = BrowserAuthState {
                store: Arc::clone(&store),
            };
            routes()
                .layer(middleware::from_fn_with_state(
                    auth_state,
                    require_browser_auth,
                ))
                .with_state(state)
        } else {
            let owner = crate::auth_test_support::owner_session(&store)?;
            routes().layer(axum::Extension(owner)).with_state(state)
        };

        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let shutdown = CancellationToken::new();
        let server_shutdown = shutdown.clone();
        let handle = tokio::spawn(async move {
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                .await;
            assert!(result.is_ok());
        });

        Ok(Self {
            dir,
            store,
            harnesses,
            runtime,
            project_a,
            project_b,
            primary_chat,
            secondary_chat,
            foreign_chat,
            addr,
            bus_rx,
            tabs_scope,
            shutdown,
            handle,
        })
    }

    fn issue_session_cookie(&self) -> Result<String, SubagentApiTestError> {
        let token = self.store.create_auth_token(DEFAULT_TOKEN_TTL_SECS)?;
        let grant = self
            .store
            .redeem_auth_token(&token.token, SESSION_TTL_SECS)?
            .ok_or(SubagentApiTestError::MissingSessionGrant)?;
        Ok(format!(
            "beamshift_session={}",
            grant.session.expose_secret()
        ))
    }

    fn create_subagent_row(
        &self,
        project_id: &ProjectId,
        parent_conversation_id: ConversationId,
        role: &str,
        prompt: &str,
    ) -> Result<SubagentRun, SubagentApiTestError> {
        self.create_nested_subagent_row(project_id, parent_conversation_id, None, 1, role, prompt)
    }

    fn create_nested_subagent_row(
        &self,
        project_id: &ProjectId,
        parent_conversation_id: ConversationId,
        parent_subagent_id: Option<SubagentId>,
        depth: u32,
        role: &str,
        prompt: &str,
    ) -> Result<SubagentRun, SubagentApiTestError> {
        let run = self.store.create_subagent(&NewSubagentRun {
            parent_conversation_id,
            parent_subagent_id,
            project_id: project_id.clone(),
            role: role.to_owned(),
            task_prompt: prompt.to_owned(),
            workspace_subdir: String::from("analysis"),
            harness: HarnessId::parse("pi")?,
            model: String::from("test-model"),
            reasoning_effort: ReasoningEffort::High,
            depth,
            review_link: None,
            invocation: None,
        })?;
        Ok(run)
    }

    async fn request_raw(
        &self,
        method: &str,
        path: &str,
        cookie: Option<&str>,
    ) -> Result<(StatusCode, String), SubagentApiTestError> {
        let mut stream = TcpStream::connect(self.addr).await?;
        let mut req =
            format!("{method} {path} HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n");
        if let Some(cookie_header) = cookie {
            req.push_str("Cookie: ");
            req.push_str(cookie_header);
            req.push_str("\r\n");
        }
        req.push_str("Content-Length: 0\r\n\r\n");
        stream.write_all(req.as_bytes()).await?;

        let mut buf = Vec::new();
        let bytes_read = stream.read_to_end(&mut buf).await?;
        if bytes_read == 0 {
            return Err(SubagentApiTestError::Http("empty HTTP response"));
        }
        let text = String::from_utf8(buf)?;
        let (head, body) = text
            .split_once("\r\n\r\n")
            .ok_or(SubagentApiTestError::Http("missing HTTP header separator"))?;
        let status_line = head
            .lines()
            .next()
            .ok_or(SubagentApiTestError::Http("missing HTTP status line"))?;
        let status_code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .ok_or(SubagentApiTestError::Http("missing HTTP status code"))?
            .parse()
            .map_err(|_| SubagentApiTestError::Http("invalid HTTP status code"))?;
        let status = StatusCode::from_u16(status_code)
            .map_err(|_| SubagentApiTestError::Http("out of range HTTP status code"))?;
        Ok((status, decode_body(head, body)?))
    }

    async fn get_json<T: DeserializeOwned>(
        &self,
        path: &str,
        cookie: Option<&str>,
    ) -> Result<(StatusCode, T), SubagentApiTestError> {
        let (status, body) = self.request_raw("GET", path, cookie).await?;
        let parsed: T = serde_json::from_str(&body)?;
        Ok((status, parsed))
    }

    async fn post_json<T: DeserializeOwned>(
        &self,
        path: &str,
        cookie: Option<&str>,
    ) -> Result<(StatusCode, T), SubagentApiTestError> {
        let (status, body) = self.request_raw("POST", path, cookie).await?;
        let parsed: T = serde_json::from_str(&body)?;
        Ok((status, parsed))
    }

    fn drain_bus_topics(&mut self) -> Vec<ChangeTopic> {
        let mut topics = Vec::new();
        while let Ok(envelope) = self.bus_rx.try_recv() {
            topics.push(envelope.event.topic);
        }
        topics
    }

    async fn finish(self) -> Result<(), SubagentApiTestError> {
        self.shutdown.cancel();
        self.handle.await?;
        self.runtime.shutdown().await;
        drop(self.tabs_scope);
        drop(self.dir);
        Ok(())
    }
}

fn decode_body(head: &str, raw_body: &str) -> Result<String, SubagentApiTestError> {
    let chunked = head.lines().any(|line| {
        let lower = line.to_ascii_lowercase();
        lower.starts_with("transfer-encoding:") && lower.contains("chunked")
    });
    if !chunked {
        return Ok(raw_body.to_owned());
    }
    let mut out = String::new();
    let mut rest = raw_body;
    loop {
        let (size_hex, after_size) = rest
            .split_once("\r\n")
            .ok_or(SubagentApiTestError::Http("malformed chunked header"))?;
        let size = usize::from_str_radix(size_hex.trim(), 16)
            .map_err(|_| SubagentApiTestError::Http("invalid chunk size"))?;
        if size == 0 {
            break;
        }
        if after_size.len() < size + 2 {
            return Err(SubagentApiTestError::Http("truncated chunk body"));
        }
        out.push_str(&after_size[..size]);
        rest = &after_size[size + 2..];
    }
    Ok(out)
}

fn create_project(
    store: &SqliteStore,
    id: &str,
    root: &std::path::Path,
) -> Result<ProjectId, SubagentApiTestError> {
    fs::create_dir_all(root)?;
    let root_str = root
        .to_str()
        .ok_or(SubagentApiTestError::Http("non-utf8 temp path"))?;
    let project_id = ProjectId::new(id);
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: id.to_owned(),
        root_path: root_str.to_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);
    Ok(project_id)
}

#[tokio::test]
async fn list_subagents_and_manager_snapshot_include_latest_activity()
-> Result<(), SubagentApiTestError> {
    let server = TestSubagentApiServer::start("beamshift-subagent-api-list", false).await?;

    let running = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "researcher",
        "Inspect API routes",
    )?;
    let tail = server.store.upsert_streaming_tail(
        running.ledger_conversation_id,
        &StreamingDelta {
            stream_id: StreamId::new("s-1"),
            kind: StreamingKind::ToolCall {
                call_id: String::from("call-1"),
                name: String::from("read_file"),
            },
            delta: json!({"path": "crates/server/src/routes.rs"}).to_string(),
        },
    )?;
    assert_eq!(tail.stream_id.as_str(), "s-1");

    let completed = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "drafter",
        "Write architecture notes",
    )?;
    let completed_run = server.store.complete_subagent(
        completed.id,
        "Drafted architecture notes",
        "# Architecture\n\nDetails here.",
    )?;
    assert_eq!(completed_run.status, SubagentStatus::Completed);

    let path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents",
        server.project_a.as_str(),
        server.primary_chat.as_i64()
    );
    let (status, raw_body) = server.request_raw("GET", &path, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(!raw_body.contains("task_prompt"));
    let listed: ManagerSubagentListResponse = serde_json::from_str(&raw_body)?;
    assert_eq!(listed.subagents.len(), 2);

    let running_dto = listed
        .subagents
        .iter()
        .find(|item| item.id == running.id.as_i64())
        .ok_or(SubagentApiTestError::Http("missing running subagent"))?;
    assert_eq!(running_dto.status, ManagerSubagentStatus::Running);
    assert!(!running_dto.has_result);
    assert!(
        running_dto
            .latest_activity
            .as_deref()
            .is_some_and(|text| text.contains("routes.rs"))
    );

    let completed_dto = listed
        .subagents
        .iter()
        .find(|item| item.id == completed.id.as_i64())
        .ok_or(SubagentApiTestError::Http("missing completed subagent"))?;
    assert_eq!(completed_dto.status, ManagerSubagentStatus::Completed);
    assert!(completed_dto.has_result);
    assert_eq!(
        completed_dto.summary.as_deref(),
        Some("Drafted architecture notes")
    );
    assert!(completed_dto.latest_activity.is_none());

    let snapshot = load_conversation_response_for_kind(
        &server.store,
        &server.runtime.manager_runner,
        &server.runtime.manager_vms,
        &server.harnesses,
        Some(server.project_a.clone()),
        ConversationKind::Manager,
        Some(server.primary_chat.as_i64()),
    )
    .await?;
    assert_eq!(snapshot.subagents, listed.subagents);

    server.finish().await
}

#[tokio::test]
async fn get_subagent_detail_returns_live_blocks_streaming_tails_and_submitted_result()
-> Result<(), SubagentApiTestError> {
    let server = TestSubagentApiServer::start("beamshift-subagent-api-detail", false).await?;

    let running = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "analyst",
        "Check query latency",
    )?;
    let appended = server.store.append_blocks(
        running.ledger_conversation_id,
        &[
            NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Check query latency"),
                queued_from: None,
            }),
            NewBlock::visible(BlockPayload::Thinking {
                content: String::from("Checking database indexes"),
            }),
        ],
    )?;
    assert_eq!(appended.len(), 2);
    let tail = server.store.upsert_streaming_tail(
        running.ledger_conversation_id,
        &StreamingDelta {
            stream_id: StreamId::new("txt-1"),
            kind: StreamingKind::Text,
            delta: String::from("Found an index scan on subagent_runs."),
        },
    )?;
    assert_eq!(tail.stream_id.as_str(), "txt-1");

    let running_path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}",
        server.project_a.as_str(),
        server.primary_chat.as_i64(),
        running.id.as_i64()
    );
    let (status, detail): (StatusCode, ManagerSubagentDetailResponse) =
        server.get_json(&running_path, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(detail.subagent.id, running.id.as_i64());
    assert_eq!(detail.task_prompt, "Check query latency");
    assert_eq!(detail.blocks.len(), 2);
    assert_eq!(detail.streaming_tails.len(), 1);
    assert_eq!(detail.streaming_tails[0].kind, ManagerStreamKind::Text);
    assert_eq!(
        detail.streaming_tails[0].content,
        "Found an index scan on subagent_runs."
    );
    assert_eq!(
        detail.subagent.latest_activity.as_deref(),
        Some("Found an index scan on subagent_runs.")
    );
    assert!(detail.result_content.is_none());

    let completed = server.store.complete_subagent(
        running.id,
        "Latency verified",
        "## Report\n\nAll queries use indexes.",
    )?;
    server
        .store
        .clear_streaming_tails(completed.ledger_conversation_id)?;

    let (status2, done_detail): (StatusCode, ManagerSubagentDetailResponse) =
        server.get_json(&running_path, None).await?;
    assert_eq!(status2, StatusCode::OK);
    assert_eq!(
        done_detail.subagent.status,
        ManagerSubagentStatus::Completed
    );
    assert!(done_detail.streaming_tails.is_empty());
    assert_eq!(
        done_detail.result_summary.as_deref(),
        Some("Latency verified")
    );
    assert_eq!(
        done_detail.result_content.as_deref(),
        Some("## Report\n\nAll queries use indexes.")
    );
    assert!(done_detail.result_submitted_at.is_some());

    server.finish().await
}

#[tokio::test]
async fn stop_subagent_transitions_to_stopped_and_rejects_already_terminal()
-> Result<(), SubagentApiTestError> {
    let mut server = TestSubagentApiServer::start("beamshift-subagent-api-stop", false).await?;

    let running = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "worker",
        "Long running task",
    )?;
    let initial_topics = server.drain_bus_topics();
    assert!(initial_topics.is_empty());

    let stop_path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}/stop",
        server.project_a.as_str(),
        server.primary_chat.as_i64(),
        running.id.as_i64()
    );
    let (status, stopped): (StatusCode, StopManagerSubagentResponse) =
        server.post_json(&stop_path, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stopped.subagent.id, running.id.as_i64());
    assert_eq!(stopped.subagent.status, ManagerSubagentStatus::Stopped);
    assert!(stopped.subagent.finished_at.is_some());

    let woke = timeout(LIVE_TEST_TIMEOUT, server.runtime.wake_rx.recv()).await?;
    assert_eq!(woke, Some(server.primary_chat));

    let topics = server.drain_bus_topics();
    assert!(topics.contains(&ChangeTopic::Ledger));

    let parent_blocks = server.store.list_blocks(server.primary_chat)?;
    assert!(parent_blocks.iter().any(|block| matches!(
        &block.payload,
        BlockPayload::SubagentNotification { subagent_id, .. }
            if *subagent_id == Some(running.id)
    )));

    let (conflict_status, err_body): (StatusCode, ApiErrorResponse) =
        server.post_json(&stop_path, None).await?;
    assert_eq!(conflict_status, StatusCode::CONFLICT);
    assert_eq!(err_body.code, "subagent_already_terminal");

    server.finish().await
}

#[tokio::test]
async fn routes_enforce_auth_project_conversation_and_subagent_ledger_isolation()
-> Result<(), SubagentApiTestError> {
    let server = TestSubagentApiServer::start("beamshift-subagent-api-auth", true).await?;
    let cookie = server.issue_session_cookie()?;

    let run = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "researcher",
        "Check isolation",
    )?;

    let valid_list = format!(
        "/api/projects/{}/manager/conversations/{}/subagents",
        server.project_a.as_str(),
        server.primary_chat.as_i64()
    );
    let (unauth_status, _) = server.request_raw("GET", &valid_list, None).await?;
    assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

    let (auth_status, listed): (StatusCode, ManagerSubagentListResponse) =
        server.get_json(&valid_list, Some(&cookie)).await?;
    assert_eq!(auth_status, StatusCode::OK);
    assert_eq!(listed.subagents.len(), 1);

    let cross_project_detail = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}",
        server.project_b.as_str(),
        server.foreign_chat.as_i64(),
        run.id.as_i64()
    );
    let (status, err): (StatusCode, ApiErrorResponse) = server
        .get_json(&cross_project_detail, Some(&cookie))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err.code, "subagent_not_found");

    let cross_project_conv = format!(
        "/api/projects/{}/manager/conversations/{}/subagents",
        server.project_b.as_str(),
        server.primary_chat.as_i64()
    );
    let (status, _): (StatusCode, ApiErrorResponse) =
        server.get_json(&cross_project_conv, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);

    let wrong_conv_detail = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}",
        server.project_a.as_str(),
        server.secondary_chat.as_i64(),
        run.id.as_i64()
    );
    let (status, err): (StatusCode, ApiErrorResponse) =
        server.get_json(&wrong_conv_detail, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err.code, "subagent_not_found");

    let wrong_conv_stop = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}/stop",
        server.project_a.as_str(),
        server.secondary_chat.as_i64(),
        run.id.as_i64()
    );
    let (status, err): (StatusCode, ApiErrorResponse) =
        server.post_json(&wrong_conv_stop, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err.code, "subagent_not_found");

    let subagent_ledger_as_parent_list = format!(
        "/api/projects/{}/manager/conversations/{}/subagents",
        server.project_a.as_str(),
        run.ledger_conversation_id.as_i64()
    );
    let (status, err): (StatusCode, ApiErrorResponse) = server
        .get_json(&subagent_ledger_as_parent_list, Some(&cookie))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err.code, "conversation_not_found");

    let subagent_ledger_as_parent_stop = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}/stop",
        server.project_a.as_str(),
        run.ledger_conversation_id.as_i64(),
        run.id.as_i64()
    );
    let (status, err): (StatusCode, ApiErrorResponse) = server
        .post_json(&subagent_ledger_as_parent_stop, Some(&cookie))
        .await?;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(err.code, "conversation_not_found");

    let snapshot = load_conversation_response_for_kind(
        &server.store,
        &server.runtime.manager_runner,
        &server.runtime.manager_vms,
        &server.harnesses,
        Some(server.project_a.clone()),
        ConversationKind::Manager,
        Some(server.primary_chat.as_i64()),
    )
    .await?;
    assert!(snapshot.blocks.iter().all(|block| !matches!(
        block.payload,
        ManagerBlockPayloadDto::SubagentNotification { .. }
    )));

    server.finish().await
}

#[tokio::test]
async fn list_and_detail_compute_identical_enriched_latest_activity()
-> Result<(), SubagentApiTestError> {
    let server = TestSubagentApiServer::start("beamshift-subagent-api-activity", false).await?;
    let running = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "planner",
        "Create follow-up task",
    )?;
    let appended = server.store.append_blocks(
        running.ledger_conversation_id,
        &[
            NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("call-board"),
                name: String::from("mcp__beamshift__board_create_task"),
                input: json!({
                    "title": "Audit subagent tail query",
                    "status": "in_review"
                })
                .to_string(),
                interactive: false,
            }),
            NewBlock::visible(BlockPayload::ToolResult {
                call_id: String::from("call-board"),
                source_block_id: BlockRef::InBatch(0),
                content: json!({
                    "id": 396,
                    "title": "Audit subagent tail query",
                    "status": "in_review"
                })
                .to_string(),
                render_version: RenderVersion::new(1),
            }),
        ],
    )?;
    assert_eq!(appended.len(), 2);

    let list_path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents",
        server.project_a.as_str(),
        server.primary_chat.as_i64()
    );
    let detail_path = format!("{list_path}/{}", running.id.as_i64());

    let (list_status, listed): (StatusCode, ManagerSubagentListResponse) =
        server.get_json(&list_path, None).await?;
    assert_eq!(list_status, StatusCode::OK);
    let (detail_status, detail): (StatusCode, ManagerSubagentDetailResponse) =
        server.get_json(&detail_path, None).await?;
    assert_eq!(detail_status, StatusCode::OK);

    assert_eq!(listed.subagents.len(), 1);
    assert_eq!(
        listed.subagents[0].latest_activity.as_deref(),
        Some("Created #396")
    );
    assert_eq!(
        listed.subagents[0].latest_activity,
        detail.subagent.latest_activity
    );

    server.finish().await
}

#[tokio::test]
async fn inspect_and_stop_nested_child_subagent_via_pm_conversation_route()
-> Result<(), SubagentApiTestError> {
    let server = TestSubagentApiServer::start("beamshift-subagent-api-nested", false).await?;

    let parent = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "coordinator",
        "Coordinate workers",
    )?;
    let child = server.create_nested_subagent_row(
        &server.project_a,
        server.primary_chat,
        Some(parent.id),
        2,
        "leaf-worker",
        "Inspect nested child route",
    )?;
    let child_blocks = server.store.append_blocks(
        child.ledger_conversation_id,
        &[NewBlock::visible(BlockPayload::Thinking {
            content: String::from("Scanning child workspace"),
        })],
    )?;
    assert_eq!(child_blocks.len(), 1);

    let detail_path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}",
        server.project_a.as_str(),
        server.primary_chat.as_i64(),
        child.id.as_i64()
    );
    let (detail_status, detail): (StatusCode, ManagerSubagentDetailResponse) =
        server.get_json(&detail_path, None).await?;
    assert_eq!(detail_status, StatusCode::OK);
    assert_eq!(detail.subagent.id, child.id.as_i64());
    assert_eq!(detail.subagent.parent_subagent_id, Some(parent.id.as_i64()));
    assert_eq!(detail.subagent.depth, 2);
    assert_eq!(detail.task_prompt, "Inspect nested child route");
    assert_eq!(detail.blocks.len(), 1);

    let stop_path = format!("{detail_path}/stop");
    let (stop_status, stopped): (StatusCode, StopManagerSubagentResponse) =
        server.post_json(&stop_path, None).await?;
    assert_eq!(stop_status, StatusCode::OK);
    assert_eq!(stopped.subagent.id, child.id.as_i64());
    assert_eq!(
        stopped.subagent.parent_subagent_id,
        Some(parent.id.as_i64())
    );
    assert_eq!(stopped.subagent.status, ManagerSubagentStatus::Stopped);

    let parent_after = server
        .store
        .get_subagent(parent.id)?
        .ok_or(SubagentApiTestError::Http("missing parent subagent"))?;
    assert_eq!(parent_after.status, SubagentStatus::Running);

    server.finish().await
}

type MockWsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

async fn recv_ws_command(ws: &mut MockWsStream) -> Result<HostToAgentd, SubagentApiTestError> {
    let frame = timeout(LIVE_TEST_TIMEOUT, ws.next())
        .await?
        .ok_or(SubagentApiTestError::Http("ws closed before command"))??;
    let ClientMessage::Text(text) = frame else {
        return Err(SubagentApiTestError::Http("expected text ws frame"));
    };
    Ok(serde_json::from_str(text.as_str())?)
}

async fn send_ws_message(
    ws: &mut MockWsStream,
    msg: &AgentdToHost,
) -> Result<(), SubagentApiTestError> {
    let payload = serde_json::to_string(msg)?;
    ws.send(ClientMessage::Text(payload.into())).await?;
    Ok(())
}

async fn accept_live_session_and_turn(
    server: &TestSubagentApiServer,
    ws: &mut MockWsStream,
    harness: &HarnessId,
    session_id: &str,
) -> Result<(SessionKey, McpPrincipal), SubagentApiTestError> {
    let HostToAgentd::StartSession {
        request_id,
        session_key,
        spec,
    } = recv_ws_command(ws).await?
    else {
        return Err(SubagentApiTestError::Http("expected StartSession"));
    };
    assert_eq!(spec.mcp_config_path, None);
    let mcp_path = PathBuf::from(spec.beamshift_mcp_config_path.as_deref().ok_or(
        SubagentApiTestError::Http("missing beamshift_mcp_config_path"),
    )?);
    let sub_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&mcp_path)?)?;
    let principal = server.runtime.mcp_auth.authenticate(&sub_cfg.token)?;
    send_ws_message(
        ws,
        &AgentdToHost::SessionReady {
            request_id,
            session_key: session_key.clone(),
            harness: harness.clone(),
            session_id: session_id.to_owned(),
            commands: Vec::new(),
        },
    )
    .await?;

    let HostToAgentd::RunTurn {
        request_id: turn_req_id,
        session_key: turn_key,
        turn_id,
        ..
    } = recv_ws_command(ws).await?
    else {
        return Err(SubagentApiTestError::Http("expected RunTurn"));
    };
    assert_eq!(turn_key, session_key);
    send_ws_message(
        ws,
        &AgentdToHost::TurnAccepted {
            request_id: turn_req_id,
            session_key: turn_key,
            turn_id,
        },
    )
    .await?;
    Ok((session_key, principal))
}

async fn connect_live_ws_peer(
    server: &TestSubagentApiServer,
) -> Result<(MockWsStream, JoinHandle<()>), SubagentApiTestError> {
    let ws_listener = TcpListener::bind("127.0.0.1:0").await?;
    let ws_addr = ws_listener.local_addr()?;
    let ws_broker = Arc::clone(&server.runtime.agentd);
    let ws_shutdown = server.runtime.shutdown.clone();
    let ws_app = Router::new().route(
        "/agentd",
        get(move |headers: HeaderMap, ws: WebSocketUpgrade| {
            let broker_inner = Arc::clone(&ws_broker);
            let shutdown_inner = ws_shutdown.clone();
            async move { handle_agentd_ws(&headers, ws, broker_inner, shutdown_inner) }
        }),
    );
    let serve_shutdown = server.runtime.shutdown.clone();
    let ws_handle = tokio::spawn(async move {
        let outcome = axum::serve(ws_listener, ws_app)
            .with_graceful_shutdown(async move { serve_shutdown.cancelled().await })
            .await;
        assert!(outcome.is_ok());
    });

    let token_path = server
        .runtime
        .agentd
        .provision_conversation(server.primary_chat)
        .await?;
    let client_cfg: AgentdClientConfig = serde_json::from_slice(&fs::read(token_path)?)?;
    let mut ws_req = format!("ws://{ws_addr}/agentd").into_client_request()?;
    let auth_header =
        axum::http::HeaderValue::from_str(&format!("Bearer {}", client_cfg.token.as_str()))?;
    assert!(
        ws_req
            .headers_mut()
            .insert("authorization", auth_header)
            .is_none()
    );
    let (mut ws, _) = tokio_tungstenite::connect_async(ws_req).await?;
    send_ws_message(
        &mut ws,
        &AgentdToHost::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            capabilities: vec![
                AgentCapability::Session.as_str().to_owned(),
                AgentCapability::Multiplex.as_str().to_owned(),
            ],
        },
    )
    .await?;
    let peer_cancel = CancellationToken::new();
    let peer_id = server
        .runtime
        .agentd
        .wait_for_conversation_peer(server.primary_chat, &peer_cancel)
        .await?;
    assert_eq!(
        server
            .runtime
            .agentd
            .connected_peer_for_conversation(server.primary_chat),
        Some(peer_id)
    );
    Ok((ws, ws_handle))
}

fn seed_live_test_harness(
    server: &TestSubagentApiServer,
) -> Result<HarnessId, SubagentApiTestError> {
    let harness = HarnessId::parse("pi")?;
    let catalog_updated = server.store.replace_harness_models_if_allowed(
        &harness,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: harness.clone(),
            id: String::from("test-model"),
            name: String::from("Test Model"),
            provider: None,
            context: Some(String::from("200k")),
            default_effort: ReasoningEffort::Medium,
            supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
        }],
    )?;
    assert!(catalog_updated);
    let seeded = server.store.append_blocks(
        server.primary_chat,
        &[config_block(ConversationConfig {
            harness: harness.clone(),
            model: String::from("test-model"),
            reasoning_effort: ReasoningEffort::Medium,
        })],
    )?;
    assert_eq!(seeded.len(), 1);
    Ok(harness)
}

fn live_spawn_request(
    role: &str,
    prompt: &str,
    allow_nested_subagents: bool,
) -> SpawnSubagentRequest {
    SpawnSubagentRequest {
        role: role.to_owned(),
        skill_role: None,
        actions: std::collections::BTreeSet::new(),
        prompt: prompt.to_owned(),
        model: None,
        reasoning_effort: None,
        workspace_subdir: String::new(),
        attenuation: SubagentAttenuation {
            allow_nested_subagents,
            ..SubagentAttenuation::default()
        },
        read_only: false,
        skip_default_skills: false,
        extra_context_items: Vec::new(),
        review_link: None,
        invocation_capture: None,
    }
}

#[tokio::test]
async fn stop_live_parent_subagent_via_ui_route_cancels_parent_and_child()
-> Result<(), SubagentApiTestError> {
    let server = TestSubagentApiServer::start("beamshift-subagent-api-live-stop", false).await?;
    let harness = seed_live_test_harness(&server)?;
    let (mut ws, ws_handle) = connect_live_ws_peer(&server).await?;

    let pm_cfg_path = server
        .runtime
        .mcp_auth
        .provision_manager_conversation(server.primary_chat, &server.project_a, None)
        .await?;
    let pm_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(pm_cfg_path)?)?;
    let pm_principal = server.runtime.mcp_auth.authenticate(&pm_cfg.token)?;

    let parent_run = server
        .runtime
        .subagents
        .spawn_subagent(
            &pm_principal,
            live_spawn_request("coordinator", "Delegate to child", true),
        )
        .await?;
    let (parent_key, parent_principal) =
        accept_live_session_and_turn(&server, &mut ws, &harness, "sess-live-parent").await?;

    let child_run = server
        .runtime
        .subagents
        .spawn_subagent(
            &parent_principal,
            live_spawn_request("leaf", "Run nested task", false),
        )
        .await?;
    let (child_key, _) =
        accept_live_session_and_turn(&server, &mut ws, &harness, "sess-live-child").await?;

    let stop_path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}/stop",
        server.project_a.as_str(),
        server.primary_chat.as_i64(),
        parent_run.id.as_i64()
    );
    let (status, stopped): (StatusCode, StopManagerSubagentResponse) =
        server.post_json(&stop_path, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(stopped.subagent.id, parent_run.id.as_i64());
    assert_eq!(stopped.subagent.status, ManagerSubagentStatus::Stopped);

    let mut cancelled_keys = Vec::new();
    for _ in 0..4 {
        let cmd = recv_ws_command(&mut ws).await?;
        if let HostToAgentd::CancelTurn { session_key, .. } = cmd {
            cancelled_keys.push(session_key);
        }
    }
    assert!(cancelled_keys.contains(&parent_key));
    assert!(cancelled_keys.contains(&child_key));

    let parent_row = server
        .store
        .get_subagent(parent_run.id)?
        .ok_or(SubagentApiTestError::Http("missing stopped parent"))?;
    let child_row = server
        .store
        .get_subagent(child_run.id)?
        .ok_or(SubagentApiTestError::Http("missing stopped child"))?;
    assert_eq!(parent_row.status, SubagentStatus::Stopped);
    assert_eq!(child_row.status, SubagentStatus::Stopped);
    assert!(
        !server
            .runtime
            .manager_runner
            .has_background_work(server.primary_chat)
    );

    drop(ws);
    server.finish().await?;
    ws_handle.await?;
    Ok(())
}

#[derive(Deserialize)]
struct SpawnSummaryWire {
    subagent_id: i64,
    role: String,
    status: String,
}

#[tokio::test]
async fn prefixed_mcp_subagent_spawn_normalizes_and_preserves_summary_output()
-> Result<(), SubagentApiTestError> {
    let server = TestSubagentApiServer::start("beamshift-subagent-api-contract", false).await?;
    let run = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "researcher",
        "Inspect API contract",
    )?;
    let wire_json = serde_json::to_string(&SubagentSummaryOutput::from_run(
        &run,
        beamshift_harness::CanonicalModelSlug::new(run.model.clone()),
    ))?;
    let appended = server.store.append_blocks(
        server.primary_chat,
        &[
            NewBlock::visible(BlockPayload::ToolCall {
                call_id: String::from("call-spawn"),
                name: String::from("mcp__beamshift__subagent_spawn"),
                input: json!({
                    "role": "researcher",
                    "prompt": "Inspect API contract"
                })
                .to_string(),
                interactive: false,
            }),
            NewBlock::visible(BlockPayload::ToolResult {
                call_id: String::from("call-spawn"),
                source_block_id: BlockRef::InBatch(0),
                content: json!([{
                    "type": "content",
                    "content": {
                        "type": "text",
                        "text": wire_json
                    }
                }])
                .to_string(),
                render_version: RenderVersion::new(1),
            }),
        ],
    )?;
    assert_eq!(appended.len(), 2);

    let raw_blocks = server.store.list_blocks(server.primary_chat)?;
    let dtos = blocks_to_dtos(raw_blocks, &[], &[], false);
    assert_eq!(dtos.len(), 2);

    let ManagerBlockPayloadDto::ToolCall {
        name, presentation, ..
    } = &dtos[0].payload
    else {
        return Err(SubagentApiTestError::Http("expected ToolCall DTO"));
    };
    assert_eq!(name, "subagent_spawn");
    assert_eq!(presentation.label, "Spawned researcher");

    let ManagerBlockPayloadDto::ToolResult { content, .. } = &dtos[1].payload else {
        return Err(SubagentApiTestError::Http("expected ToolResult DTO"));
    };
    let parsed: SpawnSummaryWire = serde_json::from_str(content)?;
    assert_eq!(parsed.subagent_id, run.id.as_i64());
    assert_eq!(parsed.role, "researcher");
    assert_eq!(parsed.status, "running");

    server.finish().await
}

#[tokio::test]
async fn session_subagent_routes_list_detail_and_stop_coding_subagents()
-> Result<(), SubagentApiTestError> {
    let server = TestSubagentApiServer::start("beamshift-subagent-api-coding", false).await?;
    let coding_conv = server.store.create_conversation_for_kind(
        &server.project_a,
        beamshift_core::ledger::ConversationKind::Coding,
        None,
    )?;
    let run = server.create_subagent_row(
        &server.project_a,
        coding_conv.id,
        "coder",
        "Implement feature",
    )?;
    let list_url = format!(
        "/api/projects/{}/sessions/conversations/{}/subagents",
        server.project_a.as_str(),
        coding_conv.id.as_i64()
    );
    let (status, list): (StatusCode, ManagerSubagentListResponse) =
        server.get_json(&list_url, None).await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(list.subagents.len(), 1);
    assert_eq!(list.subagents[0].id, run.id.as_i64());

    let detail_url = format!("{list_url}/{}", run.id.as_i64());
    let (detail_status, detail): (StatusCode, ManagerSubagentDetailResponse) =
        server.get_json(&detail_url, None).await?;
    assert_eq!(detail_status, StatusCode::OK);
    assert_eq!(detail.subagent.id, run.id.as_i64());
    assert_eq!(detail.task_prompt, "Implement feature");

    let stop_url = format!("{detail_url}/stop");
    let (stop_status, stop_body) = server.request_raw("POST", &stop_url, None).await?;
    assert_eq!(stop_status, StatusCode::OK);
    let stopped: StopManagerSubagentResponse = serde_json::from_str(&stop_body)?;
    assert_eq!(stopped.subagent.id, run.id.as_i64());
    assert_eq!(stopped.subagent.status, ManagerSubagentStatus::Stopped);

    server.finish().await
}

#[test]
fn latest_activity_uses_progressive_tense_for_running_and_streaming_tools() {
    let presentation = beamshift_contracts::ManagerToolPresentationDto {
        kind: beamshift_contracts::ManagerToolKind::BoardWrite,
        label: String::from("Submitted result"),
        summary: String::new(),
        task_id: None,
        draft_id: None,
        draft_kind: None,
        draft_path: None,
        status_label: None,
        description: None,
        quotes: Vec::new(),
    };
    let streaming_tail = beamshift_contracts::ManagerStreamingTailDto {
        stream_id: String::from("stream-1"),
        kind: beamshift_contracts::ManagerStreamKind::ToolCall {
            call_id: String::from("call-submit"),
            name: String::from("subagent_submit_result"),
            presentation: Box::new(presentation.clone()),
        },
        content: String::new(),
        updated_at: 100,
    };
    assert_eq!(
        super::latest_activity_from_dtos(&[], &[streaming_tail]).as_deref(),
        Some("Submitting result")
    );

    let call_block = beamshift_contracts::ManagerBlockDto {
        id: 1,
        created_at: 100,
        payload: ManagerBlockPayloadDto::ToolCall {
            call_id: String::from("call-submit"),
            name: String::from("subagent_submit_result"),
            input: String::from("{}"),
            interactive: false,
            presentation,
        },
    };
    assert_eq!(
        super::latest_activity_from_dtos(std::slice::from_ref(&call_block), &[]).as_deref(),
        Some("Submitting result")
    );

    let result_block = beamshift_contracts::ManagerBlockDto {
        id: 2,
        created_at: 101,
        payload: ManagerBlockPayloadDto::ToolResult {
            call_id: String::from("call-submit"),
            source_block_id: 1,
            content: String::from("{}"),
            render_version: 1,
            task_id: None,
            draft_path: None,
            status_label: None,
            description: None,
            quotes: Vec::new(),
        },
    };
    assert_eq!(
        super::latest_activity_from_dtos(&[call_block, result_block], &[]).as_deref(),
        Some("Submitted result")
    );
}

struct SeededReviewGroup {
    group_id: beamshift_core::code_review::ReviewGroupId,
    running_a: SubagentRun,
    running_b: SubagentRun,
    completed_clean: SubagentRun,
    completed_findings: SubagentRun,
}

fn seed_review_group_runs(
    server: &TestSubagentApiServer,
) -> Result<SeededReviewGroup, SubagentApiTestError> {
    use beamshift_core::code_review::{
        NewCodeReviewGroup, SkippedReviewLensRecord, SubagentReviewLink,
    };

    let group = server.store.create_code_review_group(&NewCodeReviewGroup {
        parent_conversation_id: server.primary_chat,
        project_id: server.project_a.clone(),
        base_ref: Some(String::from("main")),
        workspace_subdir: String::from("crates/web"),
        board_task_key: Some(String::from("#372")),
        touched_file_count: 11,
        is_rereview: false,
        skipped_lenses: vec![SkippedReviewLensRecord {
            id: String::from("derived-values"),
            title: String::from("Derived Values & Anti-Limits"),
            reason: String::from("no tunables touched"),
        }],
    })?;

    let create_reviewer =
        |lens_id: &str, lens_title: &str| -> Result<SubagentRun, SubagentApiTestError> {
            let run = server.store.create_subagent(&NewSubagentRun {
                parent_conversation_id: server.primary_chat,
                parent_subagent_id: None,
                project_id: server.project_a.clone(),
                role: format!("code-review-{lens_id}"),
                task_prompt: String::from("Review diff"),
                workspace_subdir: String::from("crates/web"),
                harness: HarnessId::parse("pi")?,
                model: String::from("opus-5.6"),
                reasoning_effort: ReasoningEffort::High,
                depth: 1,
                review_link: Some(SubagentReviewLink {
                    review_group_id: group.id,
                    lens_id: lens_id.to_owned(),
                    lens_title: lens_title.to_owned(),
                }),
                invocation: None,
            })?;
            Ok(run)
        };

    let running_a = create_reviewer("correctness", "Correctness")?;
    let running_b = create_reviewer("architecture", "Architecture")?;
    let completed_clean = create_reviewer("quality", "Code Quality")?;
    let completed_findings = create_reviewer("security-privacy", "Security & Privacy")?;

    let done_clean = server.store.complete_subagent(
        completed_clean.id,
        "Clean pass across 11 files",
        "## Verdict\n\nClean pass. Inspected all touched files.",
    )?;
    assert_eq!(done_clean.status, SubagentStatus::Completed);
    let done_findings = server.store.complete_subagent(
        completed_findings.id,
        "Found 2 auth defects",
        "## Findings\n\n### Finding 1: Missing guard\n`crates/server/src/subagent_api.rs:10`\n\n### Finding 2: Leaky error\n`crates/server/src/subagent_api.rs:20`\n",
    )?;
    assert_eq!(done_findings.status, SubagentStatus::Completed);

    Ok(SeededReviewGroup {
        group_id: group.id,
        running_a,
        running_b,
        completed_clean,
        completed_findings,
    })
}

fn assert_listed_review_verdicts(
    listed: &ManagerSubagentListResponse,
    seeded: &SeededReviewGroup,
) -> Result<(), SubagentApiTestError> {
    use beamshift_contracts::CodeReviewVerdictKind;

    assert_eq!(listed.subagents.len(), 4);
    let clean_dto = listed
        .subagents
        .iter()
        .find(|item| item.id == seeded.completed_clean.id.as_i64())
        .ok_or(SubagentApiTestError::Http("missing clean reviewer"))?;
    let clean_review = clean_dto
        .review
        .as_ref()
        .ok_or(SubagentApiTestError::Http("missing clean review metadata"))?;
    assert_eq!(clean_review.review_group_id, seeded.group_id.as_i64());
    assert_eq!(clean_review.lens_id, "quality");
    assert_eq!(clean_review.base_ref.as_deref(), Some("main"));
    assert_eq!(clean_review.board_task_key.as_deref(), Some("#372"));
    assert_eq!(clean_review.touched_file_count, 11);
    assert_eq!(clean_review.skipped_lenses.len(), 1);
    assert_eq!(clean_review.verdict.kind, CodeReviewVerdictKind::Clean);
    assert_eq!(clean_review.verdict.finding_count, 0);

    let findings_dto = listed
        .subagents
        .iter()
        .find(|item| item.id == seeded.completed_findings.id.as_i64())
        .ok_or(SubagentApiTestError::Http("missing findings reviewer"))?;
    let findings_review = findings_dto
        .review
        .as_ref()
        .ok_or(SubagentApiTestError::Http("missing findings metadata"))?;
    assert_eq!(
        findings_review.verdict.kind,
        CodeReviewVerdictKind::Findings
    );
    assert_eq!(findings_review.verdict.finding_count, 2);
    Ok(())
}

#[tokio::test]
async fn subagent_api_exposes_review_group_metadata_verdicts_and_batch_stop()
-> Result<(), SubagentApiTestError> {
    use beamshift_contracts::{CodeReviewVerdictKind, StopCodeReviewGroupResponse};

    let mut server = TestSubagentApiServer::start("beamshift-review-group-api", true).await?;
    let cookie = server.issue_session_cookie()?;
    let seeded = seed_review_group_runs(&server)?;

    let list_path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents",
        server.project_a.as_str(),
        server.primary_chat.as_i64()
    );
    let (status, listed): (StatusCode, ManagerSubagentListResponse) =
        server.get_json(&list_path, Some(&cookie)).await?;
    assert_eq!(status, StatusCode::OK);
    assert_listed_review_verdicts(&listed, &seeded)?;

    let stop_group_path = format!(
        "/api/projects/{}/manager/conversations/{}/review-groups/{}/stop",
        server.project_a.as_str(),
        server.primary_chat.as_i64(),
        seeded.group_id.as_i64()
    );
    let (unauth_status, _) = server.request_raw("POST", &stop_group_path, None).await?;
    assert_eq!(unauth_status, StatusCode::UNAUTHORIZED);

    let foreign_stop_path = format!(
        "/api/projects/{}/manager/conversations/{}/review-groups/{}/stop",
        server.project_b.as_str(),
        server.foreign_chat.as_i64(),
        seeded.group_id.as_i64()
    );
    let (foreign_status, foreign_err): (StatusCode, ApiErrorResponse) =
        server.post_json(&foreign_stop_path, Some(&cookie)).await?;
    assert_eq!(foreign_status, StatusCode::NOT_FOUND);
    assert_eq!(foreign_err.code, "review_group_not_found");

    let (stop_status, stopped_resp): (StatusCode, StopCodeReviewGroupResponse) =
        server.post_json(&stop_group_path, Some(&cookie)).await?;
    assert_eq!(stop_status, StatusCode::OK);
    assert_eq!(stopped_resp.review_group_id, seeded.group_id.as_i64());
    assert_eq!(stopped_resp.stopped.len(), 2);
    for item in &stopped_resp.stopped {
        assert_eq!(item.status, ManagerSubagentStatus::Stopped);
        let rev = item
            .review
            .as_ref()
            .ok_or(SubagentApiTestError::Http("missing review on stopped item"))?;
        assert_eq!(rev.verdict.kind, CodeReviewVerdictKind::Stopped);
    }

    let after_a = server
        .store
        .get_subagent(seeded.running_a.id)?
        .ok_or(SubagentApiTestError::Http("missing running_a"))?;
    let after_b = server
        .store
        .get_subagent(seeded.running_b.id)?
        .ok_or(SubagentApiTestError::Http("missing running_b"))?;
    let after_clean = server
        .store
        .get_subagent(seeded.completed_clean.id)?
        .ok_or(SubagentApiTestError::Http("missing completed_clean"))?;
    assert_eq!(after_a.status, SubagentStatus::Stopped);
    assert_eq!(after_b.status, SubagentStatus::Stopped);
    assert_eq!(after_clean.status, SubagentStatus::Completed);

    let topics = server.drain_bus_topics();
    assert!(topics.contains(&ChangeTopic::Ledger));

    server.finish().await
}

fn sample_api_spawn_invocation()
-> Result<beamshift_core::subagent_invocation::SubagentInvocation, InvalidHarnessId> {
    use std::collections::BTreeSet;

    use beamshift_core::board::{TaskId, TaskStatus, TaskTrack};
    use beamshift_core::mcp_auth::McpPermission;
    use beamshift_core::subagent_invocation::{
        ParameterOrigin, ParameterProvenance, SubagentEffortSource, SubagentInvocation,
        SubagentInvocationSource, SubagentModelSource,
    };

    Ok(SubagentInvocation {
        source_tool: SubagentInvocationSource::SubagentSpawn,
        raw_arguments_json: String::from(
            r#"{"role":"designer","skill_role":"designer","model":"claude-opus-4-6","reasoning_effort":"high","actions":["design_ui","design_drafts"],"scoped_task_id":373,"allowed_permissions":["board:tasks:read","board:drafts:read"],"allow_nested_subagents":false,"prompt":"Polish subagent invocation drawer"}"#,
        ),
        harness: HarnessId::parse("cc")?,
        requested_model: Some(String::from("claude-opus-4-6")),
        resolved_model: String::from("claude-opus-4-6"),
        initial_resolved_model: None,
        model_source: SubagentModelSource::ExplicitOverride,
        reasoning_effort: ReasoningEffort::High,
        reasoning_effort_source: SubagentEffortSource::ExplicitOverride,
        requested_reasoning_effort: Some(ReasoningEffort::High),
        skill_role: String::from("designer"),
        skill_role_origin: ParameterOrigin::Explicit,
        actions: vec![String::from("design_drafts"), String::from("design_ui")],
        explicit_actions: vec![String::from("design_drafts"), String::from("design_ui")],
        workspace_subdir: String::new(),
        workspace_subdir_origin: ParameterOrigin::Defaulted,
        read_only: false,
        allow_nested_subagents: false,
        allow_nested_subagents_provenance: ParameterProvenance::Explicit,
        scoped_task_id: Some(TaskId::new(373)),
        scoped_task_id_origin: ParameterOrigin::Explicit,
        allowed_permissions: Some(BTreeSet::from([
            McpPermission::BoardTasksRead,
            McpPermission::BoardDraftsRead,
        ])),
        allowed_permissions_provenance: ParameterProvenance::Explicit,
        allowed_tracks: Some(BTreeSet::from([TaskTrack::Manual])),
        allowed_target_statuses: Some(BTreeSet::from([TaskStatus::InReview])),
        allowed_subtask_target_statuses: Some(BTreeSet::from([TaskStatus::Done])),
        code_review: None,
    })
}

fn sample_api_review_invocation()
-> Result<beamshift_core::subagent_invocation::SubagentInvocation, InvalidHarnessId> {
    use std::collections::BTreeSet;

    use beamshift_core::board::TaskId;
    use beamshift_core::mcp_auth::McpPermission;
    use beamshift_core::model_roles::ModelRole;
    use beamshift_core::subagent_invocation::{
        CodeReviewTaskSource, ParameterOrigin, ParameterProvenance, SubagentCodeReviewInvocation,
        SubagentEffortSource, SubagentInvocation, SubagentInvocationSource, SubagentModelSource,
    };

    Ok(SubagentInvocation {
        source_tool: SubagentInvocationSource::CodeReview,
        raw_arguments_json: String::from(
            r#"{"base_ref":"main","task_id":373,"focus":"Verify invocation UI","workspace_subdir":"crates/web"}"#,
        ),
        harness: HarnessId::parse("cc")?,
        requested_model: None,
        resolved_model: String::from("claude-opus-4-6"),
        initial_resolved_model: None,
        model_source: SubagentModelSource::RoleDefault(ModelRole::CodeReviewer),
        reasoning_effort: ReasoningEffort::High,
        reasoning_effort_source: SubagentEffortSource::RoleDefault,
        requested_reasoning_effort: None,
        skill_role: String::from("reviewer"),
        skill_role_origin: ParameterOrigin::Defaulted,
        actions: vec![String::from("writing_rust")],
        explicit_actions: Vec::new(),
        workspace_subdir: String::from("crates/web"),
        workspace_subdir_origin: ParameterOrigin::Explicit,
        read_only: true,
        allow_nested_subagents: false,
        allow_nested_subagents_provenance: ParameterProvenance::EnforcedReadOnly,
        scoped_task_id: None,
        scoped_task_id_origin: ParameterOrigin::Defaulted,
        allowed_permissions: Some(BTreeSet::from([
            McpPermission::GitRead,
            McpPermission::SubagentSubmitResult,
        ])),
        allowed_permissions_provenance: ParameterProvenance::EnforcedReadOnly,
        allowed_tracks: None,
        allowed_target_statuses: None,
        allowed_subtask_target_statuses: None,
        code_review: Some(SubagentCodeReviewInvocation {
            lens_id: String::from("correctness"),
            lens_title: String::from("Correctness, Completeness & Performance"),
            base_ref: Some(String::from("main")),
            task_id: Some(TaskId::new(373)),
            task_id_source: Some(CodeReviewTaskSource::Explicit),
            requested_lenses: None,
            author_model: Some(String::from("gemini-4-neon")),
            author_model_origin: ParameterOrigin::Defaulted,
            focus: Some(String::from("Verify invocation UI")),
            has_author_summary: false,
            has_previous_findings: false,
        }),
    })
}

async fn fetch_invocation_detail(
    server: &TestSubagentApiServer,
    role: &str,
    prompt: &str,
    subdir: &str,
    review_link: Option<beamshift_core::code_review::SubagentReviewLink>,
    invocation: Option<beamshift_core::subagent_invocation::SubagentInvocation>,
) -> Result<(SubagentRun, ManagerSubagentDetailResponse), SubagentApiTestError> {
    let run = server.store.create_subagent(&NewSubagentRun {
        parent_conversation_id: server.primary_chat,
        parent_subagent_id: None,
        project_id: server.project_a.clone(),
        role: role.to_owned(),
        task_prompt: prompt.to_owned(),
        workspace_subdir: subdir.to_owned(),
        harness: HarnessId::parse("cc")?,
        model: String::from("claude-opus-4-6"),
        reasoning_effort: ReasoningEffort::High,
        depth: 1,
        review_link,
        invocation,
    })?;
    let path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}",
        server.project_a.as_str(),
        server.primary_chat.as_i64(),
        run.id.as_i64()
    );
    let (status, detail): (StatusCode, ManagerSubagentDetailResponse) =
        server.get_json(&path, None).await?;
    assert_eq!(status, StatusCode::OK);
    Ok((run, detail))
}

async fn assert_spawn_and_fallback_invocation_detail(
    server: &TestSubagentApiServer,
) -> Result<(), SubagentApiTestError> {
    use beamshift_contracts::{
        ParameterOriginWire, ParameterProvenanceWire, ReasoningEffortLevel,
        SubagentEffortSourceWire, SubagentInvocationSourceWire, SubagentModelSourceWire,
    };

    let (spawn_run, spawn_detail) = fetch_invocation_detail(
        server,
        "designer",
        "Polish subagent invocation drawer",
        "",
        None,
        Some(sample_api_spawn_invocation()?),
    )
    .await?;
    let spawn_inv = spawn_detail
        .invocation
        .as_ref()
        .ok_or(SubagentApiTestError::Http("expected spawn invocation"))?;
    assert_eq!(
        spawn_inv.source_tool,
        SubagentInvocationSourceWire::SubagentSpawn
    );
    assert_eq!(
        spawn_inv.model_source,
        SubagentModelSourceWire::ExplicitOverride
    );
    assert_eq!(spawn_inv.initial_resolved_model, None);
    assert_eq!(spawn_inv.reasoning_effort, ReasoningEffortLevel::High);
    assert_eq!(
        spawn_inv.reasoning_effort_source,
        SubagentEffortSourceWire::ExplicitOverride
    );
    assert_eq!(spawn_inv.skill_role_origin, ParameterOriginWire::Explicit);
    assert_eq!(spawn_inv.scoped_task_id, Some(373));
    assert_eq!(
        spawn_inv.scoped_task_id_origin,
        ParameterOriginWire::Explicit
    );
    assert_eq!(
        spawn_inv.allow_nested_subagents_provenance,
        ParameterProvenanceWire::Explicit
    );
    assert!(!spawn_inv.allow_nested_subagents);

    let pi = HarnessId::parse("pi")?;
    let updated = server.store.update_subagent_execution_model(
        spawn_run.id,
        &pi,
        "claude-sonnet-4-6",
        ReasoningEffort::Medium,
    )?;
    assert_eq!(updated.model, "claude-sonnet-4-6");
    let fallback_path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents/{}",
        server.project_a.as_str(),
        server.primary_chat.as_i64(),
        spawn_run.id.as_i64()
    );
    let (fb_status, fb_detail): (StatusCode, ManagerSubagentDetailResponse) =
        server.get_json(&fallback_path, None).await?;
    assert_eq!(fb_status, StatusCode::OK);
    let fb_inv = fb_detail
        .invocation
        .as_ref()
        .ok_or(SubagentApiTestError::Http("expected fallback invocation"))?;
    assert_eq!(fb_inv.harness, pi);
    assert_eq!(fb_inv.resolved_model, "claude-sonnet-4-6");
    assert_eq!(
        fb_inv.initial_resolved_model.as_deref(),
        Some("claude-opus-4-6")
    );
    assert_eq!(fb_inv.reasoning_effort, ReasoningEffortLevel::Medium);
    Ok(())
}

#[tokio::test]
async fn subagent_detail_returns_invocation_metadata_live_fallback_and_legacy_fallback()
-> Result<(), SubagentApiTestError> {
    use beamshift_contracts::{
        CodeReviewTaskSourceWire, ModelRoleWire, SubagentInvocationSourceWire,
        SubagentModelSourceWire,
    };
    use beamshift_core::code_review::{NewCodeReviewGroup, SubagentReviewLink};

    let server = TestSubagentApiServer::start("beamshift-invocation-api", false).await?;

    let (_, legacy_detail) = fetch_invocation_detail(
        &server,
        "legacy-worker",
        "Legacy delegated prompt",
        "legacy/sub",
        None,
        None,
    )
    .await?;
    assert_eq!(legacy_detail.invocation, None);
    assert_eq!(legacy_detail.task_prompt, "Legacy delegated prompt");
    assert_eq!(legacy_detail.subagent.workspace_subdir, "legacy/sub");

    assert_spawn_and_fallback_invocation_detail(&server).await?;

    let review_group = server.store.create_code_review_group(&NewCodeReviewGroup {
        parent_conversation_id: server.primary_chat,
        project_id: server.project_a.clone(),
        base_ref: Some(String::from("main")),
        workspace_subdir: String::from("crates/web"),
        board_task_key: Some(String::from("#373")),
        touched_file_count: 3,
        is_rereview: false,
        skipped_lenses: Vec::new(),
    })?;
    let (_, review_detail) = fetch_invocation_detail(
        &server,
        "code-review-correctness",
        "Code review assignment",
        "crates/web",
        Some(SubagentReviewLink {
            review_group_id: review_group.id,
            lens_id: String::from("correctness"),
            lens_title: String::from("Correctness, Completeness & Performance"),
        }),
        Some(sample_api_review_invocation()?),
    )
    .await?;
    let review_inv = review_detail
        .invocation
        .as_ref()
        .ok_or(SubagentApiTestError::Http("expected review invocation"))?;
    assert_eq!(
        review_inv.source_tool,
        SubagentInvocationSourceWire::CodeReview
    );
    assert_eq!(
        review_inv.model_source,
        SubagentModelSourceWire::RoleDefault {
            role: ModelRoleWire::CodeReviewer,
        }
    );
    assert!(review_inv.read_only);
    let cr = review_inv
        .code_review
        .as_ref()
        .ok_or(SubagentApiTestError::Http("expected code review metadata"))?;
    assert_eq!(cr.lens_id, "correctness");
    assert_eq!(cr.base_ref.as_deref(), Some("main"));
    assert_eq!(cr.task_id, Some(373));
    assert_eq!(cr.task_id_source, Some(CodeReviewTaskSourceWire::Explicit));
    assert_eq!(cr.focus.as_deref(), Some("Verify invocation UI"));

    server.finish().await
}

#[tokio::test]
async fn running_web_search_activity_preserves_query_text_without_verb_mangling()
-> Result<(), SubagentApiTestError> {
    let server = TestSubagentApiServer::start("beamshift-subagent-web-activity", false).await?;

    let streaming_run = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "researcher",
        "Look up git worktree prune docs",
    )?;
    let tail = server.store.upsert_streaming_tail(
        streaming_run.ledger_conversation_id,
        &StreamingDelta {
            stream_id: StreamId::new("web-stream-1"),
            kind: StreamingKind::ToolCall {
                call_id: String::from("call-web-1"),
                name: String::from("web_search"),
            },
            delta: json!({"query": "Git worktree prune docs"}).to_string(),
        },
    )?;
    assert_eq!(tail.stream_id.as_str(), "web-stream-1");

    let block_run = server.create_subagent_row(
        &server.project_a,
        server.primary_chat,
        "analyst",
        "Compare Rust async runtimes",
    )?;
    let appended = server.store.append_blocks(
        block_run.ledger_conversation_id,
        &[NewBlock::visible(BlockPayload::ToolCall {
            call_id: String::from("call-web-2"),
            name: String::from("web_search"),
            input: json!({"query": "List of Rust async runtimes"}).to_string(),
            interactive: false,
        })],
    )?;
    assert_eq!(appended.len(), 1);

    let path = format!(
        "/api/projects/{}/manager/conversations/{}/subagents",
        server.project_a.as_str(),
        server.primary_chat.as_i64()
    );
    let (status, listed): (StatusCode, ManagerSubagentListResponse) =
        server.get_json(&path, None).await?;
    assert_eq!(status, StatusCode::OK);

    let streaming_dto = listed
        .subagents
        .iter()
        .find(|item| item.id == streaming_run.id.as_i64())
        .ok_or(SubagentApiTestError::Http("missing streaming subagent"))?;
    assert_eq!(
        streaming_dto.latest_activity.as_deref(),
        Some("Git worktree prune docs")
    );

    let block_dto = listed
        .subagents
        .iter()
        .find(|item| item.id == block_run.id.as_i64())
        .ok_or(SubagentApiTestError::Http("missing block subagent"))?;
    assert_eq!(
        block_dto.latest_activity.as_deref(),
        Some("List of Rust async runtimes")
    );

    server.finish().await
}
