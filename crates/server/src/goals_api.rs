// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorResponse, AttachTodoRequest, AttachedTodoRecord, CreateGoalRequest, EditGoalRequest,
    GoalRecord, MarkGoalDoneRequest, SetDependencyRequest, SetPriorityRequest,
};
use beamshift_core::goal::{
    AttachedTodo, Goal, GoalId, GoalStore, GoalTextEdit, MAX_ENTRY_NUMBER_CHARS,
    MAX_GOAL_TEXT_CHARS, MAX_PRIORITY, MAX_TODO_TITLE_CHARS, NewGoal, Priority, TodoAttachment,
    validate_evidence,
};
use beamshift_core::project::ProjectId;
use beamshift_store::StoreError;
use tokio::task;
use tracing::error;

use crate::routes::ServerContext;

pub struct GoalApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl GoalApiError {
    fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.into(),
        }
    }

    fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code,
            message: message.into(),
        }
    }

    fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code,
            message: message.into(),
        }
    }

    fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal_error",
            message: message.into(),
        }
    }

    fn from_store(err: StoreError) -> Self {
        match err {
            StoreError::ProjectNotFound { .. } => {
                Self::not_found("project_not_found", "Project not found.")
            }
            StoreError::GoalNotFound { .. } => Self::not_found("goal_not_found", "Goal not found."),
            StoreError::DependencyNotFound { .. } => Self::not_found(
                "dependency_not_found",
                "Dependency goal not found in this project.",
            ),
            StoreError::GoalNotOpen { number } => {
                Self::conflict("goal_not_open", format!("G{number} is already cleared."))
            }
            StoreError::DependencyNotOpen { number } => Self::conflict(
                "goal_not_open",
                format!("Cannot depend on cleared goal G{number}."),
            ),
            StoreError::DependencyCycle {
                goal_number,
                dep_number,
            } => Self::conflict(
                "dependency_loop",
                format!("G{goal_number} cannot depend on G{dep_number} (would form a cycle)."),
            ),
            StoreError::DependencyNotDone {
                goal_number,
                dep_number,
            } => Self::conflict(
                "dependency_not_done",
                format!("G{goal_number} cannot be marked done while G{dep_number} is still open."),
            ),
            StoreError::TextChangedElsewhere {
                number,
                current_text,
            } => Self::conflict(
                "text_changed_elsewhere",
                format!("G{number} changed elsewhere to: {current_text}"),
            ),
            StoreError::NotMarkedDone { number } => {
                Self::conflict("not_marked_done", format!("G{number} is not marked done."))
            }
            StoreError::TodoNotAttached {
                number,
                entry_number,
            } => Self::not_found(
                "todo_not_attached",
                format!("{entry_number} is not attached to G{number}."),
            ),
            other => {
                error!(%other, "goal storage operation failed");
                Self::internal("failed to persist goal change")
            }
        }
    }
}

impl IntoResponse for GoalApiError {
    fn into_response(self) -> Response {
        (
            self.status,
            Json(ApiErrorResponse {
                code: self.code.to_owned(),
                message: self.message,
            }),
        )
            .into_response()
    }
}

pub async fn list_goals(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
) -> Result<Json<Vec<GoalRecord>>, GoalApiError> {
    let store = Arc::clone(&context.store);
    let pid = ProjectId::new(project_id);
    let goals = task::spawn_blocking(move || store.list_goals(&pid))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok(Json(goals.into_iter().map(goal_to_record).collect()))
}

pub async fn create_goal(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateGoalRequest>,
) -> Result<(StatusCode, Json<GoalRecord>), GoalApiError> {
    let text = validate_goal_text(&payload.text)?;
    let priority = parse_optional_priority(payload.priority)?;
    let depends_on_id = payload.depends_on_id.map(GoalId::new);

    let store = Arc::clone(&context.store);
    let input = NewGoal {
        project_id: ProjectId::new(project_id),
        text,
        priority,
        depends_on_id,
    };

    let created = task::spawn_blocking(move || store.create_goal(&input))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok((StatusCode::CREATED, Json(goal_to_record(created))))
}

pub async fn edit_goal_text(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<EditGoalRequest>,
) -> Result<Json<GoalRecord>, GoalApiError> {
    let text = validate_goal_text(&payload.text)?;
    let store = Arc::clone(&context.store);
    let input = GoalTextEdit {
        id: GoalId::new(id),
        text,
        edited_from: payload.edited_from,
    };

    let updated = task::spawn_blocking(move || store.edit_goal_text(&input))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok(Json(goal_to_record(updated)))
}

pub async fn set_priority(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<SetPriorityRequest>,
) -> Result<Json<GoalRecord>, GoalApiError> {
    let priority = parse_optional_priority(payload.priority)?;
    let store = Arc::clone(&context.store);
    let goal_id = GoalId::new(id);

    let updated = task::spawn_blocking(move || store.set_priority(goal_id, priority))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok(Json(goal_to_record(updated)))
}

pub async fn set_dependency(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<SetDependencyRequest>,
) -> Result<Json<GoalRecord>, GoalApiError> {
    let dep = payload.depends_on_id.map(GoalId::new);
    let store = Arc::clone(&context.store);
    let goal_id = GoalId::new(id);

    let updated = task::spawn_blocking(move || store.set_dependency(goal_id, dep))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok(Json(goal_to_record(updated)))
}

