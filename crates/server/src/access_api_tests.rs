// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;
use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::http::StatusCode;
use beamshift_contracts::{
    AccessLinkDto, AccessLinkStatusWire, ApiErrorResponse, BoardDraftRecord, BoardSnapshot,
    ChangeTopic as WireTopic, CreateAccessLinkRequest, CreateAccessLinkResponse,
    CreateBoardDraftRequest, CreateMilestoneDependencyRequest, CreateMilestoneRequest,
    CreateRoleRequest, CreateTaskCommentRequest, CreateTaskRelationRequest, CreateTaskRequest,
    CreateTaskRequestRequest, CreateTaskSnippetRequest, DecideBoardDraftRequest,
    DraftDecisionActionWire, DraftKindWire, LedgerEventTypeWire, MeResponse,
    MilestoneDependencyRecord, MilestoneRecord, MutateRolePermissionRequest,
    ResolveTaskRequestRequest, RevokeAccessLinkResponse, RoleDetailResponse, RoleSummaryDto,
    ServerMessage, TaskCommentRecord, TaskRecord, TaskRelationKindWire, TaskRelationRecord,
    TaskRequestRecord, TaskRequestStatusWire, TaskSnippetRecord, UpdateAccessLinkRequest,
    UpdateRoleRequest,
};
use beamshift_core::access::{
    AccessLinkId, AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec, LedgerEventType,
    Permission, PermissionLedgerEvent, PermissionRegistry, PermissionScope, RoleId,
    SEEDED_OWNER_ROLE_NAME, fold_role_permissions,
};
use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::board_event::BoardEventKind;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_store::SqliteStore;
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
use crate::ws::{SocketSubject, signal_allowed_for_permissions};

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

struct AccessApiTestServer {
    fixture: StopVmRouteFixture,
    addr: SocketAddr,
    shutdown: CancellationToken,
    server_task: JoinHandle<()>,
    change_bridge_task: JoinHandle<()>,
}

impl AccessApiTestServer {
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

    fn store(&self) -> &SqliteStore {
        &self.fixture.context.store
    }

