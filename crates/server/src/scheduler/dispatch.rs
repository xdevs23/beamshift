// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::sync::Arc;

use beamshift_contracts::HarnessId;
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::{ConversationId, NewBlock, ReasoningEffort};
use beamshift_core::project::ProjectId;
use beamshift_core::schedule::{
    ClaimedSchedule, OverlapPolicy, RecordOutcomeResult, ScheduleAction, ScheduleId,
    ScheduleOutcome, ScheduleOutcomeKind, ScheduleRunId, ScheduleStore,
};
use tracing::{debug, error, warn};

use crate::manager_catalog::{effort_to_wire, resolve_config};
use crate::manager_conversation::{
    SelectionOverride, WakeAppendAttempt, append_scheduled_wake_cas,
    create_conversation_with_initial_wake, ensure_existing_config_allowed,
    ensure_session_harness_usable, load_allowed_catalog_models,
};
use crate::manager_records::active_conversation_config;
use crate::manager_runner::WakeEligibility;
use beamshift_core::ledger::LedgerStore;
use beamshift_core::manager_session::ManagerSessionStore;

use super::pending::PendingBufferMode;
use super::{PendingWake, Scheduler, scheduled_wake_block};

const CONVERSATION_NOT_FOUND_DETAIL: &str = "conversation not found";
pub(super) const CONVERSATION_STOPPED_DETAIL: &str = "conversation stopped";
pub(super) const CONVERSATION_LATCHED_DETAIL: &str = "conversation latched";
const CONVERSATION_BUSY_DETAIL: &str = "conversation busy";
const STORAGE_FAILED_DETAIL: &str = "failed to access manager conversation storage";

#[derive(Debug, Clone, Copy, Default)]
pub(super) struct DispatchOutcome {
    pub(super) published_schedules: bool,
    pub(super) needs_retry: bool,
}

pub(super) enum PendingWakeCommit {
    Committed,
    ConversationDeleted,
    ConversationStopped,
    ConversationLatched,
    ConfigNotAllowed(String),
    Busy,
    TransientRetry,
}

enum WakeAppendOutcome {
    Appended,
    Busy,
    ConversationMissing,
    ConversationStopped,
    ConversationLatched,
    ConfigNotAllowed(String),
    Conflict,
    StorageFailed,
}

struct StartConversationAction {
    project_id: ProjectId,
    prompt: String,
    harness: Option<HarnessId>,
    model: Option<String>,
    reasoning_effort: Option<ReasoningEffort>,
}

impl Scheduler {
    pub(super) async fn dispatch_claimed(
        &mut self,
        claimed: ClaimedSchedule,
        now_ms: i64,
    ) -> DispatchOutcome {
        match claimed.schedule.action.clone() {
            ScheduleAction::WakeManagerConversation {
                conversation_id,
                prompt,
            } => {
                self.dispatch_wake_manager_conversation(claimed, conversation_id, prompt, now_ms)
                    .await
            }
            ScheduleAction::StartManagerConversation {
                project_id,
                prompt,
                harness,
                model,
                reasoning_effort,
            } => {
                self.dispatch_start_manager_conversation(
                    claimed,
                    StartConversationAction {
                        project_id,
                        prompt,
                        harness,
                        model,
                        reasoning_effort,
                    },
                    now_ms,
                )
                .await
            }
        }
    }

