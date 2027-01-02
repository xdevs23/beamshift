// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use beamshift_core::board::{BoardStore, TaskId, TaskStatus};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use beamshift_core::project::{Project, ProjectId, ProjectStore};
use beamshift_core::task_claim::{
    ClaimConflict, ClaimIsolationMode, ClaimRevocationReason, ExpectedClaimHolder, SubjectLiveness,
    TaskClaim, TaskClaimRevocation,
};
use beamshift_store::{
    AcquireTaskClaimInput, ForceReleaseTaskClaimInput, ReleaseOwnTaskClaimInput, SqliteStore,
    StoreError,
};
use serde_json::Value;
use tokio::task;

use crate::task_claims::{
    ClaimRuntime, format_owner_label, probe_subject, resolve_and_verify_claim_path,
    resolve_project_checkout_context,
};

use super::scope::is_task_authorized_in_store;
use super::types::{
    CallToolResult, ClaimConflictOutput, ClaimOutput, ClaimRevocationOutput, ClaimTaskArgs,
    ClaimTaskOutput, ForceUnclaimTaskArgs, ReleaseClaimArgs, ReleaseClaimOutput,
    TaskMutationOutput,
};
use super::{
    McpToolContext, ToolCallError, encode_json_result, parse_args, require_permission, run_store,
};

pub(super) async fn require_task_in_scope(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    task_id: TaskId,
) -> Result<(), ToolCallError> {
    if principal.scoped_task_id.is_none() {
        return Ok(());
    }
    let store = Arc::clone(store);
    let principal = principal.clone();
    let authorized =
        run_store(move || is_task_authorized_in_store(&store, task_id, &principal)).await?;
    if !authorized {
        return Err(ToolCallError::TaskNotFound);
    }
    Ok(())
}

async fn resolve_claim_isolation_mode(
    requested: Option<ClaimIsolationMode>,
    project: &Project,
    raw_path: Option<&str>,
    checkout_ctx: &crate::task_claims::ProjectCheckoutContext,
) -> Result<ClaimIsolationMode, ToolCallError> {
    if let Some(mode) = requested {
        return Ok(mode);
    }
    let project_for_git = project.clone();
    let backend = task::spawn_blocking(move || {
        crate::git_repos::resolve_project_worktree_backend(&project_for_git)
    })
    .await
    .map_err(ToolCallError::StorageJoin)?;
    match backend {
        Some(crate::git_repos::ProjectWorktreeBackend::SingleGit(_)) => {
            Ok(ClaimIsolationMode::Worktree)
        }
        Some(crate::git_repos::ProjectWorktreeBackend::RepoManifest(_)) => {
            let has_explicit_path = raw_path.is_some_and(|value| !value.trim().is_empty());
            if has_explicit_path {
                return Ok(ClaimIsolationMode::Worktree);
            }
            let primary = checkout_ctx.primary_checkout.clone();
            let caller = checkout_ctx.caller_host_root.clone();
            let in_isolated_worktree = task::spawn_blocking(move || {
                match (
                    std::fs::canonicalize(&primary),
                    std::fs::canonicalize(&caller),
                ) {
                    (Ok(p), Ok(c)) => c.is_dir() && c != p,
                    _ => false,
                }
            })
            .await
            .map_err(ToolCallError::StorageJoin)?;
            Ok(if in_isolated_worktree {
                ClaimIsolationMode::Worktree
            } else {
                ClaimIsolationMode::InTree
            })
        }
        None => Ok(ClaimIsolationMode::InTree),
    }
}

