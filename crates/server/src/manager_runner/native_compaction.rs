// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_contracts::llm::{ProviderInstanceId, RequestKind, WireFormat};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel, normalize_custom_model_slug};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationId, LedgerStore};
use beamshift_core::manager_catalog::ManagerCatalogStore;
use beamshift_core::manager_session::TurnId;
use beamshift_ledger::agency::queued_state;
use beamshift_ledger::compaction::CompactionEnd;
use tokio::sync::watch;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::bus::push_conversation_ledger;
use crate::manager_catalog::ConversationConfig;
use crate::model_execution::{
    CompactionTargetSpec, LinkedCancelToken, ModelTarget, NativeLoopError, NativeTurnContext,
    TargetResolutionError, compact_for_model_switch, compact_for_model_switch_with_commit,
    history_exceeds_model_switch_threshold, run_manual_compaction, validate_compaction_effort,
};

use super::events::SteerCommitGate;
use super::liveness::TurnActivityState;
use super::native::NativeTurnTargetResolution;
use super::{
    ActiveTurnHandle, ManagerRunner, preparing_session_status, remove_active_turn_if_matching,
};

#[derive(Debug)]
pub enum NativeCompactionError {
    Busy,
    NotNative,
    Target(TargetResolutionError),
    Loop(NativeLoopError),
}

impl fmt::Display for NativeCompactionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Busy => formatter.write_str("conversation already has an active turn"),
            Self::NotNative => {
                formatter.write_str("conversation is not configured with a native provider")
            }
            Self::Target(err) => err.fmt(formatter),
            Self::Loop(err) => err.fmt(formatter),
        }
    }
}

impl Error for NativeCompactionError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Target(err) => Some(err),
            Self::Loop(err) => Some(err),
            Self::Busy | Self::NotNative => None,
        }
    }
}

struct CompactionSlotGuard {
    active_turns: Arc<StdMutex<HashMap<ConversationId, ActiveTurnHandle>>>,
    conv_id: ConversationId,
    turn_id: TurnId,
    turn_cancel: CancellationToken,
    done_tx: Option<watch::Sender<bool>>,
    effective_cancel: CancellationToken,
    primary_link: Option<LinkedCancelToken>,
    extra_link: Option<LinkedCancelToken>,
}

impl CompactionSlotGuard {
    fn effective_cancel(&self) -> CancellationToken {
        self.effective_cancel.clone()
    }

    fn was_cancelled(&self) -> bool {
        self.effective_cancel.is_cancelled() || self.turn_cancel.is_cancelled()
    }
}

impl Drop for CompactionSlotGuard {
    fn drop(&mut self) {
        drop(self.extra_link.take());
        drop(self.primary_link.take());
        if remove_active_turn_if_matching(&self.active_turns, self.conv_id, &self.turn_id) {
            debug!(
                conversation_id = self.conv_id.as_i64(),
                "removed active compaction slot on drop"
            );
        }
        if let Some(done_tx) = self.done_tx.take()
            && done_tx.send(true).is_err()
        {
            debug!(
                conversation_id = self.conv_id.as_i64(),
                "no waiters listening for completed compaction slot"
            );
        }
    }
}

impl ManagerRunner {
    pub fn forget_deleted_conversation(&self, conv_id: ConversationId) {
        self.forget_conversation(conv_id);
        self.providers.forget_conversation_accounting(conv_id);
    }

    async fn load_active_native_turn_context(
        &self,
        conv_id: ConversationId,
    ) -> Option<(ConversationConfig, NativeTurnContext)> {
        let ctx = self.load_native_candidate_context(conv_id).await?;
        let NativeTurnTargetResolution::Native {
            cfg,
            provider_instance_id,
            model_id,
            wire_format,
            effort,
        } = self.resolve_native_turn_target(&ctx).await
        else {
            return None;
        };
        let native_ctx = self
            .build_native_turn_context(
                conv_id,
                ctx.conversation.kind,
                ctx.conversation.project_id.as_ref(),
                CompactionTargetSpec {
                    provider_instance_id,
                    model_id,
                    wire_format,
                    effort,
                },
            )
            .await;
        Some((cfg, native_ctx))
    }

