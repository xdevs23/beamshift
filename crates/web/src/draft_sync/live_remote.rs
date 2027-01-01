// SPDX-License-Identifier: AGPL-3.0-only

use std::rc::Rc;

use beamshift_contracts::GetServerDraftResponse;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use super::controller::DraftSyncController;
use super::machine::DraftSyncMachine;
use super::machine_types::{DRAFT_RETRY_DELAY_MS, RemoteDraftOutcome};
use super::model::{DraftSnapshot, DraftSyncTarget, RemoteDraftUpdate};
use super::send_clear::SendClearFollowUp;
use super::transport;
use super::unload::DraftDebounceTimer;
use crate::socket::DraftSubGuard;

impl DraftSyncController {
    pub(super) fn receives_pushes(self) -> bool {
        self.subscription
            .try_with_value(|guard| guard.as_ref().is_some_and(DraftSubGuard::is_live))
            .unwrap_or(false)
    }

    pub(super) fn active_target(self) -> Option<DraftSyncTarget> {
        self.machine
            .try_with_value(|cell| cell.borrow().active_target().cloned())
            .flatten()
    }

    pub(super) fn current_op_gen(self) -> Option<u64> {
        self.machine.try_with_value(|cell| cell.borrow().op_gen())
    }

    pub(super) fn needs_remote_refetch(self) -> bool {
        self.machine
            .try_with_value(|cell| cell.borrow().needs_remote_refetch())
            .unwrap_or(false)
    }

    pub(super) fn switch_target(
        self,
        previous: Option<DraftSyncTarget>,
        next: Option<DraftSyncTarget>,
    ) {
        self.cancel_timer();
        self.cancel_fetch_retry_timer();
        if let Some(prev_target) = previous {
            self.handoff_dirty_for_target(prev_target);
        }
        if !self.keepalive_controls.is_disposed() {
            self.keepalive_controls.set_value(Vec::new());
        }
        if !self.deferred_remote_attachments.is_disposed() {
            self.deferred_remote_attachments.set_value(None);
        }
        if !self.last_put_error.is_disposed() {
            self.last_put_error.set_value(None);
        }
        if !self.pending_push.is_disposed() {
            self.pending_push.set_value(None);
        }
        if !self.is_composing.is_disposed() && self.is_composing.get_untracked() {
            self.is_composing.set(false);
        }
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let (target_gen, op_gen) = cell.borrow_mut().switch_target(next.clone());
        self.sync_signals_from_machine(&cell.borrow());
        self.wake_flush_waiters();
        self.follow_target(next.as_ref(), target_gen);
        if let Some(target) = next {
            self.spawn_fetch(target, op_gen, true);
        }
    }

    fn follow_target(self, target: Option<&DraftSyncTarget>, target_gen: u64) {
        if self.subscription.is_disposed() || self.pending_push.is_disposed() {
            return;
        }
        self.pending_push.set_value(None);
        self.subscription.set_value(None);
        self.subscription.set_value(target.and_then(|target| {
            let followed = target.clone();
            transport::subscribe(
                target,
                Rc::new(move |pushed| self.accept_push(&followed, target_gen, pushed)),
            )
        }));
    }

    fn accept_push(
        self,
        target: &DraftSyncTarget,
        target_gen: u64,
        pushed: GetServerDraftResponse,
    ) {
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let (is_followed, op_gen, is_busy, synced_revision) = {
            let machine = cell.borrow();
            (
                machine.target_gen() == target_gen && machine.active_target() == Some(target),
                machine.op_gen(),
                machine.is_in_flight() || machine.has_unsynced_changes(),
                machine.synced_revision(),
            )
        };
        if !is_followed || is_outdated_push(synced_revision, pushed.revision) {
            return;
        }
        if is_busy {
            if !self.pending_push.is_disposed() {
                self.pending_push.update_value(|slot| {
                    let keep_existing = slot.as_ref().is_some_and(|(held_op, held)| {
                        *held_op == op_gen
                            && held
                                .revision
                                .zip(pushed.revision)
                                .is_some_and(|(existing, incoming)| incoming < existing)
                    });
                    if !keep_existing {
                        *slot = Some((op_gen, pushed));
                    }
                });
            }
            return;
        }
        self.apply_remote(target.clone(), op_gen, &pushed);
    }

    pub(super) fn drain_pending_push(self, target: &DraftSyncTarget, target_gen: u64, op_gen: u64) {
        let held = self.pending_push.try_update_value(Option::take).flatten();
        if let Some((held_op_gen, pushed)) = held
            && held_op_gen == op_gen
        {
            self.accept_push(target, target_gen, pushed);
        }
    }

    pub(super) fn fetch_remote_current(self) {
        let Some(target) = self.active_target() else {
            return;
        };
        let Some(op_gen) = self.current_op_gen() else {
            return;
        };
        self.spawn_fetch(target, op_gen, false);
    }

