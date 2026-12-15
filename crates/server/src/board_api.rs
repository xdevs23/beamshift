// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorResponse, AuthorKindWire, BoardSnapshot, CreateMilestoneRequest, CreateTaskRequest,
    MilestoneLane, MilestoneRecord, PatchField, StatusBuckets, SubTaskRecord, TaskEvidenceKindWire,
    TaskEvidenceRecord, TaskRecord, TaskStatusWire, TaskTrackWire, UpdateMilestoneRequest,
    UpdateTaskRequest,
};
use beamshift_core::board::{
    AuthorKind, BoardStore, BoardTextRejection, FieldPatch, Milestone, MilestoneId, MilestonePatch,
    NewMilestone, NewTask, ProjectBoard, Task, TaskId, TaskPatch, TaskStatus, TaskTrack,
    validate_board_description, validate_board_title,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::board_evidence::{TaskEvidence, TaskEvidenceKind};
use beamshift_core::project::ProjectId;
use beamshift_store::{BoardTransitionError, StoreError};
use tokio::task;
use tracing::{error, warn};

use crate::board_comments_api::task_comment_to_record;
use crate::board_drafts_api::board_draft_to_record;
use crate::board_relations_api::{milestone_dependency_to_record, task_relation_to_record};
use crate::board_requests_api::task_request_to_record;
use crate::board_snippets_api::task_snippet_to_record;
use crate::draft_storage::remove_managed_draft_file;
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
            StoreError::ParentCommentNotFound { id } => Self::not_found(
                "parent_comment_not_found",
                format!("Parent comment {id} not found on this task."),
            ),
            StoreError::TaskRequestNotFound { id } => {
                Self::not_found("request_not_found", format!("Request {id} not found."))
            }
            StoreError::TaskRequestAlreadyResolved { id } => Self::conflict(
                "request_already_resolved",
                format!("Request {id} is already resolved."),
            ),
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
            StoreError::BoardTransition(refusal) => Self::from_board_transition(refusal),
            other => {
                error!(%other, "board storage operation failed");
                Self::internal("Failed to persist board change.")
            }
        }
    }

    fn from_board_transition(refusal: &BoardTransitionError) -> Self {
        let code = match refusal {
            BoardTransitionError::ParentCannotMoveToReadyWithActiveSubtasks { .. } => {
                "parent_has_active_subtasks"
            }
            BoardTransitionError::CannotNestActiveTaskUnderReadyParent { .. } => {
                "cannot_nest_active_task_under_ready_parent"
            }
            BoardTransitionError::ParentCannotCompleteWithIncompleteSubtasks { .. } => {
                "parent_has_incomplete_subtasks"
            }
            BoardTransitionError::SubtaskCannotSetRecorded { .. } => "subtask_cannot_set_recorded",
            BoardTransitionError::SubtaskMoveRequiresParentInProgress { .. } => {
                "parent_not_in_progress"
            }
            BoardTransitionError::CannotCreateSubtaskUnderParentStatus { .. }
            | BoardTransitionError::CannotNestIntoParentStatus { .. } => {
                "parent_cannot_accept_subtasks"
            }
            BoardTransitionError::SubtaskInitialStatusNotAllowed { .. } => {
                "invalid_subtask_initial_status"
            }
            BoardTransitionError::SubtaskTrackInherited { .. } => "subtask_track_inherited",
        };
        Self::conflict(code, refusal.to_string())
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
    let created =
        task::spawn_blocking(move || store.create_milestone(&input, &BoardEventActor::user()))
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
    let updated = task::spawn_blocking(move || {
        store.update_milestone(milestone_id, None, &patch, &BoardEventActor::user())
    })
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
    let status = payload.status.map(wire_to_status).transpose()?;
    let track = payload.track.map(wire_to_track).transpose()?;
    let input = NewTask {
        project_id: ProjectId::new(project_id),
        parent_task_id: payload.parent_task_id.map(TaskId::new),
        milestone_id: payload.milestone_id.map(MilestoneId::new),
        title,
        description,
        status,
        track,
    };
    let store = Arc::clone(&context.store);
    let (created, rank) = task::spawn_blocking(move || {
        let task = store.create_task(&input, None)?;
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
    let track = payload.track.map(wire_to_track).transpose()?;
    let patch = TaskPatch {
        title,
        description,
        status,
        track,
        milestone_id: map_patch_field(payload.milestone_id, MilestoneId::new),
        parent_task_id: map_patch_field(payload.parent_task_id, TaskId::new),
    };
    let store = Arc::clone(&context.store);
    let task_id = TaskId::new(id);
    let (updated, rank) = task::spawn_blocking(move || {
        let task = store.update_task(task_id, &patch, None)?;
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

    let Some(deleted_task) = deleted else {
        return Err(BoardApiError::not_found(
            "task_not_found",
            format!("Task #{id} not found."),
        ));
    };

    if !deleted_task.stored_draft_files.is_empty()
        || !deleted_task.comment_attachment_files.is_empty()
    {
        let data_dir = context.data_dir.clone();
        let board_attachments = Arc::clone(&context.board_attachments);
        let project_id = deleted_task.project_id;
        let stored_files = deleted_task.stored_draft_files;
        let comment_files = deleted_task.comment_attachment_files;
        let cleanup = task::spawn_blocking(move || {
            for stored_file in &stored_files {
                remove_managed_draft_file(&data_dir, &project_id, stored_file);
            }
            board_attachments.remove_committed_files(&project_id, &comment_files);
        })
        .await;
        if let Err(err) = cleanup {
            warn!(%err, task_id = id, "task file cleanup task failed");
        }
    }

    Ok(StatusCode::NO_CONTENT)
}

fn map_patch_field<T, U>(field: PatchField<T>, map: impl FnOnce(T) -> U) -> FieldPatch<U> {
    match field {
        PatchField::Unchanged => FieldPatch::Unchanged,
        PatchField::Clear => FieldPatch::Clear,
        PatchField::Set(value) => FieldPatch::Set(map(value)),
    }
}

fn validate_title(raw: &str) -> Result<String, BoardApiError> {
    validate_board_title(raw).map_err(|err| match err {
        BoardTextRejection::Empty => {
            BoardApiError::bad_request("empty_title", "Title cannot be empty.")
        }
        BoardTextRejection::TooLong { max_chars } => BoardApiError::bad_request(
            "title_too_long",
            format!("Title must be at most {max_chars} characters."),
        ),
    })
}

fn validate_description(raw: &str) -> Result<String, BoardApiError> {
    validate_board_description(raw).map_err(|err| match err {
        BoardTextRejection::Empty => {
            BoardApiError::bad_request("empty_description", "Description cannot be empty.")
        }
        BoardTextRejection::TooLong { max_chars } => BoardApiError::bad_request(
            "description_too_long",
            format!("Description must be at most {max_chars} characters."),
        ),
    })
}

fn wire_to_status(wire: TaskStatusWire) -> Result<TaskStatus, BoardApiError> {
    match wire {
        TaskStatusWire::Recorded => Ok(TaskStatus::Recorded),
        TaskStatusWire::Ready => Ok(TaskStatus::Ready),
        TaskStatusWire::InProgress => Ok(TaskStatus::InProgress),
        TaskStatusWire::InReview => Ok(TaskStatus::InReview),
        TaskStatusWire::Done => Ok(TaskStatus::Done),
        TaskStatusWire::Unknown => Err(BoardApiError::bad_request(
            "invalid_status",
            "Status must be one of: recorded, ready, in_progress, in_review, done.",
        )),
    }
}

const fn status_to_wire(status: TaskStatus) -> TaskStatusWire {
    match status {
        TaskStatus::Recorded => TaskStatusWire::Recorded,
        TaskStatus::Ready => TaskStatusWire::Ready,
        TaskStatus::InProgress => TaskStatusWire::InProgress,
        TaskStatus::InReview => TaskStatusWire::InReview,
        TaskStatus::Done => TaskStatusWire::Done,
    }
}

fn wire_to_track(wire: TaskTrackWire) -> Result<TaskTrack, BoardApiError> {
    match wire {
        TaskTrackWire::Manual => Ok(TaskTrack::Manual),
        TaskTrackWire::Orchestrated => Ok(TaskTrack::Orchestrated),
        TaskTrackWire::Unknown => Err(BoardApiError::bad_request(
            "invalid_track",
            "Track must be one of: manual, orchestrated.",
        )),
    }
}

const fn track_to_wire(track: TaskTrack) -> TaskTrackWire {
    match track {
        TaskTrack::Manual => TaskTrackWire::Manual,
        TaskTrack::Orchestrated => TaskTrackWire::Orchestrated,
    }
}

pub(crate) const fn author_kind_to_wire(kind: AuthorKind) -> AuthorKindWire {
    match kind {
        AuthorKind::User => AuthorKindWire::User,
        AuthorKind::Agent => AuthorKindWire::Agent,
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
    let key = task.display_key_with_rank(rank);
    TaskRecord {
        id: task.id.as_i64(),
        key,
        project_id: task.project_id.into_inner(),
        parent_task_id: task.parent_task_id.map(TaskId::as_i64),
        milestone_id: task.milestone_id.map(MilestoneId::as_i64),
        title: task.title,
        description: task.description,
        status: status_to_wire(task.status),
        stored_status: task.stored_status.map(status_to_wire),
        paused_by_parent: task.paused_by_parent,
        track: track_to_wire(task.track),
        created_at: task.created_at,
        updated_at: task.updated_at,
        subtasks: Vec::new(),
    }
}

fn subtask_to_record(parent_id: TaskId, rank: usize, child: Task) -> SubTaskRecord {
    SubTaskRecord {
        id: child.id.as_i64(),
        key: TaskId::subtask_key(parent_id, rank),
        parent_task_id: parent_id.as_i64(),
        project_id: child.project_id.into_inner(),
        milestone_id: child.milestone_id.map(MilestoneId::as_i64),
        title: child.title,
        description: child.description,
        status: status_to_wire(child.status),
        stored_status: child.stored_status.map(status_to_wire),
        paused_by_parent: child.paused_by_parent,
        track: track_to_wire(child.track),
        created_at: child.created_at,
        updated_at: child.updated_at,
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
    let comments = board
        .comments
        .into_iter()
        .map(task_comment_to_record)
        .collect();
    let evidence = board
        .evidence
        .into_iter()
        .map(task_evidence_to_record)
        .collect();
    let requests = board
        .requests
        .into_iter()
        .map(task_request_to_record)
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
            .map(|(idx, child)| subtask_to_record(task.id, idx + 1, child))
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
        comments,
        evidence,
        requests,
    }
}

fn push_to_bucket(buckets: &mut StatusBuckets, status: TaskStatus, record: TaskRecord) {
    match status {
        TaskStatus::Recorded => buckets.recorded.push(record),
        TaskStatus::Ready => buckets.ready.push(record),
        TaskStatus::InProgress => buckets.in_progress.push(record),
        TaskStatus::InReview => buckets.in_review.push(record),
        TaskStatus::Done => buckets.done.push(record),
    }
}

fn task_evidence_to_record(evidence: TaskEvidence) -> TaskEvidenceRecord {
    TaskEvidenceRecord {
        id: evidence.id.as_i64(),
        task_id: evidence.task_id.as_i64(),
        kind: evidence_kind_to_wire(evidence.kind),
        title: evidence.title,
        summary: evidence.summary,
        reference: evidence.reference,
        author_kind: author_kind_to_wire(evidence.author.kind()),
        author_label: evidence.author.label().to_owned(),
        created_at: evidence.created_at,
        updated_at: evidence.updated_at,
    }
}

const fn evidence_kind_to_wire(kind: TaskEvidenceKind) -> TaskEvidenceKindWire {
    match kind {
        TaskEvidenceKind::Command => TaskEvidenceKindWire::Command,
        TaskEvidenceKind::File => TaskEvidenceKindWire::File,
        TaskEvidenceKind::Link => TaskEvidenceKindWire::Link,
        TaskEvidenceKind::Note => TaskEvidenceKindWire::Note,
    }
}

#[cfg(test)]
mod tests {
    use axum::http::StatusCode;
    use beamshift_contracts::TaskStatusWire;
    use beamshift_core::board::{ProjectBoard, Task, TaskId, TaskStatus, TaskTrack};
    use beamshift_core::project::ProjectId;
    use beamshift_store::{BoardTransitionError, StoreError};

    use super::{BoardApiError, build_board_snapshot};

    #[test]
    fn board_transition_errors_map_to_http_409_conflict() {
        let cases = [
            (
                BoardTransitionError::ParentCannotMoveToReadyWithActiveSubtasks {
                    task_id: TaskId::new(1),
                    active_count: 1,
                },
                "parent_has_active_subtasks",
            ),
            (
                BoardTransitionError::ParentCannotCompleteWithIncompleteSubtasks {
                    task_id: TaskId::new(1),
                    target_status: TaskStatus::Done,
                    incomplete_count: 2,
                },
                "parent_has_incomplete_subtasks",
            ),
            (
                BoardTransitionError::SubtaskCannotSetRecorded {
                    task_id: TaskId::new(2),
                },
                "subtask_cannot_set_recorded",
            ),
            (
                BoardTransitionError::SubtaskMoveRequiresParentInProgress {
                    task_id: TaskId::new(2),
                    parent_task_id: TaskId::new(1),
                    parent_status: TaskStatus::Recorded,
                },
                "parent_not_in_progress",
            ),
            (
                BoardTransitionError::CannotCreateSubtaskUnderParentStatus {
                    parent_task_id: TaskId::new(1),
                    parent_status: TaskStatus::InReview,
                },
                "parent_cannot_accept_subtasks",
            ),
            (
                BoardTransitionError::SubtaskInitialStatusNotAllowed {
                    status: TaskStatus::InProgress,
                },
                "invalid_subtask_initial_status",
            ),
            (
                BoardTransitionError::CannotNestIntoParentStatus {
                    task_id: TaskId::new(3),
                    parent_task_id: TaskId::new(1),
                    parent_status: TaskStatus::Done,
                },
                "parent_cannot_accept_subtasks",
            ),
            (
                BoardTransitionError::CannotNestActiveTaskUnderReadyParent {
                    task_id: TaskId::new(3),
                    parent_task_id: TaskId::new(1),
                    task_status: TaskStatus::InProgress,
                },
                "cannot_nest_active_task_under_ready_parent",
            ),
            (
                BoardTransitionError::SubtaskTrackInherited {
                    task_id: None,
                    parent_task_id: TaskId::new(1),
                    parent_track: TaskTrack::Orchestrated,
                },
                "subtask_track_inherited",
            ),
            (
                BoardTransitionError::SubtaskTrackInherited {
                    task_id: Some(TaskId::new(2)),
                    parent_task_id: TaskId::new(1),
                    parent_track: TaskTrack::Manual,
                },
                "subtask_track_inherited",
            ),
        ];

        for (refusal, expected_code) in cases {
            let api_error = BoardApiError::from_store(&StoreError::BoardTransition(refusal));
            assert_eq!(api_error.status, StatusCode::CONFLICT);
            assert_eq!(api_error.code, expected_code);
            assert!(!api_error.message.is_empty());
        }
    }

    #[test]
    fn board_snapshot_exposes_effective_stored_and_paused_status() {
        let project_id = ProjectId::new("proj-snap");
        let board = ProjectBoard {
            latest_cursor: 0,
            milestones: Vec::new(),
            tasks: vec![
                Task {
                    id: TaskId::new(1),
                    project_id: project_id.clone(),
                    parent_task_id: None,
                    milestone_id: None,
                    title: String::from("Shelved Parent"),
                    description: String::new(),
                    status: TaskStatus::Recorded,
                    stored_status: Some(TaskStatus::Recorded),
                    paused_by_parent: false,
                    track: TaskTrack::Manual,
                    created_at: 1,
                    updated_at: 1,
                },
                Task {
                    id: TaskId::new(2),
                    project_id: project_id.clone(),
                    parent_task_id: Some(TaskId::new(1)),
                    milestone_id: None,
                    title: String::from("Paused Subtask"),
                    description: String::new(),
                    status: TaskStatus::Recorded,
                    stored_status: Some(TaskStatus::InProgress),
                    paused_by_parent: true,
                    track: TaskTrack::Manual,
                    created_at: 2,
                    updated_at: 2,
                },
            ],
            task_relations: Vec::new(),
            milestone_dependencies: Vec::new(),
            task_snippets: Vec::new(),
            drafts: Vec::new(),
            comments: Vec::new(),
            evidence: Vec::new(),
            requests: Vec::new(),
        };

        let snapshot = build_board_snapshot(project_id.into_inner(), board);
        assert_eq!(snapshot.unassigned.recorded.len(), 1);
        let parent = &snapshot.unassigned.recorded[0];
        assert_eq!(parent.status, TaskStatusWire::Recorded);
        assert_eq!(parent.stored_status, Some(TaskStatusWire::Recorded));
        assert!(!parent.paused_by_parent);
        assert_eq!(parent.subtasks.len(), 1);
        let child = &parent.subtasks[0];
        assert_eq!(child.status, TaskStatusWire::Recorded);
        assert_eq!(child.stored_status, Some(TaskStatusWire::InProgress));
        assert!(child.paused_by_parent);
    }
}
