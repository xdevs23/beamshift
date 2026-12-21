// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{FromRef, Path as AxumPath, Query, Request, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_confined_fs::ConfinedPathError;
use beamshift_contracts::{ApiErrorResponse, BoardAttachmentUploadResponse};
use beamshift_core::access::Permission;
use beamshift_core::board::BoardStore;
use beamshift_core::board_comment::CommentAttachmentId;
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
use crate::board_attachments::{
    BoardAttachmentDeleteError, BoardAttachmentStore, BoardAttachmentStoreError,
    open_project_attachments_dir_under,
};
use crate::routes::ServerContext;
use crate::staged_attachment_store::PendingDeleteOutcome;

#[derive(Clone)]
pub struct BoardAttachmentServeState {
    pub store: Arc<SqliteStore>,
    pub data_dir: PathBuf,
}

impl FromRef<Arc<ServerContext>> for BoardAttachmentServeState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            data_dir: context.data_dir.clone(),
        }
    }
}

pub enum BoardAttachmentApiError {
    Auth(ApiError),
    MissingFileName,
    UnreadableFileName,
    InvalidProjectId,
    InvalidAttachmentId,
    ProjectNotFound,
    AttachmentNotFound,
    AttachmentCommitted,
    UploadInterrupted,
    HostWriteFailed,
    Storage,
}

impl BoardAttachmentApiError {
    const fn status(&self) -> StatusCode {
        match self {
            Self::Auth(err) => err.status_code(),
            Self::MissingFileName
            | Self::UnreadableFileName
            | Self::InvalidProjectId
            | Self::InvalidAttachmentId
            | Self::UploadInterrupted => StatusCode::BAD_REQUEST,
            Self::ProjectNotFound | Self::AttachmentNotFound => StatusCode::NOT_FOUND,
            Self::AttachmentCommitted => StatusCode::CONFLICT,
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
            Self::AttachmentNotFound => "attachment_not_found",
            Self::AttachmentCommitted => "attachment_already_committed",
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
            Self::AttachmentNotFound => "Attachment not found.",
            Self::AttachmentCommitted => {
                "Committed comment attachments cannot be deleted directly; delete the comment instead."
            }
            Self::UploadInterrupted => "Upload interrupted before finishing",
            Self::HostWriteFailed => "Server couldn't save the uploaded file",
            Self::Storage => "Failed to access project storage.",
        }
    }
}

impl IntoResponse for BoardAttachmentApiError {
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
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath(project_id): AxumPath<String>,
    request: Request,
) -> Result<Json<BoardAttachmentUploadResponse>, BoardAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectBoardWrite, &project_id)
        .map_err(BoardAttachmentApiError::Auth)?;
    let filename =
        AttachmentFileName::sanitized_from_headers(request.headers()).map_err(|err| match err {
            AttachmentNameHeaderError::Missing => BoardAttachmentApiError::MissingFileName,
            AttachmentNameHeaderError::Unreadable => BoardAttachmentApiError::UnreadableFileName,
        })?;
    ensure_project_exists_async(&context, &project_id).await?;

    let staged = context
        .board_attachments
        .store(&project_id, &filename, request.into_body())
        .await
        .map_err(|err| match err {
            BoardAttachmentStoreError::InvalidProjectId => {
                BoardAttachmentApiError::InvalidProjectId
            }
            BoardAttachmentStoreError::ReceiveBody { .. } => {
                warn!(%err, "board attachment upload ended early");
                BoardAttachmentApiError::UploadInterrupted
            }
            other => {
                error!(%other, "server could not save an uploaded board attachment");
                BoardAttachmentApiError::HostWriteFailed
            }
        })?;

    Ok(Json(BoardAttachmentUploadResponse {
        id: staged.id,
        name: staged.name,
        size_bytes: staged.size_bytes,
    }))
}

pub async fn delete_attachment(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    AxumPath((project_id, attachment_id)): AxumPath<(String, String)>,
) -> Result<StatusCode, BoardAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectBoardWrite, &project_id)
        .map_err(BoardAttachmentApiError::Auth)?;
    delete_pending_attachment_inner(
        &context.store,
        &context.board_attachments,
        &project_id,
        &attachment_id,
    )
    .await
}

