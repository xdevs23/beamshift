// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::env;
use std::fs;
use std::io::{self, SeekFrom};
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE,
    LOCATION, X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_confined_fs::{
    ConfinedPathError, ConfinedRoot, OpenRegularFileError, find_deepest_containing_root,
    resolve_existing_path, resolve_existing_regular_file,
};
use beamshift_contracts::{
    CheckPathsRequest, CheckPathsResponse, MAX_CHECK_PATH_BYTES, MAX_CHECK_PATHS_BATCH,
    MAX_CHECK_PATHS_TOTAL_BYTES, ResolvedPathEntry,
};
use beamshift_core::access::Permission;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::{ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::{TabId, TabKind, TabMeta, TabOwner};
use beamshift_core::worktree::{WorktreeId, WorktreeStore};
use beamshift_store::SqliteStore;
use futures_util::stream;
use serde::Deserialize;
use tokio::fs::File;
use tokio::io::{AsyncReadExt, AsyncSeekExt};
use tokio::task;
use tokio_util::io::ReaderStream;
use tracing::{error, warn};

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::http_ranges::{
    FileRequestConditions, FileValidators, RangeResolution, ResolvedRange, set_header,
    unsatisfiable_content_range,
};
use crate::routes::ServerContext;
use crate::scratch;
use crate::scratch_cleanup::load_project_roots;
use crate::vm_files::{VmFileFailure, VmFileFetchOutcome, VmFileReadOptions};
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
    session: AuthenticatedSession,
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    Query(query): Query<OpenFileQuery>,
) -> Response {
    if !session.allows_any_project(Permission::ProjectFilesRead)
        && !session.allows_untargeted(Permission::HostScratchUse)
        && !session.allows_untargeted(Permission::HostShellUse)
    {
        return ApiError::forbidden(
            "forbidden",
            "You do not have permission to perform this action.",
        )
        .into_response();
    }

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
        task::spawn_blocking(move || resolve_registered_file(store.as_ref(), &target_input))
            .await
            .unwrap_or(Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve project file.",
            )));

    match resolved {
        Ok(file) => {
            let owner_project_id = ProjectId::new(file.owner.project_id().to_owned());
            if !session.allows_project(Permission::ProjectFilesRead, &owner_project_id) {
                return file_unavailable_response();
            }
            let location = match format_registered_redirect(&file) {
                Ok(location) => location,
                Err((status, msg)) => return text_response(status, msg),
            };
            match HeaderValue::from_str(&location) {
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
            }
        }
        Err((StatusCode::INTERNAL_SERVER_ERROR, host_msg)) => {
            text_response(StatusCode::INTERNAL_SERVER_ERROR, host_msg)
        }
        Err(_) => {
            if let Some(tab_id) = query
                .tab
                .as_deref()
                .map(str::trim)
                .filter(|id| !id.is_empty())
                && let Some(response) =
                    try_open_tab_file(&session, &context, &method, &headers, tab_id, trimmed).await
            {
                return response;
            }
            file_unavailable_response()
        }
    }
}

pub(crate) fn file_unavailable_response() -> Response {
    ApiError::not_found("file_unavailable", "File is not available.").into_response()
}

async fn try_open_tab_file(
    session: &AuthenticatedSession,
    context: &ServerContext,
    method: &Method,
    headers: &HeaderMap,
    tab_id: &str,
    trimmed: &str,
) -> Option<Response> {
    let tab = match context.daemon.get_tab(&TabId::new(tab_id.to_owned())).await {
        Ok(Some(tab)) => tab,
        Ok(None) => return None,
        Err(err) => {
            warn!(tab = tab_id, %err, "failed to look up terminal tab while opening file");
            return None;
        }
    };
    let authorized = match (&tab.owner, tab.kind) {
        (TabOwner::Project(project_id), TabKind::Local) if project_id.is_implicit_home() => {
            session.allows_untargeted(Permission::HostShellUse)
        }
        (TabOwner::Project(project_id), TabKind::Vm) if project_id.is_implicit_home() => false,
        (TabOwner::Project(project_id), TabKind::Vm) => {
            session.allows_project(Permission::ProjectFilesRead, project_id)
        }
        (TabOwner::Project(project_id), TabKind::Local) => {
            session.allows_project(Permission::ProjectFilesRead, project_id)
                && session.allows_project(Permission::ProjectShellLocal, project_id)
        }
        (TabOwner::Scratch(_), _) => session.allows_untargeted(Permission::HostScratchUse),
        (TabOwner::HostLogin { .. }, _) => false,
    };
    if !authorized {
        return Some(file_unavailable_response());
    }
    if tab.kind == TabKind::Vm {
        return try_stream_from_vm(context, method, headers, &tab.id, trimmed).await;
    }
    try_stream_from_host_tab(method, headers, trimmed).await
}

