// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use axum::extract::{FromRef, Path, State};
use axum::routing::{patch, post};
use axum::{Json, Router};
use beamshift_contracts::{
    RegenerateManagerTitleResponse, RenameManagerConversationRequest,
    RenameManagerConversationResponse,
};
use beamshift_core::access::Permission;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    ConversationId, ConversationKind, LedgerStore, TitleSource, TitleWriteGuard, TitleWriteOutcome,
    normalize_manual_conversation_title,
};
use beamshift_core::project::ProjectId;
use beamshift_store::SqliteStore;
use tracing::warn;

use crate::auth::AuthenticatedSession;
use crate::bus::ChangeHub;
use crate::routes::ServerContext;
use crate::title_generator::{TitleGenerator, TitleRegenerateError};

use super::{ManagerApiError, ensure_scope_exists, load_scoped_conversation_by_kind, run_storage};

#[derive(Clone)]
pub struct TitleApiState {
    pub store: Arc<SqliteStore>,
    pub bus: Arc<ChangeHub>,
    pub title_generator: Arc<TitleGenerator>,
}

impl FromRef<Arc<ServerContext>> for TitleApiState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            bus: Arc::clone(&context.bus),
            title_generator: Arc::clone(&context.title_generator),
        }
    }
}

pub fn title_routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    TitleApiState: FromRef<S>,
{
    Router::new()
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/title",
            patch(rename_conversation),
        )
        .route(
            "/api/projects/{id}/manager/conversations/{conv_id}/title/regenerate",
            post(regenerate_title),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/title",
            patch(rename_session_conversation),
        )
        .route(
            "/api/projects/{id}/sessions/conversations/{conv_id}/title/regenerate",
            post(regenerate_session_title),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/title",
            patch(rename_scratch_conversation),
        )
        .route(
            "/api/scratch/conversations/{conv_id}/title/regenerate",
            post(regenerate_scratch_title),
        )
}

async fn rename_conversation(
    session: AuthenticatedSession,
    State(state): State<TitleApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<RenameManagerConversationRequest>,
) -> Result<Json<RenameManagerConversationResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    rename_conversation_for_kind(
        state,
        Some(pid),
        raw_conv_id,
        ConversationKind::Manager,
        payload,
    )
    .await
}

async fn rename_session_conversation(
    session: AuthenticatedSession,
    State(state): State<TitleApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<RenameManagerConversationRequest>,
) -> Result<Json<RenameManagerConversationResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    rename_conversation_for_kind(
        state,
        Some(pid),
        raw_conv_id,
        ConversationKind::Coding,
        payload,
    )
    .await
}

async fn rename_scratch_conversation(
    session: AuthenticatedSession,
    State(state): State<TitleApiState>,
    Path(raw_conv_id): Path<i64>,
    Json(payload): Json<RenameManagerConversationRequest>,
) -> Result<Json<RenameManagerConversationResponse>, ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    rename_conversation_for_kind(state, None, raw_conv_id, ConversationKind::Scratch, payload).await
}

async fn rename_conversation_for_kind(
    state: TitleApiState,
    project_id: Option<ProjectId>,
    raw_conv_id: i64,
    kind: ConversationKind,
    payload: RenameManagerConversationRequest,
) -> Result<Json<RenameManagerConversationResponse>, ManagerApiError> {
    let title = normalize_manual_conversation_title(&payload.title)
        .map_err(ManagerApiError::InvalidTitle)?;
    let conv_id = ConversationId::new(raw_conv_id);
    let title_for_store = title.clone();
    let bus_scope = project_id
        .clone()
        .map_or(ChangeScope::Scratch, ChangeScope::Project);

    run_storage(&state.store, move |store| {
        ensure_scope_exists(store, project_id.as_ref())?;
        drop(load_scoped_conversation_by_kind(
            store,
            project_id.as_ref(),
            kind,
            conv_id,
        )?);
        match store
            .append_title_block(
                conv_id,
                project_id.as_ref(),
                &title_for_store,
                TitleSource::Manual,
                None,
                TitleWriteGuard::Unconditional,
            )
            .map_err(|err| ManagerApiError::from_store(&err))?
        {
            TitleWriteOutcome::Written(_) => Ok(()),
            TitleWriteOutcome::Missing => Err(ManagerApiError::ConversationNotFound {
                id: conv_id.as_i64(),
            }),
            TitleWriteOutcome::Superseded => Err(ManagerApiError::TitleSuperseded),
        }
    })
    .await?;

    state.title_generator.clear_throttle(conv_id);
    state
        .bus
        .push(ChangeSignal::scoped(ChangeTopic::Ledger, bus_scope));
    Ok(Json(RenameManagerConversationResponse {
        conversation_id: conv_id.as_i64(),
        title,
    }))
}