async fn delete_pending_attachment_inner(
    store: &Arc<SqliteStore>,
    board_attachments: &BoardAttachmentStore,
    project_id: &ProjectId,
    attachment_id: &str,
) -> Result<StatusCode, BoardAttachmentApiError> {
    let outcome = board_attachments
        .delete_pending(project_id, attachment_id)
        .await
        .map_err(|err| match err {
            BoardAttachmentDeleteError::InvalidProjectId => {
                BoardAttachmentApiError::InvalidProjectId
            }
            BoardAttachmentDeleteError::InvalidAttachmentId => {
                BoardAttachmentApiError::InvalidAttachmentId
            }
            BoardAttachmentDeleteError::Confined(cause) => {
                error!(%cause, "failed to delete board attachment due to confinement error");
                BoardAttachmentApiError::HostWriteFailed
            }
        })?;
    match outcome {
        PendingDeleteOutcome::Deleted
        | PendingDeleteOutcome::DeferredToClaim
        | PendingDeleteOutcome::AlreadyDeleting => Ok(StatusCode::NO_CONTENT),
        PendingDeleteOutcome::NotFound => {
            let committed = lookup_comment_attachment(
                store,
                project_id,
                &CommentAttachmentId::new(attachment_id),
            )
            .await?;
            if committed.is_some() {
                Err(BoardAttachmentApiError::AttachmentCommitted)
            } else {
                Err(BoardAttachmentApiError::AttachmentNotFound)
            }
        }
    }
}

pub async fn serve_attachment(
    session: AuthenticatedSession,
    State(state): State<BoardAttachmentServeState>,
    AxumPath((project_id, raw_attachment_id)): AxumPath<(String, String)>,
    Query(query): Query<AttachmentDownloadQuery>,
) -> Result<Response, BoardAttachmentApiError> {
    let project_id = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectBoardRead, &project_id)
        .map_err(BoardAttachmentApiError::Auth)?;
    serve_attachment_inner(&state, project_id, raw_attachment_id, query).await
}

async fn serve_attachment_inner(
    state: &BoardAttachmentServeState,
    project_id: ProjectId,
    raw_attachment_id: String,
    query: AttachmentDownloadQuery,
) -> Result<Response, BoardAttachmentApiError> {
    let attachment_id = CommentAttachmentId::new(raw_attachment_id);
    let record = resolve_comment_attachment(&state.store, &project_id, &attachment_id).await?;

    let data_dir = state.data_dir.clone();
    let pid_for_dir = project_id.clone();
    let attachments_dir =
        task::spawn_blocking(move || open_project_attachments_dir_under(&data_dir, &pid_for_dir))
            .await
            .map_err(|err| {
                error!(%err, "board attachment directory open task failed");
                BoardAttachmentApiError::Storage
            })?
            .map_err(|err| match err {
                ConfinedPathError::NotFound => BoardAttachmentApiError::AttachmentNotFound,
                ConfinedPathError::OutsideRoot
                | ConfinedPathError::NotDirectory(_)
                | ConfinedPathError::NotRegular
                | ConfinedPathError::Symlink => {
                    warn!(
                        %err,
                        project_id = project_id.as_str(),
                        "confined board attachment directory rejected"
                    );
                    BoardAttachmentApiError::AttachmentNotFound
                }
                ConfinedPathError::PermissionDenied(io_err) | ConfinedPathError::Io(io_err) => {
                    error!(
                        %io_err,
                        project_id = project_id.as_str(),
                        "failed to open board attachment directory"
                    );
                    BoardAttachmentApiError::Storage
                }
            })?;

    let force_download = query.force_download();
    serve_confined_attachment(
        attachments_dir,
        record.attachment.storage_name,
        Some(record.attachment.display_name),
        force_download,
    )
    .await
    .map_err(|err| match err {
        ServeConfinedAttachmentError::InvalidName => BoardAttachmentApiError::UnreadableFileName,
        ServeConfinedAttachmentError::NotFound => BoardAttachmentApiError::AttachmentNotFound,
        ServeConfinedAttachmentError::Io(io_err) => {
            error!(
                %io_err,
                project_id = project_id.as_str(),
                "failed to read board attachment"
            );
            BoardAttachmentApiError::Storage
        }
    })
}

async fn lookup_comment_attachment(
    store: &Arc<SqliteStore>,
    project_id: &ProjectId,
    attachment_id: &CommentAttachmentId,
) -> Result<Option<beamshift_core::board_comment::CommentAttachmentRecord>, BoardAttachmentApiError>
{
    let store = Arc::clone(store);
    let pid = project_id.clone();
    let aid = attachment_id.clone();
    task::spawn_blocking(move || {
        store.find_comment_attachment(&pid, &aid).map_err(|err| {
            error!(%err, "failed to look up board comment attachment metadata");
            BoardAttachmentApiError::Storage
        })
    })
    .await
    .map_err(|err| {
        error!(%err, "board comment attachment lookup task failed");
        BoardAttachmentApiError::Storage
    })?
}

