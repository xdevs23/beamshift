// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    BoardDraftRecord, CreateBoardDraftRequest, DecideBoardDraftRequest, DraftDecisionActionWire,
    DraftKindWire, DraftStatusWire,
};
use beamshift_core::board::{BoardStore, MilestoneId, TaskId};
use beamshift_core::board_draft::{
    BoardDraft, BoardDraftRejection, DraftDecision, DraftDecisionAction, DraftId, DraftKind,
    DraftStatus, DraftTarget, NewBoardDraft,
};
use tokio::task;

use crate::board_api::BoardApiError;
use crate::board_relations_api::storage_task_failed;
use crate::routes::ServerContext;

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

    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(BoardApiError::not_found(
            "draft_not_found",
            "Draft not found.",
        ))
    }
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
    let created = task::spawn_blocking(move || store.create_board_draft(target, &input))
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
        kind: kind_to_wire(draft.kind),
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

const fn kind_to_wire(kind: DraftKind) -> DraftKindWire {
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
        | BoardDraftRejection::FilePathHasUnsafeSegment => "unsafe_draft_file_path",
        BoardDraftRejection::AuthorTooLong => "draft_author_too_long",
        BoardDraftRejection::FeedbackBlank => "empty_draft_feedback",
        BoardDraftRejection::FeedbackTooLong => "draft_feedback_too_long",
        BoardDraftRejection::FeedbackWithoutRejection => "draft_feedback_without_rejection",
    };
    BoardApiError::bad_request(code, rejection.to_string())
}
