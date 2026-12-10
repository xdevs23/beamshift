// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{VoiceClientMessage, VoiceServerMessage};
use js_sys::ArrayBuffer;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use wasm_bindgen::closure::Closure;
use wasm_bindgen_futures::spawn_local;
use web_sys::{BinaryType, CloseEvent, MessageEvent, WebSocket};

use crate::socket::same_origin_websocket_url;
use crate::voice::WORKLET_OUTPUT_SAMPLE_RATE;
use crate::voice_capture::{CaptureFrame, CaptureGuard, begin_capture, warn_browser_failure};
use crate::voice_model_status::VoiceModelStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DictatePhase {
    Idle,
    Preparing,
    Listening,
    Finishing,
}

impl DictatePhase {
    pub const fn is_active(self) -> bool {
        !matches!(self, Self::Idle)
    }
}

#[derive(Clone, Copy)]
pub struct ManagerDictation {
    pub phase: ReadSignal<DictatePhase>,
    pub elapsed_secs: ReadSignal<u32>,
    set_phase: WriteSignal<DictatePhase>,
    set_elapsed_secs: WriteSignal<u32>,
    voice_model: VoiceModelStatus,
    on_transcript: Callback<String>,
    show_toast: Callback<(String, bool)>,
    session: StoredValue<Option<ActiveDictation>, LocalStorage>,
    next_id: StoredValue<u64>,
}

impl ManagerDictation {
    pub fn new(
        voice_model: VoiceModelStatus,
        on_transcript: Callback<String>,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        let (phase, set_phase) = signal(DictatePhase::Idle);
        let (elapsed_secs, set_elapsed_secs) = signal(0_u32);
        let controller = Self {
            phase,
            elapsed_secs,
            set_phase,
            set_elapsed_secs,
            voice_model,
            on_transcript,
            show_toast,
            session: StoredValue::new_local(None),
            next_id: StoredValue::new(0),
        };
        on_cleanup(move || controller.cancel());
        controller
    }

    pub fn toggle(self) {
        let Some(current) = self.phase.try_get_untracked() else {
            return;
        };
        match current {
            DictatePhase::Idle => self.start(),
            DictatePhase::Listening => self.stop(),
            DictatePhase::Preparing | DictatePhase::Finishing => self.cancel(),
        }
    }

    pub fn cancel(self) {
        self.end_session(true);
    }

    fn start(self) {
        self.end_session(true);
        let (pending, capture) = match begin_capture() {
            Ok(started) => started,
            Err(error) => {
                self.show_toast.run((error.to_string(), true));
                return;
            }
        };
        let Some(id) = self.next_id.try_update_value(|seq| {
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
        self.set_elapsed_secs.set(0);
        self.set_phase.set(DictatePhase::Preparing);
        self.session.set_value(Some(ActiveDictation {
            id,
            socket: None,
            socket_opened: false,
            capture,
            timer: None,
        }));
        spawn_local(async move {
            let started = pending
                .finish(move |frame| self.accept_capture_frame(id, &frame))
                .await;
            if !self.is_current(id) {
                return;
            }
            match started {
                Ok(()) => match DictateSocket::connect(self, id) {
                    Ok(socket) => {
                        let stored = self.session.try_update_value(|slot| {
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
                        self.show_toast.run((String::from(message), true));
                    }
                },
                Err(error) => {
                    self.end_session(false);
                    self.show_toast.run((error.to_string(), true));
                }
            }
        });
    }

    fn stop(self) {
        if self.phase.try_get_untracked() != Some(DictatePhase::Listening) {
            self.cancel();
            return;
        }
        let stopped = self.session.try_update_value(|slot| {
            if let Some(active) = slot {
                active.capture.release();
                drop(active.timer.take());
                if let Some(socket) = active.socket.as_ref() {
                    socket.send(&VoiceClientMessage::Stop);
                }
            }
        });
        if stopped.is_some() && self.phase.try_get_untracked().is_some() {
            self.set_phase.set(DictatePhase::Finishing);
        }
    }

    fn end_session(self, send_cancel: bool) {
        let ended = self.session.try_update_value(Option::take).flatten();
        if let Some(active) = ended {
            active.close(send_cancel);
        }
        if self.phase.try_get_untracked().is_some() {
            self.set_elapsed_secs.set(0);
            self.set_phase.set(DictatePhase::Idle);
        }
    }

    fn is_current(self, id: u64) -> bool {
        self.session
            .try_with_value(|slot| slot.as_ref().is_some_and(|item| item.id == id))
            .unwrap_or(false)
    }

    fn accept_capture_frame(self, id: u64, frame: &CaptureFrame) {
        if !self.is_current(id) || self.phase.try_get_untracked() != Some(DictatePhase::Listening) {
            return;
        }
        let sent = self.session.try_with_value(|slot| {
            if let Some(socket) = slot.as_ref().and_then(|item| item.socket.as_ref()) {
                socket.send_pcm(&frame.pcm);
            }
        });
        if sent.is_none() {
            self.end_session(false);
        }
    }

    fn handle_socket_open(self, id: u64) {
        let updated = self.session.try_update_value(|slot| {
            if let Some(active) = slot.as_mut().filter(|item| item.id == id) {
                active.socket_opened = true;
                if let Some(socket) = active.socket.as_ref() {
                    socket.send(&VoiceClientMessage::Start {
                        sample_rate: WORKLET_OUTPUT_SAMPLE_RATE,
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
        match message {
            VoiceServerMessage::Downloading { .. } => self.voice_model.record(false),
            VoiceServerMessage::Loading => self.voice_model.record(true),
            VoiceServerMessage::Listening => {
                self.voice_model.record(true);
                if self.phase.try_get_untracked() == Some(DictatePhase::Preparing) {
                    self.set_phase.set(DictatePhase::Listening);
                    self.start_timer(id);
                }
            }
            VoiceServerMessage::Transcript { text } => {
                if !text.is_empty() {
                    self.on_transcript.run(text);
                }
            }
            VoiceServerMessage::Done => self.end_session(false),
            VoiceServerMessage::Error { message, .. } => {
                self.voice_model.refresh();
                self.end_session(false);
                self.show_toast.run((message, true));
            }
            VoiceServerMessage::Unknown => {}
        }
    }

    fn handle_socket_close(self, id: u64) {
        let Some(opened) = self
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
        let phase = self.phase.try_get_untracked();
        self.end_session(false);
        if matches!(
            phase,
            Some(DictatePhase::Preparing | DictatePhase::Listening)
        ) {
            let reason = if opened {
                "Speech connection dropped"
            } else {
                "Unable to reach speech service"
            };
            self.show_toast.run((String::from(reason), true));
        }
    }

    fn start_timer(self, id: u64) {
        let Some(window) = web_sys::window() else {
            return;
        };
        let phase = self.phase;
        let set_elapsed = self.set_elapsed_secs;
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
                let attached = self.session.try_update_value(|slot| {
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
    socket: Option<DictateSocket>,
    socket_opened: bool,
    capture: CaptureGuard,
    timer: Option<IntervalGuard>,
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
    fn connect(controller: ManagerDictation, id: u64) -> Result<Self, &'static str> {
        let window = web_sys::window().ok_or("Unable to reach speech service")?;
        let url = same_origin_websocket_url(&window, "/ws/manager/dictate").map_err(|error| {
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
        let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |_: CloseEvent| {
            controller.handle_socket_close(id);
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
