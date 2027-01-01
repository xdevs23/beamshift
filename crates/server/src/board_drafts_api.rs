// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs::{File as StdFile, Metadata};
use std::io;
use std::path::{Path as FsPath, PathBuf};
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::header::CONTENT_SECURITY_POLICY;
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::Response;
use beamshift_confined_fs::{ConfinedOpenError, ConfinedRoot};
use beamshift_contracts::{
    BoardDraftRecord, CreateBoardDraftRequest, DecideBoardDraftRequest, DraftDecisionActionWire,
    DraftKindWire, DraftStatusWire, StoredDraftStatusWire,
};
use beamshift_core::access::{AccessLinkId, Permission};
use beamshift_core::board::{BoardStore, MilestoneId, TaskId};
use beamshift_core::board_draft::{
    BoardDraft, BoardDraftRejection, DraftDecision, DraftDecisionAction, DraftId, DraftKind,
    DraftSlug, DraftStatus, DraftTarget, NewBoardDraft, StoredDraftStatus,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::project::{ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_store::{SqliteStore, StoreError};
use tokio::task;
use tracing::{error, warn};

use crate::auth::AuthenticatedSession;
use crate::board_api::{BoardApiError, require_board_entity_project};
use crate::board_relations_api::storage_task_failed;
use crate::draft_storage::{OpenManagedDraftError, is_draft_inline_asset, open_managed_draft_file};
use crate::files_api::{
    RelativeFilePathError, stream_opened_local_file, text_response, validate_relative_file_path,
};
use crate::http_ranges::set_header;
use crate::routes::ServerContext;

const DRAFT_CONTENT_CSP: &str = "sandbox allow-scripts";

pub async fn create_task_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(task_id): Path<i64>,
    Json(payload): Json<CreateBoardDraftRequest>,
) -> Result<(StatusCode, Json<BoardDraftRecord>), BoardApiError> {
    let tid = TaskId::new(task_id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_project_id(tid),
        || BoardApiError::not_found("task_not_found", format!("Task #{task_id} not found.")),
    )
    .await?;
    create_draft(
        &context,
        project_id,
        DraftTarget::Task(tid),
        &payload,
        session.session.link_id,
    )
    .await
}

pub async fn create_milestone_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(milestone_id): Path<i64>,
    Json(payload): Json<CreateBoardDraftRequest>,
) -> Result<(StatusCode, Json<BoardDraftRecord>), BoardApiError> {
    let mid = MilestoneId::new(milestone_id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.milestone_project_id(mid),
        || {
            BoardApiError::not_found(
                "milestone_not_found",
                format!("Milestone M{milestone_id} not found."),
            )
        },
    )
    .await?;
    create_draft(
        &context,
        project_id,
        DraftTarget::Milestone(mid),
        &payload,
        session.session.link_id,
    )
    .await
}

pub async fn decide_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<DecideBoardDraftRequest>,
) -> Result<Json<BoardDraftRecord>, BoardApiError> {
    let draft_id = DraftId::new(id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardDecide,
        move |store| store.board_draft_project_id(draft_id),
        || BoardApiError::not_found("draft_not_found", "Draft not found."),
    )
    .await?;
    let decision = DraftDecision::new(wire_to_action(payload.action), &payload.feedback)
        .map_err(rejected_draft)?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let decided =
        task::spawn_blocking(move || store.decide_board_draft_as(draft_id, &decision, &actor))
            .await
            .map_err(|err| storage_task_failed(&err))?
            .map_err(|err| BoardApiError::from_store(&err))?;

    context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Board, project_id));
    Ok(Json(board_draft_to_record(decided)))
}

