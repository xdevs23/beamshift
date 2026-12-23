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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DictationInsert {
    pub utf16_offset: usize,
    pub inserted_any: bool,
}

impl DictationInsert {
    pub const fn at_utf16(utf16_offset: usize) -> Self {
        Self {
            utf16_offset,
            inserted_any: false,
        }
    }

    pub const fn move_to(&mut self, utf16_offset: usize) {
        self.utf16_offset = utf16_offset;
        self.inserted_any = false;
    }

    pub fn shift_by(&mut self, added_utf16: usize, max_utf16: usize) {
        self.utf16_offset = self.utf16_offset.saturating_add(added_utf16).min(max_utf16);
    }

    pub fn apply_delta(&mut self, draft: &mut String, delta: &str) -> bool {
        if delta.is_empty() {
            return false;
        }
        let insert_byte = utf16_offset_to_byte_index(draft, self.utf16_offset);
        let first_in_session = !self.inserted_any || draft.is_empty();
        let chunk = if first_in_session {
            let trimmed = delta.trim_start();
            if trimmed.is_empty() {
                return false;
            }
            trimmed
        } else {
            delta
        };
        let base_utf16 = byte_index_to_utf16_offset(draft, insert_byte);
        let prev_char = draft
            .get(..insert_byte)
            .and_then(|prefix| prefix.chars().next_back());
        let next_char = draft
            .get(insert_byte..)
            .and_then(|suffix| suffix.chars().next());
        let first_char = chunk.chars().next();
        let last_char = chunk.chars().next_back();
        let needs_leading_space = first_in_session
            && prev_char.is_some_and(|ch| !ch.is_whitespace() && !is_opening_punctuation(ch))
            && !first_char.is_some_and(is_closing_punctuation);
        let needs_trailing_space = next_char
            .is_some_and(|ch| !ch.is_whitespace() && !is_closing_punctuation(ch))
            && last_char.is_some_and(|ch| !ch.is_whitespace());

        let mut write_pos = insert_byte;
        let mut added_utf16 = 0_usize;
        if needs_leading_space {
            draft.insert(write_pos, ' ');
            write_pos += ' '.len_utf8();
            added_utf16 += 1;
        }
        draft.insert_str(write_pos, chunk);
        write_pos += chunk.len();
        added_utf16 += chunk.encode_utf16().count();
        if needs_trailing_space {
            draft.insert(write_pos, ' ');
        }
        self.utf16_offset = base_utf16 + added_utf16;
        self.inserted_any = true;
        true
    }
}

pub(super) fn utf16_offset_to_byte_index(text: &str, utf16_offset: usize) -> usize {
    let mut seen_utf16 = 0_usize;
    for (byte_idx, ch) in text.char_indices() {
        if seen_utf16 >= utf16_offset {
            return byte_idx;
        }
        seen_utf16 = seen_utf16.saturating_add(ch.len_utf16());
    }
    text.len()
}

pub(super) fn byte_index_to_utf16_offset(text: &str, byte_index: usize) -> usize {
    text.get(..byte_index).map_or_else(
        || text.encode_utf16().count(),
        |prefix| prefix.encode_utf16().count(),
    )
}

const fn is_closing_punctuation(ch: char) -> bool {
    matches!(ch, ',' | '.' | '!' | '?' | ';' | ':' | ')' | ']' | '}')
}

const fn is_opening_punctuation(ch: char) -> bool {
    matches!(ch, '(' | '[' | '{' | '"' | '\'' | '`')
}

#[derive(Clone, Copy)]
pub struct ManagerDictation {
    pub phase: ReadSignal<DictatePhase>,
    pub elapsed_secs: ReadSignal<u32>,
    pub insert_offset: ReadSignal<Option<usize>>,
    pub pending_caret: RwSignal<Option<usize>>,
    set_phase: WriteSignal<DictatePhase>,
    set_elapsed_secs: WriteSignal<u32>,
    set_insert_offset: WriteSignal<Option<usize>>,
    voice_model: VoiceModelStatus,
    draft_text: RwSignal<String>,
    show_toast: Callback<(String, bool)>,
    session: StoredValue<Option<ActiveDictation>, LocalStorage>,
    next_id: StoredValue<u64>,
}

