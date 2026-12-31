// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::rc::Rc;

use beamshift_contracts::{
    DraftScopeKindWire, VoiceClientMessage, VoiceErrorCode, VoiceServerMessage,
};
pub(super) use beamshift_contracts::{byte_index_to_utf16_offset, utf16_offset_to_byte_index};
use futures_util::future::join;
use js_sys::ArrayBuffer;
use leptos::prelude::*;
use percent_encoding::{NON_ALPHANUMERIC, utf8_percent_encode};
use serde::{Deserialize, Serialize};
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{BinaryType, CloseEvent, MessageEvent, WebSocket};

use crate::api::ClientApiError;
use crate::draft_sync::{DraftSyncController, DraftSyncTarget};
use crate::float_convert::float_to_u64;
use crate::socket::{ConnectionState, ServerSocketLifecycle, same_origin_websocket_url};
use crate::voice::WORKLET_OUTPUT_SAMPLE_RATE;
use crate::voice_capture::{
    CaptureError, CaptureFrame, CaptureGuard, begin_capture, warn_browser_failure,
};
use crate::voice_model_status::VoiceModelStatus;

const DICTATION_RESUME_INTENT_KEY: &str = "beamshift:dictation-resume-intent";
pub const DICTATION_RESUME_TTL_MS: u64 = 60_000;
const RESUME_CLOCK_SKEW_TOLERANCE_MS: u64 = 5_000;
const WS_CLOSE_SERVICE_RESTART: u16 = 1012;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictatePhase {
    Idle,
    Preparing,
    Listening,
    Finishing,
    PausedForRestart,
    ResumePrompt,
}

