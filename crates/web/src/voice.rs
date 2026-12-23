// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

use beamshift_contracts::{VoiceClientMessage, VoiceErrorCode, VoiceServerMessage};
use js_sys::ArrayBuffer;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{BinaryType, CloseEvent, MessageEvent, WebSocket};

use crate::socket::same_origin_websocket_url;
use crate::voice_capture::{
    CaptureError, CaptureFrame, CaptureGuard, begin_capture, warn_browser_failure,
};
use crate::voice_model_status::VoiceModelStatus;

// Matches TARGET_RATE in the voice-capture worklet served at /assets/voice-worklet.js.
pub(crate) const WORKLET_OUTPUT_SAMPLE_RATE: u32 = 16_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoicePhase {
    Idle,
    Starting,
    Downloading { bytes_done: u64, bytes_total: u64 },
    Loading,
    Listening,
    Finishing,
    Error(VoiceFailure),
}

impl VoicePhase {
    const fn is_preparing(&self) -> bool {
        matches!(
            self,
            Self::Starting | Self::Downloading { .. } | Self::Loading
        )
    }

    const fn is_active(&self) -> bool {
        !matches!(self, Self::Idle | Self::Error(_))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VoiceTrigger {
    Tap,
    Hold,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VoiceFailure {
    Capture(CaptureError),
    ConnectFailed,
    ConnectionLost,
    Server {
        code: VoiceErrorCode,
        message: String,
    },
}

impl VoiceFailure {
    pub const fn is_retryable(&self) -> bool {
        !matches!(
            self,
            Self::Capture(CaptureError::InsecureContext | CaptureError::Unsupported)
                | Self::Server {
                    code: VoiceErrorCode::TerminalClosed | VoiceErrorCode::UnsupportedSampleRate,
                    ..
                }
        )
    }
}

impl fmt::Display for VoiceFailure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Capture(error) => error.fmt(formatter),
            Self::ConnectFailed => formatter.write_str("Unable to reach speech service"),
            Self::ConnectionLost => formatter.write_str("Speech connection dropped"),
            Self::Server { message, .. } => formatter.write_str(message),
        }
    }
}

#[derive(Clone, Copy)]
pub struct VoiceController {
    pub phase: ReadSignal<VoicePhase>,
    pub trigger: ReadSignal<VoiceTrigger>,
    pub level: ReadSignal<f32>,
    pub model: VoiceModelStatus,
    set_phase: WriteSignal<VoicePhase>,
    set_trigger: WriteSignal<VoiceTrigger>,
    set_level: WriteSignal<f32>,
    session: StoredValue<Option<DictationSession>, LocalStorage>,
    last_session_id: StoredValue<u64>,
}

impl VoiceController {
    pub fn new(
        in_terminal: Memo<bool>,
        active_tab_id: Memo<Option<String>>,
        voice_rev: ReadSignal<u64>,
    ) -> Self {
        let (phase, set_phase) = signal(VoicePhase::Idle);
        let (trigger, set_trigger) = signal(VoiceTrigger::Tap);
        let (level, set_level) = signal(0.0_f32);
        let controller = Self {
            phase,
            trigger,
            level,
            model: VoiceModelStatus::new(voice_rev),
            set_phase,
            set_trigger,
            set_level,
            session: StoredValue::new_local(None),
            last_session_id: StoredValue::new(0),
        };
        let cancel_on_target_change =
            Effect::new(move |previous: Option<(bool, Option<String>)>| {
                let target = (in_terminal.get(), active_tab_id.get());
                if previous.is_some_and(|before| before != target) {
                    controller.cancel();
                }
                target
            });
        on_cleanup(move || {
            cancel_on_target_change.stop();
            controller.cancel();
        });
        controller
    }

    pub fn toggle_tap(self, tab_id: &str) {
        match self.phase.get_untracked() {
            VoicePhase::Idle | VoicePhase::Error(_) => self.start(tab_id, VoiceTrigger::Tap),
            VoicePhase::Listening => self.stop(),
            VoicePhase::Starting
            | VoicePhase::Downloading { .. }
            | VoicePhase::Loading
            | VoicePhase::Finishing => self.cancel(),
        }
    }

    pub fn start_hold(self, tab_id: &str) {
        if !self.phase.with_untracked(VoicePhase::is_active) {
            self.start(tab_id, VoiceTrigger::Hold);
        }
    }

    pub fn end_hold(self) {
        if self.trigger.get_untracked() == VoiceTrigger::Hold
            && self.phase.with_untracked(VoicePhase::is_active)
        {
            self.stop();
        }
    }

    pub fn retry(self, tab_id: &str) {
        if matches!(self.phase.get_untracked(), VoicePhase::Error(_)) {
            self.start(tab_id, VoiceTrigger::Tap);
        }
    }

