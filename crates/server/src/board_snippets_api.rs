// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{CreateTaskSnippetRequest, TaskSnippetRecord};
use beamshift_core::access::Permission;
use beamshift_core::board::{BoardStore, TaskId};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::task_snippet::{
    NewTaskSnippet, TaskSnippet, TaskSnippetId, TaskSnippetRejection,
};
use tokio::task;

use crate::auth::AuthenticatedSession;
use crate::board_api::{BoardApiError, require_board_entity_project};
use crate::board_relations_api::storage_task_failed;
use crate::routes::ServerContext;

pub async fn create_task_snippet(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(task_id): Path<i64>,
    Json(payload): Json<CreateTaskSnippetRequest>,
) -> Result<(StatusCode, Json<TaskSnippetRecord>), BoardApiError> {
    let task_id = TaskId::new(task_id);
    let project_id = require_board_entity_project(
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
    let input = NewTaskSnippet::new(payload.content, &payload.source).map_err(rejected_snippet)?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let created =
        task::spawn_blocking(move || store.create_task_snippet_as(task_id, &input, &actor))
            .await
            .map_err(|err| storage_task_failed(&err))?
            .map_err(|err| BoardApiError::from_store(&err))?;

    context
        .bus
        .push(ChangeSignal::for_project(ChangeTopic::Board, project_id));
    Ok((StatusCode::CREATED, Json(task_snippet_to_record(created))))
}

pub async fn delete_task_snippet(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let snippet_id = TaskSnippetId::new(id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_snippet_project_id(snippet_id),
        || BoardApiError::not_found("snippet_not_found", "Quote not found."),
    )
    .await?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let deleted = task::spawn_blocking(move || store.delete_task_snippet_as(snippet_id, &actor))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    if deleted.is_some() {
        context
            .bus
            .push(ChangeSignal::for_project(ChangeTopic::Board, project_id));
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

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::sync::Arc;

    use axum::Json;
    use axum::extract::{Path, State};
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use beamshift_contracts::CreateTaskSnippetRequest;
    use beamshift_core::board::{BoardStore, NewTask, TaskStatus};
    use beamshift_core::change::{ChangeSignal, ChangeTopic};
    use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
    use tokio::sync::mpsc::error::TryRecvError;

    use crate::api::tests::StopVmRouteFixture;
    use crate::auth_test_support::owner_session;

    use super::{create_task_snippet, delete_task_snippet};

    fn next_signal(
        rx: &mut tokio::sync::mpsc::Receiver<beamshift_ledger::bus::PushEnvelope<ChangeSignal>>,
    ) -> Result<ChangeSignal, Box<dyn Error>> {
        let envelope = rx
            .try_recv()
            .map_err(|err| format!("expected board change signal on bus: {err}"))?;
        Ok(envelope.event)
    }

    fn unexpected_api_error(operation: &str, err: crate::board_api::BoardApiError) -> String {
        let status = err.into_response().status();
        format!("{operation} failed with status {status}")
    }

    #[tokio::test]
    async fn create_and_delete_task_snippet_publish_board_change_for_project()
    -> Result<(), Box<dyn Error>> {
        let (fixture, tabs_changed) = StopVmRouteFixture::new("beamshift-snippet-bus").await?;
        drop(tabs_changed);
        let project_id = ProjectId::new("proj-snippet-bus");
        drop(
            fixture.context.store.create_project(&NewProject {
                id: project_id.clone(),
                name: String::from("Snippet Bus"),
                root_path: fixture
                    .context
                    .data_dir
                    .join("repo")
                    .to_string_lossy()
                    .into_owned(),
                source_kind: ProjectSourceKind::Local,
                remote_url: None,
            })?,
        );
        let task = fixture.context.store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Task with quotes"),
                description: String::new(),
                status: Some(TaskStatus::Ready),
                track: None,
                task_type: None,
            },
            None,
        )?;

        let (mut rx, _) = fixture.context.bus.attach(None);
        let session = owner_session(&fixture.context.store)?;
        let expected = ChangeSignal::for_project(ChangeTopic::Board, project_id);

        let rejected = create_task_snippet(
            session.clone(),
            State(Arc::clone(&fixture.context)),
            Path(task.id.as_i64()),
            Json(CreateTaskSnippetRequest {
                content: String::from("   "),
                source: String::new(),
            }),
        )
        .await;
        assert!(rejected.is_err());
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

        let (create_status, Json(created)) = create_task_snippet(
            session.clone(),
            State(Arc::clone(&fixture.context)),
            Path(task.id.as_i64()),
            Json(CreateTaskSnippetRequest {
                content: String::from("Keep the spinner visible until live sync confirms."),
                source: String::from("User"),
            }),
        )
        .await
        .map_err(|err| unexpected_api_error("create_task_snippet", err))?;
        assert_eq!(create_status, StatusCode::CREATED);
        assert_eq!(created.task_id, task.id.as_i64());
        assert_eq!(next_signal(&mut rx)?, expected);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

        let delete_status = delete_task_snippet(
            session,
            State(Arc::clone(&fixture.context)),
            Path(created.id),
        )
        .await
        .map_err(|err| unexpected_api_error("delete_task_snippet", err))?;
        assert_eq!(delete_status, StatusCode::NO_CONTENT);
        assert_eq!(next_signal(&mut rx)?, expected);
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Empty)));

        Ok(())
    }
}
