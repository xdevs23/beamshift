// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorResponse, AuthorKindWire, BoardSnapshot, ConversationKindWire, CreateMilestoneRequest,
    CreateTaskRequest, MilestoneLane, MilestoneRecord, PatchField, ProjectSessionMutexDto,
    StatusBuckets, SubTaskRecord, TaskCheckoutDto, TaskClaimDto, TaskCreatorConversationDto,
    TaskCreatorDto, TaskEvidenceKindWire, TaskEvidenceRecord, TaskRecord, TaskStatusWire,
    TaskTrackWire, TaskTypeWire, UpdateMilestoneRequest, UpdateTaskRequest,
};
use beamshift_core::access::{AccessLinkId, Permission};
use beamshift_core::board::{
    AuthorKind, BoardStore, BoardTextRejection, FieldPatch, Milestone, MilestoneId, MilestonePatch,
    NewMilestone, NewTask, ProjectBoard, Task, TaskId, TaskPatch, TaskStatus, TaskTrack, TaskType,
    TitlePolicy, derive_effective_status, validate_board_description,
    validate_board_title_with_policy,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::board_evidence::{TaskEvidence, TaskEvidenceKind};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationId, ConversationKind};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_core::server_draft::{DraftScopeKind, ServerDraftStore};
use beamshift_core::task_checkout::TaskCheckoutStore;
use beamshift_core::task_claim::ClaimRevocationReason;
use beamshift_store::{BoardTransitionError, ForceReleaseTaskClaimInput, SqliteStore, StoreError};
use serde::Deserialize;
use tokio::task;
use tracing::{error, warn};

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::board_comments_api::task_comment_to_record;
use crate::board_drafts_api::board_draft_to_record;
use crate::board_relations_api::{milestone_dependency_to_record, task_relation_to_record};
use crate::board_requests_api::task_request_to_record;
use crate::board_snippets_api::task_snippet_to_record;
use crate::routes::ServerContext;
use crate::session_mutex::evaluate_project_session_mutex_dto;
use crate::task_claims::{ClaimRuntime, build_claim_dto, build_project_claim_dtos};
use crate::task_sessions::{
    build_project_task_checkout_dtos, cleanup_idle_task_checkouts_after_delete,
};

pub struct BoardApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl From<ApiError> for BoardApiError {
    fn from(err: ApiError) -> Self {
        Self {
            status: err.status_code(),
            code: err.error_code(),
            message: err.message().to_owned(),
        }
    }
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

    pub(crate) fn forbidden(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            status: StatusCode::FORBIDDEN,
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
            StoreError::DraftSuperseded { .. } => Self::conflict(
                "draft_superseded",
                "A newer revision replaced this draft. Open the latest revision to review it.",
            ),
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
            StoreError::TaskClaimConflict(conflict) => {
                Self::conflict(conflict.code(), conflict.to_string())
            }
            other => {
                error!(
                    error = %other,
                    cause = other.source().map(tracing::field::display),
                    "board storage operation failed"
                );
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
            Json(ApiErrorResponse::new(self.code, self.message)),
        )
            .into_response()
    }
}

pub(crate) async fn require_board_entity_access(
    store: &Arc<SqliteStore>,
    session: &AuthenticatedSession,
    permission: Permission,
    lookup: impl FnOnce(&SqliteStore) -> Result<Option<ProjectId>, StoreError> + Send + 'static,
    missing: impl FnOnce() -> BoardApiError,
) -> Result<(), BoardApiError> {
    require_board_entity_project(store, session, permission, lookup, missing)
        .await
        .map(|_| ())
}

pub(crate) async fn require_board_entity_project(
    store: &Arc<SqliteStore>,
    session: &AuthenticatedSession,
    permission: Permission,
    lookup: impl FnOnce(&SqliteStore) -> Result<Option<ProjectId>, StoreError> + Send + 'static,
    missing: impl FnOnce() -> BoardApiError,
) -> Result<ProjectId, BoardApiError> {
    let store = Arc::clone(store);
    let project_id = task::spawn_blocking(move || lookup(&store))
        .await
        .map_err(|_| BoardApiError::internal("Storage task failed."))?
        .map_err(|err| BoardApiError::from_store(&err))?;
    match project_id {
        Some(pid) => {
            session
                .require_project(permission, &pid)
                .map_err(|_| missing())?;
            Ok(pid)
        }
        None => Err(missing()),
    }
}

pub async fn get_board(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
) -> Result<Json<BoardSnapshot>, BoardApiError> {
    let pid = ProjectId::new(project_id.clone());
    session
        .require_project(Permission::ProjectBoardRead, &pid)
        .map_err(BoardApiError::from)?;
    let visibility = TaskCreatorVisibility::for_session(&session, &pid);
    let store = Arc::clone(&context.store);
    let (project, board, claims, checkouts_by_task, creator_titles) =
        task::spawn_blocking(move || {
            let project = store
                .get_explicit_project(&pid)
                .map_err(|err| BoardApiError::from_store(&err))?
                .ok_or_else(|| {
                    BoardApiError::not_found("project_not_found", "Project not found.")
                })?;
            let board = store
                .load_board(&pid)
                .map_err(|err| BoardApiError::from_store(&err))?;
            let claims = store
                .list_project_claims(&pid)
                .map_err(|err| BoardApiError::from_store(&err))?;
            let checkouts_by_task =
                build_project_task_checkout_dtos(&store, &project).map_err(BoardApiError::from)?;
            let creator_titles =
                resolve_creator_titles_for_tasks(&store, &pid, &board.tasks, visibility)?;
            Ok::<_, BoardApiError>((project, board, claims, checkouts_by_task, creator_titles))
        })
        .await
        .map_err(|_| BoardApiError::internal("Storage task failed."))??;

    let runtime = ClaimRuntime::from_context(&context);
    let claims_by_task = build_project_claim_dtos(&runtime, &claims).await;
    let session_mutex = evaluate_project_session_mutex_dto(&context, &project).await;
    Ok(Json(build_board_snapshot_full(
        project_id,
        board,
        claims_by_task,
        checkouts_by_task,
        session_mutex,
        &TaskCreatorResolver::new(visibility, creator_titles),
    )))
}

