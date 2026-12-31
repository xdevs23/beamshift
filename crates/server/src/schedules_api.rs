// SPDX-License-Identifier: AGPL-3.0-only

mod error;
#[cfg(test)]
mod tests;
mod wire;

use std::error::Error;
use std::str::FromStr;
use std::sync::Arc;

use axum::extract::{FromRef, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use axum::{Json, Router};
use beamshift_contracts::{
    CreateScheduleActionRequest, CreateScheduleRequest, ScheduleDto, ScheduleListResponse,
    UpdateScheduleRequest,
};
use beamshift_core::access::{AccessStore, McpSubjectKind, Permission};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationId, LedgerStore};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_core::schedule::{
    MisfirePolicy, NewSchedule, OverlapPolicy, ScheduleAction, ScheduleActionPatch, ScheduleFilter,
    ScheduleId, ScheduleOwner, SchedulePatch, ScheduleStatus, ScheduleStore,
};
use beamshift_store::SqliteStore;
use serde::Deserialize;
use tokio::sync::Notify;
use tokio::task;
use tracing::error;

use crate::auth::AuthenticatedSession;
use crate::bus::ChangeHub;
use crate::harness_policy::HarnessPolicy;
use crate::manager_conversation::{
    SelectionOverride, ensure_existing_config_allowed, load_allowed_catalog_models,
    resolve_project_conversation_config,
};
use crate::manager_records::active_conversation_config;
use crate::routes::ServerContext;

pub use error::SchedulesApiError;

use wire::{
    map_patch_field, misfire_from_wire, overlap_from_wire, schedule_to_dto,
    status_change_from_wire, trigger_request_to_domain,
};

#[derive(Clone)]
pub struct SchedulesApiState {
    pub store: Arc<SqliteStore>,
    pub harnesses: Arc<HarnessPolicy>,
    pub bus: Arc<ChangeHub>,
    pub schedule_notify: Arc<Notify>,
}

impl FromRef<Arc<ServerContext>> for SchedulesApiState {
    fn from_ref(context: &Arc<ServerContext>) -> Self {
        Self {
            store: Arc::clone(&context.store),
            harnesses: Arc::clone(&context.harnesses),
            bus: Arc::clone(&context.bus),
            schedule_notify: Arc::clone(&context.schedule_notify),
        }
    }
}

pub fn routes<S>() -> Router<S>
where
    S: Clone + Send + Sync + 'static,
    SchedulesApiState: FromRef<S>,
{
    Router::new()
        .route(
            "/api/projects/{id}/schedules",
            get(list_project_schedules).post(create_project_schedule),
        )
        .route(
            "/api/schedules/{id}",
            get(get_schedule)
                .patch(update_schedule)
                .delete(delete_schedule),
        )
}

#[derive(Debug, Deserialize)]
pub struct ListSchedulesQuery {
    pub conversation_id: Option<i64>,
    pub status: Option<String>,
}

pub async fn list_project_schedules(
    session: AuthenticatedSession,
    State(state): State<SchedulesApiState>,
    Path(raw_project_id): Path<String>,
    Query(query): Query<ListSchedulesQuery>,
) -> Result<Json<ScheduleListResponse>, SchedulesApiError> {
    let project_id = ProjectId::new(raw_project_id);
    session
        .require_project(Permission::ProjectManagerRead, &project_id)
        .map_err(SchedulesApiError::Auth)?;
    let status = query
        .status
        .as_deref()
        .map(|raw| ScheduleStatus::from_str(raw.trim()))
        .transpose()
        .map_err(SchedulesApiError::InvalidStatus)?;
    let requested_conversation_id = query.conversation_id;

    let schedules = run_storage(&state.store, move |store| {
        ensure_project_exists(store, &project_id)?;
        let conversation_id = match requested_conversation_id {
            Some(raw_cid) => {
                let cid = ConversationId::new(raw_cid);
                ensure_conversation_in_project(store, &project_id, cid)?;
                Some(cid)
            }
            None => None,
        };
        store
            .list_schedules(&ScheduleFilter {
                project_id: Some(project_id),
                conversation_id,
                owner_kind: None,
                status,
            })
            .map_err(SchedulesApiError::from_store)
    })
    .await?;

    Ok(Json(ScheduleListResponse {
        schedules: schedules.into_iter().map(schedule_to_dto).collect(),
    }))
}