    fn owner_role_id(&self) -> Result<RoleId, Box<dyn Error>> {
        let owner = self
            .store()
            .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
            .ok_or("missing seeded owner role")?;
        Ok(owner.id)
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

    async fn redeem_role_cookie(
        &self,
        role_id: RoleId,
        label: Option<&str>,
    ) -> Result<(AccessLinkId, String), Box<dyn Error>> {
        let (link, secret) = self.store().create_access_link(&CreateAccessLinkSpec {
            role_id,
            label: label.map(str::to_owned),
            single_use: true,
            ttl_secs: Some(600),
            created_by_link_id: None,
        })?;
        let redeem_path = format!("/auth/redeem?token={}", secret.expose_secret());
        let cookie = self.redeem_path(&redeem_path).await?;
        Ok((link.id, cookie))
    }

    async fn redeem_path(&self, redeem_path: &str) -> Result<String, Box<dyn Error>> {
        let response = self.req("GET", redeem_path, None).await?;
        assert_eq!(response.status, StatusCode::SEE_OTHER);
        let set_cookie = response
            .header("set-cookie")
            .ok_or("missing Set-Cookie header on /auth/redeem")?;
        let cookie_pair = set_cookie
            .split(';')
            .next()
            .ok_or("empty Set-Cookie header")?
            .to_owned();
        Ok(cookie_pair)
    }

    async fn connect_ws(
        &self,
        cookie: &str,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
        Box<dyn Error>,
    > {
        let mut request = format!("ws://{}/ws", self.addr).into_client_request()?;
        let previous = request
            .headers_mut()
            .insert("Cookie", HeaderValue::from_str(cookie)?);
        assert!(previous.is_none());
        let (mut ws, _) = tokio_tungstenite::connect_async(request).await?;
        let hello = recv_server_message(&mut ws).await?;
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

async fn recv_server_message(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> Result<ServerMessage, Box<dyn Error>> {
    timeout(Duration::from_secs(3), async {
        while let Some(frame) = ws.next().await {
            if let WsMessage::Text(text) = frame? {
                return Ok(serde_json::from_str::<ServerMessage>(text.as_str())?);
            }
        }
        Err("WebSocket closed before receiving message".into())
    })
    .await?
}

async fn wait_for_ws_close(
    ws: &mut tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
) -> bool {
    let outcome = timeout(Duration::from_secs(3), async {
        while let Some(frame) = ws.next().await {
            match frame {
                Ok(WsMessage::Close(_)) | Err(_) => return true,
                Ok(_) => {}
            }
        }
        true
    })
    .await;
    matches!(outcome, Ok(true))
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
async fn get_me_returns_identity_effective_permissions_and_full_schema()
-> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-me").await?;
    let project_id = server.create_project("proj-me", "Project Me")?;

    assert_eq!(
        server.req("GET", "/api/me", None).await?.status,
        StatusCode::UNAUTHORIZED
    );

    let role = server.store().create_role("Zero Plus Board")?;
    server.grant(
        role.id,
        Permission::ProjectBoardWrite,
        PermissionScope::Project(project_id.clone()),
    )?;
    let (link_id, cookie) = server
        .redeem_role_cookie(role.id, Some("Alex: Review Box"))
        .await?;

    let resp = server.req("GET", "/api/me", Some(&cookie)).await?;
    assert_eq!(resp.status, StatusCode::OK);
    assert_eq!(resp.header("cache-control"), Some("no-store"));

    let me: MeResponse = resp.json()?;
    assert_eq!(me.link_id, link_id.as_i64());
    assert_eq!(me.label.as_deref(), Some("Alex: Review Box"));
    assert_eq!(me.role_id, role.id.as_i64());
    assert_eq!(me.role_name, "Zero Plus Board");
    assert!(me.effective.global_permission_ids.is_empty());
    assert_eq!(
        me.effective.project_permission_ids,
        BTreeMap::from([(
            project_id.as_str().to_owned(),
            vec![
                Permission::ProjectRead.id().as_i64(),
                Permission::ProjectBoardRead.id().as_i64(),
                Permission::ProjectBoardWrite.id().as_i64(),
            ],
        )])
    );

    let registry = PermissionRegistry::build_builtin()?;
    assert_eq!(me.schema.namespaces.len(), registry.namespaces().len());
    assert_eq!(me.schema.permissions.len(), Permission::ALL.len());
    assert_eq!(me.schema.implications.len(), registry.implications().len());
    assert!(
        me.schema
            .permissions
            .iter()
            .all(|perm| !perm.name.contains('.'))
    );

    let bare_role = server.store().create_role("No Permissions")?;
    let (bare_link_id, bare_cookie) = server.redeem_role_cookie(bare_role.id, None).await?;
    let bare_me: MeResponse = server
        .req("GET", "/api/me", Some(&bare_cookie))
        .await?
        .json()?;
    assert_eq!(bare_me.link_id, bare_link_id.as_i64());
    assert_eq!(bare_me.label, None);
    assert!(bare_me.effective.global_permission_ids.is_empty());
    assert!(bare_me.effective.project_permission_ids.is_empty());

    server.finish().await
}

#[tokio::test]
async fn roles_api_enforces_permissions_immutability_and_crud_validation()
-> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-rcrud").await?;
    let owner_role_id = server.owner_role_id()?;
    let (_, owner_cookie) = server
        .redeem_role_cookie(owner_role_id, Some("Admin Desk"))
        .await?;

    assert_roles_permission_gating(&server, owner_role_id).await?;
    assert_eq!(
        server
            .req_json(
                "POST",
                "/api/access/roles",
                Some(&owner_cookie),
                &CreateRoleRequest {
                    name: String::from("   "),
                },
            )
            .await?
            .status,
        StatusCode::BAD_REQUEST
    );

    let created_resp = server
        .req_json(
            "POST",
            "/api/access/roles",
            Some(&owner_cookie),
            &CreateRoleRequest {
                name: String::from("Project Reviewer"),
            },
        )
        .await?;
    assert_eq!(created_resp.status, StatusCode::CREATED);
    let created: RoleSummaryDto = created_resp.json()?;
    assert_eq!(created.name, "Project Reviewer");
    assert!(!created.immutable);
    assert_eq!(created.active_link_count, 0);

    assert_eq!(
        server
            .req_json(
                "POST",
                "/api/access/roles",
                Some(&owner_cookie),
                &CreateRoleRequest {
                    name: String::from("Project Reviewer"),
                },
            )
            .await?
            .status,
        StatusCode::CONFLICT
    );

    let renamed: RoleSummaryDto = server
        .req_json(
            "PATCH",
            &format!("/api/access/roles/{}", created.id),
            Some(&owner_cookie),
            &UpdateRoleRequest {
                name: String::from("Board Reviewer"),
            },
        )
        .await?
        .json()?;
    assert_eq!(renamed.name, "Board Reviewer");

    assert_immutable_owner_rejected(&server, owner_role_id, &owner_cookie).await?;
    assert_eq!(
        server
            .req(
                "DELETE",
                &format!("/api/access/roles/{}", created.id),
                Some(&owner_cookie),
            )
            .await?
            .status,
        StatusCode::NO_CONTENT
    );

    server.finish().await
}

async fn assert_roles_permission_gating(
    server: &AccessApiTestServer,
    owner_role_id: RoleId,
) -> Result<(), Box<dyn Error>> {
    let no_access_role = server.store().create_role("No Access")?;
    let (_, no_access_cookie) = server.redeem_role_cookie(no_access_role.id, None).await?;
    assert_eq!(
        server
            .req("GET", "/api/access/roles", Some(&no_access_cookie))
            .await?
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .req(
                "GET",
                &format!("/api/access/roles/{}", owner_role_id.as_i64()),
                Some(&no_access_cookie),
            )
            .await?
            .status,
        StatusCode::FORBIDDEN
    );

    let reader_role = server.store().create_role("Roles Reader")?;
    server.grant(
        reader_role.id,
        Permission::AccessRolesRead,
        PermissionScope::Global,
    )?;
    let (_, reader_cookie) = server.redeem_role_cookie(reader_role.id, None).await?;
    let roles_resp = server
        .req("GET", "/api/access/roles", Some(&reader_cookie))
        .await?;
    assert_eq!(roles_resp.status, StatusCode::OK);
    assert_eq!(roles_resp.header("cache-control"), Some("no-store"));
    assert_eq!(
        server
            .req_json(
                "POST",
                "/api/access/roles",
                Some(&reader_cookie),
                &CreateRoleRequest {
                    name: String::from("Blocked"),
                },
            )
            .await?
            .status,
        StatusCode::FORBIDDEN
    );
    Ok(())
}

async fn assert_immutable_owner_rejected(
    server: &AccessApiTestServer,
    owner_role_id: RoleId,
    owner_cookie: &str,
) -> Result<(), Box<dyn Error>> {
    let owner_path = format!("/api/access/roles/{}", owner_role_id.as_i64());
    assert_eq!(
        server
            .req_json(
                "PATCH",
                &owner_path,
                Some(owner_cookie),
                &UpdateRoleRequest {
                    name: String::from("Hijacked Owner"),
                },
            )
            .await?
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .req("DELETE", &owner_path, Some(owner_cookie))
            .await?
            .status,
        StatusCode::FORBIDDEN
    );
    assert_eq!(
        server
            .req_json(
                "POST",
                &format!("{owner_path}/permissions"),
                Some(owner_cookie),
                &MutateRolePermissionRequest {
                    permission_id: Permission::ProjectsRead.id().as_i64(),
                    project_id: None,
                    event_type: LedgerEventTypeWire::Revoked,
                },
            )
            .await?
            .status,
        StatusCode::FORBIDDEN
    );
    Ok(())
}

#[tokio::test]
async fn roles_api_ledger_mutations_in_use_delete_and_live_ws_push() -> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-rledg").await?;
    let project_id = server.create_project("proj-roles", "Project Roles")?;
    let owner_role_id = server.owner_role_id()?;
    let (owner_link_id, owner_cookie) = server
        .redeem_role_cookie(owner_role_id, Some("Admin Desk"))
        .await?;

    let created: RoleSummaryDto = server
        .req_json(
            "POST",
            "/api/access/roles",
            Some(&owner_cookie),
            &CreateRoleRequest {
                name: String::from("Ledger Role"),
            },
        )
        .await?
        .json()?;
    let role_path = format!("/api/access/roles/{}", created.id);
    let perm_path = format!("{role_path}/permissions");
    assert_invalid_role_permission_mutations(&server, &perm_path, &project_id, &owner_cookie)
        .await?;

    let summary =
        apply_initial_role_grants(&server, &perm_path, &project_id, &owner_cookie).await?;
    assert_eq!(
        summary.explicit_grants.global_permission_ids,
        vec![Permission::HostDashboardRead.id().as_i64()]
    );
    assert_eq!(
        summary.effective.project_permission_ids,
        BTreeMap::from([(
            project_id.as_str().to_owned(),
            vec![
                Permission::ProjectRead.id().as_i64(),
                Permission::ProjectBoardRead.id().as_i64(),
                Permission::ProjectBoardWrite.id().as_i64(),
            ],
        )])
    );

    let detail_resp = server.req("GET", &role_path, Some(&owner_cookie)).await?;
    assert_eq!(detail_resp.status, StatusCode::OK);
    assert_eq!(detail_resp.header("cache-control"), Some("no-store"));
    let detail: RoleDetailResponse = detail_resp.json()?;
    assert_eq!(detail.role, summary);
    assert_eq!(detail.ledger.len(), 2);
    assert_eq!(detail.ledger[0].actor_link_id, Some(owner_link_id.as_i64()));
    assert_eq!(
        detail.ledger[0].actor_link_label.as_deref(),
        Some("Admin Desk")
    );

    let reviewer_role_id = RoleId::new(created.id)?;
    let (_, reviewer_cookie) = server
        .redeem_role_cookie(reviewer_role_id, Some("Reviewer Session"))
        .await?;
    let mut reviewer_ws = server.connect_ws(&reviewer_cookie).await?;

    let revoked_resp = server
        .req_json(
            "POST",
            &perm_path,
            Some(&owner_cookie),
            &MutateRolePermissionRequest {
                permission_id: Permission::ProjectBoardWrite.id().as_i64(),
                project_id: Some(project_id.as_str().to_owned()),
                event_type: LedgerEventTypeWire::Revoked,
            },
        )
        .await?;
    assert_eq!(revoked_resp.status, StatusCode::OK);
    assert_eq!(revoked_resp.header("cache-control"), Some("no-store"));
    let revoked_summary: RoleSummaryDto = revoked_resp.json()?;
    assert!(revoked_summary.effective.project_permission_ids.is_empty());

    let detail_after: RoleDetailResponse = server
        .req("GET", &role_path, Some(&owner_cookie))
        .await?
        .json()?;
    assert_eq!(detail_after.ledger.len(), 3);
    assert_eq!(
        detail_after.ledger[2].event_type,
        LedgerEventTypeWire::Revoked
    );

    assert_eq!(
        recv_server_message(&mut reviewer_ws).await?,
        ServerMessage::Changed {
            topic: WireTopic::Access,
        }
    );
    assert_eq!(
        server
            .req("DELETE", &role_path, Some(&owner_cookie))
            .await?
            .status,
        StatusCode::CONFLICT
    );

    server.finish().await
}

async fn assert_invalid_role_permission_mutations(
    server: &AccessApiTestServer,
    perm_path: &str,
    project_id: &ProjectId,
    owner_cookie: &str,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(
        server
            .req_json(
                "POST",
                perm_path,
                Some(owner_cookie),
                &MutateRolePermissionRequest {
                    permission_id: Permission::HostCommandsRead.id().as_i64(),
                    project_id: Some(project_id.as_str().to_owned()),
                    event_type: LedgerEventTypeWire::Granted,
                },
            )
            .await?
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        server
            .req_json(
                "POST",
                perm_path,
                Some(owner_cookie),
                &MutateRolePermissionRequest {
                    permission_id: Permission::ProjectBoardWrite.id().as_i64(),
                    project_id: Some(format!(" {} ", project_id.as_str())),
                    event_type: LedgerEventTypeWire::Granted,
                },
            )
            .await?
            .status,
        StatusCode::BAD_REQUEST
    );
    assert_eq!(
        server
            .req_json(
                "POST",
                perm_path,
                Some(owner_cookie),
                &MutateRolePermissionRequest {
                    permission_id: Permission::ProjectBoardWrite.id().as_i64(),
                    project_id: Some(String::from("does-not-exist")),
                    event_type: LedgerEventTypeWire::Granted,
                },
            )
            .await?
            .status,
        StatusCode::NOT_FOUND
    );
    Ok(())
}

async fn apply_initial_role_grants(
    server: &AccessApiTestServer,
    perm_path: &str,
    project_id: &ProjectId,
    owner_cookie: &str,
) -> Result<RoleSummaryDto, Box<dyn Error>> {
    let first_resp = server
        .req_json(
            "POST",
            perm_path,
            Some(owner_cookie),
            &MutateRolePermissionRequest {
                permission_id: Permission::HostDashboardRead.id().as_i64(),
                project_id: None,
                event_type: LedgerEventTypeWire::Granted,
            },
        )
        .await?;
    assert_eq!(first_resp.status, StatusCode::OK);
    assert_eq!(first_resp.header("cache-control"), Some("no-store"));
    let second_resp = server
        .req_json(
            "POST",
            perm_path,
            Some(owner_cookie),
            &MutateRolePermissionRequest {
                permission_id: Permission::ProjectBoardWrite.id().as_i64(),
                project_id: Some(project_id.as_str().to_owned()),
                event_type: LedgerEventTypeWire::Granted,
            },
        )
        .await?;
    assert_eq!(second_resp.status, StatusCode::OK);
    assert_eq!(second_resp.header("cache-control"), Some("no-store"));
    let summary: RoleSummaryDto = second_resp.json()?;
    Ok(summary)
}

#[tokio::test]
async fn access_links_api_gating_and_ttl_validation() -> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-lgate").await?;
    let owner_role_id = server.owner_role_id()?;
    let (_, owner_cookie) = server
        .redeem_role_cookie(owner_role_id, Some("Owner Console"))
        .await?;
    let target_role = server.store().create_role("Link Target")?;

    let no_links_role = server.store().create_role("No Links Access")?;
    let (_, no_links_cookie) = server.redeem_role_cookie(no_links_role.id, None).await?;
    assert_eq!(
        server
            .req("GET", "/api/access/links", Some(&no_links_cookie))
            .await?
            .status,
        StatusCode::FORBIDDEN
    );

    let links_reader_role = server.store().create_role("Links Reader")?;
    server.grant(
        links_reader_role.id,
        Permission::AccessLinksRead,
        PermissionScope::Global,
    )?;
    let (_, links_reader_cookie) = server
        .redeem_role_cookie(links_reader_role.id, None)
        .await?;
    let links_resp = server
        .req("GET", "/api/access/links", Some(&links_reader_cookie))
        .await?;
    assert_eq!(links_resp.status, StatusCode::OK);
    assert_eq!(links_resp.header("cache-control"), Some("no-store"));
    assert_eq!(
        server
            .req_json(
                "POST",
                "/api/access/links",
                Some(&links_reader_cookie),
                &CreateAccessLinkRequest {
                    role_id: target_role.id.as_i64(),
                    label: Some(String::from("Blocked")),
                    single_use: true,
                    ttl_mins: Some(10),
                },
            )
            .await?
            .status,
        StatusCode::FORBIDDEN
    );

    for (single_use, ttl_mins) in [
        (true, Some(0)),
        (true, Some(1_441)),
        (false, Some(0)),
        (false, Some(525_601)),
    ] {
        assert_eq!(
            server
                .req_json(
                    "POST",
                    "/api/access/links",
                    Some(&owner_cookie),
                    &CreateAccessLinkRequest {
                        role_id: target_role.id.as_i64(),
                        label: None,
                        single_use,
                        ttl_mins,
                    },
                )
                .await?
                .status,
            StatusCode::BAD_REQUEST
        );
    }

    server.finish().await
}

#[tokio::test]
async fn access_links_api_single_use_reusable_label_and_ws_revoke() -> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-llife").await?;
    let owner_role_id = server.owner_role_id()?;
    let (owner_link_id, owner_cookie) = server
        .redeem_role_cookie(owner_role_id, Some("Owner Console"))
        .await?;
    let target_role = server.store().create_role("Link Target")?;

    let single =
        verify_single_use_link(&server, target_role.id, owner_link_id, &owner_cookie).await?;
    verify_reusable_link_relabel_and_revoke(&server, target_role.id, &owner_cookie).await?;

    let all_links: Vec<AccessLinkDto> = server
        .req("GET", "/api/access/links", Some(&owner_cookie))
        .await?
        .json()?;
    let found_single = all_links
        .iter()
        .find(|link| link.id == single.link.id)
        .ok_or("missing single-use link in list")?;
    assert_eq!(found_single.status, AccessLinkStatusWire::Used);
    assert_eq!(found_single.active_session_count, 1);

    server.finish().await
}

async fn verify_single_use_link(
    server: &AccessApiTestServer,
    target_role_id: RoleId,
    owner_link_id: AccessLinkId,
    owner_cookie: &str,
) -> Result<CreateAccessLinkResponse, Box<dyn Error>> {
    let single_resp = server
        .req_json(
            "POST",
            "/api/access/links",
            Some(owner_cookie),
            &CreateAccessLinkRequest {
                role_id: target_role_id.as_i64(),
                label: Some(String::from("  One-Time Box  ")),
                single_use: true,
                ttl_mins: None,
            },
        )
        .await?;
    assert_eq!(single_resp.status, StatusCode::CREATED);
    assert_eq!(single_resp.header("cache-control"), Some("no-store"));
    let single: CreateAccessLinkResponse = single_resp.json()?;
    assert_eq!(single.link.label.as_deref(), Some("One-Time Box"));
    assert!(single.link.single_use);
    assert_eq!(single.link.status, AccessLinkStatusWire::Active);
    assert!(single.link.expires_at.is_some());
    assert_eq!(single.link.created_by_link_id, Some(owner_link_id.as_i64()));
    assert!(single.redeem_path.starts_with("/auth/redeem?token="));

    let single_cookie = server.redeem_path(&single.redeem_path).await?;
    assert_eq!(
        server.req("GET", &single.redeem_path, None).await?.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server
            .req("GET", "/api/me", Some(&single_cookie))
            .await?
            .status,
        StatusCode::OK
    );
    Ok(single)
}

async fn verify_reusable_link_relabel_and_revoke(
    server: &AccessApiTestServer,
    target_role_id: RoleId,
    owner_cookie: &str,
) -> Result<(), Box<dyn Error>> {
    let reusable: CreateAccessLinkResponse = server
        .req_json(
            "POST",
            "/api/access/links",
            Some(owner_cookie),
            &CreateAccessLinkRequest {
                role_id: target_role_id.as_i64(),
                label: Some(String::from("Team Tablet")),
                single_use: false,
                ttl_mins: None,
            },
        )
        .await?
        .json()?;
    assert!(!reusable.link.single_use);
    assert_eq!(reusable.link.expires_at, None);

    let cookie_a = server.redeem_path(&reusable.redeem_path).await?;
    let cookie_b = server.redeem_path(&reusable.redeem_path).await?;
    let mut ws_a = server.connect_ws(&cookie_a).await?;

    let patched: AccessLinkDto = server
        .req_json(
            "PATCH",
            &format!("/api/access/links/{}", reusable.link.id),
            Some(owner_cookie),
            &UpdateAccessLinkRequest {
                label: Some(String::from("Lab Display")),
            },
        )
        .await?
        .json()?;
    assert_eq!(patched.label.as_deref(), Some("Lab Display"));
    assert_eq!(patched.active_session_count, 2);
    assert_eq!(
        recv_server_message(&mut ws_a).await?,
        ServerMessage::Changed {
            topic: WireTopic::Access,
        }
    );

    let revoked: RevokeAccessLinkResponse = server
        .req(
            "POST",
            &format!("/api/access/links/{}/revoke", reusable.link.id),
            Some(owner_cookie),
        )
        .await?
        .json()?;
    assert_eq!(revoked.link.status, AccessLinkStatusWire::Revoked);
    assert!(revoked.link.revoked_at.is_some());
    assert_eq!(revoked.link.active_session_count, 0);
    assert_eq!(revoked.disconnected_sessions, 2);
    assert!(wait_for_ws_close(&mut ws_a).await);

    let revoked_again: RevokeAccessLinkResponse = server
        .req(
            "POST",
            &format!("/api/access/links/{}/revoke", reusable.link.id),
            Some(owner_cookie),
        )
        .await?
        .json()?;
    assert_eq!(revoked_again.link.status, AccessLinkStatusWire::Revoked);
    assert_eq!(revoked_again.disconnected_sessions, 0);

    assert_eq!(
        server.req("GET", "/api/me", Some(&cookie_a)).await?.status,
        StatusCode::UNAUTHORIZED
    );
    assert_eq!(
        server.req("GET", "/api/me", Some(&cookie_b)).await?.status,
        StatusCode::UNAUTHORIZED
    );
    Ok(())
}

#[tokio::test]
async fn board_attribution_tracks_actor_link_id_and_resolves_label_dynamically()
-> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-battr").await?;
    let project_id = server.create_project("proj-attr", "Project Attribution")?;
    let owner_role_id = server.owner_role_id()?;
    let (_, owner_cookie) = server
        .redeem_role_cookie(owner_role_id, Some("Owner"))
        .await?;