impl ManagerDictation {
    pub fn new(
        voice_model: VoiceModelStatus,
        draft_text: RwSignal<String>,
        show_toast: Callback<(String, bool)>,
    ) -> Self {
        let (phase, set_phase) = signal(DictatePhase::Idle);
        let (elapsed_secs, set_elapsed_secs) = signal(0_u32);
        let (insert_offset, set_insert_offset) = signal(Option::<usize>::None);
        let pending_caret = RwSignal::new(Option::<usize>::None);
        let controller = Self {
            phase,
            elapsed_secs,
            insert_offset,
            pending_caret,
            set_phase,
            set_elapsed_secs,
            set_insert_offset,
            voice_model,
            draft_text,
            show_toast,
            session: StoredValue::new_local(None),
            next_id: StoredValue::new(0),
        };
        on_cleanup(move || controller.cancel());
        controller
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
            DictatePhase::Idle => self.start(anchor_utf16),
            DictatePhase::Listening => self.stop(),
            DictatePhase::Preparing | DictatePhase::Finishing => self.cancel(),
        }
    }

    pub fn update_insert_offset(self, utf16_offset: usize) {
        let updated = self.session.try_update_value(|slot| {
            if let Some(active) = slot.as_mut() {
                active.insert.move_to(utf16_offset);
                true
            } else {
                false
            }
        });
        if updated == Some(true) && self.phase.try_get_untracked().is_some() {
            self.set_insert_offset.set(Some(utf16_offset));
            if !self.pending_caret.is_disposed() {
                self.pending_caret.update_untracked(|slot| *slot = None);
            }
        }
    }

    pub fn shift_insert_offset(self, added_utf16: usize, max_utf16: usize) {
        let shifted = self
            .session
            .try_update_value(|slot| {
                let active = slot.as_mut()?;
                active.insert.shift_by(added_utf16, max_utf16);
                Some(active.insert.utf16_offset)
            })
            .flatten();
        if let Some(offset) = shifted
            && self.phase.try_get_untracked().is_some()
        {
            self.set_insert_offset.set(Some(offset));
            if !self.pending_caret.is_disposed() {
                self.pending_caret.set(Some(offset));
            }
        }
    }

    pub fn cancel(self) {
        self.end_session(true);
    }

    fn start(self, anchor_utf16: Option<usize>) {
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
        let max_offset = self
            .draft_text
            .try_with_untracked(|text| text.encode_utf16().count())
            .unwrap_or(0);
        let initial_offset = anchor_utf16.map_or(max_offset, |offset| offset.min(max_offset));
        self.set_elapsed_secs.set(0);
        self.set_insert_offset.set(Some(initial_offset));
        self.set_phase.set(DictatePhase::Preparing);
        if !self.pending_caret.is_disposed() {
            self.pending_caret.set(Some(initial_offset));
        }
        self.session.set_value(Some(ActiveDictation {
            id,
            socket: None,
            socket_opened: false,
            capture,
            timer: None,
            insert: DictationInsert::at_utf16(initial_offset),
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
            self.set_insert_offset.set(None);
            self.set_phase.set(DictatePhase::Idle);
        }
        if send_cancel && !self.pending_caret.is_disposed() {
            self.pending_caret.update_untracked(|slot| *slot = None);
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
            VoiceServerMessage::Transcript { text } => self.apply_transcript(id, &text),
            VoiceServerMessage::Done => self.end_session(false),
            VoiceServerMessage::Error { message, .. } => {
                self.voice_model.refresh();
                self.end_session(false);
                self.show_toast.run((message, true));
            }
            VoiceServerMessage::Unknown => {}
        }
    }

    fn apply_transcript(self, id: u64, delta: &str) {
        if delta.is_empty() || self.draft_text.is_disposed() {
            return;
        }
        let Some(mut insert) = self
            .session
            .try_with_value(|slot| {
                slot.as_ref()
                    .filter(|item| item.id == id)
                    .map(|item| item.insert)
            })
            .flatten()
        else {
            return;
        };
        let mut changed = false;
        self.draft_text.update(|text| {
            changed = insert.apply_delta(text, delta);
        });
        if !changed {
            return;
        }
        let stored = self.session.try_update_value(|slot| {
            if let Some(active) = slot.as_mut().filter(|item| item.id == id) {
                active.insert = insert;
                true
            } else {
                false
            }
        });
        if stored == Some(true) && self.phase.try_get_untracked().is_some() {
            self.set_insert_offset.set(Some(insert.utf16_offset));
            if !self.pending_caret.is_disposed() {
                self.pending_caret.set(Some(insert.utf16_offset));
            }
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
    insert: DictationInsert,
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

#[cfg(test)]
mod tests {
    use super::DictationInsert;

    #[test]
    fn streams_subword_chunks_without_mid_word_spaces() {
        let mut draft = String::new();
        let mut insert = DictationInsert::at_utf16(0);
        for chunk in [" wi", "ndow", " basic", "ally", " try", "ing", " ste", "p"] {
            let applied = insert.apply_delta(&mut draft, chunk);
            assert!(applied);
        }
        assert_eq!(draft, "window basically trying step");
        assert_eq!(insert.utf16_offset, draft.encode_utf16().count());
    }

    #[test]
    fn appends_new_session_with_single_space_only_when_needed() {
        let mut draft = String::from("Hello");
        let mut insert = DictationInsert::at_utf16(draft.encode_utf16().count());
        assert!(insert.apply_delta(&mut draft, "world"));
        assert_eq!(draft, "Hello world");

        let mut trailing_space = String::from("Hello ");
        let mut insert_after_space =
            DictationInsert::at_utf16(trailing_space.encode_utf16().count());
        assert!(insert_after_space.apply_delta(&mut trailing_space, "world"));
        assert_eq!(trailing_space, "Hello world");

        let mut leading_and_trailing_space = String::from("Hello ");
        let mut insert_both_spaces =
            DictationInsert::at_utf16(leading_and_trailing_space.encode_utf16().count());
        assert!(insert_both_spaces.apply_delta(&mut leading_and_trailing_space, " world"));
        assert_eq!(leading_and_trailing_space, "Hello world");
    }

    #[test]
    fn omits_space_before_closing_punctuation_and_inserts_at_utf16_cursor() {
        let mut draft = String::from("Hello");
        let mut punct = DictationInsert::at_utf16(draft.encode_utf16().count());
        assert!(punct.apply_delta(&mut draft, ","));
        assert!(punct.apply_delta(&mut draft, " world"));
        assert!(punct.apply_delta(&mut draft, "!"));
        assert_eq!(draft, "Hello, world!");

        let mut mid = String::from("Hi 🚀!");
        let mut at_emoji_end = DictationInsert::at_utf16(5);
        assert!(at_emoji_end.apply_delta(&mut mid, "there"));
        assert!(at_emoji_end.apply_delta(&mut mid, " now"));
        assert_eq!(mid, "Hi 🚀 there now!");
        assert_eq!(at_emoji_end.utf16_offset, 15);
    }

    #[test]
    fn ignores_leading_whitespace_only_chunk_before_first_word() {
        let mut draft = String::from("Hello");
        let mut insert = DictationInsert::at_utf16(5);
        assert!(!insert.apply_delta(&mut draft, "   "));
        assert!(!insert.inserted_any);
        assert!(insert.apply_delta(&mut draft, "world"));
        assert_eq!(draft, "Hello world");
    }

    #[test]
    fn inserts_separating_space_before_existing_text_at_start_and_middle() {
        let mut start_draft = String::from("Hello world");
        let mut at_start = DictationInsert::at_utf16(0);
        assert!(at_start.apply_delta(&mut start_draft, "Thanks"));
        assert_eq!(start_draft, "Thanks Hello world");
        assert_eq!(at_start.utf16_offset, 6);
        assert!(at_start.apply_delta(&mut start_draft, "!"));
        assert_eq!(start_draft, "Thanks! Hello world");
        assert_eq!(at_start.utf16_offset, 7);

        let mut mid_draft = String::from("Hello world");
        let mut before_world = DictationInsert::at_utf16(6);
        assert!(before_world.apply_delta(&mut mid_draft, "big"));
        assert_eq!(mid_draft, "Hello big world");
        assert_eq!(before_world.utf16_offset, 9);
    }

    #[test]
    fn omits_leading_space_after_opening_punctuation() {
        let mut draft = String::from("(");
        let mut insert = DictationInsert::at_utf16(1);
        assert!(insert.apply_delta(&mut draft, "hello"));
        assert_eq!(draft, "(hello");

        let mut braces = String::from("{}");
        let mut inside_braces = DictationInsert::at_utf16(1);
        assert!(inside_braces.apply_delta(&mut braces, "hello"));
        assert_eq!(braces, "{hello}");
    }

    #[test]
    fn resets_boundary_state_after_manual_cursor_move() {
        let mut draft = String::from("Hello");
        let mut insert = DictationInsert::at_utf16(5);
        assert!(insert.apply_delta(&mut draft, "world"));
        assert_eq!(draft, "Hello world");

        draft.push(' ');
        insert.move_to(draft.encode_utf16().count());
        assert!(!insert.inserted_any);
        assert!(insert.apply_delta(&mut draft, " next"));
        assert_eq!(draft, "Hello world next");
    }

    #[test]
    fn shifts_insertion_offset_and_clamps_to_draft_length() {
        let mut insert = DictationInsert::at_utf16(5);
        insert.shift_by(8, 20);
        assert_eq!(insert.utf16_offset, 13);

        insert.shift_by(10, 15);
        assert_eq!(insert.utf16_offset, 15);
    }
}
