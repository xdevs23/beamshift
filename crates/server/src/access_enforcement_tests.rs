// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use beamshift_contracts::{
    ATTACHMENT_FILENAME_HEADER, ApiErrorResponse, ChangeTopic as WireTopic, ClientMessage,
    CreateFileShareLinkRequest, CreateManagerConversationRequest, CreateScheduleActionRequest,
    CreateScheduleRequest, CreateScheduleTriggerRequest, ManagerAttachmentUploadResponse,
    ManagerTransferModeWire, OpenTabRequest, ProjectRecord, ScheduleDto, ServerMessage,
    SetManagerBoardNotificationsRequest, TransferManagerConversationRequest,
    TransferManagerConversationResponse, UpdateSessionWorktreeRequest,
};
use beamshift_core::access::{
    AccessLinkId, AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec, LedgerEventType,
    McpSubjectKind, Permission, PermissionScope, RoleId, SEEDED_OWNER_ROLE_NAME,
};
use beamshift_core::board::{
    AuthorKind, BoardAuthor, BoardStore, NewMilestone, NewMilestoneDependency, NewTask,
    NewTaskRelation, TaskRelationKind, TaskStatus,
};
use beamshift_core::board_comment::NewTaskComment;
use beamshift_core::board_draft::{DraftKind, DraftTarget, NewBoardDraft};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::board_request::NewTaskRequest;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationKind, LedgerStore};
use beamshift_core::manager_session::VmId;
use beamshift_core::mcp_auth::{McpPermission, McpTabScope};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::schedule::ScheduleId;
use beamshift_core::task_snippet::NewTaskSnippet;
use beamshift_core::terminal::{TabId, TabOwner};
use beamshift_guest_wire::{
    CLIPBOARD_API_PREFIX, CLIPBOARD_COPY_SUBPATH, MCP_API_PATH, MCP_BOARD_EVENTS_API_PATH,
    McpBridgeConfig, VM_FILES_API_PREFIX, VM_FILES_POLL_SUBPATH,
};
use beamshift_store::SqliteStore;
use futures_util::{SinkExt, StreamExt};
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::api::tests::StopVmRouteFixture;
use crate::change_bridge;
use crate::manager_vm::test_support::insert_tracked_vm_with_id;
use crate::mcp_auth::{McpAccessPolicy, McpAuthError, McpTokenBroker, load_or_create_signing_key};
use crate::routes::{build_router, build_vm_bridge_router};
use crate::session_sockets::{
    SocketPermissionCheck, SocketRegistration, SocketUpgradeRejection, register_and_verify_socket,
};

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
}

struct LiveTestServer {
    fixture: StopVmRouteFixture,
    addr: SocketAddr,
    bridge_addr: SocketAddr,
    shutdown: CancellationToken,
    server_task: JoinHandle<()>,
    bridge_task: JoinHandle<()>,
    change_bridge_task: JoinHandle<()>,
}

impl LiveTestServer {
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

        let vm_bridge = build_vm_bridge_router(Arc::clone(&fixture.context));
        let bridge_listener = TcpListener::bind("127.0.0.1:0").await?;
        let bridge_addr = bridge_listener.local_addr()?;
        let vm_bridge_shutdown = shutdown.clone();
        let bridge_task = tokio::spawn(async move {
            let result = axum::serve(bridge_listener, vm_bridge)
                .with_graceful_shutdown(async move { vm_bridge_shutdown.cancelled().await })
                .await;
            assert!(result.is_ok());
        });

        Ok(Self {
            fixture,
            addr,
            bridge_addr,
            shutdown,
            server_task,
            bridge_task,
            change_bridge_task,
        })
    }

    fn store(&self) -> &SqliteStore {
        &self.fixture.context.store
    }

    fn create_project(&self, id: &str, name: &str) -> Result<ProjectId, Box<dyn Error>> {
        let root = self.fixture.dir.path.join(id);
        fs::create_dir_all(&root)?;
        let project_id = ProjectId::new(id);
        let project = self.store().create_project(&NewProject {
            id: project_id.clone(),
            name: name.to_owned(),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(project.id, project_id);
        Ok(project_id)
    }

    fn grant(
        &self,
        role_id: RoleId,
        permission: Permission,
        scope: PermissionScope,
    ) -> Result<(), Box<dyn Error>> {
        let entry = self
            .store()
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

    fn revoke_perm(
        &self,
        role_id: RoleId,
        permission: Permission,
        scope: PermissionScope,
    ) -> Result<(), Box<dyn Error>> {
        let entry = self
            .store()
            .append_permission_event(&AppendPermissionEventSpec {
                role_id,
                scope,
                permission,
                event_type: LedgerEventType::Revoked,
                actor_link_id: None,
            })?;
        assert_eq!(entry.role_id, role_id);
        Ok(())
    }

    async fn redeem_role_cookie(
        &self,
        role_id: RoleId,
    ) -> Result<(AccessLinkId, String), Box<dyn Error>> {
        let (link, secret) = self.store().create_access_link(&CreateAccessLinkSpec {
            role_id,
            label: Some(String::from("integration-test")),
            single_use: true,
            ttl_secs: Some(600),
            created_by_link_id: None,
        })?;
        let redeem_path = format!("/auth/redeem?token={}", secret.expose_secret());
        let response = http_request(self.addr, "GET", &redeem_path, None, None).await?;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
        let set_cookie = response
            .header("set-cookie")
            .ok_or("missing Set-Cookie header on /auth/redeem")?;
        let cookie_pair = set_cookie
            .split(';')
            .next()
            .ok_or("empty Set-Cookie header")?
            .to_owned();
        Ok((link.id, cookie_pair))
    }

    async fn finish(self) -> Result<(), Box<dyn Error>> {
        self.shutdown.cancel();
        self.server_task.await?;
        self.bridge_task.await?;
        self.change_bridge_task.await?;
        self.fixture.shutdown_context().await;
        Ok(())
    }
}

async fn http_request(
    addr: SocketAddr,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    body: Option<&str>,
) -> Result<TestHttpResponse, Box<dyn Error>> {
    http_request_with_headers(addr, method, path, cookie, &[], body).await
}

async fn http_request_with_headers(
    addr: SocketAddr,
    method: &str,
    path: &str,
    cookie: Option<&str>,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<TestHttpResponse, Box<dyn Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    let payload = body.unwrap_or("");
    let cookie_header = cookie
        .map(|value| format!("Cookie: {value}\r\n"))
        .unwrap_or_default();
    let has_content_type = extra_headers
        .iter()
        .any(|(name, _)| name.eq_ignore_ascii_case("content-type"));
    let content_type = if body.is_some() && !has_content_type {
        "Content-Type: application/json\r\n"
    } else {
        ""
    };
    let mut extra_block = String::new();
    for (name, value) in extra_headers {
        extra_block.push_str(name);
        extra_block.push_str(": ");
        extra_block.push_str(value);
        extra_block.push_str("\r\n");
    }
    let raw_request = format!(
        "{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{cookie_header}{content_type}{extra_block}Content-Length: {}\r\nConnection: close\r\n\r\n{payload}",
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
    let status_line = lines.next().ok_or("missing HTTP status line")?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or("missing HTTP status code")?
        .parse()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.push((name.trim().to_owned(), value.trim().to_owned()));
        }
    }
    let decoded_body = if headers.iter().any(|(k, v)| {
        k.eq_ignore_ascii_case("transfer-encoding") && v.to_ascii_lowercase().contains("chunked")
    }) {
        decode_chunked_body(body_part)?
    } else {
        body_part.to_owned()
    };

    Ok(TestHttpResponse {
        status: StatusCode::from_u16(code)?,
        headers,
        body: decoded_body,
    })
}

fn decode_chunked_body(raw: &str) -> Result<String, Box<dyn Error>> {
    let mut rest = raw;
    let mut out = String::new();
    while let Some((len_hex, after_len)) = rest.split_once("\r\n") {
        let chunk_len = usize::from_str_radix(len_hex.trim(), 16)?;
        if chunk_len == 0 {
            break;
        }
        let chunk = after_len
            .get(..chunk_len)
            .ok_or("truncated chunked HTTP body")?;
        out.push_str(chunk);
        rest = after_len
            .get(chunk_len + 2..)
            .ok_or("missing CRLF after chunk")?;
    }
    Ok(out)
}

#[tokio::test]
async fn thin_cookie_enforces_live_project_and_host_permissions() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-access-live").await?;
    let p1 = server.create_project("proj-1", "Project One")?;
    let p2 = server.create_project("proj-2", "Project Two")?;

    let p2_task = server.store().create_task(
        &NewTask {
            project_id: p2.clone(),
            milestone_id: None,
            parent_task_id: None,
            title: String::from("Secret P2 Task"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(beamshift_core::board::TaskTrack::Manual),
            task_type: Some(beamshift_core::board::TaskType::Todo),
        },
        None,
    )?;

    let role = server.store().create_role("p1-board-reader")?;
    server.grant(
        role.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, cookie) = server.redeem_role_cookie(role.id).await?;

    let projects_resp =
        http_request(server.addr, "GET", "/api/projects", Some(&cookie), None).await?;
    assert_eq!(projects_resp.status, StatusCode::OK);
    let visible_projects: Vec<ProjectRecord> = serde_json::from_str(&projects_resp.body)?;
    assert_eq!(visible_projects.len(), 1);
    assert_eq!(visible_projects[0].id, p1.as_str());

    let p1_board = http_request(
        server.addr,
        "GET",
        &format!("/api/projects/{}/board", p1.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(p1_board.status, StatusCode::OK);

    let p2_board = http_request(
        server.addr,
        "GET",
        &format!("/api/projects/{}/board", p2.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(p2_board.status, StatusCode::NOT_FOUND);

    let p2_flat_task = http_request(
        server.addr,
        "PATCH",
        &format!("/api/tasks/{}", p2_task.id.as_i64()),
        Some(&cookie),
        Some(r#"{"title":"Attempted Edit"}"#),
    )
    .await?;
    assert_eq!(p2_flat_task.status, StatusCode::NOT_FOUND);

    let create_p1_task_denied = http_request(
        server.addr,
        "POST",
        &format!("/api/projects/{}/tasks", p1.as_str()),
        Some(&cookie),
        Some(r#"{"title":"New Task"}"#),
    )
    .await?;
    assert_eq!(create_p1_task_denied.status, StatusCode::NOT_FOUND);

    for host_path in ["/api/host-commands", "/api/fs/browse", "/api/dashboard"] {
        let denied = http_request(server.addr, "GET", host_path, Some(&cookie), None).await?;
        assert_eq!(denied.status, StatusCode::FORBIDDEN);
        let parsed: ApiErrorResponse = serde_json::from_str(&denied.body)?;
        assert_eq!(parsed.code, "forbidden");
    }

    server.grant(
        role.id,
        Permission::ProjectBoardWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    let create_p1_task_allowed = http_request(
        server.addr,
        "POST",
        &format!("/api/projects/{}/tasks", p1.as_str()),
        Some(&cookie),
        Some(r#"{"title":"Live Upgraded Task"}"#),
    )
    .await?;
    assert_eq!(create_p1_task_allowed.status, StatusCode::CREATED);

    server.finish().await
}

#[tokio::test]
async fn host_shell_and_vm_shell_require_distinct_permissions() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-shell-split").await?;
    let p1 = server.create_project("proj-shell", "Shell Project")?;

    let vm_only_role = server.store().create_role("vm-only")?;
    server.grant(
        vm_only_role.id,
        Permission::ProjectVmUse,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, vm_cookie) = server.redeem_role_cookie(vm_only_role.id).await?;

    let local_body = serde_json::to_string(&OpenTabRequest::Local {
        worktree_id: None,
        branch: None,
        create_worktree: false,
        cols: 80,
        rows: 24,
    })?;
    let denied_local = http_request(
        server.addr,
        "POST",
        &format!("/api/projects/{}/tabs", p1.as_str()),
        Some(&vm_cookie),
        Some(&local_body),
    )
    .await?;
    assert_eq!(denied_local.status, StatusCode::NOT_FOUND);

    let local_only_role = server.store().create_role("local-only")?;
    server.grant(
        local_only_role.id,
        Permission::ProjectShellLocal,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, local_cookie) = server.redeem_role_cookie(local_only_role.id).await?;

    let launch_body = serde_json::to_string(&OpenTabRequest::Launch {
        entrypoint: Some(String::from("bash")),
        worktree_id: None,
        branch: None,
        create_worktree: false,
        cols: 80,
        rows: 24,
    })?;
    let denied_launch = http_request(
        server.addr,
        "POST",
        &format!("/api/projects/{}/tabs", p1.as_str()),
        Some(&local_cookie),
        Some(&launch_body),
    )
    .await?;
    assert_eq!(denied_launch.status, StatusCode::NOT_FOUND);

    let attach_body = serde_json::to_string(&OpenTabRequest::Attach {
        vm_id: String::from("vm-nonexistent"),
        cols: 80,
        rows: 24,
    })?;
    let denied_attach = http_request(
        server.addr,
        "POST",
        &format!("/api/projects/{}/tabs", p1.as_str()),
        Some(&local_cookie),
        Some(&attach_body),
    )
    .await?;
    assert_eq!(denied_attach.status, StatusCode::NOT_FOUND);

    server.finish().await
}

#[tokio::test]
async fn conversation_transfer_requires_manager_write_on_both_projects()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-transfer-auth").await?;
    let p1 = server.create_project("proj-src", "Source Project")?;
    let p2 = server.create_project("proj-dst", "Target Project")?;
    let conv = server.store().create_conversation(&p1)?;

    let transfer_body = serde_json::to_string(&TransferManagerConversationRequest {
        target_project_id: p2.as_str().to_owned(),
        mode: ManagerTransferModeWire::Fork,
    })?;
    let transfer_path = format!(
        "/api/projects/{}/manager/conversations/{}/transfer",
        p1.as_str(),
        conv.id.as_i64()
    );

    let src_only_role = server.store().create_role("src-writer")?;
    server.grant(
        src_only_role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, src_cookie) = server.redeem_role_cookie(src_only_role.id).await?;
    let denied_missing_dst = http_request(
        server.addr,
        "POST",
        &transfer_path,
        Some(&src_cookie),
        Some(&transfer_body),
    )
    .await?;
    assert_eq!(denied_missing_dst.status, StatusCode::NOT_FOUND);

    let dst_only_role = server.store().create_role("dst-writer")?;
    server.grant(
        dst_only_role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p2.clone()),
    )?;
    let (_, dst_cookie) = server.redeem_role_cookie(dst_only_role.id).await?;
    let denied_missing_src = http_request(
        server.addr,
        "POST",
        &transfer_path,
        Some(&dst_cookie),
        Some(&transfer_body),
    )
    .await?;
    assert_eq!(denied_missing_src.status, StatusCode::NOT_FOUND);

    server.grant(
        src_only_role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p2.clone()),
    )?;
    let allowed_both = http_request(
        server.addr,
        "POST",
        &transfer_path,
        Some(&src_cookie),
        Some(&transfer_body),
    )
    .await?;
    assert_eq!(allowed_both.status, StatusCode::CREATED);

    server.finish().await
}

#[tokio::test]
async fn websocket_filters_scoped_signals_and_disconnects_on_link_revocation()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-ws-access").await?;
    let p1 = server.create_project("proj-ws-1", "WS Project One")?;
    let p2 = server.create_project("proj-ws-2", "WS Project Two")?;

    let role = server.store().create_role("ws-p1-board")?;
    server.grant(
        role.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(p1.clone()),
    )?;
    let (link_id, cookie) = server.redeem_role_cookie(role.id).await?;

    let mut request = format!("ws://{}/ws", server.addr).into_client_request()?;
    let previous = request
        .headers_mut()
        .insert("Cookie", HeaderValue::from_str(&cookie)?);
    assert!(previous.is_none());

    let (mut ws, _) = tokio_tungstenite::connect_async(request).await?;

    let hello = recv_server_message(&mut ws).await?;
    assert!(matches!(hello, ServerMessage::Hello { .. }));

    server
        .fixture
        .context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Board, p2.clone()));
    server.fixture.context.bus.push(ChangeSignal::scoped(
        ChangeTopic::Hostdo,
        ChangeScope::HostCommands,
    ));
    let ping_text = serde_json::to_string(&ClientMessage::Ping { seq: 1 })?;
    ws.send(WsMessage::Text(ping_text.into())).await?;
    let first_reply = recv_non_access_server_message(&mut ws).await?;
    assert_eq!(first_reply, ServerMessage::Pong { seq: 1 });

    server
        .fixture
        .context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Board, p1.clone()));
    let changed = recv_non_access_server_message(&mut ws).await?;
    match changed {
        ServerMessage::Changed { topic, .. } => {
            assert_eq!(topic, WireTopic::Board);
        }
        other => {
            return Err(format!("expected Changed(Board), got {other:?}").into());
        }
    }

    let revoked = server.store().revoke_access_link(link_id)?;
    assert_eq!(revoked.link.id, link_id);
    let disconnected = timeout(Duration::from_secs(3), async {
        while let Some(frame) = ws.next().await {
            match frame {
                Ok(WsMessage::Close(_)) | Err(_) => return true,
                Ok(_) => {}
            }
        }
        true
    })
    .await?;
    assert!(disconnected);

    let post_revoke = http_request(
        server.addr,
        "GET",
        &format!("/api/projects/{}/board", p1.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(post_revoke.status, StatusCode::UNAUTHORIZED);

    server.finish().await
}

#[tokio::test]
async fn vm_bridge_router_does_not_expose_browser_api_routes() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-vm-bridge-iso").await?;

    for browser_path in [
        "/api/projects",
        "/api/fs/browse",
        "/api/host-commands",
        "/api/dashboard",
        "/api/tabs",
    ] {
        let resp = http_request(server.bridge_addr, "GET", browser_path, None, None).await?;
        assert_eq!(resp.status, StatusCode::NOT_FOUND);
    }

    let mcp_get = http_request(server.bridge_addr, "GET", MCP_API_PATH, None, None).await?;
    assert_eq!(mcp_get.status, StatusCode::METHOD_NOT_ALLOWED);

    server.finish().await
}

async fn recv_server_message<S>(ws: &mut S) -> Result<ServerMessage, Box<dyn Error>>
where
    S: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    let frame = timeout(Duration::from_secs(3), ws.next())
        .await?
        .ok_or("websocket stream ended unexpectedly")??;
    match frame {
        WsMessage::Text(text) => Ok(serde_json::from_str(text.as_str())?),
        other => Err(format!("expected text WS frame, got {other:?}").into()),
    }
}

