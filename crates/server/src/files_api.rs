// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::env;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, LOCATION,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    CheckPathsRequest, CheckPathsResponse, MAX_CHECK_PATH_BYTES, MAX_CHECK_PATHS_BATCH,
    MAX_CHECK_PATHS_TOTAL_BYTES, ResolvedPathEntry,
};
use beamshift_core::project::{ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::{TabId, TabKind, TabMeta, TabOwner};
use beamshift_core::worktree::{WorktreeId, WorktreeStore};
use beamshift_store::SqliteStore;
use futures_util::stream;
use serde::Deserialize;
use tokio::fs::File;
use tokio::task;
use tokio_util::io::ReaderStream;

use crate::routes::ServerContext;
use crate::scratch_cleanup::load_project_roots;
use crate::vm_files::VmFileFailure;
use crate::vms;

const MAX_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;
const FILE_STREAM_CHUNK_BYTES: usize = 64 * 1024;

#[derive(Debug, Deserialize)]
pub struct OpenFileQuery {
    pub path: Option<String>,
    pub tab: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ServeFileQuery {
    pub download: Option<u8>,
}

pub async fn open_project_file(
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<OpenFileQuery>,
) -> Response {
    let raw_path = query.path.unwrap_or_default();
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return text_response(StatusCode::BAD_REQUEST, "File path cannot be empty.");
    }
    if !Path::new(trimmed).is_absolute() {
        return text_response(StatusCode::BAD_REQUEST, "File path must be absolute.");
    }

    let target_input = trimmed.to_owned();
    let store = Arc::clone(&context.store);
    let resolved =
        task::spawn_blocking(move || resolve_project_redirect(store.as_ref(), &target_input))
            .await
            .unwrap_or(Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve project file.",
            )));

    match resolved {
        Ok(location) => match HeaderValue::from_str(&location) {
            Ok(value) => (
                StatusCode::TEMPORARY_REDIRECT,
                [
                    (LOCATION, value),
                    (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
                ],
            )
                .into_response(),
            Err(_) => text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to encode project file redirect.",
            ),
        },
        Err((host_status, host_msg)) => {
            if let Some(response) =
                try_stream_from_vm(&context, query.tab.as_deref(), trimmed).await
            {
                return response;
            }
            if let Some(response) =
                try_stream_from_host_tab(&context, query.tab.as_deref(), trimmed).await
            {
                return response;
            }
            text_response(host_status, host_msg)
        }
    }
}

pub async fn check_tab_paths(
    State(context): State<Arc<ServerContext>>,
    AxumPath(tab_id): AxumPath<String>,
    Json(payload): Json<CheckPathsRequest>,
) -> Response {
    let paths = filter_check_paths(payload.paths);
    if paths.is_empty() {
        return Json(CheckPathsResponse {
            existing: Vec::new(),
        })
        .into_response();
    }

    let tab = match context.daemon.get_tab(&TabId::new(tab_id)).await {
        Ok(Some(tab)) => tab,
        Ok(None) => return text_response(StatusCode::NOT_FOUND, "Terminal tab not found."),
        Err(_) => {
            return text_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to look up terminal tab.",
            );
        }
    };

    let cwd = match resolve_tab_cwd(&context, &tab).await {
        Ok(cwd) => cwd,
        Err((status, msg)) => return text_response(status, msg),
    };
    match tab.kind {
        TabKind::Vm => {
            let Some(vm_token) = context
                .clipboard
                .token_for_tab(&tab.id)
                .filter(|token| context.vm_files.has_connected_vm(token))
            else {
                return text_response(
                    StatusCode::SERVICE_UNAVAILABLE,
                    "VM path check unavailable.",
                );
            };
            match context
                .vm_files
                .stat_in_vm(&vm_token, cwd.as_deref(), paths)
                .await
            {
                Ok(existing) => Json(CheckPathsResponse { existing }).into_response(),
                Err(failure) => {
                    let (status, msg) = stat_failure_to_http(failure);
                    text_response(status, msg)
                }
            }
        }
        TabKind::Local => {
            match task::spawn_blocking(move || check_host_paths(cwd.as_deref(), &paths)).await {
                Ok(existing) => Json(CheckPathsResponse { existing }).into_response(),
                Err(_) => text_response(
                    StatusCode::INTERNAL_SERVER_ERROR,
                    "Failed to check host paths.",
                ),
            }
        }
    }
}