    async fn try_reserve_compaction_slot(
        &self,
        conv_id: ConversationId,
        extra_cancel: Option<&CancellationToken>,
    ) -> Result<CompactionSlotGuard, NativeCompactionError> {
        let change_scope = self.lookup_conversation_change_scope(conv_id).await;
        let stop_lock = self.conversation_stop_lock(conv_id);
        let stop_guard = stop_lock.lock().await;
        if self.has_active_or_pending_turn(conv_id) {
            drop(stop_guard);
            drop(stop_lock);
            self.prune_stop_lock(conv_id);
            return Err(NativeCompactionError::Busy);
        }

        let turn_id = TurnId::new(Uuid::new_v4().to_string());
        let turn_cancel = CancellationToken::new();
        let (done_tx, done_rx) = watch::channel(false);
        let steer_gate = Arc::new(SteerCommitGate::new());
        let primary_link =
            LinkedCancelToken::new(&turn_cancel, &self.detach_signal, &self.shutdown);
        let (effective_cancel, extra_link) = match extra_cancel {
            Some(caller_cancel) => {
                let secondary =
                    LinkedCancelToken::new(&primary_link.token(), caller_cancel, &self.shutdown);
                let token = secondary.token();
                (token, Some(secondary))
            }
            None => (primary_link.token(), None),
        };

        {
            let mut guard = lock_unpoison(&self.active_turns);
            if guard
                .insert(
                    conv_id,
                    ActiveTurnHandle {
                        turn_id: turn_id.clone(),
                        change_scope: change_scope.clone(),
                        harness: None,
                        active_config: None,
                        turn_start_block_id: None,
                        dispatched_notification_through_block_id: None,
                        steered_queued_record_ids: HashSet::new(),
                        steer_on_accept: BTreeSet::new(),
                        peer_id: None,
                        dispatch_kind: None,
                        turn_accepted: false,
                        did_cold_boot: false,
                        activity_state: TurnActivityState::Foreground,
                        background_tasks: Vec::new(),
                        run_status: Some(preparing_session_status()),
                        cancel: turn_cancel.clone(),
                        cancel_sent: false,
                        done_rx,
                        steer_gate,
                    },
                )
                .is_some()
            {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    "replaced existing active handle while reserving compaction slot"
                );
            }
        }
        drop(stop_guard);
        drop(stop_lock);
        self.prune_stop_lock(conv_id);

        if let Some(scope) = change_scope {
            self.bus
                .push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
        }