async fn recv_non_access_server_message<S>(ws: &mut S) -> Result<ServerMessage, Box<dyn Error>>
where
    S: StreamExt<Item = Result<WsMessage, tokio_tungstenite::tungstenite::Error>> + Unpin,
{
    loop {
        let msg = recv_server_message(ws).await?;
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

struct SeededBoardIds {
    milestone: i64,
    dep: i64,
    task: i64,
    relation: i64,
    snippet: i64,
    draft: i64,
    comment: i64,
    request: i64,
}

fn seed_board_entities(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<SeededBoardIds, Box<dyn Error>> {
    let actor = BoardEventActor::user();
    let m1 = store.create_milestone(
        &NewMilestone {
            project_id: project_id.clone(),
            title: String::from("M1"),
            description: String::new(),
        },
        &actor,
    )?;
    let m2 = store.create_milestone(
        &NewMilestone {
            project_id: project_id.clone(),
            title: String::from("M2"),
            description: String::new(),
        },
        &actor,
    )?;
    let dep = store.create_milestone_dependency(&NewMilestoneDependency {
        project_id: project_id.clone(),
        milestone_id: m2.id,
        depends_on_milestone_id: m1.id,
    })?;
    let t1 = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            milestone_id: Some(m1.id),
            parent_task_id: None,
            title: String::from("Task 1"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: None,
            task_type: None,
        },
        None,
    )?;
    let t2 = store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            milestone_id: None,
            parent_task_id: None,
            title: String::from("Task 2"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: None,
            task_type: None,
        },
        None,
    )?;
    let rel = store.create_task_relation(
        &NewTaskRelation {
            project_id: project_id.clone(),
            from_task_id: t1.id,
            to_task_id: t2.id,
            kind: TaskRelationKind::DependsOn,
        },
        None,
    )?;
    let snippet_input = NewTaskSnippet::new(String::from("Secret quote"), "PM")?;
    let snippet = store.create_task_snippet(t1.id, &snippet_input, None)?;
    let draft_input = NewBoardDraft::new(DraftKind::Design, "Secret draft", "draft.html", "User")?;
    let draft = store.create_board_draft(DraftTarget::Task(t1.id), &draft_input, &actor)?;
    let author = BoardAuthor::new(AuthorKind::User, "User")?;
    let comment_input = NewTaskComment::new(None, author.clone(), String::from("Secret comment"))?;
    let comment = store.create_task_comment(t1.id, &comment_input, None)?;
    let req_input = NewTaskRequest::new("Secret question?", author)?;
    let req = store.create_task_request(t1.id, &req_input, None)?;
    Ok(SeededBoardIds {
        milestone: m1.id.as_i64(),
        dep: dep.id.as_i64(),
        task: t1.id.as_i64(),
        relation: rel.id.as_i64(),
        snippet: snippet.id.as_i64(),
        draft: draft.id.as_i64(),
        comment: comment.id.as_i64(),
        request: req.id.as_i64(),
    })
}

async fn assert_not_found_parity(
    addr: SocketAddr,
    cookie: &str,
    method: &str,
    unauth_path: &str,
    missing_path: &str,
    body: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let unauth_resp = http_request(addr, method, unauth_path, Some(cookie), body).await?;
    let missing_resp = http_request(addr, method, missing_path, Some(cookie), body).await?;
    assert_eq!(unauth_resp.status, StatusCode::NOT_FOUND);
    assert_eq!(missing_resp.status, StatusCode::NOT_FOUND);
    match (
        serde_json::from_str::<ApiErrorResponse>(&unauth_resp.body),
        serde_json::from_str::<ApiErrorResponse>(&missing_resp.body),
    ) {
        (Ok(unauth_err), Ok(missing_err)) => assert_eq!(unauth_err.code, missing_err.code),
        _ => assert_eq!(unauth_resp.body, missing_resp.body),
    }
    Ok(())
}

#[tokio::test]
async fn flat_id_board_routes_return_identical_404_for_missing_and_unauthorized()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-board-parity").await?;
    let p1 = server.create_project("proj-board-p1", "Board P1")?;
    let p2 = server.create_project("proj-board-p2", "Board P2")?;
    let ids = seed_board_entities(server.store(), &p2)?;

    let role = server.store().create_role("p1-board-writer")?;
    server.grant(
        role.id,
        Permission::ProjectBoardWrite,
        PermissionScope::Project(p1),
    )?;
    let (_, cookie) = server.redeem_role_cookie(role.id).await?;

    let cases: [(&str, String, &str, Option<&str>); 11] = [
        (
            "PATCH",
            format!("/api/milestones/{}", ids.milestone),
            "/api/milestones/999999",
            Some(r#"{"title":"Renamed"}"#),
        ),
        (
            "DELETE",
            format!("/api/milestones/{}", ids.milestone),
            "/api/milestones/999999",
            None,
        ),
        (
            "PATCH",
            format!("/api/tasks/{}", ids.task),
            "/api/tasks/999999",
            Some(r#"{"title":"Renamed"}"#),
        ),
        (
            "DELETE",
            format!("/api/tasks/{}", ids.task),
            "/api/tasks/999999",
            None,
        ),
        (
            "DELETE",
            format!("/api/task-relations/{}", ids.relation),
            "/api/task-relations/999999",
            None,
        ),
        (
            "DELETE",
            format!("/api/milestone-dependencies/{}", ids.dep),
            "/api/milestone-dependencies/999999",
            None,
        ),
        (
            "DELETE",
            format!("/api/task-snippets/{}", ids.snippet),
            "/api/task-snippets/999999",
            None,
        ),
        (
            "GET",
            format!("/api/drafts/{}/content", ids.draft),
            "/api/drafts/999999/content",
            None,
        ),
        (
            "DELETE",
            format!("/api/drafts/{}", ids.draft),
            "/api/drafts/999999",
            None,
        ),
        (
            "DELETE",
            format!("/api/task-comments/{}", ids.comment),
            "/api/task-comments/999999",
            None,
        ),
        (
            "DELETE",
            format!("/api/task-requests/{}", ids.request),
            "/api/task-requests/999999",
            None,
        ),
    ];

    for (method, unauth_path, missing_path, body) in cases {
        assert_not_found_parity(
            server.addr,
            &cookie,
            method,
            &unauth_path,
            missing_path,
            body,
        )
        .await?;
    }

    server.finish().await
}

#[tokio::test]
async fn schedules_flat_id_parity_and_mcp_binding_persistence() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-sched-parity").await?;
    let p1 = server.create_project(&Uuid::new_v4().to_string(), "Sched P1")?;
    let p2 = server.create_project(&Uuid::new_v4().to_string(), "Sched P2")?;

    let owner = server
        .store()
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing seeded owner role")?;
    let (owner_link_id, owner_cookie) = server.redeem_role_cookie(owner.id).await?;

    let p2_conv = server.store().create_conversation(&p2)?;
    let sched_req = serde_json::to_string(&CreateScheduleRequest {
        label: Some(String::from("P2 wake")),
        trigger: CreateScheduleTriggerRequest::Interval { every_secs: 300 },
        action: CreateScheduleActionRequest::WakeManagerConversation {
            conversation_id: p2_conv.id.as_i64(),
            prompt: String::from("ping"),
        },
        misfire_policy: None,
        overlap_policy: None,
        max_fires: None,
    })?;
    let sched_created = http_request(
        server.addr,
        "POST",
        &format!("/api/projects/{}/schedules", p2.as_str()),
        Some(&owner_cookie),
        Some(&sched_req),
    )
    .await?;
    assert_eq!(sched_created.status, StatusCode::CREATED);
    let sched_dto: ScheduleDto = serde_json::from_str(&sched_created.body)?;
    let persisted = server
        .store()
        .get_mcp_subject_binding(McpSubjectKind::Schedule, &sched_dto.id.to_string())?
        .ok_or("expected persisted schedule MCP binding")?;
    assert_eq!(persisted.role_id, owner.id);
    assert_eq!(persisted.link_id, Some(owner_link_id));

    let p1_mgr_role = server.store().create_role("p1-sched-mgr")?;
    server.grant(
        p1_mgr_role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p1),
    )?;
    let (_, p1_mgr_cookie) = server.redeem_role_cookie(p1_mgr_role.id).await?;

    for (method, body) in [
        ("GET", None),
        ("PATCH", Some(r#"{"label":"nope"}"#)),
        ("DELETE", None),
    ] {
        assert_not_found_parity(
            server.addr,
            &p1_mgr_cookie,
            method,
            &format!("/api/schedules/{}", sched_dto.id),
            "/api/schedules/999999",
            body,
        )
        .await?;
    }

    server.finish().await
}

#[tokio::test]
async fn staged_attachments_isolated_between_manager_and_sessions() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-staged-iso").await?;
    let p1 = server.create_project(&Uuid::new_v4().to_string(), "Staged P1")?;

    let mgr_role = server.store().create_role("p1-staged-mgr")?;
    server.grant(
        mgr_role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, mgr_cookie) = server.redeem_role_cookie(mgr_role.id).await?;

    let vm_role = server.store().create_role("p1-staged-vm")?;
    server.grant(
        vm_role.id,
        Permission::ProjectVmUse,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, vm_cookie) = server.redeem_role_cookie(vm_role.id).await?;

    let mgr_upload = http_request_with_headers(
        server.addr,
        "POST",
        &format!("/api/projects/{}/manager/attachments", p1.as_str()),
        Some(&mgr_cookie),
        &[
            ("Content-Type", "text/plain"),
            (ATTACHMENT_FILENAME_HEADER, "secret-mgr.txt"),
        ],
        Some("manager-only-bytes"),
    )
    .await?;
    assert_eq!(mgr_upload.status, StatusCode::OK);
    let mgr_staged: ManagerAttachmentUploadResponse = serde_json::from_str(&mgr_upload.body)?;

    let cross_read = http_request(
        server.addr,
        "GET",
        &format!(
            "/api/projects/{}/sessions/attachments/{}",
            p1.as_str(),
            mgr_staged.id
        ),
        Some(&vm_cookie),
        None,
    )
    .await?;
    assert_eq!(cross_read.status, StatusCode::NOT_FOUND);

    let cross_delete = http_request(
        server.addr,
        "DELETE",
        &format!(
            "/api/projects/{}/sessions/attachments/{}",
            p1.as_str(),
            mgr_staged.id
        ),
        Some(&vm_cookie),
        None,
    )
    .await?;
    assert_eq!(cross_delete.status, StatusCode::NO_CONTENT);

    let mgr_still_present = http_request(
        server.addr,
        "GET",
        &format!(
            "/api/projects/{}/manager/attachments/{}",
            p1.as_str(),
            mgr_staged.id
        ),
        Some(&mgr_cookie),
        None,
    )
    .await?;
    assert_eq!(mgr_still_present.status, StatusCode::OK);
    assert_eq!(mgr_still_present.body, "manager-only-bytes");

    let sess_upload = http_request_with_headers(
        server.addr,
        "POST",
        &format!("/api/projects/{}/sessions/attachments", p1.as_str()),
        Some(&vm_cookie),
        &[
            ("Content-Type", "text/plain"),
            (ATTACHMENT_FILENAME_HEADER, "secret-sess.txt"),
        ],
        Some("session-only-bytes"),
    )
    .await?;
    assert_eq!(sess_upload.status, StatusCode::OK);
    let sess_staged: ManagerAttachmentUploadResponse = serde_json::from_str(&sess_upload.body)?;

    let mgr_cross_read = http_request(
        server.addr,
        "GET",
        &format!(
            "/api/projects/{}/manager/attachments/{}",
            p1.as_str(),
            sess_staged.id
        ),
        Some(&mgr_cookie),
        None,
    )
    .await?;
    assert_eq!(mgr_cross_read.status, StatusCode::NOT_FOUND);

    server.finish().await
}

#[tokio::test]
async fn files_open_and_share_return_identical_404_for_unauthorized_and_unregistered()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-files-parity").await?;
    let p1 = server.create_project(&Uuid::new_v4().to_string(), "Files P1")?;
    let p2_uuid = Uuid::new_v4().to_string();
    let p2 = server.create_project(&p2_uuid, "Files P2")?;
    assert_ne!(p1, p2);

    let p2_secret_file = server.fixture.dir.path.join(&p2_uuid).join("secret.txt");
    fs::write(&p2_secret_file, "classified")?;
    let unregistered_file = server.fixture.dir.path.join("outside-all-projects.txt");
    fs::write(&unregistered_file, "outside")?;

    let files_role = server.store().create_role("p1-files-only")?;
    server.grant(
        files_role.id,
        Permission::ProjectFilesRead,
        PermissionScope::Project(p1.clone()),
    )?;
    server.grant(
        files_role.id,
        Permission::ProjectFilesShare,
        PermissionScope::Project(p1),
    )?;
    let (_, cookie) = server.redeem_role_cookie(files_role.id).await?;

    let open_p2 = http_request(
        server.addr,
        "GET",
        &format!("/api/files/open?path={}", p2_secret_file.display()),
        Some(&cookie),
        None,
    )
    .await?;
    let open_unreg = http_request(
        server.addr,
        "GET",
        &format!("/api/files/open?path={}", unregistered_file.display()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(open_p2.status, StatusCode::NOT_FOUND);
    assert_eq!(open_unreg.status, StatusCode::NOT_FOUND);
    assert_eq!(open_p2.body, open_unreg.body);

    let share_p2_body = serde_json::to_string(&CreateFileShareLinkRequest {
        path: p2_secret_file.to_string_lossy().into_owned(),
        tab: None,
    })?;
    let share_unreg_body = serde_json::to_string(&CreateFileShareLinkRequest {
        path: unregistered_file.to_string_lossy().into_owned(),
        tab: None,
    })?;
    let share_p2 = http_request(
        server.addr,
        "POST",
        "/api/files/share",
        Some(&cookie),
        Some(&share_p2_body),
    )
    .await?;
    let share_unreg = http_request(
        server.addr,
        "POST",
        "/api/files/share",
        Some(&cookie),
        Some(&share_unreg_body),
    )
    .await?;
    assert_eq!(share_p2.status, StatusCode::NOT_FOUND);
    assert_eq!(share_unreg.status, StatusCode::NOT_FOUND);
    assert_eq!(share_p2.body, share_unreg.body);

    server.finish().await
}

#[tokio::test]
async fn subsystem_separation_boundaries_are_enforced() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-subsys-bounds").await?;
    let p1 = server.create_project(&Uuid::new_v4().to_string(), "Subsys P1")?;

    let mgr_role = server.store().create_role("p1-subsys-mgr")?;
    server.grant(
        mgr_role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, mgr_cookie) = server.redeem_role_cookie(mgr_role.id).await?;

    let p1_mgr_conv = server.store().create_conversation(&p1)?;
    let notif_body = serde_json::to_string(&SetManagerBoardNotificationsRequest { enabled: true })?;
    let notif_path = format!(
        "/api/projects/{}/manager/conversations/{}/board-notifications",
        p1.as_str(),
        p1_mgr_conv.id.as_i64()
    );
    let notif_denied = http_request(
        server.addr,
        "PUT",
        &notif_path,
        Some(&mgr_cookie),
        Some(&notif_body),
    )
    .await?;
    assert_eq!(notif_denied.status, StatusCode::NOT_FOUND);

    server.grant(
        mgr_role.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(p1.clone()),
    )?;
    let notif_allowed = http_request(
        server.addr,
        "PUT",
        &notif_path,
        Some(&mgr_cookie),
        Some(&notif_body),
    )
    .await?;
    assert_eq!(notif_allowed.status, StatusCode::NO_CONTENT);

    let catalog_denied = http_request(
        server.addr,
        "POST",
        "/api/manager/catalog/refresh",
        Some(&mgr_cookie),
        None,
    )
    .await?;
    assert_eq!(catalog_denied.status, StatusCode::FORBIDDEN);

    let vm_read_role = server.store().create_role("p1-vm-read-only")?;
    server.grant(
        vm_read_role.id,
        Permission::ProjectVmRead,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, vm_read_cookie) = server.redeem_role_cookie(vm_read_role.id).await?;
    let imports_denied = http_request(
        server.addr,
        "GET",
        &format!("/api/projects/{}/sessions/terminal-imports", p1.as_str()),
        Some(&vm_read_cookie),
        None,
    )
    .await?;
    assert_eq!(imports_denied.status, StatusCode::NOT_FOUND);

    server.finish().await
}

#[tokio::test]
async fn worktree_creation_routes_require_worktrees_write() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-wt-bounds").await?;
    let p1 = server.create_project(&Uuid::new_v4().to_string(), "WT P1")?;

    let vm_role = server.store().create_role("p1-vm-use-only")?;
    server.grant(
        vm_role.id,
        Permission::ProjectVmUse,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, vm_cookie) = server.redeem_role_cookie(vm_role.id).await?;

    let wt_tab_body = serde_json::to_string(&OpenTabRequest::Launch {
        entrypoint: None,
        worktree_id: None,
        branch: Some(String::from("feat/test")),
        create_worktree: true,
        cols: 80,
        rows: 24,
    })?;
    let wt_tab_denied = http_request(
        server.addr,
        "POST",
        &format!("/api/projects/{}/tabs", p1.as_str()),
        Some(&vm_cookie),
        Some(&wt_tab_body),
    )
    .await?;
    assert_eq!(wt_tab_denied.status, StatusCode::NOT_FOUND);

    let wt_session_body = serde_json::to_string(&CreateManagerConversationRequest {
        harness: None,
        model: None,
        reasoning_effort: None,
        worktree_id: None,
        branch: Some(String::from("feat/session")),
        create_worktree: true,
        in_tree: false,
    })?;
    let wt_session_denied = http_request(
        server.addr,
        "POST",
        &format!("/api/projects/{}/sessions/conversations", p1.as_str()),
        Some(&vm_cookie),
        Some(&wt_session_body),
    )
    .await?;
    assert_eq!(wt_session_denied.status, StatusCode::NOT_FOUND);

    let coding_conv =
        server
            .store()
            .create_conversation_for_kind(&p1, ConversationKind::Coding, None)?;
    let wt_update_body = serde_json::to_string(&UpdateSessionWorktreeRequest {
        worktree_id: None,
        branch: Some(String::from("feat/switch")),
        create_worktree: true,
    })?;
    let wt_update_denied = http_request(
        server.addr,
        "PATCH",
        &format!(
            "/api/projects/{}/sessions/conversations/{}/worktree",
            p1.as_str(),
            coding_conv.id.as_i64()
        ),
        Some(&vm_cookie),
        Some(&wt_update_body),
    )
    .await?;
    assert_eq!(wt_update_denied.status, StatusCode::NOT_FOUND);

    server.finish().await
}

