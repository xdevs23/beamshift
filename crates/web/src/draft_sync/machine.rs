// SPDX-License-Identifier: AGPL-3.0-only

use super::machine_types::{
    ComposingEndedOutcome, ConflictResolution, DRAFT_DEBOUNCE_MS, DRAFT_MAX_WAIT_MS,
    DRAFT_RETRY_DELAY_MS, DeferredRemote, DictationBodyOutcome, DraftScheduleAction, HandoffAction,
    RemoteDraftOutcome, SaveAckOutcome, SaveTicket,
};
use super::model::{DraftSnapshot, DraftSyncTarget};
use super::runs::reconcile_dictation_with_unsent_local;
use super::send_clear::{RemoteDraftReview, SendClearLedger};

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DraftSyncMachine {
    pub(super) target_gen: u64,
    pub(super) op_gen: u64,
    pub(super) save_gen: u64,
    pub(super) local: DraftSnapshot,
    pub(super) synced: DraftSnapshot,
    pub(super) server_revision: Option<i64>,
    pub(super) in_flight: Option<SaveTicket>,
    pub(super) dirty_since_ms: Option<u64>,
    pub(super) is_composing: bool,
    pub(super) initialized: bool,
    pub(super) deferred_remote: Option<DeferredRemote>,
    pub(super) deferred_dictation: Option<(String, i64)>,
    pub(super) send_clears: SendClearLedger,
}

impl DraftSyncMachine {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub const fn target_gen(&self) -> u64 {
        self.target_gen
    }

    #[must_use]
    pub const fn op_gen(&self) -> u64 {
        self.op_gen
    }

    pub fn switch_target(&mut self, next: Option<DraftSyncTarget>) -> (u64, u64) {
        let next_target_gen = self.target_gen.wrapping_add(1);
        let next_op_gen = self.op_gen.wrapping_add(1);
        let save_gen = self.save_gen;
        let mut send_clears = std::mem::take(&mut self.send_clears);
        send_clears.switch_target(next);
        *self = Self {
            target_gen: next_target_gen,
            op_gen: next_op_gen,
            save_gen,
            send_clears,
            ..Self::default()
        };
        (next_target_gen, next_op_gen)
    }

    #[must_use]
    pub const fn active_target(&self) -> Option<&DraftSyncTarget> {
        self.send_clears.active_target()
    }

    #[must_use]
    pub const fn local(&self) -> &DraftSnapshot {
        &self.local
    }

    #[must_use]
    pub const fn synced(&self) -> &DraftSnapshot {
        &self.synced
    }

    #[must_use]
    pub const fn synced_revision(&self) -> Option<i64> {
        self.server_revision
    }

    #[must_use]
    pub fn expected_revision(&self) -> i64 {
        self.server_revision.unwrap_or(0)
    }

    #[must_use]
    pub const fn is_in_flight(&self) -> bool {
        self.in_flight.is_some()
    }

    #[must_use]
    pub fn has_unsynced_changes(&self) -> bool {
        self.local != self.synced
    }

    fn is_stale_revision(&self, incoming: Option<i64>) -> bool {
        self.initialized
            && self
                .server_revision
                .zip(incoming)
                .is_some_and(|(cur, inc)| inc < cur)
    }

    fn matches_in_flight(&self, op_gen: u64, save_gen: u64) -> bool {
        self.op_gen == op_gen
            && self
                .in_flight
                .as_ref()
                .is_some_and(|active| active.save_gen == save_gen)
    }

    fn start_save(&mut self, payload: DraftSnapshot) -> SaveTicket {
        self.save_gen = self.save_gen.wrapping_add(1);
        self.dirty_since_ms = None;
        let ticket = SaveTicket {
            target_gen: self.target_gen,
            op_gen: self.op_gen,
            save_gen: self.save_gen,
            payload,
        };
        self.in_flight = Some(ticket.clone());
        ticket
    }

