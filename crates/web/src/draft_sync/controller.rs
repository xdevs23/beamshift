// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;
use std::task::Waker;

use beamshift_contracts::{DraftScopeKindWire, GetServerDraftResponse};
use leptos::prelude::*;

use super::live_remote::spawn_live_delete;
use super::machine::DraftSyncMachine;
use super::machine_types::{ComposingEndedOutcome, DictationBodyOutcome, DraftScheduleAction};
use super::model::{DraftSnapshot, DraftSyncTarget, DraftToastCtx, DraftsRevs, RemoteDraftUpdate};
use super::send_clear::{SendClearOutcome, SendClearToken};
use super::unload::{
    DraftDebounceTimer, now_millis_monotonic, register_dirty_flusher, unregister_dirty_flusher,
};
use crate::api::ClientApiError;
use crate::socket::{DraftSubGuard, ServerSocketLifecycle};

#[derive(Default)]
pub(super) struct InFlightControl {
    pub(super) handoff: Option<DraftSnapshot>,
    pub(super) cleared_by_send: Option<SendClearToken>,
    pub(super) keepalive_payload: Option<DraftSnapshot>,
}

pub(super) type SharedInFlightControl = Rc<RefCell<InFlightControl>>;
pub(super) type RemoteHookFn = Rc<dyn Fn(Option<RemoteDraftUpdate>)>;
pub(super) type DeferredDictationHookFn = Rc<dyn Fn(String)>;

#[derive(Clone, Copy)]
pub struct DraftSyncController {
    pub(super) machine: StoredValue<Rc<RefCell<DraftSyncMachine>>, LocalStorage>,
    pub(super) flush_waiters: StoredValue<Rc<RefCell<Vec<Waker>>>, LocalStorage>,
    pub(super) in_flight_control: StoredValue<Option<SharedInFlightControl>, LocalStorage>,
    pub(super) keepalive_controls: StoredValue<Vec<SharedInFlightControl>, LocalStorage>,
    pub(super) last_put_error: StoredValue<Option<ClientApiError>>,
    pub(super) timer: StoredValue<DraftDebounceTimer, LocalStorage>,
    pub(super) fetch_retry_timer: StoredValue<DraftDebounceTimer, LocalStorage>,
    pub(super) subscription: StoredValue<Option<DraftSubGuard>, LocalStorage>,
    pub(super) pending_push: StoredValue<Option<(u64, GetServerDraftResponse)>, LocalStorage>,
    pub(super) local_body: RwSignal<String>,
    pub(super) synced_body: RwSignal<String>,
    pub(super) local_title: RwSignal<String>,
    pub(super) synced_title: RwSignal<String>,
    pub(super) is_composing: RwSignal<bool>,
    pub(super) deferred_remote_attachments: StoredValue<Option<RemoteDraftUpdate>, LocalStorage>,
    pub(super) on_remote: StoredValue<Option<RemoteHookFn>, LocalStorage>,
    pub(super) on_deferred_dictation: StoredValue<Option<DeferredDictationHookFn>, LocalStorage>,
    pub(super) toast: Option<Callback<(String, bool)>>,
}

impl DraftSyncController {
    #[must_use]
    pub fn new(target: Memo<Option<DraftSyncTarget>>) -> Self {
        let toast = use_context::<DraftToastCtx>().map(|ctx| ctx.0);
        let controller = Self {
            machine: StoredValue::new_local(Rc::new(RefCell::new(DraftSyncMachine::new()))),
            flush_waiters: StoredValue::new_local(Rc::new(RefCell::new(Vec::new()))),
            in_flight_control: StoredValue::new_local(None),
            keepalive_controls: StoredValue::new_local(Vec::new()),
            last_put_error: StoredValue::new(None),
            timer: StoredValue::new_local(DraftDebounceTimer::new()),
            fetch_retry_timer: StoredValue::new_local(DraftDebounceTimer::new()),
            subscription: StoredValue::new_local(None),
            pending_push: StoredValue::new_local(None),
            local_body: RwSignal::new(String::new()),
            synced_body: RwSignal::new(String::new()),
            local_title: RwSignal::new(String::new()),
            synced_title: RwSignal::new(String::new()),
            is_composing: RwSignal::new(false),
            deferred_remote_attachments: StoredValue::new_local(None),
            on_remote: StoredValue::new_local(None),
            on_deferred_dictation: StoredValue::new_local(None),
            toast,
        };
        let flusher_id =
            register_dirty_flusher(Rc::new(move || controller.flush_dirty_keepalive()));
        let drafts_revs = use_context::<DraftsRevs>();
        let target_effect = Effect::new(move |prev_target: Option<Option<DraftSyncTarget>>| {
            let next_target = target.get();
            let previous = prev_target.flatten();
            if next_target != previous {
                controller.switch_target(previous, next_target.clone());
            }
            next_target
        });
        let ws_effect = Effect::new(move |prev_rev: Option<(Option<DraftScopeKindWire>, u64)>| {
            let scope = target.with(|t| t.as_ref().map(|entry| entry.scope_kind));
            let rev = scope
                .and_then(|kind| drafts_revs.and_then(|revs| revs.signal_for_scope(kind)))
                .map_or(0, |sig| sig.get());
            if let Some((prev_scope, prev_num)) = prev_rev
                && prev_scope == scope
                && prev_num != rev
                && !controller.receives_pushes()
            {
                controller.fetch_remote_current();
            }
            (scope, rev)
        });
        let reconnect_effect = use_context::<ServerSocketLifecycle>().map(|lifecycle| {
            Effect::new(move |previous: Option<u64>| {
                let rev = lifecycle.reconnected_rev.get();
                if previous.is_some_and(|seen| seen != rev) {
                    controller.retry_unsaved();
                }
                rev
            })
        });
        on_cleanup(move || {
            unregister_dirty_flusher(flusher_id);
            target_effect.stop();
            ws_effect.stop();
            if let Some(effect) = reconnect_effect {
                effect.stop();
            }
            controller.flush_unmount();
        });
        controller
    }