#[tokio::test]
async fn stop_vm_oracle_parity_and_running_session_delete_permission() -> Result<(), Box<dyn Error>>
{
    let server = LiveTestServer::start("beamshift-vm-stop-bounds").await?;
    let p1 = server.create_project(&Uuid::new_v4().to_string(), "VM P1")?;
    let p2 = server.create_project(&Uuid::new_v4().to_string(), "VM P2")?;

    let mgr_role = server.store().create_role("p1-stop-mgr")?;
    server.grant(
        mgr_role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, mgr_cookie) = server.redeem_role_cookie(mgr_role.id).await?;

    let vm_role = server.store().create_role("p1-stop-vm")?;
    server.grant(
        vm_role.id,
        Permission::ProjectVmUse,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, vm_cookie) = server.redeem_role_cookie(vm_role.id).await?;

    let p2_conv = server.store().create_conversation(&p2)?;
    let p1_mgr_conv = server.store().create_conversation(&p1)?;
    let coding_conv =
        server
            .store()
            .create_conversation_for_kind(&p1, ConversationKind::Coding, None)?;

    insert_tracked_vm_with_id(
        &server.fixture.context.manager_vms,
        p2_conv.id,
        VmId::parse("vm-p2-secret-1")?,
        false,
    )
    .await;
    insert_tracked_vm_with_id(
        &server.fixture.context.manager_vms,
        p1_mgr_conv.id,
        VmId::parse("vm-p1-mgr-1")?,
        false,
    )
    .await;
    insert_tracked_vm_with_id(
        &server.fixture.context.manager_vms,
        coding_conv.id,
        VmId::parse("vm-p1-coding-1")?,
        false,
    )
    .await;

    let stop_unauth = http_request(
        server.addr,
        "POST",
        "/api/vms/vm-p2-secret-1/stop",
        Some(&mgr_cookie),
        None,
    )
    .await?;
    let stop_missing = http_request(
        server.addr,
        "POST",
        "/api/vms/vm-does-not-exist/stop",
        Some(&mgr_cookie),
        None,
    )
    .await?;
    assert_eq!(stop_unauth.status, StatusCode::NOT_FOUND);
    assert_eq!(stop_missing.status, StatusCode::NOT_FOUND);
    assert_eq!(stop_unauth.body, stop_missing.body);

    let delete_path = format!(
        "/api/projects/{}/sessions/conversations/{}",
        p1.as_str(),
        coding_conv.id.as_i64()
    );
    let delete_denied =
        http_request(server.addr, "DELETE", &delete_path, Some(&vm_cookie), None).await?;
    assert_eq!(delete_denied.status, StatusCode::NOT_FOUND);

    let headless = http_request(
        server.addr,
        "GET",
        "/api/sessions/headless",
        Some(&vm_cookie),
        None,
    )
    .await?;
    assert_eq!(headless.status, StatusCode::OK);
    assert!(!headless.body.contains("vm-p2-secret-1"));

    let stop_own_mgr = http_request(
        server.addr,
        "POST",
        "/api/vms/vm-p1-mgr-1/stop",
        Some(&mgr_cookie),
        None,
    )
    .await?;
    assert_eq!(stop_own_mgr.status, StatusCode::OK);

    server.grant(
        vm_role.id,
        Permission::ProjectVmStop,
        PermissionScope::Project(p1),
    )?;
    let delete_allowed =
        http_request(server.addr, "DELETE", &delete_path, Some(&vm_cookie), None).await?;
    assert_eq!(delete_allowed.status, StatusCode::NO_CONTENT);

    server.finish().await
}