    let reviewer_role = server.store().create_role("Board Contributor")?;
    server.grant(
        reviewer_role.id,
        Permission::ProjectBoardWrite,
        PermissionScope::Project(project_id.clone()),
    )?;
    let (reviewer_link_id, reviewer_cookie) = server
        .redeem_role_cookie(reviewer_role.id, Some("QA Reviewer Box"))
        .await?;

    let created_task_resp = server
        .req_json(
            "POST",
            &format!("/api/projects/{}/tasks", project_id.as_str()),
            Some(&reviewer_cookie),
            &CreateTaskRequest {
                title: String::from("Attributed Task"),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
                milestone_id: None,
                parent_task_id: None,
            },
        )
        .await?;
    assert_eq!(created_task_resp.status, StatusCode::CREATED);
    let created_task: TaskRecord = created_task_resp.json()?;
    let stored_task = server
        .store()
        .get_task(TaskId::new(created_task.id))?
        .ok_or("missing created task")?;
    assert_eq!(stored_task.actor_link_id, Some(reviewer_link_id));

    let comment_resp = server
        .req_json(
            "POST",
            &format!("/api/tasks/{}/comments", created_task.id),
            Some(&reviewer_cookie),
            &CreateTaskCommentRequest {
                parent_comment_id: None,
                body: Some(String::from("Looks solid from QA!")),
                attachment_ids: Vec::new(),
                draft_revision: None,
            },
        )
        .await?;
    assert_eq!(comment_resp.status, StatusCode::CREATED);
    let created_comment: TaskCommentRecord = comment_resp.json()?;
    assert_eq!(
        created_comment.actor_link_id,
        Some(reviewer_link_id.as_i64())
    );
    assert_eq!(
        created_comment.actor_link_label.as_deref(),
        Some("QA Reviewer Box")
    );

    let board_events = server.store().list_board_events_since(&project_id, 0, 50)?;
    assert_eq!(board_events.len(), 2);
    assert!(
        board_events
            .iter()
            .all(|ev| ev.actor_link_id == Some(reviewer_link_id))
    );

    let board_path = format!("/api/projects/{}/board", project_id.as_str());
    assert_board_comment_attribution(
        &server,
        &board_path,
        &reviewer_cookie,
        reviewer_link_id,
        Some("QA Reviewer Box"),
    )
    .await?;

    relabel_link(&server, reviewer_link_id, &owner_cookie, "Senior QA Lead").await?;
    assert_board_comment_attribution(
        &server,
        &board_path,
        &reviewer_cookie,
        reviewer_link_id,
        Some("Senior QA Lead"),
    )
    .await?;

    relabel_link(&server, reviewer_link_id, &owner_cookie, "   ").await?;
    assert_board_comment_attribution(
        &server,
        &board_path,
        &reviewer_cookie,
        reviewer_link_id,
        None,
    )
    .await?;

    server.finish().await
}

async fn relabel_link(
    server: &AccessApiTestServer,
    link_id: AccessLinkId,
    owner_cookie: &str,
    new_label: &str,
) -> Result<(), Box<dyn Error>> {
    assert_eq!(
        server
            .req_json(
                "PATCH",
                &format!("/api/access/links/{}", link_id.as_i64()),
                Some(owner_cookie),
                &UpdateAccessLinkRequest {
                    label: Some(new_label.to_owned()),
                },
            )
            .await?
            .status,
        StatusCode::OK
    );
    Ok(())
}

async fn assert_board_comment_attribution(
    server: &AccessApiTestServer,
    board_path: &str,
    cookie: &str,
    expected_link_id: AccessLinkId,
    expected_label: Option<&str>,
) -> Result<(), Box<dyn Error>> {
    let board: BoardSnapshot = server.req("GET", board_path, Some(cookie)).await?.json()?;
    assert_eq!(board.comments.len(), 1);
    assert_eq!(
        board.comments[0].actor_link_id,
        Some(expected_link_id.as_i64())
    );
    assert_eq!(
        board.comments[0].actor_link_label.as_deref(),
        expected_label
    );
    Ok(())
}

#[tokio::test]
async fn access_links_and_roles_enforce_no_escalation_and_self_lockout_guards()
-> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-noesc").await?;
    let owner_role_id = server.owner_role_id()?;
    let proj_a = server.create_project("proj-noesc-a", "Project A")?;
    let proj_b = server.create_project("proj-noesc-b", "Project B")?;

    assert_link_creation_no_escalation_and_self_revoke(&server, owner_role_id).await?;
    assert_role_mutation_no_escalation(&server, &proj_a, &proj_b).await?;

    server.finish().await
}