async fn open_regular_file(path: PathBuf) -> Result<(File, fs::Metadata), OpenRegularFileError> {
    let (file, meta) =
        task::spawn_blocking(move || beamshift_confined_fs::open_regular_file(&path, false))
            .await
            .map_err(|err| OpenRegularFileError::Io(io::Error::other(err)))??;
    Ok((File::from_std(file), meta))
}

fn map_open_regular_file_error(
    err: &OpenRegularFileError,
    path: &Path,
) -> (StatusCode, &'static str) {
    match err {
        OpenRegularFileError::NotFound => (StatusCode::NOT_FOUND, "File not found."),
        OpenRegularFileError::NotRegular => {
            (StatusCode::BAD_REQUEST, "Path is not a regular file.")
        }
        OpenRegularFileError::PermissionDenied(io_err) => {
            warn!(%io_err, path = %path.display(), "local file access denied");
            (StatusCode::FORBIDDEN, "File cannot be read.")
        }
        OpenRegularFileError::Io(io_err) => {
            warn!(%io_err, path = %path.display(), "failed to open local file");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file.")
        }
    }
}

pub(crate) fn resolve_local_regular_file(
    raw_path: &str,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    resolve_existing_regular_file(Path::new(raw_path)).map_err(|err| match err {
        ConfinedPathError::NotRegular => (StatusCode::BAD_REQUEST, "Path is not a regular file."),
        _ => (StatusCode::NOT_FOUND, "File not found."),
    })
}

pub(crate) fn path_basename(path: &Path) -> &str {
    path.file_name()
        .and_then(|value| value.to_str())
        .filter(|value| !value.is_empty())
        .unwrap_or("download")
}

pub async fn check_tab_paths(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(tab_id): AxumPath<String>,
    Json(payload): Json<CheckPathsRequest>,
) -> Response {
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
    if let Err(err) = session.require_tab_access(&tab) {
        if matches!(&tab.owner, TabOwner::Project(project_id) if project_id.is_implicit_home()) {
            return text_response(StatusCode::NOT_FOUND, "Terminal tab not found.");
        }
        return err.into_response();
    }
    if matches!(tab.owner, TabOwner::HostLogin { .. }) {
        return ApiError::forbidden(
            "forbidden",
            "Path checks are not permitted for host login tabs.",
        )
        .into_response();
    }

    let paths = filter_check_paths(payload.paths);
    if paths.is_empty() {
        return Json(CheckPathsResponse {
            existing: Vec::new(),
        })
        .into_response();
    }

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

async fn resolve_vm_project_path(
    context: &ServerContext,
    vm_id: String,
) -> Result<Option<String>, (StatusCode, &'static str)> {
    let store = Arc::clone(&context.store);
    task::spawn_blocking(
        move || -> Result<Option<String>, beamshift_store::StoreError> {
            let project_roots = load_project_roots(&store)?;
            Ok(vms::find_running_vm(&vm_id, &project_roots).and_then(|vm| vm.project_path))
        },
    )
    .await
    .map_err(|err| {
        error!(%err, "terminal VM lookup task failed");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to look up terminal VM.",
        )
    })?
    .map_err(|err| {
        error!(%err, "failed to load project roots for VM lookup");
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to look up terminal VM.",
        )
    })
}

pub(crate) async fn resolve_tab_cwd(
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
        let vm_path = resolve_vm_project_path(context, vm_id).await?;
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
                .map_err(|err| {
                    error!(%err, "terminal project lookup task failed");
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to look up terminal project.",
                    )
                })?
                .map_err(|err| {
                    error!(%err, "failed to load project for terminal cwd lookup");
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
        TabOwner::HostLogin { .. } => Ok(None),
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
        let Ok(canonical) = resolve_existing_regular_file(&candidate) else {
            continue;
        };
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
    session: AuthenticatedSession,
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, rel_path)): AxumPath<(String, String)>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    let pid = ProjectId::new(project_id.clone());
    if let Err(err) = session.require_project(Permission::ProjectFilesRead, &pid) {
        return err.into_response();
    }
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
    stream_local_file(canonical_target, force_download, &method, &headers).await
}

