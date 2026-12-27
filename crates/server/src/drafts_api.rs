// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{DefaultBodyLimit, Path, Query, Request, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use beamshift_contracts::{
    DraftScopeKindWire, GetServerDraftResponse, ManagerAttachmentUploadResponse,
    PutServerDraftRequest, PutServerDraftResponse, ServerDraftConflictResponse, ServerDraftDto,
    ServerDraftQuoteDto,
};
use beamshift_core::access::{AccessLinkId, Permission};
use beamshift_core::change::{ChangeScope, ChangeSignal};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_core::server_draft::{
    ClearServerDraftOutcome, DraftKey, DraftScopeKind, MAX_DRAFT_ATTACHMENT_ID_BYTES,
    MAX_DRAFT_ATTACHMENTS, MAX_DRAFT_BODY_BYTES, MAX_DRAFT_QUOTE_ID_BYTES,
    MAX_DRAFT_QUOTE_LABEL_BYTES, MAX_DRAFT_QUOTE_TEXT_BYTES, MAX_DRAFT_QUOTES,
    MAX_DRAFT_REQUEST_BODY_BYTES, MAX_DRAFT_TITLE_BYTES, ServerDraft, ServerDraftQuote,
    ServerDraftState, ServerDraftStore, UpsertServerDraft, UpsertServerDraftOutcome,
    is_valid_draft_target_id,
};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use tokio::task;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::board_attachments::BoardAttachmentStore;
use crate::http_ranges::set_header;
use crate::manager_attachments::{ManagerAttachmentStore, StagedAttachmentSurface};
use crate::routes::ServerContext;
use crate::staged_attachment_store::StagedAttachmentOwner;

#[derive(Debug, Deserialize)]
pub struct DraftQuery {
    pub scope_kind: DraftScopeKindWire,
    pub target_id: String,
    #[serde(default)]
    pub expected_revision: Option<i64>,
}

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            "/api/projects/{id}/drafts",
            get(get_draft).put(put_draft).delete(delete_draft),
        )
        .route(
            "/api/scratch/drafts",
            get(get_scratch_draft)
                .put(put_scratch_draft)
                .delete(delete_scratch_draft),
        )
        .layer(DefaultBodyLimit::max(MAX_DRAFT_REQUEST_BODY_BYTES))
        .layer(middleware::from_fn(attach_no_store_header))
}

async fn attach_no_store_header(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    set_header(
        response.headers_mut(),
        CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

pub async fn get_scratch_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<DraftQuery>,
) -> Result<Json<GetServerDraftResponse>, ApiError> {
    if query.scope_kind != DraftScopeKindWire::ScratchChat {
        return Err(ApiError::bad_request(
            "invalid_scope_kind",
            "Invalid draft scope kind.",
        ));
    }
    session.require_untargeted(Permission::HostScratchUse)?;
    validate_target_id(&query.target_id)?;

    let key = DraftKey::scratch(query.target_id);
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let board_attachments = Arc::clone(&context.board_attachments);
    let state = run_storage(&context.store, move |store| {
        let stored = store.get_draft_state(&key).map_err(ApiError::from_store)?;
        Ok(GetServerDraftResponse {
            draft: stored
                .draft
                .map(|entry| draft_to_dto(entry, &manager_attachments, &board_attachments)),
            revision: stored.revision,
        })
    })
    .await?;

    Ok(Json(state))
}

pub async fn put_scratch_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<PutServerDraftRequest>,
) -> Result<Response, ApiError> {
    if payload.scope_kind != DraftScopeKindWire::ScratchChat {
        return Err(ApiError::bad_request(
            "invalid_scope_kind",
            "Invalid draft scope kind.",
        ));
    }
    session.require_untargeted(Permission::HostScratchUse)?;
    validate_target_id(&payload.target_id)?;
    validate_expected_revision(payload.expected_revision)?;
    let upsert = validate_and_convert_payload(
        payload.body,
        payload.title,
        payload.attachment_ids,
        payload.quotes,
    )?;

    let key = DraftKey::scratch(payload.target_id);
    let expected_revision = payload.expected_revision;
    let actor_link_id = Some(session.session.link_id);
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let board_attachments = Arc::clone(&context.board_attachments);
    let outcome = run_storage(&context.store, move |store| {
        let outcome = store
            .upsert_draft(&key, &upsert, expected_revision, actor_link_id)
            .map_err(ApiError::from_store)?;
        Ok(match outcome {
            UpsertServerDraftOutcome::Saved(state) => {
                PutRouteOutcome::Saved(PutServerDraftResponse {
                    draft: state
                        .draft
                        .map(|entry| draft_to_dto(entry, &manager_attachments, &board_attachments)),
                    revision: state.revision,
                })
            }
            UpsertServerDraftOutcome::Conflict(current) => PutRouteOutcome::Conflict(
                conflict_response(current, &manager_attachments, &board_attachments),
            ),
        })
    })
    .await?;

    match outcome {
        PutRouteOutcome::Saved(response) => Ok(Json(response).into_response()),
        PutRouteOutcome::Conflict(conflict) => {
            Ok((StatusCode::CONFLICT, Json(conflict)).into_response())
        }
    }
}