async fn assert_link_creation_no_escalation_and_self_revoke(
    server: &AccessApiTestServer,
    owner_role_id: RoleId,
) -> Result<(), Box<dyn Error>> {
    let links_writer = server.store().create_role("Links Admin")?;
    server.grant(
        links_writer.id,
        Permission::AccessLinksWrite,
        PermissionScope::Global,
    )?;
    let (writer_link_id, writer_cookie) = server
        .redeem_role_cookie(links_writer.id, Some("Links Admin Session"))
        .await?;

    let broader_role = server.store().create_role("Dashboard Viewer")?;
    server.grant(
        broader_role.id,
        Permission::HostDashboardRead,
        PermissionScope::Global,
    )?;

    let subset_role = server.store().create_role("Links Reader Subset")?;
    server.grant(
        subset_role.id,
        Permission::AccessLinksRead,
        PermissionScope::Global,
    )?;

    for forbidden_role_id in [owner_role_id, broader_role.id] {
        let resp = server
            .req_json(
                "POST",
                "/api/access/links",
                Some(&writer_cookie),
                &CreateAccessLinkRequest {
                    role_id: forbidden_role_id.as_i64(),
                    label: Some(String::from("Escalation Attempt")),
                    single_use: true,
                    ttl_mins: Some(10),
                },
            )
            .await?;
        assert_eq!(resp.status, StatusCode::FORBIDDEN);
        assert_eq!(resp.header("cache-control"), Some("no-store"));
    }

    let ok_resp = server
        .req_json(
            "POST",
            "/api/access/links",
            Some(&writer_cookie),
            &CreateAccessLinkRequest {
                role_id: subset_role.id.as_i64(),
                label: Some(String::from("Allowed Subset Link")),
                single_use: true,
                ttl_mins: Some(10),
            },
        )
        .await?;
    assert_eq!(ok_resp.status, StatusCode::CREATED);
    assert_eq!(ok_resp.header("cache-control"), Some("no-store"));

    let self_revoke = server
        .req(
            "POST",
            &format!("/api/access/links/{}/revoke", writer_link_id.as_i64()),
            Some(&writer_cookie),
        )
        .await?;
    assert_eq!(self_revoke.status, StatusCode::CONFLICT);
    assert_eq!(self_revoke.header("cache-control"), Some("no-store"));
    let self_revoke_err: ApiErrorResponse = self_revoke.json()?;
    assert_eq!(self_revoke_err.code, "cannot_revoke_current_link");

    let missing_revoke = server
        .req(
            "POST",
            "/api/access/links/999999/revoke",
            Some(&writer_cookie),
        )
        .await?;
    assert_eq!(missing_revoke.status, StatusCode::NOT_FOUND);
    assert_eq!(missing_revoke.header("cache-control"), Some("no-store"));
    Ok(())
}

async fn assert_role_mutation_no_escalation(
    server: &AccessApiTestServer,
    proj_a: &ProjectId,
    proj_b: &ProjectId,
) -> Result<(), Box<dyn Error>> {
    let roles_writer = server.store().create_role("Scoped Roles Admin")?;
    server.grant(
        roles_writer.id,
        Permission::AccessRolesWrite,
        PermissionScope::Global,
    )?;
    server.grant(
        roles_writer.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(proj_a.clone()),
    )?;
    let (_, writer_cookie) = server
        .redeem_role_cookie(roles_writer.id, Some("Roles Admin Session"))
        .await?;
    let target_role = server.store().create_role("Delegated Role")?;
    let target_perm_path = format!("/api/access/roles/{}/permissions", target_role.id.as_i64());

    for req in [
        MutateRolePermissionRequest {
            permission_id: Permission::HostCommandsRead.id().as_i64(),
            project_id: None,
            event_type: LedgerEventTypeWire::Granted,
        },
        MutateRolePermissionRequest {
            permission_id: Permission::ProjectBoardRead.id().as_i64(),
            project_id: None,
            event_type: LedgerEventTypeWire::Granted,
        },
        MutateRolePermissionRequest {
            permission_id: Permission::ProjectBoardWrite.id().as_i64(),
            project_id: Some(proj_a.as_str().to_owned()),
            event_type: LedgerEventTypeWire::Granted,
        },
    ] {
        let resp = server
            .req_json("POST", &target_perm_path, Some(&writer_cookie), &req)
            .await?;
        assert_eq!(resp.status, StatusCode::FORBIDDEN);
        assert_eq!(resp.header("cache-control"), Some("no-store"));
    }

    let unaccessible_proj_resp = server
        .req_json(
            "POST",
            &target_perm_path,
            Some(&writer_cookie),
            &MutateRolePermissionRequest {
                permission_id: Permission::ProjectBoardRead.id().as_i64(),
                project_id: Some(proj_b.as_str().to_owned()),
                event_type: LedgerEventTypeWire::Granted,
            },
        )
        .await?;
    assert_eq!(unaccessible_proj_resp.status, StatusCode::NOT_FOUND);

    let self_revoke_resp = server
        .req_json(
            "POST",
            &format!("/api/access/roles/{}/permissions", roles_writer.id.as_i64()),
            Some(&writer_cookie),
            &MutateRolePermissionRequest {
                permission_id: Permission::AccessRolesWrite.id().as_i64(),
                project_id: None,
                event_type: LedgerEventTypeWire::Revoked,
            },
        )
        .await?;
    assert_eq!(self_revoke_resp.status, StatusCode::CONFLICT);

    let allowed_resp = server
        .req_json(
            "POST",
            &target_perm_path,
            Some(&writer_cookie),
            &MutateRolePermissionRequest {
                permission_id: Permission::ProjectBoardRead.id().as_i64(),
                project_id: Some(proj_a.as_str().to_owned()),
                event_type: LedgerEventTypeWire::Granted,
            },
        )
        .await?;
    assert_eq!(allowed_resp.status, StatusCode::OK);
    assert_eq!(allowed_resp.header("cache-control"), Some("no-store"));
    let summary: RoleSummaryDto = allowed_resp.json()?;
    assert_eq!(summary.id, target_role.id.as_i64());
    assert_eq!(
        summary.effective.project_permission_ids,
        BTreeMap::from([(
            proj_a.as_str().to_owned(),
            vec![
                Permission::ProjectRead.id().as_i64(),
                Permission::ProjectBoardRead.id().as_i64(),
            ],
        )])
    );
    Ok(())
}

#[test]
fn ws_access_signal_scoping_separates_roles_and_links() -> Result<(), Box<dyn Error>> {
    let registry = PermissionRegistry::build_builtin()?;
    let role_a = RoleId::new(10)?;
    let role_b = RoleId::new(20)?;
    let link_a = AccessLinkId::new(100)?;
    let link_b = AccessLinkId::new(200)?;

    let bare_perms = fold_role_permissions(&registry, [])?;
    let roles_reader_perms = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: Permission::AccessRolesRead,
            scope: PermissionScope::Global,
            event_type: LedgerEventType::Granted,
        }],
    )?;
    let links_reader_perms = fold_role_permissions(
        &registry,
        [PermissionLedgerEvent {
            permission: Permission::AccessLinksRead,
            scope: PermissionScope::Global,
            event_type: LedgerEventType::Granted,
        }],
    )?;

    let subject_a = SocketSubject {
        auth_session: beamshift_core::access::AuthSessionId::new(1)?,
        role_id: role_a,
        link_id: link_a,
    };
    let subject_b = SocketSubject {
        auth_session: beamshift_core::access::AuthSessionId::new(2)?,
        role_id: role_b,
        link_id: link_b,
    };

    let role_a_signal = ChangeSignal::scoped(ChangeTopic::Access, ChangeScope::AccessRole(role_a));
    assert!(signal_allowed_for_permissions(
        &role_a_signal,
        &bare_perms,
        subject_a
    ));
    assert!(signal_allowed_for_permissions(
        &role_a_signal,
        &roles_reader_perms,
        subject_b
    ));
    assert!(!signal_allowed_for_permissions(
        &role_a_signal,
        &links_reader_perms,
        subject_b
    ));
    assert!(!signal_allowed_for_permissions(
        &role_a_signal,
        &bare_perms,
        subject_b
    ));

    let link_a_signal = ChangeSignal::scoped(ChangeTopic::Access, ChangeScope::AccessLink(link_a));
    assert!(signal_allowed_for_permissions(
        &link_a_signal,
        &bare_perms,
        subject_a
    ));
    assert!(signal_allowed_for_permissions(
        &link_a_signal,
        &links_reader_perms,
        subject_b
    ));
    assert!(!signal_allowed_for_permissions(
        &link_a_signal,
        &roles_reader_perms,
        subject_b
    ));
    assert!(!signal_allowed_for_permissions(
        &link_a_signal,
        &bare_perms,
        subject_b
    ));

    let general_access_signal = ChangeSignal::scoped(ChangeTopic::Access, ChangeScope::Access);
    assert!(signal_allowed_for_permissions(
        &general_access_signal,
        &roles_reader_perms,
        subject_b
    ));
    assert!(signal_allowed_for_permissions(
        &general_access_signal,
        &links_reader_perms,
        subject_b
    ));
    assert!(!signal_allowed_for_permissions(
        &general_access_signal,
        &bare_perms,
        subject_a
    ));
    Ok(())
}

#[test]
fn ws_drafts_signal_scoping_enforces_per_scope_read_permissions() -> Result<(), Box<dyn Error>> {
    let registry = PermissionRegistry::build_builtin()?;
    let subject = SocketSubject {
        auth_session: beamshift_core::access::AuthSessionId::new(1)?,
        role_id: RoleId::new(1)?,
        link_id: AccessLinkId::new(1)?,
    };
    let grant = |permission: Permission, project: &ProjectId| {
        fold_role_permissions(
            &registry,
            [PermissionLedgerEvent {
                permission,
                scope: PermissionScope::Project(project.clone()),
                event_type: LedgerEventType::Granted,
            }],
        )
    };
    let bare_perms = fold_role_permissions(&registry, [])?;
    let project_one = ProjectId::new("proj-ws-drafts-1");
    let project_two = ProjectId::new("proj-ws-drafts-2");
    let board_reader_p1 = grant(Permission::ProjectBoardRead, &project_one)?;
    let manager_reader_p1 = grant(Permission::ProjectManagerRead, &project_one)?;
    let vm_reader_p1 = grant(Permission::ProjectVmRead, &project_one)?;

    let board_p1 = ChangeSignal::for_project(ChangeTopic::BoardDrafts, project_one.clone());
    let board_p2 = ChangeSignal::for_project(ChangeTopic::BoardDrafts, project_two);
    let manager_p1 = ChangeSignal::for_project(ChangeTopic::ManagerDrafts, project_one.clone());
    let coding_p1 = ChangeSignal::for_project(ChangeTopic::CodingDrafts, project_one);

    for (signal, perms, expected) in [
        (&board_p1, &board_reader_p1, true),
        (&board_p2, &board_reader_p1, false),
        (&manager_p1, &board_reader_p1, false),
        (&coding_p1, &board_reader_p1, false),
        (&manager_p1, &manager_reader_p1, true),
        (&coding_p1, &manager_reader_p1, false),
        (&board_p1, &manager_reader_p1, false),
        (&coding_p1, &vm_reader_p1, true),
        (&manager_p1, &vm_reader_p1, false),
        (&board_p1, &vm_reader_p1, false),
        (&board_p1, &bare_perms, false),
        (&manager_p1, &bare_perms, false),
        (&coding_p1, &bare_perms, false),
    ] {
        assert_eq!(
            signal_allowed_for_permissions(signal, perms, subject),
            expected
        );
    }
    Ok(())
}

