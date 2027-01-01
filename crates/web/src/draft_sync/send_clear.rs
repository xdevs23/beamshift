// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;

use super::machine::DraftSyncMachine;
use super::model::{DraftSnapshot, DraftSyncTarget, saved_revision};
use crate::api::PutServerDraftOutcome;

#[must_use]
#[derive(Debug)]
pub struct SendClearToken {
    target: DraftSyncTarget,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SendClearOutcome {
    Sent { cleared_revision: Option<i64> },
    NotSent,
}

#[must_use]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SendClearFollowUp {
    None,
    RefetchActive,
    ReconcileParked(DraftSyncTarget),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum RemoteDraftReview {
    Accept,
    Reject,
    DiscardSent { revision: i64 },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct SendClearEntry {
    cleared_through_revision: Option<i64>,
    pending: u32,
    withheld_remote: bool,
    last_sent: Option<DraftSnapshot>,
    send_failed: bool,
}

impl SendClearEntry {
    const fn needs_refetch(&self) -> bool {
        self.pending == 0 && (self.withheld_remote || self.last_sent.is_some())
    }

    const fn is_settled(&self) -> bool {
        self.pending == 0 && self.last_sent.is_none()
    }

    fn raise_cleared_through(&mut self, revision: Option<i64>) {
        self.cleared_through_revision = self.cleared_through_revision.max(revision);
    }

    fn was_cleared(&self, revision: Option<i64>) -> bool {
        revision
            .zip(self.cleared_through_revision)
            .is_some_and(|(incoming, cleared)| incoming <= cleared)
    }

    fn review_remote(
        &mut self,
        remote: Option<&DraftSnapshot>,
        revision: Option<i64>,
    ) -> RemoteDraftReview {
        let remote = remote.filter(|snapshot| !snapshot.is_empty());
        if self.pending > 0 {
            if remote.is_none() {
                return RemoteDraftReview::Accept;
            }
            self.withheld_remote = true;
            return RemoteDraftReview::Reject;
        }
        self.withheld_remote = false;
        let Some(remote) = remote else {
            self.last_sent = None;
            return RemoteDraftReview::Accept;
        };
        if self.last_sent.as_ref() == Some(remote)
            && let Some(revision) = revision
        {
            self.raise_cleared_through(Some(revision));
            self.last_sent = None;
            return RemoteDraftReview::DiscardSent { revision };
        }
        if self.was_cleared(revision) {
            return RemoteDraftReview::Reject;
        }
        self.last_sent = None;
        RemoteDraftReview::Accept
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(super) struct SendClearLedger {
    active: Option<DraftSyncTarget>,
    entries: HashMap<DraftSyncTarget, SendClearEntry>,
}

impl SendClearLedger {
    pub(super) const fn active_target(&self) -> Option<&DraftSyncTarget> {
        self.active.as_ref()
    }

    pub(super) fn switch_target(&mut self, next: Option<DraftSyncTarget>) {
        let previous = std::mem::replace(&mut self.active, next);
        self.entries.retain(|target, entry| {
            !entry.is_settled()
                || Some(target) == previous.as_ref()
                || Some(target) == self.active.as_ref()
        });
    }

    fn active_entry(&self) -> Option<&SendClearEntry> {
        self.entries.get(self.active.as_ref()?)
    }

    fn active_entry_mut(&mut self) -> Option<&mut SendClearEntry> {
        self.entries.get_mut(self.active.as_ref()?)
    }

    pub(super) fn active_needs_refetch(&self) -> bool {
        self.active_entry()
            .is_some_and(SendClearEntry::needs_refetch)
    }

    pub(super) fn record_cleared(&mut self, revision: Option<i64>) {
        if let Some(target) = &self.active {
            let entry = self.entries.entry(target.clone()).or_default();
            entry.raise_cleared_through(revision);
            entry.send_failed = false;
        }
    }

    pub(super) fn begin_send(&mut self, sent: DraftSnapshot) -> Option<SendClearToken> {
        self.active_entry_mut()?.last_sent = (!sent.is_empty()).then_some(sent);
        self.track_pending()
    }

    pub(super) fn track_pending(&mut self) -> Option<SendClearToken> {
        let target = self.active.clone()?;
        let entry = self.entries.entry(target.clone()).or_default();
        entry.pending = entry.pending.saturating_add(1);
        Some(SendClearToken { target })
    }

    pub(super) fn finish_send(
        &mut self,
        token: SendClearToken,
        outcome: SendClearOutcome,
    ) -> SendClearFollowUp {
        if let Some(entry) = self.entries.get_mut(&token.target) {
            match outcome {
                SendClearOutcome::Sent { cleared_revision } => {
                    entry.raise_cleared_through(cleared_revision);
                    if cleared_revision.is_some() {
                        entry.last_sent = None;
                    }
                }
                SendClearOutcome::NotSent => {
                    entry.cleared_through_revision = None;
                    entry.last_sent = None;
                    entry.send_failed = true;
                }
            }
        }
        self.settle_pending(token.target)
    }

    pub(super) fn finish_detached_put(
        &mut self,
        token: SendClearToken,
        cleared_revision: Option<i64>,
    ) -> SendClearFollowUp {
        if let Some(entry) = self.entries.get_mut(&token.target) {
            entry.raise_cleared_through(cleared_revision);
            if cleared_revision.is_some() {
                entry.last_sent = None;
            }
        }
        self.settle_pending(token.target)
    }

    fn settle_pending(&mut self, target: DraftSyncTarget) -> SendClearFollowUp {
        let Some(entry) = self.entries.get_mut(&target) else {
            return SendClearFollowUp::None;
        };
        entry.pending = entry.pending.saturating_sub(1);
        if self.active.as_ref() == Some(&target) {
            if entry.needs_refetch() {
                SendClearFollowUp::RefetchActive
            } else {
                SendClearFollowUp::None
            }
        } else if entry.pending == 0 && entry.last_sent.is_some() {
            SendClearFollowUp::ReconcileParked(target)
        } else {
            SendClearFollowUp::None
        }
    }

    pub(super) fn revision_to_discard(
        &self,
        token: &SendClearToken,
        payload: &DraftSnapshot,
        outcome: &PutServerDraftOutcome,
    ) -> Option<i64> {
        let entry = self
            .entries
            .get(&token.target)
            .filter(|entry| !entry.send_failed)?;
        match outcome {
            PutServerDraftOutcome::Saved(saved) => saved_revision(saved),
            PutServerDraftOutcome::Conflict(conflict) => {
                let draft = conflict.draft.as_ref()?;
                let remote = DraftSnapshot::from_dto(draft).normalized();
                (remote == *payload || entry.last_sent.as_ref() == Some(&remote))
                    .then(|| conflict.revision.unwrap_or(draft.revision))
            }
        }
    }

    pub(super) fn end_reconciliation_after_local_edit(&mut self) {
        if let Some(entry) = self.active_entry_mut() {
            entry.last_sent = None;
        }
    }

    pub(super) fn review_remote(
        &mut self,
        remote: Option<&DraftSnapshot>,
        revision: Option<i64>,
    ) -> RemoteDraftReview {
        self.active_entry_mut()
            .map_or(RemoteDraftReview::Accept, |entry| {
                entry.review_remote(remote, revision)
            })
    }

    pub(super) fn withhold_if_superseded(&mut self, revision: Option<i64>) -> bool {
        self.active_entry_mut().is_some_and(|entry| {
            if entry.pending > 0 {
                entry.withheld_remote = true;
                return true;
            }
            entry.was_cleared(revision)
        })
    }

    pub(super) fn reconcile_parked(
        &mut self,
        target: &DraftSyncTarget,
        remote: Option<&DraftSnapshot>,
        revision: Option<i64>,
    ) -> Option<i64> {
        if self.active.as_ref() == Some(target) {
            return None;
        }
        let entry = self
            .entries
            .get_mut(target)
            .filter(|entry| entry.pending == 0)?;
        let review = entry.review_remote(remote, revision);
        entry.last_sent = None;
        match review {
            RemoteDraftReview::DiscardSent { revision } => Some(revision),
            RemoteDraftReview::Accept | RemoteDraftReview::Reject => None,
        }
    }
}

impl DraftSyncMachine {
    pub fn begin_send_clear(&mut self) -> Option<SendClearToken> {
        let sent = self.local.clone();
        self.mark_cleared();
        self.send_clears.begin_send(sent)
    }

    pub fn track_pending_clear(&mut self) -> Option<SendClearToken> {
        self.send_clears.track_pending()
    }

    pub fn finish_send_clear(
        &mut self,
        token: SendClearToken,
        outcome: SendClearOutcome,
    ) -> SendClearFollowUp {
        self.send_clears.finish_send(token, outcome)
    }

    pub fn finish_detached_put(
        &mut self,
        token: SendClearToken,
        cleared_revision: Option<i64>,
    ) -> SendClearFollowUp {
        self.send_clears
            .finish_detached_put(token, cleared_revision)
    }

    #[must_use]
    pub fn detached_put_revision_to_discard(
        &self,
        token: &SendClearToken,
        payload: &DraftSnapshot,
        outcome: &PutServerDraftOutcome,
    ) -> Option<i64> {
        self.send_clears
            .revision_to_discard(token, payload, outcome)
    }

    pub fn reconcile_parked_send(
        &mut self,
        target: &DraftSyncTarget,
        remote: Option<&DraftSnapshot>,
        revision: Option<i64>,
    ) -> Option<i64> {
        self.send_clears.reconcile_parked(target, remote, revision)
    }

    #[must_use]
    pub fn needs_remote_refetch(&self) -> bool {
        self.send_clears.active_needs_refetch()
    }

    pub fn mark_cleared(&mut self) {
        self.op_gen = self.op_gen.wrapping_add(1);
        self.send_clears.record_cleared(self.server_revision);
        self.local = DraftSnapshot::default();
        self.synced = DraftSnapshot::default();
        self.in_flight = None;
        self.dirty_since_ms = None;
        self.deferred_remote = None;
        self.deferred_dictation = None;
        self.initialized = true;
    }
}
