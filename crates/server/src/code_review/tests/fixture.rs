// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::extract::ws::WebSocketUpgrade;
use axum::http::HeaderMap;
use axum::routing::get;
use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentCapability, AgentdClientConfig, AgentdToHost, HostToAgentd,
    SessionKey, StartSessionSpec,
};
use beamshift_contracts::HarnessId;
use beamshift_core::ledger::{
    BlockPayload, ConversationId, LedgerStore, NewBlock, ReasoningEffort, Role,
};
use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
use beamshift_core::mcp_auth::McpPrincipal;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_guest_wire::McpBridgeConfig;
use beamshift_store::SqliteStore;
use futures_util::{SinkExt, StreamExt};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as ClientMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::agentd_bridge::handle_agentd_ws;
use crate::bus::ChangeHub;
use crate::code_review::CodeReviewDeps;
use crate::manager_catalog::{ConversationConfig, config_block};
use crate::mcp_tools::test_claim_runtime;
use crate::subagent_manager::test_support::TestSubagentRuntime;
use crate::task_claims::ClaimRuntime;

pub(super) const TEST_TIMEOUT: Duration = Duration::from_secs(5);

pub(super) type MockWsStream =
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>;

pub(super) struct TempDirGuard {
    pub(super) path: PathBuf,
}

impl TempDirGuard {
    pub(super) fn new(prefix: &str) -> Result<Self, std::io::Error> {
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
            tracing::debug!(path = %self.path.display(), %err, "cleanup failed");
        }
    }
}

pub(super) fn run_isolated_git(dir: &Path, args: &[&str]) -> Result<(), Box<dyn Error>> {
    let status = Command::new("git")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_AUTHOR_NAME", "Test")
        .env("GIT_AUTHOR_EMAIL", "test@example.com")
        .env("GIT_COMMITTER_NAME", "Test")
        .env("GIT_COMMITTER_EMAIL", "test@example.com")
        .arg("-C")
        .arg(dir)
        .args(args)
        .status()?;
    if !status.success() {
        return Err(format!("git {args:?} failed with {status}").into());
    }
    Ok(())
}

pub(super) struct CapturedReviewerSession {
    pub(super) session_key: SessionKey,
    pub(super) spec: StartSessionSpec,
    pub(super) principal: McpPrincipal,
}

pub(super) struct CodeReviewFixture {
    pub(super) dir: TempDirGuard,
    pub(super) workspace_dir: PathBuf,
    pub(super) store: Arc<SqliteStore>,
    pub(super) runtime: TestSubagentRuntime,
    pub(super) claim_runtime: ClaimRuntime,
    pub(super) ws_addr: SocketAddr,
    ws_server: JoinHandle<()>,
    pub(super) project_id: ProjectId,
    pub(super) conv_id: ConversationId,
}

impl CodeReviewFixture {
    pub(super) async fn new(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let dir = TempDirGuard::new(prefix)?;
        let workspace_dir = dir.path.join("workspace");
        fs::create_dir_all(&workspace_dir)?;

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
                tracing::warn!(%err, "code review mock agentd server exited with error");
            }
        });

        let (project_id, conv_id) = seed_default_project_and_conversation(&store, &workspace_dir)?;
        let claim_runtime = test_claim_runtime(&store);
        Ok(Self {
            dir,
            workspace_dir,
            store,
            runtime,
            claim_runtime,
            ws_addr,
            ws_server,
            project_id,
            conv_id,
        })
    }

    pub(super) fn deps<'a>(&'a self, principal: &'a McpPrincipal) -> CodeReviewDeps<'a> {
        CodeReviewDeps {
            store: &self.store,
            claim_runtime: &self.claim_runtime,
            subagents: &self.runtime.subagents,
            principal,
        }
    }

    pub(super) async fn provision_manager_principal(&self) -> Result<McpPrincipal, Box<dyn Error>> {
        let cfg_path = self
            .runtime
            .mcp_auth
            .provision_manager_conversation(self.conv_id, &self.project_id, None)
            .await?;
        let cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(cfg_path)?)?;
        Ok(self.runtime.mcp_auth.authenticate(&cfg.token)?)
    }

    pub(super) async fn connect_mock_peer(&self) -> Result<MockWsStream, Box<dyn Error>> {
        let token_path = self
            .runtime
            .agentd
            .provision_conversation(self.conv_id)
            .await?;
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
            capabilities: vec![
                AgentCapability::Session.as_str().to_owned(),
                AgentCapability::Multiplex.as_str().to_owned(),
            ],
        })?;
        ws.send(ClientMessage::Text(hello.into())).await?;
        let cancel = CancellationToken::new();
        let peer_id = self
            .runtime
            .agentd
            .wait_for_conversation_peer(self.conv_id, &cancel)
            .await?;
        assert_eq!(
            self.runtime
                .agentd
                .connected_peer_for_conversation(self.conv_id),
            Some(peer_id)
        );
        Ok(ws)
    }

    pub(super) async fn collect_started_sessions(
        &self,
        ws: &mut MockWsStream,
        expected_count: usize,
    ) -> Result<Vec<CapturedReviewerSession>, Box<dyn Error>> {
        let mut captured = Vec::with_capacity(expected_count);
        while captured.len() < expected_count {
            let frame = timeout(TEST_TIMEOUT, ws.next())
                .await?
                .ok_or("ws closed before all StartSession frames arrived")??;
            let ClientMessage::Text(text) = frame else {
                return Err("expected text ws frame".into());
            };
            let cmd: HostToAgentd = serde_json::from_str(text.as_str())?;
            if let HostToAgentd::StartSession {
                session_key, spec, ..
            } = cmd
            {
                let mcp_path = spec
                    .beamshift_mcp_config_path
                    .as_deref()
                    .ok_or("missing beamshift_mcp_config_path")?;
                let sub_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(mcp_path)?)?;
                let principal = self.runtime.mcp_auth.authenticate(&sub_cfg.token)?;
                captured.push(CapturedReviewerSession {
                    session_key,
                    spec,
                    principal,
                });
            }
        }
        Ok(captured)
    }

    pub(super) async fn finish(self) -> Result<(), Box<dyn Error>> {
        self.runtime.shutdown().await;
        self.ws_server.await?;
        drop(self.dir);
        Ok(())
    }
}

fn seed_default_project_and_conversation(
    store: &SqliteStore,
    workspace_dir: &Path,
) -> Result<(ProjectId, ConversationId), Box<dyn Error>> {
    let project_id = ProjectId::new("proj-code-review");
    let created = store.create_project(&NewProject {
        id: project_id.clone(),
        name: String::from("Code Review Project"),
        root_path: workspace_dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(created.id, project_id);

    let harness = HarnessId::parse("pi")?;
    let updated = store.replace_harness_models_if_allowed(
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
    assert!(updated);

    let conv_id = store.create_conversation(&project_id)?.id;
    let appended = store.append_blocks(
        conv_id,
        &[
            config_block(ConversationConfig {
                harness,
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
    Ok((project_id, conv_id))
}
