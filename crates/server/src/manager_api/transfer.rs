// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
mod tests;

use std::path::PathBuf;
use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, State};
use axum::http::StatusCode;
use beamshift_contracts::{
    ManagerAttachmentUploadResponse, ManagerTransferModeWire, TransferManagerConversationRequest,
    TransferManagerConversationResponse,
};
use beamshift_core::access::Permission;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{
    Conversation, ConversationId, ConversationKind, DemotedQueuedMessage, LedgerStore,
};
use beamshift_core::project::ProjectId;
use beamshift_store::SqliteStore;
use tokio::sync::{Mutex, Notify};
use tokio::task;
use tracing::{error, warn};

use super::{ManagerApiError, ensure_project_exists, load_project_conversation, run_storage};
use crate::auth::AuthenticatedSession;
use crate::bus::ChangeHub;
use crate::manager_attachments::{ManagerAttachmentStore, StagedAttachmentSurface};
use crate::manager_records::conversation_to_dto;
use crate::manager_runner::ManagerRunner;
use crate::manager_vm::{ConversationDirScope, ManagerVmPool};
use crate::routes::ServerContext;
use crate::staged_attachment_store::StagedAttachmentOwner;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ConversationTransferMode {
    Move,
    Fork,
}

impl From<ManagerTransferModeWire> for ConversationTransferMode {
    fn from(wire: ManagerTransferModeWire) -> Self {
        match wire {
            ManagerTransferModeWire::Move => Self::Move,
            ManagerTransferModeWire::Fork => Self::Fork,
        }
    }
}

pub(super) struct TransferRuntime<'a> {
    pub(super) store: &'a Arc<SqliteStore>,
    pub(super) manager_runner: &'a Arc<ManagerRunner>,
    pub(super) manager_vms: &'a Arc<ManagerVmPool>,
    pub(super) manager_attachments: &'a Arc<ManagerAttachmentStore>,
    pub(super) bus: &'a ChangeHub,
    pub(super) schedule_notify: &'a Notify,
    pub(super) project_lifecycle_lock: &'a Arc<Mutex<()>>,
}

pub(super) struct TransferRequest {
    pub(super) source_project_id: ProjectId,
    pub(super) conv_id: ConversationId,
    pub(super) target_project_id: ProjectId,
    pub(super) mode: ConversationTransferMode,
}

pub(super) struct TransferOutcome {
    pub(super) status: StatusCode,
    pub(super) conversation: Conversation,
    pub(super) demoted_messages: Vec<String>,
    pub(super) demoted_attachments: Vec<ManagerAttachmentUploadResponse>,
}

pub async fn transfer_conversation(
    State(context): State<Arc<ServerContext>>,
    session: AuthenticatedSession,
    Path((project_id, raw_conv_id)): Path<(String, i64)>,
    Json(payload): Json<TransferManagerConversationRequest>,
) -> Result<(StatusCode, Json<TransferManagerConversationResponse>), ManagerApiError> {
    let source_project_id = ProjectId::new(project_id);
    let target_project_id = ProjectId::new(payload.target_project_id);
    session
        .require_project(Permission::ProjectManagerWrite, &source_project_id)
        .map_err(ManagerApiError::Auth)?;
    session
        .require_project(Permission::ProjectManagerWrite, &target_project_id)
        .map_err(ManagerApiError::Auth)?;
    let runtime = TransferRuntime {
        store: &context.store,
        manager_runner: &context.manager_runner,
        manager_vms: &context.manager_vms,
        manager_attachments: &context.manager_attachments,
        bus: &context.bus,
        schedule_notify: &context.schedule_notify,
        project_lifecycle_lock: &context.project_lifecycle_lock,
    };
    let request = TransferRequest {
        source_project_id,
        conv_id: ConversationId::new(raw_conv_id),
        target_project_id,
        mode: ConversationTransferMode::from(payload.mode),
    };
    let outcome = transfer_project_conversation(&runtime, request).await?;
    context
        .manager_vms
        .record_conversation_access_binding(
            outcome.conversation.id,
            session.session.role_id,
            Some(session.session.link_id),
        )
        .await;
    Ok((
        outcome.status,
        Json(TransferManagerConversationResponse {
            conversation: conversation_to_dto(outcome.conversation),
            demoted_messages: outcome.demoted_messages,
            demoted_attachments: outcome.demoted_attachments,
        }),
    ))
}