async fn connect_ws_with_cookie(
    url: String,
    cookie: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
    Box<dyn Error>,
> {
    let mut req = url.into_client_request()?;
    let prev = req
        .headers_mut()
        .insert("Cookie", HeaderValue::from_str(cookie)?);
    assert!(prev.is_none());
    let (ws, _) = tokio_tungstenite::connect_async(req).await?;
    Ok(ws)
}

async fn assert_ws_closes(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> Result<(), Box<dyn Error>> {
    let closed = timeout(Duration::from_secs(3), async {
        while let Some(frame) = ws.next().await {
            match frame {
                Ok(WsMessage::Close(_)) | Err(_) => return true,
                Ok(_) => {}
            }
        }
        true
    })
    .await?;
    assert!(closed);
    Ok(())
}

#[tokio::test]
async fn authenticated_websockets_open_over_http2_and_check_origin() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-ws-http2").await?;
    let role = server.store().create_role("http2-dashboard-viewer")?;
    server.grant(
        role.id,
        Permission::HostDashboardRead,
        PermissionScope::Global,
    )?;
    let (_link_id, cookie) = server.redeem_role_cookie(role.id).await?;
    let (mut sender, connection) = hyper::client::conn::http2::handshake(
        TokioExecutor::new(),
        TokioIo::new(TcpStream::connect(server.addr).await?),
    )
    .await?;
    let connection = tokio::spawn(connection);
    let base = format!("http://{}", server.addr);
    let settled = sender
        .send_request(axum::http::Request::get(format!("{base}/health")).body(Body::empty())?)
        .await?;
    assert_eq!(settled.status(), StatusCode::OK);

    let open_socket = |path: &str, origin: &str| {
        axum::http::Request::connect(format!("{base}{path}"))
            .header("cookie", &cookie)
            .header("origin", origin)
            .header("sec-websocket-version", "13")
            .extension(hyper::ext::Protocol::from_static("websocket"))
            .body(Body::empty())
    };
    let other_origins = [
        String::from("http://elsewhere.example"),
        format!("https://{}", server.addr),
        format!("http://{}", server.bridge_addr),
        format!("http://{}", server.addr.ip()),
    ];
    for path in [
        "/ws",
        "/ws/dashboard",
        "/ws/terminal/tab-1",
        "/ws/voice/tab-1",
        "/ws/manager/dictate?project_id=p1&scope_kind=manager_chat&target_id=1",
    ] {
        for origin in &other_origins {
            let foreign = sender.send_request(open_socket(path, origin)?).await?;
            assert_eq!(foreign.status(), StatusCode::FORBIDDEN, "{path} {origin}");
        }
        let same_origin = sender.send_request(open_socket(path, &base)?).await?;
        assert_ne!(same_origin.status(), StatusCode::FORBIDDEN, "{path}");
    }
    let dashboard = sender
        .send_request(open_socket("/ws/dashboard", &base)?)
        .await?;
    assert_eq!(dashboard.status(), StatusCode::OK);
    let events = sender.send_request(open_socket("/ws", &base)?).await?;
    assert_eq!(events.status(), StatusCode::OK);
    let mut events = tokio_tungstenite::WebSocketStream::from_raw_socket(
        TokioIo::new(hyper::upgrade::on(events).await?),
        tokio_tungstenite::tungstenite::protocol::Role::Client,
        None,
    )
    .await;
    let hello = events.next().await.ok_or("events socket closed early")??;
    assert!(matches!(
        serde_json::from_str(hello.to_text()?)?,
        ServerMessage::Hello { .. }
    ));

    drop((events, dashboard, settled, sender));
    connection.await??;
    server.finish().await
}

#[tokio::test]
async fn websocket_revokes_on_role_permission_change_and_rejects_race_after_revoke()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-ws-role-revoke").await?;
    let p1 = server.create_project("proj-ws-role-1", "WS Role 1")?;
    let p2 = server.create_project("proj-ws-role-2", "WS Role 2")?;

    let dash_role = server.store().create_role("dashboard-viewer")?;
    server.grant(
        dash_role.id,
        Permission::HostDashboardRead,
        PermissionScope::Global,
    )?;
    server.grant(
        dash_role.id,
        Permission::ProjectVmUse,
        PermissionScope::Project(p1.clone()),
    )?;
    let (link_id, cookie) = server.redeem_role_cookie(dash_role.id).await?;

    let mut dash_ws =
        connect_ws_with_cookie(format!("ws://{}/ws/dashboard", server.addr), &cookie).await?;
    let mut events_ws = connect_ws_with_cookie(format!("ws://{}/ws", server.addr), &cookie).await?;
    let hello = recv_server_message(&mut events_ws).await?;
    assert!(matches!(hello, ServerMessage::Hello { .. }));

    server
        .fixture
        .context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Tabs, p2));
    let ping = serde_json::to_string(&ClientMessage::Ping { seq: 42 })?;
    events_ws.send(WsMessage::Text(ping.into())).await?;
    assert_eq!(
        recv_server_message(&mut events_ws).await?,
        ServerMessage::Pong { seq: 42 }
    );

    server
        .fixture
        .context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Tabs, p1.clone()));
    assert_eq!(
        recv_server_message(&mut events_ws).await?,
        ServerMessage::Changed {
            topic: WireTopic::Tabs,
        }
    );

    let tab_guard = server.fixture.context.session_sockets.register(
        SocketRegistration {
            link_id,
            role_id: dash_role.id,
            session_id: beamshift_core::access::AuthSessionId::new(1)?,
            required_check: SocketPermissionCheck::Tab {
                owner: TabOwner::Project(p1.clone()),
                is_local_shell: false,
            },
        },
        &server.fixture.context.shutdown,
    );
    assert!(!tab_guard.token().is_cancelled());

    server.revoke_perm(
        dash_role.id,
        Permission::HostDashboardRead,
        PermissionScope::Global,
    )?;
    assert_ws_closes(&mut dash_ws).await?;

    server.revoke_perm(
        dash_role.id,
        Permission::ProjectVmUse,
        PermissionScope::Project(p1),
    )?;
    timeout(Duration::from_secs(3), tab_guard.token().cancelled()).await?;
    assert!(tab_guard.token().is_cancelled());
    drop(tab_guard);

    let race_session = crate::auth_test_support::session_for_role(server.store(), dash_role.id)?;
    let revoked = server
        .store()
        .revoke_access_link(race_session.session.link_id)?;
    assert_eq!(revoked.link.id, race_session.session.link_id);
    let race_res = register_and_verify_socket(
        &server.fixture.context,
        &race_session,
        SocketPermissionCheck::EventsStream,
        false,
    )
    .await;
    match race_res {
        Ok(_) => return Err("expected revoked session to fail pre-upgrade verification".into()),
        Err(rejection) => assert_eq!(rejection, SocketUpgradeRejection::Unauthorized),
    }

    server.finish().await
}

#[tokio::test]
async fn mcp_attenuation_fails_closed_on_unbound_cold_boot_and_restart_adoption()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-mcp-cold").await?;
    let p1 = server.create_project("proj-mcp-cold", "MCP Cold")?;

    let unbound_conv = server.store().create_conversation(&p1)?;
    let unbound_file = server
        .fixture
        .context
        .mcp_auth
        .provision_manager_conversation(unbound_conv.id, &p1, None)
        .await?;
    let unbound_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&unbound_file)?)?;
    let unbound_principal = server
        .fixture
        .context
        .mcp_auth
        .authenticate_live(&unbound_cfg.token)
        .await?;
    assert!(!unbound_principal.has_permission(McpPermission::BoardTasksRead));
    assert!(!unbound_principal.has_permission(McpPermission::BoardTasksCreate));
    assert!(!unbound_principal.has_permission(McpPermission::SchedulesManageOwn));

    let unbound_tab_file = server
        .fixture
        .context
        .mcp_auth
        .provision_tab(
            &TabId::new("unbound-cold-tab"),
            &p1,
            McpTabScope::ManualSession,
            String::from("shell"),
            None,
        )
        .await?;
    let unbound_tab_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&unbound_tab_file)?)?;
    let unbound_tab_principal = server
        .fixture
        .context
        .mcp_auth
        .authenticate_live(&unbound_tab_cfg.token)
        .await?;
    assert!(!unbound_tab_principal.has_permission(McpPermission::BoardTasksRead));
    assert!(!unbound_tab_principal.has_permission(McpPermission::BoardTasksCreate));

    let owner = server
        .store()
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing seeded owner role")?;
    let (owner_link_id, _) = server.redeem_role_cookie(owner.id).await?;
    let owner_perms = server
        .store()
        .effective_role_permissions(owner.id)?
        .ok_or("missing owner permissions")?;
    let owner_policy = McpAccessPolicy::bound(owner.id, Some(owner_link_id), owner_perms);
    let adopt_conv = server.store().create_conversation(&p1)?;
    let adopt_file = server
        .fixture
        .context
        .mcp_auth
        .provision_manager_conversation(adopt_conv.id, &p1, Some(&owner_policy))
        .await?;
    let adopt_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&adopt_file)?)?;

    let signing_key = load_or_create_signing_key(&server.fixture.dir.path)?;
    let restarted_broker = Arc::new(
        McpTokenBroker::new(
            String::from("http://127.0.0.1:0/mcp"),
            signing_key,
            server.fixture.context.guest_credentials.handle(),
        )
        .with_store(Arc::clone(&server.fixture.context.store)),
    );
    assert!(
        restarted_broker
            .adopt_conversation(adopt_conv.id, &p1, ConversationKind::Manager)
            .await?
    );
    let adopted_principal = restarted_broker.authenticate_live(&adopt_cfg.token).await?;
    assert!(!adopted_principal.has_permission(McpPermission::BoardTasksRead));
    assert!(!adopted_principal.has_permission(McpPermission::BoardTasksCreate));
    assert!(!adopted_principal.has_permission(McpPermission::SchedulesManageOwn));

    server.finish().await
}

#[tokio::test]
async fn mcp_attenuation_enforces_warm_downgrade_and_live_revocation() -> Result<(), Box<dyn Error>>
{
    let server = LiveTestServer::start("beamshift-mcp-live").await?;
    let p1 = server.create_project("proj-mcp-1", "MCP P1")?;

    let owner = server
        .store()
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing seeded owner role")?;
    let (owner_link_id, _) = server.redeem_role_cookie(owner.id).await?;
    let owner_perms = server
        .store()
        .effective_role_permissions(owner.id)?
        .ok_or("missing owner permissions")?;

    let warm_conv = server.store().create_conversation(&p1)?;
    let owner_policy = McpAccessPolicy::bound(owner.id, Some(owner_link_id), owner_perms);
    let warm_file = server
        .fixture
        .context
        .mcp_auth
        .provision_manager_conversation(warm_conv.id, &p1, Some(&owner_policy))
        .await?;
    let warm_cfg: McpBridgeConfig = serde_json::from_slice(&fs::read(&warm_file)?)?;
    let initial = server
        .fixture
        .context
        .mcp_auth
        .authenticate_live(&warm_cfg.token)
        .await?;
    assert!(initial.has_permission(McpPermission::BoardTasksCreate));

    let restricted_role = server.store().create_role("mcp-board-ro")?;
    server.grant(
        restricted_role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    server.grant(
        restricted_role.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(p1.clone()),
    )?;
    let (restricted_link_id, _) = server.redeem_role_cookie(restricted_role.id).await?;

    server
        .fixture
        .context
        .manager_vms
        .record_conversation_access_binding(
            warm_conv.id,
            restricted_role.id,
            Some(restricted_link_id),
        )
        .await;
    let downgraded = server
        .fixture
        .context
        .mcp_auth
        .authenticate_live(&warm_cfg.token)
        .await?;
    assert!(downgraded.has_permission(McpPermission::BoardTasksRead));
    assert!(!downgraded.has_permission(McpPermission::BoardTasksCreate));

    server.revoke_perm(
        restricted_role.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(p1),
    )?;
    let after_revoke = server
        .fixture
        .context
        .mcp_auth
        .authenticate_live(&warm_cfg.token)
        .await?;
    assert!(!after_revoke.has_permission(McpPermission::BoardTasksRead));

    let revoked_link = server.store().revoke_access_link(restricted_link_id)?;
    assert_eq!(revoked_link.link.id, restricted_link_id);
    let revoked_auth = server
        .fixture
        .context
        .mcp_auth
        .authenticate_live(&warm_cfg.token)
        .await;
    assert!(matches!(revoked_auth, Err(McpAuthError::Revoked)));

    let mcp_call_revoked = http_request_with_headers(
        server.addr,
        "POST",
        MCP_API_PATH,
        None,
        &[("Authorization", &format!("Bearer {}", warm_cfg.token))],
        Some(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
    )
    .await?;
    assert_eq!(mcp_call_revoked.status, StatusCode::UNAUTHORIZED);

    server.finish().await
}

#[tokio::test]
async fn mcp_bindings_propagate_on_conversation_fork_and_schedule_wake()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-mcp-prop").await?;
    let p1 = server.create_project("proj-mcp-prop-1", "MCP Prop 1")?;
    let p2 = server.create_project("proj-mcp-prop-2", "MCP Prop 2")?;

    let role = server.store().create_role("mcp-fork-sched")?;
    server.grant(
        role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    server.grant(
        role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p2.clone()),
    )?;
    let (link_id, cookie) = server.redeem_role_cookie(role.id).await?;

    let src_conv = server.store().create_conversation(&p1)?;
    let fork_body = serde_json::to_string(&TransferManagerConversationRequest {
        target_project_id: p2.as_str().to_owned(),
        mode: ManagerTransferModeWire::Fork,
    })?;
    let fork_resp = http_request(
        server.addr,
        "POST",
        &format!(
            "/api/projects/{}/manager/conversations/{}/transfer",
            p1.as_str(),
            src_conv.id.as_i64()
        ),
        Some(&cookie),
        Some(&fork_body),
    )
    .await?;
    assert_eq!(fork_resp.status, StatusCode::CREATED);
    let forked: TransferManagerConversationResponse = serde_json::from_str(&fork_resp.body)?;
    let forked_binding = server
        .store()
        .get_mcp_subject_binding(
            McpSubjectKind::Conversation,
            &forked.conversation.id.to_string(),
        )?
        .ok_or("expected forked conversation MCP binding")?;
    assert_eq!(forked_binding.role_id, role.id);
    assert_eq!(forked_binding.link_id, Some(link_id));

    let sched_conv = server.store().create_conversation(&p1)?;
    server.store().set_mcp_subject_binding(
        McpSubjectKind::Schedule,
        "701",
        role.id,
        Some(link_id),
    )?;
    server
        .fixture
        .context
        .manager_vms
        .bind_conversation_from_schedule(sched_conv.id, ScheduleId::new(701))
        .await;
    let bound_from_sched = server
        .store()
        .get_mcp_subject_binding(
            McpSubjectKind::Conversation,
            &sched_conv.id.as_i64().to_string(),
        )?
        .ok_or("expected conversation binding copied from schedule")?;
    assert_eq!(bound_from_sched.role_id, role.id);

    server
        .fixture
        .context
        .manager_vms
        .bind_conversation_from_schedule(sched_conv.id, ScheduleId::new(999_999))
        .await;
    assert!(
        server
            .store()
            .get_mcp_subject_binding(
                McpSubjectKind::Conversation,
                &sched_conv.id.as_i64().to_string(),
            )?
            .is_none()
    );

    server.finish().await
}

#[tokio::test]
async fn main_router_vm_bridge_routes_reject_unauthenticated_and_browser_cookie_only_calls()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-main-bridge-auth").await?;
    let owner = server
        .store()
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing seeded owner role")?;
    let (_, owner_cookie) = server.redeem_role_cookie(owner.id).await?;

    let clipboard_copy = format!("{CLIPBOARD_API_PREFIX}{CLIPBOARD_COPY_SUBPATH}");
    let vm_files_poll = format!("{VM_FILES_API_PREFIX}{VM_FILES_POLL_SUBPATH}");
    let routes = [
        (
            "POST",
            MCP_API_PATH,
            Some(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#),
        ),
        ("GET", MCP_BOARD_EVENTS_API_PATH, None),
        ("POST", clipboard_copy.as_str(), Some("clip")),
        ("GET", vm_files_poll.as_str(), None),
    ];

    for (method, path, body) in routes {
        let no_auth = http_request(server.addr, method, path, None, body).await?;
        assert_eq!(no_auth.status, StatusCode::UNAUTHORIZED);

        let cookie_only =
            http_request(server.addr, method, path, Some(&owner_cookie), body).await?;
        assert_eq!(cookie_only.status, StatusCode::UNAUTHORIZED);
    }

    server.finish().await
}

async fn connect_ws_and_expect_hello(
    addr: SocketAddr,
    cookie: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
    Box<dyn Error>,
> {
    let mut req = format!("ws://{addr}/ws").into_client_request()?;
    let prev = req
        .headers_mut()
        .insert("Cookie", HeaderValue::from_str(cookie)?);
    assert!(prev.is_none());
    let (mut ws, _) = tokio_tungstenite::connect_async(req).await?;
    assert!(matches!(
        recv_server_message(&mut ws).await?,
        ServerMessage::Hello { .. }
    ));
    Ok(ws)
}

#[tokio::test]
async fn host_tls_endpoint_and_ws_signal_require_host_network_read() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-host-tls-auth").await?;

    let unauth = http_request(server.addr, "GET", "/api/host/tls", None, None).await?;
    assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);

    let restricted_role = server.store().create_role("no-host-network")?;
    let (_, restricted_cookie) = server.redeem_role_cookie(restricted_role.id).await?;
    let forbidden = http_request(
        server.addr,
        "GET",
        "/api/host/tls",
        Some(&restricted_cookie),
        None,
    )
    .await?;
    assert_eq!(forbidden.status, StatusCode::FORBIDDEN);

    let owner = server
        .store()
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing seeded owner role")?;
    let (_, owner_cookie) = server.redeem_role_cookie(owner.id).await?;
    let initial = fetch_host_tls_status(server.addr, &owner_cookie).await?;
    assert!(!initial.tls_enabled);
    assert_eq!(initial.tailscale_issue, None);

    let net_role = server.store().create_role("host-network-reader")?;
    server.grant(
        net_role.id,
        Permission::HostNetworkRead,
        PermissionScope::Global,
    )?;
    let (_, net_cookie) = server.redeem_role_cookie(net_role.id).await?;
    let net_initial = fetch_host_tls_status(server.addr, &net_cookie).await?;
    assert_eq!(net_initial.tailscale_issue, None);

    let mut restricted_ws = connect_ws_and_expect_hello(server.addr, &restricted_cookie).await?;
    let mut allowed_ws = connect_ws_and_expect_hello(server.addr, &net_cookie).await?;

    let mock_dir = std::env::temp_dir().join(format!("beamshift-host-tls-sock-{}", Uuid::new_v4()));
    fs::create_dir_all(&mock_dir)?;
    let socket_path = mock_dir.join("tailscaled.sock");
    let cert_response = Arc::new(tokio::sync::Mutex::new((
        StatusCode::FORBIDDEN,
        String::from("access denied"),
    )));
    let mock_shutdown = CancellationToken::new();
    let mock_task =
        spawn_mock_tailscale_localapi(&socket_path, Arc::clone(&cert_response), &mock_shutdown)?;

    let fallback_config = crate::tls::prepare_server_config(&mock_dir, [127, 0, 0, 1].into())?;
    let failed_probe = probe_tailscale_tls_handshake(
        &socket_path,
        Arc::clone(&fallback_config),
        Arc::clone(&server.fixture.context.host_tls),
        "box.tailnet.ts.net",
        None,
    )
    .await?;
    assert!(!failed_probe);

    assert_eq!(
        recv_server_message(&mut allowed_ws).await?,
        ServerMessage::Changed {
            topic: WireTopic::HostTls
        }
    );

    let ping_text = serde_json::to_string(&ClientMessage::Ping { seq: 42 })?;
    restricted_ws
        .send(WsMessage::Text(ping_text.into()))
        .await?;
    assert_eq!(
        recv_server_message(&mut restricted_ws).await?,
        ServerMessage::Pong { seq: 42 }
    );

    let parsed = fetch_host_tls_status(server.addr, &net_cookie).await?;
    assert_eq!(
        parsed.tailscale_issue.as_ref().map(|issue| issue.kind),
        Some(beamshift_contracts::TailscaleTlsIssueKindWire::CertPermissionDenied)
    );

    let (ca_der, cert_bundle_pem) = make_tailscale_test_cert("box.tailnet.ts.net")?;
    *cert_response.lock().await = (StatusCode::OK, cert_bundle_pem);

    let succeeded_probe = probe_tailscale_tls_handshake(
        &socket_path,
        fallback_config,
        Arc::clone(&server.fixture.context.host_tls),
        "box.tailnet.ts.net",
        Some(ca_der),
    )
    .await?;
    assert!(succeeded_probe);

    assert_eq!(
        recv_server_message(&mut allowed_ws).await?,
        ServerMessage::Changed {
            topic: WireTopic::HostTls
        }
    );
    let cleared = fetch_host_tls_status(server.addr, &net_cookie).await?;
    assert_eq!(cleared.tailscale_issue, None);

    mock_shutdown.cancel();
    mock_task.await?;
    fs::remove_dir_all(&mock_dir)?;

    server.finish().await
}

