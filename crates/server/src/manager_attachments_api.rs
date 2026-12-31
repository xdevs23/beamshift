// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{FromRef, Path as AxumPath, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};
use beamshift_contracts::{ApiErrorResponse, ManagerAttachmentUploadResponse};
use beamshift_core::access::Permission;
use beamshift_core::ledger::{ConversationId, ConversationKind, LedgerStore};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_store::SqliteStore;
use tokio::task;
use tracing::{error, warn};

use crate::api::ApiError;
use crate::attachment_name::{AttachmentFileName, AttachmentNameHeaderError};
use crate::attachment_serving::{
    AttachmentDownloadQuery, ServeConfinedAttachmentError, serve_confined_attachment,
};
use crate::auth::AuthenticatedSession;
use crate::manager_attachments::{
    ManagerAttachmentDeleteError, ManagerAttachmentResolveError, ManagerAttachmentStore,
    ManagerAttachmentStoreError, StagedAttachmentSurface, WORKSPACE_ATTACHMENTS_DIR,
};
use crate::manager_vm::workspace_dir_for;
use crate::routes::ServerContext;
use crate::staged_attachment_store::StagedAttachmentOwner;

#[derive(Clone)]
pub struct ManagerAttachmentServeState {
    pub store: Arc<SqliteStore>,
    pub data_dir: PathBuf,
}

impl FromRef<Arc<ServerContext>> for ManagerAttachmentServeState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            data_dir: context.data_dir.clone(),
        }
    }
}

#[derive(Clone)]
pub struct ManagerStagedAttachmentServeState {
    pub store: Arc<SqliteStore>,
    pub manager_attachments: Arc<ManagerAttachmentStore>,
}

impl FromRef<Arc<ServerContext>> for ManagerStagedAttachmentServeState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            manager_attachments: Arc::clone(&context.manager_attachments),
        }
    }
}

pub enum ManagerAttachmentApiError {
    Auth(ApiError),
    MissingFileName,
    UnreadableFileName,
    InvalidProjectId,
    InvalidAttachmentId,
    ProjectNotFound,
    ConversationNotFound,
    AttachmentNotFound,
    UploadInterrupted,
    HostWriteFailed,
    Storage,
}

impl ManagerAttachmentApiError {
    const fn status(&self) -> StatusCode {
        match self {
            Self::Auth(err) => err.status_code(),
            Self::MissingFileName
            | Self::UnreadableFileName
            | Self::InvalidProjectId
            | Self::InvalidAttachmentId
            | Self::UploadInterrupted => StatusCode::BAD_REQUEST,
            Self::ProjectNotFound | Self::ConversationNotFound | Self::AttachmentNotFound => {
                StatusCode::NOT_FOUND
            }
            Self::HostWriteFailed | Self::Storage => StatusCode::INTERNAL_SERVER_ERROR,
        }
    }

    const fn code(&self) -> &'static str {
        match self {
            Self::Auth(err) => err.error_code(),
            Self::MissingFileName => "missing_file_name",
            Self::UnreadableFileName => "unreadable_file_name",
            Self::InvalidProjectId => "invalid_project_id",
            Self::InvalidAttachmentId => "invalid_attachment_id",
            Self::ProjectNotFound => "project_not_found",
            Self::ConversationNotFound => "conversation_not_found",
            Self::AttachmentNotFound => "attachment_not_found",
            Self::UploadInterrupted => "upload_interrupted",
            Self::HostWriteFailed => "host_write_failed",
            Self::Storage => "internal_error",
        }
    }

    fn message(&self) -> &str {
        match self {
            Self::Auth(err) => err.message(),
            Self::MissingFileName => "Missing file name header",
            Self::UnreadableFileName => "Invalid file name",
            Self::InvalidProjectId => "Invalid project identifier",
            Self::InvalidAttachmentId => "Invalid attachment identifier",
            Self::ProjectNotFound => "Project not found.",
            Self::ConversationNotFound => "Conversation not found.",
            Self::AttachmentNotFound => "Attachment not found.",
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
            Json(ApiErrorResponse::new(self.code(), self.message())),
        )
            .into_response()
    }
}