pub(super) async fn transfer_project_conversation(
    runtime: &TransferRuntime<'_>,
    request: TransferRequest,
) -> Result<TransferOutcome, ManagerApiError> {
    match request.mode {
        ConversationTransferMode::Move => {
            move_project_conversation_runtime(
                runtime,
                request.source_project_id,
                request.conv_id,
                request.target_project_id,
            )
            .await
        }
        ConversationTransferMode::Fork => {
            fork_project_conversation_runtime(
                runtime,
                request.source_project_id,
                request.conv_id,
                request.target_project_id,
            )
            .await
        }
    }
}

async fn move_project_conversation_runtime(
    runtime: &TransferRuntime<'_>,
    source_project_id: ProjectId,
    conv_id: ConversationId,
    target_project_id: ProjectId,
) -> Result<TransferOutcome, ManagerApiError> {
    if source_project_id == target_project_id {
        return Err(ManagerApiError::SameProjectTransfer);
    }
    let lifecycle_guard = Arc::clone(runtime.project_lifecycle_lock)
        .lock_owned()
        .await;
    let validation_source = source_project_id.clone();
    let validation_target = target_project_id.clone();
    let validated_conv_id = run_storage(runtime.store, move |store| {
        ensure_project_exists(store, &validation_source)?;
        ensure_project_exists(store, &validation_target)?;
        let conversation = load_project_conversation(store, &validation_source, conv_id)?;
        Ok(conversation.id)
    })
    .await?;

    let store = Arc::clone(runtime.store);
    let manager_vms = Arc::clone(runtime.manager_vms);
    let runner_for_cleanup = Arc::clone(runtime.manager_runner);
    let move_source_project_id = source_project_id.clone();
    let move_target_project_id = target_project_id.clone();
    let moved = runtime
        .manager_runner
        .stop_conversations_and_commit(&[validated_conv_id], || async move {
            if !manager_vms.evict_conversation(validated_conv_id).await {
                return Err(ManagerApiError::VmEvictionFailed {
                    id: validated_conv_id.as_i64(),
                });
            }
            let moved = run_storage(&store, move |store| {
                store
                    .move_conversation(
                        &move_source_project_id,
                        validated_conv_id,
                        &move_target_project_id,
                    )
                    .map_err(|err| ManagerApiError::from_store(&err))
            })
            .await?;
            drop(lifecycle_guard);
            runner_for_cleanup.forget_conversation(validated_conv_id);
            if let Err(err) = manager_vms
                .remove_conversation_dirs(validated_conv_id, ConversationDirScope::SessionOnly)
                .await
            {
                warn!(
                    conversation_id = validated_conv_id.as_i64(),
                    %err,
                    "failed to remove manager session directory after moving conversation"
                );
            }
            Ok(moved)
        })
        .await?;

    let workspace_dir = runtime.manager_vms.workspace_dir(validated_conv_id);
    let (demoted_messages, demoted_attachments) = restage_demoted_messages(
        runtime.manager_attachments,
        StagedAttachmentSurface::for_conversation_kind(moved.conversation.kind),
        Some(&target_project_id),
        workspace_dir,
        moved.demoted_messages,
    )
    .await;

    runtime.bus.push(ChangeSignal::for_project(
        ChangeTopic::Ledger,
        source_project_id.clone(),
    ));
    runtime.bus.push(ChangeSignal::for_project(
        ChangeTopic::Ledger,
        target_project_id.clone(),
    ));
    runtime.bus.push(ChangeSignal::for_project(
        ChangeTopic::Schedules,
        source_project_id,
    ));
    runtime.bus.push(ChangeSignal::for_project(
        ChangeTopic::Schedules,
        target_project_id,
    ));
    runtime.schedule_notify.notify_one();
    Ok(TransferOutcome {
        status: StatusCode::OK,
        conversation: moved.conversation,
        demoted_messages,
        demoted_attachments,
    })
}

