// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Query, Request, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use beamshift_contracts::{
    DraftScopeKindWire, GetServerDraftResponse, ManagerAttachmentUploadResponse,
    PutServerDraftRequest, PutServerDraftResponse, ServerDraftDto, ServerDraftQuoteDto,
};
use beamshift_core::access::{AccessLinkId, Permission};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_core::server_draft::{
    DraftKey, DraftScopeKind, MAX_DRAFT_ATTACHMENTS, MAX_DRAFT_BODY_BYTES,
    MAX_DRAFT_QUOTE_ID_BYTES, MAX_DRAFT_QUOTE_LABEL_BYTES, MAX_DRAFT_QUOTE_TEXT_BYTES,
    MAX_DRAFT_QUOTES, MAX_DRAFT_TITLE_BYTES, ServerDraft, ServerDraftQuote, ServerDraftStore,
    UpsertServerDraft, is_valid_draft_target_id,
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

#[derive(Debug, Deserialize)]
pub struct DraftQuery {
    pub scope_kind: DraftScopeKindWire,
    pub target_id: String,
}

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            "/api/projects/{id}/drafts",
            get(get_draft).put(put_draft).delete(delete_draft),
        )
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
    let draft = run_storage(&context.store, move |store| {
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
        let stored = store.get_draft(&key).map_err(ApiError::from_store)?;
        Ok(stored.map(|entry| draft_to_dto(entry, &manager_attachments, &board_attachments)))
    })
    .await?;

    Ok(Json(GetServerDraftResponse { draft }))
}

pub async fn put_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<PutServerDraftRequest>,
) -> Result<Json<PutServerDraftResponse>, ApiError> {
    let scope_kind = parse_scope_kind(payload.scope_kind)?;
    let pid = ProjectId::new(project_id);
    session.require_project(write_permission_for_scope(scope_kind), &pid)?;
    validate_target_id(&payload.target_id)?;
    let upsert = validate_and_convert_payload(
        payload.body,
        payload.title,
        payload.attachment_ids,
        payload.quotes,
    )?;

    let key = DraftKey::new(pid.clone(), scope_kind, payload.target_id);
    let actor_link_id = Some(session.session.link_id);
    let manager_attachments = Arc::clone(&context.manager_attachments);
    let board_attachments = Arc::clone(&context.board_attachments);
    let (draft, deleted_existing) = run_storage(&context.store, move |store| {
        let existed = upsert.is_empty()
            && store
                .get_draft(&key)
                .map_err(ApiError::from_store)?
                .is_some();
        let stored = store
            .upsert_draft(&key, &upsert, actor_link_id)
            .map_err(ApiError::from_store)?;
        let dto = stored.map(|entry| draft_to_dto(entry, &manager_attachments, &board_attachments));
        Ok((dto, existed))
    })
    .await?;

    if deleted_existing {
        context
            .bus
            .push(ChangeSignal::for_project(ChangeTopic::Drafts, pid));
    }

    Ok(Json(PutServerDraftResponse { draft }))
}

pub async fn delete_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Query(query): Query<DraftQuery>,
) -> Result<StatusCode, ApiError> {
    let scope_kind = parse_scope_kind(query.scope_kind)?;
    let pid = ProjectId::new(project_id);
    session.require_project(write_permission_for_scope(scope_kind), &pid)?;
    validate_target_id(&query.target_id)?;

    let key = DraftKey::new(pid.clone(), scope_kind, query.target_id);
    let pid_for_check = pid.clone();
    let deleted = run_storage(&context.store, move |store| {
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
        store.delete_draft(&key).map_err(ApiError::from_store)
    })
    .await?;

    if deleted {
        context
            .bus
            .push(ChangeSignal::for_project(ChangeTopic::Drafts, pid));
    }

    Ok(StatusCode::NO_CONTENT)
}

const fn read_permission_for_scope(scope_kind: DraftScopeKind) -> Permission {
    match scope_kind {
        DraftScopeKind::ManagerChat => Permission::ProjectManagerRead,
        DraftScopeKind::CodingChat => Permission::ProjectVmRead,
        DraftScopeKind::BoardTask | DraftScopeKind::BoardComment => Permission::ProjectBoardRead,
    }
}

const fn write_permission_for_scope(scope_kind: DraftScopeKind) -> Permission {
    match scope_kind {
        DraftScopeKind::ManagerChat => Permission::ProjectManagerWrite,
        DraftScopeKind::CodingChat => Permission::ProjectVmUse,
        DraftScopeKind::BoardTask | DraftScopeKind::BoardComment => Permission::ProjectBoardWrite,
    }
}

fn parse_scope_kind(wire: DraftScopeKindWire) -> Result<DraftScopeKind, ApiError> {
    match wire {
        DraftScopeKindWire::ManagerChat => Ok(DraftScopeKind::ManagerChat),
        DraftScopeKindWire::CodingChat => Ok(DraftScopeKind::CodingChat),
        DraftScopeKindWire::BoardTask => Ok(DraftScopeKind::BoardTask),
        DraftScopeKindWire::BoardComment => Ok(DraftScopeKind::BoardComment),
        DraftScopeKindWire::Unknown => Err(ApiError::bad_request(
            "invalid_scope_kind",
            "Invalid draft scope kind.",
        )),
    }
}