pub async fn serve_worktree_file(
    session: AuthenticatedSession,
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, worktree_id, rel_path)): AxumPath<(String, String, String)>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    let pid = ProjectId::new(project_id.clone());
    if let Err(err) = session.require_project(Permission::ProjectFilesRead, &pid) {
        return err.into_response();
    }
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
    stream_local_file(canonical_target, force_download, &method, &headers).await
}

pub async fn serve_scratch_file(
    session: AuthenticatedSession,
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    AxumPath((raw_conv_id, rel_path)): AxumPath<(i64, String)>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    if let Err(err) = session.require_untargeted(Permission::HostScratchUse) {
        return err.into_response();
    }
    let conv_id = ConversationId::new(raw_conv_id);
    let store = Arc::clone(&context.store);
    let resolved =
        task::spawn_blocking(move || resolve_scratch_file_path(store.as_ref(), conv_id, &rel_path))
            .await
            .unwrap_or(Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to resolve scratch file.",
            )));

    let canonical_target = match resolved {
        Ok(path) => path,
        Err((status, msg)) => return text_response(status, msg),
    };

    let force_download = query.download.unwrap_or(0) != 0 || !is_inline_asset(&canonical_target);
    stream_local_file(canonical_target, force_download, &method, &headers).await
}

pub(crate) async fn stream_local_file(
    canonical_target: PathBuf,
    force_download: bool,
    method: &Method,
    req_headers: &HeaderMap,
) -> Response {
    let (file, meta) = match open_regular_file(canonical_target.clone()).await {
        Ok(opened) => opened,
        Err(err) => {
            let (status, msg) = map_open_regular_file_error(&err, &canonical_target);
            return text_response(status, msg);
        }
    };
    stream_opened_local_file(
        file,
        &meta,
        &canonical_target,
        force_download,
        method,
        req_headers,
    )
    .await
}

pub(crate) async fn stream_opened_local_file(
    file: File,
    meta: &fs::Metadata,
    display_path: &Path,
    force_download: bool,
    method: &Method,
    req_headers: &HeaderMap,
) -> Response {
    let size = meta.len();
    if !force_download && size > MAX_PREVIEW_BYTES {
        return text_response(
            StatusCode::PAYLOAD_TOO_LARGE,
            "File exceeds the 16 MiB browser preview limit.",
        );
    }

    let validators = FileValidators::from_metadata(meta);
    let conditions = FileRequestConditions::from_request(method, req_headers);
    if conditions
        .if_none_match()
        .is_some_and(|header| validators.matches_if_none_match(header))
    {
        return build_not_modified_response(&validators, true);
    }

    let filename = path_basename(display_path);
    let content_type = if force_download {
        "application/octet-stream"
    } else {
        content_type_for_path(display_path)
    };
    let download_name = force_download.then_some(filename);

    match conditions {
        FileRequestConditions::Head { .. } => build_file_response(
            StatusCode::OK,
            Body::empty(),
            &FileResponseMeta {
                content_length: size,
                content_range: None,
                content_type,
                download_filename: download_name,
                validators: &validators,
                accept_ranges: true,
            },
        ),
        FileRequestConditions::Get {
            range: Some(conditional),
            ..
        } if conditional
            .if_range_etag
            .as_deref()
            .is_none_or(|expected| validators.matches_if_range_etag(expected)) =>
        {
            match conditional.spec.resolve(size) {
                RangeResolution::NotSatisfiable { total_size } => {
                    build_range_not_satisfiable_response(total_size, &validators)
                }
                RangeResolution::Satisfiable(resolved) => {
                    serve_local_file_range(file, resolved, content_type, download_name, &validators)
                        .await
                }
            }
        }
        FileRequestConditions::Get { .. } => {
            let stream = ReaderStream::with_capacity(file.take(size), FILE_STREAM_CHUNK_BYTES);
            build_file_response(
                StatusCode::OK,
                Body::from_stream(stream),
                &FileResponseMeta {
                    content_length: size,
                    content_range: None,
                    content_type,
                    download_filename: download_name,
                    validators: &validators,
                    accept_ranges: true,
                },
            )
        }
    }
}

async fn serve_local_file_range(
    mut file: File,
    resolved: ResolvedRange,
    content_type: &'static str,
    download_name: Option<&str>,
    validators: &FileValidators,
) -> Response {
    let Ok(landed) = file.seek(SeekFrom::Start(resolved.start)).await else {
        return text_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to seek file for byte range.",
        );
    };
    if landed != resolved.start {
        return text_response(
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to seek file for byte range.",
        );
    }
    let stream = ReaderStream::with_capacity(file.take(resolved.length), FILE_STREAM_CHUNK_BYTES);
    build_file_response(
        StatusCode::PARTIAL_CONTENT,
        Body::from_stream(stream),
        &FileResponseMeta {
            content_length: resolved.length,
            content_range: Some(resolved),
            content_type,
            download_filename: download_name,
            validators,
            accept_ranges: true,
        },
    )
}