pub async fn upload_manager_attachment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    request: Request,
) -> Result<Json<ManagerAttachmentUploadResponse>, ManagerAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &project_id)
        .map_err(ManagerAttachmentApiError::Auth)?;
    upload_attachment_inner(
        &context,
        StagedAttachmentSurface::Manager,
        Some(project_id),
        request,
    )
    .await
}

pub async fn upload_session_attachment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    request: Request,
) -> Result<Json<ManagerAttachmentUploadResponse>, ManagerAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &project_id)
        .map_err(ManagerAttachmentApiError::Auth)?;
    upload_attachment_inner(
        &context,
        StagedAttachmentSurface::Sessions,
        Some(project_id),
        request,
    )
    .await
}

pub async fn upload_scratch_attachment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    request: Request,
) -> Result<Json<ManagerAttachmentUploadResponse>, ManagerAttachmentApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerAttachmentApiError::Auth)?;
    upload_attachment_inner(&context, StagedAttachmentSurface::Scratch, None, request).await
}

async fn upload_attachment_inner(
    context: &ServerContext,
    surface: StagedAttachmentSurface,
    project_id: Option<ProjectId>,
    request: Request,
) -> Result<Json<ManagerAttachmentUploadResponse>, ManagerAttachmentApiError> {
    let filename =
        AttachmentFileName::sanitized_from_headers(request.headers()).map_err(|err| match err {
            AttachmentNameHeaderError::Missing => ManagerAttachmentApiError::MissingFileName,
            AttachmentNameHeaderError::Unreadable => ManagerAttachmentApiError::UnreadableFileName,
        })?;
    if let Some(pid) = project_id.as_ref() {
        ensure_project_exists_in_store(&context.store, pid).await?;
    }

    let owner = StagedAttachmentOwner::from_project_id(project_id.as_ref());
    let staged = context
        .manager_attachments
        .store_for_owner(surface, owner, &filename, request.into_body())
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

pub async fn serve_manager_staged_attachment(
    session: AuthenticatedSession,
    State(state): State<ManagerStagedAttachmentServeState>,
    AxumPath((project_id, attachment_id)): AxumPath<(String, String)>,
    Query(query): Query<AttachmentDownloadQuery>,
) -> Result<Response, ManagerAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerRead, &project_id)
        .map_err(ManagerAttachmentApiError::Auth)?;
    serve_staged_attachment_inner(
        &state,
        StagedAttachmentSurface::Manager,
        Some(project_id),
        attachment_id,
        query,
    )
    .await
}

pub async fn serve_session_staged_attachment(
    session: AuthenticatedSession,
    State(state): State<ManagerStagedAttachmentServeState>,
    AxumPath((project_id, attachment_id)): AxumPath<(String, String)>,
    Query(query): Query<AttachmentDownloadQuery>,
) -> Result<Response, ManagerAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmRead, &project_id)
        .map_err(ManagerAttachmentApiError::Auth)?;
    serve_staged_attachment_inner(
        &state,
        StagedAttachmentSurface::Sessions,
        Some(project_id),
        attachment_id,
        query,
    )
    .await
}

pub async fn serve_scratch_staged_attachment(
    session: AuthenticatedSession,
    State(state): State<ManagerStagedAttachmentServeState>,
    AxumPath(attachment_id): AxumPath<String>,
    Query(query): Query<AttachmentDownloadQuery>,
) -> Result<Response, ManagerAttachmentApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerAttachmentApiError::Auth)?;
    serve_staged_attachment_inner(
        &state,
        StagedAttachmentSurface::Scratch,
        None,
        attachment_id,
        query,
    )
    .await
}