pub async fn create_milestone(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateMilestoneRequest>,
) -> Result<(StatusCode, Json<MilestoneRecord>), BoardApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectBoardWrite, &pid)
        .map_err(BoardApiError::from)?;
    let title = validate_title(&payload.title, TitlePolicy::Required)?;
    let description = validate_description(&payload.description)?;
    let input = NewMilestone {
        project_id: pid,
        title,
        description,
    };
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let created = task::spawn_blocking(move || store.create_milestone(&input, &actor))
        .await
        .map_err(|_| BoardApiError::internal("Storage task failed."))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((StatusCode::CREATED, Json(milestone_to_record(created))))
}

pub async fn update_milestone(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateMilestoneRequest>,
) -> Result<Json<MilestoneRecord>, BoardApiError> {
    let milestone_id = MilestoneId::new(id);
    require_board_entity_access(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.milestone_project_id(milestone_id),
        || BoardApiError::not_found("milestone_not_found", format!("Milestone M{id} not found.")),
    )
    .await?;
    let title = payload
        .title
        .as_deref()
        .map(|raw| validate_title(raw, TitlePolicy::Required))
        .transpose()?;
    let description = payload
        .description
        .as_deref()
        .map(validate_description)
        .transpose()?;
    let patch = MilestonePatch { title, description };
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let updated =
        task::spawn_blocking(move || store.update_milestone(milestone_id, None, &patch, &actor))
            .await
            .map_err(|_| BoardApiError::internal("Storage task failed."))?
            .map_err(|err| BoardApiError::from_store(&err))?;

    Ok(Json(milestone_to_record(updated)))
}

pub async fn delete_milestone(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let milestone_id = MilestoneId::new(id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.milestone_project_id(milestone_id),
        || BoardApiError::not_found("milestone_not_found", format!("Milestone M{id} not found.")),
    )
    .await?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let pid_for_delete = project_id.clone();
    let (deleted, deleted_drafts) = task::spawn_blocking(move || {
        let deleted = store
            .delete_milestone_as(milestone_id, &actor)
            .map_err(|err| BoardApiError::from_store(&err))?;
        let deleted_drafts = if deleted {
            let targets = vec![format!("milestone:{id}")];
            match store.delete_drafts_matching(
                Some(&pid_for_delete),
                DraftScopeKind::BoardTask,
                &targets,
                &[],
            ) {
                Ok(count) => count > 0,
                Err(err) => {
                    warn!(
                        %err,
                        project_id = pid_for_delete.as_str(),
                        milestone_id = id,
                        "failed to clean up milestone draft after milestone deletion"
                    );
                    false
                }
            }
        } else {
            false
        };
        Ok::<_, BoardApiError>((deleted, deleted_drafts))
    })
    .await
    .map_err(|_| BoardApiError::internal("Storage task failed."))??;

    if deleted {
        context.bus.push(ChangeSignal::for_project(
            ChangeTopic::Board,
            project_id.clone(),
        ));
        if deleted_drafts {
            context.bus.push(ChangeSignal::for_project(
                ChangeTopic::BoardDrafts,
                project_id,
            ));
        }
        Ok(StatusCode::NO_CONTENT)
    } else {
        Err(BoardApiError::not_found(
            "milestone_not_found",
            format!("Milestone M{id} not found."),
        ))
    }
}

pub async fn create_task(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateTaskRequest>,
) -> Result<(StatusCode, Json<TaskRecord>), BoardApiError> {
    let pid = ProjectId::new(project_id.clone());
    session
        .require_project(Permission::ProjectBoardWrite, &pid)
        .map_err(BoardApiError::from)?;
    let input = prepare_new_task(project_id, &payload)?;
    if input.parent_task_id.is_none()
        && input.status.unwrap_or(TaskStatus::Recorded) != TaskStatus::Recorded
        && !session.allows_project(Permission::ProjectBoardDecide, &pid)
    {
        return Err(BoardApiError::forbidden(
            "forbidden",
            "Creating a top-level task outside recorded requires project.board.decide.",
        ));
    }
    let visibility = TaskCreatorVisibility::for_session(&session, &pid);
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let (created, creator_titles) = task::spawn_blocking(move || {
        let created = store
            .create_task_as(&input, &actor)
            .map_err(|err| BoardApiError::from_store(&err))?;
        let creator_titles = resolve_creator_titles_for_tasks(
            &store,
            &created.project_id,
            std::slice::from_ref(&created),
            visibility,
        )?;
        Ok::<_, BoardApiError>((created, creator_titles))
    })
    .await
    .map_err(|_| BoardApiError::internal("Storage task failed."))??;

    let creator = TaskCreatorResolver::new(visibility, creator_titles).resolve(&created);
    Ok((StatusCode::CREATED, Json(task_to_record(created, creator))))
}