pub async fn delete_scratch_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<DraftQuery>,
) -> Result<Response, ApiError> {
    if query.scope_kind != DraftScopeKindWire::ScratchChat {
        return Err(ApiError::bad_request(
            "invalid_scope_kind",
            "Invalid draft scope kind.",
        ));
    }
    session.require_untargeted(Permission::HostScratchUse)?;
    validate_target_id(&query.target_id)?;
    validate_expected_revision(query.expected_revision)?;

    let key = DraftKey::scratch(query.target_id);
    let expected_revision = query.expected_revision;
    let actor_link_id = Some(session.session.link_id);
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let board_attachments = Arc::clone(&context.board_attachments);
    let outcome = run_storage(&context.store, move |store| {
        let cleared = store
            .clear_draft(&key, expected_revision, actor_link_id)
            .map_err(ApiError::from_store)?;
        Ok(match cleared {
            ClearServerDraftOutcome::Cleared(_) => DeleteRouteOutcome::Cleared,
            ClearServerDraftOutcome::AlreadyEmpty(_) => DeleteRouteOutcome::AlreadyEmpty,
            ClearServerDraftOutcome::Conflict(current) => DeleteRouteOutcome::Conflict(Box::new(
                conflict_response(current, &manager_attachments, &board_attachments),
            )),
        })
    })
    .await?;

    match outcome {
        DeleteRouteOutcome::Cleared => {
            context.bus.push(ChangeSignal::scoped(
                DraftScopeKind::ScratchChat.change_topic(),
                ChangeScope::Scratch,
            ));
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        DeleteRouteOutcome::AlreadyEmpty => Ok(StatusCode::NO_CONTENT.into_response()),
        DeleteRouteOutcome::Conflict(conflict) => {
            Ok((StatusCode::CONFLICT, Json(*conflict)).into_response())
        }
    }
}

pub async fn get_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Query(query): Query<DraftQuery>,
) -> Result<Json<GetServerDraftResponse>, ApiError> {
    let scope_kind = parse_scope_kind(query.scope_kind)?;
    let pid = ProjectId::new(project_id);
    session.require_project(read_permission_for_scope(scope_kind), &pid)?;
    validate_target_id(&query.target_id)?;

    let key = DraftKey::new(pid.clone(), scope_kind, query.target_id);
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let board_attachments = Arc::clone(&context.board_attachments);
    let state = run_storage(&context.store, move |store| {
        if store
            .get_project(&pid)
            .map_err(ApiError::from_store)?
            .is_none()
        {
            return Err(ApiError::not_found(
                "project_not_found",
                "Project not found.",
            ));
        }
        let stored = store.get_draft_state(&key).map_err(ApiError::from_store)?;
        Ok(GetServerDraftResponse {
            draft: stored
                .draft
                .map(|entry| draft_to_dto(entry, &manager_attachments, &board_attachments)),
            revision: stored.revision,
        })
    })
    .await?;

    Ok(Json(state))
}

pub async fn put_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<PutServerDraftRequest>,
) -> Result<Response, ApiError> {
    let scope_kind = parse_scope_kind(payload.scope_kind)?;
    let pid = ProjectId::new(project_id);
    session.require_project(write_permission_for_scope(scope_kind), &pid)?;
    validate_target_id(&payload.target_id)?;
    validate_expected_revision(payload.expected_revision)?;
    let upsert = validate_and_convert_payload(
        payload.body,
        payload.title,
        payload.attachment_ids,
        payload.quotes,
    )?;

    let key = DraftKey::new(pid.clone(), scope_kind, payload.target_id);
    let expected_revision = payload.expected_revision;
    let actor_link_id = Some(session.session.link_id);
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let board_attachments = Arc::clone(&context.board_attachments);
    let outcome = run_storage(&context.store, move |store| {
        let outcome = store
            .upsert_draft(&key, &upsert, expected_revision, actor_link_id)
            .map_err(ApiError::from_store)?;
        Ok(match outcome {
            UpsertServerDraftOutcome::Saved(state) => {
                PutRouteOutcome::Saved(PutServerDraftResponse {
                    draft: state
                        .draft
                        .map(|entry| draft_to_dto(entry, &manager_attachments, &board_attachments)),
                    revision: state.revision,
                })
            }
            UpsertServerDraftOutcome::Conflict(current) => PutRouteOutcome::Conflict(
                conflict_response(current, &manager_attachments, &board_attachments),
            ),
        })
    })
    .await?;

    match outcome {
        PutRouteOutcome::Saved(response) => Ok(Json(response).into_response()),
        PutRouteOutcome::Conflict(conflict) => {
            Ok((StatusCode::CONFLICT, Json(conflict)).into_response())
        }
    }
}

enum PutRouteOutcome {
    Saved(PutServerDraftResponse),
    Conflict(ServerDraftConflictResponse),
}

pub async fn delete_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Query(query): Query<DraftQuery>,
) -> Result<Response, ApiError> {
    let scope_kind = parse_scope_kind(query.scope_kind)?;
    let pid = ProjectId::new(project_id);
    session.require_project(write_permission_for_scope(scope_kind), &pid)?;
    validate_target_id(&query.target_id)?;
    validate_expected_revision(query.expected_revision)?;

    let key = DraftKey::new(pid.clone(), scope_kind, query.target_id);
    let expected_revision = query.expected_revision;
    let actor_link_id = Some(session.session.link_id);
    let pid_for_check = pid.clone();
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let board_attachments = Arc::clone(&context.board_attachments);
    let outcome = run_storage(&context.store, move |store| {
        if store
            .get_project(&pid_for_check)
            .map_err(ApiError::from_store)?
            .is_none()
        {
            return Err(ApiError::not_found(
                "project_not_found",
                "Project not found.",
            ));
        }
        let cleared = store
            .clear_draft(&key, expected_revision, actor_link_id)
            .map_err(ApiError::from_store)?;
        Ok(match cleared {
            ClearServerDraftOutcome::Cleared(_) => DeleteRouteOutcome::Cleared,
            ClearServerDraftOutcome::AlreadyEmpty(_) => DeleteRouteOutcome::AlreadyEmpty,
            ClearServerDraftOutcome::Conflict(current) => DeleteRouteOutcome::Conflict(Box::new(
                conflict_response(current, &manager_attachments, &board_attachments),
            )),
        })
    })
    .await?;

    match outcome {
        DeleteRouteOutcome::Cleared => {
            context
                .bus
                .push(ChangeSignal::for_project(scope_kind.change_topic(), pid));
            Ok(StatusCode::NO_CONTENT.into_response())
        }
        DeleteRouteOutcome::AlreadyEmpty => Ok(StatusCode::NO_CONTENT.into_response()),
        DeleteRouteOutcome::Conflict(conflict) => {
            Ok((StatusCode::CONFLICT, Json(*conflict)).into_response())
        }
    }
}

enum DeleteRouteOutcome {
    Cleared,
    AlreadyEmpty,
    Conflict(Box<ServerDraftConflictResponse>),
}

fn conflict_response(
    state: ServerDraftState,
    manager_attachments: &ManagerAttachmentStore,
    board_attachments: &BoardAttachmentStore,
) -> ServerDraftConflictResponse {
    ServerDraftConflictResponse {
        code: String::from("draft_revision_conflict"),
        message: String::from("Draft revision does not match current server state."),
        draft: state
            .draft
            .map(|entry| draft_to_dto(entry, manager_attachments, board_attachments)),
        revision: state.revision,
    }
}