const fn stat_failure_to_http(failure: VmFileFailure) -> (StatusCode, &'static str) {
    match failure {
        VmFileFailure::Unavailable => (
            StatusCode::SERVICE_UNAVAILABLE,
            "VM path check unavailable.",
        ),
        VmFileFailure::Timeout => (
            StatusCode::GATEWAY_TIMEOUT,
            "Timed out waiting for VM path check.",
        ),
        VmFileFailure::NotFound
        | VmFileFailure::NotFile
        | VmFileFailure::Forbidden
        | VmFileFailure::TooLarge
        | VmFileFailure::Internal => (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to check paths in VM.",
        ),
    }
}

fn filter_check_paths(raw_paths: Vec<String>) -> Vec<String> {
    let mut seen = HashSet::new();
    let mut out = Vec::new();
    let mut total_bytes = 0_usize;
    for path in raw_paths {
        if out.len() >= MAX_CHECK_PATHS_BATCH {
            break;
        }
        if path.is_empty()
            || path.len() > MAX_CHECK_PATH_BYTES
            || path.chars().any(char::is_control)
            || seen.contains(&path)
        {
            continue;
        }
        let next_total = total_bytes.saturating_add(path.len());
        if next_total > MAX_CHECK_PATHS_TOTAL_BYTES {
            break;
        }
        total_bytes = next_total;
        if seen.insert(path.clone()) {
            out.push(path);
        }
    }
    out
}

async fn resolve_tab_cwd(
    context: &ServerContext,
    tab: &TabMeta,
) -> Result<Option<String>, (StatusCode, &'static str)> {
    if let Some(workdir) = tab
        .workdir
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return Ok(Some(workdir.to_owned()));
    }
    if let Some(vm_id) = tab.vm_id.clone() {
        let store = Arc::clone(&context.store);
        let vm_path = task::spawn_blocking(
            move || -> Result<Option<String>, beamshift_store::StoreError> {
                let project_roots = load_project_roots(&store)?;
                Ok(vms::find_running_vm(&vm_id, &project_roots).and_then(|vm| vm.project_path))
            },
        )
        .await
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to look up terminal VM.",
            )
        })?
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to look up terminal VM.",
            )
        })?;
        if vm_path.is_some() {
            return Ok(vm_path);
        }
    }
    match &tab.owner {
        TabOwner::Project(project_id) => {
            let store = Arc::clone(&context.store);
            let id = project_id.clone();
            let project = task::spawn_blocking(move || store.get_project(&id))
                .await
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to look up terminal project.",
                    )
                })?
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to look up terminal project.",
                    )
                })?;
            Ok(project
                .filter(|record| record.source_kind == ProjectSourceKind::Local)
                .map(|record| record.root_path))
        }
        TabOwner::Scratch(session) => Ok(session.dir.to_str().map(str::to_owned)),
    }
}

fn check_host_paths(cwd: Option<&str>, paths: &[String]) -> Vec<ResolvedPathEntry> {
    let home = env::var_os("HOME")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from);
    let cwd_path = cwd.filter(|value| !value.is_empty()).map(Path::new);
    let mut existing = Vec::new();
    for raw in paths {
        let candidate = if let Some(rest) = raw.strip_prefix("~/") {
            let Some(home_dir) = home.as_deref() else {
                continue;
            };
            home_dir.join(rest)
        } else if Path::new(raw).is_absolute() {
            PathBuf::from(raw)
        } else {
            let Some(base) = cwd_path else {
                continue;
            };
            base.join(raw)
        };
        let Ok(canonical) = fs::canonicalize(&candidate) else {
            continue;
        };
        let Ok(meta) = fs::metadata(&canonical) else {
            continue;
        };
        if !meta.is_file() {
            continue;
        }
        if let Some(resolved) = canonical.to_str() {
            existing.push(ResolvedPathEntry {
                raw: raw.clone(),
                resolved: resolved.to_owned(),
            });
        }
    }
    existing
}

pub async fn serve_project_file(
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, rel_path)): AxumPath<(String, String)>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    let store = Arc::clone(&context.store);
    let resolved = task::spawn_blocking(move || {
        resolve_project_file_path(store.as_ref(), &project_id, &rel_path)
    })
    .await
    .unwrap_or(Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to resolve project file.",
    )));

    let canonical_target = match resolved {
        Ok(path) => path,
        Err((status, msg)) => return text_response(status, msg),
    };

    let force_download = query.download.unwrap_or(0) != 0 || !is_inline_asset(&canonical_target);
    stream_local_file(canonical_target, force_download).await
}

