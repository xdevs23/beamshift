// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::error::Error;
use std::fmt;
use std::rc::Rc;

use beamshift_contracts::{ChangeTopic, ClientMessage, ServerMessage};
use js_sys::Reflect;
use leptos::prelude::{Set, Update, WriteSignal};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use web_sys::{CloseEvent, Event, EventTarget, MessageEvent, WebSocket, Window};

// Product decision: interactive browser reconnect waits start at 500 ms and cap at 15 s.
const INITIAL_RETRY_MS: u32 = 500;
const MAX_RETRY_MS: u32 = 15_000;
const CONNECT_DEADLINE_MS: i32 = 8_000;
const HEARTBEAT_INTERVAL_MS: i32 = 15_000;
const PONG_DEADLINE_MS: i32 = 4_000;
const RESUME_PONG_DEADLINE_MS: i32 = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SocketInitError {
    MissingWindow,
    UnreadableProtocol,
    UnreadableHost,
}

impl fmt::Display for SocketInitError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingWindow => write!(formatter, "browser window is unavailable"),
            Self::UnreadableProtocol => write!(formatter, "cannot read page protocol"),
            Self::UnreadableHost => write!(formatter, "cannot read page host"),
        }
    }
}

impl Error for SocketInitError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnectionState {
    Connecting {
        url: String,
    },
    Connected {
        url: String,
        server_version: String,
        protocol_version: u32,
        schema_version: u32,
    },
    Reconnecting {
        url: String,
        attempts: u32,
    },
    Paused {
        url: String,
        attempts: u32,
    },
}

#[derive(Clone, Copy)]
pub struct RevSignals {
    pub projects: WriteSignal<u64>,
    pub tabs: WriteSignal<u64>,
    pub board: WriteSignal<u64>,
    pub hostdo: WriteSignal<u64>,
    pub voice: WriteSignal<u64>,
    pub terminal_sync: WriteSignal<u64>,
}

#[derive(Clone)]
pub struct SocketHandle {
    controller: Rc<RefCell<SocketController>>,
}

impl SocketHandle {
    pub fn connect(
        set_state: WriteSignal<ConnectionState>,
        revs: RevSignals,
    ) -> Result<Self, SocketInitError> {
        let window = web_sys::window().ok_or(SocketInitError::MissingWindow)?;
        let url = same_origin_websocket_url(&window, "/ws")?;
        let controller = Rc::new(RefCell::new(SocketController {
            window,
            url,
            set_state,
            revs,
            attempts: 0,
            ping_seq: 0,
            has_connected_once: false,
            paused: false,
            active: None,
            reconnect_timer: None,
            heartbeat_timer: None,
            pong_timer: None,
            lifecycle: Vec::new(),
        }));
        let handle = Self { controller };
        handle.install_lifecycle_listeners();
        handle.open_now();
        Ok(handle)
    }

    pub fn reconnect_now(&self) {
        {
            let mut ctrl = self.controller.borrow_mut();
            ctrl.paused = false;
            ctrl.attempts = 0;
            ctrl.clear_all_timers();
            ctrl.close_active();
        }
        self.open_now();
    }

    pub fn pause_retry(&self) {
        let mut ctrl = self.controller.borrow_mut();
        ctrl.paused = true;
        ctrl.clear_all_timers();
        ctrl.close_active();
        let url = ctrl.url.clone();
        let attempts = ctrl.attempts;
        ctrl.set_state
            .set(ConnectionState::Paused { url, attempts });
    }