async fn serve_staged_attachment_inner(
    state: &ManagerStagedAttachmentServeState,
    surface: StagedAttachmentSurface,
    project_id: Option<ProjectId>,
    attachment_id: String,
    query: AttachmentDownloadQuery,
) -> Result<Response, ManagerAttachmentApiError> {
    if let Some(pid) = project_id.as_ref() {
        ensure_project_exists_in_store(&state.store, pid).await?;
    }

    let manager_attachments = Arc::clone(&state.manager_attachments);
    let pid_for_open = project_id.clone();
    let aid_for_open = attachment_id.clone();
    let opened = task::spawn_blocking(move || {
        let owner = StagedAttachmentOwner::from_project_id(pid_for_open.as_ref());
        manager_attachments.open_pending_for_owner(surface, owner, &aid_for_open)
    })
    .await
    .map_err(|err| {
        error!(%err, "staged manager attachment open task failed");
        ManagerAttachmentApiError::Storage
    })?
    .map_err(|err| match err {
        ManagerAttachmentResolveError::InvalidProjectId
        | ManagerAttachmentResolveError::InvalidAttachmentId { .. }
        | ManagerAttachmentResolveError::DuplicateAttachmentId { .. }
        | ManagerAttachmentResolveError::AttachmentNotFound { .. } => {
            ManagerAttachmentApiError::AttachmentNotFound
        }
        ManagerAttachmentResolveError::UnexpectedDirectoryState { .. } => {
            warn!(
                %err,
                project_id = project_id.as_ref().map(ProjectId::as_str),
                attachment_id = attachment_id.as_str(),
                "unexpected staged attachment directory state"
            );
            ManagerAttachmentApiError::AttachmentNotFound
        }
        ManagerAttachmentResolveError::Confined { source, .. } => match source {
            ConfinedPathError::NotFound => ManagerAttachmentApiError::AttachmentNotFound,
            ConfinedPathError::OutsideRoot
            | ConfinedPathError::NotDirectory(_)
            | ConfinedPathError::NotRegular
            | ConfinedPathError::Symlink => {
                warn!(
                    %source,
                    project_id = project_id.as_ref().map(ProjectId::as_str),
                    attachment_id = attachment_id.as_str(),
                    "confined staged attachment directory rejected"
                );
                ManagerAttachmentApiError::AttachmentNotFound
            }
            ConfinedPathError::PermissionDenied(io_err) | ConfinedPathError::Io(io_err) => {
                error!(
                    %io_err,
                    project_id = project_id.as_ref().map(ProjectId::as_str),
                    attachment_id = attachment_id.as_str(),
                    "failed to open staged attachment directory"
                );
                ManagerAttachmentApiError::Storage
            }
        },
        ManagerAttachmentResolveError::Io { source, .. } => {
            error!(
                %source,
                project_id = project_id.as_ref().map(ProjectId::as_str),
                attachment_id = attachment_id.as_str(),
                "failed to inspect staged attachment directory"
            );
            ManagerAttachmentApiError::Storage
        }
    })?;

    let force_download = query.force_download();
    serve_confined_attachment(opened.upload_dir, opened.file_name, None, force_download)
        .await
        .map_err(|err| match err {
            ServeConfinedAttachmentError::InvalidName => {
                ManagerAttachmentApiError::UnreadableFileName
            }
            ServeConfinedAttachmentError::NotFound => ManagerAttachmentApiError::AttachmentNotFound,
            ServeConfinedAttachmentError::Io(io_err) => {
                error!(
                    %io_err,
                    project_id = project_id.as_ref().map(ProjectId::as_str),
                    attachment_id = attachment_id.as_str(),
                    "failed to read staged attachment"
                );
                ManagerAttachmentApiError::Storage
            }
        })
}

pub async fn delete_manager_attachment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, attachment_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, ManagerAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &project_id)
        .map_err(ManagerAttachmentApiError::Auth)?;
    delete_attachment_inner(
        &context,
        StagedAttachmentSurface::Manager,
        StagedAttachmentOwner::Project(&project_id),
        &attachment_id,
    )
    .await
}

