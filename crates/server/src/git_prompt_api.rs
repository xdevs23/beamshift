// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use beamshift_contracts::{
    GitPromptListResponse, GitPromptRespondRequest, GitPromptRespondResponse,
};

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::git_prompt::GitPromptRespondError;
use crate::routes::ServerContext;

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route("/api/git/prompts", get(list_git_prompts))
        .route("/api/git/prompts/{id}/respond", post(respond_git_prompt))
}

pub async fn list_git_prompts(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Json<GitPromptListResponse> {
    let prompts = context.git_prompts.list_prompts(&session);
    Json(GitPromptListResponse { prompts })
}

pub async fn respond_git_prompt(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(id): Path<String>,
    Json(payload): Json<GitPromptRespondRequest>,
) -> Result<Json<GitPromptRespondResponse>, ApiError> {
    let response = context
        .git_prompts
        .respond(&session, &id, payload)
        .map_err(map_respond_error)?;
    Ok(Json(response))
}

fn map_respond_error(err: GitPromptRespondError) -> ApiError {
    match err {
        GitPromptRespondError::NotFound => {
            ApiError::not_found("git_prompt_not_found", "Git prompt not found.")
        }
        GitPromptRespondError::EmptyValue => {
            ApiError::bad_request("git_prompt_empty_value", "Response value cannot be empty.")
        }
        GitPromptRespondError::InvalidControlChar => ApiError::bad_request(
            "git_prompt_invalid_value",
            "Response value cannot contain line breaks or control characters.",
        ),
        GitPromptRespondError::AlreadyResolved => ApiError::conflict(
            "git_prompt_already_resolved",
            "This Git prompt has already been resolved or cancelled.",
        ),
    }
}