    fn install_lifecycle_listeners(&self) {
        let window = self.controller.borrow().window.clone();
        let mut listeners = Vec::new();

        if let Some(document) = window.document() {
            let vis_handle = self.clone();
            let vis_doc = document.clone();
            let on_vis = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
                if vis_doc.hidden() {
                    vis_handle.controller.borrow_mut().clear_liveness_timers();
                } else {
                    vis_handle.on_browser_resume();
                }
            });
            let target: EventTarget = document.into();
            if target
                .add_event_listener_with_callback(
                    "visibilitychange",
                    on_vis.as_ref().unchecked_ref(),
                )
                .is_ok()
            {
                listeners.push(LifecycleListener {
                    target,
                    event_name: "visibilitychange",
                    callback: on_vis,
                });
            }
        }

        let win_target: EventTarget = window.into();
        let pageshow_handle = self.clone();
        let on_pageshow = Closure::<dyn FnMut(Event)>::new(move |event: Event| {
            let persisted = Reflect::get(&event, &JsValue::from_str("persisted"))
                .ok()
                .and_then(|val| val.as_bool())
                .unwrap_or(false);
            if persisted {
                pageshow_handle.on_browser_resume();
            }
        });
        if win_target
            .add_event_listener_with_callback("pageshow", on_pageshow.as_ref().unchecked_ref())
            .is_ok()
        {
            listeners.push(LifecycleListener {
                target: win_target.clone(),
                event_name: "pageshow",
                callback: on_pageshow,
            });
        }

        let online_handle = self.clone();
        let on_online = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            online_handle.on_browser_resume();
        });
        if win_target
            .add_event_listener_with_callback("online", on_online.as_ref().unchecked_ref())
            .is_ok()
        {
            listeners.push(LifecycleListener {
                target: win_target,
                event_name: "online",
                callback: on_online,
            });
        }

        self.controller.borrow_mut().lifecycle = listeners;
    }

    fn on_browser_resume(&self) {
        let should_probe = {
            let ctrl = self.controller.borrow();
            if ctrl.paused {
                return;
            }
            ctrl.active
                .as_ref()
                .is_some_and(|live| live.socket.ready_state() == WebSocket::OPEN)
        };

        if should_probe {
            self.probe_liveness(RESUME_PONG_DEADLINE_MS);
        } else {
            self.reconnect_now();
        }
    }

    fn open_now(&self) {
        let (url, set_state, attempts) = {
            let mut ctrl = self.controller.borrow_mut();
            ctrl.clear_all_timers();
            ctrl.close_active();
            (ctrl.url.clone(), ctrl.set_state, ctrl.attempts)
        };

        if attempts == 0 {
            set_state.set(ConnectionState::Connecting { url: url.clone() });
        } else {
            set_state.set(ConnectionState::Reconnecting {
                url: url.clone(),
                attempts,
            });
        }

        let Ok(socket) = WebSocket::new(&url) else {
            self.schedule_reconnect();
            return;
        };

        let on_open_handle = self.clone();
        let on_open = Closure::<dyn FnMut()>::new(move || {
            on_open_handle.probe_liveness(PONG_DEADLINE_MS);
        });

        let msg_handle = self.clone();
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
            handle_server_event(&msg_handle, &event);
        });

        let close_handle = self.clone();
        let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |_event: CloseEvent| {
            close_handle.schedule_reconnect();
        });

        socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));

        let mut ctrl = self.controller.borrow_mut();
        ctrl.active = Some(LiveSocket {
            socket,
            _on_open: on_open,
            _on_message: on_message,
            _on_close: on_close,
        });
        drop(ctrl);
        self.arm_pong_deadline(CONNECT_DEADLINE_MS);
    }

    fn schedule_heartbeat(&self) {
        let mut ctrl = self.controller.borrow_mut();
        ctrl.clear_heartbeat_timer();
        if ctrl.paused || ctrl.active.is_none() {
            return;
        }
        let hb_handle = self.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            hb_handle.probe_liveness(PONG_DEADLINE_MS);
        });
        if let Ok(id) = ctrl
            .window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                callback.as_ref().unchecked_ref(),
                HEARTBEAT_INTERVAL_MS,
            )
        {
            ctrl.heartbeat_timer = Some(TimerHandle {
                id,
                _callback: callback,
            });
        }
    }

    fn probe_liveness(&self, deadline_ms: i32) {
        let send_ok = {
            let mut ctrl = self.controller.borrow_mut();
            if ctrl.paused {
                return;
            }
            ctrl.clear_pong_timer();
            let Some(socket) = ctrl.active.as_ref().map(|live| live.socket.clone()) else {
                return;
            };
            if socket.ready_state() == WebSocket::OPEN {
                let seq = ctrl.ping_seq.wrapping_add(1);
                ctrl.ping_seq = seq;
                serde_json::to_string(&ClientMessage::Ping { seq })
                    .is_ok_and(|payload| socket.send_with_str(&payload).is_ok())
            } else {
                false
            }
        };

        if !send_ok {
            self.schedule_reconnect();
            return;
        }

        self.arm_pong_deadline(deadline_ms);
    }

    fn arm_pong_deadline(&self, deadline_ms: i32) {
        let mut ctrl = self.controller.borrow_mut();
        ctrl.clear_pong_timer();
        if ctrl.paused || ctrl.active.is_none() {
            return;
        }
        let timeout_handle = self.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            timeout_handle.handle_pong_timeout();
        });
        if let Ok(id) = ctrl
            .window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                callback.as_ref().unchecked_ref(),
                deadline_ms,
            )
        {
            ctrl.pong_timer = Some(TimerHandle {
                id,
                _callback: callback,
            });
        }
    }

    fn handle_pong_timeout(&self) {
        let immediate_retry = {
            let mut ctrl = self.controller.borrow_mut();
            ctrl.clear_all_timers();
            ctrl.close_active();
            if ctrl.paused {
                return;
            }
            if ctrl.attempts == 0 {
                ctrl.attempts = 1;
                true
            } else {
                false
            }
        };
        if immediate_retry {
            self.open_now();
        } else {
            self.schedule_reconnect();
        }
    }

    fn schedule_reconnect(&self) {
        let mut ctrl = self.controller.borrow_mut();
        ctrl.clear_liveness_timers();
        ctrl.close_active();
        if ctrl.paused || ctrl.reconnect_timer.is_some() {
            return;
        }
        ctrl.attempts = ctrl.attempts.saturating_add(1);
        let url = ctrl.url.clone();
        let attempts = ctrl.attempts;
        ctrl.set_state
            .set(ConnectionState::Reconnecting { url, attempts });

        let delay_ms = randomized_backoff_ms(&ctrl.window, attempts);
        let retry_handle = self.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            retry_handle.open_now();
        });

        let delay_i32 = i32::try_from(delay_ms).unwrap_or(i32::MAX);
        if let Ok(id) = ctrl
            .window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                callback.as_ref().unchecked_ref(),
                delay_i32,
            )
        {
            ctrl.reconnect_timer = Some(TimerHandle {
                id,
                _callback: callback,
            });
        }
    }
}