const fn read_permission_for_scope(scope_kind: DraftScopeKind) -> Permission {
    match scope_kind {
        DraftScopeKind::ManagerChat => Permission::ProjectManagerRead,
        DraftScopeKind::CodingChat => Permission::ProjectVmRead,
        DraftScopeKind::ScratchChat => Permission::HostScratchUse,
        DraftScopeKind::BoardTask | DraftScopeKind::BoardComment => Permission::ProjectBoardRead,
    }
}

const fn write_permission_for_scope(scope_kind: DraftScopeKind) -> Permission {
    match scope_kind {
        DraftScopeKind::ManagerChat => Permission::ProjectManagerWrite,
        DraftScopeKind::CodingChat => Permission::ProjectVmUse,
        DraftScopeKind::ScratchChat => Permission::HostScratchUse,
        DraftScopeKind::BoardTask | DraftScopeKind::BoardComment => Permission::ProjectBoardWrite,
    }
}

fn parse_scope_kind(wire: DraftScopeKindWire) -> Result<DraftScopeKind, ApiError> {
    match wire {
        DraftScopeKindWire::ManagerChat => Ok(DraftScopeKind::ManagerChat),
        DraftScopeKindWire::CodingChat => Ok(DraftScopeKind::CodingChat),
        DraftScopeKindWire::BoardTask => Ok(DraftScopeKind::BoardTask),
        DraftScopeKindWire::BoardComment => Ok(DraftScopeKind::BoardComment),
        DraftScopeKindWire::ScratchChat | DraftScopeKindWire::Unknown => Err(
            ApiError::bad_request("invalid_scope_kind", "Invalid draft scope kind."),
        ),
    }
}

const fn scope_kind_to_wire(scope_kind: DraftScopeKind) -> DraftScopeKindWire {
    match scope_kind {
        DraftScopeKind::ManagerChat => DraftScopeKindWire::ManagerChat,
        DraftScopeKind::CodingChat => DraftScopeKindWire::CodingChat,
        DraftScopeKind::ScratchChat => DraftScopeKindWire::ScratchChat,
        DraftScopeKind::BoardTask => DraftScopeKindWire::BoardTask,
        DraftScopeKind::BoardComment => DraftScopeKindWire::BoardComment,
    }
}

fn validate_target_id(target_id: &str) -> Result<(), ApiError> {
    if is_valid_draft_target_id(target_id) {
        Ok(())
    } else {
        Err(ApiError::bad_request(
            "invalid_target_id",
            "Invalid draft target identifier.",
        ))
    }
}

fn validate_expected_revision(expected_revision: Option<i64>) -> Result<(), ApiError> {
    if expected_revision.is_some_and(|rev| rev < 0) {
        Err(ApiError::bad_request(
            "invalid_expected_revision",
            "Expected revision must be non-negative.",
        ))
    } else {
        Ok(())
    }
}

fn validate_and_convert_payload(
    body: String,
    title: Option<String>,
    attachment_ids: Vec<String>,
    quotes: Vec<ServerDraftQuoteDto>,
) -> Result<UpsertServerDraft, ApiError> {
    if body.len() > MAX_DRAFT_BODY_BYTES {
        return Err(ApiError::bad_request(
            "draft_body_too_large",
            "Draft body exceeds maximum allowed size.",
        ));
    }
    if title
        .as_deref()
        .is_some_and(|value| value.len() > MAX_DRAFT_TITLE_BYTES)
    {
        return Err(ApiError::bad_request(
            "draft_title_too_large",
            "Draft title exceeds maximum allowed size.",
        ));
    }
    if attachment_ids.len() > MAX_DRAFT_ATTACHMENTS {
        return Err(ApiError::bad_request(
            "too_many_draft_attachments",
            "Too many staged attachments in draft.",
        ));
    }
    for attachment_id in &attachment_ids {
        let trimmed = attachment_id.trim();
        if trimmed.is_empty() {
            return Err(ApiError::bad_request(
                "invalid_attachment_id",
                "Draft attachment identifier cannot be empty.",
            ));
        }
        if trimmed.len() > MAX_DRAFT_ATTACHMENT_ID_BYTES {
            return Err(ApiError::bad_request(
                "draft_attachment_id_too_large",
                "Draft attachment identifier exceeds maximum allowed length.",
            ));
        }
    }
    if quotes.len() > MAX_DRAFT_QUOTES {
        return Err(ApiError::bad_request(
            "too_many_draft_quotes",
            "Too many quotes in draft.",
        ));
    }
    let mut converted_quotes = Vec::with_capacity(quotes.len());
    for quote in quotes {
        let trimmed_id = quote.quote_id.trim();
        if trimmed_id.is_empty() || quote.text.is_empty() {
            return Err(ApiError::bad_request(
                "invalid_draft_quote",
                "Draft quote identifier and text cannot be empty.",
            ));
        }
        if trimmed_id.len() > MAX_DRAFT_QUOTE_ID_BYTES
            || quote.label.len() > MAX_DRAFT_QUOTE_LABEL_BYTES
            || quote.text.len() > MAX_DRAFT_QUOTE_TEXT_BYTES
        {
            return Err(ApiError::bad_request(
                "draft_quote_too_large",
                "Draft quote exceeds maximum allowed size.",
            ));
        }
        converted_quotes.push(ServerDraftQuote {
            quote_id: trimmed_id.to_owned(),
            label: quote.label,
            text: quote.text,
        });
    }
    Ok(UpsertServerDraft {
        body,
        title,
        attachment_ids,
        quotes: converted_quotes,
    })
}

fn draft_to_dto(
    draft: ServerDraft,
    manager_attachments: &ManagerAttachmentStore,
    board_attachments: &BoardAttachmentStore,
) -> ServerDraftDto {
    let attachments = resolve_draft_attachments(
        draft.key.scope_kind,
        draft.key.project_id.as_ref(),
        &draft.attachment_ids,
        manager_attachments,
        board_attachments,
    );
    ServerDraftDto {
        project_id: draft.key.project_id.map(ProjectId::into_inner),
        scope_kind: scope_kind_to_wire(draft.key.scope_kind),
        target_id: draft.key.target_id,
        body: draft.body,
        title: draft.title,
        attachment_ids: draft.attachment_ids,
        attachments,
        quotes: draft
            .quotes
            .into_iter()
            .map(|quote| ServerDraftQuoteDto {
                quote_id: quote.quote_id,
                label: quote.label,
                text: quote.text,
            })
            .collect(),
        revision: draft.revision,
        updated_at: draft.updated_at,
        updated_by_link_id: draft.updated_by_link_id.map(AccessLinkId::as_i64),
    }
}