#[tokio::test]
async fn board_only_ws_reader_never_receives_manager_or_coding_draft_signals()
-> Result<(), Box<dyn Error>> {
    use beamshift_contracts::{DraftScopeKindWire, PutServerDraftRequest};

    let server = AccessApiTestServer::start("bs-acc-ws-drafts-iso").await?;
    let project_id = server.create_project("proj-ws-drafts-iso", "WS Drafts Isolation")?;

    let owner_role = server.owner_role_id()?;
    let (_, owner_cookie) = server.redeem_role_cookie(owner_role, None).await?;

    let board_role = server.store().create_role("Board Only Draft Reader")?;
    server.grant(
        board_role.id,
        Permission::ProjectBoardRead,
        PermissionScope::Project(project_id.clone()),
    )?;
    let (_, board_cookie) = server.redeem_role_cookie(board_role.id, None).await?;

    let (mut board_ws, _) = connect_raw_ws(server.addr, "/ws", &board_cookie).await??;
    assert!(matches!(
        recv_server_message(&mut board_ws).await?,
        ServerMessage::Hello { .. }
    ));

    let put_path = format!("/api/projects/{}/drafts", project_id.as_str());
    for (scope_kind, target_id) in [
        (DraftScopeKindWire::ManagerChat, "new"),
        (DraftScopeKindWire::CodingChat, "new"),
    ] {
        let resp = server
            .req_json(
                "PUT",
                &put_path,
                Some(&owner_cookie),
                &PutServerDraftRequest {
                    scope_kind,
                    target_id: target_id.to_owned(),
                    body: String::from("private chat draft"),
                    title: None,
                    attachment_ids: Vec::new(),
                    quotes: Vec::new(),
                    expected_revision: None,
                },
            )
            .await?;
        assert_eq!(resp.status, StatusCode::OK);
    }

    let board_put = server
        .req_json(
            "PUT",
            &put_path,
            Some(&owner_cookie),
            &PutServerDraftRequest {
                scope_kind: DraftScopeKindWire::BoardTask,
                target_id: String::from("new"),
                body: String::from("board task draft"),
                title: None,
                attachment_ids: Vec::new(),
                quotes: Vec::new(),
                expected_revision: None,
            },
        )
        .await?;
    assert_eq!(board_put.status, StatusCode::OK);

    loop {
        match recv_server_message(&mut board_ws).await? {
            ServerMessage::Changed {
                topic: beamshift_contracts::ChangeTopic::Access,
            } => {}
            other => {
                assert_eq!(
                    other,
                    ServerMessage::Changed {
                        topic: beamshift_contracts::ChangeTopic::BoardDrafts,
                    }
                );
                break;
            }
        }
    }
    drop(board_ws);
    server.finish().await
}

#[tokio::test]
async fn board_attribution_tracks_requests_relations_snippets_and_drafts()
-> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-battr-all").await?;
    let project_id = server.create_project("proj-attr-all", "Project Full Attribution")?;
    let role = server.store().create_role("Board Full Operator")?;
    server.grant(
        role.id,
        Permission::ProjectBoardWrite,
        PermissionScope::Project(project_id.clone()),
    )?;
    server.grant(
        role.id,
        Permission::ProjectBoardDecide,
        PermissionScope::Project(project_id.clone()),
    )?;
    let (link_id, cookie) = server
        .redeem_role_cookie(role.id, Some("Operator Box"))
        .await?;

    let m1 = create_test_milestone(&server, &project_id, &cookie, "M1").await?;
    let m2 = create_test_milestone(&server, &project_id, &cookie, "M2").await?;
    let t1 = create_test_task(&server, &project_id, &cookie, "Task One").await?;
    let t2 = create_test_task(&server, &project_id, &cookie, "Task Two").await?;

    exercise_request_attribution(&server, &cookie, t1.id).await?;
    exercise_relation_and_dependency_attribution(
        &server,
        &project_id,
        &cookie,
        t1.id,
        t2.id,
        m1.id,
        m2.id,
    )
    .await?;
    exercise_snippet_and_draft_attribution(&server, &cookie, t1.id).await?;

    let events = server
        .store()
        .list_board_events_since(&project_id, 0, 100)?;
    let expected_kinds = [
        BoardEventKind::RequestCreated,
        BoardEventKind::RequestAnswered,
        BoardEventKind::RequestDeleted,
        BoardEventKind::RelationChanged,
        BoardEventKind::SnippetChanged,
        BoardEventKind::DraftAttached,
        BoardEventKind::DraftDecided,
        BoardEventKind::DraftDeleted,
    ];
    for kind in expected_kinds {
        let matching: Vec<_> = events.iter().filter(|ev| ev.kind == kind).collect();
        assert!(!matching.is_empty(), "missing board event kind {kind:?}");
        assert!(
            matching.iter().all(|ev| ev.actor_link_id == Some(link_id)),
            "expected actor_link_id {link_id} on {kind:?} events"
        );
    }

    server.finish().await
}

async fn create_test_milestone(
    server: &AccessApiTestServer,
    project_id: &ProjectId,
    cookie: &str,
    title: &str,
) -> Result<MilestoneRecord, Box<dyn Error>> {
    let resp = server
        .req_json(
            "POST",
            &format!("/api/projects/{}/milestones", project_id.as_str()),
            Some(cookie),
            &CreateMilestoneRequest {
                title: title.to_owned(),
                description: String::new(),
            },
        )
        .await?;
    assert_eq!(resp.status, StatusCode::CREATED);
    Ok(resp.json()?)
}

async fn create_test_task(
    server: &AccessApiTestServer,
    project_id: &ProjectId,
    cookie: &str,
    title: &str,
) -> Result<TaskRecord, Box<dyn Error>> {
    let resp = server
        .req_json(
            "POST",
            &format!("/api/projects/{}/tasks", project_id.as_str()),
            Some(cookie),
            &CreateTaskRequest {
                title: title.to_owned(),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
                milestone_id: None,
                parent_task_id: None,
            },
        )
        .await?;
    assert_eq!(resp.status, StatusCode::CREATED);
    Ok(resp.json()?)
}

async fn exercise_request_attribution(
    server: &AccessApiTestServer,
    cookie: &str,
    task_id: i64,
) -> Result<(), Box<dyn Error>> {
    let req_resp = server
        .req_json(
            "POST",
            &format!("/api/tasks/{task_id}/requests"),
            Some(cookie),
            &CreateTaskRequestRequest {
                question: String::from("Need confirmation?"),
            },
        )
        .await?;
    assert_eq!(req_resp.status, StatusCode::CREATED);
    let created_req: TaskRequestRecord = req_resp.json()?;

    assert_eq!(
        server
            .req_json(
                "POST",
                &format!("/api/task-requests/{}/resolve", created_req.id),
                Some(cookie),
                &ResolveTaskRequestRequest {
                    status: TaskRequestStatusWire::Answered,
                    answer: String::from("Confirmed."),
                },
            )
            .await?
            .status,
        StatusCode::OK
    );
    assert_eq!(
        server
            .req(
                "DELETE",
                &format!("/api/task-requests/{}", created_req.id),
                Some(cookie),
            )
            .await?
            .status,
        StatusCode::NO_CONTENT
    );
    Ok(())
}

async fn exercise_relation_and_dependency_attribution(
    server: &AccessApiTestServer,
    project_id: &ProjectId,
    cookie: &str,
    from_task_id: i64,
    to_task_id: i64,
    milestone_id: i64,
    depends_on_milestone_id: i64,
) -> Result<(), Box<dyn Error>> {
    let rel_resp = server
        .req_json(
            "POST",
            &format!("/api/projects/{}/task-relations", project_id.as_str()),
            Some(cookie),
            &CreateTaskRelationRequest {
                from_task_id,
                to_task_id,
                kind: TaskRelationKindWire::DependsOn,
            },
        )
        .await?;
    assert_eq!(rel_resp.status, StatusCode::CREATED);
    let rel: TaskRelationRecord = rel_resp.json()?;
    assert_eq!(
        server
            .req(
                "DELETE",
                &format!("/api/task-relations/{}", rel.id),
                Some(cookie),
            )
            .await?
            .status,
        StatusCode::NO_CONTENT
    );

    let dep_resp = server
        .req_json(
            "POST",
            &format!(
                "/api/projects/{}/milestone-dependencies",
                project_id.as_str()
            ),
            Some(cookie),
            &CreateMilestoneDependencyRequest {
                milestone_id,
                depends_on_milestone_id,
            },
        )
        .await?;
    assert_eq!(dep_resp.status, StatusCode::CREATED);
    let dep: MilestoneDependencyRecord = dep_resp.json()?;
    assert_eq!(
        server
            .req(
                "DELETE",
                &format!("/api/milestone-dependencies/{}", dep.id),
                Some(cookie),
            )
            .await?
            .status,
        StatusCode::NO_CONTENT
    );
    Ok(())
}