        Ok(CompactionSlotGuard {
            active_turns: Arc::clone(&self.active_turns),
            conv_id,
            turn_id,
            turn_cancel,
            done_tx: Some(done_tx),
            effective_cancel,
            primary_link: Some(primary_link),
            extra_link,
        })
    }

    async fn finish_compaction_slot(&self, conv_id: ConversationId, was_cancelled: bool) {
        self.notify_conversation_idle(conv_id);
        push_conversation_ledger(&self.store, &self.bus, conv_id).await;
        if was_cancelled || self.shutdown.is_cancelled() || self.detach_signal.is_cancelled() {
            return;
        }
        let store = Arc::clone(&self.store);
        let has_queued = task::spawn_blocking(move || {
            let Ok(Some(conv)) = store.get_conversation(conv_id) else {
                return false;
            };
            let Ok(blocks) = store.list_blocks(conv_id) else {
                return false;
            };
            let queued = queued_state(&conv, &blocks);
            !queued.records().is_empty() && !queued.is_parked_by_stop()
        })
        .await
        .unwrap_or(false);
        if has_queued {
            self.wake(conv_id);
        }
    }

    async fn resolve_validated_switch_target(
        &self,
        next_harness: &HarnessId,
        next_model: &str,
        next_effort: ReasoningEffortLevel,
    ) -> Result<ModelTarget, NativeCompactionError> {
        let normalized_model = normalize_custom_model_slug(next_model)
            .ok_or_else(|| {
                NativeCompactionError::Target(TargetResolutionError::InvalidModel {
                    model_id: next_model.to_owned(),
                })
            })?
            .to_owned();
        let core_effort =
            validate_compaction_effort(next_effort).map_err(NativeCompactionError::Target)?;
        let store = Arc::clone(&self.store);
        let executor = self.turn_executor();
        let harness_clone = next_harness.clone();
        task::spawn_blocking(move || {
            let catalog_models = store
                .list_catalog_models()
                .map_err(TargetResolutionError::Store)?;
            if let Some(catalog_model) = catalog_models
                .iter()
                .find(|entry| entry.harness == harness_clone && entry.id == normalized_model)
                && !catalog_model.supported_efforts.is_empty()
                && !catalog_model.supported_efforts.contains(&core_effort)
            {
                return Err(TargetResolutionError::InvalidEffort {
                    effort: next_effort,
                });
            }
            executor.resolve_target(
                &harness_clone,
                &normalized_model,
                next_effort,
                RequestKind::Chat,
            )
        })
        .await
        .map_err(|source| {
            NativeCompactionError::Loop(NativeLoopError::BlockingTask {
                operation: "resolve next model switch target",
                source,
            })
        })?
        .map_err(NativeCompactionError::Target)
    }

    pub async fn run_manual_native_compaction(
        &self,
        conv_id: ConversationId,
        instructions: Option<String>,
        cancel: CancellationToken,
    ) -> Result<CompactionEnd, NativeCompactionError> {
        let slot = self
            .try_reserve_compaction_slot(conv_id, Some(&cancel))
            .await?;
        let effective_cancel = slot.effective_cancel();
        let result = match self.load_active_native_turn_context(conv_id).await {
            Some((_, native_ctx)) => {
                run_manual_compaction(&native_ctx, instructions, effective_cancel)
                    .await
                    .map_err(NativeCompactionError::Loop)
            }
            None => Err(NativeCompactionError::NotNative),
        };
        let was_cancelled = slot.was_cancelled();
        drop(slot);
        self.finish_compaction_slot(conv_id, was_cancelled).await;
        result
    }

    pub async fn run_native_model_switch_compaction(
        &self,
        conv_id: ConversationId,
        next_harness: &HarnessId,
        next_model: &str,
        next_effort: ReasoningEffortLevel,
        cancel: CancellationToken,
    ) -> Result<CompactionEnd, NativeCompactionError> {
        let next_target = self
            .resolve_validated_switch_target(next_harness, next_model, next_effort)
            .await?;
        let ModelTarget::NativeProvider {
            provider_instance_id,
            model_id,
            wire_format,
            effort,
        } = next_target
        else {
            return Err(NativeCompactionError::NotNative);
        };
        let next_spec = CompactionTargetSpec {
            provider_instance_id,
            model_id,
            wire_format,
            effort,
        };
        let slot = self
            .try_reserve_compaction_slot(conv_id, Some(&cancel))
            .await?;
        let effective_cancel = slot.effective_cancel();
        let result = match self.load_active_native_turn_context(conv_id).await {
            Some((_, native_ctx)) => {
                compact_for_model_switch(&native_ctx, &next_spec, effective_cancel)
                    .await
                    .map_err(NativeCompactionError::Loop)
            }
            None => Err(NativeCompactionError::NotNative),
        };
        let was_cancelled = slot.was_cancelled();
        drop(slot);
        self.finish_compaction_slot(conv_id, was_cancelled).await;
        result
    }

    async fn run_pre_switch_compaction_in_slot(
        &self,
        conv_id: ConversationId,
        next_spec: &CompactionTargetSpec,
    ) -> Result<Option<CompactionEnd>, NativeCompactionError> {
        let slot = self.try_reserve_compaction_slot(conv_id, None).await?;
        let effective_cancel = slot.effective_cancel();
        let result = match self.load_active_native_turn_context(conv_id).await {
            Some((_, native_ctx)) => compact_for_model_switch_with_commit(
                &native_ctx,
                next_spec,
                false,
                effective_cancel,
            )
            .await
            .map(Some)
            .map_err(NativeCompactionError::Loop),
            None => Ok(None),
        };
        let was_cancelled = slot.was_cancelled();
        drop(slot);
        self.finish_compaction_slot(conv_id, was_cancelled).await;
        result
    }

    pub async fn maybe_compact_before_model_switch(
        &self,
        conv_id: ConversationId,
        next_harness: &HarnessId,
        next_model: &str,
        next_effort: ReasoningEffortLevel,
    ) -> Result<Option<CompactionEnd>, NativeCompactionError> {
        let Some((current_cfg, check_ctx)) = self.load_active_native_turn_context(conv_id).await
        else {
            return Ok(None);
        };
        if current_cfg.harness == *next_harness && current_cfg.model == next_model {
            return Ok(None);
        }

        let next_target = self
            .resolve_validated_switch_target(next_harness, next_model, next_effort)
            .await?;
        let (next_provider_id, next_model_id, next_wire_format, next_resolved_effort) =
            match next_target {
                ModelTarget::NativeProvider {
                    provider_instance_id,
                    model_id,
                    wire_format,
                    effort,
                } => (provider_instance_id, model_id, Some(wire_format), effort),
                ModelTarget::CliHarness {
                    harness,
                    model,
                    effort,
                } => {
                    let Ok(provider_id) = ProviderInstanceId::parse(harness.as_str()) else {
                        return Ok(None);
                    };
                    (provider_id, model, None, effort)
                }
            };

        let exceeds = history_exceeds_model_switch_threshold(
            &check_ctx,
            next_harness,
            &next_model_id,
            next_wire_format,
        )
        .await
        .map_err(NativeCompactionError::Loop)?;
        if !exceeds {
            return Ok(None);
        }

        let next_spec = CompactionTargetSpec {
            provider_instance_id: next_provider_id,
            model_id: next_model_id,
            wire_format: next_wire_format.unwrap_or(WireFormat::ChatCompletions),
            effort: next_resolved_effort,
        };
        self.run_pre_switch_compaction_in_slot(conv_id, &next_spec)
            .await
    }
}

#[cfg(test)]
#[path = "native_compaction_tests.rs"]
mod tests;