    fn apply_deferred_remote(&mut self, deferred: DeferredRemote) -> ComposingEndedOutcome {
        let op_gen = self.op_gen;
        let outcome = match deferred {
            DeferredRemote::Snapshot(snap, rev) => {
                self.apply_remote_snapshot(op_gen, Some(&snap), rev)
            }
            DeferredRemote::Empty(rev) => self.apply_remote_snapshot(op_gen, None, rev),
        };
        match outcome {
            RemoteDraftOutcome::Applied => ComposingEndedOutcome::AppliedRemote,
            RemoteDraftOutcome::Deferred | RemoteDraftOutcome::Ignored => {
                ComposingEndedOutcome::None
            }
            RemoteDraftOutcome::DiscardSentDraft { revision } => {
                ComposingEndedOutcome::DiscardSentDraft { revision }
            }
        }
    }

    pub fn set_composing(&mut self, composing: bool) -> ComposingEndedOutcome {
        self.is_composing = composing;
        if composing {
            return ComposingEndedOutcome::None;
        }
        let deferred_dictation = self.deferred_dictation.take();
        let deferred_remote = self.deferred_remote.take();
        let remote_is_newer = match (&deferred_dictation, &deferred_remote) {
            (Some((_, dict_rev)), Some(remote)) => remote
                .revision()
                .is_some_and(|remote_rev| remote_rev > *dict_rev),
            _ => false,
        };
        if remote_is_newer
            && self.in_flight.is_none()
            && self.local == self.synced
            && let Some(deferred) = deferred_remote
        {
            return self.apply_deferred_remote(deferred);
        }
        if let Some((body, rev)) = deferred_dictation
            && let Some(outcome) = self.apply_server_dictation_body(body, rev)
        {
            return ComposingEndedOutcome::AppliedDictation(outcome);
        }
        if let Some(deferred) = deferred_remote {
            let outcome = self.apply_deferred_remote(deferred);
            if outcome != ComposingEndedOutcome::None {
                return outcome;
            }
        }
        if self.in_flight.is_none() && self.dirty_since_ms.is_none() && self.local != self.synced {
            return ComposingEndedOutcome::FlushLocal;
        }
        ComposingEndedOutcome::None
    }

    pub fn record_local_edit(&mut self, next: DraftSnapshot, now_ms: u64) -> DraftScheduleAction {
        let next = next.normalized();
        if next != self.local && !next.is_empty() {
            self.send_clears.end_reconciliation_after_local_edit();
        }
        self.local = next;
        if self.local == self.synced {
            self.dirty_since_ms = None;
            return if self.in_flight.is_some() {
                DraftScheduleAction::WaitForInFlight
            } else {
                DraftScheduleAction::CancelTimers
            };
        }
        if self.in_flight.is_some() {
            if self.dirty_since_ms.is_none() {
                self.dirty_since_ms = Some(now_ms);
            }
            return DraftScheduleAction::WaitForInFlight;
        }
        let dirty_since = *self.dirty_since_ms.get_or_insert(now_ms);
        let elapsed = now_ms.saturating_sub(dirty_since);
        if elapsed >= DRAFT_MAX_WAIT_MS {
            let ticket = self.start_save(self.local.clone());
            return DraftScheduleAction::FlushNow(ticket);
        }
        let remaining_max = DRAFT_MAX_WAIT_MS.saturating_sub(elapsed);
        DraftScheduleAction::ScheduleTimerMs(DRAFT_DEBOUNCE_MS.min(remaining_max).max(1))
    }

    pub fn on_timer_fired(&mut self, op_gen: u64) -> Option<SaveTicket> {
        if op_gen != self.op_gen || self.in_flight.is_some() || self.local == self.synced {
            return None;
        }
        Some(self.start_save(self.local.clone()))
    }

    pub fn flush_now(&mut self) -> Option<SaveTicket> {
        self.on_timer_fired(self.op_gen)
    }

    #[must_use]
    pub fn plan_handoff(&self) -> HandoffAction {
        if let Some(in_flight) = &self.in_flight {
            if self.local != in_flight.payload {
                return HandoffAction::ChainAfterInFlight(self.local.clone());
            }
            return HandoffAction::None;
        }
        if self.local == self.synced {
            return HandoffAction::None;
        }
        HandoffAction::SendNow {
            payload: self.local.clone(),
            expected_revision: Some(self.expected_revision()),
        }
    }