async fn regenerate_title(
    session: AuthenticatedSession,
    State(state): State<TitleApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<Json<RegenerateManagerTitleResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &pid)
        .map_err(ManagerApiError::Auth)?;
    regenerate_title_for_kind(state, pid, raw_conv_id, ConversationKind::Manager).await
}

async fn regenerate_session_title(
    session: AuthenticatedSession,
    State(state): State<TitleApiState>,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
) -> Result<Json<RegenerateManagerTitleResponse>, ManagerApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &pid)
        .map_err(ManagerApiError::Auth)?;
    regenerate_title_for_kind(state, pid, raw_conv_id, ConversationKind::Coding).await
}

async fn regenerate_scratch_title(
    session: AuthenticatedSession,
    State(state): State<TitleApiState>,
    Path(raw_conv_id): Path<i64>,
) -> Result<Json<RegenerateManagerTitleResponse>, ManagerApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerApiError::Auth)?;
    let conv_id = ConversationId::new(raw_conv_id);
    let title = state
        .title_generator
        .regenerate_scratch_title(conv_id)
        .await
        .map_err(map_regenerate_error)?;
    Ok(Json(RegenerateManagerTitleResponse {
        conversation_id: conv_id.as_i64(),
        title,
    }))
}

async fn regenerate_title_for_kind(
    state: TitleApiState,
    project_id: ProjectId,
    raw_conv_id: i64,
    kind: ConversationKind,
) -> Result<Json<RegenerateManagerTitleResponse>, ManagerApiError> {
    let conv_id = ConversationId::new(raw_conv_id);
    let title = state
        .title_generator
        .regenerate_title(&project_id, conv_id, kind)
        .await
        .map_err(map_regenerate_error)?;
    Ok(Json(RegenerateManagerTitleResponse {
        conversation_id: conv_id.as_i64(),
        title,
    }))
}