    pub fn dismiss_error(self) {
        if matches!(self.phase.get_untracked(), VoicePhase::Error(_)) {
            self.set_phase.set(VoicePhase::Idle);
        }
    }

    pub fn cancel(self) {
        self.end_session(Farewell::Cancel, VoicePhase::Idle);
    }

    fn start(self, tab_id: &str, trigger: VoiceTrigger) {
        self.end_session(Farewell::Cancel, VoicePhase::Starting);
        let (pending, capture) = match begin_capture() {
            Ok(started) => started,
            Err(error) => {
                self.set_phase
                    .set(VoicePhase::Error(VoiceFailure::Capture(error)));
                return;
            }
        };
        let id = self.last_session_id.get_value().wrapping_add(1);
        self.last_session_id.set_value(id);
        let target_tab = tab_id.to_owned();
        self.session.set_value(Some(DictationSession {
            id,
            socket: None,
            socket_opened: false,
            capture,
        }));
        self.set_trigger.set(trigger);
        spawn_local(async move {
            let started = pending
                .finish(move |frame| self.accept_capture_frame(id, &frame))
                .await;
            if !self.is_current(id) {
                return;
            }
            match started {
                Ok(()) => match VoiceSocket::connect(&target_tab, self, id) {
                    Ok(socket) => {
                        self.session.update_value(|slot| {
                            if let Some(session) = slot.as_mut().filter(|s| s.id == id) {
                                session.socket = Some(socket);
                            }
                        });
                    }
                    Err(failure) => {
                        self.end_session(Farewell::None, VoicePhase::Error(failure));
                    }
                },
                Err(error) => {
                    self.end_session(
                        Farewell::None,
                        VoicePhase::Error(VoiceFailure::Capture(error)),
                    );
                }
            }
        });
    }

    pub fn stop(self) {
        match self.phase.get_untracked() {
            VoicePhase::Listening => {
                self.session.update_value(|slot| {
                    if let Some(session) = slot {
                        session.capture.release();
                        if let Some(socket) = session.socket.as_ref() {
                            socket.send(&VoiceClientMessage::Stop);
                        }
                    }
                });
                self.set_level.set(0.0);
                self.set_phase.set(VoicePhase::Finishing);
            }
            VoicePhase::Starting | VoicePhase::Downloading { .. } | VoicePhase::Loading => {
                self.cancel();
            }
            VoicePhase::Idle | VoicePhase::Finishing | VoicePhase::Error(_) => {}
        }
    }

    fn end_session(self, farewell: Farewell, next: VoicePhase) {
        let ended = self.session.try_update_value(Option::take).flatten();
        if let Some(session) = ended {
            session.close(farewell);
        }
        self.set_level.set(0.0);
        if self.phase.with_untracked(|current| *current != next) {
            self.set_phase.set(next);
        }
    }

    fn is_current(self, id: u64) -> bool {
        self.session
            .try_with_value(|slot| slot.as_ref().is_some_and(|session| session.id == id))
            .unwrap_or(false)
    }

    fn accept_capture_frame(self, id: u64, frame: &CaptureFrame) {
        if !self.is_current(id) {
            return;
        }
        self.set_level.set(frame.meter);
        if self
            .phase
            .with_untracked(|phase| *phase == VoicePhase::Listening)
        {
            self.session.with_value(|slot| {
                if let Some(socket) = slot.as_ref().and_then(|session| session.socket.as_ref()) {
                    socket.send_pcm(&frame.pcm);
                }
            });
        }
    }

    fn handle_socket_open(self, id: u64) {
        self.session.update_value(|slot| {
            if let Some(session) = slot.as_mut().filter(|session| session.id == id) {
                session.socket_opened = true;
                if let Some(socket) = session.socket.as_ref() {
                    socket.send(&VoiceClientMessage::Start {
                        sample_rate: WORKLET_OUTPUT_SAMPLE_RATE,
                        insert_offset: None,
                    });
                }
            }
        });
    }

    fn handle_server_message(self, id: u64, message: VoiceServerMessage) {
        if !self.is_current(id) {
            return;
        }
        self.record_model_status(&message);
        let preparing = self.phase.with_untracked(VoicePhase::is_preparing);
        match message {
            VoiceServerMessage::Downloading {
                bytes_done,
                bytes_total,
            } if preparing => self.set_phase.set(VoicePhase::Downloading {
                bytes_done,
                bytes_total,
            }),
            VoiceServerMessage::Loading if preparing => self.set_phase.set(VoicePhase::Loading),
            VoiceServerMessage::Listening if preparing => {
                self.set_phase.set(VoicePhase::Listening);
            }
            VoiceServerMessage::Done => self.end_session(Farewell::None, VoicePhase::Idle),
            VoiceServerMessage::Error { code, message } => self.end_session(
                Farewell::None,
                VoicePhase::Error(VoiceFailure::Server { code, message }),
            ),
            VoiceServerMessage::Downloading { .. }
            | VoiceServerMessage::Loading
            | VoiceServerMessage::Listening
            | VoiceServerMessage::Transcript { .. }
            | VoiceServerMessage::DraftUpdated { .. }
            | VoiceServerMessage::PausedForRestart
            | VoiceServerMessage::Unknown => {}
        }
    }