pub async fn serve_worktree_file(
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, worktree_id, rel_path)): AxumPath<(String, String, String)>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    let store = Arc::clone(&context.store);
    let resolved = task::spawn_blocking(move || {
        resolve_worktree_file_path(store.as_ref(), &project_id, &worktree_id, &rel_path)
    })
    .await
    .unwrap_or(Err((
        StatusCode::INTERNAL_SERVER_ERROR,
        "Failed to resolve worktree file.",
    )));

    let canonical_target = match resolved {
        Ok(path) => path,
        Err((status, msg)) => return text_response(status, msg),
    };

    let force_download = query.download.unwrap_or(0) != 0 || !is_inline_asset(&canonical_target);
    stream_local_file(canonical_target, force_download).await
}

async fn stream_local_file(canonical_target: PathBuf, force_download: bool) -> Response {
    let Ok(pre_meta) = tokio::fs::metadata(&canonical_target).await else {
        return text_response(StatusCode::NOT_FOUND, "File not found.");
    };
    if !pre_meta.is_file() {
        return text_response(StatusCode::BAD_REQUEST, "Path is not a regular file.");
    }
    let Ok(file) = File::open(&canonical_target).await else {
        return text_response(StatusCode::NOT_FOUND, "File not found.");
    };
    let Ok(meta) = file.metadata().await else {
        return text_response(StatusCode::NOT_FOUND, "File not found.");
    };
    if !meta.is_file() {
        return text_response(StatusCode::BAD_REQUEST, "Path is not a regular file.");
    }

    let size = meta.len();
    if !force_download && size > MAX_PREVIEW_BYTES {
        return text_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "File exceeds the 16 MiB browser preview limit.",
        );
    }

    let filename = canonical_target
        .file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("download");
    let content_type = if force_download {
        "application/octet-stream"
    } else {
        content_type_for_path(&canonical_target)
    };
    let stream = ReaderStream::with_capacity(file, FILE_STREAM_CHUNK_BYTES);
    build_file_stream_response(
        Body::from_stream(stream),
        size,
        content_type,
        force_download.then_some(filename),
    )
}

async fn try_stream_from_host_tab(
    context: &ServerContext,
    tab_param: Option<&str>,
    path: &str,
) -> Option<Response> {
    let tab_id = tab_param.map(str::trim).filter(|id| !id.is_empty())?;
    let tab = context
        .daemon
        .get_tab(&TabId::new(tab_id.to_owned()))
        .await
        .ok()??;
    if tab.kind != TabKind::Local {
        return None;
    }
    let target = path.to_owned();
    let canonical = task::spawn_blocking(move || fs::canonicalize(&target))
        .await
        .ok()?;
    let Ok(canonical_target) = canonical else {
        return Some(text_response(StatusCode::NOT_FOUND, "File not found."));
    };
    let force_download = !is_preview_on_click(&canonical_target);
    Some(stream_local_file(canonical_target, force_download).await)
}