async fn exercise_snippet_and_draft_attribution(
    server: &AccessApiTestServer,
    cookie: &str,
    task_id: i64,
) -> Result<(), Box<dyn Error>> {
    let snippet_resp = server
        .req_json(
            "POST",
            &format!("/api/tasks/{task_id}/snippets"),
            Some(cookie),
            &CreateTaskSnippetRequest {
                content: String::from("Important quote"),
                source: String::from("spec.md"),
            },
        )
        .await?;
    assert_eq!(snippet_resp.status, StatusCode::CREATED);
    let snippet: TaskSnippetRecord = snippet_resp.json()?;
    assert_eq!(
        server
            .req(
                "DELETE",
                &format!("/api/task-snippets/{}", snippet.id),
                Some(cookie),
            )
            .await?
            .status,
        StatusCode::NO_CONTENT
    );

    let rejected_draft_resp = server
        .req_json(
            "POST",
            &format!("/api/tasks/{task_id}/drafts"),
            Some(cookie),
            &serde_json::json!({
                "kind": "technical",
                "title": "Rejected Legacy Draft",
                "file_path": "drafts/legacy.md",
                "author": "Operator",
            }),
        )
        .await?;
    assert_eq!(rejected_draft_resp.status, StatusCode::BAD_REQUEST);
    let rejected_err: ApiErrorResponse = rejected_draft_resp.json()?;
    assert_eq!(rejected_err.code, "invalid_draft_kind");
    assert_eq!(rejected_err.message, "Draft kind must be design.");

    let draft_resp = server
        .req_json(
            "POST",
            &format!("/api/tasks/{task_id}/drafts"),
            Some(cookie),
            &CreateBoardDraftRequest {
                kind: DraftKindWire::Design,
                slug: None,
                title: String::from("Access Draft"),
                file_path: String::from("drafts/access.html"),
                author: String::from("Operator"),
            },
        )
        .await?;
    assert_eq!(draft_resp.status, StatusCode::CREATED);
    let draft: BoardDraftRecord = draft_resp.json()?;
    assert_eq!(
        server
            .req_json(
                "POST",
                &format!("/api/drafts/{}/decide", draft.id),
                Some(cookie),
                &DecideBoardDraftRequest {
                    action: DraftDecisionActionWire::Approve,
                    feedback: String::new(),
                },
            )
            .await?
            .status,
        StatusCode::OK
    );
    assert_eq!(
        server
            .req("DELETE", &format!("/api/drafts/{}", draft.id), Some(cookie))
            .await?
            .status,
        StatusCode::NO_CONTENT
    );
    Ok(())
}

#[tokio::test]
async fn subordinate_admins_cannot_mutate_or_revoke_superior_links_or_roles()
-> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-superset").await?;
    let owner_role_id = server.owner_role_id()?;
    let (owner_link_id, _) = server
        .redeem_role_cookie(owner_role_id, Some("Owner Session"))
        .await?;

    let superior_role = server.store().create_role("Superior Custom Role")?;
    server.grant(
        superior_role.id,
        Permission::HostDashboardRead,
        PermissionScope::Global,
    )?;
    server.grant(
        superior_role.id,
        Permission::AccessRolesRead,
        PermissionScope::Global,
    )?;
    let (superior_link_id, _) = server
        .redeem_role_cookie(superior_role.id, Some("Superior Session"))
        .await?;

    let subset_role = server.store().create_role("Subset Role")?;
    server.grant(
        subset_role.id,
        Permission::AccessRolesRead,
        PermissionScope::Global,
    )?;
    let (subset_link_id, _) = server
        .redeem_role_cookie(subset_role.id, Some("Subset Session"))
        .await?;

    assert_subordinate_link_superset_bounds(
        &server,
        [owner_link_id, superior_link_id],
        subset_link_id,
    )
    .await?;
    assert_subordinate_role_superset_bounds(
        &server,
        [owner_role_id, superior_role.id],
        subset_role.id,
    )
    .await?;

    server.finish().await
}

async fn assert_subordinate_link_superset_bounds(
    server: &AccessApiTestServer,
    forbidden_links: [AccessLinkId; 2],
    subset_link_id: AccessLinkId,
) -> Result<(), Box<dyn Error>> {
    let links_writer = server.store().create_role("Subordinate Links Admin")?;
    server.grant(
        links_writer.id,
        Permission::AccessLinksWrite,
        PermissionScope::Global,
    )?;
    let (_, links_cookie) = server
        .redeem_role_cookie(links_writer.id, Some("Sub Links Session"))
        .await?;

    for forbidden_link_id in forbidden_links {
        let patch_resp = server
            .req_json(
                "PATCH",
                &format!("/api/access/links/{}", forbidden_link_id.as_i64()),
                Some(&links_cookie),
                &UpdateAccessLinkRequest {
                    label: Some(String::from("Tampered")),
                },
            )
            .await?;
        assert_eq!(patch_resp.status, StatusCode::FORBIDDEN);

        let revoke_resp = server
            .req(
                "POST",
                &format!("/api/access/links/{}/revoke", forbidden_link_id.as_i64()),
                Some(&links_cookie),
            )
            .await?;
        assert_eq!(revoke_resp.status, StatusCode::FORBIDDEN);
    }

    let subset_patch = server
        .req_json(
            "PATCH",
            &format!("/api/access/links/{}", subset_link_id.as_i64()),
            Some(&links_cookie),
            &UpdateAccessLinkRequest {
                label: Some(String::from("Renamed Subset")),
            },
        )
        .await?;
    assert_eq!(subset_patch.status, StatusCode::OK);

    let subset_revoke = server
        .req(
            "POST",
            &format!("/api/access/links/{}/revoke", subset_link_id.as_i64()),
            Some(&links_cookie),
        )
        .await?;
    assert_eq!(subset_revoke.status, StatusCode::OK);
    Ok(())
}

async fn assert_subordinate_role_superset_bounds(
    server: &AccessApiTestServer,
    forbidden_roles: [RoleId; 2],
    subset_role_id: RoleId,
) -> Result<(), Box<dyn Error>> {
    let roles_writer = server.store().create_role("Subordinate Roles Admin")?;
    server.grant(
        roles_writer.id,
        Permission::AccessRolesWrite,
        PermissionScope::Global,
    )?;
    let (_, roles_cookie) = server
        .redeem_role_cookie(roles_writer.id, Some("Sub Roles Session"))
        .await?;

    for forbidden_role_id in forbidden_roles {
        let rename_resp = server
            .req_json(
                "PATCH",
                &format!("/api/access/roles/{}", forbidden_role_id.as_i64()),
                Some(&roles_cookie),
                &UpdateRoleRequest {
                    name: String::from("Hijacked Name"),
                },
            )
            .await?;
        assert_eq!(rename_resp.status, StatusCode::FORBIDDEN);

        let delete_resp = server
            .req(
                "DELETE",
                &format!("/api/access/roles/{}", forbidden_role_id.as_i64()),
                Some(&roles_cookie),
            )
            .await?;
        assert_eq!(delete_resp.status, StatusCode::FORBIDDEN);

        for event_type in [LedgerEventTypeWire::Granted, LedgerEventTypeWire::Revoked] {
            let mutate_resp = server
                .req_json(
                    "POST",
                    &format!(
                        "/api/access/roles/{}/permissions",
                        forbidden_role_id.as_i64()
                    ),
                    Some(&roles_cookie),
                    &MutateRolePermissionRequest {
                        permission_id: Permission::AccessRolesRead.id().as_i64(),
                        project_id: None,
                        event_type,
                    },
                )
                .await?;
            assert_eq!(mutate_resp.status, StatusCode::FORBIDDEN);
        }
    }

    let allowed_rename = server
        .req_json(
            "PATCH",
            &format!("/api/access/roles/{}", subset_role_id.as_i64()),
            Some(&roles_cookie),
            &UpdateRoleRequest {
                name: String::from("Renamed Subset Role"),
            },
        )
        .await?;
    assert_eq!(allowed_rename.status, StatusCode::OK);

    let allowed_revoke_perm = server
        .req_json(
            "POST",
            &format!("/api/access/roles/{}/permissions", subset_role_id.as_i64()),
            Some(&roles_cookie),
            &MutateRolePermissionRequest {
                permission_id: Permission::AccessRolesRead.id().as_i64(),
                project_id: None,
                event_type: LedgerEventTypeWire::Revoked,
            },
        )
        .await?;
    assert_eq!(allowed_revoke_perm.status, StatusCode::OK);

    let allowed_delete = server
        .req(
            "DELETE",
            &format!("/api/access/roles/{}", subset_role_id.as_i64()),
            Some(&roles_cookie),
        )
        .await?;
    assert_eq!(allowed_delete.status, StatusCode::NO_CONTENT);
    Ok(())
}

#[tokio::test]
async fn access_links_write_implies_access_roles_read_on_http_routes() -> Result<(), Box<dyn Error>>
{
    let server = AccessApiTestServer::start("bs-acc-links-roles-read").await?;
    let owner_role_id = server.owner_role_id()?;

    let links_writer = server.store().create_role("Links Only Writer")?;
    server.grant(
        links_writer.id,
        Permission::AccessLinksWrite,
        PermissionScope::Global,
    )?;
    let (_, cookie) = server
        .redeem_role_cookie(links_writer.id, Some("Links Writer Session"))
        .await?;

    let list_roles_resp = server
        .req("GET", "/api/access/roles", Some(&cookie))
        .await?;
    assert_eq!(list_roles_resp.status, StatusCode::OK);
    let roles: Vec<RoleSummaryDto> = list_roles_resp.json()?;
    assert!(roles.iter().any(|r| r.id == owner_role_id.as_i64()));

    let get_role_resp = server
        .req(
            "GET",
            &format!("/api/access/roles/{}", owner_role_id.as_i64()),
            Some(&cookie),
        )
        .await?;
    assert_eq!(get_role_resp.status, StatusCode::OK);

    let create_role_resp = server
        .req_json(
            "POST",
            "/api/access/roles",
            Some(&cookie),
            &CreateRoleRequest {
                name: String::from("Should Fail"),
            },
        )
        .await?;
    assert_eq!(create_role_resp.status, StatusCode::FORBIDDEN);

    server.finish().await
}

