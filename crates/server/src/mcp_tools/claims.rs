// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use beamshift_core::board::TaskId;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal};
use beamshift_core::project::{ProjectId, ProjectStore};
use beamshift_core::task_claim::{
    ClaimConflict, ClaimIsolationMode, ClaimRevocationReason, TaskClaimRevocation,
};
use beamshift_store::{AcquireTaskClaimInput, SqliteStore, StoreError};
use serde_json::Value;
use tokio::task;

use crate::task_claims::{
    ClaimLivenessRuntime, format_owner_label, is_subject_alive, resolve_and_verify_claim_path,
    resolve_caller_host_root,
};

use super::types::{
    CallToolResult, ClaimConflictOutput, ClaimOutput, ClaimRevocationOutput, ClaimTaskArgs,
    ClaimTaskOutput, ForceUnclaimTaskArgs, ReleaseClaimArgs, ReleaseClaimOutput,
    TaskMutationOutput,
};
use super::{
    McpToolContext, ToolCallError, encode_json_result, parse_args, require_permission, run_store,
};

pub(super) async fn handle_claim_task(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksClaim)?;
    let args: ClaimTaskArgs = parse_args(arguments)?;
    let isolation_mode = args
        .isolation_mode
        .parse::<ClaimIsolationMode>()
        .map_err(ToolCallError::InvalidClaimIsolationMode)?;
    let task_id = TaskId::new(args.task_id);
    let force_takeover = args.force_takeover.unwrap_or(false);

    let store_for_lookup = Arc::clone(ctx.store);
    let project_id = principal.project_id.clone();
    let (project, existing_claim) = run_store(move || {
        let project = store_for_lookup.get_project(&project_id)?.ok_or_else(|| {
            StoreError::ProjectNotFound {
                id: project_id.as_str().to_owned(),
            }
        })?;
        let existing = store_for_lookup.get_task_claim(task_id)?;
        Ok((project, existing))
    })
    .await?;

    let existing_owner_alive = match &existing_claim {
        Some(existing) if existing.project_id == principal.project_id => {
            Some(is_subject_alive(ctx.claim_runtime, &existing.owner_subject).await)
        }
        _ => None,
    };

    if let Some(refusal) = preflight_existing_claim_conflict(
        ctx.claim_runtime,
        &principal.project_id,
        existing_claim.as_ref(),
        existing_owner_alive,
        force_takeover,
    )
    .await?
    {
        return Ok(refusal);
    }

    let reusing_dead_claim_path = match (&existing_claim, existing_owner_alive) {
        (Some(existing), Some(false)) if force_takeover => existing.canonical_path.clone(),
        _ => None,
    };

    let caller_host_root =
        resolve_caller_host_root(ctx.claim_runtime, &principal.sub, &project).await;
    let project_root = PathBuf::from(&project.root_path);
    let raw_path = args.path.clone();
    let canonical_path = task::spawn_blocking(move || {
        resolve_and_verify_claim_path(
            isolation_mode,
            raw_path.as_deref(),
            &caller_host_root,
            &project_root,
            reusing_dead_claim_path.as_deref(),
        )
    })
    .await
    .map_err(ToolCallError::StorageJoin)?
    .map_err(|err| ToolCallError::ClaimPath(Box::new(err)))?;

    let owner_label = format_owner_label(&principal.sub);
    let input = AcquireTaskClaimInput {
        project_id: principal.project_id.clone(),
        task_id,
        isolation_mode,
        canonical_path,
        owner_subject: principal.sub.clone(),
        owner_label,
        force_takeover,
        existing_same_task_owner_alive: existing_owner_alive,
        actor: principal.event_actor(),
    };

    let store_for_acquire = Arc::clone(ctx.store);
    let acquire_result = task::spawn_blocking(move || store_for_acquire.acquire_task_claim(&input))
        .await
        .map_err(ToolCallError::StorageJoin)?;

    match acquire_result {
        Ok(outcome) => {
            ctx.bus.push(ChangeSignal::for_project(
                ChangeTopic::Board,
                principal.project_id.clone(),
            ));
            let caller_alive =
                is_subject_alive(ctx.claim_runtime, &outcome.claim.owner_subject).await;
            encode_json_result(&ClaimTaskOutput {
                claim: ClaimOutput::from_claim(&outcome.claim, caller_alive),
                task: TaskMutationOutput::from_task(&outcome.task),
                replaced_owner_label: outcome.replaced_claim.map(|prev| prev.owner_label),
            })
        }
        Err(StoreError::TaskClaimConflict(conflict)) => {
            let output = build_conflict_output(ctx.claim_runtime, &conflict).await;
            CallToolResult::json_error(&output).map_err(ToolCallError::SerializeOutput)
        }
        Err(other) => Err(ToolCallError::Store(other)),
    }
}

