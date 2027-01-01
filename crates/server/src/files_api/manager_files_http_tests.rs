// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::symlink;
use std::sync::Arc;

use axum::http::StatusCode;
use beamshift_core::access::{
    AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec, LedgerEventType, Permission,
    PermissionScope, RoleId,
};
use beamshift_core::ledger::{ConversationKind, LedgerStore};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_store::SqliteStore;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::api::tests::StopVmRouteFixture;
use crate::routes::build_router;

struct HttpReply {
    status: StatusCode,
    headers: Vec<(String, String)>,
    body: String,
}

impl HttpReply {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

struct TestServer {
    fixture: StopVmRouteFixture,
    addr: SocketAddr,
    shutdown: CancellationToken,
    server_task: JoinHandle<()>,
}

impl TestServer {
    async fn start(prefix: &str) -> Result<Self, Box<dyn Error>> {
        let (fixture, tabs_changed) = StopVmRouteFixture::new(prefix).await?;
        drop(tabs_changed);
        let shutdown = CancellationToken::new();
        let app = build_router(Arc::clone(&fixture.context));
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let server_shutdown = shutdown.clone();
        let server_task = tokio::spawn(async move {
            let result = axum::serve(listener, app)
                .with_graceful_shutdown(async move { server_shutdown.cancelled().await })
                .await;
            assert!(result.is_ok());
        });
        Ok(Self {
            fixture,
            addr,
            shutdown,
            server_task,
        })
    }

    fn store(&self) -> &SqliteStore {
        &self.fixture.context.store
    }