#[tokio::test]
async fn delete_role_archives_when_only_inactive_links_exist_and_preserves_audit()
-> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-role-archive").await?;
    let owner_role_id = server.owner_role_id()?;
    let (_, owner_cookie) = server
        .redeem_role_cookie(owner_role_id, Some("Owner Session"))
        .await?;

    let created_role: RoleSummaryDto = server
        .req_json(
            "POST",
            "/api/access/roles",
            Some(&owner_cookie),
            &CreateRoleRequest {
                name: String::from("Ephemeral Role"),
            },
        )
        .await?
        .json()?;
    let created_link: CreateAccessLinkResponse = server
        .req_json(
            "POST",
            "/api/access/links",
            Some(&owner_cookie),
            &CreateAccessLinkRequest {
                role_id: created_role.id,
                label: Some(String::from("Temp Invite")),
                single_use: true,
                ttl_mins: Some(10),
            },
        )
        .await?
        .json()?;

    let delete_in_use = server
        .req(
            "DELETE",
            &format!("/api/access/roles/{}", created_role.id),
            Some(&owner_cookie),
        )
        .await?;
    assert_eq!(delete_in_use.status, StatusCode::CONFLICT);
    let conflict_err: ApiErrorResponse = delete_in_use.json()?;
    assert_eq!(conflict_err.code, "role_in_use");
    assert!(conflict_err.message.contains("active access links"));
    assert!(conflict_err.message.contains("active sessions"));

    assert_eq!(
        server
            .req(
                "POST",
                &format!("/api/access/links/{}/revoke", created_link.link.id),
                Some(&owner_cookie),
            )
            .await?
            .status,
        StatusCode::OK
    );
    assert_eq!(
        server
            .req(
                "DELETE",
                &format!("/api/access/roles/{}", created_role.id),
                Some(&owner_cookie),
            )
            .await?
            .status,
        StatusCode::NO_CONTENT
    );

    assert_archived_role_audit_and_name_reuse(
        &server,
        &owner_cookie,
        created_role.id,
        created_link.link.id,
    )
    .await?;

    server.finish().await
}

async fn assert_archived_role_audit_and_name_reuse(
    server: &AccessApiTestServer,
    owner_cookie: &str,
    archived_role_id: i64,
    historical_link_id: i64,
) -> Result<(), Box<dyn Error>> {
    let remaining_roles: Vec<RoleSummaryDto> = server
        .req("GET", "/api/access/roles", Some(owner_cookie))
        .await?
        .json()?;
    assert!(remaining_roles.iter().all(|r| r.id != archived_role_id));

    let links: Vec<AccessLinkDto> = server
        .req("GET", "/api/access/links", Some(owner_cookie))
        .await?
        .json()?;
    let historical = links
        .iter()
        .find(|item| item.id == historical_link_id)
        .ok_or("expected historical revoked link to remain listed")?;
    assert_eq!(historical.role_name, "Ephemeral Role");
    assert_eq!(historical.status, AccessLinkStatusWire::Revoked);

    assert_eq!(
        server
            .req_json(
                "PATCH",
                &format!("/api/access/links/{historical_link_id}"),
                Some(owner_cookie),
                &UpdateAccessLinkRequest {
                    label: Some(String::from("Archived Invite")),
                },
            )
            .await?
            .status,
        StatusCode::OK
    );

    let recreated_resp = server
        .req_json(
            "POST",
            "/api/access/roles",
            Some(owner_cookie),
            &CreateRoleRequest {
                name: String::from("Ephemeral Role"),
            },
        )
        .await?;
    assert_eq!(recreated_resp.status, StatusCode::CREATED);
    let recreated: RoleSummaryDto = recreated_resp.json()?;
    assert_ne!(recreated.id, archived_role_id);
    Ok(())
}

#[tokio::test]
async fn health_and_ws_hello_expose_non_empty_component_hashes() -> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("component-hashes").await?;
    let owner_role = server.owner_role_id()?;
    let (_owner_link_id, owner_cookie) = server.redeem_role_cookie(owner_role, None).await?;

    let health_resp = server.req("GET", "/health", None).await?;
    assert_eq!(health_resp.status, StatusCode::OK);
    let health: beamshift_contracts::HealthStatus = health_resp.json()?;
    assert_eq!(
        health.web_assets_hash.as_deref(),
        Some(beamshift_server::build_info::WEB_ASSETS_HASH)
    );
    assert!(!beamshift_server::build_info::WEB_ASSETS_HASH.is_empty());
    assert_eq!(
        health
            .components
            .get_known(beamshift_contracts::ComponentKind::WebAssets),
        Some(beamshift_server::build_info::WEB_ASSETS_HASH)
    );
    assert_eq!(
        health
            .components
            .get_known(beamshift_contracts::ComponentKind::Server),
        Some(beamshift_server::build_info::SERVER_BUILD_HASH)
    );
    assert_eq!(
        health
            .components
            .get_known(beamshift_contracts::ComponentKind::Daemon),
        Some(beamshift_server::build_info::DAEMON_BUILD_HASH)
    );
    assert_eq!(
        health
            .components
            .get_known(beamshift_contracts::ComponentKind::Agentd),
        Some(beamshift_server::build_info::AGENTD_BUILD_HASH)
    );
    assert!(!beamshift_server::build_info::SERVER_BUILD_HASH.is_empty());
    assert!(!beamshift_server::build_info::DAEMON_BUILD_HASH.is_empty());
    assert!(!beamshift_server::build_info::AGENTD_BUILD_HASH.is_empty());

    let mut request = format!("ws://{}/ws", server.addr).into_client_request()?;
    let previous = request
        .headers_mut()
        .insert("Cookie", HeaderValue::from_str(&owner_cookie)?);
    assert!(previous.is_none());
    let (mut ws, _) = tokio_tungstenite::connect_async(request).await?;
    let hello = recv_server_message(&mut ws).await?;
    match hello {
        ServerMessage::Hello {
            protocol_version,
            boot_id,
            web_assets_hash,
            components,
            ..
        } => {
            assert_eq!(protocol_version, beamshift_contracts::PROTOCOL_VERSION);
            assert!(boot_id.is_some());
            assert_eq!(
                web_assets_hash.as_deref(),
                Some(beamshift_server::build_info::WEB_ASSETS_HASH)
            );
            assert_eq!(components, health.components);
        }
        other => return Err(format!("expected Hello, got {other:?}").into()),
    }
    drop(ws);
    server.finish().await
}

async fn assert_blocks_and_tail_access(
    server: &AccessApiTestServer,
    blocks_path: &str,
    tail_path: &str,
    conv_id: i64,
    allowed_cookie: &str,
    denied_cookie: &str,
) -> Result<(), Box<dyn Error>> {
    use beamshift_contracts::{ManagerBlocksPageResponse, ManagerBlocksTailResponse};

    let denied_blocks = server.req("GET", blocks_path, Some(denied_cookie)).await?;
    assert_eq!(denied_blocks.status, StatusCode::NOT_FOUND);
    let denied_blocks_err: ApiErrorResponse = denied_blocks.json()?;
    assert_eq!(denied_blocks_err.code, "not_found");

    let denied_tail = server.req("GET", tail_path, Some(denied_cookie)).await?;
    assert_eq!(denied_tail.status, StatusCode::NOT_FOUND);
    let denied_tail_err: ApiErrorResponse = denied_tail.json()?;
    assert_eq!(denied_tail_err.code, "not_found");

    let blocks_resp = server.req("GET", blocks_path, Some(allowed_cookie)).await?;
    assert_eq!(blocks_resp.status, StatusCode::OK);
    let page: ManagerBlocksPageResponse = blocks_resp.json()?;
    assert_eq!(page.conversation_id, conv_id);
    assert_eq!(page.blocks.len(), 1);

    let tail_resp = server.req("GET", tail_path, Some(allowed_cookie)).await?;
    assert_eq!(tail_resp.status, StatusCode::OK);
    let tail: ManagerBlocksTailResponse = tail_resp.json()?;
    assert!(!tail.delta.reset_required);
    assert_eq!(tail.delta.blocks.len(), 1);
    Ok(())
}

#[tokio::test]
async fn pagination_blocks_and_tail_routes_enforce_manager_and_coding_read_permissions()
-> Result<(), Box<dyn Error>> {
    use beamshift_core::ledger::{BlockPayload, ConversationKind, LedgerStore, NewBlock, Role};

    let server = AccessApiTestServer::start("bs-acc-page").await?;
    let project_id = server.create_project("proj-page-rbac", "Page RBAC")?;
    let sample_pair = [
        NewBlock::visible(BlockPayload::Text {
            role: Role::User,
            content: String::from("q1"),
            queued_from: None,
        }),
        NewBlock::visible(BlockPayload::Text {
            role: Role::Assistant,
            content: String::from("a1"),
            queued_from: None,
        }),
    ];
    let (mgr_conv, mgr_ids) = server
        .store()
        .create_conversation_with_settled_blocks(&project_id, &sample_pair)?;
    let (cod_conv, cod_ids) = server
        .store()
        .create_conversation_with_settled_blocks_for_kind(
            &project_id,
            ConversationKind::Coding,
            None,
            &sample_pair,
        )?;

    let mgr_role = server.store().create_role("Manager Reader")?;
    server.grant(
        mgr_role.id,
        Permission::ProjectManagerRead,
        PermissionScope::Project(project_id.clone()),
    )?;
    let (_, mgr_cookie) = server.redeem_role_cookie(mgr_role.id, None).await?;

    let vm_role = server.store().create_role("VM Reader")?;
    server.grant(
        vm_role.id,
        Permission::ProjectVmRead,
        PermissionScope::Project(project_id.clone()),
    )?;
    let (_, vm_cookie) = server.redeem_role_cookie(vm_role.id, None).await?;

    let pid = project_id.as_str();
    assert_blocks_and_tail_access(
        &server,
        &format!(
            "/api/projects/{pid}/manager/conversations/{}/blocks?before_block_id={}",
            mgr_conv.id.as_i64(),
            mgr_ids[1].as_i64()
        ),
        &format!(
            "/api/projects/{pid}/manager/conversations/{}/tail?after_block_id={}",
            mgr_conv.id.as_i64(),
            mgr_ids[0].as_i64()
        ),
        mgr_conv.id.as_i64(),
        &mgr_cookie,
        &vm_cookie,
    )
    .await?;

    assert_blocks_and_tail_access(
        &server,
        &format!(
            "/api/projects/{pid}/sessions/conversations/{}/blocks?before_block_id={}",
            cod_conv.id.as_i64(),
            cod_ids[1].as_i64()
        ),
        &format!(
            "/api/projects/{pid}/sessions/conversations/{}/tail?after_block_id={}",
            cod_conv.id.as_i64(),
            cod_ids[0].as_i64()
        ),
        cod_conv.id.as_i64(),
        &vm_cookie,
        &mgr_cookie,
    )
    .await?;

    assert_cross_kind_and_cross_project_pagination_isolation(
        &server,
        &project_id,
        (
            mgr_conv.id.as_i64(),
            mgr_ids[0].as_i64(),
            mgr_ids[1].as_i64(),
        ),
        (
            cod_conv.id.as_i64(),
            cod_ids[0].as_i64(),
            cod_ids[1].as_i64(),
        ),
    )
    .await?;

    server.finish().await
}

