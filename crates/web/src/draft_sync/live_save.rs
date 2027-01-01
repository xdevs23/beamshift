// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;
use std::task::Poll;

use beamshift_contracts::ServerDraftConflictResponse;
use leptos::prelude::*;
use wasm_bindgen_futures::spawn_local;

use super::background::{persist_chained_handoff, persist_server_draft_bg_with_rev};
use super::controller::{DraftSyncController, InFlightControl, SharedInFlightControl};
use super::machine_types::{
    ConflictResolution, HandoffAction, MAX_CONFLICT_RETRIES, SaveAckOutcome, SaveTicket,
};
use super::model::{
    DraftSnapshot, DraftSyncTarget, RemoteDraftUpdate, build_put_request, saved_revision,
};
use super::transport;
use super::unload::now_millis_monotonic;
use crate::api::{self, ClientApiError, PutServerDraftOutcome};

impl DraftSyncController {
    pub(super) fn retry_unsaved(self) {
        let refused = self
            .last_put_error
            .try_with_value(|error| {
                error
                    .as_ref()
                    .is_some_and(ClientApiError::is_permanent_client_error)
            })
            .unwrap_or(false);
        if !refused {
            self.flush_now();
        }
    }

    pub async fn flush_and_wait(self) -> Result<Option<i64>, ClientApiError> {
        self.cancel_timer();
        let target = self.active_target().ok_or(ClientApiError::RequestBuild)?;
        let op_gen = self.current_op_gen().ok_or(ClientApiError::RequestBuild)?;
        self.wait_until_idle(op_gen).await;
        if self.current_op_gen() != Some(op_gen) {
            return Err(ClientApiError::RequestBuild);
        }
        let ticket = self
            .machine
            .try_with_value(|cell| cell.borrow_mut().flush_now())
            .flatten();
        if let Some(first_ticket) = ticket {
            let control = Rc::new(RefCell::new(InFlightControl::default()));
            if !self.in_flight_control.is_disposed() {
                self.in_flight_control.set_value(Some(Rc::clone(&control)));
            }
            self.run_put_loop(target, first_ticket, control, None).await;
        }
        if self.current_op_gen() != Some(op_gen) {
            return Err(ClientApiError::RequestBuild);
        }
        let still_dirty = self
            .machine
            .try_with_value(|cell| cell.borrow().has_unsynced_changes())
            .unwrap_or(false);
        if still_dirty {
            let err = self
                .last_put_error
                .try_get_value()
                .flatten()
                .unwrap_or(ClientApiError::Network);
            return Err(err);
        }
        Ok(self.synced_revision())
    }

    pub(super) fn flush_dirty_keepalive(self) {
        let Some(target) = self.active_target() else {
            return;
        };
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let (payload, expected_revision, op_gen) = {
            let machine = cell.borrow();
            if !machine.has_unsynced_changes() {
                return;
            }
            (
                machine.local().clone(),
                machine.expected_revision(),
                machine.op_gen(),
            )
        };
        if self.has_open_keepalive_for(&payload) {
            return;
        }
        let request = build_put_request(&target, &payload, Some(expected_revision));
        let keepalive_put =
            match api::start_server_draft_keepalive_put(target.project_id.as_deref(), &request) {
                Ok(started) => started,
                Err(err) => {
                    leptos::logging::warn!("keepalive draft save could not start: {err}");
                    return;
                }
            };
        self.cancel_timer();
        let control = Rc::new(RefCell::new(InFlightControl {
            keepalive_payload: Some(payload.clone()),
            ..InFlightControl::default()
        }));
        if let Some(ticket) = cell.borrow_mut().flush_now() {
            if !self.in_flight_control.is_disposed() {
                self.in_flight_control.set_value(Some(Rc::clone(&control)));
            }
            spawn_local(self.run_put_loop(target, ticket, control, Some(keepalive_put)));
        } else {
            if !self.keepalive_controls.is_disposed() {
                self.keepalive_controls
                    .update_value(|controls| controls.push(Rc::clone(&control)));
            }
            spawn_local(self.track_extra_keepalive_put(
                target,
                op_gen,
                payload,
                control,
                keepalive_put,
            ));
        }
    }

