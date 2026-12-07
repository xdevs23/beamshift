// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorResponse, BoardSnapshot, CreateMilestoneRequest, CreateTaskRequest, MilestoneLane,
    MilestoneRecord, PatchField, StatusBuckets, SubTaskRecord, TaskRecord, TaskStatusWire,
    UpdateMilestoneRequest, UpdateTaskRequest,
};
use beamshift_core::board::{
    BoardStore, FieldPatch, MAX_DESCRIPTION_CHARS, MAX_TITLE_CHARS, Milestone, MilestoneId,
    MilestonePatch, NewMilestone, NewTask, ProjectBoard, Task, TaskId, TaskPatch, TaskStatus,
};
use beamshift_core::project::ProjectId;
use beamshift_store::StoreError;
use tokio::task;
use tracing::error;

use crate::board_drafts_api::board_draft_to_record;
use crate::board_relations_api::{milestone_dependency_to_record, task_relation_to_record};
use crate::board_snippets_api::task_snippet_to_record;
use crate::routes::ServerContext;

pub struct BoardApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl BoardApiError {
    pub(crate) fn bad_request(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::BAD_REQUEST,
            code,
            message: message.into(),
        }
    }

    pub(crate) fn not_found(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::NOT_FOUND,
            code,
            message: message.into(),
        }
    }

    pub(crate) fn conflict(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::CONFLICT,
            code,
            message: message.into(),
        }
    }

    pub(crate) fn internal(message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::INTERNAL_SERVER_ERROR,
            code: "internal_error",
            message: message.into(),
        }
    }

    pub(crate) fn from_store(err: &StoreError) -> Self {
        match err {
            StoreError::ProjectNotFound { .. } => {
                Self::not_found("project_not_found", "Project not found.")
            }
            StoreError::MilestoneNotFound { id } => {
                Self::not_found("milestone_not_found", format!("Milestone M{id} not found."))
            }
            StoreError::TaskNotFound { id } => {
                Self::not_found("task_not_found", format!("Task #{id} not found."))
            }
            StoreError::DraftNotFound { .. } => {
                Self::not_found("draft_not_found", "Draft not found.")
            }
            StoreError::ParentTaskNotFound { id } => Self::not_found(
                "parent_task_not_found",
                format!("Parent task #{id} not found in this project."),
            ),
            StoreError::CannotNestSelf { id } => Self::conflict(
                "cannot_nest_self",
                format!("Task #{id} cannot be nested under itself."),
            ),
            StoreError::CannotNestUnderSubtask { parent_id } => Self::conflict(
                "cannot_nest_under_subtask",
                format!("Task #{parent_id} is already a sub-task."),
            ),
            StoreError::CannotNestTaskWithChildren { id } => Self::conflict(
                "cannot_nest_task_with_children",
                format!("Task #{id} has sub-tasks and cannot be nested."),
            ),
            StoreError::BoardLink(refusal) => Self::from_board_link(refusal),
            other => {
                error!(%other, "board storage operation failed");
                Self::internal("Failed to persist board change.")
            }
        }
    }
}

impl IntoResponse for BoardApiError {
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

pub async fn get_board(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
) -> Result<Json<BoardSnapshot>, BoardApiError> {
    let store = Arc::clone(&context.store);
    let pid = ProjectId::new(project_id.clone());
    let board = task::spawn_blocking(move || store.load_board(&pid))
        .await
        .map_err(|_| BoardApiError::internal("Storage task failed."))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    Ok(Json(build_board_snapshot(project_id, board)))
}

pub async fn create_milestone(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateMilestoneRequest>,
) -> Result<(StatusCode, Json<MilestoneRecord>), BoardApiError> {
    let title = validate_title(&payload.title)?;
    let description = validate_description(&payload.description)?;
    let input = NewMilestone {
        project_id: ProjectId::new(project_id),
        title,
        description,
    };
    let store = Arc::clone(&context.store);
    let created = task::spawn_blocking(move || store.create_milestone(&input))
        .await
        .map_err(|_| BoardApiError::internal("Storage task failed."))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((StatusCode::CREATED, Json(milestone_to_record(created))))
}

pub async fn update_milestone(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateMilestoneRequest>,
) -> Result<Json<MilestoneRecord>, BoardApiError> {
    let title = payload.title.as_deref().map(validate_title).transpose()?;
    let description = payload
        .description
        .as_deref()
        .map(validate_description)
        .transpose()?;
    let patch = MilestonePatch { title, description };
    let store = Arc::clone(&context.store);
    let milestone_id = MilestoneId::new(id);
    let updated = task::spawn_blocking(move || store.update_milestone(milestone_id, &patch))
        .await
        .map_err(|_| BoardApiError::internal("Storage task failed."))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    Ok(Json(milestone_to_record(updated)))
}

pub async fn delete_milestone(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let store = Arc::clone(&context.store);
    let milestone_id = MilestoneId::new(id);
    let deleted = task::spawn_blocking(move || store.delete_milestone(milestone_id))
        .await
        .map_err(|_| BoardApiError::internal("Storage task failed."))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(BoardApiError::not_found(
            "milestone_not_found",
            format!("Milestone M{id} not found."),
        ))
    }
}