pub async fn delete_session_attachment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, attachment_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, ManagerAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmUse, &project_id)
        .map_err(ManagerAttachmentApiError::Auth)?;
    delete_attachment_inner(
        &context,
        StagedAttachmentSurface::Sessions,
        StagedAttachmentOwner::Project(&project_id),
        &attachment_id,
    )
    .await
}

pub async fn delete_scratch_attachment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(attachment_id): AxumPath<String>,
) -> Result<StatusCode, ManagerAttachmentApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerAttachmentApiError::Auth)?;
    delete_attachment_inner(
        &context,
        StagedAttachmentSurface::Scratch,
        StagedAttachmentOwner::Scratch,
        &attachment_id,
    )
    .await
}

async fn delete_attachment_inner(
    context: &ServerContext,
    surface: StagedAttachmentSurface,
    owner: StagedAttachmentOwner<'_>,
    attachment_id: &str,
) -> Result<StatusCode, ManagerAttachmentApiError> {
    context
        .manager_attachments
        .delete_for_owner(surface, owner, attachment_id)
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

pub async fn serve_conversation_attachment(
    session: AuthenticatedSession,
    State(state): State<ManagerAttachmentServeState>,
    AxumPath((project_id, raw_conv_id, name)): AxumPath<(String, i64, String)>,
    Query(query): Query<AttachmentDownloadQuery>,
) -> Result<Response, ManagerAttachmentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectManagerRead, &pid)
        .map_err(ManagerAttachmentApiError::Auth)?;
    serve_conversation_attachment_for_kind(
        state,
        Some(pid),
        raw_conv_id,
        name,
        query,
        ConversationKind::Manager,
    )
    .await
}

pub async fn serve_session_conversation_attachment(
    session: AuthenticatedSession,
    State(state): State<ManagerAttachmentServeState>,
    AxumPath((project_id, raw_conv_id, name)): AxumPath<(String, i64, String)>,
    Query(query): Query<AttachmentDownloadQuery>,
) -> Result<Response, ManagerAttachmentApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectVmRead, &pid)
        .map_err(ManagerAttachmentApiError::Auth)?;
    serve_conversation_attachment_for_kind(
        state,
        Some(pid),
        raw_conv_id,
        name,
        query,
        ConversationKind::Coding,
    )
    .await
}

pub async fn serve_scratch_conversation_attachment(
    session: AuthenticatedSession,
    State(state): State<ManagerAttachmentServeState>,
    AxumPath((raw_conv_id, name)): AxumPath<(i64, String)>,
    Query(query): Query<AttachmentDownloadQuery>,
) -> Result<Response, ManagerAttachmentApiError> {
    session
        .require_untargeted(Permission::HostScratchUse)
        .map_err(ManagerAttachmentApiError::Auth)?;
    serve_conversation_attachment_for_kind(
        state,
        None,
        raw_conv_id,
        name,
        query,
        ConversationKind::Scratch,
    )
    .await
}

