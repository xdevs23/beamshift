// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorResponse, DecideHostCommandRequest, HostCommandDecisionActionWire, HostCommandRecord,
    HostCommandSnapshotRecord, HostCommandStatusWire, HostPromptKindWire,
};
use beamshift_core::host_command::{
    HostCommandDecision, HostCommandDecisionAction, HostCommandDecisionRejection, HostCommandId,
    HostCommandRequest, HostCommandStatus, HostCommandStore, HostPromptKind, SecretAnswer,
};
use beamshift_store::{SqliteStore, StoreError};
use tokio::task;
use tracing::error;

use crate::routes::ServerContext;

const RECENT_HOST_COMMANDS: usize = 50;

pub enum HostCommandApiError {
    NotFound,
    AlreadyConcluded { status: HostCommandStatus },
    Rejected(HostCommandDecisionRejection),
    Storage,
}

impl IntoResponse for HostCommandApiError {
    fn into_response(self) -> Response {
        let (status, code, message) = match self {
            Self::NotFound => (
                StatusCode::NOT_FOUND,
                "host_command_not_found",
                String::from("Host command request not found."),
            ),
            Self::AlreadyConcluded { status } => (
                StatusCode::CONFLICT,
                "host_command_concluded",
                format!("Request already {status}."),
            ),
            Self::Rejected(rejection) => (
                StatusCode::BAD_REQUEST,
                rejection_code(rejection),
                rejection.to_string(),
            ),
            Self::Storage => (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal_error",
                String::from("Failed to access host command requests."),
            ),
        };
        (
            status,
            Json(ApiErrorResponse {
                code: code.to_owned(),
                message,
            }),
        )
            .into_response()
    }
}

pub async fn list_host_commands(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<HostCommandSnapshotRecord>, HostCommandApiError> {
    let snapshot = run_storage(&context.store, |store| {
        store.list_host_commands(RECENT_HOST_COMMANDS)
    })
    .await?;
    Ok(Json(HostCommandSnapshotRecord {
        open: snapshot
            .open
            .into_iter()
            .map(host_command_to_record)
            .collect(),
        recent: snapshot
            .recent
            .into_iter()
            .map(host_command_to_record)
            .collect(),
    }))
}

pub async fn decide_host_command(
    State(context): State<Arc<ServerContext>>,
    Path(raw_id): Path<String>,
    Json(payload): Json<DecideHostCommandRequest>,
) -> Result<Json<HostCommandRecord>, HostCommandApiError> {
    let id = HostCommandId::new(&raw_id).map_err(|_| HostCommandApiError::NotFound)?;
    let request = read_request(&context.store, &id)
        .await?
        .ok_or(HostCommandApiError::NotFound)?;
    if request.status != HostCommandStatus::Pending {
        return Err(HostCommandApiError::AlreadyConcluded {
            status: request.status,
        });
    }
    let decision = HostCommandDecision::new(
        wire_to_action(payload.action),
        request.prompt_kind,
        &payload.reason,
        SecretAnswer::new(payload.answer),
    )
    .map_err(HostCommandApiError::Rejected)?;

    let status = decision.status();
    let deny_reason = decision.deny_reason().to_owned();
    let decided_id = id.clone();
    let decided = run_storage(&context.store, move |store| {
        store.decide_host_command(&decided_id, status, &deny_reason)
    })
    .await?;
    let Some(decided) = decided else {
        return Err(read_request(&context.store, &id).await?.map_or(
            HostCommandApiError::NotFound,
            |current| HostCommandApiError::AlreadyConcluded {
                status: current.status,
            },
        ));
    };

    context.hostdo.resolve(&id, decision);
    Ok(Json(host_command_to_record(decided)))
}

async fn read_request(
    store: &Arc<SqliteStore>,
    id: &HostCommandId,
) -> Result<Option<HostCommandRequest>, HostCommandApiError> {
    let id = id.clone();
    run_storage(store, move |store| store.get_host_command(&id)).await
}

async fn run_storage<T, F>(store: &Arc<SqliteStore>, work: F) -> Result<T, HostCommandApiError>
where
    F: FnOnce(&SqliteStore) -> Result<T, StoreError> + Send + 'static,
    T: Send + 'static,
{
    let store = Arc::clone(store);
    task::spawn_blocking(move || work(&store))
        .await
        .map_err(|err| {
            error!(%err, "host command storage task failed");
            HostCommandApiError::Storage
        })?
        .map_err(|err| {
            error!(%err, "host command storage operation failed");
            HostCommandApiError::Storage
        })
}

fn host_command_to_record(request: HostCommandRequest) -> HostCommandRecord {
    HostCommandRecord {
        id: request.id.as_str().to_owned(),
        vm_id: request.vm_id,
        project: request.project,
        cwd: request.cwd,
        description: request.description,
        reason: request.reason,
        command: request.command,
        detached: request.detached,
        prompt_kind: request.prompt_kind.map(prompt_kind_to_wire),
        prompt_text: request.prompt_text,
        status: status_to_wire(request.status),
        deny_reason: request.deny_reason,
        created_at: request.created_at,
        updated_at: request.updated_at,
        decided_at: request.decided_at,
    }
}

const fn status_to_wire(status: HostCommandStatus) -> HostCommandStatusWire {
    match status {
        HostCommandStatus::Pending => HostCommandStatusWire::Pending,
        HostCommandStatus::Approved => HostCommandStatusWire::Approved,
        HostCommandStatus::Denied => HostCommandStatusWire::Denied,
        HostCommandStatus::Answered => HostCommandStatusWire::Answered,
        HostCommandStatus::Cancelled => HostCommandStatusWire::Cancelled,
        HostCommandStatus::Expired => HostCommandStatusWire::Expired,
    }
}

const fn prompt_kind_to_wire(kind: HostPromptKind) -> HostPromptKindWire {
    match kind {
        HostPromptKind::Input => HostPromptKindWire::Input,
        HostPromptKind::Notification => HostPromptKindWire::Notification,
    }
}

const fn wire_to_action(wire: HostCommandDecisionActionWire) -> HostCommandDecisionAction {
    match wire {
        HostCommandDecisionActionWire::Approve => HostCommandDecisionAction::Approve,
        HostCommandDecisionActionWire::Deny => HostCommandDecisionAction::Deny,
        HostCommandDecisionActionWire::Answer => HostCommandDecisionAction::Answer,
        HostCommandDecisionActionWire::Acknowledge => HostCommandDecisionAction::Acknowledge,
    }
}

const fn rejection_code(rejection: HostCommandDecisionRejection) -> &'static str {
    match rejection {
        HostCommandDecisionRejection::ActionDoesNotFit { .. } => "host_command_action_mismatch",
        HostCommandDecisionRejection::ReasonWithoutDeny => "host_command_reason_without_deny",
        HostCommandDecisionRejection::ReasonTooLong => "host_command_reason_too_long",
        HostCommandDecisionRejection::AnswerWithoutAnswerAction => {
            "host_command_answer_without_answer_action"
        }
        HostCommandDecisionRejection::AnswerBlank => "host_command_answer_blank",
    }
}