fn resolve_draft_attachments(
    scope_kind: DraftScopeKind,
    project_id: Option<&ProjectId>,
    attachment_ids: &[String],
    manager_attachments: &ManagerAttachmentStore,
    board_attachments: &BoardAttachmentStore,
) -> Vec<ManagerAttachmentUploadResponse> {
    let mut resolved = Vec::new();
    for attachment_id in attachment_ids {
        let inspected = match (scope_kind, project_id) {
            (DraftScopeKind::ManagerChat, Some(pid)) => manager_attachments.inspect_pending(
                StagedAttachmentSurface::Manager,
                pid,
                attachment_id,
            ),
            (DraftScopeKind::CodingChat, Some(pid)) => manager_attachments.inspect_pending(
                StagedAttachmentSurface::Sessions,
                pid,
                attachment_id,
            ),
            (DraftScopeKind::ScratchChat, None) => manager_attachments.inspect_pending_for_owner(
                StagedAttachmentSurface::Scratch,
                StagedAttachmentOwner::Scratch,
                attachment_id,
            ),
            (DraftScopeKind::BoardComment, Some(pid)) => {
                board_attachments.inspect_pending(pid, attachment_id)
            }
            _ => None,
        };
        if let Some(staged) = inspected {
            resolved.push(ManagerAttachmentUploadResponse {
                id: staged.id,
                name: staged.name,
                size_bytes: staged.size_bytes,
            });
        }
    }
    resolved
}