pub async fn update_task(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Json(payload): Json<UpdateTaskRequest>,
) -> Result<Json<TaskRecord>, BoardApiError> {
    let task_id = TaskId::new(id);
    require_board_entity_access(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_project_id(task_id),
        || BoardApiError::not_found("task_not_found", format!("Task #{id} not found.")),
    )
    .await?;
    let patch = prepare_task_patch(&payload)?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let permissions = Arc::clone(&session.permissions);
    let store = Arc::clone(&context.store);
    let (updated, claim, checkout, creator) = task::spawn_blocking(move || {
        let existing = store
            .get_task(task_id)
            .map_err(|err| BoardApiError::from_store(&err))?
            .ok_or_else(|| {
                BoardApiError::not_found("task_not_found", format!("Task #{id} not found."))
            })?;
        if requires_board_decide(&existing, &patch)
            && !permissions.allows_project(Permission::ProjectBoardDecide, &existing.project_id)
        {
            return Err(BoardApiError::forbidden(
                "forbidden",
                "This task status transition requires project.board.decide.",
            ));
        }
        let updated = store
            .update_task_as(task_id, &patch, &actor)
            .map_err(|err| BoardApiError::from_store(&err))?;
        let claim = store
            .get_task_claim(task_id)
            .map_err(|err| BoardApiError::from_store(&err))?;
        let checkout = if let Some(project) = store
            .get_project(&updated.project_id)
            .map_err(|err| BoardApiError::from_store(&err))?
        {
            build_project_task_checkout_dtos(&store, &project)
                .map_err(BoardApiError::from)?
                .remove(&task_id)
        } else {
            None
        };
        let visibility = TaskCreatorVisibility {
            can_read_manager: permissions
                .allows_project(Permission::ProjectManagerRead, &updated.project_id),
            can_read_coding: permissions
                .allows_project(Permission::ProjectVmRead, &updated.project_id),
        };
        let creator_titles = resolve_creator_titles_for_tasks(
            &store,
            &updated.project_id,
            std::slice::from_ref(&updated),
            visibility,
        )?;
        let creator = TaskCreatorResolver::new(visibility, creator_titles).resolve(&updated);
        Ok::<_, BoardApiError>((updated, claim, checkout, creator))
    })
    .await
    .map_err(|_| BoardApiError::internal("Storage task failed."))??;

    let claim_dto = match claim {
        Some(active) => {
            let runtime = ClaimRuntime::from_context(&context);
            Some(build_claim_dto(&runtime, &active).await)
        }
        None => None,
    };
    let mut record = task_to_record(updated, creator);
    record.claim = claim_dto;
    record.checkout = checkout;
    Ok(Json(record))
}

pub async fn force_release_task_claim(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let task_id = TaskId::new(id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_project_id(task_id),
        || BoardApiError::not_found("task_not_found", format!("Task #{id} not found.")),
    )
    .await?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let pid_for_release = project_id.clone();
    let released = task::spawn_blocking(move || {
        store.force_release_task_claim(&ForceReleaseTaskClaimInput {
            project_id: pid_for_release,
            task_id,
            reason: ClaimRevocationReason::ForceReleased,
            new_owner_label: None,
            return_to_ready: false,
            expected_holder: None,
            write_guard: None,
            actor,
        })
    })
    .await
    .map_err(|_| BoardApiError::internal("Storage task failed."))?
    .map_err(|err| BoardApiError::from_store(&err))?;

    if released.is_some() {
        context
            .bus
            .push(ChangeSignal::for_project(ChangeTopic::Board, project_id));
    }
    Ok(StatusCode::NO_CONTENT)
}

fn requires_board_decide(existing: &Task, patch: &TaskPatch) -> bool {
    if existing.parent_task_id.is_none() {
        return patch.status.is_some_and(|next_status| {
            next_status != existing.status
                && (matches!(existing.status, TaskStatus::Recorded | TaskStatus::Done)
                    || matches!(next_status, TaskStatus::Recorded | TaskStatus::Done))
        });
    }
    if matches!(patch.parent_task_id, FieldPatch::Clear) {
        let resulting_status = patch
            .status
            .unwrap_or_else(|| derive_effective_status(existing.stored_status, None));
        return resulting_status != TaskStatus::Recorded;
    }
    false
}

fn prepare_new_task(
    project_id: String,
    payload: &CreateTaskRequest,
) -> Result<NewTask, BoardApiError> {
    let title = validate_title(&payload.title, TitlePolicy::AllowEmpty)?;
    let description = validate_description(&payload.description)?;
    let status = payload.status.map(wire_to_status).transpose()?;
    let track = payload.track.map(wire_to_track).transpose()?;
    let task_type = payload.task_type.map(wire_to_task_type).transpose()?;
    Ok(NewTask {
        project_id: ProjectId::new(project_id),
        parent_task_id: payload.parent_task_id.map(TaskId::new),
        milestone_id: payload.milestone_id.map(MilestoneId::new),
        title,
        description,
        status,
        track,
        task_type,
    })
}

fn prepare_task_patch(payload: &UpdateTaskRequest) -> Result<TaskPatch, BoardApiError> {
    let title = payload
        .title
        .as_deref()
        .map(|raw| validate_title(raw, TitlePolicy::AllowEmpty))
        .transpose()?;
    let description = payload
        .description
        .as_deref()
        .map(validate_description)
        .transpose()?;
    let status = payload.status.map(wire_to_status).transpose()?;
    let track = payload.track.map(wire_to_track).transpose()?;
    let task_type = payload.task_type.map(wire_to_task_type).transpose()?;
    Ok(TaskPatch {
        title,
        description,
        status,
        track,
        task_type,
        milestone_id: map_patch_field(payload.milestone_id, MilestoneId::new),
        parent_task_id: map_patch_field(payload.parent_task_id, TaskId::new),
    })
}

#[derive(Debug, Default, Deserialize)]
pub struct DeleteTaskQuery {
    pub delete_files: Option<u8>,
}

pub async fn delete_task(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
    Query(query): Query<DeleteTaskQuery>,
) -> Result<StatusCode, BoardApiError> {
    let delete_files = query.delete_files.unwrap_or(0) != 0;
    let task_id = TaskId::new(id);
    let owner_project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_project_id(task_id),
        || BoardApiError::not_found("task_not_found", format!("Task #{id} not found.")),
    )
    .await?;
    let lifecycle_guard = context.project_lifecycle_lock.lock().await;
    let task_ids = ensure_tasks_unclaimed_for_delete(&context, &owner_project_id, task_id).await?;

    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let pid_for_delete = owner_project_id.clone();
    let (deleted, deleted_drafts, deleted_checkouts) = task::spawn_blocking(move || {
        let mut checkouts = Vec::new();
        for &tid in &task_ids {
            if let Some(tc) = store
                .get_task_checkout(TaskId::new(tid))
                .map_err(|err| BoardApiError::from_store(&err))?
            {
                checkouts.push(tc);
            }
        }
        let deleted = store
            .delete_task_as(task_id, &actor)
            .map_err(|err| BoardApiError::from_store(&err))?;
        let deleted_drafts = if deleted {
            cleanup_deleted_task_drafts(&store, &pid_for_delete, &task_ids)
        } else {
            false
        };
        Ok::<_, BoardApiError>((deleted, deleted_drafts, checkouts))
    })
    .await
    .map_err(|_| BoardApiError::internal("Storage task failed."))??;

    if !deleted {
        return Err(BoardApiError::not_found(
            "task_not_found",
            format!("Task #{id} not found."),
        ));
    }

    cleanup_idle_task_checkouts_after_delete(
        &context,
        &owner_project_id,
        deleted_checkouts,
        delete_files,
        &lifecycle_guard,
    )
    .await;
    drop(lifecycle_guard);

    context.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        owner_project_id.clone(),
    ));
    if deleted_drafts {
        context.bus.push(ChangeSignal::for_project(
            ChangeTopic::BoardDrafts,
            owner_project_id,
        ));
    }
    Ok(StatusCode::NO_CONTENT)
}