async fn assert_cross_kind_and_cross_project_pagination_isolation(
    server: &AccessApiTestServer,
    project_id: &ProjectId,
    (mgr_conv_id, mgr_first_id, mgr_second_id): (i64, i64, i64),
    (cod_conv_id, cod_first_id, cod_second_id): (i64, i64, i64),
) -> Result<(), Box<dyn Error>> {
    let other_project_id = server.create_project("proj-page-other", "Other Page Project")?;
    let both_role = server.store().create_role("Both Manager And VM Reader")?;
    for scope_project in [project_id, &other_project_id] {
        server.grant(
            both_role.id,
            Permission::ProjectManagerRead,
            PermissionScope::Project(scope_project.clone()),
        )?;
        server.grant(
            both_role.id,
            Permission::ProjectVmRead,
            PermissionScope::Project(scope_project.clone()),
        )?;
    }
    let (_, both_cookie) = server.redeem_role_cookie(both_role.id, None).await?;
    let pid = project_id.as_str();
    let other_pid = other_project_id.as_str();

    let mismatched_routes = [
        format!(
            "/api/projects/{pid}/manager/conversations/{cod_conv_id}/blocks?before_block_id={cod_second_id}"
        ),
        format!(
            "/api/projects/{pid}/manager/conversations/{cod_conv_id}/tail?after_block_id={cod_first_id}"
        ),
        format!(
            "/api/projects/{pid}/sessions/conversations/{mgr_conv_id}/blocks?before_block_id={mgr_second_id}"
        ),
        format!(
            "/api/projects/{pid}/sessions/conversations/{mgr_conv_id}/tail?after_block_id={mgr_first_id}"
        ),
        format!(
            "/api/projects/{other_pid}/manager/conversations/{mgr_conv_id}/blocks?before_block_id={mgr_second_id}"
        ),
        format!(
            "/api/projects/{other_pid}/manager/conversations/{mgr_conv_id}/tail?after_block_id={mgr_first_id}"
        ),
        format!(
            "/api/projects/{other_pid}/sessions/conversations/{cod_conv_id}/blocks?before_block_id={cod_second_id}"
        ),
        format!(
            "/api/projects/{other_pid}/sessions/conversations/{cod_conv_id}/tail?after_block_id={cod_first_id}"
        ),
    ];
    for path in &mismatched_routes {
        let resp = server.req("GET", path, Some(&both_cookie)).await?;
        assert_eq!(resp.status, StatusCode::NOT_FOUND, "path: {path}");
        let err: ApiErrorResponse = resp.json()?;
        assert_eq!(err.code, "conversation_not_found", "path: {path}");
    }
    Ok(())
}

#[tokio::test]
async fn dictate_ws_enforces_per_scope_rbac_and_closes_on_live_permission_revocation()
-> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-dictate").await?;
    let p1 = server.create_project("proj-dict-1", "Dictate Project 1")?;
    let p2 = server.create_project("proj-dict-2", "Dictate Project 2")?;

    let mgr_role = server.store().create_role("Dictate Manager Writer")?;
    server.grant(
        mgr_role.id,
        Permission::ProjectManagerWrite,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, mgr_cookie) = server.redeem_role_cookie(mgr_role.id, None).await?;

    let vm_role = server.store().create_role("Dictate VM User")?;
    server.grant(
        vm_role.id,
        Permission::ProjectVmUse,
        PermissionScope::Project(p1.clone()),
    )?;
    let (_, vm_cookie) = server.redeem_role_cookie(vm_role.id, None).await?;

    assert_dictate_forbidden(&server, &p1, &p2, &mgr_cookie, &vm_cookie).await?;

    let (mut mgr_ws, _) = connect_raw_ws(
        server.addr,
        &dictate_ws_path(&p1, "manager_chat"),
        &mgr_cookie,
    )
    .await??;
    let (mut vm_ws, _) = connect_raw_ws(
        server.addr,
        &dictate_ws_path(&p1, "coding_chat"),
        &vm_cookie,
    )
    .await??;

    let owner_role_id = server.owner_role_id()?;
    let (_, owner_cookie) = server.redeem_role_cookie(owner_role_id, None).await?;
    revoke_project_permission(
        &server,
        &owner_cookie,
        mgr_role.id,
        Permission::ProjectManagerWrite,
        &p1,
    )
    .await?;
    assert!(wait_for_ws_close(&mut mgr_ws).await);

    revoke_project_permission(
        &server,
        &owner_cookie,
        vm_role.id,
        Permission::ProjectVmUse,
        &p1,
    )
    .await?;
    assert!(wait_for_ws_close(&mut vm_ws).await);

    server.finish().await
}

fn dictate_ws_path(project_id: &ProjectId, scope_kind: &str) -> String {
    format!(
        "/ws/manager/dictate?project_id={}&scope_kind={scope_kind}&target_id=new",
        project_id.as_str()
    )
}

async fn connect_raw_ws(
    addr: SocketAddr,
    path: &str,
    cookie: &str,
) -> Result<
    Result<
        (
            tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<TcpStream>>,
            tokio_tungstenite::tungstenite::handshake::client::Response,
        ),
        tokio_tungstenite::tungstenite::Error,
    >,
    Box<dyn Error>,
> {
    let mut request = format!("ws://{addr}{path}").into_client_request()?;
    let prev = request
        .headers_mut()
        .insert("Cookie", HeaderValue::from_str(cookie)?);
    assert!(prev.is_none());
    Ok(tokio_tungstenite::connect_async(request).await)
}

async fn assert_dictate_forbidden(
    server: &AccessApiTestServer,
    p1: &ProjectId,
    p2: &ProjectId,
    mgr_cookie: &str,
    vm_cookie: &str,
) -> Result<(), Box<dyn Error>> {
    let denied_cases = [
        (dictate_ws_path(p1, "coding_chat"), mgr_cookie),
        (dictate_ws_path(p2, "manager_chat"), mgr_cookie),
        (dictate_ws_path(p1, "manager_chat"), vm_cookie),
        (dictate_ws_path(p2, "coding_chat"), vm_cookie),
    ];
    for (path, cookie) in denied_cases {
        match connect_raw_ws(server.addr, &path, cookie).await? {
            Err(tokio_tungstenite::tungstenite::Error::Http(resp)) => {
                assert_eq!(resp.status(), StatusCode::NOT_FOUND);
            }
            other => return Err(format!("expected 404 Not Found, got {other:?}").into()),
        }
    }
    Ok(())
}

async fn revoke_project_permission(
    server: &AccessApiTestServer,
    owner_cookie: &str,
    role_id: RoleId,
    permission: Permission,
    project_id: &ProjectId,
) -> Result<(), Box<dyn Error>> {
    let resp = server
        .req_json(
            "POST",
            &format!("/api/access/roles/{}/permissions", role_id.as_i64()),
            Some(owner_cookie),
            &MutateRolePermissionRequest {
                permission_id: permission.id().as_i64(),
                project_id: Some(project_id.as_str().to_owned()),
                event_type: LedgerEventTypeWire::Revoked,
            },
        )
        .await?;
    assert_eq!(resp.status, StatusCode::OK);
    Ok(())
}

#[tokio::test]
async fn models_settings_rbac_and_catalog_ws_broadcast() -> Result<(), Box<dyn Error>> {
    let server = AccessApiTestServer::start("bs-acc-models").await?;
    let viewer_role = server.store().create_role("Models Viewer")?;
    let manager_role = server.store().create_role("Models Manager")?;
    server.grant(
        manager_role.id,
        Permission::HostHarnessesManage,
        PermissionScope::Global,
    )?;
    let (_, viewer_cookie) = server.redeem_role_cookie(viewer_role.id, None).await?;
    let (_, manager_cookie) = server.redeem_role_cookie(manager_role.id, None).await?;

    let denied = server
        .req("GET", "/api/settings/models", Some(&viewer_cookie))
        .await?;
    assert_eq!(denied.status, StatusCode::FORBIDDEN);
    assert_eq!(denied.header("cache-control"), Some("no-store"));

    let allowed = server
        .req("GET", "/api/settings/models", Some(&manager_cookie))
        .await?;
    assert_eq!(allowed.status, StatusCode::OK);
    assert_eq!(allowed.header("cache-control"), Some("no-store"));

    let (mut ws, _) = connect_raw_ws(server.addr, "/ws", &manager_cookie).await??;
    let first_msg = timeout(Duration::from_secs(3), ws.next())
        .await?
        .ok_or("ws closed before hello")??;
    assert!(matches!(first_msg, WsMessage::Text(_)));

    let policy_resp = server
        .req_json(
            "PUT",
            "/api/settings/models/policy",
            Some(&manager_cookie),
            &beamshift_contracts::UpdateModelsPolicyRequest {
                enforce_allowlist: true,
            },
        )
        .await?;
    assert_eq!(policy_resp.status, StatusCode::OK);

    let mut saw_catalog_topic = false;
    for _ in 0..8 {
        if let Ok(Some(Ok(WsMessage::Text(text)))) =
            timeout(Duration::from_secs(2), ws.next()).await
            && let Ok(ServerMessage::Changed {
                topic: WireTopic::Catalog,
            }) = serde_json::from_str::<ServerMessage>(&text)
        {
            saw_catalog_topic = true;
            break;
        }
    }
    assert!(saw_catalog_topic, "expected ChangeTopic::Catalog over WS");

    server.finish().await
}
