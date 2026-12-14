// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path as AxumPath, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{ApiErrorResponse, ManagerAttachmentUploadResponse};
use beamshift_core::project::{ProjectId, ProjectStore};
use tokio::task;
use tracing::{error, warn};

use crate::attachment_name::{AttachmentFileName, AttachmentNameHeaderError};
use crate::manager_attachments::{ManagerAttachmentDeleteError, ManagerAttachmentStoreError};
use crate::routes::ServerContext;

pub enum ManagerAttachmentApiError {
    MissingFileName,
    UnreadableFileName,
    InvalidProjectId,
    InvalidAttachmentId,
    ProjectNotFound,
    UploadInterrupted,
    HostWriteFailed,
    Storage,
}

impl ManagerAttachmentApiError {
    const fn status(&self) -> StatusCode {
        match self {
            Self::MissingFileName
            | Self::UnreadableFileName
            | Self::InvalidProjectId
            | Self::InvalidAttachmentId
            | Self::UploadInterrupted => StatusCode::BAD_REQUEST,
            Self::ProjectNotFound => StatusCode::NOT_FOUND,
            Self::HostWriteFailed | Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    const fn code(&self) -> &'static str {
        match self {
            Self::MissingFileName => "missing_file_name",
            Self::UnreadableFileName => "unreadable_file_name",
            Self::InvalidProjectId => "invalid_project_id",
            Self::InvalidAttachmentId => "invalid_attachment_id",
            Self::ProjectNotFound => "project_not_found",
            Self::UploadInterrupted => "upload_interrupted",
            Self::HostWriteFailed => "host_write_failed",
            Self::Storage => "internal_error",
        }
    }

    const fn message(&self) -> &'static str {
        match self {
            Self::MissingFileName => "Missing file name header",
            Self::UnreadableFileName => "Invalid file name",
            Self::InvalidProjectId => "Invalid project identifier",
            Self::InvalidAttachmentId => "Invalid attachment identifier",
            Self::ProjectNotFound => "Project not found.",
            Self::UploadInterrupted => "Upload interrupted before finishing",
            Self::HostWriteFailed => "Server couldn't save the uploaded file",
            Self::Storage => "Failed to access project storage.",
        }
    }
}

impl IntoResponse for ManagerAttachmentApiError {
    fn into_response(self) -> Response {
        (
            self.status(),
            Json(ApiErrorResponse {
                code: self.code().to_owned(),
                message: self.message().to_owned(),
            }),
        )
            .into_response()
    }
}

pub async fn upload_attachment(
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    request: Request,
) -> Result<Json<ManagerAttachmentUploadResponse>, ManagerAttachmentApiError> {
    let filename =
        AttachmentFileName::sanitized_from_headers(request.headers()).map_err(|err| match err {
            AttachmentNameHeaderError::Missing => ManagerAttachmentApiError::MissingFileName,
            AttachmentNameHeaderError::Unreadable => ManagerAttachmentApiError::UnreadableFileName,
        })?;
    let project_id = ProjectId::new(project_id);
    ensure_project_exists_async(&context, &project_id).await?;

    let staged = context
        .manager_attachments
        .store(&project_id, &filename, request.into_body())
        .await
        .map_err(|err| match err {
            ManagerAttachmentStoreError::InvalidProjectId => {
                ManagerAttachmentApiError::InvalidProjectId
            }
            ManagerAttachmentStoreError::ReceiveBody { .. } => {
                warn!(%err, "manager attachment upload ended early");
                ManagerAttachmentApiError::UploadInterrupted
            }
            other => {
                error!(%other, "server could not save an uploaded manager attachment");
                ManagerAttachmentApiError::HostWriteFailed
            }
        })?;

    Ok(Json(ManagerAttachmentUploadResponse {
        id: staged.id,
        name: staged.name,
        size_bytes: staged.size_bytes,
    }))
}

pub async fn delete_attachment(
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, attachment_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, ManagerAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    context
        .manager_attachments
        .delete(&project_id, &attachment_id)
        .await
        .map_err(|err| match err {
            ManagerAttachmentDeleteError::InvalidProjectId => {
                ManagerAttachmentApiError::InvalidProjectId
            }
            ManagerAttachmentDeleteError::InvalidAttachmentId => {
                ManagerAttachmentApiError::InvalidAttachmentId
            }
            ManagerAttachmentDeleteError::Confined(cause) => {
                error!(%cause, "failed to delete manager attachment due to confinement error");
                ManagerAttachmentApiError::HostWriteFailed
            }
        })?;
    Ok(StatusCode::NO_CONTENT)
}

async fn ensure_project_exists_async(
    context: &ServerContext,
    project_id: &ProjectId,
) -> Result<(), ManagerAttachmentApiError> {
    let store = Arc::clone(&context.store);
    let pid = project_id.clone();
    let project = task::spawn_blocking(move || store.get_project(&pid))
        .await
        .map_err(|err| {
            error!(%err, "manager attachment project lookup task failed");
            ManagerAttachmentApiError::Storage
        })?
        .map_err(|err| {
            error!(%err, "failed to look up project for manager attachment");
            ManagerAttachmentApiError::Storage
        })?;
    if project.is_some() {
        Ok(())
    } else {
        Err(ManagerAttachmentApiError::ProjectNotFound)
    }
}