    async fn dispatch_wake_manager_conversation(
        &mut self,
        claimed: ClaimedSchedule,
        conversation_id: ConversationId,
        prompt: String,
        now_ms: i64,
    ) -> DispatchOutcome {
        let wake_block = scheduled_wake_block(
            claimed.schedule.id,
            claimed.schedule.label.clone(),
            prompt,
            now_ms,
        );
        match self
            .try_append_wake_cas(conversation_id, claimed.schedule.id, &wake_block, true)
            .await
        {
            WakeAppendOutcome::Appended => {
                self.finish_appended_wake(&claimed, conversation_id).await
            }
            WakeAppendOutcome::Busy => {
                self.handle_busy_wake(claimed, conversation_id, now_ms)
                    .await
            }
            WakeAppendOutcome::ConversationMissing => {
                self.finish_wake_outcome(
                    &claimed,
                    ScheduleOutcomeKind::Failed,
                    Some(CONVERSATION_NOT_FOUND_DETAIL),
                )
                .await
            }
            WakeAppendOutcome::ConversationStopped => {
                self.finish_wake_outcome(
                    &claimed,
                    ScheduleOutcomeKind::SkippedStopped,
                    Some(CONVERSATION_STOPPED_DETAIL),
                )
                .await
            }
            WakeAppendOutcome::ConversationLatched => {
                self.finish_wake_outcome(
                    &claimed,
                    ScheduleOutcomeKind::SkippedStopped,
                    Some(CONVERSATION_LATCHED_DETAIL),
                )
                .await
            }
            WakeAppendOutcome::ConfigNotAllowed(detail) => {
                self.finish_wake_outcome(&claimed, ScheduleOutcomeKind::Failed, Some(&detail))
                    .await
            }
            WakeAppendOutcome::Conflict => {
                warn!(
                    schedule_id = claimed.schedule.id.as_i64(),
                    conversation_id = conversation_id.as_i64(),
                    "scheduled wake hit CAS contention; deferring for retry"
                );
                let mode = match claimed.schedule.overlap_policy {
                    OverlapPolicy::Queue => PendingBufferMode::Queue,
                    OverlapPolicy::Coalesce | OverlapPolicy::SkipIfBusy => {
                        PendingBufferMode::Coalesce
                    }
                };
                self.buffer_pending_wake(
                    conversation_id,
                    mode,
                    PendingWake {
                        schedule_id: claimed.schedule.id,
                        project_id: claimed.schedule.owner.project_id().clone(),
                        run_id: claimed.run_id,
                        fired_at: now_ms,
                        was_coalesced: false,
                    },
                );
                DispatchOutcome {
                    published_schedules: false,
                    needs_retry: true,
                }
            }
            WakeAppendOutcome::StorageFailed => {
                self.finish_wake_outcome(
                    &claimed,
                    ScheduleOutcomeKind::Failed,
                    Some(STORAGE_FAILED_DETAIL),
                )
                .await
            }
        }
    }

