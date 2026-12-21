// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    CreateTaskRequestRequest, ResolveTaskRequestRequest, TaskRequestRecord, TaskRequestStatusWire,
};
use beamshift_core::access::Permission;
use beamshift_core::board::{BoardAuthor, BoardStore, TaskId};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::board_request::{
    NewTaskRequest, TaskRequest, TaskRequestId, TaskRequestRejection, TaskRequestResolution,
    TaskRequestStatus,
};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use tokio::task;

use crate::auth::AuthenticatedSession;
use crate::board_api::{
    BoardApiError, author_kind_to_wire, require_board_entity_access, require_board_entity_project,
};
use crate::board_relations_api::storage_task_failed;
use crate::routes::ServerContext;

pub async fn create_task_request(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(task_id): Path<i64>,
    Json(payload): Json<CreateTaskRequestRequest>,
) -> Result<(StatusCode, Json<TaskRequestRecord>), BoardApiError> {
    let task_id = TaskId::new(task_id);
    require_board_entity_access(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_project_id(task_id),
        || {
            BoardApiError::not_found(
                "task_not_found",
                format!("Task #{} not found.", task_id.as_i64()),
            )
        },
    )
    .await?;
    let input =
        NewTaskRequest::new(&payload.question, BoardAuthor::user()).map_err(rejected_request)?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let created =
        task::spawn_blocking(move || store.create_task_request_as(task_id, &input, &actor))
            .await
            .map_err(|err| storage_task_failed(&err))?
            .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((StatusCode::CREATED, Json(task_request_to_record(created))))
}

pub async fn resolve_task_request(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<ResolveTaskRequestRequest>,
) -> Result<Json<TaskRequestRecord>, BoardApiError> {
    let request_id = TaskRequestId::new(id);
    require_board_entity_access(
        &context.store,
        &session,
        Permission::ProjectBoardDecide,
        move |store| store.task_request_project_id(request_id),
        || BoardApiError::not_found("request_not_found", format!("Request {id} not found.")),
    )
    .await?;
    let resolution = match payload.status {
        TaskRequestStatusWire::Answered => {
            TaskRequestResolution::answered(&payload.answer).map_err(rejected_request)?
        }
        TaskRequestStatusWire::Dismissed => {
            TaskRequestResolution::dismissed(&payload.answer).map_err(rejected_request)?
        }
        TaskRequestStatusWire::Open | TaskRequestStatusWire::Unknown => {
            return Err(BoardApiError::bad_request(
                "invalid_request_resolution",
                "Resolution status must be one of: answered, dismissed.",
            ));
        }
    };
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let resolved = task::spawn_blocking(move || {
        store.resolve_task_request_as(request_id, &resolution, &actor)
    })
    .await
    .map_err(|err| storage_task_failed(&err))?
    .map_err(|err| BoardApiError::from_store(&err))?;

    Ok(Json(task_request_to_record(resolved)))
}

pub async fn delete_task_request(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let request_id = TaskRequestId::new(id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_request_project_id(request_id),
        || BoardApiError::not_found("request_not_found", "Request not found."),
    )
    .await?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let deleted = task::spawn_blocking(move || store.delete_task_request_as(request_id, &actor))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    if deleted {
        context
            .bus
            .push(ChangeSignal::for_project(ChangeTopic::Board, project_id));
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(BoardApiError::not_found(
            "request_not_found",
            "Request not found.",
        ))
    }
}

pub(crate) fn task_request_to_record(request: TaskRequest) -> TaskRequestRecord {
    TaskRequestRecord {
        id: request.id.as_i64(),
        task_id: request.task_id.as_i64(),
        question: request.question,
        status: request_status_to_wire(request.status),
        answer: request.answer,
        author_kind: author_kind_to_wire(request.author.kind()),
        author_label: request.author.label().to_owned(),
        created_at: request.created_at,
        updated_at: request.updated_at,
        resolved_at: request.resolved_at,
    }
}

const fn request_status_to_wire(status: TaskRequestStatus) -> TaskRequestStatusWire {
    match status {
        TaskRequestStatus::Open => TaskRequestStatusWire::Open,
        TaskRequestStatus::Answered => TaskRequestStatusWire::Answered,
        TaskRequestStatus::Dismissed => TaskRequestStatusWire::Dismissed,
    }
}

fn rejected_request(rejection: TaskRequestRejection) -> BoardApiError {
    let code = match rejection {
        TaskRequestRejection::QuestionBlank => "empty_request_question",
        TaskRequestRejection::QuestionTooLong => "request_question_too_long",
        TaskRequestRejection::AnswerBlank => "empty_request_answer",
        TaskRequestRejection::AnswerTooLong => "request_answer_too_long",
    };
    BoardApiError::bad_request(code, rejection.to_string())
}