    pub fn set_on_remote(self, hook: impl Fn(Option<RemoteDraftUpdate>) + 'static) {
        if !self.on_remote.is_disposed() {
            self.on_remote
                .set_value(Some(Rc::new(hook) as RemoteHookFn));
        }
    }

    pub fn set_on_deferred_dictation(self, hook: impl Fn(String) + 'static) {
        if !self.on_deferred_dictation.is_disposed() {
            self.on_deferred_dictation
                .set_value(Some(Rc::new(hook) as DeferredDictationHookFn));
        }
    }

    #[must_use]
    pub fn local_body(self) -> Signal<String> {
        Signal::from(self.local_body)
    }

    #[must_use]
    pub fn synced_body(self) -> Signal<String> {
        Signal::from(self.synced_body)
    }

    #[must_use]
    pub fn local_title(self) -> Signal<String> {
        Signal::from(self.local_title)
    }

    #[must_use]
    pub fn synced_title(self) -> Signal<String> {
        Signal::from(self.synced_title)
    }

    #[must_use]
    pub fn is_composing(self) -> Signal<bool> {
        Signal::from(self.is_composing)
    }

    #[must_use]
    pub fn synced_revision(self) -> Option<i64> {
        self.machine
            .try_with_value(|cell| cell.borrow().synced_revision())
            .flatten()
    }

    pub fn cancel_pending_timer(self) {
        self.cancel_timer();
    }

    pub fn set_composing(self, composing: bool) {
        if !self.is_composing.is_disposed() {
            self.is_composing.set(composing);
        }
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let outcome = cell.borrow_mut().set_composing(composing);
        match outcome {
            ComposingEndedOutcome::None => {}
            ComposingEndedOutcome::AppliedRemote => {
                self.sync_signals_from_machine(&cell.borrow());
                let deferred = self
                    .deferred_remote_attachments
                    .try_update_value(Option::take)
                    .flatten();
                if let Some(Some(hook)) = self.on_remote.try_with_value(Clone::clone) {
                    hook(deferred);
                }
            }
            ComposingEndedOutcome::AppliedDictation(dictation_outcome) => {
                self.sync_signals_from_machine(&cell.borrow());
                if dictation_outcome.has_unsent_local {
                    self.flush_now();
                } else {
                    self.cancel_timer();
                }
                if let Some(Some(hook)) = self.on_deferred_dictation.try_with_value(Clone::clone) {
                    hook(dictation_outcome.body);
                }
            }
            ComposingEndedOutcome::DiscardSentDraft { revision } => {
                if !self.deferred_remote_attachments.is_disposed() {
                    self.deferred_remote_attachments.set_value(None);
                }
                if let Some(target) = self.active_target() {
                    spawn_live_delete(target, Some(revision));
                }
            }
            ComposingEndedOutcome::FlushLocal => {
                self.flush_now();
            }
        }
    }

    pub fn set_body(self, body: String) {
        self.update_local(|snap| snap.body = body);
    }

    pub fn set_title(self, title: String) {
        self.update_local(|snap| {
            snap.title = (!title.is_empty()).then_some(title);
        });
    }

    pub fn set_attachment_ids(self, attachment_ids: Vec<String>) {
        self.update_local(|snap| snap.attachment_ids = attachment_ids);
    }