async fn serve_conversation_attachment_for_kind(
    state: ManagerAttachmentServeState,
    project_id: Option<ProjectId>,
    raw_conv_id: i64,
    name: String,
    query: AttachmentDownloadQuery,
    expected_kind: ConversationKind,
) -> Result<Response, ManagerAttachmentApiError> {
    let conv_id = ConversationId::new(raw_conv_id);
    let display_name = resolve_conversation_attachment_display_name(
        &state.store,
        project_id.as_ref(),
        conv_id,
        expected_kind,
        &name,
    )
    .await?;

    let workspace_dir = workspace_dir_for(&state.data_dir, conv_id);
    let attachments_dir = task::spawn_blocking(move || {
        let workspace = ConfinedDir::open_nofollow(&workspace_dir)?;
        workspace.open_subdir_nofollow(OsStr::new(WORKSPACE_ATTACHMENTS_DIR))
    })
    .await
    .map_err(|err| {
        error!(%err, "conversation attachment directory open task failed");
        ManagerAttachmentApiError::Storage
    })?
    .map_err(|err| match err {
        ConfinedPathError::NotFound => ManagerAttachmentApiError::AttachmentNotFound,
        ConfinedPathError::OutsideRoot
        | ConfinedPathError::NotDirectory(_)
        | ConfinedPathError::NotRegular
        | ConfinedPathError::Symlink => {
            warn!(
                %err,
                conversation_id = conv_id.as_i64(),
                "confined conversation attachment directory rejected"
            );
            ManagerAttachmentApiError::AttachmentNotFound
        }
        ConfinedPathError::PermissionDenied(io_err) | ConfinedPathError::Io(io_err) => {
            error!(
                %io_err,
                conversation_id = conv_id.as_i64(),
                "failed to open conversation attachment directory"
            );
            ManagerAttachmentApiError::Storage
        }
    })?;

    let force_download = query.force_download();
    serve_confined_attachment(attachments_dir, name, Some(display_name), force_download)
        .await
        .map_err(|err| match err {
            ServeConfinedAttachmentError::InvalidName => {
                ManagerAttachmentApiError::UnreadableFileName
            }
            ServeConfinedAttachmentError::NotFound => ManagerAttachmentApiError::AttachmentNotFound,
            ServeConfinedAttachmentError::Io(io_err) => {
                error!(%io_err, conversation_id = conv_id.as_i64(), "failed to read conversation attachment");
                ManagerAttachmentApiError::Storage
            }
        })
}

async fn resolve_conversation_attachment_display_name(
    store: &Arc<SqliteStore>,
    project_id: Option<&ProjectId>,
    conv_id: ConversationId,
    expected_kind: ConversationKind,
    storage_name: &str,
) -> Result<String, ManagerAttachmentApiError> {
    let store = Arc::clone(store);
    let pid = project_id.cloned();
    let target_name = storage_name.to_owned();
    task::spawn_blocking(move || {
        let Some(conversation) = store
            .get_conversation(conv_id)
            .map_err(|err| {
                error!(%err, "failed to look up conversation for attachment serving");
                ManagerAttachmentApiError::Storage
            })?
            .filter(|conv| conv.project_id == pid && conv.kind == expected_kind)
        else {
            return Err(ManagerAttachmentApiError::ConversationNotFound);
        };
        store
            .find_conversation_attachment_display_name(conversation.id, &target_name)
            .map_err(|err| {
                error!(%err, "failed to look up conversation attachment metadata");
                ManagerAttachmentApiError::Storage
            })?
            .ok_or(ManagerAttachmentApiError::AttachmentNotFound)
    })
    .await
    .map_err(|err| {
        error!(%err, "conversation lookup task failed for attachment serving");
        ManagerAttachmentApiError::Storage
    })?
}

