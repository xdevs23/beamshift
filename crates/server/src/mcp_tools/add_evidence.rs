// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_contracts::MANAGER_PROJECT_MOUNT_PATH;
use beamshift_core::board::{AuthorKind, BoardAuthor, BoardStore, TaskId, TaskWriteGuard};
use beamshift_core::board_evidence::{NewTaskEvidence, TaskEvidenceKind};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use serde_json::Value;
use tokio::task;
use tracing::warn;

use crate::evidence_storage::{
    EvidenceRoot, StageEvidenceError, StagedEvidenceSnapshot, stage_evidence_from_confined_roots,
};
use crate::manager_vm::workspace_dir_for;

use super::claims::require_task_in_scope;
use super::types::{AddEvidenceArgs, CallToolResult, EvidenceOutput};
use super::workspace_scope::resolve_caller_workspace_scope;
use super::{
    McpToolContext, ToolCallError, encode_json_result, parse_args, require_permission, run_store,
};

pub(super) async fn handle_add_evidence(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::BoardEvidenceWrite)?;
    let args: AddEvidenceArgs = parse_args(arguments)?;
    let kind = args
        .kind
        .parse::<TaskEvidenceKind>()
        .map_err(ToolCallError::InvalidEvidenceKind)?;
    let author = BoardAuthor::new(AuthorKind::Agent, &principal.author_label)
        .map_err(ToolCallError::Author)?;
    let input = NewTaskEvidence::new(
        kind,
        &args.title,
        args.summary.unwrap_or_default(),
        args.reference.as_deref().unwrap_or(""),
        author,
    )
    .map_err(ToolCallError::Evidence)?;

    let task_id = TaskId::new(args.task_id);
    let guard = principal.task_write_guard(false);
    verify_task_allows_evidence(ctx, principal, task_id, &guard).await?;

    let staged = if kind == TaskEvidenceKind::File && !input.reference().trim().is_empty() {
        try_stage_file_evidence(ctx, principal, input.reference()).await
    } else {
        None
    };

    let store = Arc::clone(ctx.store);
    let created =
        run_store(move || store.create_task_evidence(task_id, &input, Some(&guard))).await?;

    if let Some(snapshot) = staged {
        let evidence_id = created.id;
        match task::spawn_blocking(move || snapshot.commit(evidence_id)).await {
            Ok(Ok(_)) => {
                ctx.bus.push(ChangeSignal::for_project(
                    ChangeTopic::Board,
                    principal.project_id.clone(),
                ));
            }
            Ok(Err(err)) => {
                warn!(
                    %err,
                    evidence_id = evidence_id.as_i64(),
                    "failed to commit staged evidence file snapshot"
                );
            }
            Err(err) => {
                warn!(
                    %err,
                    evidence_id = evidence_id.as_i64(),
                    "staged evidence file commit task failed"
                );
            }
        }
    }

    encode_json_result(&EvidenceOutput::from(&created))
}

async fn verify_task_allows_evidence(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    task_id: TaskId,
    guard: &TaskWriteGuard,
) -> Result<(), ToolCallError> {
    require_task_in_scope(ctx.store, principal, task_id).await?;
    let store = Arc::clone(ctx.store);
    let guard = guard.clone();
    run_store(move || store.verify_task_evidence_writable(task_id, &guard)).await
}

async fn try_stage_file_evidence(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    reference: &str,
) -> Option<StagedEvidenceSnapshot> {
    let roots = resolve_evidence_roots(ctx, principal).await;
    if roots.is_empty() {
        return None;
    }

    let source_reference = reference.to_owned();
    let data_dir = ctx.data_dir.to_path_buf();
    let project_id = principal.project_id.clone();
    match task::spawn_blocking(move || {
        stage_evidence_from_confined_roots(&data_dir, &project_id, &source_reference, &roots)
    })
    .await
    {
        Ok(Ok(staged)) => Some(staged),
        Ok(Err(
            StageEvidenceError::NotFound
            | StageEvidenceError::NotLocalPath
            | StageEvidenceError::EmptyReference,
        )) => None,
        Ok(Err(err)) => {
            warn!(
                %err,
                project_id = principal.project_id.as_str(),
                reference,
                "skipping managed evidence file snapshot"
            );
            None
        }
        Err(err) => {
            warn!(
                %err,
                project_id = principal.project_id.as_str(),
                "evidence file snapshot staging task failed"
            );
            None
        }
    }
}

async fn resolve_evidence_roots(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
) -> Vec<EvidenceRoot> {
    let mut roots = Vec::new();
    if let McpSubject::ManagerConversation(conv_id) = &principal.sub {
        roots.push(EvidenceRoot::new(workspace_dir_for(ctx.data_dir, *conv_id)));
    }
    match resolve_caller_workspace_scope(ctx, principal).await {
        Ok(scope) => roots.push(
            EvidenceRoot::new(scope.workspace_root)
                .confined_to(scope.confined_subdir)
                .mounted_at(MANAGER_PROJECT_MOUNT_PATH),
        ),
        Err(err) => warn!(
            %err,
            project_id = principal.project_id.as_str(),
            "evidence file snapshot cannot use the project checkout"
        ),
    }
    roots
}
