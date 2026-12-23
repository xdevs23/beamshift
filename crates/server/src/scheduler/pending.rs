// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::ConversationId;
use beamshift_core::project::ProjectId;
use beamshift_core::schedule::{
    ScheduleAction, ScheduleId, ScheduleOutcome, ScheduleOutcomeKind, ScheduleRunId,
    ScheduleStatus, ScheduleStore,
};
use tracing::{debug, error};

use crate::manager_runner::WakeEligibility;

use super::dispatch::{
    CONVERSATION_LATCHED_DETAIL, CONVERSATION_STOPPED_DETAIL, PendingWakeCommit,
};
use super::{Scheduler, SchedulerStoreError, scheduled_wake_block};

#[derive(Debug)]
pub(super) struct PendingWake {
    pub(super) schedule_id: ScheduleId,
    pub(super) project_id: ProjectId,
    pub(super) run_id: ScheduleRunId,
    pub(super) fired_at: i64,
    pub(super) was_coalesced: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum PendingBufferMode {
    Coalesce,
    Queue,
}

struct ResolvedPendingWake {
    project_id: ProjectId,
    label: Option<String>,
    prompt: String,
}

impl Scheduler {
    pub(super) async fn drain_pending_wakes(&mut self) -> bool {
        let mut needs_retry = false;
        let conv_ids: Vec<ConversationId> = self.pending_wakes.keys().copied().collect();
        for conv_id in conv_ids {
            if self.shutdown.is_cancelled() {
                break;
            }
            if self.drain_conversation_pending_wakes(conv_id).await {
                needs_retry = true;
            }
        }
        needs_retry
    }

    async fn drain_conversation_pending_wakes(&mut self, conv_id: ConversationId) -> bool {
        match self.manager_runner.can_be_woken_up(conv_id).await {
            Ok(WakeEligibility::Ready) => {}
            Ok(WakeEligibility::BusyTurn) => return false,
            Ok(WakeEligibility::Missing) => {
                if let Some(discarded) = self.pending_wakes.remove(&conv_id) {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        count = discarded.len(),
                        "discarded pending wakes for deleted conversation"
                    );
                }
                return false;
            }
            Ok(WakeEligibility::StoppedByUser) => {
                self.discard_skipped_pending_wakes(conv_id, CONVERSATION_STOPPED_DETAIL)
                    .await;
                return false;
            }
            Ok(WakeEligibility::Latched) => {
                self.discard_skipped_pending_wakes(conv_id, CONVERSATION_LATCHED_DETAIL)
                    .await;
                return false;
            }
            Err(err) => {
                error!(
                    conversation_id = conv_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to inspect conversation state while draining pending wakes"
                );
                return true;
            }
        }

        self.drain_ready_conversation_wakes(conv_id).await
    }

    async fn drain_ready_conversation_wakes(&mut self, conv_id: ConversationId) -> bool {
        while let Some(pending) = self.pop_front_pending_wake(conv_id) {
            if self.shutdown.is_cancelled() {
                self.push_front_pending_wake(conv_id, pending);
                return false;
            }

            let resolved = match self
                .resolve_pending_wake(pending.schedule_id, conv_id)
                .await
            {
                Ok(resolved) => resolved,
                Err(err) => {
                    error!(
                        schedule_id = pending.schedule_id.as_i64(),
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to reload schedule before draining pending wake"
                    );
                    self.push_front_pending_wake(conv_id, pending);
                    return true;
                }
            };
            let Some(resolved) = resolved else {
                continue;
            };

            let wake_block = scheduled_wake_block(
                pending.schedule_id,
                resolved.label,
                resolved.prompt,
                pending.fired_at,
            );
            match self
                .commit_pending_wake(conv_id, pending.schedule_id, &wake_block)
                .await
            {
                PendingWakeCommit::Committed => {
                    self.finish_committed_pending_wake(conv_id, pending, resolved.project_id)
                        .await;
                    return false;
                }
                PendingWakeCommit::ConversationDeleted => {
                    if let Some(remaining) = self.pending_wakes.remove(&conv_id) {
                        debug!(
                            conversation_id = conv_id.as_i64(),
                            count = remaining.len(),
                            "discarded remaining pending wakes for deleted conversation"
                        );
                    }
                    return false;
                }
                PendingWakeCommit::ConversationStopped => {
                    self.push_front_pending_wake(conv_id, pending);
                    self.discard_skipped_pending_wakes(conv_id, CONVERSATION_STOPPED_DETAIL)
                        .await;
                    return false;
                }
                PendingWakeCommit::ConversationLatched => {
                    self.push_front_pending_wake(conv_id, pending);
                    self.discard_skipped_pending_wakes(conv_id, CONVERSATION_LATCHED_DETAIL)
                        .await;
                    return false;
                }
                PendingWakeCommit::ConfigNotAllowed(detail) => {
                    self.record_outcome(
                        pending.schedule_id,
                        &pending.run_id,
                        ScheduleOutcome::new(ScheduleOutcomeKind::Failed, Some(detail)),
                    )
                    .await;
                    self.bus.push(ChangeSignal::for_project(
                        ChangeTopic::Schedules,
                        resolved.project_id,
                    ));
                }
                PendingWakeCommit::Busy => {
                    self.push_front_pending_wake(conv_id, pending);
                    return false;
                }
                PendingWakeCommit::TransientRetry => {
                    self.push_front_pending_wake(conv_id, pending);
                    return true;
                }
            }
        }
        false
    }