async fn ensure_project_exists_in_store(
    store: &Arc<SqliteStore>,
    project_id: &ProjectId,
) -> Result<(), ManagerAttachmentApiError> {
    let store = Arc::clone(store);
    let pid = project_id.clone();
    let project = task::spawn_blocking(move || store.get_explicit_project(&pid))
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

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;
    use std::sync::Arc;

    use axum::body::{Body, to_bytes};
    use axum::extract::{Path as AxumPath, Query, State};
    use axum::http::StatusCode;
    use axum::http::header::{
        CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_SECURITY_POLICY, CONTENT_TYPE,
        X_CONTENT_TYPE_OPTIONS,
    };
    use axum::response::{IntoResponse, Response};
    use beamshift_core::attachment::StoredAttachment;
    use beamshift_core::ledger::{BlockPayload, BlockRef, LedgerStore, NewBlock, Role};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use crate::attachment_name::AttachmentFileName;
    use crate::attachment_serving::AttachmentDownloadQuery;
    use crate::manager_attachments::{
        ManagerAttachmentStore, StagedAttachmentSurface, WORKSPACE_ATTACHMENTS_DIR,
    };
    use crate::manager_vm::workspace_dir_for;

    use super::{
        ManagerAttachmentServeState, ManagerStagedAttachmentServeState,
        serve_conversation_attachment, serve_manager_staged_attachment,
    };

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "beamshift-manager-att-api-{label}-{}",
                Uuid::new_v4()
            ));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    async fn call_serve(
        state: ManagerAttachmentServeState,
        project_id: &ProjectId,
        conv_id: i64,
        name: &str,
        download: Option<&str>,
    ) -> Response {
        let session = match crate::auth_test_support::owner_session(&state.store) {
            Ok(session) => session,
            Err(err) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
            }
        };
        serve_conversation_attachment(
            session,
            State(state),
            AxumPath((project_id.as_str().to_owned(), conv_id, name.to_owned())),
            Query(AttachmentDownloadQuery {
                download: download.map(str::to_owned),
            }),
        )
        .await
        .into_response()
    }

    struct ServeTestFixture {
        _temp: TempDirGuard,
        state: ManagerAttachmentServeState,
        project_a: ProjectId,
        project_b: ProjectId,
        conv_id: i64,
    }

    fn seed_serve_fixture() -> Result<ServeTestFixture, std::io::Error> {
        let temp = TempDirGuard::new("serve")?;
        let store = Arc::new(SqliteStore::open(&temp.path).map_err(std::io::Error::other)?);
        let project_a = ProjectId::new(Uuid::new_v4().to_string());
        let project_b = ProjectId::new(Uuid::new_v4().to_string());
        for (pid, name) in [(&project_a, "Alpha"), (&project_b, "Beta")] {
            drop(
                store
                    .create_project(&NewProject {
                        id: pid.clone(),
                        name: name.to_owned(),
                        root_path: temp.path.join(name).to_string_lossy().into_owned(),
                        source_kind: ProjectSourceKind::Local,
                        remote_url: None,
                    })
                    .map_err(std::io::Error::other)?,
            );
        }

        let (conv, ids) = store
            .create_conversation_with_blocks(
                &project_a,
                &[
                    NewBlock::visible(BlockPayload::Attachment {
                        role: Role::User,
                        attachment: StoredAttachment {
                            storage_name: String::from("shot-1111.png"),
                            display_name: String::from("screen.png"),
                            media_type: String::from("image/png"),
                            size_bytes: 15,
                        },
                        queued_from: None,
                    }),
                    NewBlock::visible(BlockPayload::Attachment {
                        role: Role::User,
                        attachment: StoredAttachment {
                            storage_name: String::from("icon.svg"),
                            display_name: String::from("icon.svg"),
                            media_type: String::from("application/octet-stream"),
                            size_bytes: 27,
                        },
                        queued_from: None,
                    }),
                    NewBlock::hidden(BlockPayload::QueuedUserMessage {
                        content: String::from("queued"),
                        attachments: vec![StoredAttachment {
                            storage_name: String::from("removed.png"),
                            display_name: String::from("removed.png"),
                            media_type: String::from("image/png"),
                            size_bytes: 15,
                        }],
                    }),
                ],
            )
            .map_err(std::io::Error::other)?;
        drop(
            store
                .append_blocks(
                    conv.id,
                    &[NewBlock::hidden(BlockPayload::QueuedRemoved {
                        queued_block_id: BlockRef::Stored(ids[2]),
                    })],
                )
                .map_err(std::io::Error::other)?,
        );

        let att_dir = workspace_dir_for(&temp.path, conv.id).join(WORKSPACE_ATTACHMENTS_DIR);
        fs::create_dir_all(&att_dir)?;
        fs::write(att_dir.join("shot-1111.png"), b"\x89PNG\r\n\x1a\npayload")?;
        fs::write(
            att_dir.join("icon.svg"),
            b"\x3csvg onload=alert(1)\x3e\x3c/svg\x3e",
        )?;
        fs::write(att_dir.join("removed.png"), b"\x89PNG\r\n\x1a\npayload")?;
        fs::write(att_dir.join("secret.txt"), b"unreferenced")?;

        let state = ManagerAttachmentServeState {
            store,
            data_dir: temp.path.clone(),
        };
        Ok(ServeTestFixture {
            _temp: temp,
            state,
            project_a,
            project_b,
            conv_id: conv.id.as_i64(),
        })
    }

    #[tokio::test]
    async fn serve_conversation_attachment_enforces_ownership_ledger_refs_and_safe_headers()
    -> Result<(), std::io::Error> {
        let fx = seed_serve_fixture()?;

        assert_eq!(
            call_serve(
                fx.state.clone(),
                &fx.project_b,
                fx.conv_id,
                "shot-1111.png",
                None
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call_serve(
                fx.state.clone(),
                &fx.project_a,
                fx.conv_id + 99,
                "shot-1111.png",
                None
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call_serve(
                fx.state.clone(),
                &fx.project_a,
                fx.conv_id,
                "secret.txt",
                None
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call_serve(
                fx.state.clone(),
                &fx.project_a,
                fx.conv_id,
                "removed.png",
                None
            )
            .await
            .status(),
            StatusCode::NOT_FOUND
        );

        let inline_png = call_serve(
            fx.state.clone(),
            &fx.project_a,
            fx.conv_id,
            "shot-1111.png",
            None,
        )
        .await;
        assert_eq!(inline_png.status(), StatusCode::OK);
        assert_eq!(inline_png.headers()[CONTENT_TYPE], "image/png");
        assert_eq!(inline_png.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            inline_png.headers()[CONTENT_SECURITY_POLICY],
            "default-src 'none'; sandbox"
        );
        assert_eq!(inline_png.headers()[CACHE_CONTROL], "private, no-store");
        let inline_disp = inline_png.headers()[CONTENT_DISPOSITION]
            .to_str()
            .map_err(std::io::Error::other)?;
        assert!(inline_disp.starts_with("inline; "));
        assert!(inline_disp.contains("screen.png"));
        let inline_body = to_bytes(inline_png.into_body(), 1024)
            .await
            .map_err(std::io::Error::other)?;
        assert_eq!(&inline_body[..], b"\x89PNG\r\n\x1a\npayload");

        let svg_resp = call_serve(fx.state, &fx.project_a, fx.conv_id, "icon.svg", None).await;
        assert_eq!(svg_resp.status(), StatusCode::OK);
        assert_eq!(svg_resp.headers()[CONTENT_TYPE], "application/octet-stream");
        assert!(
            svg_resp.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("attachment; ")
        );
        Ok(())
    }

    async fn call_serve_staged(
        state: ManagerStagedAttachmentServeState,
        project_id: &ProjectId,
        attachment_id: &str,
        download: Option<&str>,
    ) -> Response {
        let session = match crate::auth_test_support::owner_session(&state.store) {
            Ok(session) => session,
            Err(err) => {
                return (StatusCode::INTERNAL_SERVER_ERROR, err.to_string()).into_response();
            }
        };
        serve_manager_staged_attachment(
            session,
            State(state),
            AxumPath((project_id.as_str().to_owned(), attachment_id.to_owned())),
            Query(AttachmentDownloadQuery {
                download: download.map(str::to_owned),
            }),
        )
        .await
        .into_response()
    }

    #[tokio::test]
    async fn serve_staged_attachment_serves_inline_images_and_returns_404_when_deleted_or_invalid()
    -> Result<(), std::io::Error> {
        let fx = seed_serve_fixture()?;
        let manager_attachments = Arc::new(
            ManagerAttachmentStore::open_under_data_dir(&fx.state.data_dir)
                .map_err(std::io::Error::other)?,
        );
        let state = ManagerStagedAttachmentServeState {
            store: Arc::clone(&fx.state.store),
            manager_attachments: Arc::clone(&manager_attachments),
        };

        let png = manager_attachments
            .store_for_owner(
                StagedAttachmentSurface::Manager,
                crate::staged_attachment_store::StagedAttachmentOwner::Project(&fx.project_a),
                &AttachmentFileName::sanitized_from_client_name("preview.png"),
                Body::from(b"\x89PNG\r\n\x1a\nstaged-png".to_vec()),
            )
            .await
            .map_err(std::io::Error::other)?;
        let svg = manager_attachments
            .store_for_owner(
                StagedAttachmentSurface::Manager,
                crate::staged_attachment_store::StagedAttachmentOwner::Project(&fx.project_a),
                &AttachmentFileName::sanitized_from_client_name("diagram.svg"),
                Body::from(b"\x3csvg onload=alert(1)\x3e\x3c/svg\x3e".to_vec()),
            )
            .await
            .map_err(std::io::Error::other)?;

        let png_resp = call_serve_staged(state.clone(), &fx.project_a, &png.id, None).await;
        assert_eq!(png_resp.status(), StatusCode::OK);
        assert_eq!(png_resp.headers()[CONTENT_TYPE], "image/png");
        assert_eq!(png_resp.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            png_resp.headers()[CONTENT_SECURITY_POLICY],
            "default-src 'none'; sandbox"
        );
        assert_eq!(png_resp.headers()[CACHE_CONTROL], "private, no-store");
        let inline_disp = png_resp.headers()[CONTENT_DISPOSITION]
            .to_str()
            .map_err(std::io::Error::other)?;
        assert!(inline_disp.starts_with("inline; "));
        assert!(inline_disp.contains("preview.png"));
        let png_body = to_bytes(png_resp.into_body(), 1024)
            .await
            .map_err(std::io::Error::other)?;
        assert_eq!(&png_body[..], b"\x89PNG\r\n\x1a\nstaged-png");

        let dl_resp = call_serve_staged(state.clone(), &fx.project_a, &png.id, Some("1")).await;
        assert_eq!(dl_resp.status(), StatusCode::OK);
        assert!(
            dl_resp.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("attachment; ")
        );

        let svg_resp = call_serve_staged(state.clone(), &fx.project_a, &svg.id, None).await;
        assert_eq!(svg_resp.status(), StatusCode::OK);
        assert_eq!(svg_resp.headers()[CONTENT_TYPE], "application/octet-stream");
        assert!(
            svg_resp.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("attachment; ")
        );

        assert_eq!(
            call_serve_staged(state.clone(), &fx.project_b, &png.id, None)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        for invalid in ["not-a-uuid", "../escape", &Uuid::new_v4().to_string()] {
            assert_eq!(
                call_serve_staged(state.clone(), &fx.project_a, invalid, None)
                    .await
                    .status(),
                StatusCode::NOT_FOUND
            );
        }

        manager_attachments
            .delete_for_owner(
                StagedAttachmentSurface::Manager,
                crate::staged_attachment_store::StagedAttachmentOwner::Project(&fx.project_a),
                &png.id,
            )
            .await
            .map_err(std::io::Error::other)?;
        assert_eq!(
            call_serve_staged(state, &fx.project_a, &png.id, None)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        Ok(())
    }

    #[tokio::test]
    async fn serve_conversation_attachment_honors_download_query_flags()
    -> Result<(), std::io::Error> {
        let fx = seed_serve_fixture()?;
        for flag in ["1", "true"] {
            let dl_png = call_serve(
                fx.state.clone(),
                &fx.project_a,
                fx.conv_id,
                "shot-1111.png",
                Some(flag),
            )
            .await;
            assert_eq!(dl_png.status(), StatusCode::OK);
            assert!(
                dl_png.headers()[CONTENT_DISPOSITION]
                    .to_str()
                    .map_err(std::io::Error::other)?
                    .starts_with("attachment; ")
            );
        }
        Ok(())
    }
}