pub async fn create_task(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateTaskRequest>,
) -> Result<(StatusCode, Json<TaskRecord>), BoardApiError> {
    let title = validate_title(&payload.title)?;
    let description = validate_description(&payload.description)?;
    let status = match payload.status {
        Some(raw) => wire_to_status(raw)?,
        None => TaskStatus::Recorded,
    };
    let input = NewTask {
        project_id: ProjectId::new(project_id),
        parent_task_id: payload.parent_task_id.map(TaskId::new),
        milestone_id: payload.milestone_id.map(MilestoneId::new),
        title,
        description,
        status,
    };
    let store = Arc::clone(&context.store);
    let (created, rank) = task::spawn_blocking(move || {
        let task = store.create_task(&input)?;
        let rank = match task.parent_task_id {
            Some(parent_id) => store.subtask_rank(parent_id, task.id)?,
            None => None,
        };
        Ok::<_, StoreError>((task, rank))
    })
    .await
    .map_err(|_| BoardApiError::internal("Storage task failed."))?
    .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((StatusCode::CREATED, Json(task_to_record(created, rank))))
}

pub async fn update_task(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateTaskRequest>,
) -> Result<Json<TaskRecord>, BoardApiError> {
    let title = payload.title.as_deref().map(validate_title).transpose()?;
    let description = payload
        .description
        .as_deref()
        .map(validate_description)
        .transpose()?;
    let status = payload.status.map(wire_to_status).transpose()?;
    let patch = TaskPatch {
        title,
        description,
        status,
        milestone_id: map_patch_field(payload.milestone_id, MilestoneId::new),
        parent_task_id: map_patch_field(payload.parent_task_id, TaskId::new),
    };
    let store = Arc::clone(&context.store);
    let task_id = TaskId::new(id);
    let (updated, rank) = task::spawn_blocking(move || {
        let task = store.update_task(task_id, &patch)?;
        let rank = match task.parent_task_id {
            Some(parent_id) => store.subtask_rank(parent_id, task.id)?,
            None => None,
        };
        Ok::<_, StoreError>((task, rank))
    })
    .await
    .map_err(|_| BoardApiError::internal("Storage task failed."))?
    .map_err(|err| BoardApiError::from_store(&err))?;

    Ok(Json(task_to_record(updated, rank)))
}

pub async fn delete_task(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let store = Arc::clone(&context.store);
    let task_id = TaskId::new(id);
    let deleted = task::spawn_blocking(move || store.delete_task(task_id))
        .await
        .map_err(|_| BoardApiError::internal("Storage task failed."))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    if deleted {
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(BoardApiError::not_found(
            "task_not_found",
            format!("Task #{id} not found."),
        ))
    }
}

fn map_patch_field<T, U>(field: PatchField<T>, map: impl FnOnce(T) -> U) -> FieldPatch<U> {
    match field {
        PatchField::Unchanged => FieldPatch::Unchanged,
        PatchField::Clear => FieldPatch::Clear,
        PatchField::Set(value) => FieldPatch::Set(map(value)),
    }
}

fn validate_title(raw: &str) -> Result<String, BoardApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(BoardApiError::bad_request(
            "empty_title",
            "Title cannot be empty.",
        ));
    }
    if trimmed.chars().count() > MAX_TITLE_CHARS {
        return Err(BoardApiError::bad_request(
            "title_too_long",
            format!("Title must be at most {MAX_TITLE_CHARS} characters."),
        ));
    }
    Ok(trimmed.to_owned())
}

fn validate_description(raw: &str) -> Result<String, BoardApiError> {
    if raw.chars().count() > MAX_DESCRIPTION_CHARS {
        return Err(BoardApiError::bad_request(
            "description_too_long",
            format!("Description must be at most {MAX_DESCRIPTION_CHARS} characters."),
        ));
    }
    Ok(raw.to_owned())
}

fn wire_to_status(wire: TaskStatusWire) -> Result<TaskStatus, BoardApiError> {
    match wire {
        TaskStatusWire::Recorded => Ok(TaskStatus::Recorded),
        TaskStatusWire::Ready => Ok(TaskStatus::Ready),
        TaskStatusWire::InProgress => Ok(TaskStatus::InProgress),
        TaskStatusWire::Done => Ok(TaskStatus::Done),
        TaskStatusWire::Unknown => Err(BoardApiError::bad_request(
            "invalid_status",
            "Status must be one of: recorded, ready, in_progress, done.",
        )),
    }
}

