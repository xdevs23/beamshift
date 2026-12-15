// SPDX-License-Identifier: AGPL-3.0-only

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
    DraftKindWire, DraftStatusWire,
};
use beamshift_core::board::{BoardStore, MilestoneId, TaskId};
use beamshift_core::board_draft::{
    BoardDraft, BoardDraftRejection, DraftDecision, DraftDecisionAction, DraftId, DraftKind,
    DraftStatus, DraftTarget, NewBoardDraft,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::project::{ProjectSourceKind, ProjectStore};
use beamshift_store::SqliteStore;
use tokio::task;
use tracing::{error, warn};

use crate::board_api::BoardApiError;
use crate::board_relations_api::storage_task_failed;
use crate::draft_storage::{
    is_draft_inline_asset, open_managed_draft_file, remove_managed_draft_file,
};
use crate::files_api::{stream_opened_local_file, text_response, validate_relative_file_path};
use crate::http_ranges::set_header;
use crate::routes::ServerContext;

const DRAFT_CONTENT_CSP: &str = "sandbox allow-scripts";

pub async fn create_task_draft(
    State(context): State<Arc<ServerContext>>,
    Path(task_id): Path<i64>,
    Json(payload): Json<CreateBoardDraftRequest>,
) -> Result<(StatusCode, Json<BoardDraftRecord>), BoardApiError> {
    create_draft(&context, DraftTarget::Task(TaskId::new(task_id)), &payload).await
}

pub async fn create_milestone_draft(
    State(context): State<Arc<ServerContext>>,
    Path(milestone_id): Path<i64>,
    Json(payload): Json<CreateBoardDraftRequest>,
) -> Result<(StatusCode, Json<BoardDraftRecord>), BoardApiError> {
    create_draft(
        &context,
        DraftTarget::Milestone(MilestoneId::new(milestone_id)),
        &payload,
    )
    .await
}

pub async fn decide_draft(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<DecideBoardDraftRequest>,
) -> Result<Json<BoardDraftRecord>, BoardApiError> {
    let decision = DraftDecision::new(wire_to_action(payload.action), &payload.feedback)
        .map_err(rejected_draft)?;
    let store = Arc::clone(&context.store);
    let draft_id = DraftId::new(id);
    let decided = task::spawn_blocking(move || store.decide_board_draft(draft_id, &decision))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    Ok(Json(board_draft_to_record(decided)))
}

pub async fn serve_draft_content(
    method: Method,
    headers: HeaderMap,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Response {
    let store = Arc::clone(&context.store);
    let data_dir = context.data_dir.clone();
    let draft_id = DraftId::new(id);
    let opened = match task::spawn_blocking(move || {
        open_draft_content_file(store.as_ref(), &data_dir, draft_id)
    })
    .await
    {
        Ok(result) => result,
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
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let store = Arc::clone(&context.store);
    let draft_id = DraftId::new(id);
    let deleted = task::spawn_blocking(move || store.delete_board_draft(draft_id))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    let Some(draft) = deleted else {
        return Err(BoardApiError::not_found(
            "draft_not_found",
            "Draft not found.",
        ));
    };

    if let Some(stored_file) = draft.stored_file {
        let data_dir = context.data_dir.clone();
        let project_id = draft.project_id;
        let cleanup = task::spawn_blocking(move || {
            remove_managed_draft_file(&data_dir, &project_id, &stored_file);
        })
        .await;
        if let Err(err) = cleanup {
            warn!(%err, draft_id = id, "managed draft file cleanup task failed");
        }
    }

    Ok(StatusCode::NO_CONTENT)
}

struct OpenedDraftFile {
    file: StdFile,
    metadata: Metadata,
    display_path: PathBuf,
}

fn open_draft_content_file(
    store: &SqliteStore,
    data_dir: &FsPath,
    draft_id: DraftId,
) -> Result<OpenedDraftFile, (StatusCode, &'static str)> {
    let draft = store
        .get_board_draft(draft_id)
        .map_err(|err| {
            error!(%err, draft_id = draft_id.as_i64(), "failed to load draft for content serving");
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load draft.")
        })?
        .ok_or((StatusCode::NOT_FOUND, "Draft not found."))?;

    if let Some(stored_file) = draft.stored_file.as_deref() {
        let (file, metadata, display_path) =
            open_managed_draft_file(data_dir, &draft.project_id, stored_file)?;
        return Ok(OpenedDraftFile {
            file,
            metadata,
            display_path,
        });
    }

    let project = store
        .get_project(&draft.project_id)
        .map_err(|err| {
            error!(
                %err,
                project_id = draft.project_id.as_str(),
                "failed to load project for draft content serving"
            );
            (StatusCode::INTERNAL_SERVER_ERROR, "Failed to load project.")
        })?
        .ok_or((StatusCode::NOT_FOUND, "Project not found."))?;
    if project.source_kind != ProjectSourceKind::Local {
        return Err((StatusCode::NOT_FOUND, "Draft file not found."));
    }
    let rel = validate_relative_file_path(&draft.file_path)?;
    let root = ConfinedRoot::open(FsPath::new(&project.root_path)).map_err(|_| {
        (
            StatusCode::NOT_FOUND,
            "Project directory is not available on the server.",
        )
    })?;
    let (file, metadata) = root
        .open_regular_file_within(rel)
        .map_err(|err| match err {
            ConfinedOpenError::InvalidPath => (
                StatusCode::FORBIDDEN,
                "File is outside the project directory.",
            ),
            ConfinedOpenError::Symlink => (
                StatusCode::FORBIDDEN,
                "Draft path cannot be a symbolic link.",
            ),
            ConfinedOpenError::NotRegular => {
                (StatusCode::BAD_REQUEST, "Path is not a regular file.")
            }
            ConfinedOpenError::NotFound => (StatusCode::NOT_FOUND, "File not found."),
            ConfinedOpenError::Io(io_err) if io_err.kind() == io::ErrorKind::PermissionDenied => {
                warn!(%io_err, path = %rel.display(), "local draft file access denied");
                (StatusCode::FORBIDDEN, "File cannot be read.")
            }
            ConfinedOpenError::Io(io_err) => {
                warn!(%io_err, path = %rel.display(), "failed to open local draft file");
                (StatusCode::INTERNAL_SERVER_ERROR, "Failed to read file.")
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
    target: DraftTarget,
    payload: &CreateBoardDraftRequest,
) -> Result<(StatusCode, Json<BoardDraftRecord>), BoardApiError> {
    let kind = wire_to_kind(payload.kind)?;
    let input = NewBoardDraft::new(kind, &payload.title, &payload.file_path, &payload.author)
        .map_err(rejected_draft)?;
    let store = Arc::clone(&context.store);
    let created = task::spawn_blocking(move || {
        store.create_board_draft(target, &input, &BoardEventActor::user())
    })
    .await
    .map_err(|err| storage_task_failed(&err))?
    .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((StatusCode::CREATED, Json(board_draft_to_record(created))))
}

pub(crate) fn board_draft_to_record(draft: BoardDraft) -> BoardDraftRecord {
    BoardDraftRecord {
        id: draft.id.as_i64(),
        project_id: draft.project_id.into_inner(),
        task_id: draft.target.task_id().map(TaskId::as_i64),
        milestone_id: draft.target.milestone_id().map(MilestoneId::as_i64),
        kind: draft_kind_to_wire(draft.kind),
        title: draft.title,
        file_path: draft.file_path,
        author: draft.author,
        status: status_to_wire(draft.status),
        feedback: draft.feedback,
        created_at: draft.created_at,
        updated_at: draft.updated_at,
        decided_at: draft.decided_at,
    }
}

fn wire_to_kind(wire: DraftKindWire) -> Result<DraftKind, BoardApiError> {
    match wire {
        DraftKindWire::Design => Ok(DraftKind::Design),
        DraftKindWire::Technical => Ok(DraftKind::Technical),
        DraftKindWire::Unknown => Err(BoardApiError::bad_request(
            "invalid_draft_kind",
            "Draft kind must be one of: design, technical.",
        )),
    }
}

pub(crate) const fn draft_kind_to_wire(kind: DraftKind) -> DraftKindWire {
    match kind {
        DraftKind::Design => DraftKindWire::Design,
        DraftKind::Technical => DraftKindWire::Technical,
    }
}

const fn status_to_wire(status: DraftStatus) -> DraftStatusWire {
    match status {
        DraftStatus::Waiting => DraftStatusWire::Waiting,
        DraftStatus::Approved => DraftStatusWire::Approved,
        DraftStatus::Rejected => DraftStatusWire::Rejected,
        DraftStatus::Dismissed => DraftStatusWire::Dismissed,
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