    pub fn on_save_ack(
        &mut self,
        op_gen: u64,
        save_gen: u64,
        server_revision: Option<i64>,
    ) -> SaveAckOutcome {
        if !self.matches_in_flight(op_gen, save_gen) {
            return SaveAckOutcome::Stale;
        }
        let Some(active) = self.in_flight.take() else {
            return SaveAckOutcome::Stale;
        };
        let normalized_sent = active.payload.normalized();
        if self.is_stale_revision(server_revision) {
            self.synced.title = normalized_sent.title;
            self.synced.attachment_ids = normalized_sent.attachment_ids;
            self.synced.quotes = normalized_sent.quotes;
        } else {
            self.synced = normalized_sent;
            if server_revision.is_some() {
                self.server_revision = server_revision;
            }
            self.initialized = true;
        }
        if self.local != self.synced {
            return SaveAckOutcome::NextSave(self.start_save(self.local.clone()));
        }
        self.dirty_since_ms = None;
        SaveAckOutcome::Idle
    }

    pub fn on_save_conflict(
        &mut self,
        op_gen: u64,
        save_gen: u64,
        server_snapshot: Option<&DraftSnapshot>,
        server_revision: Option<i64>,
        allow_retry: bool,
        reconcile_body: bool,
    ) -> ConflictResolution {
        if !self.matches_in_flight(op_gen, save_gen) {
            return ConflictResolution::Stale;
        }
        self.in_flight = None;
        if self.is_stale_revision(server_revision) {
            return self.retry_conflict_local(allow_retry, None);
        }
        let superseded = self.send_clears.withhold_if_superseded(server_revision);
        let remote = server_snapshot
            .filter(|_| !superseded)
            .map(|snap| snap.clone().normalized());
        if self.is_composing && remote.as_ref().is_some_and(|snap| snap != &self.local) {
            return ConflictResolution::DeferredWhileComposing;
        }
        if server_revision.is_some() {
            self.server_revision = server_revision;
        }
        self.initialized = true;
        match remote {
            None => {
                self.synced = DraftSnapshot::default();
                self.retry_conflict_local(allow_retry, None)
            }
            Some(normalized) => {
                if self.local.is_empty() || self.local == normalized {
                    self.synced = normalized.clone();
                    self.local = normalized;
                    self.dirty_since_ms = None;
                    ConflictResolution::AdoptRemote
                } else {
                    let updated_body = if reconcile_body {
                        let merged = reconcile_dictation_with_unsent_local(
                            &self.synced.body,
                            &self.local.body,
                            &normalized.body,
                        );
                        if merged == self.local.body {
                            None
                        } else {
                            self.local.body.clone_from(&merged);
                            Some(merged)
                        }
                    } else {
                        None
                    };
                    self.synced = normalized;
                    self.retry_conflict_local(allow_retry, updated_body)
                }
            }
        }
    }

    fn retry_conflict_local(
        &mut self,
        allow_retry: bool,
        reconciled_body: Option<String>,
    ) -> ConflictResolution {
        if self.local == self.synced {
            self.dirty_since_ms = None;
            ConflictResolution::Synced
        } else if allow_retry {
            ConflictResolution::RetryLocal {
                ticket: self.start_save(self.local.clone()),
                reconciled_body,
            }
        } else {
            ConflictResolution::RetryLater(DRAFT_RETRY_DELAY_MS)
        }
    }

    pub fn on_save_error(
        &mut self,
        op_gen: u64,
        save_gen: u64,
        now_ms: u64,
        permanent: bool,
    ) -> Option<u64> {
        if !self.matches_in_flight(op_gen, save_gen) {
            return None;
        }
        self.in_flight = None;
        if permanent || self.local == self.synced {
            self.dirty_since_ms = None;
            None
        } else {
            self.dirty_since_ms = Some(now_ms);
            Some(DRAFT_RETRY_DELAY_MS)
        }
    }