async fn try_stream_from_host_tab(
    method: &Method,
    req_headers: &HeaderMap,
    path: &str,
) -> Option<Response> {
    let target = PathBuf::from(path);
    let canonical = task::spawn_blocking(move || resolve_existing_path(&target))
        .await
        .ok()?;
    let Ok(canonical_target) = canonical else {
        return Some(text_response(StatusCode::NOT_FOUND, "File not found."));
    };
    let force_download = !is_preview_on_click(&canonical_target);
    Some(stream_local_file(canonical_target, force_download, method, req_headers).await)
}

async fn try_stream_from_vm(
    context: &ServerContext,
    method: &Method,
    req_headers: &HeaderMap,
    tab_id: &TabId,
    path: &str,
) -> Option<Response> {
    let vm_token = context.clipboard.token_for_tab(tab_id)?;
    if !context.vm_files.has_connected_vm(&vm_token) {
        return None;
    }

    let force_download = !is_preview_on_click(Path::new(path));
    Some(
        stream_from_vm_token(
            context,
            method,
            req_headers,
            &vm_token,
            path,
            force_download,
        )
        .await,
    )
}

pub(crate) async fn stream_from_vm_token(
    context: &ServerContext,
    method: &Method,
    req_headers: &HeaderMap,
    vm_token: &str,
    path: &str,
    force_download: bool,
) -> Response {
    let is_preview = !force_download;
    let preview_limit = is_preview.then_some(MAX_PREVIEW_BYTES);
    let conditions = FileRequestConditions::from_request(method, req_headers);
    let options = VmFileReadOptions {
        preview_max_bytes: preview_limit,
        conditions,
    };

    match context
        .vm_files
        .fetch_from_vm(vm_token, path, options)
        .await
    {
        Ok(VmFileFetchOutcome::Full(head)) => {
            let (content_type, download_name) = vm_file_presentation(is_preview, &head.filename);
            let accept_ranges = head.validators.etag.is_some();
            let body_stream = stream::unfold(head.chunks, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            build_file_response(
                StatusCode::OK,
                Body::from_stream(body_stream),
                &FileResponseMeta {
                    content_length: head.size,
                    content_range: None,
                    content_type,
                    download_filename: download_name,
                    validators: &head.validators,
                    accept_ranges,
                },
            )
        }
        Ok(VmFileFetchOutcome::Partial { head, range }) => {
            let (content_type, download_name) = vm_file_presentation(is_preview, &head.filename);
            let body_stream = stream::unfold(head.chunks, |mut rx| async move {
                rx.recv().await.map(|item| (item, rx))
            });
            build_file_response(
                StatusCode::PARTIAL_CONTENT,
                Body::from_stream(body_stream),
                &FileResponseMeta {
                    content_length: range.length,
                    content_range: Some(range),
                    content_type,
                    download_filename: download_name,
                    validators: &head.validators,
                    accept_ranges: true,
                },
            )
        }
        Ok(VmFileFetchOutcome::Head {
            size,
            filename,
            validators,
        }) => {
            let (content_type, download_name) = vm_file_presentation(is_preview, &filename);
            let accept_ranges = validators.etag.is_some();
            build_file_response(
                StatusCode::OK,
                Body::empty(),
                &FileResponseMeta {
                    content_length: size,
                    content_range: None,
                    content_type,
                    download_filename: download_name,
                    validators: &validators,
                    accept_ranges,
                },
            )
        }
        Ok(VmFileFetchOutcome::NotModified { validators }) => {
            let accept_ranges = validators.etag.is_some();
            build_not_modified_response(&validators, accept_ranges)
        }
        Ok(VmFileFetchOutcome::RangeNotSatisfiable {
            total_size,
            validators,
        }) => build_range_not_satisfiable_response(total_size, &validators),
        Err(failure) => {
            let (status, msg) = failure.to_http();
            text_response(status, msg)
        }
    }
}

fn vm_file_presentation(is_preview: bool, filename: &str) -> (&'static str, Option<&str>) {
    if is_preview {
        (content_type_for_path(Path::new(filename)), None)
    } else {
        ("application/octet-stream", Some(filename))
    }
}

struct FileResponseMeta<'a> {
    content_length: u64,
    content_range: Option<ResolvedRange>,
    content_type: &'static str,
    download_filename: Option<&'a str>,
    validators: &'a FileValidators,
    accept_ranges: bool,
}