pub async fn create_project_schedule(
    session: AuthenticatedSession,
    State(state): State<SchedulesApiState>,
    Path(raw_project_id): Path<String>,
    Json(payload): Json<CreateScheduleRequest>,
) -> Result<(StatusCode, Json<ScheduleDto>), SchedulesApiError> {
    let project_id = ProjectId::new(raw_project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &project_id)
        .map_err(SchedulesApiError::Auth)?;
    let misfire_policy = match payload.misfire_policy {
        Some(wire) => misfire_from_wire(wire)?,
        None => MisfirePolicy::FireOnce,
    };
    let overlap_policy = match payload.overlap_policy {
        Some(wire) => overlap_from_wire(wire)?,
        None => OverlapPolicy::Coalesce,
    };
    let trigger = trigger_request_to_domain(payload.trigger)?;
    if matches!(payload.action, CreateScheduleActionRequest::Unknown) {
        return Err(SchedulesApiError::InvalidActionKind);
    }
    let notify_project_id = project_id.clone();
    let harnesses = Arc::clone(&state.harnesses);

    let created = run_storage(&state.store, move |store| {
        ensure_project_exists(store, &project_id)?;
        let (owner, action) =
            resolve_schedule_owner_and_action(store, &harnesses, project_id, payload.action)?;
        let input = NewSchedule {
            owner,
            label: payload.label,
            trigger,
            action,
            misfire_policy,
            overlap_policy,
            max_fires: payload.max_fires,
        };
        let created = store
            .create_schedule(&input)
            .map_err(SchedulesApiError::from_store)?;
        store
            .set_mcp_subject_binding(
                McpSubjectKind::Schedule,
                &created.id.as_i64().to_string(),
                session.session.role_id,
                Some(session.session.link_id),
            )
            .map_err(SchedulesApiError::from_store)?;
        Ok(created)
    })
    .await?;

    notify_schedules_changed(&state, notify_project_id);
    Ok((StatusCode::CREATED, Json(schedule_to_dto(created))))
}

fn resolve_schedule_owner_and_action(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    project_id: ProjectId,
    action: CreateScheduleActionRequest,
) -> Result<(ScheduleOwner, ScheduleAction), SchedulesApiError> {
    match action {
        CreateScheduleActionRequest::WakeManagerConversation {
            conversation_id,
            prompt,
        } => {
            let cid = ConversationId::new(conversation_id);
            ensure_conversation_in_project(store, &project_id, cid)?;
            let blocks = store
                .list_blocks(cid)
                .map_err(SchedulesApiError::from_store)?;
            if let Some(active_cfg) = active_conversation_config(&blocks) {
                let loaded = load_allowed_catalog_models(store, harnesses)
                    .map_err(SchedulesApiError::from_service)?;
                let catalog = loaded.as_ref(harnesses);
                drop(
                    ensure_existing_config_allowed(&catalog, &active_cfg)
                        .map_err(SchedulesApiError::from_service)?,
                );
            }
            Ok((
                ScheduleOwner::Conversation {
                    project_id,
                    conversation_id: cid,
                },
                ScheduleAction::WakeManagerConversation {
                    conversation_id: cid,
                    prompt,
                },
            ))
        }
        CreateScheduleActionRequest::StartManagerConversation {
            prompt,
            harness,
            model,
            reasoning_effort,
        } => {
            let selection = SelectionOverride {
                harness: harness.clone(),
                model: model.clone(),
                reasoning_effort,
            };
            let resolved =
                resolve_project_conversation_config(store, harnesses, &project_id, &selection)
                    .map_err(SchedulesApiError::from_service)?;
            let resolved_harness = harness.or_else(|| model.is_some().then_some(resolved.harness));
            let domain_effort = if reasoning_effort.is_some() {
                Some(resolved.reasoning_effort)
            } else {
                None
            };
            Ok((
                ScheduleOwner::Project(project_id.clone()),
                ScheduleAction::StartManagerConversation {
                    project_id,
                    prompt,
                    harness: resolved_harness,
                    model,
                    reasoning_effort: domain_effort,
                },
            ))
        }
        CreateScheduleActionRequest::Unknown => Err(SchedulesApiError::InvalidActionKind),
    }
}

pub async fn get_schedule(
    session: AuthenticatedSession,
    State(state): State<SchedulesApiState>,
    Path(raw_id): Path<i64>,
) -> Result<Json<ScheduleDto>, SchedulesApiError> {
    let schedule = run_storage(&state.store, move |store| {
        store
            .get_schedule(ScheduleId::new(raw_id))
            .map_err(SchedulesApiError::from_store)
    })
    .await?
    .ok_or(SchedulesApiError::ScheduleNotFound { id: raw_id })?;

    if !session.allows_project(Permission::ProjectManagerRead, schedule.owner.project_id()) {
        return Err(SchedulesApiError::ScheduleNotFound { id: raw_id });
    }

    Ok(Json(schedule_to_dto(schedule)))
}