async fn try_stream_from_vm(
    context: &ServerContext,
    tab_param: Option<&str>,
    path: &str,
) -> Option<Response> {
    let tab_id = tab_param.map(str::trim).filter(|id| !id.is_empty())?;
    let vm_token = context
        .clipboard
        .token_for_tab(&TabId::new(tab_id.to_owned()))?;
    if !context.vm_files.has_connected_vm(&vm_token) {
        return None;
    }

    let is_preview = is_preview_on_click(Path::new(path));
    let preview_limit = is_preview.then_some(MAX_PREVIEW_BYTES);
    match context
        .vm_files
        .fetch_from_vm(&vm_token, path, preview_limit)
        .await
    {
        Ok(head) => {
            let content_type = if is_preview {
                content_type_for_path(Path::new(&head.filename))
            } else {
                "application/octet-stream"
            };
            let download_name = (!is_preview).then_some(head.filename.as_str());
            let body_stream = stream::unfold(head.chunks, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            Some(build_file_stream_response(
                Body::from_stream(body_stream),
                head.size,
                content_type,
                download_name,
            ))
        }
        Err(failure) => {
            let (status, msg) = failure.to_http();
            Some(text_response(status, msg))
        }
    }
}

fn build_file_stream_response(
    body: Body,
    size: u64,
    content_type: &'static str,
    download_filename: Option<&str>,
) -> Response {
    let mut headers = HeaderMap::new();
    let _ct = headers.insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    let _cc = headers.insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    let _nosniff = headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(len_val) = HeaderValue::from_str(&size.to_string()) {
        let _cl = headers.insert(CONTENT_LENGTH, len_val);
    }
    if let Some(filename) = download_filename
        && let Some(disp) = content_disposition_attachment(filename)
    {
        let _cd = headers.insert(CONTENT_DISPOSITION, disp);
    }
    (StatusCode::OK, headers, body).into_response()
}

enum RedirectTarget {
    Project(String),
    Worktree {
        project_id: String,
        worktree_id: String,
    },
}

fn consider_redirect_root(
    best_match: &mut Option<(usize, RedirectTarget, PathBuf)>,
    canonical_target: &Path,
    root_path: &str,
    target: impl FnOnce() -> RedirectTarget,
) {
    let Ok(canonical_root) = fs::canonicalize(root_path) else {
        return;
    };
    if let Ok(rel) = canonical_target.strip_prefix(&canonical_root) {
        let depth = canonical_root.components().count();
        if best_match
            .as_ref()
            .is_none_or(|(best_depth, _, _)| depth > *best_depth)
        {
            *best_match = Some((depth, target(), rel.to_path_buf()));
        }
    }
}

fn resolve_project_redirect(
    store: &SqliteStore,
    raw_path: &str,
) -> Result<String, (StatusCode, &'static str)> {
    let canonical_target =
        fs::canonicalize(raw_path).map_err(|_| (StatusCode::NOT_FOUND, "File not found."))?;
    let meta =
        fs::metadata(&canonical_target).map_err(|_| (StatusCode::NOT_FOUND, "File not found."))?;
    if !meta.is_file() {
        return Err((StatusCode::BAD_REQUEST, "Path is not a regular file."));
    }

    let projects = store.list_projects().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list registered projects.",
        )
    })?;
    let worktrees = store.list_all_worktrees().map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to list project worktrees.",
        )
    })?;

    let managed_project_ids: HashSet<ProjectId> = projects
        .iter()
        .filter(|project| project.source_kind == ProjectSourceKind::ManagedGit)
        .map(|project| project.id.clone())
        .collect();
    let mut best_match: Option<(usize, RedirectTarget, PathBuf)> = None;
    for project in projects {
        if project.source_kind == ProjectSourceKind::Local {
            let project_id = project.id.into_inner();
            consider_redirect_root(
                &mut best_match,
                &canonical_target,
                &project.root_path,
                || RedirectTarget::Project(project_id),
            );
        }
    }
    for worktree in worktrees {
        if !managed_project_ids.contains(&worktree.project_id) {
            continue;
        }
        let project_id = worktree.project_id.into_inner();
        let worktree_id = worktree.id.into_inner();
        consider_redirect_root(&mut best_match, &canonical_target, &worktree.path, || {
            RedirectTarget::Worktree {
                project_id,
                worktree_id,
            }
        });
    }

    let Some((_, target, rel_path)) = best_match else {
        return Err((
            StatusCode::FORBIDDEN,
            "Only files inside registered Beamshift projects can be opened in the browser.",
        ));
    };

    let encoded_rel = encode_rel_path(&rel_path)?;
    let base_url = match target {
        RedirectTarget::Project(project_id) => {
            let encoded_id = encode_segment(&project_id);
            format!("/api/projects/{encoded_id}/files/{encoded_rel}")
        }
        RedirectTarget::Worktree {
            project_id,
            worktree_id,
        } => {
            let encoded_id = encode_segment(&project_id);
            let encoded_wt = encode_segment(&worktree_id);
            format!("/api/projects/{encoded_id}/worktrees/{encoded_wt}/files/{encoded_rel}")
        }
    };
    if is_preview_on_click(&canonical_target) {
        Ok(base_url)
    } else {
        Ok(format!("{base_url}?download=1"))
    }
}

fn validate_relative_file_path(rel_path: &str) -> Result<&Path, (StatusCode, &'static str)> {
    let trimmed = rel_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "File path cannot be empty."));
    }
    let rel = Path::new(trimmed);
    for component in rel.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err((StatusCode::FORBIDDEN, "Invalid file path."));
        }
    }
    Ok(rel)
}

fn resolve_file_under_root(
    root_path: &str,
    rel: &Path,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let canonical_root = fs::canonicalize(root_path).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            "Project directory is not available on the server.",
        )
    })?;
    let candidate = canonical_root.join(rel);
    let canonical_target =
        fs::canonicalize(&candidate).map_err(|_| (StatusCode::NOT_FOUND, "File not found."))?;
    if !canonical_target.starts_with(&canonical_root) {
        return Err((
            StatusCode::FORBIDDEN,
            "File is outside the project directory.",
        ));
    }
    Ok(canonical_target)
}

