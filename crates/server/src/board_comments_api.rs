// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{CreateTaskCommentRequest, TaskCommentRecord};
use beamshift_core::board::{BoardAuthor, BoardStore, TaskId};
use beamshift_core::board_comment::{
    NewTaskComment, TaskComment, TaskCommentId, TaskCommentRejection,
};
use tokio::task;

use crate::board_api::{BoardApiError, author_kind_to_wire};
use crate::board_relations_api::storage_task_failed;
use crate::routes::ServerContext;

pub async fn create_task_comment(
    State(context): State<Arc<ServerContext>>,
    Path(task_id): Path<i64>,
    Json(payload): Json<CreateTaskCommentRequest>,
) -> Result<(StatusCode, Json<TaskCommentRecord>), BoardApiError> {
    let input = NewTaskComment::new(
        payload.parent_comment_id.map(TaskCommentId::new),
        BoardAuthor::user(),
        payload.body,
    )
    .map_err(rejected_comment)?;
    let task_id = TaskId::new(task_id);
    let store = Arc::clone(&context.store);
    let created = task::spawn_blocking(move || store.create_task_comment(task_id, &input, None))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((StatusCode::CREATED, Json(task_comment_to_record(created))))
}

pub async fn delete_task_comment(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let store = Arc::clone(&context.store);
    let comment_id = TaskCommentId::new(id);
    let deleted = task::spawn_blocking(move || store.delete_task_comment(comment_id))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(BoardApiError::not_found(
            "comment_not_found",
            "Comment not found.",
        ))
    }
}

pub(crate) fn task_comment_to_record(comment: TaskComment) -> TaskCommentRecord {
    TaskCommentRecord {
        id: comment.id.as_i64(),
        task_id: comment.task_id.as_i64(),
        parent_comment_id: comment.parent_comment_id.map(TaskCommentId::as_i64),
        author_kind: author_kind_to_wire(comment.author.kind()),
        author_label: comment.author.label().to_owned(),
        body: comment.body,
        created_at: comment.created_at,
        updated_at: comment.updated_at,
    }
}

fn rejected_comment(rejection: TaskCommentRejection) -> BoardApiError {
    let code = match rejection {
        TaskCommentRejection::BodyBlank => "empty_comment_body",
        TaskCommentRejection::BodyTooLong => "comment_body_too_long",
    };
    BoardApiError::bad_request(code, rejection.to_string())
}