async fn ensure_tasks_unclaimed_for_delete(
    context: &ServerContext,
    project_id: &ProjectId,
    task_id: TaskId,
) -> Result<Vec<i64>, BoardApiError> {
    let store_for_claims = Arc::clone(&context.store);
    let pid_for_claims = project_id.clone();
    let (task_ids, existing_claims) = task::spawn_blocking(move || {
        let task_ids = collect_deleted_task_ids(&store_for_claims, &pid_for_claims, task_id)?;
        let mut claims = Vec::new();
        for &tid in &task_ids {
            if let Some(claim) = store_for_claims
                .get_task_claim(TaskId::new(tid))
                .map_err(|err| BoardApiError::from_store(&err))?
            {
                claims.push(claim);
            }
        }
        Ok::<_, BoardApiError>((task_ids, claims))
    })
    .await
    .map_err(|_| BoardApiError::internal("Storage task failed."))??;

    if !existing_claims.is_empty() {
        let runtime = ClaimRuntime::from_context(context);
        let subjects: Vec<_> = existing_claims
            .iter()
            .map(|claim| claim.owner_subject.clone())
            .collect();
        let liveness_map = runtime.liveness.probe_subjects(&subjects).await;
        if let Some(active) = existing_claims.iter().find(|claim| {
            liveness_map
                .get(&claim.owner_subject)
                .copied()
                .unwrap_or(beamshift_core::task_claim::SubjectLiveness::Unknown)
                .is_alive_or_unknown()
        }) {
            return Err(BoardApiError::conflict(
                "task_claimed",
                format!(
                    "Task #{} is currently claimed by {}. Stop or release the session before deleting it.",
                    active.task_id.as_i64(),
                    active.owner_label
                ),
            ));
        }
    }
    Ok(task_ids)
}

fn collect_deleted_task_ids(
    store: &SqliteStore,
    project_id: &ProjectId,
    task_id: TaskId,
) -> Result<Vec<i64>, BoardApiError> {
    let board = store
        .load_board(project_id)
        .map_err(|err| BoardApiError::from_store(&err))?;
    let mut ids = vec![task_id.as_i64()];
    let mut cursor = 0_usize;
    while cursor < ids.len() {
        let current = TaskId::new(ids[cursor]);
        cursor += 1;
        for task in &board.tasks {
            if task.parent_task_id == Some(current) && !ids.contains(&task.id.as_i64()) {
                ids.push(task.id.as_i64());
            }
        }
    }
    Ok(ids)
}

fn cleanup_deleted_task_drafts(
    store: &SqliteStore,
    project_id: &ProjectId,
    task_ids: &[i64],
) -> bool {
    let mut task_targets = Vec::with_capacity(task_ids.len() * 3);
    let mut comment_targets = Vec::with_capacity(task_ids.len());
    let mut comment_prefixes = Vec::with_capacity(task_ids.len());
    for &tid in task_ids {
        task_targets.push(tid.to_string());
        task_targets.push(format!("task:{tid}:title"));
        task_targets.push(format!("task:{tid}:description"));
        comment_targets.push(format!("task:{tid}"));
        comment_prefixes.push(format!("task:{tid}:reply:"));
    }
    let deleted_task_drafts = match store.delete_drafts_matching(
        Some(project_id),
        DraftScopeKind::BoardTask,
        &task_targets,
        &[],
    ) {
        Ok(count) => count,
        Err(err) => {
            warn!(
                %err,
                project_id = project_id.as_str(),
                "failed to clean up board task drafts after task deletion"
            );
            0
        }
    };
    let deleted_comment_drafts = match store.delete_drafts_matching(
        Some(project_id),
        DraftScopeKind::BoardComment,
        &comment_targets,
        &comment_prefixes,
    ) {
        Ok(count) => count,
        Err(err) => {
            warn!(
                %err,
                project_id = project_id.as_str(),
                "failed to clean up board comment drafts after task deletion"
            );
            0
        }
    };
    deleted_task_drafts > 0 || deleted_comment_drafts > 0
}

fn map_patch_field<T, U>(field: PatchField<T>, map: impl FnOnce(T) -> U) -> FieldPatch<U> {
    match field {
        PatchField::Unchanged => FieldPatch::Unchanged,
        PatchField::Clear => FieldPatch::Clear,
        PatchField::Set(value) => FieldPatch::Set(map(value)),
    }
}

