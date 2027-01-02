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
    PermissionScope, RoleId,
};
use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_session::{HarnessSessionId, ManagerSessionStore};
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

use super::AGY_CACHE_CONTROL;
use super::test_support::{
    OTHER_AGY_CONV_ID, SAMPLE_AGY_CONV_ID, SAMPLE_PNG_BYTES, SAMPLE_SHOT_REL, agy_harness_id,
    path_str, write_file_with_parents,
};

pub(super) struct AgyBrainHttpServer {
    pub(super) fixture: StopVmRouteFixture,
    pub(super) addr: SocketAddr,
    shutdown: CancellationToken,
    server_task: JoinHandle<()>,
}

impl AgyBrainHttpServer {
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

    pub(super) fn create_project(&self, id: &str) -> Result<(ProjectId, PathBuf), Box<dyn Error>> {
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

    pub(super) fn grant(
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

    pub(super) async fn redeem_role_cookie(
        &self,
        role_id: RoleId,
    ) -> Result<String, Box<dyn Error>> {
        let (link, secret) = self.store().create_access_link(&CreateAccessLinkSpec {
            role_id,
            label: Some(String::from("agy-brain-test")),
            single_use: true,
            ttl_secs: Some(600),
            created_by_link_id: None,
        })?;
        assert_eq!(link.role_id, role_id);
        let redeem_path = format!("/auth/redeem?token={}", secret.expose_secret());
        let (status, headers, _body) = http_get(self.addr, &redeem_path, None, &[]).await?;
        assert_eq!(status, StatusCode::SEE_OTHER);
        let set_cookie = header_str(&headers, "set-cookie").ok_or("missing Set-Cookie header")?;
        Ok(set_cookie
            .split(';')
            .next()
            .ok_or("empty Set-Cookie header")?
            .to_owned())
    }

    pub(super) fn seed_conversation_brain(
        &self,
        conv_id: ConversationId,
    ) -> Result<(), Box<dyn Error>> {
        let agy = agy_harness_id()?;
        let sid = HarnessSessionId::new(SAMPLE_AGY_CONV_ID);
        let saved = self
            .store()
            .upsert_manager_session(conv_id, &agy, Some(&sid), None)?;
        assert_eq!(saved.conversation_id, conv_id);

        let agy_state = self
            .fixture
            .context
            .manager_vms
            .session_dir(conv_id)
            .join("agy-state/brain");
        let brain_dir = agy_state.join(SAMPLE_AGY_CONV_ID);
        write_file_with_parents(&brain_dir.join(SAMPLE_SHOT_REL), SAMPLE_PNG_BYTES)?;
        write_file_with_parents(
            &brain_dir.join("scratch/preview.html"),
            b"<!doctype html><h1>ok</h1>",
        )?;
        write_file_with_parents(
            &brain_dir.join("scratch/legacy.htm"),
            b"<!doctype html><p>htm</p>",
        )?;
        write_file_with_parents(
            &brain_dir.join("scratch/diagram.svg"),
            b"\x3csvg xmlns=\"http://www.w3.org/2000/svg\"\x3e<script>alert(1)</script>\x3c/svg\x3e",
        )?;
        write_file_with_parents(
            &brain_dir.join(".system_generated/logs/transcript.jsonl"),
            b"secret-transcript\n",
        )?;
        write_file_with_parents(
            &brain_dir.join("nested/.system_generated/secret.png"),
            SAMPLE_PNG_BYTES,
        )?;
        write_file_with_parents(
            &agy_state.join(OTHER_AGY_CONV_ID).join(SAMPLE_SHOT_REL),
            b"other-session-bytes",
        )?;
        let outside = self.fixture.dir.path.join("host-secret.png");
        fs::write(&outside, b"host-secret")?;
        symlink(&outside, brain_dir.join("escape.png"))?;
        Ok(())
    }

    pub(super) async fn finish(self) -> Result<(), Box<dyn Error>> {
        self.shutdown.cancel();
        self.server_task.await?;
        self.fixture.shutdown_context().await;
        Ok(())
    }
}

pub(super) fn header_str<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    headers.get(name).and_then(|v| v.to_str().ok())
}

pub(super) fn assert_security_headers(headers: &HeaderMap, expected_csp: &str, context: &str) {
    assert_eq!(
        header_str(headers, "content-security-policy"),
        Some(expected_csp),
        "unexpected CSP for {context}"
    );
    assert_eq!(
        header_str(headers, "cache-control"),
        Some(AGY_CACHE_CONTROL),
        "unexpected Cache-Control for {context}"
    );
}

pub(super) async fn http_get(
    addr: SocketAddr,
    path: &str,
    cookie: Option<&str>,
    extra_headers: &[(&str, &str)],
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
    for (name, value) in extra_headers {
        builder = builder.header(*name, *value);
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