    pub fn apply_server_dictation_body(
        &mut self,
        body: String,
        revision: i64,
    ) -> Option<DictationBodyOutcome> {
        if self.is_stale_revision(Some(revision)) {
            return None;
        }
        if self.is_composing {
            let stale_deferred = self
                .deferred_dictation
                .as_ref()
                .is_some_and(|(_, existing_rev)| revision < *existing_rev);
            if !stale_deferred {
                self.deferred_dictation = Some((body, revision));
            }
            return None;
        }
        let reconciled =
            reconcile_dictation_with_unsent_local(&self.synced.body, &self.local.body, &body);
        self.send_clears.end_reconciliation_after_local_edit();
        self.synced.body = body;
        self.local.body.clone_from(&reconciled);
        self.server_revision = Some(revision);
        self.initialized = true;
        let has_unsent_local = self.local != self.synced;
        if !has_unsent_local {
            self.dirty_since_ms = None;
        }
        Some(DictationBodyOutcome {
            body: reconciled,
            has_unsent_local,
        })
    }

    pub fn apply_remote_snapshot(
        &mut self,
        op_gen: u64,
        remote: Option<&DraftSnapshot>,
        revision: Option<i64>,
    ) -> RemoteDraftOutcome {
        if op_gen != self.op_gen {
            return RemoteDraftOutcome::Ignored;
        }
        if self.is_composing {
            let stale_deferred = self
                .deferred_remote
                .as_ref()
                .and_then(DeferredRemote::revision)
                .is_some_and(|existing| revision.is_some_and(|incoming| incoming < existing));
            if stale_deferred {
                return RemoteDraftOutcome::Ignored;
            }
            self.deferred_remote = Some(match remote {
                Some(snap) => DeferredRemote::Snapshot(snap.clone(), revision),
                None => DeferredRemote::Empty(revision),
            });
            return RemoteDraftOutcome::Deferred;
        }
        if self.in_flight.is_some() || self.local != self.synced {
            return RemoteDraftOutcome::Ignored;
        }
        let remote = remote.map(|snapshot| snapshot.clone().normalized());
        match self.send_clears.review_remote(remote.as_ref(), revision) {
            RemoteDraftReview::Accept => {}
            RemoteDraftReview::Reject => return RemoteDraftOutcome::Ignored,
            RemoteDraftReview::DiscardSent { revision } => {
                return RemoteDraftOutcome::DiscardSentDraft { revision };
            }
        }
        if let Some(normalized) = remote {
            if self.initialized
                && let (Some(current_rev), Some(incoming_rev)) = (self.server_revision, revision)
            {
                if incoming_rev < current_rev {
                    return RemoteDraftOutcome::Ignored;
                }
                if incoming_rev == current_rev && self.synced == normalized {
                    return RemoteDraftOutcome::Ignored;
                }
            }
            self.synced = normalized.clone();
            self.local = normalized;
            if revision.is_some() {
                self.server_revision = revision;
            }
            self.initialized = true;
            RemoteDraftOutcome::Applied
        } else {
            if revision.is_some()
                && self
                    .server_revision
                    .is_none_or(|cur| revision.is_some_and(|incoming| incoming >= cur))
            {
                self.server_revision = revision;
            }
            if !self.initialized {
                self.initialized = true;
                return RemoteDraftOutcome::Ignored;
            }
            if self.synced.is_empty() {
                return RemoteDraftOutcome::Ignored;
            }
            self.synced = DraftSnapshot::default();
            self.local = DraftSnapshot::default();
            RemoteDraftOutcome::Applied
        }
    }

    pub fn on_keepalive_saved(
        &mut self,
        op_gen: u64,
        saved: &DraftSnapshot,
        revision: Option<i64>,
    ) {
        if op_gen != self.op_gen {
            return;
        }
        if revision > self.server_revision {
            self.synced = saved.clone().normalized();
            self.server_revision = revision;
            self.initialized = true;
            if self.local == self.synced && self.in_flight.is_none() {
                self.dirty_since_ms = None;
            }
        }
    }
}
