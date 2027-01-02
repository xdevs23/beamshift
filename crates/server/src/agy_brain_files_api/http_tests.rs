// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;

use axum::http::StatusCode;
use beamshift_core::access::{AccessStore, Permission, PermissionScope, SEEDED_OWNER_ROLE_NAME};
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::ProjectId;

use crate::scratch;

use super::http_test_harness::{AgyBrainHttpServer, assert_security_headers, header_str, http_get};
use super::test_support::{
    OTHER_AGY_CONV_ID, SAMPLE_AGY_CONV_ID, SAMPLE_PNG_BYTES, SAMPLE_SHOT_REL, TempDir, path_str,
};
use super::{AGY_DEFAULT_CONTENT_CSP, AGY_HTML_CONTENT_CSP};

async fn assert_authorized_and_denied(
    addr: SocketAddr,
    url: &str,
    owner_cookie: &str,
    empty_cookie: &str,
    expected_denied: StatusCode,
) -> Result<(), Box<dyn Error>> {
    let (status, headers, body) = http_get(addr, url, Some(owner_cookie), &[]).await?;
    assert_eq!(status, StatusCode::OK, "expected 200 for {url}");
    assert_eq!(header_str(&headers, "content-type"), Some("image/png"));
    assert_eq!(
        header_str(&headers, "x-content-type-options"),
        Some("nosniff")
    );
    assert_security_headers(&headers, AGY_DEFAULT_CONTENT_CSP, url);
    assert!(header_str(&headers, "content-disposition").is_none());
    assert_eq!(body, SAMPLE_PNG_BYTES);

    let (dl_status, dl_headers, _) =
        http_get(addr, &format!("{url}?download=1"), Some(owner_cookie), &[]).await?;
    assert_eq!(dl_status, StatusCode::OK);
    assert_eq!(
        header_str(&dl_headers, "content-type"),
        Some("application/octet-stream")
    );
    assert_security_headers(&dl_headers, AGY_DEFAULT_CONTENT_CSP, "download");
    assert!(
        header_str(&dl_headers, "content-disposition")
            .is_some_and(|v| v.starts_with("attachment;"))
    );

    let (denied_status, denied_headers, _) = http_get(addr, url, Some(empty_cookie), &[]).await?;
    assert_eq!(denied_status, expected_denied, "RBAC denial for {url}");
    assert_security_headers(&denied_headers, AGY_DEFAULT_CONTENT_CSP, "rbac denial");
    Ok(())
}