    async fn finish_committed_pending_wake(
        &self,
        conv_id: ConversationId,
        pending: PendingWake,
        project_id: ProjectId,
    ) {
        self.manager_runner
            .manager_vms()
            .bind_conversation_from_schedule(conv_id, pending.schedule_id)
            .await;
        self.manager_runner.wake(conv_id);
        let outcome_kind = if pending.was_coalesced {
            ScheduleOutcomeKind::Coalesced
        } else {
            ScheduleOutcomeKind::Succeeded
        };
        self.record_outcome(
            pending.schedule_id,
            &pending.run_id,
            ScheduleOutcome::new(outcome_kind, None),
        )
        .await;
        self.bus.push(ChangeSignal::for_project(
            ChangeTopic::Ledger,
            project_id.clone(),
        ));
        self.bus.push(ChangeSignal::for_project(
            ChangeTopic::Schedules,
            project_id,
        ));
    }

    async fn resolve_pending_wake(
        &self,
        schedule_id: ScheduleId,
        conv_id: ConversationId,
    ) -> Result<Option<ResolvedPendingWake>, SchedulerStoreError> {
        let schedule = self
            .run_store("get_schedule", move |store| store.get_schedule(schedule_id))
            .await?;
        let Some(entry) = schedule else {
            return Ok(None);
        };
        if matches!(
            entry.status,
            ScheduleStatus::Paused | ScheduleStatus::FailedPaused
        ) {
            return Ok(None);
        }
        match entry.action {
            ScheduleAction::WakeManagerConversation {
                conversation_id,
                prompt,
            } if conversation_id == conv_id => Ok(Some(ResolvedPendingWake {
                project_id: entry.owner.project_id().clone(),
                label: entry.label,
                prompt,
            })),
            ScheduleAction::WakeManagerConversation { .. }
            | ScheduleAction::StartManagerConversation { .. } => Ok(None),
        }
    }

    async fn discard_skipped_pending_wakes(&mut self, conv_id: ConversationId, detail: &str) {
        let Some(wakes) = self.pending_wakes.remove(&conv_id) else {
            return;
        };
        let mut project_ids = Vec::new();
        for wake in wakes {
            if !project_ids.contains(&wake.project_id) {
                project_ids.push(wake.project_id);
            }
            self.record_outcome(
                wake.schedule_id,
                &wake.run_id,
                ScheduleOutcome::new(ScheduleOutcomeKind::SkippedStopped, Some(detail.to_owned())),
            )
            .await;
        }
        for project_id in project_ids {
            self.bus.push(ChangeSignal::for_project(
                ChangeTopic::Schedules,
                project_id,
            ));
        }
    }

    pub(super) fn buffer_pending_wake(
        &mut self,
        conv_id: ConversationId,
        mode: PendingBufferMode,
        wake: PendingWake,
    ) {
        let queue = self.pending_wakes.entry(conv_id).or_default();
        match mode {
            PendingBufferMode::Coalesce => {
                if let Some(existing) = queue
                    .iter_mut()
                    .find(|entry| entry.schedule_id == wake.schedule_id)
                {
                    existing.run_id = wake.run_id;
                    existing.fired_at = wake.fired_at;
                    existing.was_coalesced = true;
                } else {
                    queue.push_back(wake);
                }
            }
            PendingBufferMode::Queue => queue.push_back(wake),
        }
    }

    pub(super) fn has_pending_wakes(&self, conv_id: ConversationId) -> bool {
        self.pending_wakes
            .get(&conv_id)
            .is_some_and(|queue| !queue.is_empty())
    }

    fn pop_front_pending_wake(&mut self, conv_id: ConversationId) -> Option<PendingWake> {
        let queue = self.pending_wakes.get_mut(&conv_id)?;
        let wake = queue.pop_front();
        if queue.is_empty() && self.pending_wakes.remove(&conv_id).is_none() {
            debug!(
                conversation_id = conv_id.as_i64(),
                "pending wake queue already removed"
            );
        }
        wake
    }

    fn push_front_pending_wake(&mut self, conv_id: ConversationId, wake: PendingWake) {
        self.pending_wakes
            .entry(conv_id)
            .or_default()
            .push_front(wake);
    }
}
