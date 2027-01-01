// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    ImportTerminalSessionRequest, ImportTerminalSessionResponse, TerminalSessionListResponse,
    TerminalSessionPreviewResponse,
};
use web_sys::UrlSearchParams;

use super::{
    ClientApiError, RequestTimeout, encode_path_segment, receive_json_within, request_json_within,
};
use crate::chat_role::ImportTargetKind;

pub async fn list_terminal_import_sessions(
    project_id: &str,
    worktree_id: Option<&str>,
    harness: Option<&str>,
    query: Option<&str>,
    target: ImportTargetKind,
) -> Result<TerminalSessionListResponse, ClientApiError> {
    let encoded_project = encode_path_segment(project_id);
    let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
    if let Some(wt) = worktree_id.filter(|v| !v.is_empty()) {
        params.set("worktree_id", wt);
    }
    if let Some(h) = harness.filter(|v| !v.is_empty()) {
        params.set("harness", h);
    }
    if let Some(q) = query.filter(|v| !v.is_empty()) {
        params.set("q", q);
    }
    params.set("kind", target.query_value());
    let qs = params.to_string().as_string().unwrap_or_default();
    let url = format!("/api/projects/{encoded_project}/sessions/terminal-imports?{qs}");
    request_json_within(RequestTimeout::Long, "GET", &url).await
}

pub async fn preview_terminal_import_session(
    project_id: &str,
    harness: &str,
    session_id: &str,
    worktree_id: Option<&str>,
    target: ImportTargetKind,
) -> Result<TerminalSessionPreviewResponse, ClientApiError> {
    let encoded_project = encode_path_segment(project_id);
    let encoded_harness = encode_path_segment(harness);
    let encoded_session = encode_path_segment(session_id);
    let params = UrlSearchParams::new().map_err(|_| ClientApiError::RequestBuild)?;
    if let Some(wt) = worktree_id.filter(|v| !v.is_empty()) {
        params.set("worktree_id", wt);
    }
    params.set("kind", target.query_value());
    let qs = params.to_string().as_string().unwrap_or_default();
    let url = format!(
        "/api/projects/{encoded_project}/sessions/terminal-imports/{encoded_harness}/{encoded_session}?{qs}"
    );
    request_json_within(RequestTimeout::Long, "GET", &url).await
}

pub async fn import_terminal_session(
    project_id: &str,
    request: &ImportTerminalSessionRequest,
) -> Result<ImportTerminalSessionResponse, ClientApiError> {
    let encoded_project = encode_path_segment(project_id);
    let url = format!("/api/projects/{encoded_project}/sessions/terminal-imports");
    receive_json_within(RequestTimeout::Long, "POST", &url, request).await
}
