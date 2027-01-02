// SPDX-License-Identifier: AGPL-3.0-only

mod authorization_tests;

use std::error::Error;
use std::fs;
use std::os::unix::fs::symlink;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::body::to_bytes;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE, REFERRER_POLICY,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{Method, StatusCode};
use axum::response::IntoResponse;
use beamshift_contracts::{TaskEvidenceKindWire, TaskEvidenceRecord};
use beamshift_core::access::{
    AccessStore, AppendPermissionEventSpec, LedgerEventType, Permission, PermissionScope,
};
use beamshift_core::board::{BoardStore, NewTask, TaskStatus};
use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::TabId;
use serde::Deserialize;
use serde_json::json;

use crate::api::tests::StopVmRouteFixture;
use crate::auth_test_support::{owner_session, session_for_role};
use crate::board_api::get_board;
use crate::files_api::ServeFileQuery;
use crate::mcp_tools::{CallToolResult, McpToolContext, ToolInvocation, call_tool};
use crate::task_claims::ClaimRuntime;

use super::serve_evidence_content;

#[derive(Deserialize)]
struct AddedEvidenceOutput {
    id: i64,
}

async fn seed_evidence_fixture()
-> Result<(StopVmRouteFixture, ProjectId, ProjectId, PathBuf, i64), Box<dyn Error>> {
    let (fixture, tabs_changed) = StopVmRouteFixture::new("beamshift-evidence-api").await?;
    drop(tabs_changed);

    let repo_a = fixture.context.data_dir.join("repo-a");
    let repo_b = fixture.context.data_dir.join("repo-b");
    fs::create_dir_all(&repo_a)?;
    fs::create_dir_all(&repo_b)?;

    let project_a = ProjectId::new("proj-ev-a");
    let project_b = ProjectId::new("proj-ev-b");
    drop(fixture.context.store.create_project(&NewProject {
        id: project_a.clone(),
        name: String::from("Evidence A"),
        root_path: repo_a.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);
    drop(fixture.context.store.create_project(&NewProject {
        id: project_b.clone(),
        name: String::from("Evidence B"),
        root_path: repo_b.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?);

    let task = fixture.context.store.create_task(
        &NewTask {
            project_id: project_a.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: String::from("Evidence target task"),
            description: String::new(),
            status: Some(TaskStatus::InProgress),
            track: None,
            task_type: None,
        },
        None,
    )?;

    Ok((fixture, project_a, project_b, repo_a, task.id.as_i64()))
}

async fn add_file_evidence_via_mcp(
    fixture: &StopVmRouteFixture,
    project_id: &ProjectId,
    task_id: i64,
    title: &str,
    reference: &str,
) -> Result<i64, Box<dyn Error>> {
    let principal = tab_principal(project_id);
    let result = invoke_add_file_evidence(fixture, &principal, task_id, title, reference).await?;
    assert!(!result.is_error.unwrap_or(false), "expected ok tool result");
    let first = result
        .content
        .first()
        .ok_or("missing tool result content")?;
    let text = serde_json::to_value(first)?;
    let raw = text
        .get("text")
        .and_then(|v| v.as_str())
        .ok_or("expected text content block")?;
    let parsed: AddedEvidenceOutput = serde_json::from_str(raw)?;
    Ok(parsed.id)
}

fn tab_principal(project_id: &ProjectId) -> McpPrincipal {
    McpPrincipal::for_role(
        String::from("jti-ev-test"),
        McpSubject::Tab(TabId::new("tab-ev-1")),
        project_id.clone(),
        McpRole::ManualSession,
        String::from("Coding Agent"),
    )
}

async fn invoke_add_file_evidence(
    fixture: &StopVmRouteFixture,
    principal: &McpPrincipal,
    task_id: i64,
    title: &str,
    reference: &str,
) -> Result<CallToolResult, Box<dyn Error>> {
    let ctx = McpToolContext {
        store: &fixture.context.store,
        data_dir: &fixture.context.data_dir,
        bus: &fixture.context.bus,
        schedule_notify: &fixture.context.schedule_notify,
        subagents: &fixture.context.subagents,
        claim_runtime: ClaimRuntime::from_context(&fixture.context),
        draft_renderer: Arc::clone(&fixture.context.draft_renderer),
    };
    let invocation = call_tool(
        &ctx,
        principal,
        "board_add_evidence",
        Some(json!({
            "task_id": task_id,
            "kind": "file",
            "title": title,
            "reference": reference,
            "summary": "Attached verification output.",
        })),
    )
    .await;
    let ToolInvocation::Result(result) = invocation else {
        return Err("board_add_evidence was not dispatched".into());
    };
    Ok(result)
}

#[tokio::test]
async fn snapshots_and_serves_inline_download_and_head() -> Result<(), Box<dyn Error>> {
    let (fixture, project_a, _, repo_a, task_id) = seed_evidence_fixture().await?;
    let png_bytes = b"\x89PNG\r\n\x1a\nshot-bytes";
    let html_bytes = b"<!doctype html><html><body><h1>Report</h1></body></html>";
    fs::write(repo_a.join("shot.png"), png_bytes)?;
    fs::write(repo_a.join("report.html"), html_bytes)?;

    let png_id =
        add_file_evidence_via_mcp(&fixture, &project_a, task_id, "Screenshot", "shot.png").await?;
    let html_id =
        add_file_evidence_via_mcp(&fixture, &project_a, task_id, "HTML report", "report.html")
            .await?;

    let owner = owner_session(&fixture.context.store)?;
    let Json(snapshot) = get_board(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(project_a.as_str().to_owned()),
    )
    .await
    .map_err(|err| format!("get_board failed: {}", err.into_response().status()))?;

    let png_record = snapshot
        .evidence
        .iter()
        .find(|item| item.id == png_id)
        .ok_or("missing png evidence in snapshot")?;
    assert!(png_record.has_content);
    assert_eq!(png_record.filename.as_deref(), Some("shot.png"));
    assert_eq!(png_record.size_bytes, Some(u64::try_from(png_bytes.len())?));
    assert!(png_record.is_image);
    assert_eq!(png_record.mime_type.as_deref(), Some("image/png"));

    let html_record = snapshot
        .evidence
        .iter()
        .find(|item| item.id == html_id)
        .ok_or("missing html evidence in snapshot")?;
    assert!(html_record.has_content);
    assert!(!html_record.is_image);
    assert_eq!(html_record.mime_type.as_deref(), Some("text/html"));

    let inline_resp = serve_evidence_content(
        owner.clone(),
        Method::GET,
        State(Arc::clone(&fixture.context)),
        AxumPath((project_a.as_str().to_owned(), png_id)),
        Query(ServeFileQuery::default()),
    )
    .await;
    assert_eq!(inline_resp.status(), StatusCode::OK);
    assert_eq!(inline_resp.headers()[CONTENT_TYPE], "image/png");
    assert_eq!(inline_resp.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert_eq!(
        inline_resp.headers()[CONTENT_SECURITY_POLICY],
        "default-src 'none'; sandbox"
    );
    assert_eq!(inline_resp.headers()[CACHE_CONTROL], "private, no-store");
    assert!(
        inline_resp.headers()[CONTENT_DISPOSITION]
            .to_str()?
            .starts_with("inline; ")
    );
    let body = to_bytes(inline_resp.into_body(), 1024).await?;
    assert_eq!(&body[..], png_bytes);

    let dl_resp = serve_evidence_content(
        owner.clone(),
        Method::GET,
        State(Arc::clone(&fixture.context)),
        AxumPath((project_a.as_str().to_owned(), png_id)),
        Query(ServeFileQuery {
            download: Some(1),
            inline: None,
        }),
    )
    .await;
    assert_eq!(dl_resp.status(), StatusCode::OK);
    assert_eq!(dl_resp.headers()[CONTENT_TYPE], "application/octet-stream");
    assert_eq!(dl_resp.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
    assert!(
        dl_resp.headers()[CONTENT_DISPOSITION]
            .to_str()?
            .starts_with("attachment; ")
    );

    let head_resp = serve_evidence_content(
        owner,
        Method::HEAD,
        State(Arc::clone(&fixture.context)),
        AxumPath((project_a.as_str().to_owned(), png_id)),
        Query(ServeFileQuery::default()),
    )
    .await;
    assert_eq!(head_resp.status(), StatusCode::OK);
    for response in [&dl_resp, &head_resp] {
        assert_eq!(response.headers()[REFERRER_POLICY], "no-referrer");
        assert_eq!(response.headers()[CACHE_CONTROL], "private, no-store");
    }
    assert!(to_bytes(head_resp.into_body(), 1024).await?.is_empty());

    Ok(())
}

#[tokio::test]
async fn html_reports_are_served_under_an_offline_sandbox_policy() -> Result<(), Box<dyn Error>> {
    let (fixture, project_a, _, repo_a, task_id) = seed_evidence_fixture().await?;
    fs::write(repo_a.join("report.html"), "<html><h1>Report</h1></html>")?;
    let html_id =
        add_file_evidence_via_mcp(&fixture, &project_a, task_id, "HTML report", "report.html")
            .await?;

    let html_resp = serve_evidence_content(
        owner_session(&fixture.context.store)?,
        Method::GET,
        State(Arc::clone(&fixture.context)),
        AxumPath((project_a.as_str().to_owned(), html_id)),
        Query(ServeFileQuery::default()),
    )
    .await;
    assert_eq!(html_resp.status(), StatusCode::OK);
    assert_eq!(
        html_resp.headers()[CONTENT_TYPE],
        "text/html; charset=utf-8"
    );
    assert_eq!(
        html_resp.headers()[CONTENT_SECURITY_POLICY],
        "default-src 'none'; style-src 'unsafe-inline'; img-src data:; font-src data:; sandbox"
    );
    assert_eq!(html_resp.headers()[REFERRER_POLICY], "no-referrer");
    assert_eq!(html_resp.headers()[CACHE_CONTROL], "private, no-store");
    Ok(())
}

#[tokio::test]
async fn enforces_project_board_read_rbac_and_cross_project_404() -> Result<(), Box<dyn Error>> {
    let (fixture, project_a, project_b, repo_a, task_id) = seed_evidence_fixture().await?;
    fs::write(repo_a.join("shot.png"), b"\x89PNG\r\n\x1a\nshot-bytes")?;
    let png_id =
        add_file_evidence_via_mcp(&fixture, &project_a, task_id, "Screenshot", "shot.png").await?;

    let owner = owner_session(&fixture.context.store)?;
    let cross_project = serve_evidence_content(
        owner.clone(),
        Method::GET,
        State(Arc::clone(&fixture.context)),
        AxumPath((project_b.as_str().to_owned(), png_id)),
        Query(ServeFileQuery::default()),
    )
    .await;
    assert_eq!(cross_project.status(), StatusCode::NOT_FOUND);

    let unknown_id = serve_evidence_content(
        owner,
        Method::GET,
        State(Arc::clone(&fixture.context)),
        AxumPath((project_a.as_str().to_owned(), 999_999)),
        Query(ServeFileQuery::default()),
    )
    .await;
    assert_eq!(unknown_id.status(), StatusCode::NOT_FOUND);

    let empty_role = fixture.context.store.create_role("no-board-access")?;
    let restricted = session_for_role(&fixture.context.store, empty_role.id)?;
    let denied = serve_evidence_content(
        restricted,
        Method::GET,
        State(Arc::clone(&fixture.context)),
        AxumPath((project_a.as_str().to_owned(), png_id)),
        Query(ServeFileQuery::default()),
    )
    .await;
    assert_eq!(denied.status(), StatusCode::NOT_FOUND);
    assert_eq!(denied.headers()[REFERRER_POLICY], "no-referrer");

    let granted_entry =
        fixture
            .context
            .store
            .append_permission_event(&AppendPermissionEventSpec {
                role_id: empty_role.id,
                scope: PermissionScope::Project(project_a.clone()),
                permission: Permission::ProjectBoardRead,
                event_type: LedgerEventType::Granted,
                actor_link_id: None,
            })?;
    assert_eq!(granted_entry.event_type, LedgerEventType::Granted);

    let board_reader = session_for_role(&fixture.context.store, empty_role.id)?;
    let allowed = serve_evidence_content(
        board_reader.clone(),
        Method::GET,
        State(Arc::clone(&fixture.context)),
        AxumPath((project_a.as_str().to_owned(), png_id)),
        Query(ServeFileQuery::default()),
    )
    .await;
    assert_eq!(allowed.status(), StatusCode::OK);

    let denied_other_project = serve_evidence_content(
        board_reader,
        Method::GET,
        State(Arc::clone(&fixture.context)),
        AxumPath((project_b.as_str().to_owned(), png_id)),
        Query(ServeFileQuery::default()),
    )
    .await;
    assert_eq!(denied_other_project.status(), StatusCode::NOT_FOUND);

    Ok(())
}

#[tokio::test]
async fn falls_back_without_snapshotting_for_symlinks_traversal_and_logical_refs()
-> Result<(), Box<dyn Error>> {
    let (fixture, project_a, _, repo_a, task_id) = seed_evidence_fixture().await?;
    let outside_secret = fixture.context.data_dir.join("outside-secret.txt");
    fs::write(&outside_secret, b"do-not-leak")?;
    symlink(&outside_secret, repo_a.join("escape.txt"))?;

    let symlink_id =
        add_file_evidence_via_mcp(&fixture, &project_a, task_id, "Symlink ref", "escape.txt")
            .await?;
    let traversal_id = add_file_evidence_via_mcp(
        &fixture,
        &project_a,
        task_id,
        "Traversal ref",
        "../outside-secret.txt",
    )
    .await?;
    let logical_id = add_file_evidence_via_mcp(
        &fixture,
        &project_a,
        task_id,
        "Logical ref",
        "docs/not-present-yet.md",
    )
    .await?;

    let owner = owner_session(&fixture.context.store)?;
    let Json(snapshot) = get_board(
        owner.clone(),
        State(Arc::clone(&fixture.context)),
        AxumPath(project_a.as_str().to_owned()),
    )
    .await
    .map_err(|err| format!("get_board failed: {}", err.into_response().status()))?;

    for id in [symlink_id, traversal_id, logical_id] {
        let rec = snapshot
            .evidence
            .iter()
            .find(|item| item.id == id)
            .ok_or("missing fallback evidence record")?;
        assert!(!rec.has_content, "evidence {id} must not be snapshotted");
        assert_eq!(rec.filename, None);
        assert_eq!(rec.size_bytes, None);
        assert!(!rec.is_image);
        assert_eq!(rec.mime_type, None);

        let resp = serve_evidence_content(
            owner.clone(),
            Method::GET,
            State(Arc::clone(&fixture.context)),
            AxumPath((project_a.as_str().to_owned(), id)),
            Query(ServeFileQuery::default()),
        )
        .await;
        assert_eq!(resp.status(), StatusCode::NOT_FOUND);
    }

    let legacy_json = json!({
        "id": 99,
        "task_id": 1,
        "kind": "file",
        "title": "Legacy",
        "summary": "",
        "reference": "src/lib.rs",
        "author_kind": "agent",
        "author_label": "Agent",
        "created_at": 1000,
        "updated_at": 1000
    });
    let decoded: TaskEvidenceRecord = serde_json::from_value(legacy_json)?;
    assert_eq!(decoded.kind, TaskEvidenceKindWire::File);
    assert!(!decoded.has_content);
    assert_eq!(decoded.filename, None);
    assert_eq!(decoded.size_bytes, None);
    assert!(!decoded.is_image);
    assert_eq!(decoded.mime_type, None);

    Ok(())
}
