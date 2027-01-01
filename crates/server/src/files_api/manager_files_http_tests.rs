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
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::api::tests::StopVmRouteFixture;
use crate::routes::build_router;

use super::security_http_tests::http_get;

pub(super) struct TestServer {
    pub(super) fixture: StopVmRouteFixture,
    pub(super) addr: SocketAddr,
    shutdown: CancellationToken,
    server_task: JoinHandle<()>,
}

impl TestServer {
    pub(super) async fn start(prefix: &str) -> Result<Self, Box<dyn Error>> {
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

    pub(super) fn store(&self) -> &SqliteStore {
        &self.fixture.context.store
    }

    pub(super) fn create_project(&self, id: &str, name: &str) -> Result<ProjectId, Box<dyn Error>> {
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

    pub(super) async fn create_role_cookie(
        &self,
        name: &str,
        permission: Permission,
        scope: PermissionScope,
    ) -> Result<String, Box<dyn Error>> {
        let role = self.store().create_role(name)?;
        self.grant(role.id, permission, scope)?;
        self.redeem_role_cookie(role.id).await
    }

    pub(super) async fn finish(self) -> Result<(), Box<dyn Error>> {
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
    assert_eq!(inline_resp.body_text()?, "<h1>PM Report</h1>");
    assert_eq!(
        inline_resp.header("content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_eq!(
        inline_resp.header("x-content-type-options"),
        Some("nosniff")
    );
    assert_eq!(
        inline_resp.header("content-security-policy"),
        Some("sandbox allow-scripts")
    );
    assert_eq!(
        inline_resp.header("cache-control"),
        Some("private, no-store")
    );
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
    assert_eq!(
        force_dl.header("content-security-policy"),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(force_dl.header("cache-control"), Some("private, no-store"));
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
    assert_eq!(nested_resp.body_text()?, "hello nested");
    assert_eq!(
        nested_resp.header("content-type"),
        Some("application/octet-stream")
    );
    assert_eq!(
        nested_resp.header("content-security-policy"),
        Some("default-src 'none'; sandbox")
    );
    assert_eq!(
        nested_resp.header("cache-control"),
        Some("private, no-store")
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
        let body_text = resp.body_text()?;
        assert!(
            !body_text.contains("PM Report") && !body_text.contains("secret"),
            "response body leaked protected contents for GET {path}"
        );
    }
    Ok(())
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
