// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::{Path as AxumPath, Query, State};
use axum::http::header::{
    CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
    X_CONTENT_TYPE_OPTIONS,
};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use beamshift_contracts::{TaskEvidenceKindWire, TaskEvidenceRecord};
use beamshift_core::access::Permission;
use beamshift_core::board::BoardStore;
use beamshift_core::board_evidence::{TaskEvidence, TaskEvidenceId, TaskEvidenceKind};
use beamshift_core::project::ProjectId;
use beamshift_store::StoreError;
use tokio::fs::File as TokioFile;
use tokio::task;
use tokio_util::io::ReaderStream;
use tracing::{error, warn};

use crate::auth::AuthenticatedSession;
use crate::board_api::{BoardApiError, author_kind_to_wire};
use crate::evidence_storage::{
    EvidenceContentMeta, OpenEvidenceContentError, OpenedEvidenceContent, open_evidence_content,
    read_evidence_metadata,
};
use crate::files_api::{ServeFileQuery, encode_segment, text_response};
use crate::http_ranges::set_header;
use crate::routes::ServerContext;

const EVIDENCE_STREAM_CHUNK_BYTES: usize = 64 * 1024;
const STRICT_SANDBOX_CSP: &str = "default-src 'none'; sandbox";
const DOCUMENT_SANDBOX_CSP: &str = "sandbox";
const PDF_FRAME_CSP: &str = "default-src 'none'; frame-ancestors 'self'";
const PRIVATE_NO_STORE: &str = "private, no-store";

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new().route(
        "/api/projects/{id}/board/evidence/{evidence_id}/content",
        get(serve_evidence_content),
    )
}

pub(crate) fn collect_evidence_content_meta(
    data_dir: &Path,
    project_id: &ProjectId,
    evidence: &[TaskEvidence],
) -> HashMap<TaskEvidenceId, EvidenceContentMeta> {
    let mut result = HashMap::new();
    for item in evidence {
        if item.kind != TaskEvidenceKind::File {
            continue;
        }
        if let Some(meta) = read_evidence_metadata(data_dir, project_id, item.id) {
            let _prev = result.insert(item.id, meta);
        }
    }
    result
}

pub(crate) fn task_evidence_to_record(
    evidence: TaskEvidence,
    meta: Option<EvidenceContentMeta>,
) -> TaskEvidenceRecord {
    let (has_content, filename, size_bytes, is_image, mime_type) = match meta {
        Some(content) => (
            true,
            Some(content.filename),
            Some(content.size_bytes),
            content.is_image,
            Some(content.mime_type),
        ),
        None => (false, None, None, false, None),
    };
    TaskEvidenceRecord {
        id: evidence.id.as_i64(),
        task_id: evidence.task_id.as_i64(),
        kind: evidence_kind_to_wire(evidence.kind),
        title: evidence.title,
        summary: evidence.summary,
        reference: evidence.reference,
        author_kind: author_kind_to_wire(evidence.author.kind()),
        author_label: evidence.author.label().to_owned(),
        created_at: evidence.created_at,
        updated_at: evidence.updated_at,
        has_content,
        filename,
        size_bytes,
        is_image,
        mime_type,
    }
}

const fn evidence_kind_to_wire(kind: TaskEvidenceKind) -> TaskEvidenceKindWire {
    match kind {
        TaskEvidenceKind::Command => TaskEvidenceKindWire::Command,
        TaskEvidenceKind::File => TaskEvidenceKindWire::File,
        TaskEvidenceKind::Link => TaskEvidenceKindWire::Link,
        TaskEvidenceKind::Note => TaskEvidenceKindWire::Note,
    }
}