fn resolve_project_file_path(
    store: &SqliteStore,
    project_id: &str,
    rel_path: &str,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let project = store
        .get_project(&ProjectId::new(project_id.to_owned()))
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project."))?
        .ok_or((StatusCode::NOT_FOUND, "Project not found."))?;

    match project.source_kind {
        ProjectSourceKind::Local => {
            let rel = validate_relative_file_path(rel_path)?;
            resolve_file_under_root(&project.root_path, rel)
        }
        ProjectSourceKind::ManagedGit => Err((
            StatusCode::BAD_REQUEST,
            "Managed Git project files must be accessed through a worktree.",
        )),
    }
}

fn resolve_worktree_file_path(
    store: &SqliteStore,
    project_id: &str,
    worktree_id: &str,
    rel_path: &str,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let pid = ProjectId::new(project_id.to_owned());
    let project = store
        .get_project(&pid)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project."))?
        .ok_or((StatusCode::NOT_FOUND, "Project not found."))?;
    if project.source_kind != ProjectSourceKind::ManagedGit {
        return Err((StatusCode::NOT_FOUND, "Worktree not found."));
    }
    let worktree = store
        .get_worktree(&WorktreeId::new(worktree_id.to_owned()))
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load worktree.",
            )
        })?
        .filter(|item| item.project_id == pid)
        .ok_or((StatusCode::NOT_FOUND, "Worktree not found."))?;

    let rel = validate_relative_file_path(rel_path)?;
    resolve_file_under_root(&worktree.path, rel)
}

fn is_preview_on_click(path: &Path) -> bool {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        ext.as_deref(),
        Some("html" | "htm" | "svg" | "png" | "jpg" | "jpeg" | "webp" | "gif" | "pdf")
    )
}

fn is_inline_asset(path: &Path) -> bool {
    if is_preview_on_click(path) {
        return true;
    }
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    matches!(
        ext.as_deref(),
        Some("css" | "js" | "mjs" | "json" | "ttf" | "otf" | "woff" | "woff2" | "ico")
    )
}

fn content_disposition_attachment(filename: &str) -> Option<HeaderValue> {
    let ascii_fallback: String = filename
        .chars()
        .filter(|ch| ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | '/' | ';'))
        .collect();
    let fallback = if ascii_fallback.is_empty() {
        "download"
    } else {
        ascii_fallback.as_str()
    };
    let encoded_utf8 = encode_segment(filename);
    HeaderValue::from_str(&format!(
        "attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded_utf8}"
    ))
    .ok()
}

fn encode_rel_path(rel: &Path) -> Result<String, (StatusCode, &'static str)> {
    let mut parts = Vec::new();
    for component in rel.components() {
        match component {
            Component::Normal(seg) => {
                let text = seg.to_str().ok_or((
                    StatusCode::BAD_REQUEST,
                    "File path contains non-UTF-8 characters.",
                ))?;
                parts.push(encode_segment(text));
            }
            _ => return Err((StatusCode::FORBIDDEN, "Invalid relative file path.")),
        }
    }
    if parts.is_empty() {
        return Err((StatusCode::BAD_REQUEST, "Path is not a regular file."));
    }
    Ok(parts.join("/"))
}

fn encode_segment(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    for byte in input.bytes() {
        let safe = byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_' | b'.' | b'~');
        if safe {
            out.push(char::from(byte));
        } else {
            out.push('%');
            out.push(hex_nibble(byte >> 4));
            out.push(hex_nibble(byte & 0x0f));
        }
    }
    out
}

const fn hex_nibble(value: u8) -> char {
    match value {
        0..=9 => (b'0' + value) as char,
        10..=15 => (b'A' + (value - 10)) as char,
        _ => '0',
    }
}

fn content_type_for_path(path: &Path) -> &'static str {
    let ext = path
        .extension()
        .and_then(|value| value.to_str())
        .map(str::to_ascii_lowercase);
    match ext.as_deref() {
        Some("html" | "htm") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js" | "mjs") => "text/javascript; charset=utf-8",
        Some("svg") => "image/svg+xml",
        Some("png") => "image/png",
        Some("jpg" | "jpeg") => "image/jpeg",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        Some("ico") => "image/x-icon",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json; charset=utf-8",
        Some("ttf") => "font/ttf",
        Some("otf") => "font/otf",
        Some("woff") => "font/woff",
        Some("woff2") => "font/woff2",
        _ => "application/octet-stream",
    }
}

fn text_response(status: StatusCode, message: &'static str) -> Response {
    (
        status,
        [
            (
                CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
        ],
        message,
    )
        .into_response()
}
