// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use beamshift_contracts::{
    ApiErrorResponse, CreateIdeaLinkRequest, CreateIdeaRequest, IdeaLinkWire, IdeaRecord,
    UnlinkEntryIdeasRequest, UnlinkEntryIdeasResponse,
};
use beamshift_core::goal::GoalId;
use beamshift_core::idea::{
    FormerLinkKind, Idea, IdeaId, IdeaLink, IdeaStore, MAX_IDEA_WORDS_CHARS, NewIdea, NewIdeaLink,
};
use beamshift_core::project::ProjectId;
use beamshift_store::StoreError;
use tokio::task;
use tracing::error;

use crate::goals_api::normalize_entry_number_value;
use crate::routes::ServerContext;

pub struct IdeaApiError {
    status: StatusCode,
    code: &'static str,
    message: String,
}

impl IdeaApiError {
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
            StoreError::GoalNotOpen { number } => Self::conflict(
                "goal_not_open",
                format!("G{number} is already cleared and cannot accept new ideas."),
            ),
            StoreError::IdeaNotFound { .. } => Self::not_found("idea_not_found", "Idea not found."),
            other => {
                error!(%other, "idea storage operation failed");
                Self::internal("failed to persist idea change")
            }
        }
    }
}

impl IntoResponse for IdeaApiError {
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

pub async fn list_ideas(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
) -> Result<Json<Vec<IdeaRecord>>, IdeaApiError> {
    let store = Arc::clone(&context.store);
    let pid = ProjectId::new(project_id);
    let ideas = task::spawn_blocking(move || store.list_ideas(&pid))
        .await
        .map_err(|_| IdeaApiError::internal("storage task failed"))?
        .map_err(IdeaApiError::from_store)?;

    Ok(Json(ideas.into_iter().map(idea_to_record).collect()))
}

pub async fn create_idea(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<CreateIdeaRequest>,
) -> Result<(StatusCode, Json<IdeaRecord>), IdeaApiError> {
    let words = validate_idea_words(&payload.words)?;
    let link = match payload.link {
        CreateIdeaLinkRequest::Entry { entry_number } => {
            let normalized = normalize_entry_number_value(&entry_number).ok_or_else(|| {
                IdeaApiError::bad_request(
                    "invalid_entry_number",
                    "Entry number must look like #351 or #351.5.",
                )
            })?;
            NewIdeaLink::Entry {
                entry_number: normalized,
            }
        }
        CreateIdeaLinkRequest::Goal { goal_id } => NewIdeaLink::Goal {
            goal_id: GoalId::new(goal_id),
        },
        CreateIdeaLinkRequest::Project => NewIdeaLink::Project,
    };

    let store = Arc::clone(&context.store);
    let input = NewIdea {
        project_id: ProjectId::new(project_id),
        link,
        words,
    };

    let created = task::spawn_blocking(move || store.create_idea(&input))
        .await
        .map_err(|_| IdeaApiError::internal("storage task failed"))?
        .map_err(IdeaApiError::from_store)?;

    Ok((StatusCode::CREATED, Json(idea_to_record(created))))
}

pub async fn relink_to_project(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<Json<IdeaRecord>, IdeaApiError> {
    let store = Arc::clone(&context.store);
    let idea_id = IdeaId::new(id);

    let updated = task::spawn_blocking(move || store.relink_idea_to_project(idea_id))
        .await
        .map_err(|_| IdeaApiError::internal("storage task failed"))?
        .map_err(IdeaApiError::from_store)?;

    Ok(Json(idea_to_record(updated)))
}

pub async fn unlink_entry_ideas(
    State(context): State<Arc<ServerContext>>,
    Path(project_id): Path<String>,
    Json(payload): Json<UnlinkEntryIdeasRequest>,
) -> Result<Json<UnlinkEntryIdeasResponse>, IdeaApiError> {
    let entry_number = normalize_entry_number_value(&payload.entry_number).ok_or_else(|| {
        IdeaApiError::bad_request(
            "invalid_entry_number",
            "Entry number must look like #351 or #351.5.",
        )
    })?;
    let store = Arc::clone(&context.store);
    let pid = ProjectId::new(project_id);

    let relinked = task::spawn_blocking(move || store.unlink_entry_ideas(&pid, &entry_number))
        .await
        .map_err(|_| IdeaApiError::internal("storage task failed"))?
        .map_err(IdeaApiError::from_store)?;

    Ok(Json(UnlinkEntryIdeasResponse { relinked }))
}

pub async fn delete_idea(
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<i64>,
) -> Result<StatusCode, IdeaApiError> {
    let store = Arc::clone(&context.store);
    let idea_id = IdeaId::new(id);

    let deleted = task::spawn_blocking(move || store.delete_idea(idea_id))
        .await
        .map_err(|_| IdeaApiError::internal("storage task failed"))?
        .map_err(IdeaApiError::from_store)?;

    if !deleted {
        return Err(IdeaApiError::not_found("idea_not_found", "Idea not found."));
    }

    Ok(StatusCode::NO_CONTENT)
}

fn validate_idea_words(raw: &str) -> Result<String, IdeaApiError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(IdeaApiError::bad_request(
            "blank_words",
            "Idea words cannot be empty.",
        ));
    }
    if trimmed.chars().count() > MAX_IDEA_WORDS_CHARS {
        return Err(IdeaApiError::bad_request(
            "words_too_long",
            format!("Idea text must be at most {MAX_IDEA_WORDS_CHARS} characters."),
        ));
    }
    Ok(trimmed.to_owned())
}

fn idea_to_record(idea: Idea) -> IdeaRecord {
    let link = match idea.link {
        IdeaLink::Entry { entry_number } => IdeaLinkWire::Entry { entry_number },
        IdeaLink::Goal {
            goal_id,
            goal_number,
            goal_text,
        } => IdeaLinkWire::Goal {
            goal_id: goal_id.as_i64(),
            goal_number,
            goal_text,
        },
        IdeaLink::Project {
            was_for_kind,
            was_for_label,
        } => IdeaLinkWire::Project {
            was_for_kind: was_for_kind.map(|kind| FormerLinkKind::as_str(kind).to_owned()),
            was_for_label,
        },
    };

    IdeaRecord {
        id: idea.id.as_i64(),
        project_id: idea.project_id.into_inner(),
        link,
        words: idea.words,
        recorded_at: idea.recorded_at,
    }
}