    fn create_project(&self, id: &str, name: &str) -> Result<ProjectId, Box<dyn Error>> {
        let root = self.fixture.dir.path.join(id);
        fs::create_dir_all(&root)?;
        let project_id = ProjectId::new(id);
        let created = self.store().create_project(&NewProject {
            id: project_id.clone(),
            name: name.to_owned(),
            root_path: root.to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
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

    async fn redeem_role_cookie(&self, role_id: RoleId) -> Result<String, Box<dyn Error>> {
        let (_, secret) = self.store().create_access_link(&CreateAccessLinkSpec {
            role_id,
            label: Some(String::from("manager-files-test")),
            single_use: true,
            ttl_secs: Some(600),
            created_by_link_id: None,
        })?;
        let redeem_path = format!("/auth/redeem?token={}", secret.expose_secret());
        let response = http_get(self.addr, &redeem_path, None).await?;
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

    async fn create_role_cookie(
        &self,
        name: &str,
        permission: Permission,
        scope: PermissionScope,
    ) -> Result<String, Box<dyn Error>> {
        let role = self.store().create_role(name)?;
        self.grant(role.id, permission, scope)?;
        self.redeem_role_cookie(role.id).await
    }

    async fn finish(self) -> Result<(), Box<dyn Error>> {
        self.shutdown.cancel();
        self.server_task.await?;
        self.fixture.shutdown_context().await;
        Ok(())
    }
}

struct SeededManagerWorkspaces {
    alpha_primary_cid: i64,
    alpha_sibling_cid: i64,
    beta_cid: i64,
    coding_cid: i64,
    scratch_cid: i64,
    alpha_pm_cookie: String,
    alpha_files_cookie: String,
    beta_pm_cookie: String,
}

async fn seed_workspaces(server: &TestServer) -> Result<SeededManagerWorkspaces, Box<dyn Error>> {
    let alpha_project = server.create_project("proj-a", "Alpha")?;
    let beta_project = server.create_project("proj-b", "Beta")?;

    let alpha_primary = server.store().create_conversation(&alpha_project)?;
    let alpha_sibling = server.store().create_conversation(&alpha_project)?;
    let beta_conv = server.store().create_conversation(&beta_project)?;
    let coding_conv = server.store().create_conversation_for_kind(
        &alpha_project,
        ConversationKind::Coding,
        None,
    )?;
    let scratch_dir = server.fixture.dir.path.join("scratch-http");
    fs::create_dir_all(&scratch_dir)?;
    let (scratch_conv, _) = server.store().create_scratch_conversation(
        "scratch-http",
        &scratch_dir.to_string_lossy(),
        &[],
    )?;

    let primary_ws = server
        .fixture
        .context
        .manager_vms
        .workspace_dir(alpha_primary.id);
    let sibling_ws = server
        .fixture
        .context
        .manager_vms
        .workspace_dir(alpha_sibling.id);
    let beta_ws = server
        .fixture
        .context
        .manager_vms
        .workspace_dir(beta_conv.id);
    let coding_ws = server
        .fixture
        .context
        .manager_vms
        .workspace_dir(coding_conv.id);
    fs::create_dir_all(primary_ws.join("nested/dir"))?;
    fs::create_dir_all(&sibling_ws)?;
    fs::create_dir_all(&beta_ws)?;
    fs::create_dir_all(&coding_ws)?;

    fs::write(primary_ws.join("report.html"), "<h1>PM Report</h1>")?;
    fs::write(primary_ws.join("nested/dir/notes.md"), "hello nested")?;
    fs::write(sibling_ws.join("only-sibling.txt"), "sibling secret")?;
    fs::write(beta_ws.join("only-beta.txt"), "project beta secret")?;
    fs::write(coding_ws.join("coding.txt"), "coding secret")?;

    let outside = server.fixture.dir.path.join("outside-secret.txt");
    fs::write(&outside, "outside secret")?;
    symlink(&outside, primary_ws.join("escape-outside.txt"))?;
    symlink(
        sibling_ws.join("only-sibling.txt"),
        primary_ws.join("escape-sibling.txt"),
    )?;

    let alpha_pm_cookie = server
        .create_role_cookie(
            "pm-read-alpha",
            Permission::ProjectManagerRead,
            PermissionScope::Project(alpha_project.clone()),
        )
        .await?;
    let alpha_files_cookie = server
        .create_role_cookie(
            "files-only-alpha",
            Permission::ProjectFilesRead,
            PermissionScope::Project(alpha_project),
        )
        .await?;
    let beta_pm_cookie = server
        .create_role_cookie(
            "pm-read-beta",
            Permission::ProjectManagerRead,
            PermissionScope::Project(beta_project),
        )
        .await?;

    Ok(SeededManagerWorkspaces {
        alpha_primary_cid: alpha_primary.id.as_i64(),
        alpha_sibling_cid: alpha_sibling.id.as_i64(),
        beta_cid: beta_conv.id.as_i64(),
        coding_cid: coding_conv.id.as_i64(),
        scratch_cid: scratch_conv.id.as_i64(),
        alpha_pm_cookie,
        alpha_files_cookie,
        beta_pm_cookie,
    })
}

async fn assert_authorized_reads(
    addr: SocketAddr,
    seeded: &SeededManagerWorkspaces,
) -> Result<(), Box<dyn Error>> {
    let cid = seeded.alpha_primary_cid;
    let cookie = Some(seeded.alpha_pm_cookie.as_str());

    let inline_resp = http_get(
        addr,
        &format!("/api/projects/proj-a/manager/conversations/{cid}/files/report.html"),
        cookie,
    )
    .await?;
    assert_eq!(inline_resp.status, StatusCode::OK);
    assert_eq!(inline_resp.body, "<h1>PM Report</h1>");
    assert_eq!(
        inline_resp.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        inline_resp.header("x-content-type-options"),
        Some("nosniff")
    );
    assert_eq!(inline_resp.header("cache-control"), Some("no-cache"));
    assert_eq!(inline_resp.header("content-disposition"), None);

    let force_dl = http_get(
        addr,
        &format!("/api/projects/proj-a/manager/conversations/{cid}/files/report.html?download=1"),
        cookie,
    )
    .await?;
    assert_eq!(force_dl.status, StatusCode::OK);
    assert_eq!(
        force_dl.header("content-type"),
        Some("application/octet-stream")
    );
    assert!(
        force_dl
            .header("content-disposition")
            .is_some_and(|disp| disp.starts_with("attachment; filename=\"report.html\""))
    );

    let nested_resp = http_get(
        addr,
        &format!("/api/projects/proj-a/manager/conversations/{cid}/files/nested/dir/notes.md"),
        cookie,
    )
    .await?;
    assert_eq!(nested_resp.status, StatusCode::OK);
    assert_eq!(nested_resp.body, "hello nested");
    assert_eq!(
        nested_resp.header("content-type"),
        Some("application/octet-stream")
    );
    assert!(
        nested_resp
            .header("content-disposition")
            .is_some_and(|disp| disp.starts_with("attachment; filename=\"notes.md\""))
    );
    Ok(())
}

async fn assert_rejected_requests(
    addr: SocketAddr,
    seeded: &SeededManagerWorkspaces,
) -> Result<(), Box<dyn Error>> {
    let cid = seeded.alpha_primary_cid;
    let sibling = seeded.alpha_sibling_cid;
    let alpha_cookie = Some(seeded.alpha_pm_cookie.as_str());

    let cases = [
        (
            format!("/api/projects/proj-a/manager/conversations/{cid}/files/report.html"),
            None,
            StatusCode::UNAUTHORIZED,
        ),
        (
            format!("/api/projects/proj-a/manager/conversations/{cid}/files/report.html"),
            Some(seeded.alpha_files_cookie.as_str()),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/api/projects/proj-a/manager/conversations/{cid}/files/report.html"),
            Some(seeded.beta_pm_cookie.as_str()),
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "/api/projects/proj-a/manager/conversations/{}/files/only-beta.txt",
                seeded.beta_cid
            ),
            alpha_cookie,
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "/api/projects/proj-a/manager/conversations/{}/files/coding.txt",
                seeded.coding_cid
            ),
            alpha_cookie,
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "/api/projects/proj-a/manager/conversations/{}/files/report.html",
                seeded.scratch_cid
            ),
            alpha_cookie,
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/api/projects/proj-a/manager/conversations/{cid}/files/only-sibling.txt"),
            alpha_cookie,
            StatusCode::NOT_FOUND,
        ),
        (
            format!("/api/projects/proj-a/manager/conversations/{cid}/files/nested/dir"),
            alpha_cookie,
            StatusCode::BAD_REQUEST,
        ),
        (
            format!(
                "/api/projects/proj-a/manager/conversations/{cid}/files/%2e%2e/conv-{sibling}/only-sibling.txt"
            ),
            alpha_cookie,
            StatusCode::FORBIDDEN,
        ),
        (
            format!(
                "/api/projects/proj-a/manager/conversations/{cid}/files/nested/%2e%2e/%2e%2e/outside-secret.txt"
            ),
            alpha_cookie,
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/api/projects/proj-a/manager/conversations/{cid}/files/escape-outside.txt"),
            alpha_cookie,
            StatusCode::FORBIDDEN,
        ),
        (
            format!("/api/projects/proj-a/manager/conversations/{cid}/files/escape-sibling.txt"),
            alpha_cookie,
            StatusCode::FORBIDDEN,
        ),
    ];

    for (path, cookie, expected) in cases {
        let resp = http_get(addr, &path, cookie).await?;
        assert_eq!(resp.status, expected, "unexpected status for GET {path}");
        assert!(
            !resp.body.contains("PM Report") && !resp.body.contains("secret"),
            "response body leaked protected contents for GET {path}"
        );
    }
    Ok(())
}

async fn http_get(
    addr: SocketAddr,
    path: &str,
    cookie: Option<&str>,
) -> Result<HttpReply, Box<dyn Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    let cookie_header = cookie
        .map(|value| format!("Cookie: {value}\r\n"))
        .unwrap_or_default();
    let raw_request = format!(
        "GET {path} HTTP/1.1\r\nHost: 127.0.0.1\r\n{cookie_header}Connection: close\r\n\r\n"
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
    Ok(HttpReply {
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
async fn manager_workspace_files_route_enforces_access_isolation_and_confinement()
-> Result<(), Box<dyn Error>> {
    let server = TestServer::start("beamshift-manager-files-http").await?;
    let seeded = seed_workspaces(&server).await?;
    assert_authorized_reads(server.addr, &seeded).await?;
    assert_rejected_requests(server.addr, &seeded).await?;
    server.finish().await
}