enum LoadEvidenceContentError {
    NotFound,
    Forbidden(&'static str),
    BadRequest(&'static str),
    Internal(&'static str),
}

impl LoadEvidenceContentError {
    fn into_response(self) -> Response {
        match self {
            Self::NotFound => text_response(StatusCode::NOT_FOUND, "Evidence file not found."),
            Self::Forbidden(msg) => text_response(StatusCode::FORBIDDEN, msg),
            Self::BadRequest(msg) => text_response(StatusCode::BAD_REQUEST, msg),
            Self::Internal(msg) => text_response(StatusCode::INTERNAL_SERVER_ERROR, msg),
        }
    }
}

pub async fn serve_evidence_content(
    session: AuthenticatedSession,
    method: Method,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, evidence_id)): AxumPath<(String, i64)>,
    Query(query): Query<ServeFileQuery>,
) -> Response {
    let pid = ProjectId::new(project_id);
    if let Err(err) = session.require_project(Permission::ProjectBoardRead, &pid) {
        return BoardApiError::from(err).into_response();
    }
    if evidence_id <= 0 {
        return LoadEvidenceContentError::NotFound.into_response();
    }

    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let eid = TaskEvidenceId::new(evidence_id);
    let opened = task::spawn_blocking(move || {
        let board = store.load_board(&pid).map_err(|err| match err {
            StoreError::ProjectNotFound { .. } => LoadEvidenceContentError::NotFound,
            other => {
                error!(%other, project_id = pid.as_str(), "failed to load board for evidence content");
                LoadEvidenceContentError::Internal("Failed to load board evidence.")
            }
        })?;
        let exists = board.evidence.iter().any(|item| item.id == eid);
        if !exists {
            return Err(LoadEvidenceContentError::NotFound);
        }
        open_evidence_content(&data_dir, &pid, eid).map_err(|err| {
            map_open_evidence_error(&pid, eid, err)
        })
    })
    .await;

    let opened = match opened {
        Ok(Ok(payload)) => payload,
        Ok(Err(err)) => return err.into_response(),
        Err(err) => {
            error!(%err, evidence_id, "evidence content open task failed");
            return LoadEvidenceContentError::Internal("Failed to open evidence file.")
                .into_response();
        }
    };

    let force_download = query.download.unwrap_or(0) != 0;
    build_evidence_response(opened, force_download, &method)
}

fn map_open_evidence_error(
    project_id: &ProjectId,
    evidence_id: TaskEvidenceId,
    err: OpenEvidenceContentError,
) -> LoadEvidenceContentError {
    match err {
        OpenEvidenceContentError::NotFound | OpenEvidenceContentError::InvalidEvidenceId => {
            LoadEvidenceContentError::NotFound
        }
        OpenEvidenceContentError::InvalidProjectDir => {
            LoadEvidenceContentError::Forbidden("Invalid project directory.")
        }
        OpenEvidenceContentError::Symlink => {
            warn!(
                project_id = project_id.as_str(),
                evidence_id = evidence_id.as_i64(),
                "rejected symlink while opening managed evidence file"
            );
            LoadEvidenceContentError::Forbidden("Evidence file cannot be a symbolic link.")
        }
        OpenEvidenceContentError::OutsideRoot => {
            warn!(
                project_id = project_id.as_str(),
                evidence_id = evidence_id.as_i64(),
                "rejected out-of-root path while opening managed evidence file"
            );
            LoadEvidenceContentError::Forbidden(
                "Evidence file is outside the managed evidence directory.",
            )
        }
        OpenEvidenceContentError::NotRegular => {
            LoadEvidenceContentError::BadRequest("Evidence path is not a regular file.")
        }
        OpenEvidenceContentError::PermissionDenied(io_err) => {
            warn!(
                %io_err,
                project_id = project_id.as_str(),
                evidence_id = evidence_id.as_i64(),
                "managed evidence file access denied"
            );
            LoadEvidenceContentError::Forbidden("Evidence file cannot be read.")
        }
        OpenEvidenceContentError::InvalidMetadata => {
            warn!(
                project_id = project_id.as_str(),
                evidence_id = evidence_id.as_i64(),
                "managed evidence metadata is invalid"
            );
            LoadEvidenceContentError::Internal("Evidence metadata is invalid.")
        }
        OpenEvidenceContentError::Io(io_err) => {
            error!(
                %io_err,
                project_id = project_id.as_str(),
                evidence_id = evidence_id.as_i64(),
                "failed to read managed evidence file"
            );
            LoadEvidenceContentError::Internal("Failed to read evidence file.")
        }
    }
}

struct ContentPresentation {
    content_type: &'static str,
    inline: bool,
    csp: &'static str,
}

fn resolve_presentation(sniffed_mime: &'static str, force_download: bool) -> ContentPresentation {
    if force_download {
        return ContentPresentation {
            content_type: "application/octet-stream",
            inline: false,
            csp: STRICT_SANDBOX_CSP,
        };
    }
    match sniffed_mime {
        "image/png" | "image/jpeg" | "image/webp" | "image/gif" | "image/avif" => {
            ContentPresentation {
                content_type: sniffed_mime,
                inline: true,
                csp: STRICT_SANDBOX_CSP,
            }
        }
        "text/html" => ContentPresentation {
            content_type: "text/html; charset=utf-8",
            inline: true,
            csp: DOCUMENT_SANDBOX_CSP,
        },
        "image/svg+xml" => ContentPresentation {
            content_type: "image/svg+xml",
            inline: true,
            csp: DOCUMENT_SANDBOX_CSP,
        },
        "application/pdf" => ContentPresentation {
            content_type: "application/pdf",
            inline: true,
            csp: PDF_FRAME_CSP,
        },
        "application/json" => ContentPresentation {
            content_type: "application/json; charset=utf-8",
            inline: true,
            csp: STRICT_SANDBOX_CSP,
        },
        "text/markdown" | "text/plain" => ContentPresentation {
            content_type: "text/plain; charset=utf-8",
            inline: true,
            csp: STRICT_SANDBOX_CSP,
        },
        _ => ContentPresentation {
            content_type: "application/octet-stream",
            inline: false,
            csp: STRICT_SANDBOX_CSP,
        },
    }
}

fn build_evidence_response(
    opened: OpenedEvidenceContent,
    force_download: bool,
    method: &Method,
) -> Response {
    let presentation = resolve_presentation(opened.sniffed_mime_type, force_download);
    let size_bytes = opened.metadata.len();
    let filename = opened.content_meta.filename.trim();
    let disposition_name = if filename.is_empty() {
        "evidence"
    } else {
        filename
    };

    let mut headers = HeaderMap::new();
    set_header(
        &mut headers,
        CONTENT_TYPE,
        HeaderValue::from_static(presentation.content_type),
    );
    set_header(
        &mut headers,
        X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    set_header(
        &mut headers,
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(presentation.csp),
    );
    set_header(
        &mut headers,
        CACHE_CONTROL,
        HeaderValue::from_static(PRIVATE_NO_STORE),
    );
    if let Ok(len_val) = HeaderValue::from_str(&size_bytes.to_string()) {
        set_header(&mut headers, CONTENT_LENGTH, len_val);
    }
    set_header(
        &mut headers,
        CONTENT_DISPOSITION,
        safe_content_disposition(presentation.inline, disposition_name),
    );

    if *method == Method::HEAD {
        return (StatusCode::OK, headers, Body::empty()).into_response();
    }

    let stream = ReaderStream::with_capacity(
        TokioFile::from_std(opened.file),
        EVIDENCE_STREAM_CHUNK_BYTES,
    );
    (StatusCode::OK, headers, Body::from_stream(stream)).into_response()
}

fn safe_content_disposition(inline: bool, filename: &str) -> HeaderValue {
    let disposition = if inline { "inline" } else { "attachment" };
    let ascii_fallback: String = filename
        .chars()
        .filter(|ch| ch.is_ascii_graphic() && !matches!(ch, '"' | '\\' | '/' | ';'))
        .collect();
    let fallback = if ascii_fallback.is_empty() {
        "evidence"
    } else {
        ascii_fallback.as_str()
    };
    let encoded_utf8 = encode_segment(filename);
    let formatted =
        format!("{disposition}; filename=\"{fallback}\"; filename*=UTF-8''{encoded_utf8}");
    HeaderValue::from_str(&formatted)
        .unwrap_or_else(|_| HeaderValue::from_static(if inline { "inline" } else { "attachment" }))
}

#[cfg(test)]
mod tests;