    fn has_open_keepalive_for(self, payload: &DraftSnapshot) -> bool {
        let sends_payload = |control: &SharedInFlightControl| {
            control.borrow().keepalive_payload.as_ref() == Some(payload)
        };
        self.in_flight_control
            .try_with_value(|slot| slot.as_ref().is_some_and(sends_payload))
            .unwrap_or(false)
            || self
                .keepalive_controls
                .try_with_value(|controls| controls.iter().any(sends_payload))
                .unwrap_or(false)
    }

    async fn track_extra_keepalive_put(
        self,
        target: DraftSyncTarget,
        op_gen: u64,
        payload: DraftSnapshot,
        control: SharedInFlightControl,
        keepalive_put: api::KeepaliveDraftPut,
    ) {
        let outcome = keepalive_put.outcome().await;
        if !self.keepalive_controls.is_disposed() {
            self.keepalive_controls
                .update_value(|controls| controls.retain(|open| !Rc::ptr_eq(open, &control)));
        }
        if self.current_op_gen() != Some(op_gen) {
            self.finish_detached_in_flight(&target, &control, &payload, outcome.ok().as_ref())
                .await;
            return;
        }
        match outcome {
            Ok(PutServerDraftOutcome::Saved(saved)) => {
                if let Some(cell) = self.machine.try_with_value(Rc::clone) {
                    cell.borrow_mut()
                        .on_keepalive_saved(op_gen, &payload, saved_revision(&saved));
                    self.sync_signals_from_machine(&cell.borrow());
                }
            }
            Ok(PutServerDraftOutcome::Conflict(_)) => {}
            Err(err) => leptos::logging::warn!("keepalive draft save failed: {err}"),
        }
    }

    pub(super) fn spawn_put(self, target: DraftSyncTarget, first_ticket: SaveTicket) {
        let control = Rc::new(RefCell::new(InFlightControl::default()));
        if !self.in_flight_control.is_disposed() {
            self.in_flight_control.set_value(Some(Rc::clone(&control)));
        }
        spawn_local(self.run_put_loop(target, first_ticket, control, None));
    }

    async fn run_put_loop(
        self,
        target: DraftSyncTarget,
        mut ticket: SaveTicket,
        control: SharedInFlightControl,
        mut started_put: Option<api::KeepaliveDraftPut>,
    ) {
        let mut conflict_retries = 0_u8;
        loop {
            let outcome = if let Some(started) = started_put.take() {
                let outcome = started.outcome().await;
                control.borrow_mut().keepalive_payload = None;
                outcome
            } else {
                self.save_current(&target, &ticket, &control).await
            };
            if self.current_op_gen() != Some(ticket.op_gen) {
                self.finish_detached_in_flight(
                    &target,
                    &control,
                    &ticket.payload,
                    outcome.ok().as_ref(),
                )
                .await;
                break;
            }
            let follow_up = match outcome {
                Ok(PutServerDraftOutcome::Saved(saved)) => {
                    conflict_retries = 0;
                    self.handle_put_saved(&ticket, saved_revision(&saved))
                }
                Ok(PutServerDraftOutcome::Conflict(conflict)) => {
                    let retry =
                        self.handle_put_conflict(&target, &ticket, &conflict, conflict_retries);
                    conflict_retries = conflict_retries.saturating_add(1);
                    retry
                }
                Err(err) => {
                    self.handle_put_error(&target, &ticket, err);
                    None
                }
            };
            match follow_up {
                Some(next) => ticket = next,
                None => break,
            }
        }
        if self.current_op_gen() == Some(ticket.op_gen) && !self.in_flight_control.is_disposed() {
            self.in_flight_control.set_value(None);
            self.drain_pending_push(&target, ticket.target_gen, ticket.op_gen);
        }
        self.wake_flush_waiters();
    }

