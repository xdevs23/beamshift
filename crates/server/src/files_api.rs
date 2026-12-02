// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;

use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, LOCATION, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use beamshift_core::project::{ProjectId, ProjectStore};
use serde::Deserialize;
use tokio::task;

use crate::routes::ServerContext;

// Keep direct browser previews bounded so clicking a huge binary cannot exhaust server memory.
const MAX_PREVIEW_BYTES: u64 = 16 * 1024 * 1024;

#[derive(Debug, Deserialize)]
pub struct OpenFileQuery {
    pub path: Option<String>,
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
        Err((status, msg)) => text_response(status, msg),
    }
}

pub async fn serve_project_file(
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, rel_path)): AxumPath<(String, String)>,
) -> Response {
    let store = Arc::clone(&context.store);
    let loaded =
        task::spawn_blocking(move || load_project_file(store.as_ref(), &project_id, &rel_path))
            .await
            .unwrap_or(Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to read project file.",
            )));

    match loaded {
        Ok((bytes, content_type)) => (
            StatusCode::OK,
            [
                (CONTENT_TYPE, HeaderValue::from_static(content_type)),
                (CACHE_CONTROL, HeaderValue::from_static("no-cache")),
                (X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff")),
            ],
            bytes,
        )
            .into_response(),
        Err((status, msg)) => text_response(status, msg),
    }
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
    Ok(format!("/api/projects/{encoded_id}/files/{encoded_rel}"))
}

fn load_project_file(
    store: &impl ProjectStore,
    project_id: &str,
    rel_path: &str,
) -> Result<(Vec<u8>, &'static str), (StatusCode, &'static str)> {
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

    let meta =
        fs::metadata(&canonical_target).map_err(|_| (StatusCode::NOT_FOUND, "File not found."))?;
    if !meta.is_file() {
        return Err((StatusCode::BAD_REQUEST, "Path is not a regular file."));
    }
    if meta.len() > MAX_PREVIEW_BYTES {
        return Err((
            StatusCode::PAYLOAD_TOO_LARGE,
            "File exceeds the 16 MiB browser preview limit.",
        ));
    }

    let bytes = fs::read(&canonical_target)
        .map_err(|_| (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file."))?;
    let content_type = content_type_for_path(&canonical_target);
    Ok((bytes, content_type))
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
        Some("pdf") => "application/pdf",
        Some("json") => "application/json; charset=utf-8",
        _ => "text/plain; charset=utf-8",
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
