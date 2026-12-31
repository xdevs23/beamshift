// SPDX-License-Identifier: AGPL-3.0-only

use super::machine_types::{
    ComposingEndedOutcome, ConflictResolution, DRAFT_DEBOUNCE_MS, DRAFT_MAX_WAIT_MS,
    DRAFT_RETRY_DELAY_MS, DictationBodyOutcome, DraftScheduleAction, HandoffAction,
    RemoteDraftOutcome, SaveAckOutcome, SaveTicket,
};
use super::model::{DraftSnapshot, DraftSyncTarget};
use super::runs::reconcile_dictation_with_unsent_local;
use super::send_clear::{RemoteDraftReview, SendClearLedger};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DeferredRemote {
    Empty(Option<i64>),
    Snapshot(DraftSnapshot, Option<i64>),
}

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
    pub(super) last_edit_ms: Option<u64>,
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
        self.last_edit_ms = None;
        let ticket = SaveTicket {
            target_gen: self.target_gen,
            op_gen: self.op_gen,
            save_gen: self.save_gen,
            payload,
        };
        self.in_flight = Some(ticket.clone());
        ticket
    }

    pub fn set_composing(&mut self, composing: bool) -> ComposingEndedOutcome {
        self.is_composing = composing;
        if composing {
            return ComposingEndedOutcome::None;
        }
        if let Some((body, rev)) = self.deferred_dictation.take() {
            self.deferred_remote = None;
            if let Some(outcome) = self.apply_server_dictation_body(body, rev) {
                return ComposingEndedOutcome::AppliedDictation(outcome);
            }
        }
        if let Some(deferred) = self.deferred_remote.take() {
            let op_gen = self.op_gen;
            let outcome = match deferred {
                DeferredRemote::Snapshot(snap, rev) => {
                    self.apply_remote_snapshot(op_gen, Some(&snap), rev)
                }
                DeferredRemote::Empty(rev) => self.apply_remote_snapshot(op_gen, None, rev),
            };
            return match outcome {
                RemoteDraftOutcome::Applied => ComposingEndedOutcome::AppliedRemote,
                RemoteDraftOutcome::Ignored => ComposingEndedOutcome::None,
                RemoteDraftOutcome::DiscardSentDraft { revision } => {
                    ComposingEndedOutcome::DiscardSentDraft { revision }
                }
            };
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
            self.last_edit_ms = None;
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
            self.last_edit_ms = Some(now_ms);
            return DraftScheduleAction::WaitForInFlight;
        }
        let dirty_since = *self.dirty_since_ms.get_or_insert(now_ms);
        self.last_edit_ms = Some(now_ms);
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
        if self.local == self.synced {
            return HandoffAction::None;
        }
        if let Some(in_flight) = &self.in_flight {
            if self.local != in_flight.payload {
                return HandoffAction::ChainAfterInFlight(self.local.clone());
            }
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
        let stale_rev = self.initialized
            && self.server_revision.is_some_and(|current_rev| {
                server_revision.is_some_and(|ack_rev| ack_rev < current_rev)
            });
        let normalized_sent = active.payload.normalized();
        if stale_rev {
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
        self.last_edit_ms = None;
        SaveAckOutcome::Idle
    }

    pub fn on_save_conflict(
        &mut self,
        op_gen: u64,
        save_gen: u64,
        server_snapshot: Option<&DraftSnapshot>,
        server_revision: Option<i64>,
        allow_retry: bool,
    ) -> ConflictResolution {
        if !self.matches_in_flight(op_gen, save_gen) {
            return ConflictResolution::Stale;
        }
        self.in_flight = None;
        if server_revision.is_some()
            && self
                .server_revision
                .is_none_or(|cur| server_revision.is_some_and(|inc| inc >= cur))
        {
            self.server_revision = server_revision;
        }
        self.initialized = true;
        let superseded = self.send_clears.withhold_if_superseded(server_revision);
        match server_snapshot.filter(|_| !superseded) {
            None => {
                self.synced = DraftSnapshot::default();
                if self.local != self.synced && allow_retry {
                    ConflictResolution::RetryLocal(self.start_save(self.local.clone()))
                } else {
                    ConflictResolution::Synced
                }
            }
            Some(remote) => {
                let normalized = remote.clone().normalized();
                self.synced = normalized.clone();
                if self.local.is_empty() || self.local == normalized {
                    self.local = normalized;
                    self.dirty_since_ms = None;
                    self.last_edit_ms = None;
                    ConflictResolution::AdoptRemote
                } else if allow_retry {
                    ConflictResolution::RetryLocal(self.start_save(self.local.clone()))
                } else {
                    ConflictResolution::Synced
                }
            }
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
            self.last_edit_ms = None;
            None
        } else {
            self.dirty_since_ms = Some(now_ms);
            self.last_edit_ms = Some(now_ms);
            Some(DRAFT_RETRY_DELAY_MS)
        }
    }

    pub fn apply_server_dictation_body(
        &mut self,
        body: String,
        revision: i64,
    ) -> Option<DictationBodyOutcome> {
        if self.initialized
            && self
                .server_revision
                .is_some_and(|current_rev| revision < current_rev)
        {
            return None;
        }
        if self.is_composing {
            self.deferred_dictation = Some((body, revision));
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
            self.last_edit_ms = None;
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
            self.deferred_remote = Some(match remote {
                Some(snap) => DeferredRemote::Snapshot(snap.clone(), revision),
                None => DeferredRemote::Empty(revision),
            });
            return RemoteDraftOutcome::Ignored;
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
                self.last_edit_ms = None;
            }
        }
    }
}
