// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{CreateTaskSnippetRequest, TaskSnippetRecord};
use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::task_snippet::{
    NewTaskSnippet, TaskSnippet, TaskSnippetId, TaskSnippetRejection,
};
use tokio::task;

use crate::board_api::BoardApiError;
use crate::board_relations_api::storage_task_failed;
use crate::routes::ServerContext;

pub async fn create_task_snippet(
    State(context): State<Arc<ServerContext>>,
    Path(task_id): Path<i64>,
    Json(payload): Json<CreateTaskSnippetRequest>,
) -> Result<(StatusCode, Json<TaskSnippetRecord>), BoardApiError> {
    let input = NewTaskSnippet::new(payload.content, &payload.source).map_err(rejected_snippet)?;
    let task_id = TaskId::new(task_id);
    let store = Arc::clone(&context.store);
    let created = task::spawn_blocking(move || store.create_task_snippet(task_id, &input, None))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((StatusCode::CREATED, Json(task_snippet_to_record(created))))
}

pub async fn delete_task_snippet(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let store = Arc::clone(&context.store);
    let snippet_id = TaskSnippetId::new(id);
    let deleted = task::spawn_blocking(move || store.delete_task_snippet(snippet_id, None))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    if deleted.is_some() {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(BoardApiError::not_found(
            "snippet_not_found",
            "Quote not found.",
        ))
    }
}

pub(crate) fn task_snippet_to_record(snippet: TaskSnippet) -> TaskSnippetRecord {
    TaskSnippetRecord {
        id: snippet.id.as_i64(),
        project_id: snippet.project_id.into_inner(),
        task_id: snippet.task_id.as_i64(),
        content: snippet.content,
        source: snippet.source,
        created_at: snippet.created_at,
        updated_at: snippet.updated_at,
    }
}

fn rejected_snippet(rejection: TaskSnippetRejection) -> BoardApiError {
    let code = match rejection {
        TaskSnippetRejection::ContentBlank => "empty_snippet",
        TaskSnippetRejection::ContentTooLong => "snippet_too_long",
        TaskSnippetRejection::SourceTooLong => "snippet_source_too_long",
    };
    BoardApiError::bad_request(code, rejection.to_string())
}
