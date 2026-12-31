// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::collections::VecDeque;
use std::rc::Rc;

use leptos::prelude::*;
use wasm_bindgen::JsValue;
use web_sys::WebSocket;

use super::{
    LiveTermConn, PasteCtx, TermGridState, TermReconnectState, pasted_text_input,
    request_term_resync, send_on_socket, send_pasted_text,
};

pub(super) struct PendingPastes {
    texts: VecDeque<String>,
}

impl PendingPastes {
    pub(super) const fn new() -> Self {
        Self {
            texts: VecDeque::new(),
        }
    }

    pub(super) fn clear(&mut self) {
        self.texts.clear();
    }

    fn is_empty(&self) -> bool {
        self.texts.is_empty()
    }

    fn push(&mut self, text: String) {
        self.texts.push_back(text);
    }

    fn take(&mut self) -> VecDeque<String> {
        std::mem::take(&mut self.texts)
    }

    fn restore_front(&mut self, mut unsent: VecDeque<String>) {
        unsent.append(&mut self.texts);
        self.texts = unsent;
    }
}

pub(super) fn queue_or_send_pasted_text(
    paste_ctx: PasteCtx,
    reconnect: &Rc<RefCell<TermReconnectState>>,
    grid: &Rc<RefCell<TermGridState>>,
    conn: &RefCell<Option<LiveTermConn>>,
    set_retry_rev: WriteSignal<u64>,
    text: String,
) -> bool {
    if !grid.borrow().lifecycle.should_reconnect() || !reconnect.borrow().alive {
        return false;
    }
    let socket = conn.borrow().as_ref().map(|live| live.socket.clone());
    let socket_state = socket.as_ref().map(WebSocket::ready_state);
    if let Some(socket) = socket
        && socket_state == Some(WebSocket::OPEN)
    {
        if reconnect.borrow().pending_pastes.is_empty() {
            return send_pasted_text(paste_ctx, grid, conn, text);
        }
        reconnect.borrow_mut().pending_pastes.push(text);
        flush_pending_pastes(paste_ctx, reconnect, grid, &socket);
        return true;
    }
    let reconnect_underway = {
        let mut state = reconnect.borrow_mut();
        state.pending_pastes.push(text);
        state.retry_timer_pending() || socket_state == Some(WebSocket::CONNECTING)
    };
    if !reconnect_underway {
        request_term_resync(reconnect, grid, set_retry_rev);
    }
    true
}

pub(super) fn flush_pending_pastes(
    paste_ctx: PasteCtx,
    reconnect: &RefCell<TermReconnectState>,
    grid: &RefCell<TermGridState>,
    socket: &WebSocket,
) {
    let mut queued = reconnect.borrow_mut().pending_pastes.take();
    let mut sent_any = false;
    while let Some(text) = queued.pop_front() {
        let message = pasted_text_input(&grid.borrow(), text.as_str());
        if !send_on_socket(socket, &message) {
            web_sys::console::warn_1(&JsValue::from_str(
                "terminal: sending a queued paste failed, kept it queued for the next connection",
            ));
            queued.push_front(text);
            reconnect.borrow_mut().pending_pastes.restore_front(queued);
            break;
        }
        sent_any = true;
    }
    if sent_any {
        paste_ctx.reset_input_sink_if_dirty();
    }
}