pub async fn update_schedule(
    session: AuthenticatedSession,
    State(state): State<SchedulesApiState>,
    Path(raw_id): Path<i64>,
    Json(payload): Json<UpdateScheduleRequest>,
) -> Result<Json<ScheduleDto>, SchedulesApiError> {
    let owner_project_id = run_storage(&state.store, move |store| {
        store
            .schedule_project_id(ScheduleId::new(raw_id))
            .map_err(SchedulesApiError::from_store)
    })
    .await?
    .ok_or(SchedulesApiError::ScheduleNotFound { id: raw_id })?;
    if !session.allows_project(Permission::ProjectManagerWrite, &owner_project_id) {
        return Err(SchedulesApiError::ScheduleNotFound { id: raw_id });
    }

    let has_update = !payload.label.is_unchanged()
        || payload.prompt.is_some()
        || payload.trigger.is_some()
        || payload.misfire_policy.is_some()
        || payload.overlap_policy.is_some()
        || !payload.max_fires.is_unchanged()
        || payload.status.is_some();
    if !has_update {
        return Err(SchedulesApiError::EmptyPatch);
    }

    let trigger = payload.trigger.map(trigger_request_to_domain).transpose()?;
    let misfire_policy = payload.misfire_policy.map(misfire_from_wire).transpose()?;
    let overlap_policy = payload.overlap_policy.map(overlap_from_wire).transpose()?;
    let status = payload.status.map(status_change_from_wire).transpose()?;
    let patch = SchedulePatch {
        label: map_patch_field(payload.label),
        trigger,
        action: payload.prompt.map_or(
            ScheduleActionPatch::Unchanged,
            ScheduleActionPatch::UpdatePrompt,
        ),
        misfire_policy,
        overlap_policy,
        max_fires: map_patch_field(payload.max_fires),
        status,
    };

    let updated = run_storage(&state.store, move |store| {
        let updated = store
            .update_schedule(ScheduleId::new(raw_id), &patch)
            .map_err(SchedulesApiError::from_store)?;
        if let Some(ref record) = updated {
            store
                .set_mcp_subject_binding(
                    McpSubjectKind::Schedule,
                    &record.schedule.id.as_i64().to_string(),
                    session.session.role_id,
                    Some(session.session.link_id),
                )
                .map_err(SchedulesApiError::from_store)?;
        }
        Ok(updated)
    })
    .await?
    .ok_or(SchedulesApiError::ScheduleNotFound { id: raw_id })?;

    if updated.changed {
        notify_schedules_changed(&state, owner_project_id);
    }
    Ok(Json(schedule_to_dto(updated.schedule)))
}

pub async fn delete_schedule(
    session: AuthenticatedSession,
    State(state): State<SchedulesApiState>,
    Path(raw_id): Path<i64>,
) -> Result<StatusCode, SchedulesApiError> {
    let owner_project_id = run_storage(&state.store, move |store| {
        store
            .schedule_project_id(ScheduleId::new(raw_id))
            .map_err(SchedulesApiError::from_store)
    })
    .await?
    .ok_or(SchedulesApiError::ScheduleNotFound { id: raw_id })?;
    if !session.allows_project(Permission::ProjectManagerWrite, &owner_project_id) {
        return Err(SchedulesApiError::ScheduleNotFound { id: raw_id });
    }

    let removed = run_storage(&state.store, move |store| {
        let removed = store
            .delete_schedule(ScheduleId::new(raw_id))
            .map_err(SchedulesApiError::from_store)?;
        if removed {
            store
                .delete_mcp_subject_binding(McpSubjectKind::Schedule, &raw_id.to_string())
                .map_err(SchedulesApiError::from_store)?;
        }
        Ok(removed)
    })
    .await?;
    if !removed {
        return Err(SchedulesApiError::ScheduleNotFound { id: raw_id });
    }
    notify_schedules_changed(&state, owner_project_id);
    Ok(StatusCode::NO_CONTENT)
}

fn ensure_project_exists(
    store: &SqliteStore,
    project_id: &ProjectId,
) -> Result<(), SchedulesApiError> {
    let project = store
        .get_explicit_project(project_id)
        .map_err(SchedulesApiError::from_store)?;
    if project.is_some() {
        Ok(())
    } else {
        Err(SchedulesApiError::ProjectNotFound)
    }
}

fn ensure_conversation_in_project(
    store: &SqliteStore,
    project_id: &ProjectId,
    conversation_id: ConversationId,
) -> Result<(), SchedulesApiError> {
    let conversation = store
        .get_conversation(conversation_id)
        .map_err(SchedulesApiError::from_store)?;
    let Some(conv) = conversation else {
        return Err(SchedulesApiError::ConversationNotFound {
            id: conversation_id.as_i64(),
        });
    };
    if conv.project_id.as_ref() != Some(project_id) {
        return Err(SchedulesApiError::ConversationNotFound {
            id: conversation_id.as_i64(),
        });
    }
    Ok(())
}

async fn run_storage<T, F>(store: &Arc<SqliteStore>, op: F) -> Result<T, SchedulesApiError>
where
    T: Send + 'static,
    F: FnOnce(&SqliteStore) -> Result<T, SchedulesApiError> + Send + 'static,
{
    let store = Arc::clone(store);
    task::spawn_blocking(move || op(&store))
        .await
        .map_err(|err| {
            error!(
                error = &err as &dyn Error,
                "schedule storage blocking task failed"
            );
            SchedulesApiError::Task(err)
        })?
}

fn notify_schedules_changed(state: &SchedulesApiState, project_id: ProjectId) {
    state.schedule_notify.notify_one();
    state.bus.push(ChangeSignal::for_project(
        ChangeTopic::Schedules,
        project_id,
    ));
}
