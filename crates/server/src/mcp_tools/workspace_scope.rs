// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::PathBuf;
use std::sync::Arc;

use beamshift_core::mcp_auth::{McpPrincipal, McpSubject};
use beamshift_core::project::ProjectStore;
use beamshift_core::subagent::{
    SubagentStore, SubagentValidationError, normalize_workspace_subdir,
};
use beamshift_store::StoreError;
use tokio::task;

use crate::task_claims::{ClaimPathError, resolve_project_checkout_context};

use super::McpToolContext;

#[derive(Clone)]
pub(super) struct CallerWorkspaceScope {
    pub(super) workspace_root: PathBuf,
    pub(super) confined_subdir: String,
}

#[derive(Debug)]
pub(super) enum WorkspaceScopeError {
    ProjectNotFound,
    SubagentNotFound,
    InvalidWorkspaceSubdir(SubagentValidationError),
    WorkspaceUnavailable(Box<ClaimPathError>),
    Store(StoreError),
    BlockingTask(task::JoinError),
}

impl fmt::Display for WorkspaceScopeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProjectNotFound => formatter.write_str("Project not found."),
            Self::SubagentNotFound => {
                formatter.write_str("Subagent session not found for this project.")
            }
            Self::InvalidWorkspaceSubdir(err) => {
                write!(formatter, "Invalid workspace subdirectory: {err}")
            }
            Self::WorkspaceUnavailable(err) => {
                write!(formatter, "Failed to resolve workspace directory: {err}")
            }
            Self::Store(err) => write!(formatter, "Workspace storage lookup failed: {err}"),
            Self::BlockingTask(err) => write!(formatter, "Workspace lookup task failed: {err}"),
        }
    }
}

impl Error for WorkspaceScopeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidWorkspaceSubdir(err) => Some(err),
            Self::WorkspaceUnavailable(err) => Some(err.as_ref()),
            Self::Store(err) => Some(err),
            Self::BlockingTask(err) => Some(err),
            Self::ProjectNotFound | Self::SubagentNotFound => None,
        }
    }
}

pub(super) async fn resolve_caller_workspace_scope(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
) -> Result<CallerWorkspaceScope, WorkspaceScopeError> {
    let store = Arc::clone(ctx.store);
    let project_id = principal.project_id.clone();
    let subject = principal.sub.clone();
    let (project, raw_subdir) = task::spawn_blocking(move || {
        let project = store
            .get_project(&project_id)
            .map_err(WorkspaceScopeError::Store)?
            .ok_or(WorkspaceScopeError::ProjectNotFound)?;
        let subdir = if let McpSubject::Subagent(sid) = subject {
            let run = store
                .get_subagent(sid)
                .map_err(WorkspaceScopeError::Store)?
                .filter(|r| r.project_id == project_id)
                .ok_or(WorkspaceScopeError::SubagentNotFound)?;
            run.workspace_subdir
        } else {
            String::new()
        };
        Ok((project, subdir))
    })
    .await
    .map_err(WorkspaceScopeError::BlockingTask)??;

    let confined_subdir = normalize_workspace_subdir(&raw_subdir)
        .map_err(WorkspaceScopeError::InvalidWorkspaceSubdir)?;
    let checkout = resolve_project_checkout_context(&ctx.claim_runtime, &principal.sub, &project)
        .await
        .map_err(|err| WorkspaceScopeError::WorkspaceUnavailable(Box::new(err)))?;

    Ok(CallerWorkspaceScope {
        workspace_root: checkout.caller_host_root,
        confined_subdir,
    })
}

#[must_use]
pub(super) fn join_rel_paths(base: &str, extra: &str) -> String {
    match (base.is_empty(), extra.is_empty()) {
        (true, true) => String::new(),
        (false, true) => base.to_owned(),
        (true, false) => extra.to_owned(),
        (false, false) => format!("{base}/{extra}"),
    }
}