    async fn finish_appended_wake(
        &self,
        claimed: &ClaimedSchedule,
        conversation_id: ConversationId,
    ) -> DispatchOutcome {
        self.manager_runner
            .manager_vms()
            .bind_conversation_from_schedule(conversation_id, claimed.schedule.id)
            .await;
        self.manager_runner.wake(conversation_id);
        self.record_outcome(
            claimed.schedule.id,
            &claimed.run_id,
            ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None),
        )
        .await;
        let project_id = claimed.schedule.owner.project_id().clone();
        self.bus.push(ChangeSignal::for_project(
            ChangeTopic::Ledger,
            project_id.clone(),
        ));
        self.bus.push(ChangeSignal::for_project(
            ChangeTopic::Schedules,
            project_id,
        ));
        DispatchOutcome {
            published_schedules: true,
            needs_retry: false,
        }
    }

    async fn finish_wake_outcome(
        &self,
        claimed: &ClaimedSchedule,
        kind: ScheduleOutcomeKind,
        detail: Option<&str>,
    ) -> DispatchOutcome {
        self.record_and_publish_outcome(
            claimed.schedule.id,
            claimed.schedule.owner.project_id(),
            &claimed.run_id,
            kind,
            detail,
        )
        .await;
        DispatchOutcome {
            published_schedules: true,
            needs_retry: false,
        }
    }

    pub(super) async fn commit_pending_wake(
        &self,
        conversation_id: ConversationId,
        schedule_id: ScheduleId,
        wake_block: &NewBlock,
    ) -> PendingWakeCommit {
        match self
            .try_append_wake_cas(conversation_id, schedule_id, wake_block, false)
            .await
        {
            WakeAppendOutcome::Appended => PendingWakeCommit::Committed,
            WakeAppendOutcome::ConversationMissing => PendingWakeCommit::ConversationDeleted,
            WakeAppendOutcome::ConversationStopped => PendingWakeCommit::ConversationStopped,
            WakeAppendOutcome::ConversationLatched => PendingWakeCommit::ConversationLatched,
            WakeAppendOutcome::ConfigNotAllowed(detail) => {
                PendingWakeCommit::ConfigNotAllowed(detail)
            }
            WakeAppendOutcome::Busy => PendingWakeCommit::Busy,
            WakeAppendOutcome::Conflict | WakeAppendOutcome::StorageFailed => {
                PendingWakeCommit::TransientRetry
            }
        }
    }

    async fn validate_wake_conversation_config(
        &self,
        conversation_id: ConversationId,
        schedule_id: ScheduleId,
    ) -> Option<WakeAppendOutcome> {
        let harnesses = Arc::clone(&self.harnesses);
        let validation = self
            .run_store("validate_wake_conversation_config", move |store| {
                let loaded = match load_allowed_catalog_models(store, &harnesses) {
                    Ok(loaded) => loaded,
                    Err(crate::manager_conversation::ConversationServiceError::Store(err)) => {
                        return Err(err);
                    }
                    Err(err) => return Ok(Err(err.to_string())),
                };
                let catalog = loaded.as_ref(&harnesses);
                let blocks = store.list_blocks(conversation_id)?;
                if let Some(active_cfg) = active_conversation_config(&blocks) {
                    return Ok(ensure_existing_config_allowed(&catalog, &active_cfg)
                        .map(|_| ())
                        .map_err(|err| err.to_string()));
                }
                if let Some(session) = store.get_manager_session(conversation_id)? {
                    return Ok(ensure_session_harness_usable(&catalog, &session.harness)
                        .map_err(|err| err.to_string()));
                }
                if catalog.curation.enforce_allowlist {
                    return Ok(
                        resolve_config(&catalog.selection_ctx(), None, None, None, None)
                            .map(|_| ())
                            .map_err(|err| err.user_message().to_owned()),
                    );
                }
                Ok(Ok(()))
            })
            .await;
        match validation {
            Ok(Ok(())) => None,
            Ok(Err(detail)) => Some(WakeAppendOutcome::ConfigNotAllowed(detail)),
            Err(err) => {
                error!(
                    schedule_id = schedule_id.as_i64(),
                    conversation_id = conversation_id.as_i64(),
                    error = &err as &dyn Error,
                    "failed to validate conversation model curation before scheduled wake"
                );
                Some(WakeAppendOutcome::StorageFailed)
            }
        }
    }

    async fn try_append_wake_cas(
        &self,
        conversation_id: ConversationId,
        schedule_id: ScheduleId,
        wake_block: &NewBlock,
        defer_if_pending: bool,
    ) -> WakeAppendOutcome {
        let defer_if_busy = defer_if_pending && self.has_pending_wakes(conversation_id);
        let append_block = wake_block.clone();
        let manager_runner = Arc::clone(&self.manager_runner);
        self.manager_runner
            .with_conversation_stop_lock(conversation_id, || async move {
                match self.manager_runner.can_be_woken_up(conversation_id).await {
                    Ok(WakeEligibility::Ready) => {}
                    Ok(WakeEligibility::BusyTurn) => return WakeAppendOutcome::Busy,
                    Ok(WakeEligibility::Missing) => {
                        return WakeAppendOutcome::ConversationMissing;
                    }
                    Ok(WakeEligibility::StoppedByUser) => {
                        return WakeAppendOutcome::ConversationStopped;
                    }
                    Ok(WakeEligibility::Latched) => {
                        return WakeAppendOutcome::ConversationLatched;
                    }
                    Err(err) => {
                        error!(
                            schedule_id = schedule_id.as_i64(),
                            conversation_id = conversation_id.as_i64(),
                            error = &err as &dyn Error,
                            "failed to evaluate manager conversation wake eligibility"
                        );
                        return WakeAppendOutcome::StorageFailed;
                    }
                }
                if let Some(outcome) = self
                    .validate_wake_conversation_config(conversation_id, schedule_id)
                    .await
                {
                    return outcome;
                }
                let result = self
                    .run_store("append_scheduled_wake", move |store| {
                        append_scheduled_wake_cas(
                            store,
                            conversation_id,
                            &append_block,
                            defer_if_busy,
                            || manager_runner.is_turn_blocking_wakeup(conversation_id),
                        )
                    })
                    .await;
                match result {
                    Ok(WakeAppendAttempt::Appended) => WakeAppendOutcome::Appended,
                    Ok(WakeAppendAttempt::Busy) => WakeAppendOutcome::Busy,
                    Ok(WakeAppendAttempt::ConversationMissing) => {
                        WakeAppendOutcome::ConversationMissing
                    }
                    Ok(WakeAppendAttempt::ConversationStopped) => {
                        WakeAppendOutcome::ConversationStopped
                    }
                    Ok(WakeAppendAttempt::Conflict) => WakeAppendOutcome::Conflict,
                    Err(err) => {
                        error!(
                            schedule_id = schedule_id.as_i64(),
                            conversation_id = conversation_id.as_i64(),
                            error = &err as &dyn Error,
                            "failed to append scheduled wake block"
                        );
                        WakeAppendOutcome::StorageFailed
                    }
                }
            })
            .await
    }

    async fn handle_busy_wake(
        &mut self,
        claimed: ClaimedSchedule,
        conversation_id: ConversationId,
        now_ms: i64,
    ) -> DispatchOutcome {
        let mode = match claimed.schedule.overlap_policy {
            OverlapPolicy::SkipIfBusy => {
                self.record_and_publish_outcome(
                    claimed.schedule.id,
                    claimed.schedule.owner.project_id(),
                    &claimed.run_id,
                    ScheduleOutcomeKind::SkippedBusy,
                    Some(CONVERSATION_BUSY_DETAIL),
                )
                .await;
                return DispatchOutcome {
                    published_schedules: true,
                    needs_retry: false,
                };
            }
            OverlapPolicy::Coalesce => PendingBufferMode::Coalesce,
            OverlapPolicy::Queue => PendingBufferMode::Queue,
        };
        self.buffer_pending_wake(
            conversation_id,
            mode,
            PendingWake {
                schedule_id: claimed.schedule.id,
                project_id: claimed.schedule.owner.project_id().clone(),
                run_id: claimed.run_id,
                fired_at: now_ms,
                was_coalesced: false,
            },
        );
        DispatchOutcome {
            published_schedules: false,
            needs_retry: false,
        }
    }

    async fn dispatch_start_manager_conversation(
        &self,
        claimed: ClaimedSchedule,
        start: StartConversationAction,
        now_ms: i64,
    ) -> DispatchOutcome {
        let wake_block = scheduled_wake_block(
            claimed.schedule.id,
            claimed.schedule.label,
            start.prompt,
            now_ms,
        );
        let selection = SelectionOverride {
            harness: start.harness,
            model: start.model,
            reasoning_effort: start.reasoning_effort.map(effort_to_wire),
        };
        match create_conversation_with_initial_wake(
            &self.store,
            &self.harnesses,
            &self.project_lifecycle_lock,
            start.project_id.clone(),
            selection,
            wake_block,
            &self.shutdown,
        )
        .await
        {
            Ok(conversation) => {
                self.manager_runner
                    .manager_vms()
                    .bind_conversation_from_schedule(conversation.id, claimed.schedule.id)
                    .await;
                self.manager_runner.wake(conversation.id);
                self.record_outcome(
                    claimed.schedule.id,
                    &claimed.run_id,
                    ScheduleOutcome::new(ScheduleOutcomeKind::Succeeded, None),
                )
                .await;
                self.bus.push(ChangeSignal::for_project(
                    ChangeTopic::Ledger,
                    start.project_id.clone(),
                ));
                self.bus.push(ChangeSignal::for_project(
                    ChangeTopic::Schedules,
                    start.project_id,
                ));
            }
            Err(err) => {
                let detail = err.to_string();
                warn!(
                    schedule_id = claimed.schedule.id.as_i64(),
                    project_id = %start.project_id,
                    error = &err as &dyn Error,
                    "scheduled manager conversation creation failed"
                );
                self.record_outcome(
                    claimed.schedule.id,
                    &claimed.run_id,
                    ScheduleOutcome::new(ScheduleOutcomeKind::Failed, Some(detail)),
                )
                .await;
                if !self.shutdown.is_cancelled() {
                    self.bus.push(ChangeSignal::for_project(
                        ChangeTopic::Schedules,
                        start.project_id,
                    ));
                }
            }
        }
        DispatchOutcome {
            published_schedules: true,
            needs_retry: false,
        }
    }

    async fn record_and_publish_outcome(
        &self,
        schedule_id: ScheduleId,
        project_id: &ProjectId,
        run_id: &ScheduleRunId,
        kind: ScheduleOutcomeKind,
        detail: Option<&str>,
    ) {
        self.record_outcome(
            schedule_id,
            run_id,
            ScheduleOutcome::new(kind, detail.map(str::to_owned)),
        )
        .await;
        self.bus.push(ChangeSignal::for_project(
            ChangeTopic::Schedules,
            project_id.clone(),
        ));
    }

    pub(super) async fn record_outcome(
        &self,
        schedule_id: ScheduleId,
        run_id: &ScheduleRunId,
        outcome: ScheduleOutcome,
    ) {
        let run_id_owned = run_id.clone();
        match self
            .run_store("record_schedule_outcome", move |store| {
                store.record_schedule_outcome(schedule_id, &run_id_owned, &outcome)
            })
            .await
        {
            Ok(RecordOutcomeResult::Applied(_)) => {}
            Ok(RecordOutcomeResult::StaleOrDuplicate(_)) => {
                debug!(
                    schedule_id = schedule_id.as_i64(),
                    %run_id,
                    "schedule outcome superseded by newer run or already recorded"
                );
            }
            Ok(RecordOutcomeResult::NotFound) => {
                debug!(
                    schedule_id = schedule_id.as_i64(),
                    %run_id,
                    "schedule deleted before outcome was recorded"
                );
            }
            Err(err) => {
                error!(
                    schedule_id = schedule_id.as_i64(),
                    %run_id,
                    error = &err as &dyn Error,
                    "failed to record schedule outcome"
                );
            }
        }
    }
}