    fn record_model_status(self, message: &VoiceServerMessage) {
        match message {
            VoiceServerMessage::Downloading { .. } => self.model.record(false),
            VoiceServerMessage::Loading | VoiceServerMessage::Listening => self.model.record(true),
            VoiceServerMessage::Error { .. } => self.model.refresh(),
            VoiceServerMessage::Transcript { .. }
            | VoiceServerMessage::DraftUpdated { .. }
            | VoiceServerMessage::PausedForRestart
            | VoiceServerMessage::Done
            | VoiceServerMessage::Unknown => {}
        }
    }

    fn handle_socket_close(self, id: u64) {
        let Some(opened) = self
            .session
            .try_with_value(|slot| {
                slot.as_ref()
                    .filter(|session| session.id == id)
                    .map(|session| session.socket_opened)
            })
            .flatten()
        else {
            return;
        };
        let next = match self.phase.get_untracked() {
            VoicePhase::Finishing | VoicePhase::Idle => VoicePhase::Idle,
            VoicePhase::Error(failure) => VoicePhase::Error(failure),
            VoicePhase::Starting
            | VoicePhase::Downloading { .. }
            | VoicePhase::Loading
            | VoicePhase::Listening => VoicePhase::Error(if opened {
                VoiceFailure::ConnectionLost
            } else {
                VoiceFailure::ConnectFailed
            }),
        };
        self.end_session(Farewell::None, next);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Farewell {
    Cancel,
    None,
}

struct DictationSession {
    id: u64,
    socket: Option<VoiceSocket>,
    socket_opened: bool,
    capture: CaptureGuard,
}

impl DictationSession {
    fn close(self, farewell: Farewell) {
        self.capture.release();
        if let Some(socket) = self.socket {
            if farewell == Farewell::Cancel {
                socket.send(&VoiceClientMessage::Cancel);
            }
            drop(socket);
        }
    }
}

struct VoiceSocket {
    socket: WebSocket,
    _on_open: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_close: Closure<dyn FnMut(CloseEvent)>,
}

impl VoiceSocket {
    fn connect(tab_id: &str, controller: VoiceController, id: u64) -> Result<Self, VoiceFailure> {
        let window = web_sys::window().ok_or(VoiceFailure::ConnectFailed)?;
        let encoded_tab = js_sys::encode_uri_component(tab_id)
            .as_string()
            .ok_or(VoiceFailure::ConnectFailed)?;
        let url = same_origin_websocket_url(&window, &format!("/ws/voice/{encoded_tab}")).map_err(
            |error| {
                warn_browser_failure("voice WebSocket address", &error.to_string().into());
                VoiceFailure::ConnectFailed
            },
        )?;
        let socket = WebSocket::new(&url).map_err(|cause| {
            warn_browser_failure("voice WebSocket", &cause);
            VoiceFailure::ConnectFailed
        })?;
        socket.set_binary_type(BinaryType::Arraybuffer);

        let on_open = Closure::<dyn FnMut()>::new(move || controller.handle_socket_open(id));
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
            if let Some(text) = event.data().as_string() {
                match serde_json::from_str::<VoiceServerMessage>(&text) {
                    Ok(message) => controller.handle_server_message(id, message),
                    Err(error) => {
                        warn_browser_failure("voice message decoding", &error.to_string().into());
                    }
                }
            }
        });
        let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |_event: CloseEvent| {
            controller.handle_socket_close(id);
        });
        socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));

        Ok(Self {
            socket,
            _on_open: on_open,
            _on_message: on_message,
            _on_close: on_close,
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
                    warn_browser_failure("voice WebSocket send", &cause);
                }
            }
            Err(error) => {
                warn_browser_failure("voice message encoding", &error.to_string().into());
            }
        }
    }

    fn send_pcm(&self, pcm: &ArrayBuffer) {
        if !self.is_open() {
            return;
        }
        if let Err(cause) = self.socket.send_with_array_buffer(pcm) {
            warn_browser_failure("voice WebSocket audio send", &cause);
        }
    }
}

impl Drop for VoiceSocket {
    fn drop(&mut self) {
        self.socket.set_onopen(None);
        self.socket.set_onmessage(None);
        self.socket.set_onclose(None);
        if let Err(cause) = self.socket.close() {
            warn_browser_failure("voice WebSocket close", &cause);
        }
    }
}