async fn fetch_host_tls_status(
    addr: SocketAddr,
    cookie: &str,
) -> Result<beamshift_contracts::HostTlsStatusDto, Box<dyn Error>> {
    let response = http_request(addr, "GET", "/api/host/tls", Some(cookie), None).await?;
    assert_eq!(response.status, StatusCode::OK);
    assert_eq!(response.header("cache-control"), Some("no-store"));
    Ok(serde_json::from_str(&response.body)?)
}

async fn probe_tailscale_tls_handshake(
    socket_path: &std::path::Path,
    fallback_config: Arc<rustls::ServerConfig>,
    host_tls: Arc<crate::tls::TailscaleTlsState>,
    domain: &str,
    trusted_ca: Option<rustls::pki_types::CertificateDer<'static>>,
) -> Result<bool, Box<dyn Error>> {
    let tls_shutdown = CancellationToken::new();
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let tls_addr = listener.local_addr()?;
    let resolver = crate::tls::TailscaleTlsResolver::new(
        crate::tls::TailscaleSocketConfig {
            path: socket_path.to_path_buf(),
            explicit: true,
        },
        host_tls,
        tls_shutdown.clone(),
    );
    let (handoff_tx, handoff_rx) = beamshift_server::control::TcpListenerHandoff::pair();
    let tls_task = tokio::spawn(crate::tls::serve_with_handoff(
        listener,
        fallback_config,
        resolver,
        axum::Router::new(),
        tls_shutdown.clone(),
        handoff_rx,
        None,
    ));
    drop(handoff_tx);

    let mut roots = rustls::RootCertStore::empty();
    if let Some(ca_der) = trusted_ca {
        roots.add(ca_der)?;
    }
    let client_config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()?
    .with_root_certificates(roots)
    .with_no_client_auth();
    let connector = tokio_rustls::TlsConnector::from(Arc::new(client_config));
    let handshake = connector
        .connect(
            rustls::pki_types::ServerName::try_from(domain.to_owned())?,
            TcpStream::connect(tls_addr).await?,
        )
        .await;
    let succeeded = handshake.is_ok();
    drop(handshake);

    tls_shutdown.cancel();
    tls_task.await?;
    Ok(succeeded)
}

fn spawn_mock_tailscale_localapi(
    socket_path: &std::path::Path,
    cert_response: Arc<tokio::sync::Mutex<(StatusCode, String)>>,
    shutdown: &CancellationToken,
) -> Result<JoinHandle<()>, Box<dyn Error>> {
    use axum::routing::get;
    use hyper::server::conn::http1;
    use hyper_util::rt::TokioIo;
    use hyper_util::service::TowerToHyperService;

    let listener = tokio::net::UnixListener::bind(socket_path)?;
    let router = axum::Router::new()
        .route(
            "/localapi/v0/status",
            get(|| async {
                (
                    StatusCode::OK,
                    r#"{"BackendState":"Running","CertDomains":["box.tailnet.ts.net"]}"#,
                )
            }),
        )
        .route(
            "/localapi/v0/cert/{domain}",
            get(move || {
                let cert_response = Arc::clone(&cert_response);
                async move { cert_response.lock().await.clone() }
            }),
        );
    let task_shutdown = shutdown.clone();
    Ok(tokio::spawn(async move {
        loop {
            tokio::select! {
                () = task_shutdown.cancelled() => break,
                accepted = listener.accept() => {
                    let Ok((stream, _)) = accepted else {
                        break;
                    };
                    let app = router.clone();
                    if let Err(err) = http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), TowerToHyperService::new(app))
                        .await
                    {
                        eprintln!("mock LocalAPI connection ended: {err}");
                    }
                }
            }
        }
    }))
}

fn make_tailscale_test_cert(
    domain: &str,
) -> Result<(rustls::pki_types::CertificateDer<'static>, String), Box<dyn Error>> {
    let now = time::OffsetDateTime::now_utc();
    let key = rcgen::KeyPair::generate_for(&rcgen::PKCS_ECDSA_P256_SHA256)?;
    let mut params = rcgen::CertificateParams::new(vec![domain.to_owned()])?;
    params.key_usages = vec![rcgen::KeyUsagePurpose::DigitalSignature];
    params.extended_key_usages = vec![rcgen::ExtendedKeyUsagePurpose::ServerAuth];
    params.not_before = now - time::Duration::hours(1);
    params.not_after = now + time::Duration::days(60);
    let cert = params.self_signed(&key)?;
    let bundle_pem = format!("{}\n{}", cert.pem(), key.serialize_pem());
    Ok((cert.der().clone(), bundle_pem))
}

struct LiveVmRegistryEntryGuard {
    path: std::path::PathBuf,
}

impl LiveVmRegistryEntryGuard {
    fn create(vm_id: &str, project_path: &std::path::Path) -> Result<Self, Box<dyn Error>> {
        let base = std::env::var_os("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::var_os("HOME")
                    .filter(|value| !value.is_empty())
                    .map(|home| std::path::PathBuf::from(home).join(".local/share"))
            })
            .ok_or("cannot resolve isolated-vm registry base directory")?;
        let registry_dir = base.join("isolated-vm/vms");
        fs::create_dir_all(&registry_dir)?;
        let path = registry_dir.join(format!("{vm_id}.json"));
        let payload = serde_json::json!({
            "id": vm_id,
            "pid": std::process::id(),
            "project_path": project_path.to_string_lossy(),
            "entrypoint": "bash"
        });
        fs::write(&path, payload.to_string())?;
        Ok(Self { path })
    }
}

impl Drop for LiveVmRegistryEntryGuard {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_file(&self.path)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("failed to remove test VM registry file: {err}");
        }
    }
}

#[tokio::test]
async fn unassigned_vm_stop_requires_host_vms_stop_with_oracle_parity() -> Result<(), Box<dyn Error>>
{
    let server = LiveTestServer::start("beamshift-unassigned-vm-stop").await?;
    let p1 = server.create_project("proj-unassigned-check", "Unassigned Check")?;
    let unassigned_dir = server.fixture.dir.path.join("untracked-external-workdir");
    fs::create_dir_all(&unassigned_dir)?;

    let vm_id = format!("vm-unassigned-{}", Uuid::new_v4().simple());
    let _entry_guard = LiveVmRegistryEntryGuard::create(&vm_id, &unassigned_dir)?;

    let restricted_role = server.store().create_role("no-host-vms-stop")?;
    server.grant(
        restricted_role.id,
        Permission::HostDashboardRead,
        PermissionScope::Global,
    )?;
    server.grant(
        restricted_role.id,
        Permission::ProjectVmStop,
        PermissionScope::Project(p1),
    )?;
    let (_, restricted_cookie) = server.redeem_role_cookie(restricted_role.id).await?;

    let denied_unassigned = http_request(
        server.addr,
        "POST",
        &format!("/api/vms/{vm_id}/stop"),
        Some(&restricted_cookie),
        None,
    )
    .await?;
    let denied_missing = http_request(
        server.addr,
        "POST",
        "/api/vms/vm-not-running-at-all/stop",
        Some(&restricted_cookie),
        None,
    )
    .await?;
    assert_eq!(denied_unassigned.status, StatusCode::NOT_FOUND);
    assert_eq!(denied_missing.status, StatusCode::NOT_FOUND);
    assert_eq!(denied_unassigned.body, denied_missing.body);

    let host_stop_role = server.store().create_role("host-vms-stopper")?;
    server.grant(
        host_stop_role.id,
        Permission::HostVmsStop,
        PermissionScope::Global,
    )?;
    let (_, host_stop_cookie) = server.redeem_role_cookie(host_stop_role.id).await?;

    let missing_with_perm = http_request(
        server.addr,
        "POST",
        "/api/vms/vm-not-running-at-all/stop",
        Some(&host_stop_cookie),
        None,
    )
    .await?;
    assert_eq!(missing_with_perm.status, StatusCode::NOT_FOUND);

    let (mut bus_rx, _) = server.fixture.context.bus.attach(None);
    let stopped = http_request(
        server.addr,
        "POST",
        &format!("/api/vms/{vm_id}/stop"),
        Some(&host_stop_cookie),
        None,
    )
    .await?;
    assert_eq!(stopped.status, StatusCode::OK);

    let mut saw_host_dashboard_tabs = false;
    while let Ok(envelope) = bus_rx.try_recv() {
        if envelope.event == ChangeSignal::scoped(ChangeTopic::Tabs, ChangeScope::HostDashboard) {
            saw_host_dashboard_tabs = true;
        }
    }
    assert!(saw_host_dashboard_tabs);

    server.finish().await
}

#[tokio::test]
async fn board_top_level_gatekeeping_transitions_require_project_board_decide()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-board-decide-gates").await?;
    let p1 = server.create_project("proj-board-decide", "Board Decide Project")?;

    let writer_role = server.store().create_role("p1-board-write-only")?;
    server.grant(
        writer_role.id,
        Permission::ProjectBoardWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, writer_cookie) = server.redeem_role_cookie(writer_role.id).await?;

    let (recorded_id, ready_id, done_id) =
        assert_board_writer_gatekeeping_rules(&server, &p1, &writer_cookie).await?;
    assert_board_decider_gatekeeping_rules(&server, &p1, recorded_id, ready_id, done_id).await?;

    server.finish().await
}

