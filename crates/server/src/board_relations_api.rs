// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    CreateMilestoneDependencyRequest, CreateTaskRelationRequest, MilestoneDependencyRecord,
    TaskRelationKindWire, TaskRelationRecord,
};
use beamshift_core::access::Permission;
use beamshift_core::board::{
    BoardStore, MilestoneDependency, MilestoneDependencyId, MilestoneId, NewMilestoneDependency,
    NewTaskRelation, TaskId, TaskRelation, TaskRelationId, TaskRelationKind, join_key_path,
};
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::project::ProjectId;
use beamshift_store::BoardLinkError;
use tokio::task::{self, JoinError};
use tracing::error;

use crate::auth::AuthenticatedSession;
use crate::board_api::{BoardApiError, require_board_entity_project};
use crate::routes::ServerContext;

impl BoardApiError {
    pub(crate) fn from_board_link(err: &BoardLinkError) -> Self {
        match err {
            BoardLinkError::TaskRelationToSelf { .. } => {
                Self::bad_request("relation_to_self", "A task cannot link to itself.")
            }
            BoardLinkError::TaskRelationExists {
                from_task_id,
                to_task_id,
                kind,
            } => Self::conflict(
                "relation_exists",
                format!(
                    "{} already {} {}.",
                    from_task_id.display_key(),
                    kind.verb_phrase(),
                    to_task_id.display_key()
                ),
            ),
            BoardLinkError::TaskRelationCycle {
                from_task_id,
                existing_path,
                ..
            } => Self::conflict(
                "relation_cycle",
                format!(
                    "Dependency cycle: {}.",
                    join_key_path(
                        std::iter::once(from_task_id)
                            .chain(existing_path)
                            .map(|id| id.display_key())
                    ),
                ),
            ),
            BoardLinkError::MilestoneDependencyOnSelf { .. } => {
                Self::bad_request("dependency_on_self", "A milestone cannot depend on itself.")
            }
            BoardLinkError::MilestoneDependencyExists {
                milestone_id,
                depends_on_milestone_id,
            } => Self::conflict(
                "dependency_exists",
                format!(
                    "{} already waits on {}.",
                    milestone_id.display_key(),
                    depends_on_milestone_id.display_key()
                ),
            ),
            BoardLinkError::MilestoneDependencyCycle {
                milestone_id,
                existing_path,
                ..
            } => Self::conflict(
                "dependency_cycle",
                format!(
                    "Dependency cycle: {}.",
                    join_key_path(
                        std::iter::once(milestone_id)
                            .chain(existing_path)
                            .map(|id| id.display_key())
                    ),
                ),
            ),
        }
    }
}

pub async fn create_task_relation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateTaskRelationRequest>,
) -> Result<(StatusCode, Json<TaskRelationRecord>), BoardApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectBoardWrite, &pid)
        .map_err(BoardApiError::from)?;
    let input = NewTaskRelation {
        project_id: pid,
        from_task_id: TaskId::new(payload.from_task_id),
        to_task_id: TaskId::new(payload.to_task_id),
        kind: wire_to_relation_kind(payload.kind)?,
    };
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let created = task::spawn_blocking(move || store.create_task_relation_as(&input, &actor))
        .await
        .map_err(|err| storage_task_failed(&err))?
        .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((StatusCode::CREATED, Json(task_relation_to_record(created))))
}

pub async fn delete_task_relation(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let relation_id = TaskRelationId::new(id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.task_relation_project_id(relation_id),
        || BoardApiError::not_found("relation_not_found", "Relation not found."),
    )
    .await?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let deleted = task::spawn_blocking(move || store.delete_task_relation_as(relation_id, &actor))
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
            "relation_not_found",
            "Relation not found.",
        ))
    }
}

pub async fn create_milestone_dependency(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateMilestoneDependencyRequest>,
) -> Result<(StatusCode, Json<MilestoneDependencyRecord>), BoardApiError> {
    let pid = ProjectId::new(project_id);
    session
        .require_project(Permission::ProjectBoardWrite, &pid)
        .map_err(BoardApiError::from)?;
    let input = NewMilestoneDependency {
        project_id: pid,
        milestone_id: MilestoneId::new(payload.milestone_id),
        depends_on_milestone_id: MilestoneId::new(payload.depends_on_milestone_id),
    };
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let created =
        task::spawn_blocking(move || store.create_milestone_dependency_as(&input, &actor))
            .await
            .map_err(|err| storage_task_failed(&err))?
            .map_err(|err| BoardApiError::from_store(&err))?;

    Ok((
        StatusCode::CREATED,
        Json(milestone_dependency_to_record(created)),
    ))
}

pub async fn delete_milestone_dependency(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, BoardApiError> {
    let dependency_id = MilestoneDependencyId::new(id);
    let project_id = require_board_entity_project(
        &context.store,
        &session,
        Permission::ProjectBoardWrite,
        move |store| store.milestone_dependency_project_id(dependency_id),
        || BoardApiError::not_found("dependency_not_found", "Milestone dependency not found."),
    )
    .await?;
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let store = Arc::clone(&context.store);
    let deleted =
        task::spawn_blocking(move || store.delete_milestone_dependency_as(dependency_id, &actor))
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
            "dependency_not_found",
            "Milestone dependency not found.",
        ))
    }
}

pub(crate) fn task_relation_to_record(relation: TaskRelation) -> TaskRelationRecord {
    TaskRelationRecord {
        id: relation.id.as_i64(),
        project_id: relation.project_id.into_inner(),
        from_task_id: relation.from_task_id.as_i64(),
        to_task_id: relation.to_task_id.as_i64(),
        kind: relation_kind_to_wire(relation.kind),
        created_at: relation.created_at,
        updated_at: relation.updated_at,
    }
}

pub(crate) fn milestone_dependency_to_record(
    dependency: MilestoneDependency,
) -> MilestoneDependencyRecord {
    MilestoneDependencyRecord {
        id: dependency.id.as_i64(),
        project_id: dependency.project_id.into_inner(),
        milestone_id: dependency.milestone_id.as_i64(),
        depends_on_milestone_id: dependency.depends_on_milestone_id.as_i64(),
        created_at: dependency.created_at,
        updated_at: dependency.updated_at,
    }
}

fn wire_to_relation_kind(wire: TaskRelationKindWire) -> Result<TaskRelationKind, BoardApiError> {
    match wire {
        TaskRelationKindWire::DependsOn => Ok(TaskRelationKind::DependsOn),
        TaskRelationKindWire::RelatedTo => Ok(TaskRelationKind::RelatedTo),
        TaskRelationKindWire::Duplicates => Ok(TaskRelationKind::Duplicates),
        TaskRelationKindWire::Unknown => Err(BoardApiError::bad_request(
            "invalid_relation_kind",
            "Relation kind must be one of: depends_on, related_to, duplicates.",
        )),
    }
}

const fn relation_kind_to_wire(kind: TaskRelationKind) -> TaskRelationKindWire {
    match kind {
        TaskRelationKind::DependsOn => TaskRelationKindWire::DependsOn,
        TaskRelationKind::RelatedTo => TaskRelationKindWire::RelatedTo,
        TaskRelationKind::Duplicates => TaskRelationKindWire::Duplicates,
    }
}

pub(crate) fn storage_task_failed(err: &JoinError) -> BoardApiError {
    error!(%err, "board storage task failed");
    BoardApiError::internal("Storage task failed.")
}
