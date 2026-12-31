// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{ApiErrorResponse, AttachmentUploadResponse};
use beamshift_core::terminal::{TabId, TabKind, TabMeta};
use tracing::{error, warn};

use crate::api::ApiError;
use crate::attachment_name::{AttachmentFileName, AttachmentNameHeaderError};
use crate::auth::AuthenticatedSession;
use crate::local_attachments::LocalAttachmentError;
use crate::routes::ServerContext;
use crate::vm_files::VmUploadFailure;

#[derive(Debug)]
pub enum AttachmentError {
    Auth(ApiError),
    MissingFileName,
    UnreadableFileName,
    TabLookup,
    TabNotFound,
    VmFileServiceUnavailable,
    UploadTimedOut,
    UploadInterrupted,
    VmOutOfSpace,
    VmWriteFailed,
    HostWriteFailed,
}

impl AttachmentError {
    const fn status(&self) -> StatusCode {
        match self {
            Self::Auth(err) => err.status_code(),
            Self::MissingFileName | Self::UnreadableFileName | Self::UploadInterrupted => {
                StatusCode::BAD_REQUEST
            }
            Self::TabNotFound => StatusCode::NOT_FOUND,
            Self::VmFileServiceUnavailable => StatusCode::SERVICE_UNAVAILABLE,
            Self::UploadTimedOut => StatusCode::GATEWAY_TIMEOUT,
            Self::VmOutOfSpace => StatusCode::INSUFFICIENT_STORAGE,
            Self::VmWriteFailed => StatusCode::BAD_GATEWAY,
            Self::TabLookup | Self::HostWriteFailed => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    const fn code(&self) -> &'static str {
        match self {
            Self::Auth(err) => err.error_code(),
            Self::MissingFileName => "missing_file_name",
            Self::UnreadableFileName => "unreadable_file_name",
            Self::TabLookup => "tab_lookup_failed",
            Self::TabNotFound => "tab_not_found",
            Self::VmFileServiceUnavailable => "vm_file_service_unavailable",
            Self::UploadTimedOut => "upload_timed_out",
            Self::UploadInterrupted => "upload_interrupted",
            Self::VmOutOfSpace => "vm_out_of_space",
            Self::VmWriteFailed => "vm_write_failed",
            Self::HostWriteFailed => "host_write_failed",
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::Auth(err) => err.message(),
            Self::MissingFileName => "Missing file name header",
            Self::UnreadableFileName => "Invalid file name",
            Self::TabLookup => "Couldn't look up terminal tab",
            Self::TabNotFound => "Terminal tab is closed",
            Self::VmFileServiceUnavailable => {
                "VM upload service is unavailable — restart the VM and try again"
            }
            Self::UploadTimedOut => "Upload timed out waiting for the VM",
            Self::UploadInterrupted => "Upload interrupted before finishing",
            Self::VmOutOfSpace => "VM ran out of space in /tmp",
            Self::VmWriteFailed => "VM couldn't save the uploaded file",
            Self::HostWriteFailed => "Server couldn't save the uploaded file",
        }
    }

    fn from_vm(failure: VmUploadFailure) -> Self {
        match failure {
            VmUploadFailure::ServiceUnavailable => Self::VmFileServiceUnavailable,
            VmUploadFailure::BodyInterrupted => Self::UploadInterrupted,
            VmUploadFailure::GuestTimedOut => Self::UploadTimedOut,
            VmUploadFailure::GuestOutOfSpace => Self::VmOutOfSpace,
            VmUploadFailure::GuestWriteFailed
            | VmUploadFailure::GuestReportedInvalidPath
            | VmUploadFailure::GuestStoppedReporting => {
                error!(?failure, "VM could not save an uploaded attachment");
                Self::VmWriteFailed
            }
        }
    }

    fn from_local(err: &LocalAttachmentError) -> Self {
        if let LocalAttachmentError::ReceiveBody { .. } = err {
            warn!(%err, "attachment upload ended early");
            return Self::UploadInterrupted;
        }
        error!(%err, "server could not save an uploaded attachment");
        Self::HostWriteFailed
    }
}

impl IntoResponse for AttachmentError {
    fn into_response(self) -> Response {
        (
            self.status(),
            Json(ApiErrorResponse::new(self.code(), self.message())),
        )
            .into_response()
    }
}

pub async fn upload_attachment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(tab_id): Path<String>,
    request: Request,
) -> Result<Json<AttachmentUploadResponse>, AttachmentError> {
    let tab = find_tab(&context, &TabId::new(tab_id)).await?;
    if let Err(err) = session.require_tab_access(&tab) {
        if matches!(
            &tab.owner,
            beamshift_core::terminal::TabOwner::Project(project_id) if project_id.is_implicit_home()
        ) {
            return Err(AttachmentError::TabNotFound);
        }
        return Err(AttachmentError::Auth(err));
    }
    let filename =
        AttachmentFileName::from_headers(request.headers()).map_err(|err| match err {
            AttachmentNameHeaderError::Missing => AttachmentError::MissingFileName,
            AttachmentNameHeaderError::Unreadable => AttachmentError::UnreadableFileName,
        })?;
    let body = request.into_body();
    let path = match tab.kind {
        TabKind::Local => {
            let stored = context
                .local_attachments
                .store(&tab.id, &filename, body)
                .await
                .map_err(|err| AttachmentError::from_local(&err))?;
            keep_if_tab_open(&context, &tab.id, &filename).await?;
            host_path_text(stored)?
        }
        TabKind::Vm => {
            let vm_token = context
                .clipboard
                .token_for_tab(&tab.id)
                .filter(|token| context.vm_files.has_connected_vm(token))
                .ok_or(AttachmentError::VmFileServiceUnavailable)?;
            context
                .vm_files
                .push_to_vm(&vm_token, &filename, body)
                .await
                .map_err(AttachmentError::from_vm)?
        }
    };
    Ok(Json(AttachmentUploadResponse { path }))
}

async fn find_tab(context: &ServerContext, tab_id: &TabId) -> Result<TabMeta, AttachmentError> {
    context
        .daemon
        .get_tab(tab_id)
        .await
        .map_err(|err| {
            error!(%err, "failed to look up terminal tab for an attachment");
            AttachmentError::TabLookup
        })?
        .ok_or(AttachmentError::TabNotFound)
}

fn host_path_text(path: PathBuf) -> Result<String, AttachmentError> {
    path.into_os_string().into_string().map_err(|raw| {
        error!(path = ?raw, "uploaded attachment path is not valid UTF-8");
        AttachmentError::HostWriteFailed
    })
}

async fn keep_if_tab_open(
    context: &ServerContext,
    tab_id: &TabId,
    filename: &AttachmentFileName,
) -> Result<(), AttachmentError> {
    match find_tab(context, tab_id).await {
        Ok(_) => Ok(()),
        Err(AttachmentError::TabNotFound) => {
            context.local_attachments.release_tab(tab_id).await;
            Err(AttachmentError::TabNotFound)
        }
        Err(err) => {
            context.local_attachments.discard(tab_id, filename).await;
            Err(err)
        }
    }
}