    fn spawn_fetch(self, target: DraftSyncTarget, op_gen: u64, is_initial: bool) {
        let revision_at_start = self.synced_revision();
        spawn_local(async move {
            let outcome = transport::fetch_http(&target).await;
            if self.current_op_gen() != Some(op_gen) {
                return;
            }
            let fetched = match outcome {
                Ok(resp) => resp,
                Err(err) => {
                    let awaits_remote =
                        (is_initial && !self.receives_pushes()) || self.needs_remote_refetch();
                    if awaits_remote && !err.is_permanent_client_error() {
                        self.arm_fetch_retry_timer(target, op_gen, is_initial);
                    }
                    return;
                }
            };
            if is_overtaken_fetch(revision_at_start, self.synced_revision(), fetched.revision) {
                return;
            }
            self.apply_remote(target, op_gen, &fetched);
        });
    }

    fn apply_remote(self, target: DraftSyncTarget, op_gen: u64, remote: &GetServerDraftResponse) {
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let remote_snapshot = remote.draft.as_ref().map(DraftSnapshot::from_dto);
        let update_payload =
            remote
                .draft
                .as_ref()
                .zip(remote_snapshot.as_ref())
                .map(|(dto, snapshot)| RemoteDraftUpdate {
                    snapshot: snapshot.clone(),
                    attachments: dto.attachments.clone(),
                    updated_at: dto.updated_at,
                });
        let outcome = cell.borrow_mut().apply_remote_snapshot(
            op_gen,
            remote_snapshot.as_ref(),
            remote.revision,
        );
        match outcome {
            RemoteDraftOutcome::Applied => {
                self.sync_signals_from_machine(&cell.borrow());
                if let Some(Some(hook)) = self.on_remote.try_with_value(Clone::clone) {
                    hook(update_payload);
                }
            }
            RemoteDraftOutcome::Deferred => {
                if !self.deferred_remote_attachments.is_disposed() {
                    self.deferred_remote_attachments.set_value(update_payload);
                }
            }
            RemoteDraftOutcome::Ignored => {}
            RemoteDraftOutcome::DiscardSentDraft { revision } => {
                spawn_live_delete(target, Some(revision));
            }
        }
    }

    pub(super) fn clear_locally(self, clear: impl FnOnce(&mut DraftSyncMachine)) {
        self.cancel_timer();
        let detached_put = self
            .in_flight_control
            .try_update_value(Option::take)
            .flatten();
        if let Some(cell) = self.machine.try_with_value(Rc::clone) {
            clear(&mut cell.borrow_mut());
            let detached_keepalives = self
                .keepalive_controls
                .try_update_value(std::mem::take)
                .unwrap_or_default();
            for control in detached_put.into_iter().chain(detached_keepalives) {
                control.borrow_mut().cleared_by_send = cell.borrow_mut().track_pending_clear();
            }
            if !self.pending_push.is_disposed() {
                self.pending_push.set_value(None);
            }
            self.sync_signals_from_machine(&cell.borrow());
        }
        self.wake_flush_waiters();
    }

    pub(super) fn settle_send_clear(
        self,
        settle: impl FnOnce(&mut DraftSyncMachine) -> SendClearFollowUp,
    ) {
        let follow_up = self
            .machine
            .try_with_value(|cell| settle(&mut cell.borrow_mut()))
            .unwrap_or(SendClearFollowUp::None);
        match follow_up {
            SendClearFollowUp::None => {}
            SendClearFollowUp::RefetchActive => self.fetch_remote_current(),
            SendClearFollowUp::ReconcileParked(target) => {
                spawn_local(self.reconcile_parked_send(target));
            }
        }
    }

    async fn reconcile_parked_send(self, target: DraftSyncTarget) {
        let fetched = match transport::fetch_http(&target).await {
            Ok(fetched) => fetched,
            Err(err) => {
                leptos::logging::warn!("sent draft check failed: {err}");
                return;
            }
        };
        let remote = fetched
            .draft
            .as_ref()
            .map(|draft| DraftSnapshot::from_dto(draft).normalized());
        let discard = self
            .machine
            .try_with_value(|cell| {
                cell.borrow_mut()
                    .reconcile_parked_send(&target, remote.as_ref(), fetched.revision)
            })
            .flatten();
        if let Some(revision) = discard {
            spawn_live_delete(target, Some(revision));
        }
    }

    fn arm_fetch_retry_timer(self, target: DraftSyncTarget, op_gen: u64, is_initial: bool) {
        if self.fetch_retry_timer.is_disposed() {
            return;
        }
        self.fetch_retry_timer.update_value(|timer| {
            timer.arm(DRAFT_RETRY_DELAY_MS, move || {
                if self.current_op_gen() != Some(op_gen) {
                    return;
                }
                self.spawn_fetch(target, op_gen, is_initial);
            });
        });
    }

    pub(super) fn cancel_fetch_retry_timer(self) {
        if !self.fetch_retry_timer.is_disposed() {
            self.fetch_retry_timer
                .update_value(DraftDebounceTimer::cancel);
        }
    }
}

pub(super) fn spawn_live_delete(target: DraftSyncTarget, expected_revision: Option<i64>) {
    if !target.is_valid() {
        return;
    }
    spawn_local(async move {
        if let Err(err) = transport::delete_live(&target, expected_revision).await {
            leptos::logging::warn!("live draft delete failed: {err}");
        }
    });
}

fn is_outdated_push(synced: Option<i64>, pushed: Option<i64>) -> bool {
    pushed.is_some() && pushed < synced
}

fn is_overtaken_fetch(at_start: Option<i64>, now: Option<i64>, fetched: Option<i64>) -> bool {
    now != at_start && fetched < now
}