pub(super) async fn handle_claim_task(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardTasksClaim)?;
    let args: ClaimTaskArgs = parse_args(arguments)?;
    let requested_isolation_mode = args
        .isolation_mode
        .as_deref()
        .map(str::parse::<ClaimIsolationMode>)
        .transpose()
        .map_err(ToolCallError::InvalidClaimIsolationMode)?;
    let task_id = TaskId::new(args.task_id);
    let force_takeover = args.force_takeover.unwrap_or(false);

    require_task_in_scope(ctx.store, principal, task_id).await?;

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

    let same_project_existing =
        existing_claim.filter(|claim| claim.project_id == principal.project_id);
    let existing_owner_liveness = match &same_project_existing {
        Some(existing) => {
            Some(probe_subject(ctx.claim_runtime.liveness.as_ref(), &existing.owner_subject).await)
        }
        None => None,
    };

    if let Some(refusal) = preflight_existing_claim_conflict(
        &ctx.claim_runtime,
        &principal.sub,
        same_project_existing.as_ref(),
        existing_owner_liveness,
        force_takeover,
    )
    .await?
    {
        return Ok(refusal);
    }

    let expected_holder = same_project_existing
        .as_ref()
        .filter(|_| force_takeover)
        .map(|existing| ExpectedClaimHolder {
            owner_subject: existing.owner_subject.clone(),
            claimed_at: existing.claimed_at,
        });
    let reusing_dead_claim_path = match (&same_project_existing, existing_owner_liveness) {
        (Some(existing), Some(SubjectLiveness::Dead)) if force_takeover => {
            existing.canonical_path.clone()
        }
        _ => None,
    };

    let checkout_ctx =
        resolve_project_checkout_context(&ctx.claim_runtime, &principal.sub, &project)
            .await
            .map_err(|err| ToolCallError::ClaimPath(Box::new(err)))?;
    let raw_path = args.path.clone();
    let isolation_mode = resolve_claim_isolation_mode(
        requested_isolation_mode,
        &project,
        raw_path.as_deref(),
        &checkout_ctx,
    )
    .await?;
    let canonical_path = task::spawn_blocking(move || {
        resolve_and_verify_claim_path(
            isolation_mode,
            raw_path.as_deref(),
            &checkout_ctx,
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
        existing_same_task_owner_liveness: existing_owner_liveness,
        expected_holder,
        write_guard: Some(principal.task_write_guard(true)),
        actor: principal.event_actor(),
    };
    commit_task_claim(ctx, principal, input).await
}

async fn commit_task_claim(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    input: AcquireTaskClaimInput,
) -> Result<CallToolResult, ToolCallError> {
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
            let caller_liveness = probe_subject(
                ctx.claim_runtime.liveness.as_ref(),
                &outcome.claim.owner_subject,
            )
            .await;
            let store_creators = Arc::clone(ctx.store);
            let project_id = principal.project_id.clone();
            let role_id = principal.role_id;
            let task_for_creators = outcome.task.clone();
            let creators = run_store(move || {
                super::resolve_mcp_creators(
                    &store_creators,
                    &project_id,
                    role_id,
                    &[&task_for_creators],
                )
            })
            .await?;
            encode_json_result(&ClaimTaskOutput {
                claim: ClaimOutput::from_claim(&outcome.claim, caller_liveness),
                task: TaskMutationOutput::from_task_with_creators(&outcome.task, &creators),
                replaced_owner_label: outcome.replaced_claim.map(|prev| prev.owner_label),
            })
        }
        Err(StoreError::TaskClaimConflict(conflict)) => {
            let output = build_conflict_output(&ctx.claim_runtime, &conflict).await;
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

    require_task_in_scope(ctx.store, principal, task_id).await?;

    let store = Arc::clone(ctx.store);
    let input = ReleaseOwnTaskClaimInput {
        project_id: principal.project_id.clone(),
        task_id,
        owner_subject: principal.sub.clone(),
        return_to_ready,
        write_guard: Some(principal.task_write_guard(true)),
        actor: principal.event_actor(),
    };
    let outcome = run_store(move || store.release_own_task_claim(&input)).await?;

    let Some(released) = outcome else {
        return encode_json_result(&ReleaseClaimOutput {
            released: false,
            task_id: args.task_id,
            returned_to_ready: false,
            status_note: None,
            previous_owner_label: None,
            task: None,
        });
    };

    ctx.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        principal.project_id.clone(),
    ));
    let task_output = match released.task.as_ref() {
        Some(task) => {
            let store_creators = Arc::clone(ctx.store);
            let project_id = principal.project_id.clone();
            let role_id = principal.role_id;
            let task_for_creators = task.clone();
            let creators = run_store(move || {
                super::resolve_mcp_creators(
                    &store_creators,
                    &project_id,
                    role_id,
                    &[&task_for_creators],
                )
            })
            .await?;
            Some(TaskMutationOutput::from_task_with_creators(task, &creators))
        }
        None => None,
    };
    encode_json_result(&ReleaseClaimOutput {
        released: true,
        task_id: args.task_id,
        returned_to_ready: released.returned_to_ready,
        status_note: released.status_note,
        previous_owner_label: Some(released.released_claim.owner_label),
        task: task_output,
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

    require_task_in_scope(ctx.store, principal, task_id).await?;

    let store_lookup = Arc::clone(ctx.store);
    let existing = run_store(move || store_lookup.get_task_claim(task_id)).await?;
    let Some(existing) = existing.filter(|claim| claim.project_id == principal.project_id) else {
        return Err(ToolCallError::TaskNotClaimed(args.task_id));
    };

    let liveness =
        probe_subject(ctx.claim_runtime.liveness.as_ref(), &existing.owner_subject).await;
    match liveness {
        SubjectLiveness::Dead => {}
        SubjectLiveness::Alive => {
            let conflict = ClaimConflict::OwnerStillRunning {
                existing: Box::new(existing),
            };
            let output = build_conflict_output_with_liveness(&conflict, Some(liveness));
            return CallToolResult::json_error(&output).map_err(ToolCallError::SerializeOutput);
        }
        SubjectLiveness::Unknown => {
            let conflict = ClaimConflict::OwnerLivenessUnknown {
                existing: Box::new(existing),
            };
            let output = build_conflict_output_with_liveness(&conflict, Some(liveness));
            return CallToolResult::json_error(&output).map_err(ToolCallError::SerializeOutput);
        }
    }

    let expected_holder = ExpectedClaimHolder {
        owner_subject: existing.owner_subject,
        claimed_at: existing.claimed_at,
    };
    let caller_label = format_owner_label(&principal.sub);
    let store_release = Arc::clone(ctx.store);
    let input = ForceReleaseTaskClaimInput {
        project_id: principal.project_id.clone(),
        task_id,
        reason: ClaimRevocationReason::ForceReleased,
        new_owner_label: Some(caller_label),
        return_to_ready,
        expected_holder: Some(expected_holder),
        write_guard: Some(principal.task_write_guard(true)),
        actor: principal.event_actor(),
    };
    let release_result =
        task::spawn_blocking(move || store_release.force_release_task_claim(&input))
            .await
            .map_err(ToolCallError::StorageJoin)?;

    let released = match release_result {
        Ok(Some(released)) => released,
        Ok(None) => return Err(ToolCallError::TaskNotClaimed(args.task_id)),
        Err(StoreError::TaskClaimConflict(conflict)) => {
            let output = build_conflict_output(&ctx.claim_runtime, &conflict).await;
            return CallToolResult::json_error(&output).map_err(ToolCallError::SerializeOutput);
        }
        Err(other) => return Err(ToolCallError::Store(other)),
    };

    ctx.bus.push(ChangeSignal::for_project(
        ChangeTopic::Board,
        principal.project_id.clone(),
    ));
    let task_output = match released.task.as_ref() {
        Some(task) => {
            let store_creators = Arc::clone(ctx.store);
            let project_id = principal.project_id.clone();
            let role_id = principal.role_id;
            let task_for_creators = task.clone();
            let creators = run_store(move || {
                super::resolve_mcp_creators(
                    &store_creators,
                    &project_id,
                    role_id,
                    &[&task_for_creators],
                )
            })
            .await?;
            Some(TaskMutationOutput::from_task_with_creators(task, &creators))
        }
        None => None,
    };
    encode_json_result(&ReleaseClaimOutput {
        released: true,
        task_id: args.task_id,
        returned_to_ready: released.returned_to_ready,
        status_note: released.status_note,
        previous_owner_label: Some(released.released_claim.owner_label),
        task: task_output,
    })
}

pub(super) async fn ensure_no_live_foreign_claim(
    runtime: &ClaimRuntime,
    principal: &McpPrincipal,
    task_id: TaskId,
    target_status: Option<TaskStatus>,
    changing_track: bool,
    changing_parent: bool,
) -> Result<(), ToolCallError> {
    if target_status.is_none() && !changing_track && !changing_parent {
        return Ok(());
    }
    let check_subtasks = target_status == Some(TaskStatus::Recorded) || changing_track;
    let store = Arc::clone(runtime.store());
    let project_id = principal.project_id.clone();
    let caller_subject = principal.sub.clone();

    let (revocation, foreign_claims) = run_store(move || {
        let mut rev =
            store.active_claim_revocation_for_task(&project_id, &caller_subject, task_id)?;
        if rev.is_none()
            && let Some(parent_id) = store
                .get_task(task_id)?
                .and_then(|task| task.parent_task_id)
        {
            rev =
                store.active_claim_revocation_for_task(&project_id, &caller_subject, parent_id)?;
        }
        if let Some(active_rev) = rev {
            return Ok((Some(active_rev), Vec::new()));
        }
        let project_claims = store.list_project_claims(&project_id)?;
        let mut target_ids = HashSet::new();
        target_ids.extend([task_id]);
        if check_subtasks {
            let board = store.load_board(&project_id)?;
            for task in board.tasks {
                if task.parent_task_id == Some(task_id) {
                    target_ids.extend([task.id]);
                }
            }
        }
        let foreign: Vec<TaskClaim> = project_claims
            .into_iter()
            .filter(|claim| {
                target_ids.contains(&claim.task_id) && claim.owner_subject != caller_subject
            })
            .collect();
        Ok((None, foreign))
    })
    .await?;

    if let Some(active_rev) = revocation {
        return Err(ToolCallError::ClaimRevoked(Box::new(active_rev)));
    }

    if foreign_claims.is_empty() {
        return Ok(());
    }

    let subjects: Vec<McpSubject> = foreign_claims
        .iter()
        .map(|claim| claim.owner_subject.clone())
        .collect();
    let liveness_map = runtime.liveness.probe_subjects(&subjects).await;

    for claim in foreign_claims {
        let liveness = liveness_map
            .get(&claim.owner_subject)
            .copied()
            .unwrap_or(SubjectLiveness::Unknown);
        if liveness.is_alive_or_unknown() {
            return Err(ToolCallError::TaskClaimedByAnotherSession {
                task_id: task_id.as_i64(),
                claimed_task_id: claim.task_id.as_i64(),
                owner_label: claim.owner_label,
                liveness,
            });
        }
    }
    Ok(())
}

pub(super) async fn load_claim_outputs_for_tasks(
    runtime: &ClaimRuntime,
    project_id: &ProjectId,
    only_task_ids: Option<&HashSet<TaskId>>,
) -> Result<HashMap<TaskId, ClaimOutput>, ToolCallError> {
    let store = Arc::clone(runtime.store());
    let project_id = project_id.clone();
    let claims = run_store(move || store.list_project_claims(&project_id)).await?;
    let filtered: Vec<TaskClaim> = match only_task_ids {
        Some(wanted) => claims
            .into_iter()
            .filter(|claim| wanted.contains(&claim.task_id))
            .collect(),
        None => claims,
    };
    if filtered.is_empty() {
        return Ok(HashMap::new());
    }
    let subjects: Vec<McpSubject> = filtered
        .iter()
        .map(|claim| claim.owner_subject.clone())
        .collect();
    let liveness_map = runtime.liveness.probe_subjects(&subjects).await;
    let mut outputs = HashMap::with_capacity(filtered.len());
    for claim in filtered {
        let liveness = liveness_map
            .get(&claim.owner_subject)
            .copied()
            .unwrap_or(SubjectLiveness::Unknown);
        drop(outputs.insert(claim.task_id, ClaimOutput::from_claim(&claim, liveness)));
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

pub(super) async fn consume_pending_revocation_outputs(
    store: &Arc<SqliteStore>,
    principal: &McpPrincipal,
    task_id: Option<TaskId>,
) -> Result<Vec<ClaimRevocationOutput>, ToolCallError> {
    let store = Arc::clone(store);
    let project_id = principal.project_id.clone();
    let subject = principal.sub.clone();
    let items = run_store(move || {
        store.consume_unacknowledged_claim_revocations(&project_id, &subject, task_id)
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
    runtime: &ClaimRuntime,
    caller_subject: &McpSubject,
    existing_claim: Option<&TaskClaim>,
    existing_owner_liveness: Option<SubjectLiveness>,
    force_takeover: bool,
) -> Result<Option<CallToolResult>, ToolCallError> {
    let Some(existing) = existing_claim else {
        return Ok(None);
    };
    let conflict = if existing.owner_subject == *caller_subject {
        ClaimConflict::AlreadyHeldByCaller {
            existing: Box::new(existing.clone()),
        }
    } else if !force_takeover {
        ClaimConflict::TaskAlreadyClaimed {
            existing: Box::new(existing.clone()),
        }
    } else {
        match existing_owner_liveness {
            Some(SubjectLiveness::Dead) => return Ok(None),
            Some(SubjectLiveness::Alive) => ClaimConflict::OwnerStillRunning {
                existing: Box::new(existing.clone()),
            },
            Some(SubjectLiveness::Unknown) | None => ClaimConflict::OwnerLivenessUnknown {
                existing: Box::new(existing.clone()),
            },
        }
    };
    let output = match existing_owner_liveness {
        Some(liveness) => build_conflict_output_with_liveness(&conflict, Some(liveness)),
        None => build_conflict_output(runtime, &conflict).await,
    };
    CallToolResult::json_error(&output)
        .map(Some)
        .map_err(ToolCallError::SerializeOutput)
}

async fn build_conflict_output(
    runtime: &ClaimRuntime,
    conflict: &ClaimConflict,
) -> ClaimConflictOutput {
    let liveness = match conflict.conflicting_claim() {
        Some(claim) => Some(probe_subject(runtime.liveness.as_ref(), &claim.owner_subject).await),
        None => None,
    };
    build_conflict_output_with_liveness(conflict, liveness)
}

fn build_conflict_output_with_liveness(
    conflict: &ClaimConflict,
    liveness: Option<SubjectLiveness>,
) -> ClaimConflictOutput {
    let conflicting_claim = match (conflict.conflicting_claim(), liveness) {
        (Some(claim), Some(state)) => Some(ClaimOutput::from_claim(claim, state)),
        (Some(claim), None) => Some(ClaimOutput::from_claim(claim, SubjectLiveness::Unknown)),
        (None, _) => None,
    };
    let hint = match (conflict, &conflicting_claim, liveness) {
        (ClaimConflict::AlreadyHeldByCaller { .. }, _, _) => Some(String::from(
            "Your session already holds this claim. Continue working, or call board_release_claim first if you need to switch isolation mode or directory.",
        )),
        (ClaimConflict::TaskAlreadyClaimed { .. }, Some(_), Some(SubjectLiveness::Dead)) => {
            Some(String::from(
                "The current holder's session is no longer running. Re-run board_claim_task with force_takeover: true or call board_force_unclaim_task to take over.",
            ))
        }
        (ClaimConflict::TaskAlreadyClaimed { .. }, Some(claim), Some(SubjectLiveness::Alive)) => {
            Some(format!(
                "{} is still running. Coordinate with that session or pick another task.",
                claim.owner_label
            ))
        }
        (
            ClaimConflict::TaskAlreadyClaimed { .. } | ClaimConflict::OwnerLivenessUnknown { .. },
            Some(claim),
            Some(SubjectLiveness::Unknown),
        ) => Some(format!(
            "Could not verify whether {} is still running; takeover is blocked until session liveness can be verified.",
            claim.owner_label
        )),
        (ClaimConflict::TakeoverHolderChanged { .. }, Some(claim), _) => Some(format!(
            "Another session ({}) claimed or updated this task during takeover. Refresh the task before retrying.",
            claim.owner_label
        )),
        _ => None,
    };
    ClaimConflictOutput {
        code: conflict.code(),
        error: conflict.to_string(),
        conflicting_claim,
        hint,
    }
}