struct SocketController {
    window: Window,
    url: String,
    set_state: WriteSignal<ConnectionState>,
    revs: RevSignals,
    attempts: u32,
    ping_seq: u64,
    has_connected_once: bool,
    paused: bool,
    active: Option<LiveSocket>,
    reconnect_timer: Option<TimerHandle>,
    heartbeat_timer: Option<TimerHandle>,
    pong_timer: Option<TimerHandle>,
    lifecycle: Vec<LifecycleListener>,
}

impl SocketController {
    fn close_active(&mut self) {
        if let Some(live) = self.active.take() {
            live.socket.set_onopen(None);
            live.socket.set_onmessage(None);
            live.socket.set_onclose(None);
            match live.socket.close() {
                Ok(()) | Err(_) => {}
            }
        }
    }

    fn clear_reconnect_timer(&mut self) {
        if let Some(timer) = self.reconnect_timer.take() {
            self.window.clear_timeout_with_handle(timer.id);
        }
    }

    fn clear_heartbeat_timer(&mut self) {
        if let Some(timer) = self.heartbeat_timer.take() {
            self.window.clear_timeout_with_handle(timer.id);
        }
    }

    fn clear_pong_timer(&mut self) {
        if let Some(timer) = self.pong_timer.take() {
            self.window.clear_timeout_with_handle(timer.id);
        }
    }

    fn clear_liveness_timers(&mut self) {
        self.clear_heartbeat_timer();
        self.clear_pong_timer();
    }

    fn clear_all_timers(&mut self) {
        self.clear_reconnect_timer();
        self.clear_liveness_timers();
    }
}

impl Drop for SocketController {
    fn drop(&mut self) {
        self.lifecycle.clear();
        self.clear_all_timers();
        self.close_active();
    }
}

struct LiveSocket {
    socket: WebSocket,
    _on_open: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_close: Closure<dyn FnMut(CloseEvent)>,
}

struct TimerHandle {
    id: i32,
    _callback: Closure<dyn FnMut()>,
}

struct LifecycleListener {
    target: EventTarget,
    event_name: &'static str,
    callback: Closure<dyn FnMut(Event)>,
}

impl Drop for LifecycleListener {
    fn drop(&mut self) {
        let _removed = self.target.remove_event_listener_with_callback(
            self.event_name,
            self.callback.as_ref().unchecked_ref(),
        );
    }
}