async fn assert_board_writer_gatekeeping_rules(
    server: &LiveTestServer,
    p1: &ProjectId,
    writer_cookie: &str,
) -> Result<(i64, i64, i64), Box<dyn Error>> {
    let tasks_url = format!("/api/projects/{}/tasks", p1.as_str());
    let create_recorded = http_request(
        server.addr,
        "POST",
        &tasks_url,
        Some(writer_cookie),
        Some(r#"{"title":"Recorded Top Level"}"#),
    )
    .await?;
    assert_eq!(create_recorded.status, StatusCode::CREATED);
    let recorded: beamshift_contracts::TaskRecord = serde_json::from_str(&create_recorded.body)?;

    for status in ["ready", "in_progress", "in_review", "done"] {
        let denied = http_request(
            server.addr,
            "POST",
            &tasks_url,
            Some(writer_cookie),
            Some(&format!(r#"{{"title":"Skip Gate","status":"{status}"}}"#)),
        )
        .await?;
        assert_eq!(denied.status, StatusCode::FORBIDDEN);
    }

    assert_task_patch_status(
        server.addr,
        writer_cookie,
        recorded.id,
        r#"{"status":"ready"}"#,
        StatusCode::FORBIDDEN,
    )
    .await?;

    let ready_task = seed_top_level_task(server.store(), p1, "Approved Ready", TaskStatus::Ready)?;
    let ready_id = ready_task.id.as_i64();
    assert_task_patch_status(
        server.addr,
        writer_cookie,
        ready_id,
        r#"{"status":"in_progress"}"#,
        StatusCode::OK,
    )
    .await?;

    assert_subtask_promotion_rules(server.addr, &tasks_url, writer_cookie, ready_id).await?;

    assert_task_patch_status(
        server.addr,
        writer_cookie,
        ready_id,
        r#"{"status":"in_review"}"#,
        StatusCode::OK,
    )
    .await?;
    assert_task_patch_status(
        server.addr,
        writer_cookie,
        ready_id,
        r#"{"status":"recorded"}"#,
        StatusCode::FORBIDDEN,
    )
    .await?;
    assert_task_patch_status(
        server.addr,
        writer_cookie,
        ready_id,
        r#"{"status":"done"}"#,
        StatusCode::FORBIDDEN,
    )
    .await?;

    let done_task = seed_top_level_task(server.store(), p1, "Already Done", TaskStatus::Done)?;
    let done_id = done_task.id.as_i64();
    assert_task_patch_status(
        server.addr,
        writer_cookie,
        done_id,
        r#"{"status":"ready"}"#,
        StatusCode::FORBIDDEN,
    )
    .await?;

    Ok((recorded.id, ready_id, done_id))
}

async fn assert_subtask_promotion_rules(
    addr: SocketAddr,
    tasks_url: &str,
    writer_cookie: &str,
    parent_id: i64,
) -> Result<(), Box<dyn Error>> {
    let create_active = http_request(
        addr,
        "POST",
        tasks_url,
        Some(writer_cookie),
        Some(&format!(
            r#"{{"title":"Active Subtask","parent_task_id":{parent_id}}}"#
        )),
    )
    .await?;
    assert_eq!(create_active.status, StatusCode::CREATED);
    let active: beamshift_contracts::TaskRecord = serde_json::from_str(&create_active.body)?;
    assert_task_patch_status(
        addr,
        writer_cookie,
        active.id,
        r#"{"status":"in_progress"}"#,
        StatusCode::OK,
    )
    .await?;
    assert_task_patch_status(
        addr,
        writer_cookie,
        active.id,
        r#"{"parent_task_id":null}"#,
        StatusCode::FORBIDDEN,
    )
    .await?;
    assert_task_patch_status(
        addr,
        writer_cookie,
        active.id,
        r#"{"status":"done"}"#,
        StatusCode::OK,
    )
    .await?;

    let create_unstarted = http_request(
        addr,
        "POST",
        tasks_url,
        Some(writer_cookie),
        Some(&format!(
            r#"{{"title":"Unstarted Subtask","parent_task_id":{parent_id}}}"#
        )),
    )
    .await?;
    assert_eq!(create_unstarted.status, StatusCode::CREATED);
    let unstarted: beamshift_contracts::TaskRecord = serde_json::from_str(&create_unstarted.body)?;
    assert_task_patch_status(
        addr,
        writer_cookie,
        unstarted.id,
        r#"{"parent_task_id":null,"status":"ready"}"#,
        StatusCode::FORBIDDEN,
    )
    .await?;
    assert_task_patch_status(
        addr,
        writer_cookie,
        unstarted.id,
        r#"{"parent_task_id":null}"#,
        StatusCode::OK,
    )
    .await?;
    Ok(())
}

async fn assert_board_decider_gatekeeping_rules(
    server: &LiveTestServer,
    p1: &ProjectId,
    recorded_id: i64,
    ready_id: i64,
    done_id: i64,
) -> Result<(), Box<dyn Error>> {
    let decider_role = server.store().create_role("p1-board-decider-only")?;
    server.grant(
        decider_role.id,
        Permission::ProjectBoardDecide,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, decider_cookie) = server.redeem_role_cookie(decider_role.id).await?;

    let created = http_request(
        server.addr,
        "POST",
        &format!("/api/projects/{}/tasks", p1.as_str()),
        Some(&decider_cookie),
        Some(r#"{"title":"Decider Created Ready","status":"ready"}"#),
    )
    .await?;
    assert_eq!(created.status, StatusCode::CREATED);

    for (task_id, body) in [
        (recorded_id, r#"{"status":"ready"}"#),
        (ready_id, r#"{"status":"done"}"#),
        (done_id, r#"{"status":"in_progress"}"#),
        (recorded_id, r#"{"status":"recorded"}"#),
    ] {
        assert_task_patch_status(server.addr, &decider_cookie, task_id, body, StatusCode::OK)
            .await?;
    }
    Ok(())
}

fn seed_top_level_task(
    store: &SqliteStore,
    project_id: &ProjectId,
    title: &str,
    status: TaskStatus,
) -> Result<beamshift_core::board::Task, Box<dyn Error>> {
    Ok(store.create_task(
        &NewTask {
            project_id: project_id.clone(),
            milestone_id: None,
            parent_task_id: None,
            title: title.to_owned(),
            description: String::new(),
            status: Some(status),
            track: None,
            task_type: None,
        },
        None,
    )?)
}

async fn assert_task_patch_status(
    addr: SocketAddr,
    cookie: &str,
    task_id: i64,
    body: &str,
    expected: StatusCode,
) -> Result<(), Box<dyn Error>> {
    let resp = http_request(
        addr,
        "PATCH",
        &format!("/api/tasks/{task_id}"),
        Some(cookie),
        Some(body),
    )
    .await?;
    assert_eq!(resp.status, expected);
    Ok(())
}

#[tokio::test]
async fn websocket_observes_external_sqlite_permission_mutations_without_http_requests()
-> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-ws-data-version").await?;
    let p1 = server.create_project("proj-ws-ext", "WS External Mutation")?;

    let role = server.store().create_role("ws-ext-reader")?;
    server.grant(
        role.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, cookie) = server.redeem_role_cookie(role.id).await?;
    let mut ws = connect_ws_and_expect_hello(server.addr, &cookie).await?;

    server
        .fixture
        .context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Board, p1.clone()));
    assert_eq!(
        recv_non_access_server_message(&mut ws).await?,
        ServerMessage::Changed {
            topic: WireTopic::Board,
        }
    );

    let external_store = SqliteStore::open(&server.fixture.dir.path)?;
    let revoke_entry = external_store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role.id,
        scope: PermissionScope::Project(p1.clone()),
        permission: Permission::ProjectBoardRead,
        event_type: LedgerEventType::Revoked,
        actor_link_id: None,
    })?;
    assert_eq!(revoke_entry.event_type, LedgerEventType::Revoked);

    server
        .fixture
        .context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Board, p1.clone()));
    let ping_after_revoke = serde_json::to_string(&ClientMessage::Ping { seq: 77 })?;
    ws.send(WsMessage::Text(ping_after_revoke.into())).await?;
    assert_eq!(
        recv_server_message(&mut ws).await?,
        ServerMessage::Pong { seq: 77 }
    );

    let grant_entry = external_store.append_permission_event(&AppendPermissionEventSpec {
        role_id: role.id,
        scope: PermissionScope::Project(p1.clone()),
        permission: Permission::ProjectBoardRead,
        event_type: LedgerEventType::Granted,
        actor_link_id: None,
    })?;
    assert_eq!(grant_entry.event_type, LedgerEventType::Granted);

    server
        .fixture
        .context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Board, p1));
    assert_eq!(
        recv_server_message(&mut ws).await?,
        ServerMessage::Changed {
            topic: WireTopic::Board,
        }
    );

    drop(external_store);
    server.finish().await
}