pub(super) async fn handle_release_claim(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksClaim)?;
    let args: ReleaseClaimArgs = parse_args(arguments)?;
    let task_id = TaskId::new(args.task_id);
    let return_to_ready = args.return_to_ready.unwrap_or(false);

    let store = Arc::clone(ctx.store);
    let project_id = principal.project_id.clone();
    let subject = principal.sub.clone();
    let actor = principal.event_actor();
    let outcome = run_store(move || {
        store.release_own_task_claim(&project_id, task_id, &subject, return_to_ready, &actor)
    })
    .await?;

    let Some(released) = outcome else {
        return encode_json_result(&ReleaseClaimOutput {
            released: false,
            task_id: args.task_id,
            previous_owner_label: None,
            task: None,
        });
    };

    ctx.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        principal.project_id.clone(),
    ));
    encode_json_result(&ReleaseClaimOutput {
        released: true,
        task_id: args.task_id,
        previous_owner_label: Some(released.released_claim.owner_label),
        task: released.task.as_ref().map(TaskMutationOutput::from_task),
    })
}

pub(super) async fn handle_force_unclaim_task(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksClaim)?;
    let args: ForceUnclaimTaskArgs = parse_args(arguments)?;
    let task_id = TaskId::new(args.task_id);
    let return_to_ready = args.return_to_ready.unwrap_or(false);

    let store_lookup = Arc::clone(ctx.store);
    let existing = run_store(move || store_lookup.get_task_claim(task_id)).await?;
    let Some(existing) = existing.filter(|claim| claim.project_id == principal.project_id) else {
        return Err(ToolCallError::TaskNotClaimed(args.task_id));
    };

    let owner_alive = is_subject_alive(ctx.claim_runtime, &existing.owner_subject).await;
    if owner_alive {
        let conflict = ClaimConflict::OwnerStillRunning {
            existing: Box::new(existing),
        };
        let output = build_conflict_output(ctx.claim_runtime, &conflict).await;
        return CallToolResult::json_error(&output).map_err(ToolCallError::SerializeOutput);
    }

    let caller_label = format_owner_label(&principal.sub);
    let store_release = Arc::clone(ctx.store);
    let project_id = principal.project_id.clone();
    let actor = principal.event_actor();
    let outcome = run_store(move || {
        store_release.force_release_task_claim(
            &project_id,
            task_id,
            ClaimRevocationReason::ForceReleased,
            Some(&caller_label),
            return_to_ready,
            &actor,
        )
    })
    .await?;

    let Some(released) = outcome else {
        return Err(ToolCallError::TaskNotClaimed(args.task_id));
    };

    ctx.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        principal.project_id.clone(),
    ));
    encode_json_result(&ReleaseClaimOutput {
        released: true,
        task_id: args.task_id,
        previous_owner_label: Some(released.released_claim.owner_label),
        task: released.task.as_ref().map(TaskMutationOutput::from_task),
    })
}

pub(super) async fn ensure_not_revoked(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    task_id: TaskId,
) -> Result<(), ToolCallError> {
    let store = Arc::clone(store);
    let project_id = principal.project_id.clone();
    let subject = principal.sub.clone();
    let revocation =
        run_store(move || store.active_claim_revocation_for_task(&project_id, &subject, task_id))
            .await?;
    if let Some(rev) = revocation {
        return Err(ToolCallError::ClaimRevoked(Box::new(rev)));
    }
    Ok(())
}