async fn resolve_comment_attachment(
    store: &Arc<SqliteStore>,
    project_id: &ProjectId,
    attachment_id: &CommentAttachmentId,
) -> Result<beamshift_core::board_comment::CommentAttachmentRecord, BoardAttachmentApiError> {
    lookup_comment_attachment(store, project_id, attachment_id)
        .await?
        .ok_or(BoardAttachmentApiError::AttachmentNotFound)
}

async fn ensure_project_exists_async(
    context: &ServerContext,
    project_id: &ProjectId,
) -> Result<(), BoardAttachmentApiError> {
    let store = Arc::clone(&context.store);
    let pid = project_id.clone();
    let project = task::spawn_blocking(move || store.get_project(&pid))
        .await
        .map_err(|err| {
            error!(%err, "board attachment project lookup task failed");
            BoardAttachmentApiError::Storage
        })?
        .map_err(|err| {
            error!(%err, "failed to look up project for board attachment");
            BoardAttachmentApiError::Storage
        })?;
    if project.is_some() {
        Ok(())
    } else {
        Err(BoardAttachmentApiError::ProjectNotFound)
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
    use beamshift_core::board::{BoardAuthor, BoardStore, NewTask, TaskStatus, TaskTrack};
    use beamshift_core::board_comment::{CommentAttachmentId, NewTaskComment};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use crate::attachment_name::AttachmentFileName;
    use crate::attachment_serving::AttachmentDownloadQuery;
    use crate::board_attachments::BoardAttachmentStore;

    use super::{BoardAttachmentServeState, delete_pending_attachment_inner, serve_attachment};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "beamshift-board-att-api-{label}-{}",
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
        state: BoardAttachmentServeState,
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
        serve_attachment(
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

    struct ServeFixture {
        _temp: TempDirGuard,
        state: BoardAttachmentServeState,
        project_a: ProjectId,
        project_b: ProjectId,
        png_id: String,
        avif_id: String,
        svg_id: String,
    }

    fn seed_serve_fixture() -> Result<ServeFixture, std::io::Error> {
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

        let task = store
            .create_task(
                &NewTask {
                    project_id: project_a.clone(),
                    parent_task_id: None,
                    milestone_id: None,
                    title: String::from("Task"),
                    description: String::new(),
                    status: Some(TaskStatus::Ready),
                    track: Some(TaskTrack::Manual),
                    task_type: None,
                },
                None,
            )
            .map_err(std::io::Error::other)?;

        let png_id = Uuid::new_v4().to_string();
        let avif_id = Uuid::new_v4().to_string();
        let svg_id = Uuid::new_v4().to_string();
        let comment = NewTaskComment::from_parts(
            None,
            BoardAuthor::user(),
            None,
            vec![
                (
                    CommentAttachmentId::new(&png_id),
                    StoredAttachment {
                        storage_name: String::from("shot.png"),
                        display_name: String::from("screen.png"),
                        media_type: String::from("image/png"),
                        size_bytes: 15,
                    },
                ),
                (
                    CommentAttachmentId::new(&avif_id),
                    StoredAttachment {
                        storage_name: String::from("hero.avif"),
                        display_name: String::from("hero.avif"),
                        media_type: String::from("image/avif"),
                        size_bytes: 24,
                    },
                ),
                (
                    CommentAttachmentId::new(&svg_id),
                    StoredAttachment {
                        storage_name: String::from("evil.svg"),
                        display_name: String::from("evil.svg"),
                        media_type: String::from("application/octet-stream"),
                        size_bytes: 27,
                    },
                ),
            ],
        )
        .map_err(std::io::Error::other)?;
        drop(
            store
                .create_task_comment(task.id, &comment, None)
                .map_err(std::io::Error::other)?,
        );

        let att_dir = temp.path.join("board/attachments").join(project_a.as_str());
        fs::create_dir_all(&att_dir)?;
        fs::write(att_dir.join("shot.png"), b"\x89PNG\r\n\x1a\npayload")?;
        fs::write(
            att_dir.join("hero.avif"),
            b"\x00\x00\x00\x18ftypavif\x00\x00\x00\x00mif1avif",
        )?;
        fs::write(
            att_dir.join("evil.svg"),
            b"\x3csvg onload=alert(1)\x3e\x3c/svg\x3e",
        )?;
        fs::write(att_dir.join("unreferenced.png"), b"\x89PNG\r\n\x1a\nsecret")?;

        let state = BoardAttachmentServeState {
            store,
            data_dir: temp.path.clone(),
        };
        Ok(ServeFixture {
            _temp: temp,
            state,
            project_a,
            project_b,
            png_id,
            avif_id,
            svg_id,
        })
    }

    #[tokio::test]
    async fn serves_png_and_avif_inline_forces_svg_download_and_rejects_cross_project()
    -> Result<(), std::io::Error> {
        let fx = seed_serve_fixture()?;

        assert_eq!(
            call_serve(fx.state.clone(), &fx.project_b, &fx.png_id, None)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            call_serve(fx.state.clone(), &fx.project_a, "unreferenced.png", None)
                .await
                .status(),
            StatusCode::NOT_FOUND
        );

        let png_resp = call_serve(fx.state.clone(), &fx.project_a, &fx.png_id, None).await;
        assert_eq!(png_resp.status(), StatusCode::OK);
        assert_eq!(png_resp.headers()[CONTENT_TYPE], "image/png");
        assert_eq!(png_resp.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            png_resp.headers()[CONTENT_SECURITY_POLICY],
            "default-src 'none'; sandbox"
        );
        assert_eq!(png_resp.headers()[CACHE_CONTROL], "private, no-store");
        assert!(
            png_resp.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("inline; ")
        );
        let body = to_bytes(png_resp.into_body(), 1024)
            .await
            .map_err(std::io::Error::other)?;
        assert_eq!(&body[..], b"\x89PNG\r\n\x1a\npayload");

        let avif_resp = call_serve(fx.state.clone(), &fx.project_a, &fx.avif_id, None).await;
        assert_eq!(avif_resp.status(), StatusCode::OK);
        assert_eq!(avif_resp.headers()[CONTENT_TYPE], "image/avif");
        assert!(
            avif_resp.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("inline; ")
        );

        let dl_avif = call_serve(fx.state.clone(), &fx.project_a, &fx.avif_id, Some("1")).await;
        assert_eq!(dl_avif.status(), StatusCode::OK);
        assert!(
            dl_avif.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("attachment; ")
        );

        let dl_avif_true =
            call_serve(fx.state.clone(), &fx.project_a, &fx.avif_id, Some("true")).await;
        assert_eq!(dl_avif_true.status(), StatusCode::OK);
        assert!(
            dl_avif_true.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("attachment; ")
        );

        let svg_resp = call_serve(fx.state, &fx.project_a, &fx.svg_id, None).await;
        assert_eq!(svg_resp.status(), StatusCode::OK);
        assert_eq!(svg_resp.headers()[CONTENT_TYPE], "application/octet-stream");
        assert_eq!(svg_resp.headers()[X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(
            svg_resp.headers()[CONTENT_SECURITY_POLICY],
            "default-src 'none'; sandbox"
        );
        assert!(
            svg_resp.headers()[CONTENT_DISPOSITION]
                .to_str()
                .map_err(std::io::Error::other)?
                .starts_with("attachment; ")
        );
        Ok(())
    }

    #[tokio::test]
    async fn delete_rejects_committed_attachment_and_removes_pending_only()
    -> Result<(), std::io::Error> {
        let fx = seed_serve_fixture()?;
        let board_attachments = BoardAttachmentStore::open_under_data_dir(&fx.state.data_dir)
            .map_err(std::io::Error::other)?;
        let staged = board_attachments
            .store(
                &fx.project_a,
                &AttachmentFileName::sanitized_from_client_name("draft.png"),
                Body::from(b"\x89PNG\r\n\x1a\ndraft".to_vec()),
            )
            .await
            .map_err(std::io::Error::other)?;

        let deleted_pending = delete_pending_attachment_inner(
            &fx.state.store,
            &board_attachments,
            &fx.project_a,
            &staged.id,
        )
        .await
        .into_response();
        assert_eq!(deleted_pending.status(), StatusCode::NO_CONTENT);

        let missing_resp = delete_pending_attachment_inner(
            &fx.state.store,
            &board_attachments,
            &fx.project_a,
            &staged.id,
        )
        .await
        .into_response();
        assert_eq!(missing_resp.status(), StatusCode::NOT_FOUND);

        let committed_resp = delete_pending_attachment_inner(
            &fx.state.store,
            &board_attachments,
            &fx.project_a,
            &fx.png_id,
        )
        .await
        .into_response();
        assert_eq!(committed_resp.status(), StatusCode::CONFLICT);
        assert_eq!(
            call_serve(fx.state, &fx.project_a, &fx.png_id, None)
                .await
                .status(),
            StatusCode::OK
        );
        Ok(())
    }
}