    async fn save_current(
        self,
        target: &DraftSyncTarget,
        ticket: &SaveTicket,
        control: &SharedInFlightControl,
    ) -> Result<PutServerDraftOutcome, ClientApiError> {
        let project_id = target.project_id.as_deref();
        let expected_revision = self
            .machine
            .try_with_value(|cell| cell.borrow().expected_revision());
        let request = build_put_request(target, &ticket.payload, expected_revision);
        let outcome = transport::save_live(project_id, &request).await;
        let is_last_attempt = self.current_op_gen() != Some(ticket.op_gen) && {
            let control = control.borrow();
            control.handoff.is_none() && control.cleared_by_send.is_none()
        };
        if is_last_attempt && outcome == Err(ClientApiError::Network) {
            return transport::save_http(project_id, &request).await;
        }
        outcome
    }

    async fn finish_detached_in_flight(
        self,
        target: &DraftSyncTarget,
        control: &SharedInFlightControl,
        payload: &DraftSnapshot,
        outcome: Option<&PutServerDraftOutcome>,
    ) {
        let (handoff, cleared_by_send) = {
            let mut ctrl = control.borrow_mut();
            (ctrl.handoff.take(), ctrl.cleared_by_send.take())
        };
        if let Some(latest) = handoff {
            let server_revision = outcome.and_then(|settled| match settled {
                PutServerDraftOutcome::Saved(saved) => saved_revision(saved),
                PutServerDraftOutcome::Conflict(conflict) => conflict.revision,
            });
            persist_chained_handoff(target, latest, server_revision).await;
        } else if cleared_by_send.is_none()
            && let Some(PutServerDraftOutcome::Conflict(conflict)) = outcome
        {
            persist_chained_handoff(target, payload.clone(), conflict.revision).await;
        }
        if let Some(token) = cleared_by_send {
            let discard = outcome.and_then(|settled| {
                self.machine
                    .try_with_value(|cell| {
                        cell.borrow()
                            .detached_put_revision_to_discard(&token, payload, settled)
                    })
                    .unwrap_or_else(|| match settled {
                        PutServerDraftOutcome::Saved(saved) => saved_revision(saved),
                        PutServerDraftOutcome::Conflict(_) => None,
                    })
            });
            let cleared_revision = match discard {
                Some(revision) => match transport::delete_live(target, Some(revision)).await {
                    Ok(()) => Some(revision),
                    Err(err) => {
                        leptos::logging::warn!("post-clear stale draft cleanup failed: {err}");
                        None
                    }
                },
                None => None,
            };
            self.settle_send_clear(|machine| machine.finish_detached_put(token, cleared_revision));
        }
    }

    fn handle_put_saved(self, ticket: &SaveTicket, server_rev: Option<i64>) -> Option<SaveTicket> {
        if !self.last_put_error.is_disposed() {
            self.last_put_error.set_value(None);
        }
        let cell = self.machine.try_with_value(Rc::clone)?;
        let outcome = cell
            .borrow_mut()
            .on_save_ack(ticket.op_gen, ticket.save_gen, server_rev);
        self.sync_signals_from_machine(&cell.borrow());
        match outcome {
            SaveAckOutcome::NextSave(next) => Some(next),
            SaveAckOutcome::Idle | SaveAckOutcome::Stale => None,
        }
    }