const fn scope_kind_to_wire(scope_kind: DraftScopeKind) -> DraftScopeKindWire {
    match scope_kind {
        DraftScopeKind::ManagerChat => DraftScopeKindWire::ManagerChat,
        DraftScopeKind::CodingChat => DraftScopeKindWire::CodingChat,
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
        if attachment_id.trim().is_empty() {
            return Err(ApiError::bad_request(
                "invalid_attachment_id",
                "Draft attachment identifier cannot be empty.",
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
        if quote.quote_id.len() > MAX_DRAFT_QUOTE_ID_BYTES
            || quote.label.len() > MAX_DRAFT_QUOTE_LABEL_BYTES
            || quote.text.len() > MAX_DRAFT_QUOTE_TEXT_BYTES
        {
            return Err(ApiError::bad_request(
                "draft_quote_too_large",
                "Draft quote exceeds maximum allowed size.",
            ));
        }
        converted_quotes.push(ServerDraftQuote {
            quote_id: quote.quote_id,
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
        &draft.key.project_id,
        &draft.attachment_ids,
        manager_attachments,
        board_attachments,
    );
    ServerDraftDto {
        project_id: draft.key.project_id.into_inner(),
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
    project_id: &ProjectId,
    attachment_ids: &[String],
    manager_attachments: &ManagerAttachmentStore,
    board_attachments: &BoardAttachmentStore,
) -> Vec<ManagerAttachmentUploadResponse> {
    let mut resolved = Vec::new();
    for attachment_id in attachment_ids {
        let inspected = match scope_kind {
            DraftScopeKind::ManagerChat => manager_attachments.inspect_pending(
                StagedAttachmentSurface::Manager,
                project_id,
                attachment_id,
            ),
            DraftScopeKind::CodingChat => manager_attachments.inspect_pending(
                StagedAttachmentSurface::Sessions,
                project_id,
                attachment_id,
            ),
            DraftScopeKind::BoardComment => {
                board_attachments.inspect_pending(project_id, attachment_id)
            }
            DraftScopeKind::BoardTask => None,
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
        ChangeTopic as WireTopic, DraftScopeKindWire, GetServerDraftResponse,
        PutServerDraftRequest, PutServerDraftResponse, ServerDraftQuoteDto, ServerMessage,
    };
    use beamshift_core::access::{
        AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec, LedgerEventType, Permission,
        PermissionScope, RoleId, SEEDED_OWNER_ROLE_NAME,
    };
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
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
        }
    }

    #[tokio::test]
    async fn drafts_crud_validation_and_ws_broadcast() -> Result<(), Box<dyn Error>> {
        let server = DraftsApiTestServer::start("bs-drafts-crud").await?;
        let pid = server.create_project("proj-crud")?;
        let owner_cookie = server.redeem_role_cookie(server.owner_role_id()?).await?;
        let mut ws = server.connect_ws(&owner_cookie).await?;
        let new_path = draft_query_path(&pid, "manager_chat", "new");
        let put_path = format!("/api/projects/{}/drafts", pid.as_str());

        let get_empty = server.req("GET", &new_path, Some(&owner_cookie)).await?;
        assert_eq!(get_empty.status, StatusCode::OK);
        assert_eq!(get_empty.header("cache-control"), Some("no-store"));
        assert_eq!(get_empty.json::<GetServerDraftResponse>()?.draft, None);

        let bad_target = server
            .req(
                "GET",
                &draft_query_path(&pid, "manager_chat", "bad/path"),
                Some(&owner_cookie),
            )
            .await?;
        assert_eq!(bad_target.status, StatusCode::BAD_REQUEST);

        let put_first = server
            .req_json(
                "PUT",
                &put_path,
                Some(&owner_cookie),
                &PutServerDraftRequest {
                    scope_kind: DraftScopeKindWire::ManagerChat,
                    target_id: String::from("new"),
                    body: String::from("draft body"),
                    title: None,
                    attachment_ids: vec![String::from("att-1")],
                    quotes: vec![ServerDraftQuoteDto {
                        quote_id: String::from("q0"),
                        label: String::from("Excerpt"),
                        text: String::from("quoted text"),
                    }],
                },
            )
            .await?;
        assert_eq!(put_first.status, StatusCode::OK);
        let first_dto = put_first
            .json::<PutServerDraftResponse>()?
            .draft
            .ok_or("expected saved draft")?;
        assert_eq!(first_dto.revision, 1);
        assert_eq!(first_dto.body, "draft body");
        assert_eq!(first_dto.attachment_ids, vec!["att-1"]);
        assert_eq!(first_dto.quotes.len(), 1);
        assert_eq!(
            recv_ws_message(&mut ws).await?,
            ServerMessage::Changed {
                topic: WireTopic::Drafts
            }
        );

        let get_saved = server.req("GET", &new_path, Some(&owner_cookie)).await?;
        assert_eq!(get_saved.status, StatusCode::OK);
        assert_eq!(
            get_saved.json::<GetServerDraftResponse>()?.draft,
            Some(first_dto)
        );

        let del_resp = server.req("DELETE", &new_path, Some(&owner_cookie)).await?;
        assert_eq!(del_resp.status, StatusCode::NO_CONTENT);
        assert_eq!(
            recv_ws_message(&mut ws).await?,
            ServerMessage::Changed {
                topic: WireTopic::Drafts
            }
        );

        let get_after = server.req("GET", &new_path, Some(&owner_cookie)).await?;
        assert_eq!(get_after.json::<GetServerDraftResponse>()?.draft, None);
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