fn build_file_response(status: StatusCode, body: Body, meta: &FileResponseMeta<'_>) -> Response {
    let mut headers = HeaderMap::new();
    set_header(
        &mut headers,
        CONTENT_TYPE,
        HeaderValue::from_static(meta.content_type),
    );
    set_header(
        &mut headers,
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    set_header(
        &mut headers,
        X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    if meta.accept_ranges {
        set_header(
            &mut headers,
            ACCEPT_RANGES,
            HeaderValue::from_static("bytes"),
        );
    }
    if let Ok(len_val) = HeaderValue::from_str(&meta.content_length.to_string()) {
        set_header(&mut headers, CONTENT_LENGTH, len_val);
    }
    if let Some(range) = meta.content_range
        && let Ok(range_val) = HeaderValue::from_str(&range.content_range_header())
    {
        set_header(&mut headers, CONTENT_RANGE, range_val);
    }
    meta.validators.apply_headers(&mut headers);
    if let Some(filename) = meta.download_filename
        && let Some(disp) = content_disposition_attachment(filename)
    {
        set_header(&mut headers, CONTENT_DISPOSITION, disp);
    }
    (status, headers, body).into_response()
}

fn build_not_modified_response(validators: &FileValidators, accept_ranges: bool) -> Response {
    let mut headers = HeaderMap::new();
    set_header(
        &mut headers,
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    if accept_ranges {
        set_header(
            &mut headers,
            ACCEPT_RANGES,
            HeaderValue::from_static("bytes"),
        );
    }
    validators.apply_headers(&mut headers);
    (StatusCode::NOT_MODIFIED, headers, Body::empty()).into_response()
}

fn build_range_not_satisfiable_response(total_size: u64, validators: &FileValidators) -> Response {
    let mut headers = HeaderMap::new();
    set_header(
        &mut headers,
        CACHE_CONTROL,
        HeaderValue::from_static("no-cache"),
    );
    set_header(
        &mut headers,
        X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    set_header(
        &mut headers,
        ACCEPT_RANGES,
        HeaderValue::from_static("bytes"),
    );
    if let Ok(range_val) = HeaderValue::from_str(&unsatisfiable_content_range(total_size)) {
        set_header(&mut headers, CONTENT_RANGE, range_val);
    }
    validators.apply_headers(&mut headers);
    (StatusCode::RANGE_NOT_SATISFIABLE, headers, Body::empty()).into_response()
}

pub(crate) enum RedirectTarget {
    Project(String),
    Worktree {
        project_id: String,
        worktree_id: String,
    },
}

impl RedirectTarget {
    pub(crate) fn project_id(&self) -> &str {
        match self {
            Self::Project(project_id) | Self::Worktree { project_id, .. } => project_id,
        }
    }
}

pub(crate) struct RegisteredFile {
    pub(crate) owner: RedirectTarget,
    pub(crate) rel_path: PathBuf,
    pub(crate) canonical_target: PathBuf,
}

pub(crate) fn resolve_registered_file(
    store: &SqliteStore,
    raw_path: &str,
) -> Result<RegisteredFile, (StatusCode, &'static str)> {
    let canonical_target = resolve_local_regular_file(raw_path)?;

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

    let mut roots = Vec::new();
    let mut targets = Vec::new();
    for project in projects {
        if project.source_kind == ProjectSourceKind::Local
            && let Ok(root) = ConfinedRoot::open(Path::new(&project.root_path))
        {
            roots.push(root);
            targets.push(RedirectTarget::Project(project.id.into_inner()));
        }
    }
    for worktree in worktrees {
        if let Ok(root) = ConfinedRoot::open(Path::new(&worktree.path)) {
            roots.push(root);
            targets.push(RedirectTarget::Worktree {
                project_id: worktree.project_id.into_inner(),
                worktree_id: worktree.id.into_inner(),
            });
        }
    }

    let Some((best_index, rel_path)) = find_deepest_containing_root(&roots, &canonical_target)
    else {
        return Err((
            StatusCode::FORBIDDEN,
            "Only files inside registered Beamshift projects can be opened in the browser.",
        ));
    };
    let owner = targets.swap_remove(best_index);

    Ok(RegisteredFile {
        owner,
        rel_path,
        canonical_target,
    })
}

fn format_registered_redirect(file: &RegisteredFile) -> Result<String, (StatusCode, &'static str)> {
    let encoded_rel = encode_rel_path(&file.rel_path)?;
    let base_url = match &file.owner {
        RedirectTarget::Project(project_id) => {
            let encoded_id = encode_segment(project_id);
            format!("/api/projects/{encoded_id}/files/{encoded_rel}")
        }
        RedirectTarget::Worktree {
            project_id,
            worktree_id,
        } => {
            let encoded_id = encode_segment(project_id);
            let encoded_wt = encode_segment(worktree_id);
            format!("/api/projects/{encoded_id}/worktrees/{encoded_wt}/files/{encoded_rel}")
        }
    };
    if is_preview_on_click(&file.canonical_target) {
        Ok(base_url)
    } else {
        Ok(format!("{base_url}?download=1"))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RelativeFilePathError {
    EmptyPath,
    InvalidPath,
}

impl RelativeFilePathError {
    const fn to_http_response(self) -> (StatusCode, &'static str) {
        match self {
            Self::EmptyPath => (StatusCode::BAD_REQUEST, "File path cannot be empty."),
            Self::InvalidPath => (StatusCode::FORBIDDEN, "Invalid file path."),
        }
    }
}

pub(crate) fn validate_relative_file_path(rel_path: &str) -> Result<&Path, RelativeFilePathError> {
    let trimmed = rel_path.trim_start_matches('/');
    if trimmed.is_empty() {
        return Err(RelativeFilePathError::EmptyPath);
    }
    let rel = Path::new(trimmed);
    for component in rel.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(RelativeFilePathError::InvalidPath);
        }
    }
    Ok(rel)
}

pub(crate) fn resolve_file_under_root(
    root_path: impl AsRef<Path>,
    rel: &Path,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let root = ConfinedRoot::open(root_path.as_ref()).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            "Project directory is not available on the server.",
        )
    })?;
    root.resolve_regular_file(rel).map_err(|err| match err {
        ConfinedPathError::OutsideRoot => (
            StatusCode::FORBIDDEN,
            "File is outside the project directory.",
        ),
        ConfinedPathError::NotRegular => (StatusCode::BAD_REQUEST, "Path is not a regular file."),
        _ => (StatusCode::NOT_FOUND, "File not found."),
    })
}

pub(crate) fn resolve_project_file_path(
    store: &SqliteStore,
    project_id: &str,
    rel_path: &str,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let pid = ProjectId::new(project_id.to_owned());
    let project = store
        .get_explicit_project(&pid)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project."))?
        .ok_or((StatusCode::NOT_FOUND, "Project not found."))?;

    let root_path = match project.source_kind {
        ProjectSourceKind::Local => project.root_path,
        ProjectSourceKind::ManagedGit => {
            store
                .get_primary_worktree(&pid)
                .map_err(|_| {
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "Failed to load primary worktree.",
                    )
                })?
                .ok_or((StatusCode::NOT_FOUND, "Project has no primary worktree."))?
                .path
        }
    };
    let rel =
        validate_relative_file_path(rel_path).map_err(RelativeFilePathError::to_http_response)?;
    resolve_file_under_root(&root_path, rel)
}