    fn handle_put_conflict(
        self,
        target: &DraftSyncTarget,
        ticket: &SaveTicket,
        conflict: &ServerDraftConflictResponse,
        conflict_retries: u8,
    ) -> Option<SaveTicket> {
        let cell = self.machine.try_with_value(Rc::clone)?;
        let remote_snapshot = conflict.draft.as_ref().map(DraftSnapshot::from_dto);
        let remote_update =
            conflict
                .draft
                .as_ref()
                .zip(remote_snapshot.as_ref())
                .map(|(dto, snap)| RemoteDraftUpdate {
                    snapshot: snap.clone(),
                    attachments: dto.attachments.clone(),
                    updated_at: dto.updated_at,
                });
        let allow_retry = conflict_retries < MAX_CONFLICT_RETRIES;
        let reconcile_body = self
            .on_deferred_dictation
            .try_with_value(Option::is_some)
            .unwrap_or(false);
        let resolution = cell.borrow_mut().on_save_conflict(
            ticket.op_gen,
            ticket.save_gen,
            remote_snapshot.as_ref(),
            conflict.revision,
            allow_retry,
            reconcile_body,
        );
        self.sync_signals_from_machine(&cell.borrow());
        match resolution {
            ConflictResolution::RetryLocal {
                ticket: next,
                reconciled_body,
            } => {
                if let Some(body) = reconciled_body
                    && let Some(Some(hook)) =
                        self.on_deferred_dictation.try_with_value(Clone::clone)
                {
                    hook(body);
                }
                Some(next)
            }
            ConflictResolution::RetryLater(delay_ms) => {
                self.arm_timer(delay_ms, target.clone(), ticket.op_gen);
                None
            }
            ConflictResolution::AdoptRemote => {
                if let Some(Some(hook)) = self.on_remote.try_with_value(Clone::clone) {
                    hook(remote_update);
                }
                None
            }
            ConflictResolution::DeferredWhileComposing
            | ConflictResolution::Synced
            | ConflictResolution::Stale => None,
        }
    }

    fn handle_put_error(self, target: &DraftSyncTarget, ticket: &SaveTicket, err: ClientApiError) {
        let permanent = err.is_permanent_client_error();
        let message = permanent.then(|| {
            format!("Draft could not be saved: {err}. Copy your text or reload before closing.")
        });
        if !self.last_put_error.is_disposed() {
            self.last_put_error.set_value(Some(err));
        }
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let retry_delay = cell.borrow_mut().on_save_error(
            ticket.op_gen,
            ticket.save_gen,
            now_millis_monotonic(),
            permanent,
        );
        if let Some(message) = message {
            if let Some(toast) = self.toast {
                toast.run((message, true));
            }
        } else if let Some(delay_ms) = retry_delay {
            self.arm_timer(delay_ms, target.clone(), ticket.op_gen);
        }
    }

    pub(super) fn handoff_dirty_for_target(self, target: DraftSyncTarget) {
        let action = self
            .machine
            .try_with_value(|cell| cell.borrow().plan_handoff())
            .unwrap_or(HandoffAction::None);
        let control = self
            .in_flight_control
            .try_update_value(Option::take)
            .flatten();
        match action {
            HandoffAction::None => {}
            HandoffAction::ChainAfterInFlight(latest) => {
                if let Some(ctrl) = control {
                    ctrl.borrow_mut().handoff = Some(latest);
                } else {
                    persist_server_draft_bg_with_rev(target, latest, None);
                }
            }
            HandoffAction::SendNow {
                payload,
                expected_revision,
            } => {
                persist_server_draft_bg_with_rev(target, payload, expected_revision);
            }
        }
    }

    pub(super) fn flush_unmount(self) {
        self.cancel_timer();
        self.cancel_fetch_retry_timer();
        if let Some(target) = self.active_target() {
            self.handoff_dirty_for_target(target);
        }
        self.wake_flush_waiters();
    }

    async fn wait_until_idle(self, op_gen: u64) {
        std::future::poll_fn(|cx| {
            if self.current_op_gen() != Some(op_gen) {
                return Poll::Ready(());
            }
            let in_flight = self
                .machine
                .try_with_value(|cell| cell.borrow().is_in_flight())
                .unwrap_or(false);
            if !in_flight {
                return Poll::Ready(());
            }
            if let Some(waiters) = self.flush_waiters.try_with_value(Rc::clone) {
                waiters.borrow_mut().push(cx.waker().clone());
                Poll::Pending
            } else {
                Poll::Ready(())
            }
        })
        .await;
    }
}