impl DictatePhase {
    #[must_use]
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Idle)
    }

    #[must_use]
    pub const fn is_recording(self) -> bool {
        matches!(self, Self::Preparing | Self::Listening | Self::Finishing)
    }

    #[must_use]
    pub const fn should_pause_for_restart(self) -> bool {
        matches!(self, Self::Preparing | Self::Listening)
    }

    #[must_use]
    pub const fn is_paused_or_prompt(self) -> bool {
        matches!(self, Self::PausedForRestart | Self::ResumePrompt)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DictationResumeIntent {
    #[serde(default)]
    pub project_id: Option<String>,
    pub scope_kind: DraftScopeKindWire,
    pub target_id: String,
    pub created_at_ms: u64,
}

impl DictationResumeIntent {
    #[must_use]
    pub fn new(target: &DraftSyncTarget, now_ms: u64) -> Self {
        Self {
            project_id: target.project_id.clone(),
            scope_kind: target.scope_kind,
            target_id: target.target_id.clone(),
            created_at_ms: now_ms,
        }
    }

    #[must_use]
    pub fn matches_target(&self, target: &DraftSyncTarget) -> bool {
        self.project_id == target.project_id
            && self.scope_kind == target.scope_kind
            && self.target_id == target.target_id
    }

    #[must_use]
    pub const fn is_fresh(&self, now_ms: u64) -> bool {
        if now_ms >= self.created_at_ms {
            now_ms.saturating_sub(self.created_at_ms) <= DICTATION_RESUME_TTL_MS
        } else {
            self.created_at_ms.saturating_sub(now_ms) <= RESUME_CLOCK_SKEW_TOLERANCE_MS
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectDecision {
    Noop,
    AutoResume,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MountResumeDecision {
    Noop,
    ClearExpired,
    AttemptAutoResume,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SocketCloseOutcome {
    StayPaused,
    PausedForRestart(Option<DictationResumeIntent>),
    EndedQuietly,
    ErrorToast(&'static str),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ServerErrorOutcome {
    PausedForRestart(Option<DictationResumeIntent>),
    EndedQuietly,
    ErrorToast(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DictationStateMachine {
    phase: DictatePhase,
    resume_intent: Option<DictationResumeIntent>,
}

impl Default for DictationStateMachine {
    fn default() -> Self {
        Self::new()
    }
}

impl DictationStateMachine {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            phase: DictatePhase::Idle,
            resume_intent: None,
        }
    }

    #[must_use]
    pub const fn phase(&self) -> DictatePhase {
        self.phase
    }

    #[cfg(test)]
    #[must_use]
    pub const fn resume_intent(&self) -> Option<&DictationResumeIntent> {
        self.resume_intent.as_ref()
    }

    pub fn begin_preparing(&mut self) -> DictatePhase {
        self.resume_intent = None;
        self.phase = DictatePhase::Preparing;
        self.phase
    }

    pub const fn on_listening(&mut self) -> DictatePhase {
        if matches!(self.phase, DictatePhase::Preparing) {
            self.phase = DictatePhase::Listening;
        }
        self.phase
    }

    pub const fn on_stop(&mut self) -> DictatePhase {
        if matches!(self.phase, DictatePhase::Listening) {
            self.phase = DictatePhase::Finishing;
        }
        self.phase
    }

    pub fn on_paused_for_restart(
        &mut self,
        target: Option<&DraftSyncTarget>,
        now_ms: u64,
    ) -> Option<DictationResumeIntent> {
        if !self.phase.should_pause_for_restart() && self.phase != DictatePhase::PausedForRestart {
            return None;
        }
        self.phase = DictatePhase::PausedForRestart;
        let intent = target.map(|entry| DictationResumeIntent::new(entry, now_ms));
        self.resume_intent.clone_from(&intent);
        intent
    }

    pub fn on_server_reconnected(
        &mut self,
        target: Option<&DraftSyncTarget>,
        now_ms: u64,
    ) -> ReconnectDecision {
        if self.phase != DictatePhase::PausedForRestart {
            return ReconnectDecision::Noop;
        }
        let matches = match (self.resume_intent.as_ref(), target) {
            (Some(intent), Some(active)) => {
                intent.is_fresh(now_ms) && intent.matches_target(active)
            }
            _ => false,
        };
        self.resume_intent = None;
        if matches {
            ReconnectDecision::AutoResume
        } else {
            self.phase = DictatePhase::Idle;
            ReconnectDecision::Noop
        }
    }

    pub fn evaluate_mount_intent(
        &self,
        intent: Option<&DictationResumeIntent>,
        target: &DraftSyncTarget,
        now_ms: u64,
    ) -> MountResumeDecision {
        if self.phase != DictatePhase::Idle {
            return MountResumeDecision::Noop;
        }
        let Some(stored) = intent else {
            return MountResumeDecision::Noop;
        };
        if !stored.is_fresh(now_ms) {
            return MountResumeDecision::ClearExpired;
        }
        if stored.matches_target(target) {
            MountResumeDecision::AttemptAutoResume
        } else {
            MountResumeDecision::Noop
        }
    }

    pub fn on_auto_resume_blocked(&mut self) -> DictatePhase {
        self.resume_intent = None;
        self.phase = DictatePhase::ResumePrompt;
        self.phase
    }

    pub fn on_dismiss_resume_prompt(&mut self) -> DictatePhase {
        self.resume_intent = None;
        self.phase = DictatePhase::Idle;
        self.phase
    }

    pub fn on_cancel(&mut self) -> DictatePhase {
        self.resume_intent = None;
        self.phase = DictatePhase::Idle;
        self.phase
    }

    pub fn on_done(&mut self) -> DictatePhase {
        if self.phase == DictatePhase::PausedForRestart {
            return self.phase;
        }
        self.resume_intent = None;
        self.phase = DictatePhase::Idle;
        self.phase
    }

    pub fn on_server_error(
        &mut self,
        code: VoiceErrorCode,
        message: String,
        target: Option<&DraftSyncTarget>,
        now_ms: u64,
    ) -> ServerErrorOutcome {
        if code == VoiceErrorCode::ServerRestarting {
            if self.phase.should_pause_for_restart() || self.phase == DictatePhase::PausedForRestart
            {
                let intent = self.on_paused_for_restart(target, now_ms);
                return ServerErrorOutcome::PausedForRestart(intent);
            }
            self.resume_intent = None;
            self.phase = DictatePhase::Idle;
            return ServerErrorOutcome::EndedQuietly;
        }
        self.resume_intent = None;
        self.phase = DictatePhase::Idle;
        ServerErrorOutcome::ErrorToast(message)
    }

    pub fn on_socket_closed(
        &mut self,
        opened: bool,
        close_code: u16,
        target: Option<&DraftSyncTarget>,
        now_ms: u64,
    ) -> SocketCloseOutcome {
        if self.phase == DictatePhase::PausedForRestart {
            return SocketCloseOutcome::StayPaused;
        }
        if close_code == WS_CLOSE_SERVICE_RESTART && self.phase.should_pause_for_restart() {
            let intent = self.on_paused_for_restart(target, now_ms);
            return SocketCloseOutcome::PausedForRestart(intent);
        }
        match self.phase {
            DictatePhase::Preparing | DictatePhase::Listening => {
                self.resume_intent = None;
                self.phase = DictatePhase::Idle;
                let reason = if opened {
                    "Speech connection dropped"
                } else {
                    "Unable to reach speech service"
                };
                SocketCloseOutcome::ErrorToast(reason)
            }
            DictatePhase::Finishing | DictatePhase::Idle | DictatePhase::ResumePrompt => {
                if self.phase == DictatePhase::Finishing {
                    self.phase = DictatePhase::Idle;
                }
                SocketCloseOutcome::EndedQuietly
            }
            DictatePhase::PausedForRestart => SocketCloseOutcome::StayPaused,
        }
    }
}

#[must_use]
pub fn build_dictate_ws_path(
    target: &DraftSyncTarget,
    insert_offset: Option<usize>,
    base_revision: Option<i64>,
) -> Option<String> {
    let scope = target.scope_kind.as_str()?;
    let encoded_target = utf8_percent_encode(&target.target_id, NON_ALPHANUMERIC);
    let mut path = match target.project_id.as_deref() {
        Some(project_id) => {
            let encoded_project = utf8_percent_encode(project_id, NON_ALPHANUMERIC);
            format!(
                "/ws/manager/dictate?project_id={encoded_project}&scope_kind={scope}&target_id={encoded_target}"
            )
        }
        None if target.scope_kind == DraftScopeKindWire::ScratchChat => {
            format!("/ws/manager/dictate?scope_kind={scope}&target_id={encoded_target}")
        }
        None => return None,
    };
    if let Some(offset) = insert_offset {
        path.push_str("&insert_offset=");
        path.push_str(&offset.to_string());
    }
    if let Some(rev) = base_revision.filter(|value| *value >= 0) {
        path.push_str("&base_revision=");
        path.push_str(&rev.to_string());
    }
    Some(path)
}

#[derive(Clone, Copy)]
struct DictationInternals {
    set_phase: WriteSignal<DictatePhase>,
    set_elapsed_secs: WriteSignal<u32>,
    set_insert_offset: WriteSignal<Option<usize>>,
    voice_model: VoiceModelStatus,
    draft_text: RwSignal<String>,
    draft_sync: DraftSyncController,
    draft_target: Memo<Option<DraftSyncTarget>>,
    show_toast: Callback<(String, bool)>,
    machine: StoredValue<Rc<RefCell<DictationStateMachine>>, LocalStorage>,
    paused_insert_offset: StoredValue<Option<usize>>,
    session: StoredValue<Option<ActiveDictation>, LocalStorage>,
    next_id: StoredValue<u64>,
}

#[derive(Clone, Copy)]
pub struct ManagerDictation {
    pub phase: ReadSignal<DictatePhase>,
    pub elapsed_secs: ReadSignal<u32>,
    pub insert_offset: ReadSignal<Option<usize>>,
    pub pending_caret: RwSignal<Option<usize>>,
    inner: StoredValue<DictationInternals, LocalStorage>,
}

impl ManagerDictation {
    pub fn new(
        voice_model: VoiceModelStatus,
        draft_text: RwSignal<String>,
        draft_sync: DraftSyncController,
        draft_target: Memo<Option<DraftSyncTarget>>,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        let (phase, set_phase) = signal(DictatePhase::Idle);
        let (elapsed_secs, set_elapsed_secs) = signal(0_u32);
        let (insert_offset, set_insert_offset) = signal(Option::<usize>::None);
        let pending_caret = RwSignal::new(Option::<usize>::None);
        let internals = DictationInternals {
            set_phase,
            set_elapsed_secs,
            set_insert_offset,
            voice_model,
            draft_text,
            draft_sync,
            draft_target,
            show_toast,
            machine: StoredValue::new_local(Rc::new(RefCell::new(DictationStateMachine::new()))),
            paused_insert_offset: StoredValue::new(None),
            session: StoredValue::new_local(None),
            next_id: StoredValue::new(0),
        };
        let controller = Self {
            phase,
            elapsed_secs,
            insert_offset,
            pending_caret,
            inner: StoredValue::new_local(internals),
        };
        let lifecycle = use_context::<ServerSocketLifecycle>();
        let restarting_effect = lifecycle.map(|life| {
            Effect::new(move |prev_rev: Option<u64>| {
                let rev = life.restarting_rev.get();
                if prev_rev.is_some()
                    && prev_rev != Some(rev)
                    && controller
                        .phase
                        .try_get_untracked()
                        .is_some_and(DictatePhase::should_pause_for_restart)
                {
                    controller.pause_for_restart(false);
                }
                rev
            })
        });
        let reconnected_effect = lifecycle.map(|life| {
            Effect::new(move |prev_rev: Option<u64>| {
                let rev = life.reconnected_rev.get();
                if prev_rev.is_some() && prev_rev != Some(rev) {
                    controller.handle_server_reconnected();
                }
                rev
            })
        });
        let target_change_effect = Effect::new(move |prev: Option<Option<DraftSyncTarget>>| {
            let current = draft_target.get();
            if let Some(previous) = prev
                && previous != current
            {
                controller.cancel_if_target_mismatched(current.as_ref());
            }
            current
        });
        let mount_resume_effect = Effect::new(move |_| {
            let Some(target) = draft_target.get() else {
                return;
            };
            let connected = lifecycle.is_none_or(|life| {
                life.connection
                    .with(|state| matches!(state, ConnectionState::Connected { .. }))
            });
            if !connected {
                return;
            }
            controller.try_resume_from_session_storage(&target);
        });
        on_cleanup(move || {
            if let Some(effect) = restarting_effect {
                effect.stop();
            }
            if let Some(effect) = reconnected_effect {
                effect.stop();
            }
            target_change_effect.stop();
            mount_resume_effect.stop();
            controller.cleanup_on_unmount();
        });
        controller
    }

    fn internals(self) -> Option<DictationInternals> {
        self.inner.try_get_value()
    }

    pub fn take_pending_caret(self) -> Option<usize> {
        self.pending_caret
            .try_update_untracked(Option::take)
            .flatten()
    }

    pub fn toggle_at(self, anchor_utf16: Option<usize>) {
        let Some(current) = self.phase.try_get_untracked() else {
            return;
        };
        match current {
            DictatePhase::Idle | DictatePhase::ResumePrompt => {
                clear_resume_intent();
                self.start_internal(anchor_utf16, false);
            }
            DictatePhase::Listening => self.stop(),
            DictatePhase::Preparing | DictatePhase::Finishing | DictatePhase::PausedForRestart => {
                self.cancel();
            }
        }
    }

    pub fn resume_from_prompt(self, anchor_utf16: Option<usize>) {
        if self.phase.try_get_untracked() != Some(DictatePhase::ResumePrompt) {
            return;
        }
        clear_resume_intent();
        self.start_internal(anchor_utf16, false);
    }

    pub fn dismiss_resume_prompt(self) {
        if self.phase.try_get_untracked() != Some(DictatePhase::ResumePrompt) {
            return;
        }
        let Some(inner) = self.internals() else {
            return;
        };
        clear_resume_intent();
        if let Some(cell) = inner.machine.try_with_value(Rc::clone) {
            let next = cell.borrow_mut().on_dismiss_resume_prompt();
            self.set_phase_if_alive(next);
        }
        if !inner.paused_insert_offset.is_disposed() {
            inner.paused_insert_offset.set_value(None);
        }
    }

    pub fn update_insert_offset(self, utf16_offset: usize) {
        let Some(inner) = self.internals() else {
            return;
        };
        let base_revision = inner.draft_sync.synced_revision();
        let updated = inner.session.try_update_value(|slot| {
            if let Some(active) = slot.as_mut() {
                active.current_offset = Some(utf16_offset);
                if let Some(socket) = active.socket.as_ref() {
                    socket.send(&VoiceClientMessage::Cursor {
                        utf16_offset,
                        base_revision,
                    });
                }
                true
            } else {
                false
            }
        });
        if updated == Some(true) && self.phase.try_get_untracked().is_some() {
            inner.set_insert_offset.set(Some(utf16_offset));
            if !self.pending_caret.is_disposed() {
                self.pending_caret.update_untracked(|slot| *slot = None);
            }
        }
    }

    pub fn shift_insert_offset(self, added_utf16: usize, max_utf16: usize) {
        let Some(inner) = self.internals() else {
            return;
        };
        let base_revision = inner.draft_sync.synced_revision();
        let shifted = inner
            .session
            .try_update_value(|slot| {
                let active = slot.as_mut()?;
                let base = active.current_offset.unwrap_or(max_utf16);
                let next = base.saturating_add(added_utf16).min(max_utf16);
                active.current_offset = Some(next);
                if let Some(socket) = active.socket.as_ref() {
                    socket.send(&VoiceClientMessage::Cursor {
                        utf16_offset: next,
                        base_revision,
                    });
                }
                Some(next)
            })
            .flatten();
        if let Some(offset) = shifted
            && self.phase.try_get_untracked().is_some()
        {
            inner.draft_sync.flush_now();
            inner.set_insert_offset.set(Some(offset));
            if !self.pending_caret.is_disposed() {
                self.pending_caret.set(Some(offset));
            }
        }
    }

    fn cancel_if_target_mismatched(self, next_target: Option<&DraftSyncTarget>) {
        let Some(inner) = self.internals() else {
            return;
        };
        let mismatched = inner
            .session
            .try_with_value(|slot| {
                slot.as_ref()
                    .is_some_and(|active| Some(&active.target) != next_target)
            })
            .unwrap_or(false);
        if mismatched {
            self.cancel();
        }
    }

    pub fn cancel(self) {
        clear_resume_intent();
        if let Some(inner) = self.internals() {
            if !inner.paused_insert_offset.is_disposed() {
                inner.paused_insert_offset.set_value(None);
            }
            if let Some(cell) = inner.machine.try_with_value(Rc::clone) {
                let _next = cell.borrow_mut().on_cancel();
            }
        }
        self.end_session(true);
    }

    fn cleanup_on_unmount(self) {
        let Some(inner) = self.internals() else {
            return;
        };
        let ended = inner.session.try_update_value(Option::take).flatten();
        if let Some(active) = ended {
            let send_cancel = self
                .phase
                .try_get_untracked()
                .is_some_and(DictatePhase::is_recording);
            active.close(send_cancel);
        }
    }

    fn try_resume_from_session_storage(self, target: &DraftSyncTarget) {
        let Some(inner) = self.internals() else {
            return;
        };
        let stored = load_resume_intent();
        let decision = inner
            .machine
            .try_with_value(|cell| {
                cell.borrow()
                    .evaluate_mount_intent(stored.as_ref(), target, now_epoch_millis())
            })
            .unwrap_or(MountResumeDecision::Noop);
        match decision {
            MountResumeDecision::Noop => {}
            MountResumeDecision::ClearExpired => clear_resume_intent(),
            MountResumeDecision::AttemptAutoResume => {
                clear_resume_intent();
                self.start_internal(None, true);
            }
        }
    }

    fn handle_server_reconnected(self) {
        let Some(inner) = self.internals() else {
            return;
        };
        let target = inner.draft_target.try_get_untracked().flatten();
        let decision = inner
            .machine
            .try_with_value(|cell| {
                cell.borrow_mut()
                    .on_server_reconnected(target.as_ref(), now_epoch_millis())
            })
            .unwrap_or(ReconnectDecision::Noop);
        match decision {
            ReconnectDecision::Noop => {
                if let Some(cell) = inner.machine.try_with_value(Rc::clone) {
                    self.set_phase_if_alive(cell.borrow().phase());
                }
            }
            ReconnectDecision::AutoResume => {
                clear_resume_intent();
                let anchor = inner.paused_insert_offset.try_get_value().flatten();
                if !inner.paused_insert_offset.is_disposed() {
                    inner.paused_insert_offset.set_value(None);
                }
                self.start_internal(anchor, true);
            }
        }
    }

    fn pause_for_restart(self, close_socket: bool) {
        let Some(inner) = self.internals() else {
            return;
        };
        let target = inner.draft_target.try_get_untracked().flatten();
        let intent = inner
            .machine
            .try_with_value(|cell| {
                cell.borrow_mut()
                    .on_paused_for_restart(target.as_ref(), now_epoch_millis())
            })
            .flatten();
        if let Some(stored) = intent.as_ref() {
            save_resume_intent(stored);
        }
        let current_offset = self.insert_offset.try_get_untracked().flatten();
        if current_offset.is_some() && !inner.paused_insert_offset.is_disposed() {
            inner.paused_insert_offset.set_value(current_offset);
        }
        if close_socket {
            let ended = inner.session.try_update_value(Option::take).flatten();
            if let Some(active) = ended {
                active.close(false);
            }
        } else {
            let _paused = inner.session.try_update_value(|slot| {
                if let Some(active) = slot.as_mut() {
                    active.capture.release();
                    drop(active.timer.take());
                }
            });
        }
        if self.phase.try_get_untracked().is_some() {
            inner.set_elapsed_secs.set(0);
            inner.set_insert_offset.set(None);
            inner.set_phase.set(DictatePhase::PausedForRestart);
        }
    }

    fn enter_resume_prompt(self) {
        let Some(inner) = self.internals() else {
            return;
        };
        let ended = inner.session.try_update_value(Option::take).flatten();
        if let Some(active) = ended {
            active.close(false);
        }
        if let Some(cell) = inner.machine.try_with_value(Rc::clone) {
            let next = cell.borrow_mut().on_auto_resume_blocked();
            self.set_phase_if_alive(next);
        }
        if self.phase.try_get_untracked().is_some() {
            inner.set_elapsed_secs.set(0);
            inner.set_insert_offset.set(None);
        }
    }

    fn start_internal(self, anchor_utf16: Option<usize>, auto_resume: bool) {
        let Some(inner) = self.internals() else {
            return;
        };
        let Some(target) = inner.draft_target.try_get_untracked().flatten() else {
            return;
        };
        self.end_session(true);
        let (pending, capture) = match begin_capture() {
            Ok(started) => started,
            Err(error) => {
                if auto_resume {
                    self.enter_resume_prompt();
                } else {
                    inner.show_toast.run((error.to_string(), true));
                }
                return;
            }
        };
        let Some(id) = inner.next_id.try_update_value(|seq| {
            *seq = seq.wrapping_add(1);
            *seq
        }) else {
            capture.release();
            return;
        };
        if self.phase.try_get_untracked().is_none() {
            capture.release();
            return;
        }
        let max_offset = inner
            .draft_text
            .try_with_untracked(|text| text.encode_utf16().count())
            .unwrap_or(0);
        let initial_offset = anchor_utf16.map(|offset| offset.min(max_offset));
        if let Some(cell) = inner.machine.try_with_value(Rc::clone) {
            let _next = cell.borrow_mut().begin_preparing();
        }
        inner.set_elapsed_secs.set(0);
        inner
            .set_insert_offset
            .set(Some(initial_offset.unwrap_or(max_offset)));
        inner.set_phase.set(DictatePhase::Preparing);
        if let Some(offset) = initial_offset
            && !self.pending_caret.is_disposed()
        {
            self.pending_caret.set(Some(offset));
        }
        inner.session.set_value(Some(ActiveDictation {
            id,
            target: target.clone(),
            socket: None,
            socket_opened: false,
            capture,
            timer: None,
            current_offset: initial_offset,
        }));
        spawn_local(async move {
            let capture_fut = async {
                if auto_resume {
                    pending
                        .finish_auto_resume(move |frame| self.accept_capture_frame(id, &frame))
                        .await
                } else {
                    pending
                        .finish(move |frame| self.accept_capture_frame(id, &frame))
                        .await
                }
            };
            let (started, flush_result) =
                join(capture_fut, inner.draft_sync.flush_and_wait()).await;
            self.finish_start(id, &target, started, flush_result, auto_resume);
        });
    }

    fn finish_start(
        self,
        id: u64,
        target: &DraftSyncTarget,
        started: Result<(), CaptureError>,
        flush_result: Result<Option<i64>, ClientApiError>,
        auto_resume: bool,
    ) {
        if !self.is_current(id) {
            return;
        }
        let Some(inner) = self.internals() else {
            return;
        };
        if inner.draft_target.try_get_untracked().flatten().as_ref() != Some(target) {
            self.end_session(false);
            return;
        }
        let base_revision = match flush_result {
            Ok(rev) => Some(rev.unwrap_or(0)),
            Err(err) => {
                self.end_session(false);
                inner
                    .show_toast
                    .run((format!("Couldn't save draft before dictation: {err}"), true));
                return;
            }
        };
        match started {
            Ok(()) => {
                let current_offset = inner
                    .session
                    .try_with_value(|slot| {
                        slot.as_ref()
                            .filter(|item| item.id == id)
                            .and_then(|item| item.current_offset)
                    })
                    .flatten();
                let Some(ws_path) = build_dictate_ws_path(target, current_offset, base_revision)
                else {
                    self.end_session(false);
                    inner
                        .show_toast
                        .run((String::from("Unable to reach speech service"), true));
                    return;
                };
                match DictateSocket::connect(self, id, &ws_path) {
                    Ok(socket) => {
                        let stored = inner.session.try_update_value(|slot| {
                            if let Some(active) = slot.as_mut().filter(|item| item.id == id) {
                                active.socket = Some(socket);
                                true
                            } else {
                                false
                            }
                        });
                        if stored != Some(true) {
                            self.end_session(false);
                        }
                    }
                    Err(message) => {
                        self.end_session(false);
                        inner.show_toast.run((String::from(message), true));
                    }
                }
            }
            Err(CaptureError::AutoplayBlocked) if auto_resume => {
                self.enter_resume_prompt();
            }
            Err(error) => {
                self.end_session(false);
                inner.show_toast.run((error.to_string(), true));
            }
        }
    }

    fn stop(self) {
        if self.phase.try_get_untracked() != Some(DictatePhase::Listening) {
            self.cancel();
            return;
        }
        let Some(inner) = self.internals() else {
            return;
        };
        let stopped = inner.session.try_update_value(|slot| {
            if let Some(active) = slot {
                active.capture.release();
                drop(active.timer.take());
                if let Some(socket) = active.socket.as_ref() {
                    socket.send(&VoiceClientMessage::Stop);
                }
            }
        });
        if stopped.is_some() && self.phase.try_get_untracked().is_some() {
            if let Some(cell) = inner.machine.try_with_value(Rc::clone) {
                let next = cell.borrow_mut().on_stop();
                inner.set_phase.set(next);
            } else {
                inner.set_phase.set(DictatePhase::Finishing);
            }
        }
    }

    fn end_session(self, send_cancel: bool) {
        let Some(inner) = self.internals() else {
            return;
        };
        let ended = inner.session.try_update_value(Option::take).flatten();
        if let Some(active) = ended {
            active.close(send_cancel);
        }
        if let Some(cell) = inner.machine.try_with_value(Rc::clone) {
            let current = cell.borrow().phase();
            if current.is_recording() {
                let _next = cell.borrow_mut().on_cancel();
            }
        }
        if self.phase.try_get_untracked().is_some() {
            inner.set_elapsed_secs.set(0);
            inner.set_insert_offset.set(None);
            inner.set_phase.set(DictatePhase::Idle);
        }
        if send_cancel && !self.pending_caret.is_disposed() {
            self.pending_caret.update_untracked(|slot| *slot = None);
        }
    }

    fn set_phase_if_alive(self, next: DictatePhase) {
        if let Some(inner) = self.internals()
            && self.phase.try_get_untracked().is_some()
        {
            inner.set_phase.set(next);
        }
    }

    fn is_current(self, id: u64) -> bool {
        self.internals()
            .and_then(|inner| {
                inner
                    .session
                    .try_with_value(|slot| slot.as_ref().is_some_and(|item| item.id == id))
            })
            .unwrap_or(false)
    }

    fn accept_capture_frame(self, id: u64, frame: &CaptureFrame) {
        if !self.is_current(id) || self.phase.try_get_untracked() != Some(DictatePhase::Listening) {
            return;
        }
        let Some(inner) = self.internals() else {
            return;
        };
        let sent = inner.session.try_with_value(|slot| {
            if let Some(socket) = slot.as_ref().and_then(|item| item.socket.as_ref()) {
                socket.send_pcm(&frame.pcm);
            }
        });
        if sent.is_none() {
            self.end_session(false);
        }
    }

    fn handle_socket_open(self, id: u64) {
        let Some(inner) = self.internals() else {
            return;
        };
        let updated = inner.session.try_update_value(|slot| {
            if let Some(active) = slot.as_mut().filter(|item| item.id == id) {
                active.socket_opened = true;
                if let Some(socket) = active.socket.as_ref() {
                    socket.send(&VoiceClientMessage::Start {
                        sample_rate: WORKLET_OUTPUT_SAMPLE_RATE,
                        insert_offset: active.current_offset,
                    });
                }
            }
        });
        if updated.is_none() {
            self.end_session(false);
        }
    }

    fn handle_server_message(self, id: u64, message: VoiceServerMessage) {
        if !self.is_current(id) {
            return;
        }
        let Some(inner) = self.internals() else {
            return;
        };
        match message {
            VoiceServerMessage::Downloading { .. } => inner.voice_model.record(false),
            VoiceServerMessage::Loading => inner.voice_model.record(true),
            VoiceServerMessage::Listening => {
                inner.voice_model.record(true);
                if self.phase.try_get_untracked() == Some(DictatePhase::Preparing) {
                    if let Some(cell) = inner.machine.try_with_value(Rc::clone) {
                        let next = cell.borrow_mut().on_listening();
                        inner.set_phase.set(next);
                    } else {
                        inner.set_phase.set(DictatePhase::Listening);
                    }
                    self.start_timer(id);
                }
            }
            VoiceServerMessage::DraftUpdated {
                body,
                revision,
                caret_utf16,
            } => {
                self.apply_server_draft_update(id, body, revision, caret_utf16);
            }
            VoiceServerMessage::PausedForRestart => {
                if self
                    .phase
                    .try_get_untracked()
                    .is_some_and(DictatePhase::should_pause_for_restart)
                {
                    self.pause_for_restart(true);
                } else {
                    self.end_session(false);
                }
            }
            VoiceServerMessage::Done => {
                let next = inner
                    .machine
                    .try_with_value(|cell| cell.borrow_mut().on_done())
                    .unwrap_or(DictatePhase::Idle);
                if next == DictatePhase::PausedForRestart {
                    let ended = inner.session.try_update_value(Option::take).flatten();
                    if let Some(active) = ended {
                        active.close(false);
                    }
                } else {
                    self.end_session(false);
                }
            }
            VoiceServerMessage::Error { code, message } => {
                let target = inner.draft_target.try_get_untracked().flatten();
                let outcome = inner
                    .machine
                    .try_with_value(|cell| {
                        cell.borrow_mut().on_server_error(
                            code,
                            message.clone(),
                            target.as_ref(),
                            now_epoch_millis(),
                        )
                    })
                    .unwrap_or(ServerErrorOutcome::ErrorToast(message));
                match outcome {
                    ServerErrorOutcome::PausedForRestart(_) => {
                        self.pause_for_restart(true);
                    }
                    ServerErrorOutcome::EndedQuietly => {
                        self.end_session(false);
                    }
                    ServerErrorOutcome::ErrorToast(text) => {
                        inner.voice_model.refresh();
                        self.end_session(false);
                        inner.show_toast.run((text, true));
                    }
                }
            }
            VoiceServerMessage::Transcript { .. } | VoiceServerMessage::Unknown => {}
        }
    }

    fn apply_server_draft_update(self, id: u64, body: String, revision: i64, caret_utf16: usize) {
        let Some(inner) = self.internals() else {
            return;
        };
        if inner.draft_text.is_disposed() {
            return;
        }
        let session_target = inner
            .session
            .try_with_value(|slot| {
                slot.as_ref()
                    .filter(|item| item.id == id)
                    .map(|item| item.target.clone())
            })
            .flatten();
        let current_target = inner.draft_target.try_get_untracked().flatten();
        if session_target.is_none() || session_target != current_target {
            self.end_session(false);
            return;
        }
        let Some(outcome) = inner.draft_sync.apply_server_dictation_body(body, revision) else {
            return;
        };
        if inner.draft_text.get_untracked() != outcome.body {
            inner.draft_text.set(outcome.body);
        }
        let stored = inner.session.try_update_value(|slot| {
            if let Some(active) = slot.as_mut().filter(|item| item.id == id) {
                if !outcome.has_unsent_local {
                    active.current_offset = Some(caret_utf16);
                }
                true
            } else {
                false
            }
        });
        if self.phase.try_get_untracked() == Some(DictatePhase::PausedForRestart)
            && !inner.paused_insert_offset.is_disposed()
        {
            inner.paused_insert_offset.set_value(Some(caret_utf16));
        }
        if stored == Some(true)
            && !outcome.has_unsent_local
            && self.phase.try_get_untracked().is_some()
        {
            if self.phase.try_get_untracked() != Some(DictatePhase::PausedForRestart) {
                inner.set_insert_offset.set(Some(caret_utf16));
            }
            if !self.pending_caret.is_disposed() {
                self.pending_caret.set(Some(caret_utf16));
            }
        }
    }

    fn handle_socket_close(self, id: u64, close_code: u16) {
        let Some(inner) = self.internals() else {
            return;
        };
        let Some(opened) = inner
            .session
            .try_with_value(|slot| {
                slot.as_ref()
                    .filter(|item| item.id == id)
                    .map(|item| item.socket_opened)
            })
            .flatten()
        else {
            return;
        };
        let target = inner.draft_target.try_get_untracked().flatten();
        let outcome = inner
            .machine
            .try_with_value(|cell| {
                cell.borrow_mut().on_socket_closed(
                    opened,
                    close_code,
                    target.as_ref(),
                    now_epoch_millis(),
                )
            })
            .unwrap_or(SocketCloseOutcome::EndedQuietly);
        match outcome {
            SocketCloseOutcome::StayPaused => {
                let ended = inner.session.try_update_value(Option::take).flatten();
                if let Some(active) = ended {
                    active.close(false);
                }
            }
            SocketCloseOutcome::PausedForRestart(intent) => {
                if let Some(stored) = intent.as_ref() {
                    save_resume_intent(stored);
                }
                self.pause_for_restart(true);
            }
            SocketCloseOutcome::EndedQuietly => {
                self.end_session(false);
            }
            SocketCloseOutcome::ErrorToast(reason) => {
                self.end_session(false);
                inner.show_toast.run((String::from(reason), true));
            }
        }
    }

    fn start_timer(self, id: u64) {
        let Some(inner) = self.internals() else {
            return;
        };
        let Some(window) = web_sys::window() else {
            return;
        };
        let phase = self.phase;
        let set_elapsed = inner.set_elapsed_secs;
        let tick = Closure::<dyn FnMut()>::new(move || {
            if phase.try_get_untracked().is_some() {
                set_elapsed.update(|secs| *secs = secs.saturating_add(1));
            }
        });
        match window.set_interval_with_callback_and_timeout_and_arguments_0(
            tick.as_ref().unchecked_ref(),
            1_000,
        ) {
            Ok(handle) => {
                let guard = IntervalGuard {
                    window,
                    handle,
                    callback: Some(tick),
                };
                let attached = inner.session.try_update_value(|slot| {
                    if let Some(active) = slot.as_mut().filter(|item| item.id == id) {
                        active.timer = Some(guard);
                    }
                });
                if attached.is_none() {
                    self.end_session(false);
                }
            }
            Err(cause) => warn_browser_failure("dictation timer", &cause),
        }
    }
}

fn now_epoch_millis() -> u64 {
    let raw = js_sys::Date::now();
    if raw.is_finite() && raw >= 0.0 {
        float_to_u64(raw)
    } else {
        0
    }
}

fn session_storage() -> Option<web_sys::Storage> {
    web_sys::window().and_then(|window| window.session_storage().ok().flatten())
}

fn save_resume_intent(intent: &DictationResumeIntent) {
    let Some(storage) = session_storage() else {
        return;
    };
    match serde_json::to_string(intent) {
        Ok(encoded) => {
            if let Err(err) = storage.set_item(DICTATION_RESUME_INTENT_KEY, &encoded) {
                warn_browser_failure("dictation resume intent save", &err);
            }
        }
        Err(err) => {
            warn_browser_failure("dictation resume intent encode", &err.to_string().into());
        }
    }
}

fn load_resume_intent() -> Option<DictationResumeIntent> {
    let storage = session_storage()?;
    let raw = storage
        .get_item(DICTATION_RESUME_INTENT_KEY)
        .ok()
        .flatten()?;
    if let Ok(intent) = serde_json::from_str::<DictationResumeIntent>(&raw) {
        Some(intent)
    } else {
        clear_resume_intent();
        None
    }
}

fn clear_resume_intent() {
    if let Some(storage) = session_storage()
        && let Err(err) = storage.remove_item(DICTATION_RESUME_INTENT_KEY)
    {
        warn_browser_failure("dictation resume intent clear", &err);
    }
}

struct IntervalGuard {
    window: web_sys::Window,
    handle: i32,
    callback: Option<Closure<dyn FnMut()>>,
}

impl Drop for IntervalGuard {
    fn drop(&mut self) {
        self.window.clear_interval_with_handle(self.handle);
        drop(self.callback.take());
    }
}

struct ActiveDictation {
    id: u64,
    target: DraftSyncTarget,
    socket: Option<DictateSocket>,
    socket_opened: bool,
    capture: CaptureGuard,
    timer: Option<IntervalGuard>,
    current_offset: Option<usize>,
}

impl ActiveDictation {
    fn close(self, send_cancel: bool) {
        drop(self.timer);
        self.capture.release();
        if let Some(socket) = self.socket {
            if send_cancel {
                socket.send(&VoiceClientMessage::Cancel);
            }
            drop(socket);
        }
    }
}

struct DictateSocket {
    socket: WebSocket,
    on_open: Option<Closure<dyn FnMut()>>,
    on_message: Option<Closure<dyn FnMut(MessageEvent)>>,
    on_close: Option<Closure<dyn FnMut(CloseEvent)>>,
}

impl DictateSocket {
    fn connect(controller: ManagerDictation, id: u64, ws_path: &str) -> Result<Self, &'static str> {
        let window = web_sys::window().ok_or("Unable to reach speech service")?;
        let url = same_origin_websocket_url(&window, ws_path).map_err(|error| {
            warn_browser_failure("dictation WebSocket address", &error.to_string().into());
            "Unable to reach speech service"
        })?;
        let socket = WebSocket::new(&url).map_err(|cause| {
            warn_browser_failure("dictation WebSocket", &cause);
            "Unable to reach speech service"
        })?;
        socket.set_binary_type(BinaryType::Arraybuffer);

        let on_open = Closure::<dyn FnMut()>::new(move || controller.handle_socket_open(id));
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
            if let Some(text) = event.data().as_string() {
                match serde_json::from_str::<VoiceServerMessage>(&text) {
                    Ok(message) => controller.handle_server_message(id, message),
                    Err(error) => {
                        warn_browser_failure(
                            "dictation message decoding",
                            &error.to_string().into(),
                        );
                    }
                }
            }
        });
        let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |event: CloseEvent| {
            controller.handle_socket_close(id, event.code());
        });
        socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));

        Ok(Self {
            socket,
            on_open: Some(on_open),
            on_message: Some(on_message),
            on_close: Some(on_close),
        })
    }

    fn is_open(&self) -> bool {
        self.socket.ready_state() == WebSocket::OPEN
    }

    fn send(&self, message: &VoiceClientMessage) {
        if !self.is_open() {
            return;
        }
        match serde_json::to_string(message) {
            Ok(encoded) => {
                if let Err(cause) = self.socket.send_with_str(&encoded) {
                    warn_browser_failure("dictation WebSocket send", &cause);
                }
            }
            Err(error) => {
                warn_browser_failure("dictation message encoding", &error.to_string().into());
            }
        }
    }

    fn send_pcm(&self, pcm: &ArrayBuffer) {
        if !self.is_open() {
            return;
        }
        if let Err(cause) = self.socket.send_with_array_buffer(pcm) {
            warn_browser_failure("dictation WebSocket audio send", &cause);
        }
    }
}

impl Drop for DictateSocket {
    fn drop(&mut self) {
        self.socket.set_onopen(None);
        self.socket.set_onmessage(None);
        self.socket.set_onclose(None);
        drop(self.on_open.take());
        drop(self.on_message.take());
        drop(self.on_close.take());
        if let Err(cause) = self.socket.close() {
            warn_browser_failure("dictation WebSocket close", &cause);
        }
    }
}

pub fn format_elapsed(secs: u32) -> String {
    format!("{}:{:02}", secs / 60, secs % 60)
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{DraftScopeKindWire, VoiceErrorCode};

    use super::{
        DICTATION_RESUME_TTL_MS, DictatePhase, DictationResumeIntent, DictationStateMachine,
        MountResumeDecision, ReconnectDecision, ServerErrorOutcome, SocketCloseOutcome,
        WS_CLOSE_SERVICE_RESTART, build_dictate_ws_path,
    };
    use crate::draft_sync::DraftSyncTarget;
    use crate::draft_sync::machine::DraftSyncMachine;

    fn sample_target() -> DraftSyncTarget {
        DraftSyncTarget::new("proj-1", DraftScopeKindWire::ManagerChat, "42")
    }

    #[test]
    fn listening_pauses_for_restart_and_auto_resumes_on_reconnect_without_error_toast() {
        let target = sample_target();
        let mut machine = DictationStateMachine::new();
        assert_eq!(machine.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(machine.on_listening(), DictatePhase::Listening);

        let intent = machine.on_paused_for_restart(Some(&target), 10_000);
        assert!(intent.is_some());
        assert_eq!(machine.phase(), DictatePhase::PausedForRestart);
        assert_eq!(
            machine.on_socket_closed(true, WS_CLOSE_SERVICE_RESTART, Some(&target), 10_050),
            SocketCloseOutcome::StayPaused
        );
        assert_eq!(machine.phase(), DictatePhase::PausedForRestart);

        assert_eq!(
            machine.on_server_reconnected(Some(&target), 15_000),
            ReconnectDecision::AutoResume
        );
        assert_eq!(machine.resume_intent(), None);
        assert_eq!(machine.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(machine.on_listening(), DictatePhase::Listening);
    }

    #[test]
    fn finishing_phase_never_pauses_or_resumes_on_restart() {
        let target = sample_target();
        let mut machine = DictationStateMachine::new();
        assert_eq!(machine.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(machine.on_listening(), DictatePhase::Listening);
        assert_eq!(machine.on_stop(), DictatePhase::Finishing);

        assert_eq!(machine.on_paused_for_restart(Some(&target), 10_000), None);
        assert_eq!(machine.phase(), DictatePhase::Finishing);
        assert_eq!(
            machine.on_socket_closed(true, WS_CLOSE_SERVICE_RESTART, Some(&target), 10_050),
            SocketCloseOutcome::EndedQuietly
        );
        assert_eq!(machine.phase(), DictatePhase::Idle);

        assert_eq!(machine.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(machine.on_listening(), DictatePhase::Listening);
        assert_eq!(machine.on_stop(), DictatePhase::Finishing);
        assert_eq!(
            machine.on_server_error(
                VoiceErrorCode::ServerRestarting,
                String::from("restarting"),
                Some(&target),
                11_000,
            ),
            ServerErrorOutcome::EndedQuietly
        );
        assert_eq!(machine.phase(), DictatePhase::Idle);
    }

    #[test]
    fn on_server_reconnected_rejects_expired_intent_past_sixty_second_ttl() {
        let target = sample_target();
        let mut machine = DictationStateMachine::new();
        assert_eq!(machine.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(machine.on_listening(), DictatePhase::Listening);
        assert!(
            machine
                .on_paused_for_restart(Some(&target), 10_000)
                .is_some()
        );

        assert_eq!(
            machine.on_server_reconnected(Some(&target), 10_000 + DICTATION_RESUME_TTL_MS + 1),
            ReconnectDecision::Noop
        );
        assert_eq!(machine.phase(), DictatePhase::Idle);
        assert_eq!(machine.resume_intent(), None);
    }

    #[test]
    fn paused_for_restart_hard_reload_transitions_to_resume_prompt_when_autoplay_blocks() {
        let target = sample_target();
        let mut before_reload = DictationStateMachine::new();
        assert_eq!(before_reload.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(before_reload.on_listening(), DictatePhase::Listening);
        let persisted_intent = before_reload.on_paused_for_restart(Some(&target), 50_000);
        assert!(persisted_intent.is_some());

        let mut after_reload = DictationStateMachine::new();
        assert_eq!(
            after_reload.evaluate_mount_intent(persisted_intent.as_ref(), &target, 55_000),
            MountResumeDecision::AttemptAutoResume
        );
        assert_eq!(after_reload.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(
            after_reload.on_auto_resume_blocked(),
            DictatePhase::ResumePrompt
        );
        assert!(after_reload.phase().is_paused_or_prompt());
        assert!(!after_reload.phase().is_recording());

        assert_eq!(after_reload.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(after_reload.on_listening(), DictatePhase::Listening);

        assert_eq!(
            after_reload.on_auto_resume_blocked(),
            DictatePhase::ResumePrompt
        );
        assert_eq!(after_reload.on_dismiss_resume_prompt(), DictatePhase::Idle);
    }

    #[test]
    fn resume_intent_ttl_expires_after_sixty_seconds_and_checks_target() {
        let target = sample_target();
        let other_target = DraftSyncTarget::new("proj-1", DraftScopeKindWire::CodingChat, "42");
        let intent = DictationResumeIntent::new(&target, 1_000);

        assert!(intent.is_fresh(1_000));
        assert!(intent.is_fresh(1_000 + DICTATION_RESUME_TTL_MS));
        assert!(!intent.is_fresh(1_000 + DICTATION_RESUME_TTL_MS + 1));
        assert!(intent.matches_target(&target));
        assert!(!intent.matches_target(&other_target));

        let fresh_machine = DictationStateMachine::new();
        assert_eq!(
            fresh_machine.evaluate_mount_intent(
                Some(&intent),
                &target,
                1_000 + DICTATION_RESUME_TTL_MS + 1
            ),
            MountResumeDecision::ClearExpired
        );
        assert_eq!(
            fresh_machine.evaluate_mount_intent(Some(&intent), &other_target, 5_000),
            MountResumeDecision::Noop
        );
    }

    #[test]
    fn unexpected_drop_toasts_while_restart_close_and_restart_error_pause_cleanly() {
        let target = sample_target();
        let mut drop_machine = DictationStateMachine::new();
        assert_eq!(drop_machine.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(drop_machine.on_listening(), DictatePhase::Listening);
        assert_eq!(
            drop_machine.on_socket_closed(true, 1006, Some(&target), 2_000),
            SocketCloseOutcome::ErrorToast("Speech connection dropped")
        );
        assert_eq!(drop_machine.phase(), DictatePhase::Idle);

        let mut close_1012 = DictationStateMachine::new();
        assert_eq!(close_1012.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(close_1012.on_listening(), DictatePhase::Listening);
        assert!(matches!(
            close_1012.on_socket_closed(true, WS_CLOSE_SERVICE_RESTART, Some(&target), 3_000),
            SocketCloseOutcome::PausedForRestart(Some(_))
        ));
        assert_eq!(close_1012.phase(), DictatePhase::PausedForRestart);

        let mut err_restart = DictationStateMachine::new();
        assert_eq!(err_restart.begin_preparing(), DictatePhase::Preparing);
        assert_eq!(err_restart.on_listening(), DictatePhase::Listening);
        assert!(matches!(
            err_restart.on_server_error(
                VoiceErrorCode::ServerRestarting,
                String::from("restarting"),
                Some(&target),
                4_000,
            ),
            ServerErrorOutcome::PausedForRestart(Some(_))
        ));
        assert_eq!(err_restart.phase(), DictatePhase::PausedForRestart);
    }

    #[test]
    fn server_draft_updated_syncs_cleanly_with_zero_unsynced_residue_and_encodes_ws_path() {
        let target = DraftSyncTarget::new("proj 1", DraftScopeKindWire::CodingChat, "task:new");
        let path = build_dictate_ws_path(&target, Some(7), Some(3));
        assert_eq!(
            path.as_deref(),
            Some(
                "/ws/manager/dictate?project_id=proj%201&scope_kind=coding_chat&target_id=task%3Anew&insert_offset=7&base_revision=3"
            )
        );
        let scratch_target = DraftSyncTarget::for_scratch_chat(Some(9));
        assert_eq!(
            build_dictate_ws_path(&scratch_target, None, Some(1)).as_deref(),
            Some("/ws/manager/dictate?scope_kind=scratch_chat&target_id=9&base_revision=1")
        );

        let mut sync = DraftSyncMachine::new();
        let outcome = sync.apply_server_dictation_body(String::from("Server dictated text"), 4);
        assert!(outcome.is_some());
        assert_eq!(sync.local().body, "Server dictated text");
        assert_eq!(sync.synced().body, "Server dictated text");
        assert_eq!(sync.synced_revision(), Some(4));
        assert!(!sync.has_unsynced_changes());
        assert!(!crate::draft_sync::should_render_body_mirror(
            false,
            &sync.synced().body,
            &sync.local().body
        ));
    }
}