async fn fork_project_conversation_runtime(
    runtime: &TransferRuntime<'_>,
    source_project_id: ProjectId,
    conv_id: ConversationId,
    target_project_id: ProjectId,
) -> Result<TransferOutcome, ManagerApiError> {
    if source_project_id == target_project_id {
        return Err(ManagerApiError::SameProjectTransfer);
    }
    let lifecycle_guard = Arc::clone(runtime.project_lifecycle_lock)
        .lock_owned()
        .await;
    let fork_source = source_project_id.clone();
    let fork_target = target_project_id.clone();
    let store = Arc::clone(runtime.store);
    let runner_for_check = Arc::clone(runtime.manager_runner);
    let forked = runtime
        .manager_runner
        .with_conversation_stop_lock(conv_id, || async move {
            if runner_for_check.is_busy(conv_id) {
                return Err(ManagerApiError::ConversationBusy {
                    id: conv_id.as_i64(),
                });
            }
            run_storage(&store, move |store| {
                ensure_project_exists(store, &fork_source)?;
                ensure_project_exists(store, &fork_target)?;
                let source = load_project_conversation(store, &fork_source, conv_id)?;
                store
                    .fork_conversation_to_project(&fork_source, source.id, &fork_target)
                    .map_err(|err| ManagerApiError::from_store(&err))
            })
            .await
        })
        .await?;
    drop(lifecycle_guard);

    if let Err(err) = runtime
        .manager_vms
        .copy_conversation_attachments(conv_id, forked.id)
        .await
    {
        error!(
            source_conversation_id = conv_id.as_i64(),
            target_conversation_id = forked.id.as_i64(),
            %err,
            "failed to copy manager conversation attachments after fork; rolling back fork"
        );
        rollback_failed_fork(
            runtime.store,
            runtime.manager_vms,
            Some(&target_project_id),
            forked.kind,
            forked.id,
        )
        .await;
        return Err(ManagerApiError::AttachmentCopyFailed);
    }

    runtime.bus.push(ChangeSignal::for_project(
        ChangeTopic::Ledger,
        target_project_id,
    ));
    Ok(TransferOutcome {
        status: StatusCode::CREATED,
        conversation: forked,
        demoted_messages: Vec::new(),
        demoted_attachments: Vec::new(),
    })
}

pub(crate) async fn rollback_failed_fork(
    store: &Arc<SqliteStore>,
    manager_vms: &Arc<ManagerVmPool>,
    target_project_id: Option<&ProjectId>,
    kind: ConversationKind,
    forked_id: ConversationId,
) {
    if let Err(err) = manager_vms
        .remove_conversation_dirs(forked_id, ConversationDirScope::All)
        .await
    {
        warn!(
            conversation_id = forked_id.as_i64(),
            %err,
            "failed to remove partial workspace directory while rolling back failed fork"
        );
    }
    let project_id = target_project_id.cloned();
    if let Err(err) = run_storage(store, move |store| {
        let deleted = match project_id.as_ref() {
            Some(pid) => store.delete_conversation_by_kind(pid, kind, forked_id),
            None => store
                .delete_scratch_conversation(forked_id)
                .map(|removed| removed.is_some()),
        };
        deleted
            .map(|_| ())
            .map_err(|store_err| ManagerApiError::from_store(&store_err))
    })
    .await
    {
        warn!(
            conversation_id = forked_id.as_i64(),
            ?err,
            "failed to delete forked conversation row while rolling back failed fork"
        );
    }
}

pub(super) async fn restage_demoted_messages(
    manager_attachments: &Arc<ManagerAttachmentStore>,
    surface: StagedAttachmentSurface,
    project_id: Option<&ProjectId>,
    workspace_dir: PathBuf,
    demoted: Vec<DemotedQueuedMessage>,
) -> (Vec<String>, Vec<ManagerAttachmentUploadResponse>) {
    let mut texts = Vec::with_capacity(demoted.len());
    let mut to_restage = Vec::new();
    for entry in demoted {
        if !entry.content.trim().is_empty() {
            texts.push(entry.content);
        }
        to_restage.extend(entry.attachments);
    }
    if to_restage.is_empty() {
        return (texts, Vec::new());
    }
    let attachments = Arc::clone(manager_attachments);
    let pid = project_id.cloned();
    let restaged = match task::spawn_blocking(move || {
        let owner = StagedAttachmentOwner::from_project_id(pid.as_ref());
        let mut out = Vec::with_capacity(to_restage.len());
        for att in &to_restage {
            match attachments.restage_from_workspace_for_owner(surface, owner, &workspace_dir, att)
            {
                Ok(staged) => out.push(ManagerAttachmentUploadResponse {
                    id: staged.id,
                    name: staged.name,
                    size_bytes: staged.size_bytes,
                }),
                Err(err) => {
                    warn!(
                        project_id = pid.as_ref().map(ProjectId::as_str),
                        storage_name = %att.storage_name,
                        %err,
                        "failed to restage demoted queued attachment back to composer"
                    );
                }
            }
        }
        out
    })
    .await
    {
        Ok(restaged) => restaged,
        Err(err) => {
            warn!(%err, "demoted attachment restage task failed");
            Vec::new()
        }
    };
    (texts, restaged)
}