pub(super) async fn load_project_claim_outputs(
    runtime: ClaimLivenessRuntime<'_>,
    project_id: &ProjectId,
) -> Result<HashMap<TaskId, ClaimOutput>, ToolCallError> {
    let store = Arc::clone(runtime.store());
    let project_id = project_id.clone();
    let claims = run_store(move || store.list_project_claims(&project_id)).await?;
    let mut outputs = HashMap::with_capacity(claims.len());
    for claim in claims {
        let alive = is_subject_alive(runtime, &claim.owner_subject).await;
        let _prev = outputs.insert(claim.task_id, ClaimOutput::from_claim(&claim, alive));
    }
    Ok(outputs)
}

pub(super) async fn load_pending_revocation_outputs(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    task_id: Option<TaskId>,
) -> Result<Vec<ClaimRevocationOutput>, ToolCallError> {
    let store = Arc::clone(store);
    let project_id = principal.project_id.clone();
    let subject = principal.sub.clone();
    let items = run_store(move || {
        store.list_unacknowledged_claim_revocations(&project_id, &subject, task_id)
    })
    .await?;
    Ok(items.iter().map(ClaimRevocationOutput::from).collect())
}

pub(super) fn format_revocation_stop_message(rev: &TaskClaimRevocation) -> String {
    match &rev.new_owner_label {
        Some(new_owner) => format!(
            "STOP: Your claim on task #{} was revoked ({} by {new_owner}). Stop working on this task unless you re-claim it.",
            rev.task_id,
            rev.reason.describe()
        ),
        None => format!(
            "STOP: Your claim on task #{} was revoked ({}). Stop working on this task unless you re-claim it.",
            rev.task_id,
            rev.reason.describe()
        ),
    }
}

async fn preflight_existing_claim_conflict(
    runtime: ClaimLivenessRuntime<'_>,
    project_id: &ProjectId,
    existing_claim: Option<&beamshift_core::task_claim::TaskClaim>,
    existing_owner_alive: Option<bool>,
    force_takeover: bool,
) -> Result<Option<CallToolResult>, ToolCallError> {
    let Some(existing) = existing_claim.filter(|claim| &claim.project_id == project_id) else {
        return Ok(None);
    };
    let conflict = if !force_takeover {
        ClaimConflict::TaskAlreadyClaimed {
            existing: Box::new(existing.clone()),
        }
    } else if existing_owner_alive != Some(false) {
        ClaimConflict::OwnerStillRunning {
            existing: Box::new(existing.clone()),
        }
    } else {
        return Ok(None);
    };
    let output = build_conflict_output(runtime, &conflict).await;
    CallToolResult::json_error(&output)
        .map(Some)
        .map_err(ToolCallError::SerializeOutput)
}

async fn build_conflict_output(
    runtime: ClaimLivenessRuntime<'_>,
    conflict: &ClaimConflict,
) -> ClaimConflictOutput {
    let conflicting_claim = match conflict.conflicting_claim() {
        Some(claim) => {
            let alive = is_subject_alive(runtime, &claim.owner_subject).await;
            Some(ClaimOutput::from_claim(claim, alive))
        }
        None => None,
    };
    let hint = match (conflict, &conflicting_claim) {
        (ClaimConflict::TaskAlreadyClaimed { .. }, Some(claim)) if !claim.owner_alive => {
            Some(String::from(
                "The current holder's session is no longer running. Re-run board_claim_task with force_takeover: true or call board_force_unclaim_task to take over.",
            ))
        }
        (ClaimConflict::TaskAlreadyClaimed { .. }, Some(claim)) if claim.owner_alive => {
            Some(format!(
                "{} is still running. Coordinate with that session or pick another task.",
                claim.owner_label
            ))
        }
        _ => None,
    };
    ClaimConflictOutput {
        code: conflict.code(),
        error: conflict.to_string(),
        conflicting_claim,
        hint,
    }
}
