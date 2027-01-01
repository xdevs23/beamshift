// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    ProjectBranchesResponse, ProjectSessionMutexDto, StartBranchSessionRequest,
    StartBranchSessionResponse, StartTaskSessionRequest, StartTaskSessionResponse,
};
use beamshift_core::access::Permission;
use beamshift_core::board::TaskId;
use beamshift_core::board_event::BoardEventActor;
use beamshift_core::project::{ProjectId, ProjectStore};
use serde::Deserialize;
use tokio::task;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::routes::ServerContext;
use crate::session_mutex::evaluate_project_session_mutex_dto;
use crate::task_sessions::{
    SessionAccessBinding, list_project_branches as list_project_branches_service,
    prune_task_checkout as prune_task_checkout_service,
    start_branch_session as start_branch_session_service,
    start_or_resume_task_session as start_or_resume_task_session_service,
};

#[derive(Debug, Default, Deserialize)]
pub struct PruneCheckoutQuery {
    pub force: Option<u8>,
    pub delete_files: Option<u8>,
}

pub async fn start_or_resume_task_session(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_task_id)): Path<(String, i64)>,
    payload: Option<Json<StartTaskSessionRequest>>,
) -> Result<(StatusCode, Json<StartTaskSessionResponse>), ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectBoardWrite, &pid)?;
    session.require_project(Permission::ProjectVmUse, &pid)?;
    session.require_project(Permission::ProjectWorktreesWrite, &pid)?;

    let request = payload.map(|Json(body)| body).unwrap_or_default();
    let actor = BoardEventActor::user_with_link(session.session.link_id);
    let binding = SessionAccessBinding {
        role_id: session.session.role_id,
        link_id: Some(session.session.link_id),
    };
    let response = start_or_resume_task_session_service(
        &context,
        &pid,
        TaskId::new(raw_task_id),
        request,
        Some(binding),
        actor,
    )
    .await?;
    Ok((StatusCode::CREATED, Json(response)))
}

pub async fn prune_task_checkout(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path((project_id, raw_task_id)): Path<(String, i64)>,
    Query(query): Query<PruneCheckoutQuery>,
) -> Result<StatusCode, ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectBoardWrite, &pid)?;
    session.require_project(Permission::ProjectWorktreesWrite, &pid)?;

    let force = query.force.unwrap_or(0) != 0;
    let delete_files = query.delete_files.unwrap_or(0) != 0;
    prune_task_checkout_service(
        &context,
        &pid,
        TaskId::new(raw_task_id),
        delete_files,
        force,
    )
    .await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn list_project_branches(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
) -> Result<Json<ProjectBranchesResponse>, ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectWorktreesRead, &pid)?;
    let response = list_project_branches_service(&context, &pid).await?;
    Ok(Json(response))
}

pub async fn start_branch_session(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    payload: Option<Json<StartBranchSessionRequest>>,
) -> Result<(StatusCode, Json<StartBranchSessionResponse>), ApiError> {
    let pid = ProjectId::new(project_id);
    session.require_project(Permission::ProjectVmUse, &pid)?;
    session.require_project(Permission::ProjectWorktreesWrite, &pid)?;

    let request = payload.map(|Json(body)| body).unwrap_or_default();
    let binding = SessionAccessBinding {
        role_id: session.session.role_id,
        link_id: Some(session.session.link_id),
    };
    let response = start_branch_session_service(&context, &pid, request, Some(binding)).await?;
    Ok((StatusCode::CREATED, Json(response)))
}

pub async fn get_project_session_mutex(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
) -> Result<Json<ProjectSessionMutexDto>, ApiError> {
    let pid = ProjectId::new(project_id);
    if !session.allows_project(Permission::ProjectVmRead, &pid)
        && !session.allows_project(Permission::ProjectBoardRead, &pid)
    {
        session.require_project(Permission::ProjectVmRead, &pid)?;
    }

    let store = Arc::clone(&context.store);
    let pid_lookup = pid.clone();
    let project = task::spawn_blocking(move || store.get_explicit_project(&pid_lookup))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
        .map_err(ApiError::from_store)?
        .ok_or_else(|| ApiError::not_found("project_not_found", "Project not found."))?;

    let dto = evaluate_project_session_mutex_dto(&context, &project).await;
    Ok(Json(dto))
}