    pub fn update_local(self, mutate: impl FnOnce(&mut DraftSnapshot)) {
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let next = {
            let mut next = cell.borrow().local().clone();
            mutate(&mut next);
            next
        };
        self.apply_local_snapshot(next);
    }

    pub fn apply_local_snapshot(self, next: DraftSnapshot) {
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let target = self.active_target();
        let now_ms = now_millis_monotonic();
        let (action, target_gen, op_gen) = {
            let mut machine = cell.borrow_mut();
            let action = machine.record_local_edit(next, now_ms);
            (action, machine.target_gen(), machine.op_gen())
        };
        self.sync_signals_from_machine(&cell.borrow());
        let Some(target) = target else {
            return;
        };
        match action {
            DraftScheduleAction::CancelTimers => {
                self.cancel_timer();
                self.drain_pending_push(&target, target_gen, op_gen);
            }
            DraftScheduleAction::WaitForInFlight => {}
            DraftScheduleAction::ScheduleTimerMs(delay_ms) => {
                self.arm_timer(delay_ms, target, op_gen);
            }
            DraftScheduleAction::FlushNow(ticket) => {
                self.cancel_timer();
                self.spawn_put(target, ticket);
            }
        }
    }

    pub fn apply_server_dictation_body(
        self,
        body: String,
        revision: i64,
    ) -> Option<DictationBodyOutcome> {
        let cell = self.machine.try_with_value(Rc::clone)?;
        let outcome = cell
            .borrow_mut()
            .apply_server_dictation_body(body, revision)?;
        if !outcome.has_unsent_local {
            self.cancel_timer();
        }
        self.sync_signals_from_machine(&cell.borrow());
        if outcome.has_unsent_local {
            self.flush_now();
        }
        Some(outcome)
    }

    pub fn flush_now(self) {
        self.cancel_timer();
        let Some(target) = self.active_target() else {
            return;
        };
        let Some(cell) = self.machine.try_with_value(Rc::clone) else {
            return;
        };
        let ticket = cell.borrow_mut().flush_now();
        if let Some(ticket) = ticket {
            self.spawn_put(target, ticket);
        }
    }

    pub fn clear_now(self, send_delete: bool) {
        let target = self.active_target();
        let current_rev = self.synced_revision();
        self.clear_locally(DraftSyncMachine::mark_cleared);
        if send_delete && let Some(target) = target {
            spawn_live_delete(target, current_rev);
        }
        if self.needs_remote_refetch() {
            self.fetch_remote_current();
        }
    }

    pub fn begin_send_clear(self) -> Option<SendClearToken> {
        let mut token = None;
        self.clear_locally(|machine| token = machine.begin_send_clear());
        token
    }

    pub fn finish_send_clear(self, token: SendClearToken, outcome: SendClearOutcome) {
        self.settle_send_clear(|machine| machine.finish_send_clear(token, outcome));
    }

    pub(super) fn sync_signals_from_machine(self, machine: &DraftSyncMachine) {
        if !self.local_body.is_disposed() && self.local_body.get_untracked() != machine.local().body
        {
            self.local_body.set(machine.local().body.clone());
        }
        if !self.synced_body.is_disposed()
            && self.synced_body.get_untracked() != machine.synced().body
        {
            self.synced_body.set(machine.synced().body.clone());
        }
        let next_local_title = machine.local().title.as_deref().unwrap_or("");
        if !self.local_title.is_disposed() && self.local_title.get_untracked() != next_local_title {
            self.local_title.set(next_local_title.to_owned());
        }
        let next_synced_title = machine.synced().title.as_deref().unwrap_or("");
        if !self.synced_title.is_disposed()
            && self.synced_title.get_untracked() != next_synced_title
        {
            self.synced_title.set(next_synced_title.to_owned());
        }
    }

    pub(super) fn arm_timer(self, delay_ms: u64, target: DraftSyncTarget, op_gen: u64) {
        if self.timer.is_disposed() {
            return;
        }
        self.timer.update_value(|timer| {
            timer.arm(delay_ms, move || {
                let Some(cell) = self.machine.try_with_value(Rc::clone) else {
                    return;
                };
                if let Some(ticket) = cell.borrow_mut().on_timer_fired(op_gen) {
                    self.spawn_put(target, ticket);
                }
            });
        });
    }

    pub(super) fn cancel_timer(self) {
        if !self.timer.is_disposed() {
            self.timer.update_value(DraftDebounceTimer::cancel);
        }
    }

    pub(super) fn wake_flush_waiters(self) {
        let drained = self
            .flush_waiters
            .try_with_value(|waiters| std::mem::take(&mut *waiters.borrow_mut()));
        if let Some(waiters) = drained {
            for waker in waiters {
                waker.wake();
            }
        }
    }
}