pub(crate) fn resolve_worktree_file_path(
    store: &SqliteStore,
    project_id: &str,
    worktree_id: &str,
    rel_path: &str,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let pid = ProjectId::new(project_id.to_owned());
    if store
        .get_explicit_project(&pid)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project."))?
        .is_none()
    {
        return Err((StatusCode::NOT_FOUND, "Project not found."));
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

    let rel =
        validate_relative_file_path(rel_path).map_err(RelativeFilePathError::to_http_response)?;
    resolve_file_under_root(&worktree.path, rel)
}

pub(crate) fn resolve_scratch_file_path(
    store: &SqliteStore,
    conv_id: ConversationId,
    rel_path: &str,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let conversation = store
        .get_conversation(conv_id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load scratch conversation.",
            )
        })?
        .filter(|item| item.kind == ConversationKind::Scratch)
        .ok_or((StatusCode::NOT_FOUND, "Scratch conversation not found."))?;
    let scratch_session = store
        .get_scratch_session(conversation.id)
        .map_err(|_| {
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to load scratch session.",
            )
        })?
        .ok_or((StatusCode::NOT_FOUND, "Scratch conversation not found."))?;
    let project_roots = load_project_roots(store).map_err(|_| {
        (
            StatusCode::INTERNAL_SERVER_ERROR,
            "Failed to load project roots.",
        )
    })?;
    let identified =
        scratch::identify_scratch_dir(&scratch_session.dir, &project_roots).ok_or((
            StatusCode::NOT_FOUND,
            "Scratch directory is not available on the server.",
        ))?;
    let rel =
        validate_relative_file_path(rel_path).map_err(RelativeFilePathError::to_http_response)?;
    resolve_file_under_root(&identified.dir, rel)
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