#[tokio::test]
async fn list_vms_omits_host_shell_without_project_shell_local() -> Result<(), Box<dyn Error>> {
    let server = LiveTestServer::start("beamshift-vms-host-shell").await?;
    let p1 = server.create_project("proj-vms-sh-1", "VM Shell 1")?;
    let p2 = server.create_project("proj-vms-sh-2", "VM Shell 2")?;

    let role = server.store().create_role("vm-reader-no-shell")?;
    server.grant(
        role.id,
        Permission::ProjectVmRead,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, cookie) = server.redeem_role_cookie(role.id).await?;

    let all_without_shell =
        http_request(server.addr, "GET", "/api/vms", Some(&cookie), None).await?;
    assert_eq!(all_without_shell.status, StatusCode::OK);
    let catalog: beamshift_contracts::VmCatalogResponse =
        serde_json::from_str(&all_without_shell.body)?;
    assert_eq!(catalog.host_shell, None);

    let p1_without_shell = http_request(
        server.addr,
        "GET",
        &format!("/api/vms?project_id={}", p1.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(p1_without_shell.status, StatusCode::OK);
    let p1_catalog: beamshift_contracts::VmCatalogResponse =
        serde_json::from_str(&p1_without_shell.body)?;
    assert_eq!(p1_catalog.host_shell, None);

    server.grant(
        role.id,
        Permission::ProjectShellLocal,
        PermissionScope::Project(p2),
    )?;
    let p1_still_no_shell = http_request(
        server.addr,
        "GET",
        &format!("/api/vms?project_id={}", p1.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(p1_still_no_shell.status, StatusCode::OK);
    let p1_catalog_after_p2: beamshift_contracts::VmCatalogResponse =
        serde_json::from_str(&p1_still_no_shell.body)?;
    assert_eq!(p1_catalog_after_p2.host_shell, None);

    let all_with_p2_shell =
        http_request(server.addr, "GET", "/api/vms", Some(&cookie), None).await?;
    assert_eq!(all_with_p2_shell.status, StatusCode::OK);
    let all_catalog_after_p2: beamshift_contracts::VmCatalogResponse =
        serde_json::from_str(&all_with_p2_shell.body)?;
    assert!(all_catalog_after_p2.host_shell.is_some());

    server.grant(
        role.id,
        Permission::ProjectShellLocal,
        PermissionScope::Project(p1.clone()),
    )?;
    let p1_with_shell = http_request(
        server.addr,
        "GET",
        &format!("/api/vms?project_id={}", p1.as_str()),
        Some(&cookie),
        None,
    )
    .await?;
    assert_eq!(p1_with_shell.status, StatusCode::OK);
    let p1_catalog_with_shell: beamshift_contracts::VmCatalogResponse =
        serde_json::from_str(&p1_with_shell.body)?;
    assert!(p1_catalog_with_shell.host_shell.is_some());

    server.finish().await
}

async fn seed_scratch_test_cookies(
    server: &LiveTestServer,
) -> Result<(beamshift_contracts::HarnessId, String, String), Box<dyn Error>> {
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};

    let pi = beamshift_contracts::HarnessId::parse("pi")?;
    let seeded = server.store().replace_harness_models_if_allowed(
        &pi,
        CatalogWriteGate::Unconditional,
        &[CatalogModel {
            harness: pi.clone(),
            id: String::from("pi-fast"),
            name: String::from("Pi Fast"),
            provider: None,
            context: Some(String::from("128k")),
            default_effort: beamshift_core::ledger::ReasoningEffort::Medium,
            supported_efforts: vec![
                beamshift_core::ledger::ReasoningEffort::Low,
                beamshift_core::ledger::ReasoningEffort::Medium,
                beamshift_core::ledger::ReasoningEffort::High,
            ],
        }],
    )?;
    assert!(seeded);

    let scratch_role = server.store().create_role("scratch-user")?;
    server.grant(
        scratch_role.id,
        Permission::HostScratchUse,
        PermissionScope::Global,
    )?;
    let (_, scratch_cookie) = server.redeem_role_cookie(scratch_role.id).await?;

    let no_scratch_role = server.store().create_role("no-scratch-user")?;
    let p1 = server.create_project("proj-no-scratch", "No Scratch")?;
    server.grant(
        no_scratch_role.id,
        Permission::ProjectVmUse,
        PermissionScope::Project(p1),
    )?;
    let (_, forbidden_cookie) = server.redeem_role_cookie(no_scratch_role.id).await?;
    Ok((pi, scratch_cookie, forbidden_cookie))
}

async fn create_and_fetch_scratch_conversation(
    addr: SocketAddr,
    scratch_cookie: &str,
) -> Result<(i64, std::path::PathBuf), Box<dyn Error>> {
    use beamshift_contracts::ManagerConversationResponse;

    let created_resp = http_request(
        addr,
        "POST",
        "/api/scratch/conversations",
        Some(scratch_cookie),
        Some("{}"),
    )
    .await?;
    assert_eq!(created_resp.status, StatusCode::CREATED);
    let created_payload: beamshift_contracts::CreateManagerConversationResponse =
        serde_json::from_str(&created_resp.body)?;
    let created = created_payload.conversation;
    assert_eq!(created.project_id, None);
    let scratch_meta = created
        .scratch
        .as_ref()
        .ok_or("scratch conversation should include scratch summary")?;
    let scratch_dir = std::path::PathBuf::from(&scratch_meta.path);
    assert!(scratch_dir.is_dir());

    let snapshot_resp = http_request(
        addr,
        "GET",
        &format!("/api/scratch/conversation?conversation_id={}", created.id),
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(snapshot_resp.status, StatusCode::OK);
    let snapshot: ManagerConversationResponse = serde_json::from_str(&snapshot_resp.body)?;
    assert_eq!(
        snapshot.active_conversation.as_ref().map(|conv| conv.id),
        Some(created.id)
    );
    assert_eq!(
        snapshot
            .active_conversation
            .as_ref()
            .and_then(|conv| conv.project_id.as_deref()),
        None
    );
    assert!(
        snapshot
            .conversations
            .iter()
            .any(|conv| conv.id == created.id)
    );
    Ok((created.id, scratch_dir))
}

async fn exercise_scratch_conversation_messages_and_settings(
    addr: SocketAddr,
    scratch_cookie: &str,
    pi: &beamshift_contracts::HarnessId,
) -> Result<(i64, std::path::PathBuf, String), Box<dyn Error>> {
    use beamshift_contracts::{
        RenameManagerConversationRequest, SendManagerMessageRequest, SendManagerMessageResponse,
        UpdateManagerSettingsRequest,
    };

    let (conv_id, scratch_dir) =
        create_and_fetch_scratch_conversation(addr, scratch_cookie).await?;

    let rename_body = serde_json::to_string(&RenameManagerConversationRequest {
        title: String::from("Quick experiment"),
    })?;
    let rename_resp = http_request(
        addr,
        "PATCH",
        &format!("/api/scratch/conversations/{conv_id}/title"),
        Some(scratch_cookie),
        Some(&rename_body),
    )
    .await?;
    assert_eq!(rename_resp.status, StatusCode::OK);

    let settings_body = serde_json::to_string(&UpdateManagerSettingsRequest {
        harness: pi.clone(),
        model: String::from("pi-fast"),
        reasoning_effort: beamshift_contracts::ReasoningEffortLevel::High,
    })?;
    let settings_resp = http_request(
        addr,
        "PATCH",
        &format!("/api/scratch/conversations/{conv_id}/settings"),
        Some(scratch_cookie),
        Some(&settings_body),
    )
    .await?;
    assert_eq!(settings_resp.status, StatusCode::OK);

    let send_body = serde_json::to_string(&SendManagerMessageRequest {
        conversation_id: Some(conv_id),
        content: String::from("Hello scratch agent"),
        attachment_ids: Vec::new(),
        harness: Some(pi.clone()),
        model: Some(String::from("pi-fast")),
        reasoning_effort: Some(beamshift_contracts::ReasoningEffortLevel::Medium),
        delivery_mode: beamshift_contracts::MessageDeliveryMode::Queue,
        draft_target_id: None,
        draft_revision: None,
    })?;
    let send_resp = http_request(
        addr,
        "POST",
        &format!("/api/scratch/conversations/{conv_id}/messages"),
        Some(scratch_cookie),
        Some(&send_body),
    )
    .await?;
    assert_eq!(send_resp.status, StatusCode::CREATED);
    let sent: SendManagerMessageResponse = serde_json::from_str(&send_resp.body)?;
    assert_eq!(sent.conversation_id, conv_id);

    let stop_turn_resp = http_request(
        addr,
        "POST",
        &format!("/api/scratch/conversations/{conv_id}/stop"),
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(stop_turn_resp.status, StatusCode::OK);
    Ok((conv_id, scratch_dir, send_body))
}

async fn exercise_scratch_drafts_and_attachments(
    addr: SocketAddr,
    scratch_cookie: &str,
    conv_id: i64,
) -> Result<String, Box<dyn Error>> {
    use beamshift_contracts::{
        DraftScopeKindWire, GetServerDraftResponse, PutServerDraftRequest, PutServerDraftResponse,
    };

    let put_draft_body = serde_json::to_string(&PutServerDraftRequest {
        scope_kind: DraftScopeKindWire::ScratchChat,
        target_id: conv_id.to_string(),
        body: String::from("draft scratch note"),
        title: None,
        attachment_ids: Vec::new(),
        quotes: Vec::new(),
        expected_revision: None,
    })?;
    let put_draft_resp = http_request(
        addr,
        "PUT",
        "/api/scratch/drafts",
        Some(scratch_cookie),
        Some(&put_draft_body),
    )
    .await?;
    assert_eq!(put_draft_resp.status, StatusCode::OK);
    let saved_draft: PutServerDraftResponse = serde_json::from_str(&put_draft_resp.body)?;
    let saved_draft_dto = saved_draft
        .draft
        .as_ref()
        .ok_or("saved scratch draft response should contain draft")?;
    assert_eq!(saved_draft_dto.project_id, None);
    assert_eq!(saved_draft_dto.scope_kind, DraftScopeKindWire::ScratchChat);

    let get_draft_resp = http_request(
        addr,
        "GET",
        &format!("/api/scratch/drafts?scope_kind=scratch_chat&target_id={conv_id}"),
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(get_draft_resp.status, StatusCode::OK);
    let loaded_draft: GetServerDraftResponse = serde_json::from_str(&get_draft_resp.body)?;
    assert_eq!(
        loaded_draft.draft.as_ref().map(|d| d.body.as_str()),
        Some("draft scratch note")
    );

    let upload_resp = http_request_with_headers(
        addr,
        "POST",
        "/api/scratch/attachments",
        Some(scratch_cookie),
        &[
            (ATTACHMENT_FILENAME_HEADER, "scratch.txt"),
            ("Content-Type", "text/plain"),
        ],
        Some("scratch attachment bytes"),
    )
    .await?;
    assert_eq!(upload_resp.status, StatusCode::OK);
    let uploaded: ManagerAttachmentUploadResponse = serde_json::from_str(&upload_resp.body)?;

    let fetch_att_resp = http_request(
        addr,
        "GET",
        &format!("/api/scratch/attachments/{}", uploaded.id),
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(fetch_att_resp.status, StatusCode::OK);
    assert_eq!(fetch_att_resp.body, "scratch attachment bytes");

    let delete_att_resp = http_request(
        addr,
        "DELETE",
        &format!("/api/scratch/attachments/{}", uploaded.id),
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(delete_att_resp.status, StatusCode::NO_CONTENT);
    Ok(put_draft_body)
}

type ForbiddenRequest = (&'static str, String, Option<String>);

fn forbidden_scratch_conversation_requests(
    conv_id: i64,
    send_body: &str,
) -> Result<Vec<ForbiddenRequest>, Box<dyn Error>> {
    use beamshift_contracts::{
        ForkManagerContinuationKind, ForkManagerContinuationRequest, HarnessId,
        ReasoningEffortLevel, RecoverManagerTurnMode, RecoverManagerTurnRequest,
        RenameManagerConversationRequest, SendSlashCommandRequest, UpdateManagerSettingsRequest,
    };

    let cmd_body = serde_json::to_string(&SendSlashCommandRequest {
        conversation_id: Some(conv_id),
        name: String::from("compact"),
        args: String::new(),
        harness: None,
        model: None,
        reasoning_effort: None,
    })?;
    let fork_body = serde_json::to_string(&ForkManagerContinuationRequest {
        kind: ForkManagerContinuationKind::NewThread {
            up_to_block_id: None,
            content: None,
        },
        harness: None,
        model: None,
        reasoning_effort: None,
    })?;
    let settings_body = serde_json::to_string(&UpdateManagerSettingsRequest {
        harness: HarnessId::parse("pi")?,
        model: String::from("pi-fast"),
        reasoning_effort: ReasoningEffortLevel::Medium,
    })?;
    let recover_body = serde_json::to_string(&RecoverManagerTurnRequest {
        mode: RecoverManagerTurnMode::Retry,
        target_block_id: 1,
    })?;
    let title_body = serde_json::to_string(&RenameManagerConversationRequest {
        title: String::from("Denied"),
    })?;
    let base = format!("/api/scratch/conversations/{conv_id}");
    Ok(vec![
        ("GET", "/api/scratch/conversation".to_owned(), None),
        (
            "POST",
            "/api/scratch/conversations".to_owned(),
            Some("{}".to_owned()),
        ),
        (
            "POST",
            format!("{base}/messages"),
            Some(send_body.to_owned()),
        ),
        ("POST", format!("{base}/commands"), Some(cmd_body)),
        ("POST", format!("{base}/stop"), None),
        ("POST", format!("{base}/fork"), Some(fork_body)),
        ("PATCH", format!("{base}/settings"), Some(settings_body)),
        ("DELETE", format!("{base}/queue/1"), None),
        ("POST", format!("{base}/queue/1/steer"), None),
        ("GET", format!("{base}/blocks?before_block_id=100"), None),
        ("GET", format!("{base}/tail"), None),
        ("POST", format!("{base}/recover"), Some(recover_body)),
        ("PATCH", format!("{base}/title"), Some(title_body)),
        ("POST", format!("{base}/title/regenerate"), None),
        ("DELETE", base, None),
    ])
}

fn forbidden_scratch_aux_requests(conv_id: i64, put_draft_body: &str) -> Vec<ForbiddenRequest> {
    let att_id = Uuid::new_v4();
    vec![
        (
            "POST",
            "/api/scratch/attachments".to_owned(),
            Some("payload".to_owned()),
        ),
        ("GET", format!("/api/scratch/attachments/{att_id}"), None),
        ("DELETE", format!("/api/scratch/attachments/{att_id}"), None),
        (
            "GET",
            format!("/api/scratch/conversations/{conv_id}/attachments/sample.txt"),
            None,
        ),
        (
            "GET",
            format!("/api/scratch/conversations/{conv_id}/files/report.txt"),
            None,
        ),
        (
            "GET",
            format!("/api/scratch/drafts?scope_kind=scratch_chat&target_id={conv_id}"),
            None,
        ),
        (
            "PUT",
            "/api/scratch/drafts".to_owned(),
            Some(put_draft_body.to_owned()),
        ),
        (
            "DELETE",
            format!("/api/scratch/drafts?scope_kind=scratch_chat&target_id={conv_id}"),
            None,
        ),
    ]
}

async fn assert_scratch_routes_forbidden_without_permission(
    addr: SocketAddr,
    forbidden_cookie: &str,
    conv_id: i64,
    send_body: &str,
    put_draft_body: &str,
) -> Result<(), Box<dyn Error>> {
    for (method, path, body) in forbidden_scratch_conversation_requests(conv_id, send_body)?
        .into_iter()
        .chain(forbidden_scratch_aux_requests(conv_id, put_draft_body))
    {
        let forbidden =
            http_request(addr, method, &path, Some(forbidden_cookie), body.as_deref()).await?;
        assert_eq!(
            forbidden.status,
            StatusCode::FORBIDDEN,
            "expected 403 for {method} {path}"
        );
    }

    let mut dictate_req =
        format!("ws://{addr}/ws/manager/dictate?scope_kind=scratch_chat&target_id={conv_id}")
            .into_client_request()?;
    assert!(
        dictate_req
            .headers_mut()
            .insert("Cookie", HeaderValue::from_str(forbidden_cookie)?)
            .is_none()
    );
    let dictate_err = tokio_tungstenite::connect_async(dictate_req)
        .await
        .err()
        .ok_or("expected scratch dictation websocket without permission to fail")?;
    assert!(
        matches!(
            dictate_err,
            tokio_tungstenite::tungstenite::Error::Http(ref response)
                if response.status() == StatusCode::FORBIDDEN
        ),
        "expected HTTP 403 on scratch dictate WS, got {dictate_err:?}"
    );
    Ok(())
}

async fn assert_scratch_fork_copies_files_and_serves_them(
    addr: SocketAddr,
    scratch_cookie: &str,
    conv_id: i64,
    scratch_dir: &std::path::Path,
) -> Result<(), Box<dyn Error>> {
    use std::os::unix::fs::symlink;

    use beamshift_contracts::{
        ForkManagerContinuationKind, ForkManagerContinuationRequest,
        ForkManagerConversationResponse,
    };

    fs::create_dir_all(scratch_dir.join("out"))?;
    fs::write(scratch_dir.join("out/report.html"), "<p>scratch report</p>")?;
    symlink("/etc/hosts", scratch_dir.join("escape-hosts"))?;

    let serve_parent = http_request(
        addr,
        "GET",
        &format!("/api/scratch/conversations/{conv_id}/files/out/report.html"),
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(serve_parent.status, StatusCode::OK);
    assert_eq!(serve_parent.body, "<p>scratch report</p>");

    let escape_parent = http_request(
        addr,
        "GET",
        &format!("/api/scratch/conversations/{conv_id}/files/escape-hosts"),
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(escape_parent.status, StatusCode::FORBIDDEN);

    let fork_body = serde_json::to_string(&ForkManagerContinuationRequest {
        kind: ForkManagerContinuationKind::NewThread {
            up_to_block_id: None,
            content: None,
        },
        harness: None,
        model: None,
        reasoning_effort: None,
    })?;
    let fork_resp = http_request(
        addr,
        "POST",
        &format!("/api/scratch/conversations/{conv_id}/fork"),
        Some(scratch_cookie),
        Some(&fork_body),
    )
    .await?;
    assert_eq!(fork_resp.status, StatusCode::CREATED);
    let forked: ForkManagerConversationResponse = serde_json::from_str(&fork_resp.body)?;
    let child_scratch = forked
        .conversation
        .scratch
        .as_ref()
        .ok_or("forked scratch conversation should include scratch summary")?;
    let child_dir = std::path::PathBuf::from(&child_scratch.path);
    assert_ne!(child_dir, scratch_dir);
    assert_eq!(
        fs::read_to_string(child_dir.join("out/report.html"))?,
        "<p>scratch report</p>"
    );
    assert!(fs::symlink_metadata(child_dir.join("escape-hosts")).is_err());

    let serve_child = http_request(
        addr,
        "GET",
        &format!(
            "/api/scratch/conversations/{}/files/out/report.html",
            forked.conversation.id
        ),
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(serve_child.status, StatusCode::OK);
    assert_eq!(serve_child.body, "<p>scratch report</p>");

    assert!(child_scratch.has_files);

    let delete_child = http_request(
        addr,
        "DELETE",
        &format!("/api/scratch/conversations/{}", forked.conversation.id),
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(delete_child.status, StatusCode::NO_CONTENT);
    assert!(child_dir.join("out/report.html").is_file());
    fs::remove_dir_all(&child_dir)?;
    Ok(())
}

async fn assert_requests_not_found(
    addr: SocketAddr,
    cookie: &str,
    requests: &[(&str, String, Option<&str>)],
) -> Result<(), Box<dyn Error>> {
    for (method, path, body) in requests {
        let resp = http_request(addr, method, path, Some(cookie), *body).await?;
        assert_eq!(
            resp.status,
            StatusCode::NOT_FOUND,
            "expected 404 for {method} {path}"
        );
    }
    Ok(())
}

async fn assert_cross_scope_conversation_id_isolation(
    server: &LiveTestServer,
    scratch_cookie: &str,
    scratch_conv_id: i64,
) -> Result<(), Box<dyn Error>> {
    let project_id = server.create_project("proj-cross-scope", "Cross Scope")?;
    let project_mgr_conv = server.store().create_conversation(&project_id)?;
    let project_coding_conv =
        server
            .store()
            .create_conversation_for_kind(&project_id, ConversationKind::Coding, None)?;

    let full_role = server.store().create_role("full-cross-scope")?;
    for perm in [
        Permission::HostScratchUse,
        Permission::ProjectManagerRead,
        Permission::ProjectManagerWrite,
        Permission::ProjectVmUse,
    ] {
        let scope = if perm == Permission::HostScratchUse {
            PermissionScope::Global
        } else {
            PermissionScope::Project(project_id.clone())
        };
        server.grant(full_role.id, perm, scope)?;
    }
    let (_, full_cookie) = server.redeem_role_cookie(full_role.id).await?;

    for project_cid in [
        project_mgr_conv.id.as_i64(),
        project_coding_conv.id.as_i64(),
    ] {
        let requests = [
            (
                "GET",
                format!("/api/scratch/conversations/{project_cid}/blocks?before_block_id=100"),
                None,
            ),
            (
                "GET",
                format!("/api/scratch/conversations/{project_cid}/tail"),
                None,
            ),
            (
                "GET",
                format!("/api/scratch/conversations/{project_cid}/files/readme.txt"),
                None,
            ),
            (
                "POST",
                format!("/api/scratch/conversations/{project_cid}/stop"),
                None,
            ),
            (
                "PATCH",
                format!("/api/scratch/conversations/{project_cid}/title"),
                Some("{\"title\":\"Cross\"}"),
            ),
            (
                "DELETE",
                format!("/api/scratch/conversations/{project_cid}"),
                None,
            ),
        ];
        assert_requests_not_found(server.addr, scratch_cookie, &requests).await?;
    }

    let pid = project_id.as_str();
    let project_requests = [
        (
            "GET",
            format!(
                "/api/projects/{pid}/manager/conversations/{scratch_conv_id}/blocks?before_block_id=100"
            ),
            None,
        ),
        (
            "GET",
            format!(
                "/api/projects/{pid}/sessions/conversations/{scratch_conv_id}/blocks?before_block_id=100"
            ),
            None,
        ),
        (
            "POST",
            format!("/api/projects/{pid}/manager/conversations/{scratch_conv_id}/stop"),
            None,
        ),
        (
            "POST",
            format!("/api/projects/{pid}/sessions/conversations/{scratch_conv_id}/stop"),
            None,
        ),
        (
            "DELETE",
            format!("/api/projects/{pid}/manager/conversations/{scratch_conv_id}"),
            None,
        ),
        (
            "DELETE",
            format!("/api/projects/{pid}/sessions/conversations/{scratch_conv_id}"),
            None,
        ),
    ];
    assert_requests_not_found(server.addr, &full_cookie, &project_requests).await
}

async fn assert_scratch_vm_stop_enforces_rbac_and_cleans_dir(
    server: &LiveTestServer,
    scratch_cookie: &str,
    forbidden_cookie: &str,
) -> Result<(), Box<dyn Error>> {
    use beamshift_contracts::{HarnessId, StopVmResponse};
    use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore};

    let vm_conv_resp = http_request(
        server.addr,
        "POST",
        "/api/scratch/conversations",
        Some(scratch_cookie),
        Some("{}"),
    )
    .await?;
    assert_eq!(vm_conv_resp.status, StatusCode::CREATED);
    let vm_conv_payload: beamshift_contracts::CreateManagerConversationResponse =
        serde_json::from_str(&vm_conv_resp.body)?;
    let vm_conv = vm_conv_payload.conversation;
    let vm_scratch = vm_conv
        .scratch
        .as_ref()
        .ok_or("second scratch conversation should include scratch summary")?;
    let vm_scratch_dir = std::path::PathBuf::from(&vm_scratch.path);
    assert!(vm_scratch_dir.is_dir());

    let conv_id = beamshift_core::ledger::ConversationId::new(vm_conv.id);
    let vm_id = VmId::parse("vm-scratch-stop-test")?;
    let seeded_session = server.store().upsert_manager_session(
        conv_id,
        &HarnessId::parse("pi")?,
        Some(&HarnessSessionId::new("stale-scratch-session")),
        Some(&vm_id),
    )?;
    assert_eq!(seeded_session.conversation_id, conv_id);
    insert_tracked_vm_with_id(&server.fixture.context.manager_vms, conv_id, vm_id, false).await;

    let forbidden_stop_vm = http_request(
        server.addr,
        "POST",
        "/api/vms/vm-scratch-stop-test/stop",
        Some(forbidden_cookie),
        None,
    )
    .await?;
    assert_eq!(forbidden_stop_vm.status, StatusCode::NOT_FOUND);
    assert!(vm_scratch_dir.is_dir());

    let stop_vm_resp = http_request(
        server.addr,
        "POST",
        "/api/vms/vm-scratch-stop-test/stop",
        Some(scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(stop_vm_resp.status, StatusCode::OK);
    let stopped_vm: StopVmResponse = serde_json::from_str(&stop_vm_resp.body)?;
    assert_eq!(
        stopped_vm
            .deleted_scratch
            .as_ref()
            .map(|summary| summary.name.as_str()),
        Some(vm_scratch.name.as_str())
    );
    assert!(!vm_scratch_dir.exists());
    assert!(server.store().get_manager_session(conv_id)?.is_none());

    let project_roots = crate::scratch_cleanup::load_project_roots(server.store())?;
    let recreated = crate::scratch::ensure_scratch_dir_exists(&vm_scratch_dir, &project_roots)?;
    assert!(recreated.recreated);
    assert!(vm_scratch_dir.is_dir());
    assert_eq!(
        crate::scratch::remove_scratch_dir(&vm_scratch_dir, &project_roots)?,
        crate::scratch::ScratchRemoval::Removed
    );
    Ok(())
}

#[tokio::test]
async fn scratch_headless_routes_enforce_rbac_crud_and_folder_cleanup() -> Result<(), Box<dyn Error>>
{
    let server = LiveTestServer::start("bs-scratch-rbac").await?;
    let (pi, scratch_cookie, forbidden_cookie) = seed_scratch_test_cookies(&server).await?;
    let (conv_id, scratch_dir, send_body) =
        exercise_scratch_conversation_messages_and_settings(server.addr, &scratch_cookie, &pi)
            .await?;
    let put_draft_body =
        exercise_scratch_drafts_and_attachments(server.addr, &scratch_cookie, conv_id).await?;
    assert_scratch_fork_copies_files_and_serves_them(
        server.addr,
        &scratch_cookie,
        conv_id,
        &scratch_dir,
    )
    .await?;
    assert_cross_scope_conversation_id_isolation(&server, &scratch_cookie, conv_id).await?;
    assert_scratch_routes_forbidden_without_permission(
        server.addr,
        &forbidden_cookie,
        conv_id,
        &send_body,
        &put_draft_body,
    )
    .await?;

    let delete_conv_resp = http_request(
        server.addr,
        "DELETE",
        &format!("/api/scratch/conversations/{conv_id}?delete_files=1"),
        Some(&scratch_cookie),
        None,
    )
    .await?;
    assert_eq!(delete_conv_resp.status, StatusCode::NO_CONTENT);
    assert!(!scratch_dir.exists());

    assert_scratch_vm_stop_enforces_rbac_and_cleans_dir(
        &server,
        &scratch_cookie,
        &forbidden_cookie,
    )
    .await?;
    server.finish().await
}

fn seed_claimed_subtask_for_rbac(
    server: &LiveTestServer,
    p1: &ProjectId,
) -> Result<
    (
        beamshift_core::board::TaskId,
        beamshift_core::board::TaskId,
        beamshift_core::ledger::ConversationId,
        beamshift_core::mcp_auth::McpSubject,
    ),
    Box<dyn Error>,
> {
    use beamshift_core::board::TaskTrack;
    use beamshift_core::board_event::BoardEventActor;
    use beamshift_core::ledger::{ConversationKind, LedgerStore};
    use beamshift_core::mcp_auth::McpSubject;
    use beamshift_core::task_claim::ClaimIsolationMode;
    use beamshift_store::AcquireTaskClaimInput;

    let conv = server
        .store()
        .create_conversation_for_kind(p1, ConversationKind::Coding, None)?;
    let parent = server.store().create_task(
        &NewTask {
            project_id: p1.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Parent Claimed"),
            description: String::new(),
            status: Some(TaskStatus::Ready),
            track: Some(TaskTrack::Manual),
            task_type: None,
        },
        None,
    )?;
    let sub = server.store().create_task(
        &NewTask {
            project_id: p1.clone(),
            parent_task_id: Some(parent.id),
            milestone_id: None,
            title: String::from("Sub Claimed"),
            description: String::new(),
            status: None,
            track: None,
            task_type: None,
        },
        None,
    )?;
    let owner_subject = McpSubject::CodingConversation(conv.id);
    let owner_label = format!("Session #{}", conv.id.as_i64());
    let claimed = server.store().acquire_task_claim(&AcquireTaskClaimInput {
        project_id: p1.clone(),
        task_id: sub.id,
        isolation_mode: ClaimIsolationMode::Worktree,
        canonical_path: Some(String::from("/tmp/wt-rbac")),
        owner_subject: owner_subject.clone(),
        owner_label: owner_label.clone(),
        force_takeover: false,
        existing_same_task_owner_liveness: None,
        expected_holder: None,
        write_guard: None,
        actor: BoardEventActor::agent(owner_label),
    })?;
    assert_eq!(claimed.claim.task_id, sub.id);
    Ok((parent.id, sub.id, conv.id, owner_subject))
}

#[tokio::test]
async fn board_task_claim_http_endpoint_enforces_rbac_and_populates_live_claim_dtos()
-> Result<(), Box<dyn Error>> {
    use beamshift_contracts::{BoardSnapshot, ClaimIsolationModeWire, ClaimJumpTargetWire};
    use beamshift_core::task_claim::ClaimRevocationReason;

    let server = LiveTestServer::start("bs-board-claim-rbac").await?;
    let p1 = server.create_project("proj-claim-rbac", "Claim RBAC")?;
    let p2 = server.create_project("proj-claim-other", "Claim Other")?;
    let (parent_id, sub_id, conv_id, owner_subject) = seed_claimed_subtask_for_rbac(&server, &p1)?;

    let reader_role = server.store().create_role("claim-reader")?;
    server.grant(
        reader_role.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, reader_cookie) = server.redeem_role_cookie(reader_role.id).await?;

    let other_writer_role = server.store().create_role("claim-other-writer")?;
    server.grant(
        other_writer_role.id,
        Permission::ProjectBoardWrite,
        PermissionScope::Project(p2),
    )?;
    let (_, other_writer_cookie) = server.redeem_role_cookie(other_writer_role.id).await?;

    let writer_role = server.store().create_role("claim-writer")?;
    server.grant(
        writer_role.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(p1.clone()),
    )?;
    server.grant(
        writer_role.id,
        Permission::ProjectBoardWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, writer_cookie) = server.redeem_role_cookie(writer_role.id).await?;

    let board_resp = http_request(
        server.addr,
        "GET",
        &format!("/api/projects/{}/board", p1.as_str()),
        Some(&reader_cookie),
        None,
    )
    .await?;
    assert_eq!(board_resp.status, StatusCode::OK);
    let snapshot: BoardSnapshot = serde_json::from_str(&board_resp.body)?;
    assert_eq!(snapshot.unassigned.in_progress.len(), 1);
    let parent_dto = &snapshot.unassigned.in_progress[0];
    assert_eq!(parent_dto.id, parent_id.as_i64());
    assert_eq!(parent_dto.subtasks.len(), 1);
    let sub_claim = parent_dto.subtasks[0]
        .claim
        .as_ref()
        .ok_or("expected subtask claim DTO")?;
    assert_eq!(
        sub_claim.owner_label,
        format!("Session #{}", conv_id.as_i64())
    );
    assert_eq!(
        sub_claim.jump_target,
        Some(ClaimJumpTargetWire::SessionChat {
            conversation_id: conv_id.as_i64()
        })
    );
    assert_eq!(sub_claim.isolation_mode, ClaimIsolationModeWire::Worktree);
    assert_eq!(sub_claim.canonical_path.as_deref(), Some("/tmp/wt-rbac"));
    assert!(!sub_claim.owner_alive);

    let reader_delete = http_request(
        server.addr,
        "DELETE",
        &format!("/api/tasks/{}/claim", sub_id.as_i64()),
        Some(&reader_cookie),
        None,
    )
    .await?;
    assert_eq!(reader_delete.status, StatusCode::NOT_FOUND);
    assert!(server.store().get_task_claim(sub_id)?.is_some());

    let cross_project_delete = http_request(
        server.addr,
        "DELETE",
        &format!("/api/tasks/{}/claim", sub_id.as_i64()),
        Some(&other_writer_cookie),
        None,
    )
    .await?;
    assert_eq!(cross_project_delete.status, StatusCode::NOT_FOUND);
    assert!(server.store().get_task_claim(sub_id)?.is_some());

    let writer_delete = http_request(
        server.addr,
        "DELETE",
        &format!("/api/tasks/{}/claim", sub_id.as_i64()),
        Some(&writer_cookie),
        None,
    )
    .await?;
    assert_eq!(writer_delete.status, StatusCode::NO_CONTENT);
    assert!(server.store().get_task_claim(sub_id)?.is_none());

    let rev = server
        .store()
        .active_claim_revocation_for_task(&p1, &owner_subject, sub_id)?
        .ok_or("expected ForceReleased revocation")?;
    assert_eq!(rev.reason, ClaimRevocationReason::ForceReleased);

    server.finish().await
}