pub async fn mark_done(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<MarkGoalDoneRequest>,
) -> Result<Json<GoalRecord>, GoalApiError> {
    let evidence = validate_evidence(&payload.evidence)
        .map_err(|err| GoalApiError::bad_request("invalid_evidence", err.to_string()))?;
    let store = Arc::clone(&context.store);
    let goal_id = GoalId::new(id);

    let updated = task::spawn_blocking(move || store.mark_done(goal_id, &evidence))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok(Json(goal_to_record(updated)))
}

pub async fn unmark_done(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, GoalApiError> {
    let store = Arc::clone(&context.store);
    let goal_id = GoalId::new(id);

    let _updated = task::spawn_blocking(move || store.unmark_done(goal_id))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok(StatusCode::NO_CONTENT)
}

pub async fn clear_goal(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, GoalApiError> {
    let store = Arc::clone(&context.store);
    let goal_id = GoalId::new(id);

    let _cleared = task::spawn_blocking(move || store.clear_goal(goal_id))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok(StatusCode::NO_CONTENT)
}

pub async fn attach_todo(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<AttachTodoRequest>,
) -> Result<Json<GoalRecord>, GoalApiError> {
    let entry_number = normalize_entry_number(&payload.entry_number)?;
    let title = validate_todo_title(&payload.title)?;
    let store = Arc::clone(&context.store);
    let goal_id = GoalId::new(id);
    let attachment = TodoAttachment {
        entry_number,
        title,
    };

    let updated = task::spawn_blocking(move || store.attach_todo(goal_id, &attachment))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok(Json(goal_to_record(updated)))
}

pub async fn detach_todo(
    State(context): State<Arc<ServerContext>>,
    Path((id, raw_entry)): Path<(i64, String)>,
) -> Result<StatusCode, GoalApiError> {
    let entry_number = normalize_entry_number(&raw_entry)?;
    let store = Arc::clone(&context.store);
    let goal_id = GoalId::new(id);

    let _updated = task::spawn_blocking(move || store.detach_todo(goal_id, &entry_number))
        .await
        .map_err(|_| GoalApiError::internal("storage task failed"))?
        .map_err(GoalApiError::from_store)?;

    Ok(StatusCode::NO_CONTENT)
}

fn validate_goal_text(raw: &str) -> Result<String, GoalApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(GoalApiError::bad_request(
            "blank_text",
            "Goal text cannot be empty.",
        ));
    }
    if trimmed.chars().count() > MAX_GOAL_TEXT_CHARS {
        return Err(GoalApiError::bad_request(
            "text_too_long",
            format!("Goal text must be at most {MAX_GOAL_TEXT_CHARS} characters."),
        ));
    }
    Ok(trimmed.to_owned())
}

fn parse_optional_priority(raw: Option<u8>) -> Result<Option<Priority>, GoalApiError> {
    raw.map(|value| {
        Priority::new(value).ok_or_else(|| {
            GoalApiError::bad_request(
                "invalid_priority",
                format!("Priority must be between 0 and {MAX_PRIORITY}."),
            )
        })
    })
    .transpose()
}

pub(crate) fn normalize_entry_number_value(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let digits = trimmed.strip_prefix('#').unwrap_or(trimmed);
    let valid = !digits.is_empty()
        && digits.len() <= MAX_ENTRY_NUMBER_CHARS
        && digits
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|byte| byte.is_ascii_digit()));
    valid.then(|| format!("#{digits}"))
}

fn normalize_entry_number(raw: &str) -> Result<String, GoalApiError> {
    normalize_entry_number_value(raw).ok_or_else(|| {
        GoalApiError::bad_request(
            "invalid_entry_number",
            "Entry number must look like #351 or #351.4.",
        )
    })
}

fn validate_todo_title(raw: &str) -> Result<String, GoalApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(GoalApiError::bad_request(
            "blank_title",
            "Entry title cannot be empty.",
        ));
    }
    if trimmed.chars().count() > MAX_TODO_TITLE_CHARS {
        return Err(GoalApiError::bad_request(
            "title_too_long",
            format!("Entry title must be at most {MAX_TODO_TITLE_CHARS} characters."),
        ));
    }
    Ok(trimmed.to_owned())
}

fn goal_to_record(goal: Goal) -> GoalRecord {
    GoalRecord {
        id: goal.id.as_i64(),
        project_id: goal.project_id.into_inner(),
        number: goal.number.as_u32(),
        text: goal.text,
        priority: goal.priority.map(Priority::as_u8),
        depends_on_id: goal.depends_on_id.map(GoalId::as_i64),
        done_evidence: goal.done_evidence,
        done_at: goal.done_at,
        cleared_at: goal.cleared_at,
        created_at: goal.created_at,
        updated_at: goal.updated_at,
        todos: goal.todos.into_iter().map(todo_to_record).collect(),
    }
}

fn todo_to_record(todo: AttachedTodo) -> AttachedTodoRecord {
    AttachedTodoRecord {
        entry_number: todo.entry_number,
        title: todo.title,
        attached_at: todo.attached_at,
    }
}
