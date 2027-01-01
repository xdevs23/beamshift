// SPDX-License-Identifier: AGPL-3.0-only

use std::path::{Path, PathBuf};
use std::sync::Arc;

use beamshift_confined_fs::ConfinedRoot;
use beamshift_contracts::MANAGER_PROJECT_MOUNT_PATH;
use beamshift_core::board::{AuthorKind, BoardAuthor, BoardStore, TaskId};
use beamshift_core::board_evidence::{NewTaskEvidence, TaskEvidenceKind};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use serde_json::Value;
use tokio::task;
use tracing::warn;

use crate::evidence_storage::{
    StageEvidenceError, StagedEvidenceSnapshot, stage_evidence_from_confined_roots,
};
use crate::manager_vm::workspace_dir_for;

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

    let staged = if kind == TaskEvidenceKind::File && !input.reference().trim().is_empty() {
        try_stage_file_evidence(ctx, principal, input.reference()).await
    } else {
        None
    };

    let task_id = TaskId::new(args.task_id);
    let guard = principal.task_write_guard(false);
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

async fn try_stage_file_evidence(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    reference: &str,
) -> Option<StagedEvidenceSnapshot> {
    let (candidate_roots, checkout_root) = resolve_evidence_roots(ctx, principal).await;
    if candidate_roots.is_empty() {
        return None;
    }

    let (effective_ref, effective_roots) =
        rewrite_vm_mount_reference(reference, &candidate_roots, checkout_root.as_ref());

    let data_dir = ctx.data_dir.to_path_buf();
    let project_id = principal.project_id.clone();
    match task::spawn_blocking(move || {
        stage_evidence_from_confined_roots(&data_dir, &project_id, &effective_ref, &effective_roots)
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
) -> (Vec<PathBuf>, Option<PathBuf>) {
    let mut roots = Vec::new();
    if let McpSubject::ManagerConversation(conv_id) = &principal.sub {
        roots.push(workspace_dir_for(ctx.data_dir, *conv_id));
    }

    let checkout_root = match resolve_caller_workspace_scope(ctx, principal).await {
        Ok(scope) => {
            if scope.confined_subdir.is_empty() {
                Some(scope.workspace_root)
            } else {
                let workspace_root = scope.workspace_root;
                let subdir = scope.confined_subdir;
                task::spawn_blocking(move || {
                    let confined = ConfinedRoot::open(&workspace_root).ok()?;
                    confined.resolve_dir_nofollow(Path::new(&subdir)).ok()
                })
                .await
                .ok()
                .flatten()
            }
        }
        Err(_) => None,
    };

    if let Some(ref root) = checkout_root
        && !roots.contains(root)
    {
        roots.push(root.clone());
    }

    (roots, checkout_root)
}

fn rewrite_vm_mount_reference(
    reference: &str,
    candidate_roots: &[PathBuf],
    checkout_root: Option<&PathBuf>,
) -> (String, Vec<PathBuf>) {
    let trimmed = reference.trim();
    if let Some(checkout) = checkout_root
        && let Some(rest) = trimmed.strip_prefix(MANAGER_PROJECT_MOUNT_PATH)
        && let Some(rel) = rest.strip_prefix('/')
        && !rel.is_empty()
    {
        return (rel.to_owned(), vec![checkout.clone()]);
    }
    (trimmed.to_owned(), candidate_roots.to_vec())
}