pub async fn serve_draft_content(
    session: AuthenticatedSession,
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Response {
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let draft_id = DraftId::new(id);
    let permissions = Arc::clone(&session.permissions);
    let opened = match task::spawn_blocking(move || {
        let project_id = store
            .board_draft_project_id(draft_id)
            .map_err(|err| OpenDraftFileError::LoadDraft(Box::new(err)))?
            .ok_or(OpenDraftFileError::DraftNotFound)?;
        if !permissions.allows_project(Permission::ProjectBoardRead, &project_id) {
            return Err(OpenDraftFileError::DraftNotFound);
        }
        open_draft_content_file(store.as_ref(), &data_dir, draft_id)
    })
    .await
    {
        Ok(Ok(draft_file)) => Ok(draft_file),
        Ok(Err(err)) => {
            match &err {
                OpenDraftFileError::LoadDraft(store_err) => {
                    error!(%store_err, draft_id = id, "failed to load draft for content serving");
                }
                OpenDraftFileError::LoadProject { project_id, source } => {
                    error!(
                        %source,
                        draft_id = id,
                        project_id = project_id.as_str(),
                        "failed to load project for draft content serving"
                    );
                }
                _ => {}
            }
            Err(err.to_http_response())
        }
        Err(err) => {
            error!(%err, draft_id = id, "draft content open task failed");
            Err((
                StatusCode::INTERNAL_SERVER_ERROR,
                "Failed to open draft file.",
            ))
        }
    };

    let mut response = match opened {
        Ok(draft_file) => {
            let force_download = !is_draft_inline_asset(&draft_file.display_path);
            stream_opened_local_file(
                tokio::fs::File::from_std(draft_file.file),
                &draft_file.metadata,
                &draft_file.display_path,
                force_download,
                &method,
                &headers,
            )
            .await
        }
        Err((status, msg)) => text_response(status, msg),
    };
    set_header(
        response.headers_mut(),
        CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(DRAFT_CONTENT_CSP),
    );
    response
}

pub async fn delete_draft(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let draft_id = DraftId::new(id);
    let owner_project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.board_draft_project_id(draft_id),
        || BoardApiError::not_found("draft_not_found", "Draft not found."),
    )
    .await?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let deleted = task::spawn_blocking(move || store.delete_board_draft_as(draft_id, &actor))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    if deleted.is_none() {
        return Err(BoardApiError::not_found(
            "draft_not_found",
            "Draft not found.",
        ));
    }

    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        owner_project_id,
    ));
    Ok(StatusCode::NO_CONTENT)
}

pub(crate) struct OpenedDraftFile {
    pub(crate) file: StdFile,
    pub(crate) metadata: Metadata,
    pub(crate) display_path: PathBuf,
}

#[derive(Debug)]
pub(crate) enum OpenDraftFileError {
    DraftNotFound,
    LoadDraft(Box<StoreError>),
    LoadProject {
        project_id: ProjectId,
        source: Box<StoreError>,
    },
    ProjectNotFound,
    ProjectDirUnavailable,
    NonLocalProject,
    Managed(OpenManagedDraftError),
    EmptyPath,
    InvalidPath,
    OutsideProject,
    Symlink,
    NotRegular,
    FileNotFound,
    PermissionDenied(io::Error),
    Io(io::Error),
}

impl OpenDraftFileError {
    pub(crate) const fn to_http_response(&self) -> (StatusCode, &'static str) {
        match self {
            Self::DraftNotFound => (StatusCode::NOT_FOUND, "Draft not found."),
            Self::LoadDraft(_) => (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load draft."),
            Self::LoadProject { .. } => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project.")
            }
            Self::ProjectNotFound => (StatusCode::NOT_FOUND, "Project not found."),
            Self::ProjectDirUnavailable => (
                StatusCode::NOT_FOUND,
                "Project directory is not available on the server.",
            ),
            Self::NonLocalProject => (StatusCode::NOT_FOUND, "Draft file not found."),
            Self::Managed(OpenManagedDraftError::InvalidFileName) => {
                (StatusCode::FORBIDDEN, "Invalid draft file name.")
            }
            Self::Managed(OpenManagedDraftError::InvalidProjectDir) => {
                (StatusCode::FORBIDDEN, "Invalid draft project directory.")
            }
            Self::Managed(OpenManagedDraftError::NotFound) => {
                (StatusCode::NOT_FOUND, "Draft file not found.")
            }
            Self::Managed(OpenManagedDraftError::Symlink) => (
                StatusCode::FORBIDDEN,
                "Draft file cannot be a symbolic link.",
            ),
            Self::Managed(OpenManagedDraftError::OutsideRoot) => (
                StatusCode::FORBIDDEN,
                "Draft file is outside the managed drafts directory.",
            ),
            Self::Managed(OpenManagedDraftError::NotRegular) | Self::NotRegular => {
                (StatusCode::BAD_REQUEST, "Path is not a regular file.")
            }
            Self::Managed(OpenManagedDraftError::PermissionDenied(_))
            | Self::PermissionDenied(_) => (StatusCode::FORBIDDEN, "File cannot be read."),
            Self::Managed(OpenManagedDraftError::Io(_)) | Self::Io(_) => {
                (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file.")
            }
            Self::EmptyPath => (StatusCode::BAD_REQUEST, "File path cannot be empty."),
            Self::InvalidPath => (StatusCode::FORBIDDEN, "Invalid file path."),
            Self::OutsideProject => (
                StatusCode::FORBIDDEN,
                "File is outside the project directory.",
            ),
            Self::Symlink => (
                StatusCode::FORBIDDEN,
                "Draft path cannot be a symbolic link.",
            ),
            Self::FileNotFound => (StatusCode::NOT_FOUND, "File not found."),
        }
    }
}

impl fmt::Display for OpenDraftFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.to_http_response().1)
    }
}