fn map_regenerate_error(err: TitleRegenerateError) -> ManagerApiError {
    match err {
        TitleRegenerateError::ProjectNotFound => ManagerApiError::ProjectNotFound,
        TitleRegenerateError::ConversationNotFound { id } => {
            ManagerApiError::ConversationNotFound { id }
        }
        TitleRegenerateError::NoProse => ManagerApiError::NoTitleProse,
        TitleRegenerateError::HarnessConsentRequired {
            harness,
            display_name,
        } => ManagerApiError::HarnessConsentRequired {
            harness,
            display_name,
        },
        TitleRegenerateError::InvalidSelection(selection) => {
            ManagerApiError::InvalidSelection(selection)
        }
        TitleRegenerateError::AlreadyInFlight => ManagerApiError::TitleGenerationInProgress,
        TitleRegenerateError::SupersededByManualTitle => ManagerApiError::TitleSuperseded,
        TitleRegenerateError::RejectedOutput(rejection) => {
            warn!(error = &rejection as &dyn Error, "generated title rejected");
            ManagerApiError::TitleGenerationFailed
        }
        TitleRegenerateError::Derive(derive_err) => {
            warn!(
                error = &derive_err as &dyn Error,
                "title regeneration failed"
            );
            ManagerApiError::TitleGenerationFailed
        }
        TitleRegenerateError::ShuttingDown => ManagerApiError::Storage,
        TitleRegenerateError::Store(store_err) => ManagerApiError::from_store(&store_err),
        TitleRegenerateError::Task(join_err) => {
            warn!(
                error = &join_err as &dyn Error,
                "title regeneration task failed"
            );
            ManagerApiError::Storage
        }
    }
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::net::SocketAddr;
    use std::num::ParseIntError;
    use std::path::PathBuf;
    use std::string::FromUtf8Error;
    use std::sync::Arc;

    use axum::http::StatusCode;
    use axum::http::status::InvalidStatusCode;
    use beamshift_contracts::{
        ApiErrorResponse, HarnessId, InvalidHarnessId, MAX_CONVERSATION_TITLE_CHARS,
        RegenerateManagerTitleResponse, RenameManagerConversationRequest,
        RenameManagerConversationResponse,
    };
    use beamshift_core::ledger::{
        Awaiting, BlockPayload, LedgerStore, NewBlock, ReasoningEffort, Role, StatusKind, StreamId,
        StreamingDelta, StreamingKind,
    };
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::subagent::{NewSubagentRun, SubagentStore};
    use beamshift_harness::HarnessLayerError;
    use beamshift_ledger::agency::ratchet::{self, CursorPosition};
    use beamshift_ledger::agency::send_admissible;
    use beamshift_store::{SqliteStore, StoreError};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::sync::Notify;
    use tokio::task::{JoinError, JoinHandle};
    use tokio_util::sync::CancellationToken;
    use uuid::Uuid;

    use crate::bus::ChangeHub;
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::title_generator::{
        TitleDeriveFuture, TitleDeriveRequest, TitleDeriver, TitleGenerator, TitleGeneratorConfig,
    };

    use super::{TitleApiState, title_routes};

    #[derive(Debug)]
    enum ApiTitleTestError {
        Io(std::io::Error),
        Store(StoreError),
        Layer(HarnessLayerError),
        InvalidHarness(InvalidHarnessId),
        Json(serde_json::Error),
        Utf8(FromUtf8Error),
        StatusCodeParse(ParseIntError),
        InvalidStatusCode(InvalidStatusCode),
        Join(JoinError),
        MissingHttpHeadSeparator,
        MissingStatusLineToken,
        MissingConversation,
    }

    impl fmt::Display for ApiTitleTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::InvalidHarness(err) => err.fmt(formatter),
                Self::Json(err) => err.fmt(formatter),
                Self::Utf8(err) => err.fmt(formatter),
                Self::StatusCodeParse(err) => err.fmt(formatter),
                Self::InvalidStatusCode(err) => err.fmt(formatter),
                Self::Join(err) => err.fmt(formatter),
                Self::MissingHttpHeadSeparator => {
                    formatter.write_str("HTTP response missing header separator")
                }
                Self::MissingStatusLineToken => {
                    formatter.write_str("HTTP response missing status code token")
                }
                Self::MissingConversation => {
                    formatter.write_str("expected conversation row to exist")
                }
            }
        }
    }

    impl Error for ApiTitleTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Store(err) => Some(err),
                Self::Layer(err) => Some(err),
                Self::InvalidHarness(err) => Some(err),
                Self::Json(err) => Some(err),
                Self::Utf8(err) => Some(err),
                Self::StatusCodeParse(err) => Some(err),
                Self::InvalidStatusCode(err) => Some(err),
                Self::Join(err) => Some(err),
                Self::MissingHttpHeadSeparator
                | Self::MissingStatusLineToken
                | Self::MissingConversation => None,
            }
        }
    }

    impl From<std::io::Error> for ApiTitleTestError {
        fn from(err: std::io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<StoreError> for ApiTitleTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    impl From<HarnessLayerError> for ApiTitleTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<InvalidHarnessId> for ApiTitleTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidHarness(err)
        }
    }

    impl From<serde_json::Error> for ApiTitleTestError {
        fn from(err: serde_json::Error) -> Self {
            Self::Json(err)
        }
    }

    impl From<FromUtf8Error> for ApiTitleTestError {
        fn from(err: FromUtf8Error) -> Self {
            Self::Utf8(err)
        }
    }

    impl From<ParseIntError> for ApiTitleTestError {
        fn from(err: ParseIntError) -> Self {
            Self::StatusCodeParse(err)
        }
    }

    impl From<InvalidStatusCode> for ApiTitleTestError {
        fn from(err: InvalidStatusCode) -> Self {
            Self::InvalidStatusCode(err)
        }
    }

    impl From<JoinError> for ApiTitleTestError {
        fn from(err: JoinError) -> Self {
            Self::Join(err)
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
                    "failed to remove manager_api title test dir"
                );
            }
        }
    }

    struct StaticDeriver {
        reply: String,
    }

    impl TitleDeriver for StaticDeriver {
        fn derive_title(
            &self,
            request: TitleDeriveRequest,
            cancel: CancellationToken,
        ) -> TitleDeriveFuture<'_> {
            drop(request);
            drop(cancel);
            let reply = self.reply.clone();
            Box::pin(async move { Ok(reply) })
        }
    }

    struct GatedDeriver {
        started: Arc<Notify>,
        release: Arc<Notify>,
        reply: String,
    }

    impl TitleDeriver for GatedDeriver {
        fn derive_title(
            &self,
            request: TitleDeriveRequest,
            cancel: CancellationToken,
        ) -> TitleDeriveFuture<'_> {
            drop(request);
            drop(cancel);
            let started = Arc::clone(&self.started);
            let release = Arc::clone(&self.release);
            let reply = self.reply.clone();
            Box::pin(async move {
                started.notify_one();
                release.notified().await;
                Ok(reply)
            })
        }
    }

    async fn send_http(
        addr: SocketAddr,
        method: &str,
        path: &str,
        body: Option<&str>,
    ) -> Result<(StatusCode, String), ApiTitleTestError> {
        let mut stream = TcpStream::connect(addr).await?;
        let payload = body.unwrap_or("");
        let content_type = if body.is_some() {
            "Content-Type: application/json\r\n"
        } else {
            ""
        };
        let request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(request.as_bytes()).await?;
        stream.flush().await?;
        let mut raw = Vec::new();
        let read_bytes = stream.read_to_end(&mut raw).await?;
        assert!(read_bytes > 0);
        let text = String::from_utf8(raw)?;
        let (head, response_body) = text
            .split_once("\r\n\r\n")
            .ok_or(ApiTitleTestError::MissingHttpHeadSeparator)?;
        let status_token = head
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1))
            .ok_or(ApiTitleTestError::MissingStatusLineToken)?;
        let status = StatusCode::from_u16(status_token.parse::<u16>()?)?;
        Ok((status, response_body.to_owned()))
    }

    struct ApiFixture {
        dir: TempDirGuard,
        store: Arc<SqliteStore>,
        project_a: ProjectId,
        project_b: ProjectId,
        addr: SocketAddr,
        shutdown: CancellationToken,
        server: JoinHandle<()>,
    }

    impl ApiFixture {
        async fn with_deriver(
            label: &str,
            deriver: Arc<dyn TitleDeriver>,
        ) -> Result<Self, ApiTitleTestError> {
            let dir = TempDirGuard::new(label)?;
            let store = Arc::new(SqliteStore::open(&dir.path)?);
            let harnesses = test_harness_policy()?;
            let (bus, tabs_changed) = ChangeHub::new();
            drop(tabs_changed);
            let bus = Arc::new(bus);

            let project_a = ProjectId::new(String::from("proj-a"));
            let project_b = ProjectId::new(String::from("proj-b"));
            let primary_dir = dir.path.join("a");
            let other_dir = dir.path.join("b");
            fs::create_dir_all(&primary_dir)?;
            fs::create_dir_all(&other_dir)?;
            let created_a = store.create_project(&NewProject {
                id: project_a.clone(),
                name: String::from("Project A"),
                root_path: primary_dir.to_string_lossy().into_owned(),
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
            })?;
            assert_eq!(created_a.id, project_a);
            let created_b = store.create_project(&NewProject {
                id: project_b.clone(),
                name: String::from("Project B"),
                root_path: other_dir.to_string_lossy().into_owned(),
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
            })?;
            assert_eq!(created_b.id, project_b);

            let pi = HarnessId::parse("pi")?;
            let replaced = store.replace_harness_models_if_allowed(
                &pi,
                CatalogWriteGate::Unconditional,
                &[CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-standard"),
                    name: String::from("Pi Standard"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::None,
                    supported_efforts: vec![ReasoningEffort::None, ReasoningEffort::Medium],
                }],
            )?;
            assert!(replaced);

            let shutdown = CancellationToken::new();
            let title_generator = TitleGenerator::new(TitleGeneratorConfig {
                store: Arc::clone(&store),
                harnesses,
                bus: Arc::clone(&bus),
                deriver,
                shutdown: shutdown.clone(),
            });
            let state = TitleApiState {
                store: Arc::clone(&store),
                bus,
                title_generator,
            };
            let owner = crate::auth_test_support::owner_session(&store)?;
            let app = title_routes()
                .layer(axum::Extension(owner))
                .with_state(state);
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let server_shutdown = shutdown.clone();
            let server = tokio::spawn(async move {
                let result = axum::serve(listener, app)
                    .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                    .await;
                assert!(result.is_ok());
            });
            Ok(Self {
                dir,
                store,
                project_a,
                project_b,
                addr,
                shutdown,
                server,
            })
        }

        async fn new(label: &str, reply: &str) -> Result<Self, ApiTitleTestError> {
            Self::with_deriver(
                label,
                Arc::new(StaticDeriver {
                    reply: reply.to_owned(),
                }),
            )
            .await
        }

        async fn finish(self) {
            self.shutdown.cancel();
            assert!(self.server.await.is_ok());
            assert!(self.dir.path.exists());
        }
    }

    async fn assert_patch_error(
        addr: SocketAddr,
        path: &str,
        title: String,
        expected_status: StatusCode,
        expected_code: &str,
    ) -> Result<(), ApiTitleTestError> {
        let body = serde_json::to_string(&RenameManagerConversationRequest { title })?;
        let (status, resp) = send_http(addr, "PATCH", path, Some(&body)).await?;
        assert_eq!(status, expected_status);
        let err: ApiErrorResponse = serde_json::from_str(&resp)?;
        assert_eq!(err.code, expected_code);
        Ok(())
    }

    #[tokio::test]
    async fn patch_title_preserves_quotes_and_is_streaming_safe() -> Result<(), ApiTitleTestError> {
        let fixture = ApiFixture::new("patch-title-ok", "Unused").await?;
        let (conv, ids) = fixture.store.create_conversation_with_settled_blocks(
            &fixture.project_a,
            &[NewBlock::visible(BlockPayload::Text {
                role: Role::User,
                content: String::from("Fix websocket reconnect"),
                queued_from: None,
            })],
        )?;
        assert_eq!(ids.len(), 1);

        let streaming = fixture.store.upsert_streaming_tail(
            conv.id,
            &StreamingDelta {
                stream_id: StreamId::new("stream-1"),
                kind: StreamingKind::Text,
                delta: String::from("Checking..."),
            },
        )?;
        assert_eq!(streaming.conversation_id, conv.id);

        let path = format!(
            "/api/projects/{}/manager/conversations/{}/title",
            fixture.project_a.as_str(),
            conv.id.as_i64()
        );
        let rename_body = serde_json::to_string(&RenameManagerConversationRequest {
            title: String::from("  \"Websocket   reconnect\nfix\"  "),
        })?;
        let (ok_status, ok_body) =
            send_http(fixture.addr, "PATCH", &path, Some(&rename_body)).await?;
        assert_eq!(ok_status, StatusCode::OK);
        let parsed: RenameManagerConversationResponse = serde_json::from_str(&ok_body)?;
        assert_eq!(parsed.conversation_id, conv.id.as_i64());
        assert_eq!(parsed.title, "\"Websocket reconnect fix\"");

        let refreshed_conv = fixture
            .store
            .get_conversation(conv.id)?
            .ok_or(ApiTitleTestError::MissingConversation)?;
        let blocks = fixture.store.list_blocks(conv.id)?;
        let last_id = blocks
            .last()
            .ok_or(ApiTitleTestError::MissingConversation)?
            .id
            .as_i64();
        assert_eq!(refreshed_conv.last_processed_block_id, last_id);
        let plan = ratchet::evaluate(&refreshed_conv, &blocks);
        assert_eq!(
            plan.position,
            CursorPosition::AtTail {
                frontier: Some(Awaiting::Model)
            }
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn patch_title_keeps_idle_chat_settled_and_movable() -> Result<(), ApiTitleTestError> {
        let fixture = ApiFixture::new("patch-title-idle", "Unused").await?;
        let (idle_conv, idle_ids) = fixture.store.create_conversation_with_settled_blocks(
            &fixture.project_a,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Check idle state"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("All done."),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(idle_ids.len(), 2);
        let idle_path = format!(
            "/api/projects/{}/manager/conversations/{}/title",
            fixture.project_a.as_str(),
            idle_conv.id.as_i64()
        );
        let idle_body = serde_json::to_string(&RenameManagerConversationRequest {
            title: String::from("Idle settled chat"),
        })?;
        let (idle_status, _) =
            send_http(fixture.addr, "PATCH", &idle_path, Some(&idle_body)).await?;
        assert_eq!(idle_status, StatusCode::OK);

        let idle_after = fixture
            .store
            .get_conversation(idle_conv.id)?
            .ok_or(ApiTitleTestError::MissingConversation)?;
        let idle_blocks = fixture.store.list_blocks(idle_conv.id)?;
        assert!(send_admissible(&idle_after, &idle_blocks));
        let moved = fixture.store.move_conversation(
            &fixture.project_a,
            idle_conv.id,
            &fixture.project_b,
        )?;
        assert_eq!(
            moved.demoted_messages,
            [] as [beamshift_core::ledger::DemotedQueuedMessage; 0]
        );
        assert!(
            !fixture
                .store
                .list_blocks(idle_conv.id)?
                .iter()
                .any(|block| {
                    matches!(
                        block.payload,
                        BlockPayload::Status {
                            kind: StatusKind::Interrupted { .. }
                        }
                    )
                })
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn patch_title_rejects_invalid_cross_project_and_subagent()
    -> Result<(), ApiTitleTestError> {
        let fixture = ApiFixture::new("patch-title-err", "Unused").await?;
        let conv = fixture.store.create_conversation(&fixture.project_a)?;
        let path = format!(
            "/api/projects/{}/manager/conversations/{}/title",
            fixture.project_a.as_str(),
            conv.id.as_i64()
        );

        assert_patch_error(
            fixture.addr,
            &path,
            String::from("   \n\u{200B}\u{202E}\u{FEFF}  "),
            StatusCode::BAD_REQUEST,
            "invalid_title",
        )
        .await?;
        assert_patch_error(
            fixture.addr,
            &path,
            "a".repeat(MAX_CONVERSATION_TITLE_CHARS + 1),
            StatusCode::BAD_REQUEST,
            "invalid_title",
        )
        .await?;

        let cross_path = format!(
            "/api/projects/{}/manager/conversations/{}/title",
            fixture.project_b.as_str(),
            conv.id.as_i64()
        );
        assert_patch_error(
            fixture.addr,
            &cross_path,
            String::from("Cross project"),
            StatusCode::NOT_FOUND,
            "conversation_not_found",
        )
        .await?;

        let subagent = fixture.store.create_subagent(&NewSubagentRun {
            parent_conversation_id: conv.id,
            parent_subagent_id: None,
            project_id: fixture.project_a.clone(),
            role: String::from("researcher"),
            task_prompt: String::from("Check logs"),
            workspace_subdir: String::from("sub"),
            harness: HarnessId::parse("pi")?,
            model: String::from("pi-standard"),
            reasoning_effort: ReasoningEffort::None,
            depth: 1,
        })?;
        let sub_path = format!(
            "/api/projects/{}/manager/conversations/{}/title",
            fixture.project_a.as_str(),
            subagent.ledger_conversation_id.as_i64()
        );
        assert_patch_error(
            fixture.addr,
            &sub_path,
            String::from("Subagent title"),
            StatusCode::NOT_FOUND,
            "conversation_not_found",
        )
        .await?;

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn post_regenerate_title_returns_derived_title_rejects_empty_and_cross_project()
    -> Result<(), ApiTitleTestError> {
        let fixture = ApiFixture::new("regen-title", "\"Refactored ledger queries\"").await?;
        let empty_conv = fixture.store.create_conversation(&fixture.project_a)?;

        let empty_path = format!(
            "/api/projects/{}/manager/conversations/{}/title/regenerate",
            fixture.project_a.as_str(),
            empty_conv.id.as_i64()
        );
        let (empty_status, empty_resp) = send_http(fixture.addr, "POST", &empty_path, None).await?;
        assert_eq!(empty_status, StatusCode::CONFLICT);
        let empty_err: ApiErrorResponse = serde_json::from_str(&empty_resp)?;
        assert_eq!(empty_err.code, "no_title_prose");

        let (conv, ids) = fixture.store.create_conversation_with_settled_blocks(
            &fixture.project_a,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Optimize ledger read queries"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Let us batch them cleanly."),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(ids.len(), 2);

        let cross_regen_path = format!(
            "/api/projects/{}/manager/conversations/{}/title/regenerate",
            fixture.project_b.as_str(),
            conv.id.as_i64()
        );
        let (cross_status, cross_resp) =
            send_http(fixture.addr, "POST", &cross_regen_path, None).await?;
        assert_eq!(cross_status, StatusCode::NOT_FOUND);
        let cross_err: ApiErrorResponse = serde_json::from_str(&cross_resp)?;
        assert_eq!(cross_err.code, "conversation_not_found");

        let regen_path = format!(
            "/api/projects/{}/manager/conversations/{}/title/regenerate",
            fixture.project_a.as_str(),
            conv.id.as_i64()
        );
        let (regen_status, regen_body) = send_http(fixture.addr, "POST", &regen_path, None).await?;
        assert_eq!(regen_status, StatusCode::OK);
        let parsed: RegenerateManagerTitleResponse = serde_json::from_str(&regen_body)?;
        assert_eq!(parsed.conversation_id, conv.id.as_i64());
        assert_eq!(parsed.title, "Refactored ledger queries");

        let refreshed = fixture
            .store
            .get_conversation(conv.id)?
            .ok_or(ApiTitleTestError::MissingConversation)?;
        let blocks = fixture.store.list_blocks(conv.id)?;
        assert!(send_admissible(&refreshed, &blocks));

        let summaries: std::collections::HashMap<_, _> = fixture
            .store
            .list_conversation_summaries(&fixture.project_a)?
            .into_iter()
            .map(|item| (item.conversation_id, item))
            .collect();
        assert_eq!(
            summaries
                .get(&conv.id)
                .and_then(|item| item.title.as_deref()),
            Some("Refactored ledger queries")
        );

        fixture.finish().await;
        Ok(())
    }

    #[tokio::test]
    async fn post_regenerate_reports_in_progress_and_manual_superseded_conflicts()
    -> Result<(), ApiTitleTestError> {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let fixture = ApiFixture::with_deriver(
            "regen-conflicts",
            Arc::new(GatedDeriver {
                started: Arc::clone(&started),
                release: Arc::clone(&release),
                reply: String::from("Generated while racing"),
            }),
        )
        .await?;

        let (conv, ids) = fixture.store.create_conversation_with_settled_blocks(
            &fixture.project_a,
            &[
                NewBlock::visible(BlockPayload::Text {
                    role: Role::User,
                    content: String::from("Test concurrent regenerate"),
                    queued_from: None,
                }),
                NewBlock::visible(BlockPayload::Text {
                    role: Role::Assistant,
                    content: String::from("Running now."),
                    queued_from: None,
                }),
            ],
        )?;
        assert_eq!(ids.len(), 2);

        let regen_path = format!(
            "/api/projects/{}/manager/conversations/{}/title/regenerate",
            fixture.project_a.as_str(),
            conv.id.as_i64()
        );
        let patch_path = format!(
            "/api/projects/{}/manager/conversations/{}/title",
            fixture.project_a.as_str(),
            conv.id.as_i64()
        );

        let addr = fixture.addr;
        let first_path = regen_path.clone();
        let first_req =
            tokio::spawn(async move { send_http(addr, "POST", &first_path, None).await });
        started.notified().await;

        let (dup_status, dup_body) = send_http(fixture.addr, "POST", &regen_path, None).await?;
        assert_eq!(dup_status, StatusCode::CONFLICT);
        let dup_err: ApiErrorResponse = serde_json::from_str(&dup_body)?;
        assert_eq!(dup_err.code, "title_generation_in_progress");

        let manual_body = serde_json::to_string(&RenameManagerConversationRequest {
            title: String::from("Manual winner"),
        })?;
        let (patch_status, _) =
            send_http(fixture.addr, "PATCH", &patch_path, Some(&manual_body)).await?;
        assert_eq!(patch_status, StatusCode::OK);

        release.notify_one();
        let (first_status, first_body) = first_req.await??;
        assert_eq!(first_status, StatusCode::CONFLICT);
        let first_err: ApiErrorResponse = serde_json::from_str(&first_body)?;
        assert_eq!(first_err.code, "title_superseded");

        let summaries = fixture
            .store
            .list_conversation_summaries(&fixture.project_a)?;
        assert_eq!(summaries[0].title.as_deref(), Some("Manual winner"));

        fixture.finish().await;
        Ok(())
    }
}