async fn run_storage<T, F>(store: &Arc<SqliteStore>, work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&SqliteStore) -> Result<T, ApiError> + Send + 'static,
{
    let store = Arc::clone(store);
    task::spawn_blocking(move || work(&store))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
}

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fs;
    use std::net::SocketAddr;
    use std::sync::Arc;
    use std::time::Duration;

    use axum::http::StatusCode;
    use beamshift_contracts::{
        ChangeTopic as WireTopic, CreateManagerConversationRequest,
        CreateManagerConversationResponse, CreateTaskCommentRequest, CreateTaskRequest,
        DraftScopeKindWire, GetServerDraftResponse, HarnessId, MessageDeliveryMode,
        PutServerDraftRequest, PutServerDraftResponse, SendManagerMessageRequest,
        SendManagerMessageResponse, ServerDraftConflictResponse, ServerDraftQuoteDto,
        ServerMessage, TaskCommentRecord, TaskRecord,
    };
    use beamshift_core::access::{
        AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec, LedgerEventType, Permission,
        PermissionScope, RoleId, SEEDED_OWNER_ROLE_NAME,
    };
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::server_draft::MAX_DRAFT_ATTACHMENT_ID_BYTES;
    use futures_util::StreamExt;
    use serde::Serialize;
    use serde::de::DeserializeOwned;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;
    use tokio::time::timeout;
    use tokio_tungstenite::tungstenite::Message as WsMessage;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::http::HeaderValue;
    use tokio_util::sync::CancellationToken;

    use crate::api::tests::StopVmRouteFixture;
    use crate::change_bridge;
    use crate::routes::build_router;

    struct TestHttpResponse {
        status: StatusCode,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl TestHttpResponse {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }

        fn json<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
            serde_json::from_str(&self.body)
        }
    }

    struct DraftsApiTestServer {
        fixture: StopVmRouteFixture,
        addr: SocketAddr,
        shutdown: CancellationToken,
        server_task: JoinHandle<()>,
        change_bridge_task: JoinHandle<()>,
    }

    impl DraftsApiTestServer {
        async fn start(prefix: &str) -> Result<Self, Box<dyn Error>> {
            let (fixture, tabs_changed) = StopVmRouteFixture::new(prefix).await?;
            let shutdown = CancellationToken::new();

            let committed = fixture.context.store.change_log().consumer();
            let voice_changes = fixture.context.voice.subscribe_model_install_changes();
            let store_for_bridge = Arc::clone(&fixture.context.store);
            let sockets_for_bridge = Arc::clone(&fixture.context.session_sockets);
            let bus_for_bridge = Arc::clone(&fixture.context.bus);
            let bridge_shutdown = shutdown.clone();
            let change_bridge_task = tokio::spawn(async move {
                change_bridge::run(
                    store_for_bridge,
                    committed,
                    tabs_changed,
                    voice_changes,
                    sockets_for_bridge,
                    &bus_for_bridge,
                    bridge_shutdown,
                )
                .await;
            });

            let app = build_router(Arc::clone(&fixture.context));
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let app_shutdown = shutdown.clone();
            let server_task = tokio::spawn(async move {
                let result = axum::serve(listener, app)
                    .with_graceful_shutdown(async move { app_shutdown.cancelled().await })
                    .await;
                assert!(result.is_ok());
            });

            Ok(Self {
                fixture,
                addr,
                shutdown,
                server_task,
                change_bridge_task,
            })
        }

        fn owner_role_id(&self) -> Result<RoleId, Box<dyn Error>> {
            let owner = self
                .fixture
                .context
                .store
                .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
                .ok_or("missing owner role")?;
            Ok(owner.id)
        }

        fn seed_catalog_model(&self) -> Result<(), Box<dyn Error>> {
            let pi = HarnessId::parse("pi")?;
            let seeded = self
                .fixture
                .context
                .store
                .replace_harness_models_if_allowed(
                    &pi,
                    CatalogWriteGate::Unconditional,
                    &[CatalogModel {
                        harness: pi.clone(),
                        id: String::from("pi-default"),
                        name: String::from("Pi Default"),
                        provider: None,
                        context: None,
                        default_effort: ReasoningEffort::Medium,
                        supported_efforts: vec![ReasoningEffort::Medium],
                    }],
                )?;
            assert!(seeded);
            Ok(())
        }

        fn create_project(&self, id: &str) -> Result<ProjectId, Box<dyn Error>> {
            let root = self.fixture.dir.path.join(id);
            fs::create_dir_all(&root)?;
            let pid = ProjectId::new(id);
            let created = self.fixture.context.store.create_project(&NewProject {
                id: pid.clone(),
                name: format!("Project {id}"),
                root_path: root.to_string_lossy().into_owned(),
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
            })?;
            assert_eq!(created.id, pid);
            Ok(pid)
        }

        fn grant(
            &self,
            role_id: RoleId,
            permission: Permission,
            scope: PermissionScope,
        ) -> Result<(), Box<dyn Error>> {
            let entry =
                self.fixture
                    .context
                    .store
                    .append_permission_event(&AppendPermissionEventSpec {
                        role_id,
                        scope,
                        permission,
                        event_type: LedgerEventType::Granted,
                        actor_link_id: None,
                    })?;
            assert_eq!(entry.role_id, role_id);
            Ok(())
        }

        async fn redeem_role_cookie(&self, role_id: RoleId) -> Result<String, Box<dyn Error>> {
            let (_, secret) =
                self.fixture
                    .context
                    .store
                    .create_access_link(&CreateAccessLinkSpec {
                        role_id,
                        label: Some(String::from("drafts-test")),
                        single_use: true,
                        ttl_secs: Some(600),
                        created_by_link_id: None,
                    })?;
            let path = format!("/auth/redeem?token={}", secret.expose_secret());
            let resp = http_request(self.addr, "GET", &path, None, None).await?;
            assert_eq!(resp.status, StatusCode::SEE_OTHER);
            let set_cookie = resp
                .header("set-cookie")
                .ok_or("missing Set-Cookie header")?;
            Ok(set_cookie
                .split(';')
                .next()
                .ok_or("empty Set-Cookie")?
                .to_owned())
        }

        async fn req(
            &self,
            method: &str,
            path: &str,
            cookie: Option<&str>,
        ) -> Result<TestHttpResponse, Box<dyn Error>> {
            http_request(self.addr, method, path, cookie, None).await
        }

        async fn req_json<T: Serialize>(
            &self,
            method: &str,
            path: &str,
            cookie: Option<&str>,
            payload: &T,
        ) -> Result<TestHttpResponse, Box<dyn Error>> {
            let body = serde_json::to_string(payload)?;
            http_request(self.addr, method, path, cookie, Some(&body)).await
        }

        async fn connect_ws(
            &self,
            cookie: &str,
        ) -> Result<
            tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
            Box<dyn Error>,
        > {
            let mut request = format!("ws://{}/ws", self.addr).into_client_request()?;
            let prev = request
                .headers_mut()
                .insert("Cookie", HeaderValue::from_str(cookie)?);
            assert!(prev.is_none());
            let (mut ws, _) = tokio_tungstenite::connect_async(request).await?;
            let hello = recv_ws_message(&mut ws).await?;
            assert!(matches!(hello, ServerMessage::Hello { .. }));
            Ok(ws)
        }

        async fn finish(self) -> Result<(), Box<dyn Error>> {
            self.shutdown.cancel();
            self.server_task.await?;
            self.change_bridge_task.await?;
            self.fixture.shutdown_context().await;
            Ok(())
        }
    }

    async fn recv_ws_message(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    ) -> Result<ServerMessage, Box<dyn Error>> {
        timeout(Duration::from_secs(3), async {
            while let Some(frame) = ws.next().await {
                if let WsMessage::Text(text) = frame? {
                    return Ok(serde_json::from_str::<ServerMessage>(text.as_str())?);
                }
            }
            Err("WebSocket closed early".into())
        })
        .await?
    }

    async fn recv_non_access_ws_message(
        ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    ) -> Result<ServerMessage, Box<dyn Error>> {
        loop {
            let msg = recv_ws_message(ws).await?;
            if !matches!(
                msg,
                ServerMessage::Changed {
                    topic: WireTopic::Access,
                }
            ) {
                return Ok(msg);
            }
        }
    }

    async fn http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        body: Option<&str>,
    ) -> Result<TestHttpResponse, Box<dyn Error>> {
        let mut stream = TcpStream::connect(addr).await?;
        let payload = body.unwrap_or("");
        let cookie_header = cookie
            .map(|value| format!("Cookie: {value}\r\n"))
            .unwrap_or_default();
        let content_type = if body.is_some() {
            "Content-Type: application/json\r\n"
        } else {
            ""
        };
        let raw_request = format!(
            "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{cookie_header}{content_type}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        stream.write_all(raw_request.as_bytes()).await?;
        stream.flush().await?;

        let mut raw = Vec::new();
        let bytes = stream.read_to_end(&mut raw).await?;
        assert!(bytes > 0);
        let text = String::from_utf8(raw)?;
        let (head, body_part) = text
            .split_once("\r\n\r\n")
            .ok_or("malformed HTTP response")?;
        let mut lines = head.split("\r\n");
        let status_line = lines.next().ok_or("missing status line")?;
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .ok_or("missing status code")?
            .parse()?;
        let mut headers = Vec::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_owned(), value.trim().to_owned()));
            }
        }
        Ok(TestHttpResponse {
            status: StatusCode::from_u16(code)?,
            headers,
            body: body_part.to_owned(),
        })
    }

    fn draft_query_path(pid: &ProjectId, scope: &str, target_id: &str) -> String {
        format!(
            "/api/projects/{}/drafts?scope_kind={scope}&target_id={target_id}",
            pid.as_str()
        )
    }

    fn draft_put_payload(
        scope_kind: DraftScopeKindWire,
        target_id: &str,
        body: &str,
        title: Option<&str>,
    ) -> PutServerDraftRequest {
        PutServerDraftRequest {
            scope_kind,
            target_id: target_id.to_owned(),
            body: body.to_owned(),
            title: title.map(str::to_owned),
            attachment_ids: Vec::new(),
            quotes: Vec::new(),
            expected_revision: None,
        }
    }

    async fn put_draft_expect(
        server: &DraftsApiTestServer,
        pid: &ProjectId,
        cookie: &str,
        payload: &PutServerDraftRequest,
        expected_status: StatusCode,
    ) -> Result<TestHttpResponse, Box<dyn Error>> {
        let resp = server
            .req_json(
                "PUT",
                &format!("/api/projects/{}/drafts", pid.as_str()),
                Some(cookie),
                payload,
            )
            .await?;
        assert_eq!(resp.status, expected_status);
        Ok(resp)
    }

    async fn get_draft_dto(
        server: &DraftsApiTestServer,
        pid: &ProjectId,
        cookie: &str,
        scope: &str,
        target_id: &str,
    ) -> Result<GetServerDraftResponse, Box<dyn Error>> {
        let resp = server
            .req(
                "GET",
                &draft_query_path(pid, scope, target_id),
                Some(cookie),
            )
            .await?;
        assert_eq!(resp.status, StatusCode::OK);
        assert_eq!(resp.header("cache-control"), Some("no-store"));
        Ok(resp.json()?)
    }

    #[tokio::test]
    async fn drafts_crud_validates_inputs_and_enforces_optimistic_conflicts()
    -> Result<(), Box<dyn Error>> {
        let server = DraftsApiTestServer::start("bs-drafts-crud").await?;
        let pid = server.create_project("proj-crud")?;
        let owner_cookie = server.redeem_role_cookie(server.owner_role_id()?).await?;
        let mut ws = server.connect_ws(&owner_cookie).await?;

        let empty_resp = get_draft_dto(&server, &pid, &owner_cookie, "manager_chat", "new").await?;
        assert_eq!(empty_resp.draft, None);
        assert_eq!(empty_resp.revision, None);

        let bad_target = server
            .req(
                "GET",
                &draft_query_path(&pid, "manager_chat", "bad/path"),
                Some(&owner_cookie),
            )
            .await?;
        assert_eq!(bad_target.status, StatusCode::BAD_REQUEST);

        let too_long_att = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &PutServerDraftRequest {
                attachment_ids: vec!["x".repeat(MAX_DRAFT_ATTACHMENT_ID_BYTES + 1)],
                expected_revision: Some(0),
                ..draft_put_payload(DraftScopeKindWire::ManagerChat, "new", "ok", None)
            },
            StatusCode::BAD_REQUEST,
        )
        .await?;
        assert_eq!(too_long_att.status, StatusCode::BAD_REQUEST);

        let first_resp = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &PutServerDraftRequest {
                attachment_ids: vec![String::from("att-1")],
                quotes: vec![ServerDraftQuoteDto {
                    quote_id: String::from("q0"),
                    label: String::from("Excerpt"),
                    text: String::from("quoted text"),
                }],
                expected_revision: Some(0),
                ..draft_put_payload(DraftScopeKindWire::ManagerChat, "new", "draft body", None)
            },
            StatusCode::OK,
        )
        .await?
        .json::<PutServerDraftResponse>()?;
        assert_eq!(first_resp.revision, Some(1));
        let first_dto = first_resp.draft.ok_or("expected saved draft")?;
        assert_eq!(first_dto.revision, 1);
        assert_eq!(first_dto.body, "draft body");
        assert_eq!(
            recv_non_access_ws_message(&mut ws).await?,
            ServerMessage::Changed {
                topic: WireTopic::ManagerDrafts
            }
        );

        let conflict = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &PutServerDraftRequest {
                expected_revision: Some(0),
                ..draft_put_payload(DraftScopeKindWire::ManagerChat, "new", "stale", None)
            },
            StatusCode::CONFLICT,
        )
        .await?
        .json::<ServerDraftConflictResponse>()?;
        assert_eq!(conflict.revision, Some(1));
        assert_eq!(conflict.draft, Some(first_dto.clone()));

        let saved_resp = get_draft_dto(&server, &pid, &owner_cookie, "manager_chat", "new").await?;
        assert_eq!(saved_resp.draft, Some(first_dto));
        assert_eq!(saved_resp.revision, Some(1));
        server.finish().await
    }

    #[tokio::test]
    async fn drafts_tombstone_keeps_revisions_monotonic_and_blocks_resurrection()
    -> Result<(), Box<dyn Error>> {
        let server = DraftsApiTestServer::start("bs-drafts-tombstone").await?;
        let pid = server.create_project("proj-tombstone")?;
        let owner_cookie = server.redeem_role_cookie(server.owner_role_id()?).await?;
        let mut ws = server.connect_ws(&owner_cookie).await?;
        let new_path = draft_query_path(&pid, "manager_chat", "new");

        let saved = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &PutServerDraftRequest {
                expected_revision: Some(0),
                ..draft_put_payload(DraftScopeKindWire::ManagerChat, "new", "first life", None)
            },
            StatusCode::OK,
        )
        .await?
        .json::<PutServerDraftResponse>()?;
        assert_eq!(saved.revision, Some(1));
        assert_eq!(
            recv_non_access_ws_message(&mut ws).await?,
            ServerMessage::Changed {
                topic: WireTopic::ManagerDrafts
            }
        );

        let del_resp = server
            .req(
                "DELETE",
                &format!("{new_path}&expected_revision=1"),
                Some(&owner_cookie),
            )
            .await?;
        assert_eq!(del_resp.status, StatusCode::NO_CONTENT);
        assert_eq!(
            recv_non_access_ws_message(&mut ws).await?,
            ServerMessage::Changed {
                topic: WireTopic::ManagerDrafts
            }
        );

        let after_resp = get_draft_dto(&server, &pid, &owner_cookie, "manager_chat", "new").await?;
        assert_eq!(after_resp.draft, None);
        assert_eq!(after_resp.revision, Some(2));

        let late_conflict = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &PutServerDraftRequest {
                expected_revision: Some(1),
                ..draft_put_payload(
                    DraftScopeKindWire::ManagerChat,
                    "new",
                    "late stale put",
                    None,
                )
            },
            StatusCode::CONFLICT,
        )
        .await?
        .json::<ServerDraftConflictResponse>()?;
        assert_eq!(late_conflict.draft, None);
        assert_eq!(late_conflict.revision, Some(2));

        let recreated_resp = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &PutServerDraftRequest {
                expected_revision: Some(2),
                ..draft_put_payload(DraftScopeKindWire::ManagerChat, "new", "second life", None)
            },
            StatusCode::OK,
        )
        .await?
        .json::<PutServerDraftResponse>()?;
        assert_eq!(recreated_resp.revision, Some(3));
        assert_eq!(recreated_resp.draft.map(|d| d.revision), Some(3));
        server.finish().await
    }

    fn coding_send_req(
        conv_id: i64,
        content: &str,
        draft_target_id: &str,
        draft_revision: i64,
    ) -> SendManagerMessageRequest {
        SendManagerMessageRequest {
            conversation_id: Some(conv_id),
            content: content.to_owned(),
            attachment_ids: Vec::new(),
            harness: None,
            model: None,
            reasoning_effort: None,
            delivery_mode: MessageDeliveryMode::Queue,
            draft_target_id: Some(draft_target_id.to_owned()),
            draft_revision: Some(draft_revision),
        }
    }

    async fn send_coding_message(
        server: &DraftsApiTestServer,
        send_path: &str,
        cookie: &str,
        request: &SendManagerMessageRequest,
    ) -> Result<SendManagerMessageResponse, Box<dyn Error>> {
        let sent = server
            .req_json("POST", send_path, Some(cookie), request)
            .await?;
        assert_eq!(sent.status, StatusCode::CREATED);
        Ok(sent.json()?)
    }

    #[tokio::test]
    async fn sending_first_coding_session_clears_new_draft_and_preserves_next_typed_draft()
    -> Result<(), Box<dyn Error>> {
        let server = DraftsApiTestServer::start("bs-drafts-send-coding").await?;
        server.seed_catalog_model()?;
        let pid = server.create_project("proj-coding-send")?;
        let owner_cookie = server.redeem_role_cookie(server.owner_role_id()?).await?;

        let create_conv = server
            .req_json(
                "POST",
                &format!("/api/projects/{}/sessions/conversations", pid.as_str()),
                Some(&owner_cookie),
                &CreateManagerConversationRequest {
                    harness: None,
                    model: None,
                    reasoning_effort: None,
                    worktree_id: None,
                    branch: None,
                    create_worktree: false,
                },
            )
            .await?;
        assert_eq!(create_conv.status, StatusCode::CREATED);
        let conv_id = create_conv
            .json::<CreateManagerConversationResponse>()?
            .conversation
            .id;
        let send_path = format!(
            "/api/projects/{}/sessions/conversations/{conv_id}/messages",
            pid.as_str()
        );

        let put_new = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &PutServerDraftRequest {
                expected_revision: Some(0),
                ..draft_put_payload(DraftScopeKindWire::CodingChat, "new", "first prompt", None)
            },
            StatusCode::OK,
        )
        .await?;
        assert_eq!(put_new.json::<PutServerDraftResponse>()?.revision, Some(1));

        let send_first = send_coding_message(
            &server,
            &send_path,
            &owner_cookie,
            &coding_send_req(conv_id, "first prompt", "new", 1),
        )
        .await?;
        assert_eq!(send_first.cleared_draft_revision, Some(2));

        let after_first = get_draft_dto(&server, &pid, &owner_cookie, "coding_chat", "new").await?;
        assert_eq!(after_first.draft, None);
        assert_eq!(after_first.revision, Some(2));

        let conv_target = conv_id.to_string();
        let put_msg1 = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &PutServerDraftRequest {
                expected_revision: Some(0),
                ..draft_put_payload(DraftScopeKindWire::CodingChat, &conv_target, "msg 1", None)
            },
            StatusCode::OK,
        )
        .await?;
        assert_eq!(put_msg1.status, StatusCode::OK);
        let put_next = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &PutServerDraftRequest {
                expected_revision: Some(1),
                ..draft_put_payload(
                    DraftScopeKindWire::CodingChat,
                    &conv_target,
                    "next message already typed",
                    None,
                )
            },
            StatusCode::OK,
        )
        .await?;
        assert_eq!(put_next.status, StatusCode::OK);

        let send_msg1 = send_coding_message(
            &server,
            &send_path,
            &owner_cookie,
            &coding_send_req(conv_id, "msg 1", &conv_target, 1),
        )
        .await?;
        assert_eq!(send_msg1.cleared_draft_revision, None);

        let preserved =
            get_draft_dto(&server, &pid, &owner_cookie, "coding_chat", &conv_target).await?;
        assert_eq!(
            preserved.draft.map(|d| d.body),
            Some(String::from("next message already typed"))
        );
        assert_eq!(preserved.revision, Some(2));
        server.finish().await
    }

    async fn create_test_task(
        server: &DraftsApiTestServer,
        pid: &ProjectId,
        cookie: &str,
        title: &str,
    ) -> Result<TaskRecord, Box<dyn Error>> {
        let resp = server
            .req_json(
                "POST",
                &format!("/api/projects/{}/tasks", pid.as_str()),
                Some(cookie),
                &CreateTaskRequest {
                    parent_task_id: None,
                    milestone_id: None,
                    title: title.to_owned(),
                    description: String::new(),
                    status: None,
                    track: None,
                    task_type: None,
                },
            )
            .await?;
        assert_eq!(resp.status, StatusCode::CREATED);
        Ok(resp.json()?)
    }

    async fn create_test_comment(
        server: &DraftsApiTestServer,
        task_id: i64,
        cookie: &str,
        body: &str,
    ) -> Result<TaskCommentRecord, Box<dyn Error>> {
        let resp = server
            .req_json(
                "POST",
                &format!("/api/tasks/{task_id}/comments"),
                Some(cookie),
                &CreateTaskCommentRequest {
                    parent_comment_id: None,
                    body: Some(body.to_owned()),
                    attachment_ids: Vec::new(),
                    draft_revision: None,
                },
            )
            .await?;
        assert_eq!(resp.status, StatusCode::CREATED);
        Ok(resp.json()?)
    }

    #[tokio::test]
    async fn deleting_board_task_and_comment_cleans_up_associated_server_drafts()
    -> Result<(), Box<dyn Error>> {
        let server = DraftsApiTestServer::start("bs-drafts-board-delete").await?;
        let pid = server.create_project("proj-board-del")?;
        let owner_cookie = server.redeem_role_cookie(server.owner_role_id()?).await?;

        let task = create_test_task(&server, &pid, &owner_cookie, "Task with drafts").await?;
        let root_comment =
            create_test_comment(&server, task.id, &owner_cookie, "Root comment").await?;
        let reply_target = format!("task:{}:reply:{}", task.id, root_comment.id);
        let saved_reply = put_draft_expect(
            &server,
            &pid,
            &owner_cookie,
            &draft_put_payload(
                DraftScopeKindWire::BoardComment,
                &reply_target,
                "Reply",
                None,
            ),
            StatusCode::OK,
        )
        .await?;
        assert_eq!(saved_reply.status, StatusCode::OK);
        let del_comment = server
            .req(
                "DELETE",
                &format!("/api/task-comments/{}", root_comment.id),
                Some(&owner_cookie),
            )
            .await?;
        assert_eq!(del_comment.status, StatusCode::NO_CONTENT);
        let fetched_reply =
            get_draft_dto(&server, &pid, &owner_cookie, "board_comment", &reply_target).await?;
        assert_eq!(fetched_reply.draft, None);

        let task_drafts = [
            (
                DraftScopeKindWire::BoardTask,
                "board_task",
                format!("task:{}:title", task.id),
            ),
            (
                DraftScopeKindWire::BoardTask,
                "board_task",
                format!("task:{}:description", task.id),
            ),
            (
                DraftScopeKindWire::BoardComment,
                "board_comment",
                format!("task:{}", task.id),
            ),
            (
                DraftScopeKindWire::BoardComment,
                "board_comment",
                format!("task:{}:reply:99", task.id),
            ),
        ];
        for (scope, _, target_id) in &task_drafts {
            let saved = put_draft_expect(
                &server,
                &pid,
                &owner_cookie,
                &draft_put_payload(*scope, target_id, "draft text", None),
                StatusCode::OK,
            )
            .await?;
            assert_eq!(saved.status, StatusCode::OK);
        }

        let delete_task = server
            .req(
                "DELETE",
                &format!("/api/tasks/{}", task.id),
                Some(&owner_cookie),
            )
            .await?;
        assert_eq!(delete_task.status, StatusCode::NO_CONTENT);

        for (_, scope_str, target_id) in &task_drafts {
            let fetched = get_draft_dto(&server, &pid, &owner_cookie, scope_str, target_id).await?;
            assert_eq!(fetched.draft, None);
            assert_eq!(fetched.revision, None);
        }
        server.finish().await
    }

    async fn assert_draft_read_write_rbac(
        server: &DraftsApiTestServer,
        p1: &ProjectId,
        p2: &ProjectId,
    ) -> Result<(), Box<dyn Error>> {
        let mgr_reader = server.fixture.context.store.create_role("Manager Reader")?;
        server.grant(
            mgr_reader.id,
            Permission::ProjectManagerRead,
            PermissionScope::Project(p1.clone()),
        )?;
        let mgr_cookie = server.redeem_role_cookie(mgr_reader.id).await?;

        let vm_reader = server.fixture.context.store.create_role("VM Reader")?;
        server.grant(
            vm_reader.id,
            Permission::ProjectVmRead,
            PermissionScope::Project(p1.clone()),
        )?;
        let vm_cookie = server.redeem_role_cookie(vm_reader.id).await?;

        assert_eq!(
            server
                .req(
                    "GET",
                    &draft_query_path(p1, "manager_chat", "new"),
                    Some(&mgr_cookie)
                )
                .await?
                .status,
            StatusCode::OK
        );
        assert_eq!(
            server
                .req(
                    "GET",
                    &draft_query_path(p1, "coding_chat", "new"),
                    Some(&mgr_cookie)
                )
                .await?
                .status,
            StatusCode::NOT_FOUND
        );
        let p1_put = format!("/api/projects/{}/drafts", p1.as_str());
        assert_eq!(
            server
                .req_json(
                    "PUT",
                    &p1_put,
                    Some(&mgr_cookie),
                    &draft_put_payload(DraftScopeKindWire::ManagerChat, "new", "blocked", None),
                )
                .await?
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            server
                .req(
                    "GET",
                    &draft_query_path(p1, "coding_chat", "1"),
                    Some(&vm_cookie)
                )
                .await?
                .status,
            StatusCode::OK
        );
        assert_eq!(
            server
                .req(
                    "DELETE",
                    &draft_query_path(p1, "coding_chat", "1"),
                    Some(&vm_cookie)
                )
                .await?
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            server
                .req(
                    "GET",
                    &draft_query_path(p2, "manager_chat", "new"),
                    Some(&mgr_cookie)
                )
                .await?
                .status,
            StatusCode::NOT_FOUND
        );
        Ok(())
    }

    #[tokio::test]
    async fn drafts_enforce_per_scope_rbac_and_cross_project_isolation()
    -> Result<(), Box<dyn Error>> {
        let server = DraftsApiTestServer::start("bs-drafts-rbac").await?;
        let p1 = server.create_project("proj-one")?;
        let p2 = server.create_project("proj-two")?;
        assert_draft_read_write_rbac(&server, &p1, &p2).await?;

        let board_writer = server.fixture.context.store.create_role("Board Writer")?;
        server.grant(
            board_writer.id,
            Permission::ProjectBoardWrite,
            PermissionScope::Project(p1.clone()),
        )?;
        let board_cookie = server.redeem_role_cookie(board_writer.id).await?;
        let p1_put = format!("/api/projects/{}/drafts", p1.as_str());
        let p2_put = format!("/api/projects/{}/drafts", p2.as_str());

        for scope in [
            DraftScopeKindWire::BoardTask,
            DraftScopeKindWire::BoardComment,
        ] {
            let put = server
                .req_json(
                    "PUT",
                    &p1_put,
                    Some(&board_cookie),
                    &draft_put_payload(scope, "task:1", "allowed", Some("title")),
                )
                .await?;
            assert_eq!(put.status, StatusCode::OK);
        }
        assert_eq!(
            server
                .req_json(
                    "PUT",
                    &p1_put,
                    Some(&board_cookie),
                    &draft_put_payload(DraftScopeKindWire::ManagerChat, "new", "forbidden", None),
                )
                .await?
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            server
                .req(
                    "GET",
                    &draft_query_path(&p2, "board_task", "task:1"),
                    Some(&board_cookie)
                )
                .await?
                .status,
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            server
                .req_json(
                    "PUT",
                    &p2_put,
                    Some(&board_cookie),
                    &draft_put_payload(DraftScopeKindWire::BoardTask, "task:1", "cross", None),
                )
                .await?
                .status,
            StatusCode::NOT_FOUND
        );
        server.finish().await
    }
}
