// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use beamshift_contracts::llm::{ProviderInstanceId, RequestKind, WireFormat};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::{BlockId, ConversationId, ReasoningEffort};
use beamshift_core::subagent::{SubagentId, SubagentStatus, SubagentStore};
use beamshift_store::{SqliteStore, StoreError, SubagentStoreError};
use tokio::sync::{mpsc, watch};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::harness_policy::HarnessPolicy;
use crate::manager_catalog::{effort_to_wire, load_catalog_curation_data};
use crate::model_execution::{
    ModelTarget, ProviderRegistry, is_native_model_allowed_by_curation, resolve_model_target,
};
use crate::model_identity::ModelAliasIndex;
use crate::model_roles::ResolvedRoleTarget;

use super::ledger_delivery::{advance_subagent_watermark, has_undelivered_steering};
use super::{SubagentManager, SubagentSteering};

pub(super) struct ActiveNativeModel {
    pub(super) harness: HarnessId,
    pub(super) model: String,
    pub(super) effort: ReasoningEffort,
}

pub(super) enum NativeTargetResolution {
    Ready {
        provider_instance_id: ProviderInstanceId,
        model_id: String,
        wire_format: WireFormat,
        effort: ReasoningEffortLevel,
    },
    Unavailable(String),
}

pub(super) async fn resolve_native_subagent_target(
    manager: &Arc<SubagentManager>,
    active: &ActiveNativeModel,
) -> NativeTargetResolution {
    let store = Arc::clone(&manager.store);
    let harnesses = Arc::clone(&manager.harnesses);
    let providers = Arc::clone(manager.provider_registry());
    let harness = active.harness.clone();
    let model = active.model.clone();
    let effort = effort_to_wire(active.effort);
    let resolved = task::spawn_blocking(move || {
        let target = resolve_model_target(
            &store,
            &harnesses,
            &providers,
            &harness,
            &model,
            effort,
            RequestKind::Chat,
        )
        .map_err(|err| format!("Subagent target error: {err}"))?;
        match target {
            ModelTarget::NativeProvider {
                provider_instance_id,
                model_id,
                wire_format,
                effort,
            } => match providers.resolve_backend(&store, &provider_instance_id) {
                Ok(Some(_)) => Ok((provider_instance_id, model_id, wire_format, effort)),
                Ok(None) => Err(format!(
                    "No native provider backend registered for '{provider_instance_id}'."
                )),
                Err(err) => Err(format!("Native provider backend unavailable: {err}")),
            },
            ModelTarget::CliHarness { .. } => Err(String::from(
                "Native subagent candidate resolved to a CLI harness without a VM.",
            )),
        }
    })
    .await;
    match resolved {
        Ok(Ok((provider_instance_id, model_id, wire_format, effort))) => {
            NativeTargetResolution::Ready {
                provider_instance_id,
                model_id,
                wire_format,
                effort,
            }
        }
        Ok(Err(message)) => NativeTargetResolution::Unavailable(message),
        Err(err) => {
            NativeTargetResolution::Unavailable(format!("Subagent target resolution failed: {err}"))
        }
    }
}

pub(super) enum LiveNativeFallbackOutcome {
    Selected {
        target: ResolvedRoleTarget,
        remaining: Vec<ResolvedRoleTarget>,
    },
    Exhausted,
    AlreadyTerminal,
    StoreFailed(String),
}

pub(super) fn select_and_persist_live_native_fallback(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    providers: &ProviderRegistry,
    subagent_id: SubagentId,
    candidates: Vec<ResolvedRoleTarget>,
) -> LiveNativeFallbackOutcome {
    let data = match load_catalog_curation_data(store) {
        Ok(data) => data,
        Err(err) => return LiveNativeFallbackOutcome::StoreFailed(err.to_string()),
    };
    let aliases = match ModelAliasIndex::load(store) {
        Ok(aliases) => aliases,
        Err(err) => return LiveNativeFallbackOutcome::StoreFailed(err.to_string()),
    };
    let mut iter = candidates.into_iter();
    let mut selected = None;
    for candidate in &mut iter {
        if harnesses.is_registered(&candidate.harness) {
            debug!(
                subagent_id = subagent_id.as_i64(),
                harness = candidate.harness.as_str(),
                "skipping CLI fallback candidate in native subagent without VM"
            );
            continue;
        }
        if !is_native_model_allowed_by_curation(
            harnesses,
            &aliases,
            &data.curation,
            &candidate.harness,
            &candidate.model_id,
        ) {
            warn!(
                subagent_id = subagent_id.as_i64(),
                harness = candidate.harness.as_str(),
                model = candidate.model_id.as_str(),
                "skipping native subagent fallback candidate blocked by model curation"
            );
            continue;
        }
        let effort = effort_to_wire(candidate.reasoning_effort);
        let Ok(ModelTarget::NativeProvider {
            provider_instance_id,
            ..
        }) = resolve_model_target(
            store,
            harnesses,
            providers,
            &candidate.harness,
            &candidate.model_id,
            effort,
            RequestKind::Chat,
        )
        else {
            warn!(
                subagent_id = subagent_id.as_i64(),
                harness = candidate.harness.as_str(),
                model = candidate.model_id.as_str(),
                "skipping unavailable native subagent fallback candidate"
            );
            continue;
        };
        if !matches!(
            providers.resolve_backend(store, &provider_instance_id),
            Ok(Some(_))
        ) {
            warn!(
                subagent_id = subagent_id.as_i64(),
                provider_instance_id = %provider_instance_id,
                "skipping native subagent fallback candidate with unbuildable backend"
            );
            continue;
        }
        selected = Some(candidate);
        break;
    }
    let Some(target) = selected else {
        return LiveNativeFallbackOutcome::Exhausted;
    };
    match store.update_subagent_execution_model(
        subagent_id,
        &target.harness,
        &target.model_id,
        target.reasoning_effort,
    ) {
        Ok(_) => LiveNativeFallbackOutcome::Selected {
            target,
            remaining: iter.collect(),
        },
        Err(StoreError::Subagent(
            SubagentStoreError::AlreadyTerminal { .. } | SubagentStoreError::NotFound { .. },
        )) => LiveNativeFallbackOutcome::AlreadyTerminal,
        Err(err) => LiveNativeFallbackOutcome::StoreFailed(err.to_string()),
    }
}