fn validate_title(raw: &str, policy: TitlePolicy) -> Result<String, BoardApiError> {
    validate_board_title_with_policy(raw, policy).map_err(|err| match err {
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

fn wire_to_task_type(wire: TaskTypeWire) -> Result<TaskType, BoardApiError> {
    match wire {
        TaskTypeWire::Bug => Ok(TaskType::Bug),
        TaskTypeWire::Feature => Ok(TaskType::Feature),
        TaskTypeWire::Todo => Ok(TaskType::Todo),
        TaskTypeWire::Chore => Ok(TaskType::Chore),
        TaskTypeWire::Research => Ok(TaskType::Research),
        TaskTypeWire::Unknown => {
            let allowed = TaskType::ALL
                .iter()
                .map(|kind| kind.as_str())
                .collect::<Vec<_>>()
                .join(", ");
            Err(BoardApiError::bad_request(
                "invalid_task_type",
                format!("Task type must be one of: {allowed}."),
            ))
        }
    }
}

const fn task_type_to_wire(task_type: TaskType) -> TaskTypeWire {
    match task_type {
        TaskType::Bug => TaskTypeWire::Bug,
        TaskType::Feature => TaskTypeWire::Feature,
        TaskType::Todo => TaskTypeWire::Todo,
        TaskType::Chore => TaskTypeWire::Chore,
        TaskType::Research => TaskTypeWire::Research,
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

#[derive(Clone, Copy, Default)]
struct TaskCreatorVisibility {
    can_read_manager: bool,
    can_read_coding: bool,
}

impl TaskCreatorVisibility {
    fn for_session(session: &AuthenticatedSession, project_id: &ProjectId) -> Self {
        Self {
            can_read_manager: session.allows_project(Permission::ProjectManagerRead, project_id),
            can_read_coding: session.allows_project(Permission::ProjectVmRead, project_id),
        }
    }

    const fn allows_conversation(self, kind: ConversationKind) -> bool {
        match kind {
            ConversationKind::Manager => self.can_read_manager,
            ConversationKind::Coding => self.can_read_coding,
            ConversationKind::Subagent | ConversationKind::Scratch => false,
        }
    }
}

struct TaskCreatorResolver {
    visibility: TaskCreatorVisibility,
    conversation_titles: HashMap<ConversationId, Option<String>>,
}

impl TaskCreatorResolver {
    const fn new(
        visibility: TaskCreatorVisibility,
        conversation_titles: HashMap<ConversationId, Option<String>>,
    ) -> Self {
        Self {
            visibility,
            conversation_titles,
        }
    }

    fn resolve(&self, task: &Task) -> Option<TaskCreatorDto> {
        let creator = task.created_by.as_ref()?;
        let conversation = creator.conversation.and_then(|conv| {
            if !self.visibility.allows_conversation(conv.kind()) {
                return None;
            }
            let (title, available) = match self.conversation_titles.get(&conv.id()) {
                Some(live_title) => (live_title.clone(), true),
                None => (None, false),
            };
            Some(TaskCreatorConversationDto {
                conversation_id: conv.id().as_i64(),
                kind: conversation_kind_to_wire(conv.kind()),
                title,
                available,
            })
        });
        Some(TaskCreatorDto {
            author_kind: author_kind_to_wire(creator.author.kind()),
            author_label: creator.author.label().to_owned(),
            actor_link_id: task.actor_link_id.map(AccessLinkId::as_i64),
            actor_link_label: task.actor_link_label.clone(),
            conversation,
        })
    }
}

const fn conversation_kind_to_wire(kind: ConversationKind) -> ConversationKindWire {
    match kind {
        ConversationKind::Manager => ConversationKindWire::Manager,
        ConversationKind::Coding => ConversationKindWire::Coding,
        ConversationKind::Subagent => ConversationKindWire::Subagent,
        ConversationKind::Scratch => ConversationKindWire::Scratch,
    }
}

fn resolve_creator_titles_for_tasks(
    store: &SqliteStore,
    project_id: &ProjectId,
    tasks: &[Task],
    visibility: TaskCreatorVisibility,
) -> Result<HashMap<ConversationId, Option<String>>, BoardApiError> {
    let mut requests = Vec::new();
    for task in tasks {
        if let Some(conv) = task
            .created_by
            .as_ref()
            .and_then(|creator| creator.conversation)
            && visibility.allows_conversation(conv.kind())
        {
            requests.push((conv.id(), conv.kind()));
        }
    }
    store
        .resolve_project_conversation_titles(project_id, &requests)
        .map_err(|err| BoardApiError::from_store(&err))
}

fn task_to_record(task: Task, created_by: Option<TaskCreatorDto>) -> TaskRecord {
    let key = task.display_key();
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
        task_type: task_type_to_wire(task.task_type),
        claim: None,
        checkout: None,
        created_by,
        created_at: task.created_at,
        updated_at: task.updated_at,
        subtasks: Vec::new(),
    }
}

fn subtask_to_record(
    parent_id: TaskId,
    child: Task,
    claim: Option<TaskClaimDto>,
    checkout: Option<TaskCheckoutDto>,
    created_by: Option<TaskCreatorDto>,
) -> SubTaskRecord {
    let key = child.display_key();
    SubTaskRecord {
        id: child.id.as_i64(),
        key,
        parent_task_id: parent_id.as_i64(),
        project_id: child.project_id.into_inner(),
        milestone_id: child.milestone_id.map(MilestoneId::as_i64),
        title: child.title,
        description: child.description,
        status: status_to_wire(child.status),
        stored_status: child.stored_status.map(status_to_wire),
        paused_by_parent: child.paused_by_parent,
        track: track_to_wire(child.track),
        task_type: task_type_to_wire(child.task_type),
        claim,
        checkout,
        created_by,
        created_at: child.created_at,
        updated_at: child.updated_at,
    }
}

#[cfg(test)]
fn build_board_snapshot(project_id: String, board: ProjectBoard) -> BoardSnapshot {
    let resolver = TaskCreatorResolver::new(TaskCreatorVisibility::default(), HashMap::new());
    build_board_snapshot_full(
        project_id,
        board,
        HashMap::new(),
        HashMap::new(),
        ProjectSessionMutexDto::default(),
        &resolver,
    )
}

fn build_board_snapshot_full(
    project_id: String,
    board: ProjectBoard,
    mut claims_by_task: HashMap<TaskId, TaskClaimDto>,
    mut checkouts_by_task: HashMap<TaskId, TaskCheckoutDto>,
    session_mutex: ProjectSessionMutexDto,
    creator_resolver: &TaskCreatorResolver,
) -> BoardSnapshot {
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
        let mut children = children_by_parent.remove(&task.id).unwrap_or_default();
        children.sort_by_key(|child| (child.subtask_number, child.id));
        let subtasks = children
            .into_iter()
            .map(|child| {
                let child_claim = claims_by_task.remove(&child.id);
                let child_checkout = checkouts_by_task.remove(&child.id);
                let child_creator = creator_resolver.resolve(&child);
                subtask_to_record(task.id, child, child_claim, child_checkout, child_creator)
            })
            .collect();

        let status = task.status;
        let milestone_id = task.milestone_id;
        let task_claim = claims_by_task.remove(&task.id);
        let task_checkout = checkouts_by_task.remove(&task.id);
        let task_creator = creator_resolver.resolve(&task);
        let mut record = task_to_record(task, task_creator);
        record.claim = task_claim;
        record.checkout = task_checkout;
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
        session_mutex,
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
    use beamshift_contracts::{CreateTaskRequest, TaskStatusWire, TaskTypeWire, UpdateTaskRequest};
    use beamshift_core::board::{
        MAX_TITLE_CHARS, ProjectBoard, Task, TaskId, TaskStatus, TaskTrack, TaskType, TitlePolicy,
    };
    use beamshift_core::project::ProjectId;
    use beamshift_store::{BoardTransitionError, StoreError};

    use super::{
        BoardApiError, build_board_snapshot, prepare_new_task, prepare_task_patch,
        task_type_to_wire, validate_title, wire_to_task_type,
    };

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
                    subtask_number: None,
                    milestone_id: None,
                    title: String::from("Shelved Parent"),
                    description: String::new(),
                    status: TaskStatus::Recorded,
                    stored_status: Some(TaskStatus::Recorded),
                    paused_by_parent: false,
                    track: TaskTrack::Manual,
                    task_type: TaskType::Feature,
                    actor_link_id: None,
                    actor_link_label: None,
                    created_by: None,
                    created_at: 1,
                    updated_at: 1,
                },
                Task {
                    id: TaskId::new(2),
                    project_id: project_id.clone(),
                    parent_task_id: Some(TaskId::new(1)),
                    subtask_number: Some(1),
                    milestone_id: None,
                    title: String::from("Paused Subtask"),
                    description: String::new(),
                    status: TaskStatus::Recorded,
                    stored_status: Some(TaskStatus::InProgress),
                    paused_by_parent: true,
                    track: TaskTrack::Manual,
                    task_type: TaskType::Bug,
                    actor_link_id: None,
                    actor_link_label: None,
                    created_by: None,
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
        assert_eq!(parent.task_type, TaskTypeWire::Feature);
        assert_eq!(parent.subtasks.len(), 1);
        let child = &parent.subtasks[0];
        assert_eq!(child.status, TaskStatusWire::Recorded);
        assert_eq!(child.stored_status, Some(TaskStatusWire::InProgress));
        assert!(child.paused_by_parent);
        assert_eq!(child.task_type, TaskTypeWire::Bug);
    }

    #[test]
    fn wire_to_task_type_rejects_unknown_with_400_bad_request() {
        for &task_type in TaskType::ALL {
            let wire = task_type_to_wire(task_type);
            assert_eq!(wire_to_task_type(wire).ok(), Some(task_type));
        }
        let err = wire_to_task_type(TaskTypeWire::Unknown);
        assert!(err.is_err());
        if let Err(api_error) = err {
            assert_eq!(api_error.status, StatusCode::BAD_REQUEST);
            assert_eq!(api_error.code, "invalid_task_type");
            assert!(api_error.message.contains("research"));
        }

        let bad_create = prepare_new_task(
            String::from("proj-1"),
            &CreateTaskRequest {
                title: String::from("Task"),
                description: String::new(),
                status: None,
                track: None,
                task_type: Some(TaskTypeWire::Unknown),
                milestone_id: None,
                parent_task_id: None,
            },
        );
        assert!(matches!(
            bad_create,
            Err(BoardApiError {
                status: StatusCode::BAD_REQUEST,
                code: "invalid_task_type",
                ..
            })
        ));

        let bad_update = prepare_task_patch(&UpdateTaskRequest {
            task_type: Some(TaskTypeWire::Unknown),
            ..UpdateTaskRequest::default()
        });
        assert!(matches!(
            bad_update,
            Err(BoardApiError {
                status: StatusCode::BAD_REQUEST,
                code: "invalid_task_type",
                ..
            })
        ));

        let ok_create = prepare_new_task(
            String::from("proj-1"),
            &CreateTaskRequest {
                title: String::from("Task"),
                description: String::new(),
                status: None,
                track: None,
                task_type: Some(TaskTypeWire::Chore),
                milestone_id: None,
                parent_task_id: None,
            },
        );
        assert_eq!(
            ok_create.ok().and_then(|input| input.task_type),
            Some(TaskType::Chore)
        );

        let ok_update = prepare_task_patch(&UpdateTaskRequest {
            task_type: Some(TaskTypeWire::Research),
            ..UpdateTaskRequest::default()
        });
        assert_eq!(
            ok_update.ok().and_then(|patch| patch.task_type),
            Some(TaskType::Research)
        );
    }

    #[test]
    fn task_title_allows_empty_while_enforcing_length_and_milestone_requires_non_empty() {
        let created_empty = prepare_new_task(
            String::from("proj-1"),
            &CreateTaskRequest {
                title: String::from("   \t "),
                description: String::new(),
                status: Some(TaskStatusWire::Recorded),
                track: None,
                task_type: None,
                milestone_id: None,
                parent_task_id: None,
            },
        );
        assert_eq!(
            created_empty.ok().map(|task| task.title),
            Some(String::new())
        );

        let patched_empty = prepare_task_patch(&UpdateTaskRequest {
            title: Some(String::from("  \n ")),
            ..UpdateTaskRequest::default()
        });
        assert_eq!(
            patched_empty.ok().and_then(|patch| patch.title),
            Some(String::new())
        );

        let overlong = "x".repeat(MAX_TITLE_CHARS + 1);
        let too_long_create = prepare_new_task(
            String::from("proj-1"),
            &CreateTaskRequest {
                title: overlong.clone(),
                description: String::new(),
                status: None,
                track: None,
                task_type: None,
                milestone_id: None,
                parent_task_id: None,
            },
        );
        assert!(matches!(
            too_long_create,
            Err(BoardApiError {
                status: StatusCode::BAD_REQUEST,
                code: "title_too_long",
                ..
            })
        ));

        let too_long_patch = prepare_task_patch(&UpdateTaskRequest {
            title: Some(overlong),
            ..UpdateTaskRequest::default()
        });
        assert!(matches!(
            too_long_patch,
            Err(BoardApiError {
                status: StatusCode::BAD_REQUEST,
                code: "title_too_long",
                ..
            })
        ));

        let empty_milestone = validate_title("   ", TitlePolicy::Required);
        assert!(matches!(
            empty_milestone,
            Err(BoardApiError {
                status: StatusCode::BAD_REQUEST,
                code: "empty_title",
                ..
            })
        ));
    }

    #[test]
    fn board_snapshot_preserves_stable_subtask_keys_after_delete_and_reparent()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_core::board::{BoardStore, FieldPatch, NewTask, TaskPatch};
        use beamshift_core::project::{NewProject, ProjectSourceKind, ProjectStore};
        use beamshift_store::SqliteStore;
        use uuid::Uuid;

        let dir = std::env::temp_dir().join(format!("beamshift-snap-keys-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let store = SqliteStore::open(&dir)?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        drop(store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Snap"),
            root_path: dir.join("repo").to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?);

        let older = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Older"),
                description: String::new(),
                status: Some(TaskStatus::Recorded),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        let parent = store.create_task(
            &NewTask {
                project_id: project_id.clone(),
                parent_task_id: None,
                milestone_id: None,
                title: String::from("Parent"),
                description: String::new(),
                status: Some(TaskStatus::InProgress),
                track: Some(TaskTrack::Manual),
                task_type: None,
            },
            None,
        )?;
        let mut subs = Vec::new();
        for idx in 1..=5 {
            subs.push(store.create_task(
                &NewTask {
                    project_id: project_id.clone(),
                    parent_task_id: Some(parent.id),
                    milestone_id: None,
                    title: format!("Sub {idx}"),
                    description: String::new(),
                    status: None,
                    track: None,
                    task_type: None,
                },
                None,
            )?);
        }

        assert!(store.delete_task(subs[2].id)?);
        drop(store.update_task(
            older.id,
            &TaskPatch {
                parent_task_id: FieldPatch::Set(parent.id),
                ..TaskPatch::default()
            },
            None,
        )?);

        let board = store.load_board(&project_id)?;
        let snapshot = build_board_snapshot(project_id.into_inner(), board);
        let snap_parent = &snapshot.unassigned.in_progress[0];
        let keys: Vec<&str> = snap_parent
            .subtasks
            .iter()
            .map(|sub| sub.key.as_str())
            .collect();
        assert_eq!(
            keys,
            vec![
                format!("#{}.1", parent.id),
                format!("#{}.2", parent.id),
                format!("#{}.4", parent.id),
                format!("#{}.5", parent.id),
                format!("#{}.6", parent.id),
            ]
        );
        drop(std::fs::remove_dir_all(&dir));
        Ok(())
    }

    struct CreatorRbacFixture {
        dir: std::path::PathBuf,
        store: beamshift_store::SqliteStore,
        project_id: beamshift_core::project::ProjectId,
        pm_live_id: beamshift_core::ledger::ConversationId,
        pm_deleted_id: beamshift_core::ledger::ConversationId,
        coding_live_id: beamshift_core::ledger::ConversationId,
        human_link_id: beamshift_core::access::AccessLinkId,
        t_pm_live: TaskId,
        t_pm_deleted: TaskId,
        t_coding: TaskId,
        t_human: TaskId,
    }

    fn create_titled_conv(
        store: &beamshift_store::SqliteStore,
        project_id: &beamshift_core::project::ProjectId,
        kind: beamshift_core::ledger::ConversationKind,
        title: &str,
    ) -> Result<beamshift_core::ledger::ConversationId, Box<dyn std::error::Error>> {
        use beamshift_core::ledger::{
            LedgerStore, TitleSource, TitleWriteGuard, TitleWriteOutcome,
        };

        let conv = store.create_conversation_for_kind(project_id, kind, None)?;
        assert!(matches!(
            store.append_title_block(
                conv.id,
                Some(project_id),
                title,
                TitleSource::Manual,
                None,
                TitleWriteGuard::Unconditional,
            )?,
            TitleWriteOutcome::Written(_)
        ));
        Ok(conv.id)
    }

    fn setup_creator_rbac_fixture() -> Result<CreatorRbacFixture, Box<dyn std::error::Error>> {
        use beamshift_core::access::{AccessStore, CreateAccessLinkSpec, SEEDED_OWNER_ROLE_NAME};
        use beamshift_core::board::{AuthorKind, BoardStore, NewTask, TaskStatus, TaskTrack};
        use beamshift_core::board_event::BoardEventActor;
        use beamshift_core::ledger::{ConversationKind, LedgerStore};
        use beamshift_core::mcp_auth::{McpPrincipal, McpRole, McpSubject};
        use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
        use beamshift_store::SqliteStore;
        use uuid::Uuid;

        let dir = std::env::temp_dir().join(format!("beamshift-creator-rbac-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir)?;
        let store = SqliteStore::open(&dir)?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        drop(store.create_project(&NewProject {
            id: project_id.clone(),
            name: String::from("Creator RBAC"),
            root_path: dir.join("repo").to_string_lossy().into_owned(),
            source_kind: ProjectSourceKind::Local,
            remote_url: None,
        })?);

        let pm_live_id = create_titled_conv(
            &store,
            &project_id,
            ConversationKind::Manager,
            "Secret PM Strategy",
        )?;
        let pm_deleted_id = create_titled_conv(
            &store,
            &project_id,
            ConversationKind::Manager,
            "Old Deleted PM",
        )?;
        let coding_live_id = create_titled_conv(
            &store,
            &project_id,
            ConversationKind::Coding,
            "Bugfix Session",
        )?;

        let owner_role = store
            .list_roles()?
            .into_iter()
            .find(|role| role.name == SEEDED_OWNER_ROLE_NAME)
            .ok_or("missing owner role")?;
        let (human_link, _) = store.create_access_link(&CreateAccessLinkSpec {
            role_id: owner_role.id,
            label: Some(String::from("Owner Laptop")),
            single_use: false,
            ttl_secs: None,
            created_by_link_id: None,
        })?;

        let mk = |title: &str| NewTask {
            project_id: project_id.clone(),
            parent_task_id: None,
            milestone_id: None,
            title: title.to_owned(),
            description: String::new(),
            status: Some(TaskStatus::Recorded),
            track: Some(TaskTrack::Manual),
            task_type: None,
        };
        let pm_guard = |jti: &str, cid| {
            McpPrincipal::for_role(
                jti.to_owned(),
                McpSubject::ManagerConversation(cid),
                project_id.clone(),
                McpRole::ProjectManager,
                String::from("Project Manager"),
            )
            .task_write_guard(false)
        };
        let t_pm_live = store.create_task(&mk("PM live"), Some(&pm_guard("jti-1", pm_live_id)))?;
        let t_pm_deleted =
            store.create_task(&mk("PM deleted"), Some(&pm_guard("jti-2", pm_deleted_id)))?;
        assert!(store.delete_conversation(&project_id, pm_deleted_id)?);
        let coding_actor = BoardEventActor {
            kind: AuthorKind::Agent,
            label: String::from("Coding Session"),
            subject: Some(McpSubject::CodingConversation(coding_live_id).to_string()),
            link_id: None,
        };
        let t_coding = store.create_task_as(&mk("Coding task"), &coding_actor)?;
        let t_human = store.create_task_as(
            &mk("Human task"),
            &BoardEventActor::user_with_link(human_link.id),
        )?;

        Ok(CreatorRbacFixture {
            dir,
            store,
            project_id,
            pm_live_id,
            pm_deleted_id,
            coding_live_id,
            human_link_id: human_link.id,
            t_pm_live: t_pm_live.id,
            t_pm_deleted: t_pm_deleted.id,
            t_coding: t_coding.id,
            t_human: t_human.id,
        })
    }

    fn build_snapshot_with_visibility(
        fx: &CreatorRbacFixture,
        board: ProjectBoard,
        vis: super::TaskCreatorVisibility,
    ) -> Result<beamshift_contracts::BoardSnapshot, Box<dyn std::error::Error>> {
        use std::collections::HashMap;

        use beamshift_contracts::ProjectSessionMutexDto;

        use super::{
            TaskCreatorResolver, build_board_snapshot_full, resolve_creator_titles_for_tasks,
        };

        let titles = resolve_creator_titles_for_tasks(&fx.store, &fx.project_id, &board.tasks, vis)
            .map_err(|err| err.message)?;
        if !vis.can_read_manager && !vis.can_read_coding {
            assert!(titles.is_empty());
        }
        Ok(build_board_snapshot_full(
            fx.project_id.as_str().to_owned(),
            board,
            HashMap::new(),
            HashMap::new(),
            ProjectSessionMutexDto::default(),
            &TaskCreatorResolver::new(vis, titles),
        ))
    }

    #[test]
    fn board_snapshot_creator_respects_rbac_deleted_chats_and_human_links()
    -> Result<(), Box<dyn std::error::Error>> {
        use beamshift_contracts::{
            AuthorKindWire, ConversationKindWire, TaskCreatorConversationDto, TaskCreatorDto,
        };
        use beamshift_core::board::BoardStore;

        use super::TaskCreatorVisibility;

        let fx = setup_creator_rbac_fixture()?;
        let board = fx.store.load_board(&fx.project_id)?;
        let full_snap = build_snapshot_with_visibility(
            &fx,
            board.clone(),
            TaskCreatorVisibility {
                can_read_manager: true,
                can_read_coding: true,
            },
        )?;
        let find_creator = |snap: &beamshift_contracts::BoardSnapshot, tid: TaskId| {
            snap.unassigned
                .recorded
                .iter()
                .find(|task| task.id == tid.as_i64())
                .and_then(|task| task.created_by.clone())
        };

        assert_eq!(
            find_creator(&full_snap, fx.t_pm_live),
            Some(TaskCreatorDto {
                author_kind: AuthorKindWire::Agent,
                author_label: String::from("Project Manager"),
                actor_link_id: None,
                actor_link_label: None,
                conversation: Some(TaskCreatorConversationDto {
                    conversation_id: fx.pm_live_id.as_i64(),
                    kind: ConversationKindWire::Manager,
                    title: Some(String::from("Secret PM Strategy")),
                    available: true,
                }),
            })
        );
        assert_eq!(
            find_creator(&full_snap, fx.t_pm_deleted),
            Some(TaskCreatorDto {
                author_kind: AuthorKindWire::Agent,
                author_label: String::from("Project Manager"),
                actor_link_id: None,
                actor_link_label: None,
                conversation: Some(TaskCreatorConversationDto {
                    conversation_id: fx.pm_deleted_id.as_i64(),
                    kind: ConversationKindWire::Manager,
                    title: None,
                    available: false,
                }),
            })
        );
        assert_eq!(
            find_creator(&full_snap, fx.t_coding),
            Some(TaskCreatorDto {
                author_kind: AuthorKindWire::Agent,
                author_label: String::from("Coding Session"),
                actor_link_id: None,
                actor_link_label: None,
                conversation: Some(TaskCreatorConversationDto {
                    conversation_id: fx.coding_live_id.as_i64(),
                    kind: ConversationKindWire::Coding,
                    title: Some(String::from("Bugfix Session")),
                    available: true,
                }),
            })
        );
        assert_eq!(
            find_creator(&full_snap, fx.t_human),
            Some(TaskCreatorDto {
                author_kind: AuthorKindWire::User,
                author_label: String::from("User"),
                actor_link_id: Some(fx.human_link_id.as_i64()),
                actor_link_label: Some(String::from("Owner Laptop")),
                conversation: None,
            })
        );

        let restricted_snap = build_snapshot_with_visibility(
            &fx,
            board,
            TaskCreatorVisibility {
                can_read_manager: false,
                can_read_coding: false,
            },
        )?;
        for tid in [fx.t_pm_live, fx.t_pm_deleted, fx.t_coding] {
            let creator = find_creator(&restricted_snap, tid).ok_or("missing creator")?;
            assert_eq!(creator.conversation, None);
        }

        drop(std::fs::remove_dir_all(&fx.dir));
        Ok(())
    }
}
