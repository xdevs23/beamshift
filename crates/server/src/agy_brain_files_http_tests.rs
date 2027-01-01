// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fs;
use std::net::SocketAddr;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;

use axum::http::{HeaderMap, StatusCode};
use beamshift_core::access::{
    AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec, LedgerEventType, Permission,
    PermissionScope, RoleId, SEEDED_OWNER_ROLE_NAME,
};
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_store::SqliteStore;
use http_body_util::{BodyExt, Empty};
use hyper::Request;
use hyper::body::Bytes;
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::api::tests::StopVmRouteFixture;
use crate::routes::build_router;

use super::{SAMPLE_AGY_CONV_ID, SAMPLE_PNG_BYTES, path_str, write_file_with_parents};

struct AgyBrainHttpServer {
    fixture: StopVmRouteFixture,
    addr: SocketAddr,
    shutdown: CancellationToken,
    server_task: JoinHandle<()>,
}

impl AgyBrainHttpServer {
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

    fn create_project(&self, id: &str) -> Result<(ProjectId, PathBuf), Box<dyn Error>> {
        let root = self.fixture.dir.path.join(id);
        fs::create_dir_all(&root)?;
        let project_id = ProjectId::new(id);
        let created = self.store().create_project(&NewProject {
            id: project_id.clone(),
            name: id.to_owned(),
            root_path: path_str(&root)?,
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        assert_eq!(created.id, project_id);
        Ok((project_id, root))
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
        let (link, secret) = self.store().create_access_link(&CreateAccessLinkSpec {
            role_id,
            label: Some(String::from("agy-brain-test")),
            single_use: true,
            ttl_secs: Some(600),
            created_by_link_id: None,
        })?;
        assert_eq!(link.role_id, role_id);
        let redeem_path = format!("/auth/redeem?token={}", secret.expose_secret());
        let (status, headers, _body) = http_get(self.addr, &redeem_path, None).await?;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let set_cookie = header_str(&headers, "set-cookie").ok_or("missing Set-Cookie header")?;
        Ok(set_cookie
            .split(';')
            .next()
            .ok_or("empty Set-Cookie header")?
            .to_owned())
    }

    fn seed_conversation_brain(&self, conv_id: ConversationId) -> Result<(), Box<dyn Error>> {
        let brain_dir = self
            .fixture
            .context
            .manager_vms
            .session_dir(conv_id)
            .join("agy-state/brain")
            .join(SAMPLE_AGY_CONV_ID);
        write_file_with_parents(
            &brain_dir.join("scratch/live4/04-garage-crafts.png"),
            SAMPLE_PNG_BYTES,
        )?;
        write_file_with_parents(
            &brain_dir.join(".system_generated/logs/transcript.jsonl"),
            b"secret-transcript\n",
        )?;
        write_file_with_parents(
            &brain_dir.join("nested/.system_generated/secret.png"),
            SAMPLE_PNG_BYTES,
        )?;
        let outside = self.fixture.dir.path.join("host-secret.png");
        fs::write(&outside, b"host-secret")?;
        symlink(&outside, brain_dir.join("escape.png"))?;
        Ok(())
    }

    async fn finish(self) -> Result<(), Box<dyn Error>> {
        self.shutdown.cancel();
        self.server_task.await?;
        self.fixture.shutdown_context().await;
        Ok(())
    }
}

fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

async fn http_get(
    addr: SocketAddr,
    path: &str,
    cookie: Option<&str>,
) -> Result<(StatusCode, HeaderMap, Vec<u8>), Box<dyn Error>> {
    let stream = TcpStream::connect(addr).await?;
    let (mut sender, conn) = hyper::client::conn::http1::handshake(TokioIo::new(stream)).await?;
    let conn_task = tokio::spawn(async move {
        if let Err(err) = conn.await {
            eprintln!("test http connection ended: {err}");
        }
    });
    let mut builder = Request::builder()
        .method("GET")
        .uri(path)
        .header("host", addr.to_string());
    if let Some(cookie_value) = cookie {
        builder = builder.header("cookie", cookie_value);
    }
    let response = sender
        .send_request(builder.body(Empty::<Bytes>::new())?)
        .await?;
    let status = response.status();
    let headers = response.headers().clone();
    let body = response.into_body().collect().await?.to_bytes().to_vec();
    conn_task.abort();
    Ok((status, headers, body))
}

async fn assert_authorized_and_denied(
    addr: SocketAddr,
    url: &str,
    owner_cookie: &str,
    empty_cookie: &str,
    expected_denied: StatusCode,
) -> Result<(), Box<dyn Error>> {
    let (status, headers, body) = http_get(addr, url, Some(owner_cookie)).await?;
    assert_eq!(status, StatusCode::OK, "expected 200 for {url}");
    assert_eq!(header_str(&headers, "content-type"), Some("image/png"));
    assert_eq!(
        header_str(&headers, "x-content-type-options"),
        Some("nosniff")
    );
    assert!(header_str(&headers, "content-disposition").is_none());
    assert_eq!(body, SAMPLE_PNG_BYTES);

    let (dl_status, dl_headers, _) =
        http_get(addr, &format!("{url}?download=1"), Some(owner_cookie)).await?;
    assert_eq!(dl_status, StatusCode::OK);
    assert_eq!(
        header_str(&dl_headers, "content-type"),
        Some("application/octet-stream")
    );
    assert!(
        header_str(&dl_headers, "content-disposition")
            .is_some_and(|v| v.starts_with("attachment;"))
    );

    let (denied_status, _, _) = http_get(addr, url, Some(empty_cookie)).await?;
    assert_eq!(denied_status, expected_denied, "RBAC denial for {url}");
    Ok(())
}

async fn assert_confinement_rejections(
    addr: SocketAddr,
    owner_cookie: &str,
    proj_a: &ProjectId,
    proj_b: &ProjectId,
    pm_conv_id: ConversationId,
    coding_conv_id: ConversationId,
) -> Result<(), Box<dyn Error>> {
    let coding_base = format!(
        "/api/projects/{}/sessions/conversations/{}/agy-brain",
        proj_a.as_str(),
        coding_conv_id.as_i64(),
    );
    let rejection_cases = [
        (
            format!(
                "/api/projects/{}/sessions/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/live4/04-garage-crafts.png",
                proj_b.as_str(),
                coding_conv_id.as_i64(),
            ),
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "/api/projects/{}/sessions/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/live4/04-garage-crafts.png",
                proj_a.as_str(),
                pm_conv_id.as_i64(),
            ),
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "/api/scratch/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/live4/04-garage-crafts.png",
                coding_conv_id.as_i64(),
            ),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("{coding_base}/{SAMPLE_AGY_CONV_ID}/.system_generated/logs/transcript.jsonl"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("{coding_base}/{SAMPLE_AGY_CONV_ID}/nested/.system_generated/secret.png"),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("{coding_base}/{SAMPLE_AGY_CONV_ID}/%2e%2e/host-secret.png"),
            StatusCode::FORBIDDEN,
        ),
        (
            format!("{coding_base}/-leading-dash/scratch/live4/04-garage-crafts.png"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("{coding_base}/bad..id/scratch/live4/04-garage-crafts.png"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("{coding_base}/bad%20id/scratch/live4/04-garage-crafts.png"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("{coding_base}/{SAMPLE_AGY_CONV_ID}/escape.png"),
            StatusCode::FORBIDDEN,
        ),
    ];
    for (url, expected_status) in rejection_cases {
        let (status, _, _) = http_get(addr, &url, Some(owner_cookie)).await?;
        assert_eq!(status, expected_status, "unexpected status for {url}");
    }
    Ok(())
}

#[tokio::test]
async fn http_routes_enforce_rbac_scope_confinement_and_inline_headers()
-> Result<(), Box<dyn Error>> {
    let server = AgyBrainHttpServer::start("beamshift-agy-brain-http").await?;
    let (proj_a, _) = server.create_project("proj-a")?;
    let (proj_b, _) = server.create_project("proj-b")?;

    let pm_conv = server.store().create_conversation(&proj_a)?;
    let coding_conv =
        server
            .store()
            .create_conversation_for_kind(&proj_a, ConversationKind::Coding, None)?;
    let scratch_dir = server.fixture.dir.path.join("scratch-http");
    fs::create_dir_all(&scratch_dir)?;
    let (scratch_conv, _) = server.store().create_scratch_conversation(
        "scratch-http",
        &path_str(&scratch_dir)?,
        &[],
    )?;
    for conv_id in [pm_conv.id, coding_conv.id, scratch_conv.id] {
        server.seed_conversation_brain(conv_id)?;
    }

    let owner_role = server
        .store()
        .get_role_by_name(SEEDED_OWNER_ROLE_NAME)?
        .ok_or("missing seeded owner role")?;
    let owner_cookie = server.redeem_role_cookie(owner_role.id).await?;
    let empty_role = server.store().create_role("no-perms")?;
    let empty_cookie = server.redeem_role_cookie(empty_role.id).await?;

    let pm_only_role = server.store().create_role("pm-only-proj-a")?;
    server.grant(
        pm_only_role.id,
        Permission::ProjectManagerRead,
        PermissionScope::Project(proj_a.clone()),
    )?;
    let pm_only_cookie = server.redeem_role_cookie(pm_only_role.id).await?;

    let vm_only_role = server.store().create_role("vm-only-proj-a")?;
    server.grant(
        vm_only_role.id,
        Permission::ProjectVmRead,
        PermissionScope::Project(proj_a.clone()),
    )?;
    let vm_only_cookie = server.redeem_role_cookie(vm_only_role.id).await?;

    let pm_url = format!(
        "/api/projects/{}/manager/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/live4/04-garage-crafts.png",
        proj_a.as_str(),
        pm_conv.id.as_i64(),
    );
    let coding_url = format!(
        "/api/projects/{}/sessions/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/live4/04-garage-crafts.png",
        proj_a.as_str(),
        coding_conv.id.as_i64(),
    );
    let scratch_url = format!(
        "/api/scratch/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/scratch/live4/04-garage-crafts.png",
        scratch_conv.id.as_i64(),
    );

    for (url, denied) in [
        (&pm_url, StatusCode::NOT_FOUND),
        (&coding_url, StatusCode::NOT_FOUND),
        (&scratch_url, StatusCode::FORBIDDEN),
    ] {
        assert_authorized_and_denied(server.addr, url, &owner_cookie, &empty_cookie, denied)
            .await?;
    }

    assert_eq!(
        http_get(server.addr, &pm_url, Some(&pm_only_cookie))
            .await?
            .0,
        StatusCode::OK
    );
    assert_eq!(
        http_get(server.addr, &coding_url, Some(&pm_only_cookie))
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        http_get(server.addr, &coding_url, Some(&vm_only_cookie))
            .await?
            .0,
        StatusCode::OK
    );
    assert_eq!(
        http_get(server.addr, &pm_url, Some(&vm_only_cookie))
            .await?
            .0,
        StatusCode::NOT_FOUND
    );

    assert_confinement_rejections(
        server.addr,
        &owner_cookie,
        &proj_a,
        &proj_b,
        pm_conv.id,
        coding_conv.id,
    )
    .await?;

    server.finish().await
}