pub(super) enum NativeNudgeOutcome {
    Updated(u32),
    AlreadyTerminal,
    Failed(String),
}

pub(super) async fn increment_native_subagent_nudge(
    manager: &SubagentManager,
    subagent_id: SubagentId,
) -> NativeNudgeOutcome {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || store.increment_subagent_nudge(subagent_id)).await {
        Ok(Ok(updated)) => NativeNudgeOutcome::Updated(updated.nudge_count),
        Ok(Err(StoreError::Subagent(
            SubagentStoreError::AlreadyTerminal { .. } | SubagentStoreError::NotFound { .. },
        ))) => NativeNudgeOutcome::AlreadyTerminal,
        Ok(Err(err)) => {
            NativeNudgeOutcome::Failed(format!("Failed to record subagent nudge: {err}"))
        }
        Err(err) => {
            NativeNudgeOutcome::Failed(format!("Subagent nudge storage task failed: {err}"))
        }
    }
}

pub(super) async fn advance_native_watermark_in_store(
    manager: &SubagentManager,
    subagent_id: SubagentId,
    ledger_conv_id: ConversationId,
    through_block_id: BlockId,
) {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || {
        advance_subagent_watermark(&store, ledger_conv_id, through_block_id)
    })
    .await
    {
        Ok(Ok(())) => {}
        Ok(Err(err)) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                watermark = through_block_id.as_i64(),
                error = &err as &dyn Error,
                "failed to advance native subagent ledger watermark"
            );
        }
        Err(err) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                watermark = through_block_id.as_i64(),
                %err,
                "native subagent watermark advance task failed"
            );
        }
    }
}

pub(super) async fn has_undelivered_native_steering(
    manager: &SubagentManager,
    subagent_id: SubagentId,
    ledger_conv_id: ConversationId,
) -> bool {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || has_undelivered_steering(&store, ledger_conv_id)).await {
        Ok(Ok(pending)) => pending,
        Ok(Err(err)) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                error = &err as &dyn Error,
                "failed to check undelivered native subagent steering"
            );
            false
        }
        Err(err) => {
            warn!(
                subagent_id = subagent_id.as_i64(),
                %err,
                "native subagent steering check task failed"
            );
            false
        }
    }
}

pub(super) async fn is_native_subagent_running(
    manager: &SubagentManager,
    subagent_id: SubagentId,
) -> bool {
    let store = Arc::clone(&manager.store);
    match task::spawn_blocking(move || store.get_subagent(subagent_id)).await {
        Ok(Ok(Some(run))) => run.status == SubagentStatus::Running,
        Ok(Ok(None) | Err(_)) | Err(_) => false,
    }
}

pub(super) enum NativeWaitResolution {
    RunNextTurn,
    ProceedToNudge,
    Stop,
}

fn drain_steering_rx(steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>) {
    while steering_rx.try_recv().is_ok() {}
}

async fn wait_children_or_steering_signal(
    manager: &SubagentManager,
    subagent_id: SubagentId,
    cancel: &CancellationToken,
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
    mut active_rx: watch::Receiver<u64>,
) -> bool {
    if !steering_rx.is_empty()
        || !manager.has_active_children(subagent_id)
        || active_rx.has_changed().unwrap_or(false)
    {
        return true;
    }
    tokio::select! {
        biased;
        () = cancel.cancelled() => false,
        () = manager.detach_signal.cancelled() => false,
        () = manager.shutdown.cancelled() => false,
        maybe_steering = steering_rx.recv() => maybe_steering.is_some(),
        changed = active_rx.changed() => {
            if changed.is_err() {
                debug!(
                    subagent_id = subagent_id.as_i64(),
                    "active revision channel closed while waiting for native subagent children"
                );
            }
            true
        }
    }
}

pub(super) async fn wait_for_native_children_or_steering(
    manager: &SubagentManager,
    subagent_id: SubagentId,
    ledger_conv_id: ConversationId,
    cancel: &CancellationToken,
    steering_rx: &mut mpsc::UnboundedReceiver<SubagentSteering>,
) -> NativeWaitResolution {
    loop {
        if cancel.is_cancelled()
            || manager.detach_signal.is_cancelled()
            || manager.shutdown.is_cancelled()
            || !is_native_subagent_running(manager, subagent_id).await
        {
            return NativeWaitResolution::Stop;
        }
        let active_rx = manager.subscribe_active_changes();
        drain_steering_rx(steering_rx);
        if has_undelivered_native_steering(manager, subagent_id, ledger_conv_id).await {
            return NativeWaitResolution::RunNextTurn;
        }
        if !manager.has_active_children(subagent_id) {
            if !steering_rx.is_empty() || active_rx.has_changed().unwrap_or(false) {
                continue;
            }
            return NativeWaitResolution::ProceedToNudge;
        }
        if !wait_children_or_steering_signal(manager, subagent_id, cancel, steering_rx, active_rx)
            .await
        {
            return NativeWaitResolution::Stop;
        }
    }
}