async fn assert_html_and_svg_sandbox_headers(
    addr: SocketAddr,
    owner_cookie: &str,
    coding_base: &str,
) -> Result<(), Box<dyn Error>> {
    let html_url = format!("{coding_base}/{SAMPLE_AGY_CONV_ID}/scratch/preview.html");
    let (html_status, html_headers, html_body) =
        http_get(addr, &html_url, Some(owner_cookie), &[]).await?;
    assert_eq!(html_status, StatusCode::OK);
    assert_eq!(
        header_str(&html_headers, "content-type"),
        Some("text/html; charset=utf-8")
    );
    assert_security_headers(&html_headers, AGY_HTML_CONTENT_CSP, "html inline");
    assert_eq!(html_body, b"<!doctype html><h1>ok</h1>");

    let legacy_url = format!("{coding_base}/{SAMPLE_AGY_CONV_ID}/scratch/legacy.htm");
    let (legacy_status, legacy_headers, _) =
        http_get(addr, &legacy_url, Some(owner_cookie), &[]).await?;
    assert_eq!(legacy_status, StatusCode::OK);
    assert_security_headers(&legacy_headers, AGY_HTML_CONTENT_CSP, "htm inline");

    let etag = header_str(&html_headers, "etag")
        .ok_or("missing ETag header")?
        .to_owned();
    let (not_mod_status, not_mod_headers, _) = http_get(
        addr,
        &html_url,
        Some(owner_cookie),
        &[("if-none-match", &etag)],
    )
    .await?;
    assert_eq!(not_mod_status, StatusCode::NOT_MODIFIED);
    assert_security_headers(&not_mod_headers, AGY_HTML_CONTENT_CSP, "html 304");

    let (range_status, range_headers, range_body) = http_get(
        addr,
        &html_url,
        Some(owner_cookie),
        &[("range", "bytes=0-14")],
    )
    .await?;
    assert_eq!(range_status, StatusCode::PARTIAL_CONTENT);
    assert_security_headers(&range_headers, AGY_HTML_CONTENT_CSP, "html 206");
    assert_eq!(range_body, b"<!doctype html>");

    let (html_dl_status, html_dl_headers, _) = http_get(
        addr,
        &format!("{html_url}?download=1"),
        Some(owner_cookie),
        &[],
    )
    .await?;
    assert_eq!(html_dl_status, StatusCode::OK);
    assert_security_headers(&html_dl_headers, AGY_DEFAULT_CONTENT_CSP, "html download");

    let svg_url = format!("{coding_base}/{SAMPLE_AGY_CONV_ID}/scratch/diagram.svg");
    let (svg_status, svg_headers, _) = http_get(addr, &svg_url, Some(owner_cookie), &[]).await?;
    assert_eq!(svg_status, StatusCode::OK);
    assert_eq!(
        header_str(&svg_headers, "content-type"),
        Some("image/svg+xml")
    );
    assert_security_headers(&svg_headers, AGY_DEFAULT_CONTENT_CSP, "svg inline");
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
                "/api/projects/{}/sessions/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/{SAMPLE_SHOT_REL}",
                proj_b.as_str(),
                coding_conv_id.as_i64(),
            ),
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "/api/projects/{}/sessions/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/{SAMPLE_SHOT_REL}",
                proj_a.as_str(),
                pm_conv_id.as_i64(),
            ),
            StatusCode::NOT_FOUND,
        ),
        (
            format!(
                "/api/scratch/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/{SAMPLE_SHOT_REL}",
                coding_conv_id.as_i64(),
            ),
            StatusCode::NOT_FOUND,
        ),
        (
            format!("{coding_base}/{OTHER_AGY_CONV_ID}/{SAMPLE_SHOT_REL}"),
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
            format!("{coding_base}/-leading-dash/{SAMPLE_SHOT_REL}"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("{coding_base}/bad..id/{SAMPLE_SHOT_REL}"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("{coding_base}/bad%20id/{SAMPLE_SHOT_REL}"),
            StatusCode::BAD_REQUEST,
        ),
        (
            format!("{coding_base}/{SAMPLE_AGY_CONV_ID}/escape.png"),
            StatusCode::NOT_FOUND,
        ),
    ];
    for (url, expected_status) in rejection_cases {
        let (status, headers, _) = http_get(addr, &url, Some(owner_cookie), &[]).await?;
        assert_eq!(status, expected_status, "unexpected status for {url}");
        assert_security_headers(&headers, AGY_DEFAULT_CONTENT_CSP, &url);
    }
    Ok(())
}

#[tokio::test]
async fn http_routes_enforce_rbac_scope_confinement_and_sandbox_headers()
-> Result<(), Box<dyn Error>> {
    let server = AgyBrainHttpServer::start("beamshift-agy-brain-http").await?;
    let (proj_a, _) = server.create_project("proj-a")?;
    let (proj_b, _) = server.create_project("proj-b")?;

    let pm_conv = server.store().create_conversation(&proj_a)?;
    let coding_conv =
        server
            .store()
            .create_conversation_for_kind(&proj_a, ConversationKind::Coding, None)?;
    let scratch_session = scratch::create_scratch_session_with_check(|_| false)?;
    let scratch_dir_guard = TempDir::from_existing(scratch_session.dir.clone());
    let (scratch_conv, _) = server.store().create_scratch_conversation(
        &scratch_session.name,
        &path_str(&scratch_dir_guard.path)?,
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

    let coding_base = format!(
        "/api/projects/{}/sessions/conversations/{}/agy-brain",
        proj_a.as_str(),
        coding_conv.id.as_i64(),
    );
    let pm_url = format!(
        "/api/projects/{}/manager/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/{SAMPLE_SHOT_REL}",
        proj_a.as_str(),
        pm_conv.id.as_i64(),
    );
    let coding_url = format!("{coding_base}/{SAMPLE_AGY_CONV_ID}/{SAMPLE_SHOT_REL}");
    let scratch_url = format!(
        "/api/scratch/conversations/{}/agy-brain/{SAMPLE_AGY_CONV_ID}/{SAMPLE_SHOT_REL}",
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

    assert_html_and_svg_sandbox_headers(server.addr, &owner_cookie, &coding_base).await?;

    assert_eq!(
        http_get(server.addr, &pm_url, Some(&pm_only_cookie), &[])
            .await?
            .0,
        StatusCode::OK
    );
    assert_eq!(
        http_get(server.addr, &coding_url, Some(&pm_only_cookie), &[])
            .await?
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        http_get(server.addr, &coding_url, Some(&vm_only_cookie), &[])
            .await?
            .0,
        StatusCode::OK
    );
    assert_eq!(
        http_get(server.addr, &pm_url, Some(&vm_only_cookie), &[])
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

    drop(scratch_dir_guard);
    server.finish().await
}