const fn status_to_wire(status: TaskStatus) -> TaskStatusWire {
    match status {
        TaskStatus::Recorded => TaskStatusWire::Recorded,
        TaskStatus::Ready => TaskStatusWire::Ready,
        TaskStatus::InProgress => TaskStatusWire::InProgress,
        TaskStatus::Done => TaskStatusWire::Done,
    }
}

fn milestone_to_record(milestone: Milestone) -> MilestoneRecord {
    MilestoneRecord {
        id: milestone.id.as_i64(),
        key: milestone.id.display_key(),
        project_id: milestone.project_id.into_inner(),
        title: milestone.title,
        description: milestone.description,
        created_at: milestone.created_at,
        updated_at: milestone.updated_at,
    }
}

fn task_to_record(task: Task, rank: Option<usize>) -> TaskRecord {
    let key = match (task.parent_task_id, rank) {
        (Some(parent_id), Some(pos)) => TaskId::subtask_key(parent_id, pos),
        _ => task.id.display_key(),
    };
    TaskRecord {
        id: task.id.as_i64(),
        key,
        project_id: task.project_id.into_inner(),
        parent_task_id: task.parent_task_id.map(TaskId::as_i64),
        milestone_id: task.milestone_id.map(MilestoneId::as_i64),
        title: task.title,
        description: task.description,
        status: status_to_wire(task.status),
        created_at: task.created_at,
        updated_at: task.updated_at,
        subtasks: Vec::new(),
    }
}

fn build_board_snapshot(project_id: String, board: ProjectBoard) -> BoardSnapshot {
    let task_relations = board
        .task_relations
        .into_iter()
        .map(task_relation_to_record)
        .collect();
    let milestone_dependencies = board
        .milestone_dependencies
        .into_iter()
        .map(milestone_dependency_to_record)
        .collect();
    let task_snippets = board
        .task_snippets
        .into_iter()
        .map(task_snippet_to_record)
        .collect();
    let drafts = board
        .drafts
        .into_iter()
        .map(board_draft_to_record)
        .collect();
    let mut top_level = Vec::new();
    let mut children_by_parent: HashMap<TaskId, Vec<Task>> = HashMap::new();

    for task in board.tasks {
        if let Some(parent_id) = task.parent_task_id {
            children_by_parent.entry(parent_id).or_default().push(task);
        } else {
            top_level.push(task);
        }
    }

    let mut lanes_by_id: HashMap<MilestoneId, usize> = HashMap::new();
    let mut milestones: Vec<MilestoneLane> = Vec::with_capacity(board.milestones.len());
    for milestone in board.milestones {
        let index = milestones.len();
        let _prev = lanes_by_id.insert(milestone.id, index);
        milestones.push(MilestoneLane {
            milestone: milestone_to_record(milestone),
            buckets: StatusBuckets::default(),
        });
    }

    let mut unassigned = StatusBuckets::default();

    for task in top_level {
        let subtasks = children_by_parent
            .remove(&task.id)
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .map(|(idx, child)| SubTaskRecord {
                id: child.id.as_i64(),
                key: TaskId::subtask_key(task.id, idx + 1),
                parent_task_id: task.id.as_i64(),
                project_id: child.project_id.into_inner(),
                milestone_id: child.milestone_id.map(MilestoneId::as_i64),
                title: child.title,
                description: child.description,
                status: status_to_wire(child.status),
                created_at: child.created_at,
                updated_at: child.updated_at,
            })
            .collect();

        let status = task.status;
        let milestone_id = task.milestone_id;
        let mut record = task_to_record(task, None);
        record.subtasks = subtasks;

        let buckets = milestone_id
            .and_then(|mid| lanes_by_id.get(&mid).copied())
            .and_then(|idx| milestones.get_mut(idx))
            .map_or(&mut unassigned, |lane| &mut lane.buckets);

        push_to_bucket(buckets, status, record);
    }

    BoardSnapshot {
        project_id,
        milestones,
        unassigned,
        task_relations,
        milestone_dependencies,
        task_snippets,
        drafts,
    }
}

fn push_to_bucket(buckets: &mut StatusBuckets, status: TaskStatus, record: TaskRecord) {
    match status {
        TaskStatus::Recorded => buckets.recorded.push(record),
        TaskStatus::Ready => buckets.ready.push(record),
        TaskStatus::InProgress => buckets.in_progress.push(record),
        TaskStatus::Done => buckets.done.push(record),
    }
}