pub(crate) fn is_inline_asset(path: &Path) -> bool {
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

pub(crate) fn encode_segment(input: &str) -> String {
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
        Some("md" | "txt") => "text/plain; charset=utf-8",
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

pub(crate) fn text_response(status: StatusCode, message: &'static str) -> Response {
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

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt;
    use std::fs;
    use std::io;
    use std::path::PathBuf;

    use axum::http::StatusCode;
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_core::worktree::{NewProjectWorktree, WorktreeId, WorktreeStore};
    use beamshift_store::{SqliteStore, StoreError};
    use uuid::Uuid;

    use super::{resolve_project_file_path, resolve_worktree_file_path};

    #[derive(Debug)]
    enum FilesApiTestError {
        Io(io::Error),
        Store(StoreError),
        NonUtf8Path,
    }

    impl fmt::Display for FilesApiTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Store(err) => err.fmt(formatter),
                Self::NonUtf8Path => formatter.write_str("test path is not valid UTF-8"),
            }
        }
    }

    impl Error for FilesApiTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Store(err) => Some(err),
                Self::NonUtf8Path => None,
            }
        }
    }

    impl From<io::Error> for FilesApiTestError {
        fn from(err: io::Error) -> Self {
            Self::Io(err)
        }
    }

    impl From<StoreError> for FilesApiTestError {
        fn from(err: StoreError) -> Self {
            Self::Store(err)
        }
    }

    struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        fn new(prefix: &str) -> Result<Self, io::Error> {
            let path = std::env::temp_dir().join(format!("{prefix}-{}", Uuid::new_v4()));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path) {
                eprintln!("failed to clean up temp dir {}: {err}", self.path.display());
            }
        }
    }

    fn path_str(path: &std::path::Path) -> Result<String, FilesApiTestError> {
        path.to_str()
            .map(str::to_owned)
            .ok_or(FilesApiTestError::NonUtf8Path)
    }

    #[test]
    fn resolve_project_file_path_serves_managed_git_primary_worktree()
    -> Result<(), FilesApiTestError> {
        let dir = TempDir::new("beamshift-files-api-managed")?;
        let store = SqliteStore::open(&dir.path)?;

        let bare_dir = dir.path.join("repos").join("proj-managed.git");
        let primary_dir = dir.path.join("worktrees").join("primary");
        let secondary_dir = dir.path.join("worktrees").join("secondary");
        let outside_file = dir.path.join("secret.txt");
        fs::create_dir_all(&bare_dir)?;
        fs::create_dir_all(primary_dir.join("src"))?;
        fs::create_dir_all(secondary_dir.join("src"))?;
        fs::write(&outside_file, "secret")?;
        let primary_file = primary_dir.join("src").join("lib.rs");
        let secondary_only = secondary_dir.join("src").join("feature.rs");
        fs::write(&primary_file, "pub fn primary() {}\n")?;
        fs::write(&secondary_only, "pub fn secondary() {}\n")?;

        let (project, primary) = store.create_project_with_primary_worktree(
            &NewProject {
                id: ProjectId::new("proj-managed"),
                name: String::from("Managed"),
                root_path: path_str(&bare_dir)?,
                source_kind: ProjectSourceKind::ManagedGit,
                remote_url: None,
            },
            &NewProjectWorktree {
                id: WorktreeId::new("wt-primary"),
                project_id: ProjectId::new("proj-managed"),
                name: String::from("main"),
                branch: Some(String::from("main")),
                path: path_str(&primary_dir)?,
                is_primary: true,
            },
        )?;
        assert!(primary.is_primary);

        let secondary = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-secondary"),
            project_id: project.id.clone(),
            name: String::from("feat"),
            branch: Some(String::from("feat")),
            path: path_str(&secondary_dir)?,
            is_primary: false,
        })?;
        assert!(!secondary.is_primary);

        let resolved = resolve_project_file_path(&store, project.id.as_str(), "src/lib.rs");
        assert_eq!(resolved, Ok(fs::canonicalize(&primary_file)?));

        let missing_in_primary =
            resolve_project_file_path(&store, project.id.as_str(), "src/feature.rs");
        assert_eq!(
            missing_in_primary,
            Err((StatusCode::NOT_FOUND, "File not found."))
        );

        let resolved_secondary = resolve_worktree_file_path(
            &store,
            project.id.as_str(),
            secondary.id.as_str(),
            "src/feature.rs",
        );
        assert_eq!(resolved_secondary, Ok(fs::canonicalize(&secondary_only)?));

        let traversal = resolve_project_file_path(&store, project.id.as_str(), "../secret.txt");
        assert_eq!(
            traversal,
            Err((StatusCode::FORBIDDEN, "Invalid file path."))
        );
        Ok(())
    }

    #[test]
    fn resolve_project_file_path_errors_when_managed_git_has_no_primary_worktree()
    -> Result<(), FilesApiTestError> {
        let dir = TempDir::new("beamshift-files-api-no-primary")?;
        let store = SqliteStore::open(&dir.path)?;

        let bare_dir = dir.path.join("repos").join("proj-orphan.git");
        let secondary_dir = dir.path.join("worktrees").join("secondary");
        fs::create_dir_all(&bare_dir)?;
        fs::create_dir_all(&secondary_dir)?;
        fs::write(secondary_dir.join("README.md"), "hello\n")?;

        let project = store.create_project(&NewProject {
            id: ProjectId::new("proj-orphan"),
            name: String::from("Orphan"),
            root_path: path_str(&bare_dir)?,
            source_kind: ProjectSourceKind::ManagedGit,
            remote_url: None,
        })?;
        let secondary = store.create_worktree(&NewProjectWorktree {
            id: WorktreeId::new("wt-only-secondary"),
            project_id: project.id.clone(),
            name: String::from("feat"),
            branch: Some(String::from("feat")),
            path: path_str(&secondary_dir)?,
            is_primary: false,
        })?;
        assert!(!secondary.is_primary);

        let res = resolve_project_file_path(&store, project.id.as_str(), "README.md");
        assert_eq!(
            res,
            Err((StatusCode::NOT_FOUND, "Project has no primary worktree."))
        );
        Ok(())
    }

    #[test]
    fn resolve_scratch_file_path_confines_files_and_rejects_escapes_and_project_ids()
    -> Result<(), FilesApiTestError> {
        use std::os::unix::fs::symlink;

        use beamshift_core::ledger::LedgerStore;

        let dir = TempDir::new("beamshift-files-api-scratch")?;
        let store = SqliteStore::open(&dir.path)?;

        let project_dir = dir.path.join("proj");
        fs::create_dir_all(&project_dir)?;
        let project = store.create_project(&NewProject {
            id: ProjectId::new("proj-not-scratch"),
            name: String::from("Proj"),
            root_path: path_str(&project_dir)?,
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?;
        let project_conv = store.create_conversation(&project.id)?;

        let scratch_session = crate::scratch::create_scratch_session_with_check(|_| false)
            .map_err(|err| io::Error::other(err.to_string()))?;
        let scratch_dir_guard = TempDir {
            path: scratch_session.dir.clone(),
        };
        let scratch_file = scratch_dir_guard.path.join("out").join("report.html");
        fs::create_dir_all(scratch_dir_guard.path.join("out"))?;
        fs::write(&scratch_file, "<h1>ok</h1>")?;

        let outside_secret = dir.path.join("outside.txt");
        fs::write(&outside_secret, "secret")?;
        symlink(&outside_secret, scratch_dir_guard.path.join("escape.txt"))?;

        let (scratch_conv, _) = store.create_scratch_conversation(
            &scratch_session.name,
            &path_str(&scratch_dir_guard.path)?,
            &[],
        )?;

        let resolved = super::resolve_scratch_file_path(&store, scratch_conv.id, "out/report.html");
        assert_eq!(resolved, Ok(fs::canonicalize(&scratch_file)?));

        let traversal = super::resolve_scratch_file_path(&store, scratch_conv.id, "../outside.txt");
        assert_eq!(
            traversal,
            Err((StatusCode::FORBIDDEN, "Invalid file path."))
        );

        let sym_escape = super::resolve_scratch_file_path(&store, scratch_conv.id, "escape.txt");
        assert_eq!(
            sym_escape,
            Err((
                StatusCode::FORBIDDEN,
                "File is outside the project directory."
            ))
        );

        let wrong_kind =
            super::resolve_scratch_file_path(&store, project_conv.id, "out/report.html");
        assert_eq!(
            wrong_kind,
            Err((StatusCode::NOT_FOUND, "Scratch conversation not found."))
        );
        Ok(())
    }
}