fn handle_server_event(handle: &SocketHandle, event: &MessageEvent) {
    let Some(text) = event.data().as_string() else {
        return;
    };
    let Ok(message) = serde_json::from_str::<ServerMessage>(&text) else {
        return;
    };
    // Any valid frame proves the socket is alive; cancel pending pong deadline and push heartbeat out.
    handle.controller.borrow_mut().clear_pong_timer();
    handle.schedule_heartbeat();

    match message {
        ServerMessage::Hello {
            server_version,
            protocol_version,
            schema_version,
        } => {
            let (current_url, set_state, revs, is_reconnect) = {
                let mut ctrl = handle.controller.borrow_mut();
                ctrl.attempts = 0;
                let reconnected = ctrl.has_connected_once;
                ctrl.has_connected_once = true;
                (ctrl.url.clone(), ctrl.set_state, ctrl.revs, reconnected)
            };
            set_state.set(ConnectionState::Connected {
                url: current_url,
                server_version,
                protocol_version,
                schema_version,
            });
            revs.projects.update(|rev| *rev = rev.wrapping_add(1));
            revs.tabs.update(|rev| *rev = rev.wrapping_add(1));
            revs.board.update(|rev| *rev = rev.wrapping_add(1));
            revs.hostdo.update(|rev| *rev = rev.wrapping_add(1));
            revs.voice.update(|rev| *rev = rev.wrapping_add(1));
            if is_reconnect {
                revs.terminal_sync.update(|rev| *rev = rev.wrapping_add(1));
            }
        }
        ServerMessage::Changed {
            topic: ChangeTopic::System,
        } => {
            let revs = handle.controller.borrow().revs;
            revs.projects.update(|rev| *rev = rev.wrapping_add(1));
            revs.tabs.update(|rev| *rev = rev.wrapping_add(1));
            revs.board.update(|rev| *rev = rev.wrapping_add(1));
            revs.hostdo.update(|rev| *rev = rev.wrapping_add(1));
            revs.voice.update(|rev| *rev = rev.wrapping_add(1));
        }
        ServerMessage::Changed {
            topic: ChangeTopic::Projects,
        } => {
            let projects = handle.controller.borrow().revs.projects;
            projects.update(|rev| *rev = rev.wrapping_add(1));
        }
        ServerMessage::Changed {
            topic: ChangeTopic::Tabs,
        } => {
            let tabs = handle.controller.borrow().revs.tabs;
            tabs.update(|rev| *rev = rev.wrapping_add(1));
        }
        ServerMessage::Changed {
            topic: ChangeTopic::Board,
        } => {
            let board = handle.controller.borrow().revs.board;
            board.update(|rev| *rev = rev.wrapping_add(1));
        }
        ServerMessage::Changed {
            topic: ChangeTopic::Hostdo,
        } => {
            let hostdo = handle.controller.borrow().revs.hostdo;
            hostdo.update(|rev| *rev = rev.wrapping_add(1));
        }
        ServerMessage::Changed {
            topic: ChangeTopic::Voice,
        } => {
            let voice = handle.controller.borrow().revs.voice;
            voice.update(|rev| *rev = rev.wrapping_add(1));
        }
        ServerMessage::Changed {
            topic: ChangeTopic::Ledger | ChangeTopic::Unknown,
        }
        | ServerMessage::Pong { .. }
        | ServerMessage::Unknown => {}
    }
}

pub fn same_origin_websocket_url(window: &Window, path: &str) -> Result<String, SocketInitError> {
    let location = window.location();
    let protocol = location
        .protocol()
        .map_err(|_| SocketInitError::UnreadableProtocol)?;
    let host = location
        .host()
        .map_err(|_| SocketInitError::UnreadableHost)?;
    let ws_scheme = if protocol == "https:" { "wss" } else { "ws" };
    Ok(format!("{ws_scheme}://{host}{path}"))
}

fn randomized_backoff_ms(window: &Window, attempts: u32) -> u32 {
    let shift = attempts.saturating_sub(1).min(5);
    let base = INITIAL_RETRY_MS
        .saturating_mul(1_u32.checked_shl(shift).unwrap_or(u32::MAX))
        .min(MAX_RETRY_MS);
    let half = base / 2;
    let byte = random_byte(window);
    let jitter = (half.saturating_mul(u32::from(byte))) / u32::from(u8::MAX);
    half.saturating_add(jitter)
        .clamp(INITIAL_RETRY_MS, MAX_RETRY_MS)
}

fn random_byte(window: &Window) -> u8 {
    let mut buf = [0_u8; 1];
    if let Ok(crypto) = window.crypto()
        && crypto.get_random_values_with_u8_array(&mut buf).is_ok()
    {
        return buf[0];
    }
    u8::MAX / 2
}