impl Error for OpenDraftFileError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::LoadDraft(err) | Self::LoadProject { source: err, .. } => Some(err.as_ref()),
            Self::Managed(err) => Some(err),
            Self::PermissionDenied(err) | Self::Io(err) => Some(err),
            Self::DraftNotFound
            | Self::ProjectNotFound
            | Self::ProjectDirUnavailable
            | Self::NonLocalProject
            | Self::EmptyPath
            | Self::InvalidPath
            | Self::OutsideProject
            | Self::Symlink
            | Self::NotRegular
            | Self::FileNotFound => None,
        }
    }
}

pub(crate) fn open_draft_content_file(
    store: &SqliteStore,
    data_dir: &FsPath,
    draft_id: DraftId,
) -> Result<OpenedDraftFile, OpenDraftFileError> {
    let draft = store
        .get_board_draft(draft_id)
        .map_err(|err| OpenDraftFileError::LoadDraft(Box::new(err)))?
        .ok_or(OpenDraftFileError::DraftNotFound)?;
    open_draft_file(store, data_dir, &draft)
}

pub(crate) fn open_draft_file(
    store: &SqliteStore,
    data_dir: &FsPath,
    draft: &BoardDraft,
) -> Result<OpenedDraftFile, OpenDraftFileError> {
    if let Some(stored_file) = draft.stored_file.as_deref() {
        let (file, metadata, display_path) =
            open_managed_draft_file(data_dir, &draft.project_id, stored_file)
                .map_err(OpenDraftFileError::Managed)?;
        return Ok(OpenedDraftFile {
            file,
            metadata,
            display_path,
        });
    }

    let project = store
        .get_project(&draft.project_id)
        .map_err(|source| OpenDraftFileError::LoadProject {
            project_id: draft.project_id.clone(),
            source: Box::new(source),
        })?
        .ok_or(OpenDraftFileError::ProjectNotFound)?;
    if project.source_kind != ProjectSourceKind::Local {
        return Err(OpenDraftFileError::NonLocalProject);
    }
    let rel = validate_relative_file_path(&draft.file_path).map_err(|err| match err {
        RelativeFilePathError::EmptyPath => OpenDraftFileError::EmptyPath,
        RelativeFilePathError::InvalidPath => OpenDraftFileError::InvalidPath,
    })?;
    let root = ConfinedRoot::open(FsPath::new(&project.root_path))
        .map_err(|_| OpenDraftFileError::ProjectDirUnavailable)?;
    let (file, metadata) = root
        .open_regular_file_within(rel)
        .map_err(|err| match err {
            ConfinedOpenError::InvalidPath => OpenDraftFileError::OutsideProject,
            ConfinedOpenError::Symlink => OpenDraftFileError::Symlink,
            ConfinedOpenError::NotRegular => OpenDraftFileError::NotRegular,
            ConfinedOpenError::NotFound => OpenDraftFileError::FileNotFound,
            ConfinedOpenError::Io(io_err) if io_err.kind() == io::ErrorKind::PermissionDenied => {
                warn!(%io_err, path = %rel.display(), "local draft file access denied");
                OpenDraftFileError::PermissionDenied(io_err)
            }
            ConfinedOpenError::Io(io_err) => {
                warn!(%io_err, path = %rel.display(), "failed to open local draft file");
                OpenDraftFileError::Io(io_err)
            }
        })?;
    Ok(OpenedDraftFile {
        file,
        metadata,
        display_path: rel.to_path_buf(),
    })
}

async fn create_draft(
    context: &ServerContext,
    project_id: ProjectId,
    target: DraftTarget,
    payload: &CreateBoardDraftRequest,
    actor_link_id: AccessLinkId,
) -> Result<(StatusCode, Json<BoardDraftRecord>), BoardApiError> {
    let kind = wire_to_kind(payload.kind)?;
    let slug = payload
        .slug
        .as_deref()
        .map(DraftSlug::parse)
        .transpose()
        .map_err(rejected_draft)?;
    let mut input = NewBoardDraft::new(kind, &payload.title, &payload.file_path, &payload.author)
        .map_err(rejected_draft)?;
    if let Some(slug) = slug {
        input = input.with_slug(slug);
    }
    let actor = BoardEventActor::user_with_link(actor_link_id);
    let store = Arc::clone(&context.store);
    let created = task::spawn_blocking(move || store.create_board_draft(target, &input, &actor))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Board, project_id));
    Ok((StatusCode::CREATED, Json(board_draft_to_record(created))))
}

