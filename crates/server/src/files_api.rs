// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_TYPE, LOCATION,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_core::terminal::TabId;
use futures_util::stream;
use serde::Deserialize;
use tokio::fs::File;
use tokio::task;
use tokio_util::io::ReaderStream;

use crate::routes::ServerContext;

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
            text_response(host_status, host_msg)
        }
    }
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

    let Ok(file) = File::open(&canonical_target).await else {
        return text_response(StatusCode::NOT_FOUND, "File not found.");
    };
    let Ok(meta) = file.metadata().await else {
        return text_response(StatusCode::NOT_FOUND, "File not found.");
    };
    if !meta.is_file() {
        return text_response(StatusCode::BAD_REQUEST, "Path is not a regular file.");
    }

    let force_download = query.download.unwrap_or(0) != 0 || !is_inline_asset(&canonical_target);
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

fn resolve_project_redirect(
    store: &impl ProjectStore,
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

    let mut best_match: Option<(usize, String, PathBuf)> = None;
    for project in projects {
        let Ok(canonical_root) = fs::canonicalize(&project.root_path) else {
            continue;
        };
        if let Ok(rel) = canonical_target.strip_prefix(&canonical_root) {
            let depth = canonical_root.components().count();
            if best_match
                .as_ref()
                .is_none_or(|(best_depth, _, _)| depth > *best_depth)
            {
                best_match = Some((depth, project.id.into_inner(), rel.to_path_buf()));
            }
        }
    }

    let Some((_, project_id, rel_path)) = best_match else {
        return Err((
            StatusCode::FORBIDDEN,
            "Only files inside registered Beamshift projects can be opened in the browser.",
        ));
    };

    let encoded_id = encode_segment(&project_id);
    let encoded_rel = encode_rel_path(&rel_path)?;
    if is_preview_on_click(&canonical_target) {
        Ok(format!("/api/projects/{encoded_id}/files/{encoded_rel}"))
    } else {
        Ok(format!(
            "/api/projects/{encoded_id}/files/{encoded_rel}?download=1"
        ))
    }
}

fn resolve_project_file_path(
    store: &impl ProjectStore,
    project_id: &str,
    rel_path: &str,
) -> Result<PathBuf, (StatusCode, &'static str)> {
    let project = store
        .get_project(&ProjectId::new(project_id.to_owned()))
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project."))?
        .ok_or((StatusCode::NOT_FOUND, "Project not found."))?;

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

    let canonical_root = fs::canonicalize(&project.root_path).map_err(|_| {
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
