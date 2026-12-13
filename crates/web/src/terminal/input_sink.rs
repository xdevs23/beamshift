// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::convert::Infallible;
use std::rc::Rc;
use std::str::FromStr;

use leptos::html;
use leptos::prelude::*;
use wasm_bindgen::JsCast;
use web_sys::{Event, HtmlElement, InputEvent, Node};

use crate::mobile_keys::ModifierFlags;

use super::{apply_mobile_modifiers, warn_terminal_failure};

const INPUT_SENTINEL: &str = "\u{200b}";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum SinkInputKind {
    InsertFromPaste,
    InsertCompositionText,
    DeleteBackward,
    InsertLineBreak,
    Other,
}

impl FromStr for SinkInputKind {
    type Err = Infallible;

    fn from_str(input_type: &str) -> Result<Self, Self::Err> {
        let kind = match input_type {
            "insertFromPaste" => Self::InsertFromPaste,
            "insertCompositionText" => Self::InsertCompositionText,
            "deleteContentBackward" | "deleteWordBackward" | "deleteSoftLineBackward" => {
                Self::DeleteBackward
            }
            "insertLineBreak" | "insertParagraph" => Self::InsertLineBreak,
            _ => Self::Other,
        };
        Ok(kind)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct SinkInputEvent {
    pub(super) kind: SinkInputKind,
    pub(super) is_composing: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum CompositionMode {
    Deferred,
    Live,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct SinkAction {
    backspaces: usize,
    inserted: String,
    append_enter: bool,
    reset_dom: bool,
}

impl SinkAction {
    pub(super) fn has_payload(&self) -> bool {
        self.backspaces > 0 || !self.inserted.is_empty() || self.append_enter
    }

    pub(super) const fn should_reset_dom(&self) -> bool {
        self.reset_dom
    }

    pub(super) fn consumes_modifiers(&self, mods: ModifierFlags) -> bool {
        if !mods.any() {
            return false;
        }
        if !self.inserted.is_empty() {
            return true;
        }
        mods.alt
            && !mods.ctrl
            && ((self.backspaces == 1 && !self.append_enter)
                || (self.backspaces == 0 && self.append_enter))
    }

    pub(super) fn encode_pty_input(self, mods: ModifierFlags) -> String {
        if mods.alt && !mods.ctrl && self.inserted.is_empty() {
            if self.backspaces == 1 && !self.append_enter {
                return String::from("\x1b\x7f");
            }
            if self.backspaces == 0 && self.append_enter {
                return String::from("\x1b\r");
            }
        }
        let mut out = "\x7f".repeat(self.backspaces);
        if !self.inserted.is_empty() {
            out.push_str(&apply_mobile_modifiers(self.inserted, mods));
        }
        if self.append_enter {
            out.push('\r');
        }
        out
    }
}

#[derive(Debug, Default)]
pub(super) struct InputSinkState {
    synced_text: String,
    composing: bool,
}

impl InputSinkState {
    pub(super) const fn begin_composition(&mut self) {
        self.composing = true;
    }

    pub(super) fn clear(&mut self) {
        self.synced_text.clear();
        self.composing = false;
    }

    fn is_dirty(&self) -> bool {
        !self.synced_text.is_empty() || self.composing
    }

    pub(super) fn apply_input(
        &mut self,
        raw_dom: &str,
        event: SinkInputEvent,
        composition_mode: CompositionMode,
        latched: ModifierFlags,
    ) -> Option<SinkAction> {
        if event.kind == SinkInputKind::InsertFromPaste {
            return None;
        }
        let currently_composing = self.composing
            || event.is_composing
            || event.kind == SinkInputKind::InsertCompositionText;
        if currently_composing && composition_mode == CompositionMode::Deferred {
            return None;
        }

        let has_sentinel = raw_dom.contains(INPUT_SENTINEL);
        let cleaned = normalize_sink_text(raw_dom);

        if event.kind == SinkInputKind::InsertLineBreak {
            let body = cleaned.trim_end_matches('\r');
            let (backspaces, inserted) = compute_text_delta(&self.synced_text, body);
            let inserted = inserted.to_owned();
            self.clear();
            return Some(SinkAction {
                backspaces,
                inserted,
                append_enter: true,
                reset_dom: true,
            });
        }

        if cleaned.contains('\r') {
            let (backspaces, inserted) = compute_text_delta(&self.synced_text, &cleaned);
            let inserted = inserted.to_owned();
            self.clear();
            return Some(SinkAction {
                backspaces,
                inserted,
                append_enter: false,
                reset_dom: true,
            });
        }

        let (mut backspaces, inserted) = compute_text_delta(&self.synced_text, &cleaned);
        if backspaces == 0
            && inserted.is_empty()
            && self.synced_text.is_empty()
            && cleaned.is_empty()
            && (event.kind == SinkInputKind::DeleteBackward || !has_sentinel)
        {
            backspaces = 1;
        }
        let mut action = SinkAction {
            backspaces,
            inserted: inserted.to_owned(),
            append_enter: false,
            reset_dom: false,
        };
        if action.consumes_modifiers(latched) {
            self.clear();
            action.reset_dom = true;
            return Some(action);
        }

        self.synced_text = cleaned;
        action.reset_dom = !has_sentinel && self.synced_text.is_empty() && !currently_composing;
        (action.has_payload() || action.reset_dom).then_some(action)
    }

    pub(super) fn apply_composition_end(
        &mut self,
        raw_dom: &str,
        latched: ModifierFlags,
    ) -> Option<SinkAction> {
        self.composing = false;
        let has_sentinel = raw_dom.contains(INPUT_SENTINEL);
        let cleaned = normalize_sink_text(raw_dom);
        let (backspaces, inserted) = compute_text_delta(&self.synced_text, &cleaned);
        let mut action = SinkAction {
            backspaces,
            inserted: inserted.to_owned(),
            append_enter: false,
            reset_dom: false,
        };
        let reset_buffer = action.consumes_modifiers(latched) || cleaned.contains('\r');
        action.reset_dom = if reset_buffer {
            self.synced_text.clear();
            true
        } else {
            self.synced_text = cleaned;
            !has_sentinel && self.synced_text.is_empty()
        };
        (action.has_payload() || action.reset_dom).then_some(action)
    }
}

pub(super) fn read_input_event(event: &Event) -> SinkInputEvent {
    event.dyn_ref::<InputEvent>().map_or(
        SinkInputEvent {
            kind: SinkInputKind::Other,
            is_composing: false,
        },
        |input_event| {
            let Ok(kind) = input_event.input_type().parse();
            SinkInputEvent {
                kind,
                is_composing: input_event.is_composing(),
            }
        },
    )
}

pub(super) fn begin_composition(
    input_sink: StoredValue<Rc<RefCell<InputSinkState>>, LocalStorage>,
) {
    if let Some(state) = input_sink.try_get_value() {
        state.borrow_mut().begin_composition();
    }
}

pub(super) fn reset_sink(
    input_sink: StoredValue<Rc<RefCell<InputSinkState>>, LocalStorage>,
    paste_ref: NodeRef<html::Div>,
) {
    if let Some(state) = input_sink.try_get_value() {
        state.borrow_mut().clear();
    }
    if let Some(sink) = paste_ref.try_get_untracked().flatten() {
        reset_dom_to_sentinel(&sink);
    }
}

pub(super) fn reset_sink_if_dirty(
    input_sink: StoredValue<Rc<RefCell<InputSinkState>>, LocalStorage>,
    paste_ref: NodeRef<html::Div>,
) {
    let state = input_sink.try_get_value();
    let state_dirty = state.as_ref().is_some_and(|slot| slot.borrow().is_dirty());
    let sink = paste_ref.try_get_untracked().flatten();
    let dom_dirty = sink.as_ref().is_some_and(|el| !has_clean_sentinel_dom(el));
    if !state_dirty && !dom_dirty {
        return;
    }
    if let Some(slot) = state {
        slot.borrow_mut().clear();
    }
    if let Some(sink) = sink {
        reset_dom_to_sentinel(&sink);
    }
}

pub(super) fn focus_preserving_active(
    input_sink: StoredValue<Rc<RefCell<InputSinkState>>, LocalStorage>,
    paste_ref: NodeRef<html::Div>,
) {
    let Some(sink) = paste_ref.try_get_untracked().flatten() else {
        return;
    };
    if is_element_active(&sink) {
        return;
    }
    reset_and_focus_element(input_sink, &sink);
}

pub(super) fn reset_and_focus(
    input_sink: StoredValue<Rc<RefCell<InputSinkState>>, LocalStorage>,
    paste_ref: NodeRef<html::Div>,
) {
    let Some(sink) = paste_ref.try_get_untracked().flatten() else {
        return;
    };
    reset_and_focus_element(input_sink, &sink);
}

pub(super) fn reset_dom_to_sentinel(sink: &HtmlElement) {
    ensure_clean_sentinel_dom(sink);
    if is_element_active(sink) {
        place_caret_at_end(sink);
    }
}

fn has_clean_sentinel_dom(sink: &HtmlElement) -> bool {
    sink.child_nodes().length() == 1
        && sink
            .first_child()
            .is_some_and(|node| node.node_type() == Node::TEXT_NODE)
        && sink.text_content().as_deref() == Some(INPUT_SENTINEL)
}

fn ensure_clean_sentinel_dom(sink: &HtmlElement) {
    if !has_clean_sentinel_dom(sink) {
        sink.set_text_content(Some(INPUT_SENTINEL));
    }
}

fn reset_and_focus_element(
    input_sink: StoredValue<Rc<RefCell<InputSinkState>>, LocalStorage>,
    sink: &HtmlElement,
) {
    if let Some(state) = input_sink.try_get_value() {
        state.borrow_mut().clear();
    }
    ensure_clean_sentinel_dom(sink);
    if let Err(cause) = sink.focus() {
        warn_terminal_failure("focusing terminal input", &cause);
    }
    place_caret_at_end(sink);
}

fn place_caret_at_end(sink: &HtmlElement) {
    let Some(window) = web_sys::window() else {
        return;
    };
    let selection = match window.get_selection() {
        Ok(Some(selection)) => selection,
        Ok(None) => return,
        Err(cause) => {
            warn_terminal_failure("reading window selection", &cause);
            return;
        }
    };
    let Some(text_node) = sink.first_child() else {
        return;
    };
    if let Err(cause) = selection.collapse_with_offset(Some(&text_node), 1) {
        warn_terminal_failure("placing input caret at sentinel", &cause);
    }
}

fn is_element_active(sink: &HtmlElement) -> bool {
    let Some(document) = web_sys::window().and_then(|window| window.document()) else {
        return false;
    };
    let Some(active) = document.active_element() else {
        return false;
    };
    active.is_same_node(Some(sink.as_ref()))
}

fn normalize_sink_text(raw: &str) -> String {
    raw.replace(INPUT_SENTINEL, "")
        .replace("\r\n", "\r")
        .replace('\n', "\r")
}

fn compute_text_delta<'a>(previous: &str, current: &'a str) -> (usize, &'a str) {
    let common_bytes: usize = previous
        .chars()
        .zip(current.chars())
        .take_while(|(prev, curr)| prev == curr)
        .map(|(ch, _)| ch.len_utf8())
        .sum();
    let backspaces = previous[common_bytes..].chars().count();
    (backspaces, &current[common_bytes..])
}