pub(crate) fn board_draft_to_record(draft: BoardDraft) -> BoardDraftRecord {
    BoardDraftRecord {
        id: draft.id.as_i64(),
        project_id: draft.project_id.into_inner(),
        task_id: draft.target.task_id().map(TaskId::as_i64),
        milestone_id: draft.target.milestone_id().map(MilestoneId::as_i64),
        kind: draft_kind_to_wire(draft.kind),
        slug: draft.slug.map(DraftSlug::into_inner),
        title: draft.title,
        file_path: draft.file_path,
        author: draft.author,
        status: status_to_wire(draft.status),
        stored_status: Some(stored_status_to_wire(draft.stored_status)),
        superseded_by: draft.superseded_by.map(DraftId::as_i64),
        feedback: draft.feedback,
        created_at: draft.created_at,
        updated_at: draft.updated_at,
        decided_at: draft.decided_at,
    }
}

fn wire_to_kind(wire: DraftKindWire) -> Result<DraftKind, BoardApiError> {
    match wire {
        DraftKindWire::Design => Ok(DraftKind::Design),
        DraftKindWire::Unknown => {
            let message = match DraftKind::ALL {
                [only] => format!("Draft kind must be {only}."),
                kinds => {
                    let allowed = kinds
                        .iter()
                        .map(|kind| kind.as_str())
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!("Draft kind must be one of: {allowed}.")
                }
            };
            Err(BoardApiError::bad_request("invalid_draft_kind", message))
        }
    }
}

pub(crate) const fn draft_kind_to_wire(kind: DraftKind) -> DraftKindWire {
    match kind {
        DraftKind::Design => DraftKindWire::Design,
    }
}

const fn status_to_wire(status: DraftStatus) -> DraftStatusWire {
    match status {
        DraftStatus::Waiting => DraftStatusWire::Waiting,
        DraftStatus::Approved => DraftStatusWire::Approved,
        DraftStatus::Rejected => DraftStatusWire::Rejected,
        DraftStatus::Dismissed => DraftStatusWire::Dismissed,
        DraftStatus::Superseded => DraftStatusWire::Superseded,
    }
}

const fn stored_status_to_wire(status: StoredDraftStatus) -> StoredDraftStatusWire {
    match status {
        StoredDraftStatus::Waiting => StoredDraftStatusWire::Waiting,
        StoredDraftStatus::Approved => StoredDraftStatusWire::Approved,
        StoredDraftStatus::Rejected => StoredDraftStatusWire::Rejected,
        StoredDraftStatus::Dismissed => StoredDraftStatusWire::Dismissed,
    }
}

const fn wire_to_action(wire: DraftDecisionActionWire) -> DraftDecisionAction {
    match wire {
        DraftDecisionActionWire::Approve => DraftDecisionAction::Approve,
        DraftDecisionActionWire::Reject => DraftDecisionAction::Reject,
        DraftDecisionActionWire::Dismiss => DraftDecisionAction::Dismiss,
    }
}

fn rejected_draft(rejection: BoardDraftRejection) -> BoardApiError {
    let code = match rejection {
        BoardDraftRejection::SlugBlank => "empty_draft_slug",
        BoardDraftRejection::SlugTooLong => "draft_slug_too_long",
        BoardDraftRejection::SlugInvalid => "invalid_draft_slug",
        BoardDraftRejection::TitleBlank => "empty_draft_title",
        BoardDraftRejection::TitleTooLong => "draft_title_too_long",
        BoardDraftRejection::FilePathBlank => "empty_draft_file_path",
        BoardDraftRejection::FilePathTooLong => "draft_file_path_too_long",
        BoardDraftRejection::FilePathHasNul
        | BoardDraftRejection::FilePathAbsolute
        | BoardDraftRejection::FilePathHasBackslash
        | BoardDraftRejection::FilePathHasUnsafeSegment
        | BoardDraftRejection::StoredFileInvalid => "unsafe_draft_file_path",
        BoardDraftRejection::AuthorTooLong => "draft_author_too_long",
        BoardDraftRejection::FeedbackBlank => "empty_draft_feedback",
        BoardDraftRejection::FeedbackTooLong => "draft_feedback_too_long",
        BoardDraftRejection::FeedbackWithoutRejection => "draft_feedback_without_rejection",
    };
    BoardApiError::bad_request(code, rejection.to_string())
}

#[cfg(test)]
mod tests;
