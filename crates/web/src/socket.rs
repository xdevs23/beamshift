// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::error::Error;
use std::fmt;
use std::rc::{Rc, Weak};

use beamshift_contracts::{ChangeTopic, ClientMessage, ServerMessage};
use js_sys::Reflect;
use leptos::prelude::{Set, Update, WriteSignal};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;
use web_sys::{CloseEvent, Event, EventTarget, MessageEvent, WebSocket, Window};

use crate::server_identity::{check_server_identity, is_same_server};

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
        let controller = Rc::new_cyclic(|weak| {
            RefCell::new(SocketController {
                reconnect_timer: SocketTimer::new(
                    &window,
                    weak,
                    |ctrl| &mut ctrl.reconnect_timer,
                    Self::open_now,
                ),
                heartbeat_timer: SocketTimer::new(
                    &window,
                    weak,
                    |ctrl| &mut ctrl.heartbeat_timer,
                    |handle| handle.probe_liveness(PONG_DEADLINE_MS),
                ),
                pong_timer: SocketTimer::new(
                    &window,
                    weak,
                    |ctrl| &mut ctrl.pong_timer,
                    Self::handle_pong_timeout,
                ),
                window,
                url,
                set_state,
                revs,
                attempts: 0,
                ping_seq: 0,
                socket_gen: 0,
                has_connected_once: false,
                initial_boot_id: None,
                identity_check_in_flight: false,
                paused: false,
                active: None,
                retired_sockets: Vec::new(),
                lifecycle: Vec::new(),
            })
        });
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
        }
        self.open_now();
    }

    pub fn pause_retry(&self) {
        let mut ctrl = self.controller.borrow_mut();
        ctrl.paused = true;
        ctrl.clear_all_timers();
        ctrl.retire_active();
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
            listeners.extend(LifecycleListener::attach(
                document.into(),
                "visibilitychange",
                on_vis,
            ));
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
        listeners.extend(LifecycleListener::attach(
            win_target.clone(),
            "pageshow",
            on_pageshow,
        ));

        let online_handle = self.clone();
        let on_online = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            online_handle.on_browser_resume();
        });
        listeners.extend(LifecycleListener::attach(
            win_target.clone(),
            "online",
            on_online,
        ));

        let focus_handle = self.clone();
        let on_focus = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            focus_handle.on_window_focus();
        });
        listeners.extend(LifecycleListener::attach(win_target, "focus", on_focus));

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

    fn on_window_focus(&self) {
        let reconnect_pending = {
            let ctrl = self.controller.borrow();
            !ctrl.paused && ctrl.reconnect_timer.is_pending()
        };
        if reconnect_pending {
            self.reconnect_now();
        }
    }

    fn open_now(&self) {
        let (url, set_state, attempts, socket_gen) = {
            let mut ctrl = self.controller.borrow_mut();
            ctrl.clear_all_timers();
            ctrl.retired_sockets.clear();
            ctrl.retire_active();
            ctrl.socket_gen = ctrl.socket_gen.wrapping_add(1);
            (
                ctrl.url.clone(),
                ctrl.set_state,
                ctrl.attempts,
                ctrl.socket_gen,
            )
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
            if on_open_handle.is_current_socket(socket_gen) {
                on_open_handle.probe_liveness(PONG_DEADLINE_MS);
            }
        });

        let msg_handle = self.clone();
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
            if msg_handle.is_current_socket(socket_gen) {
                handle_server_event(&msg_handle, &event);
            }
        });

        let close_handle = self.clone();
        let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |_event: CloseEvent| {
            if close_handle.is_current_socket(socket_gen) {
                close_handle.handle_socket_closed();
            }
        });

        socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));

        let mut ctrl = self.controller.borrow_mut();
        ctrl.active = Some(LiveSocket {
            socket,
            greeted: false,
            _on_open: on_open,
            _on_message: on_message,
            _on_close: on_close,
        });
        drop(ctrl);
        self.arm_pong_deadline(CONNECT_DEADLINE_MS);
    }

    fn is_current_socket(&self, socket_gen: u64) -> bool {
        let ctrl = self.controller.borrow();
        ctrl.socket_gen == socket_gen && ctrl.active.is_some()
    }

    fn handle_socket_closed(&self) {
        let greeted = self.controller.borrow().active_socket_greeted();
        self.schedule_reconnect();
        if !greeted {
            self.verify_server_identity();
        }
    }

    fn schedule_heartbeat(&self) {
        let mut ctrl = self.controller.borrow_mut();
        if ctrl.paused || ctrl.active.is_none() {
            ctrl.heartbeat_timer.cancel();
            return;
        }
        ctrl.heartbeat_timer.arm(HEARTBEAT_INTERVAL_MS);
    }

    fn probe_liveness(&self, deadline_ms: i32) {
        let send_ok = {
            let mut ctrl = self.controller.borrow_mut();
            if ctrl.paused {
                return;
            }
            ctrl.pong_timer.cancel();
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
        if ctrl.paused || ctrl.active.is_none() {
            ctrl.pong_timer.cancel();
            return;
        }
        ctrl.pong_timer.arm(deadline_ms);
    }

    fn handle_pong_timeout(&self) {
        let (immediate_retry, greeted) = {
            let mut ctrl = self.controller.borrow_mut();
            let greeted = ctrl.active_socket_greeted();
            ctrl.clear_all_timers();
            ctrl.retire_active();
            if ctrl.paused {
                return;
            }
            let immediate_retry = ctrl.attempts == 0;
            if immediate_retry {
                ctrl.attempts = 1;
            }
            (immediate_retry, greeted)
        };
        if immediate_retry {
            self.open_now();
        } else {
            self.schedule_reconnect();
        }
        if !greeted {
            self.verify_server_identity();
        }
    }

    fn schedule_reconnect(&self) {
        let mut ctrl = self.controller.borrow_mut();
        ctrl.clear_liveness_timers();
        ctrl.retire_active();
        if ctrl.paused || ctrl.reconnect_timer.is_pending() {
            return;
        }
        ctrl.attempts = ctrl.attempts.saturating_add(1);
        let url = ctrl.url.clone();
        let attempts = ctrl.attempts;
        ctrl.set_state
            .set(ConnectionState::Reconnecting { url, attempts });

        let delay_ms = randomized_backoff_ms(&ctrl.window, attempts);
        let delay_i32 = i32::try_from(delay_ms).unwrap_or(i32::MAX);
        ctrl.reconnect_timer.arm(delay_i32);
    }

    fn verify_server_identity(&self) {
        let expected_boot_id = {
            let mut ctrl = self.controller.borrow_mut();
            if !ctrl.has_connected_once || ctrl.identity_check_in_flight {
                return;
            }
            ctrl.identity_check_in_flight = true;
            ctrl.initial_boot_id.clone()
        };
        let handle = self.clone();
        spawn_local(async move {
            let check = check_server_identity(expected_boot_id).await;
            handle.controller.borrow_mut().identity_check_in_flight = false;
            if check.requires_page_reload() {
                handle.reload_page();
            }
        });
    }

    fn reload_page(&self) {
        let window = {
            let mut ctrl = self.controller.borrow_mut();
            ctrl.clear_all_timers();
            ctrl.retire_active();
            ctrl.window.clone()
        };
        if let Err(error) = window.location().reload() {
            web_sys::console::warn_2(&JsValue::from_str("page reload failed"), &error);
            self.schedule_reconnect();
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerGreeting {
    FirstConnection,
    Reconnected,
    ServerRestarted,
}

struct SocketController {
    window: Window,
    url: String,
    set_state: WriteSignal<ConnectionState>,
    revs: RevSignals,
    attempts: u32,
    ping_seq: u64,
    socket_gen: u64,
    has_connected_once: bool,
    initial_boot_id: Option<String>,
    identity_check_in_flight: bool,
    paused: bool,
    active: Option<LiveSocket>,
    retired_sockets: Vec<LiveSocket>,
    reconnect_timer: SocketTimer,
    heartbeat_timer: SocketTimer,
    pong_timer: SocketTimer,
    lifecycle: Vec<LifecycleListener>,
}

impl SocketController {
    fn retire_active(&mut self) {
        if let Some(live) = self.active.take() {
            live.socket.set_onopen(None);
            live.socket.set_onmessage(None);
            live.socket.set_onclose(None);
            if let Err(error) = live.socket.close() {
                web_sys::console::warn_2(&JsValue::from_str("socket close failed"), &error);
            }
            self.retired_sockets.push(live);
        }
    }

    fn active_socket_greeted(&self) -> bool {
        self.active.as_ref().is_some_and(|live| live.greeted)
    }

    fn accept_greeting(
        &mut self,
        boot_id: Option<String>,
        protocol_version: u32,
    ) -> ServerGreeting {
        if self.has_connected_once
            && !is_same_server(
                self.initial_boot_id.as_deref(),
                boot_id.as_deref(),
                protocol_version,
            )
        {
            return ServerGreeting::ServerRestarted;
        }
        if let Some(live) = self.active.as_mut() {
            live.greeted = true;
        }
        self.attempts = 0;
        if self.has_connected_once {
            return ServerGreeting::Reconnected;
        }
        self.has_connected_once = true;
        self.initial_boot_id = boot_id;
        ServerGreeting::FirstConnection
    }

    fn clear_liveness_timers(&mut self) {
        self.heartbeat_timer.cancel();
        self.pong_timer.cancel();
    }

    fn clear_all_timers(&mut self) {
        self.reconnect_timer.cancel();
        self.clear_liveness_timers();
    }
}

impl Drop for SocketController {
    fn drop(&mut self) {
        self.lifecycle.clear();
        self.clear_all_timers();
        self.retire_active();
    }
}

struct LiveSocket {
    socket: WebSocket,
    greeted: bool,
    _on_open: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_close: Closure<dyn FnMut(CloseEvent)>,
}

struct SocketTimer {
    window: Window,
    callback: Closure<dyn FnMut()>,
    pending_id: Option<i32>,
}

impl SocketTimer {
    fn new(
        window: &Window,
        controller: &Weak<RefCell<SocketController>>,
        slot: fn(&mut SocketController) -> &mut Self,
        on_fire: fn(&SocketHandle),
    ) -> Self {
        let controller = controller.clone();
        let callback = Closure::<dyn FnMut()>::new(move || {
            let Some(controller) = controller.upgrade() else {
                return;
            };
            let fired = slot(&mut controller.borrow_mut())
                .pending_id
                .take()
                .is_some();
            if fired {
                on_fire(&SocketHandle { controller });
            }
        });
        Self {
            window: window.clone(),
            callback,
            pending_id: None,
        }
    }

    const fn is_pending(&self) -> bool {
        self.pending_id.is_some()
    }

    fn arm(&mut self, delay_ms: i32) {
        self.cancel();
        match self
            .window
            .set_timeout_with_callback_and_timeout_and_arguments_0(
                self.callback.as_ref().unchecked_ref(),
                delay_ms,
            ) {
            Ok(id) => self.pending_id = Some(id),
            Err(error) => {
                web_sys::console::warn_2(&JsValue::from_str("timer arm failed"), &error);
            }
        }
    }

    fn cancel(&mut self) {
        if let Some(id) = self.pending_id.take() {
            self.window.clear_timeout_with_handle(id);
        }
    }
}

struct LifecycleListener {
    target: EventTarget,
    event_name: &'static str,
    callback: Closure<dyn FnMut(Event)>,
}

impl LifecycleListener {
    fn attach(
        target: EventTarget,
        event_name: &'static str,
        callback: Closure<dyn FnMut(Event)>,
    ) -> Option<Self> {
        match target.add_event_listener_with_callback(event_name, callback.as_ref().unchecked_ref())
        {
            Ok(()) => Some(Self {
                target,
                event_name,
                callback,
            }),
            Err(error) => {
                web_sys::console::warn_2(
                    &JsValue::from_str("event listener attach failed"),
                    &error,
                );
                None
            }
        }
    }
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
    let parsed = serde_json::from_str::<ServerMessage>(&text);
    let greeted = handle.controller.borrow().active_socket_greeted();
    if !greeted && !matches!(parsed, Ok(ServerMessage::Hello { .. })) {
        handle.verify_server_identity();
        return;
    }
    let Ok(message) = parsed else {
        return;
    };
    // Any valid frame proves the socket is alive; cancel pending pong deadline and push heartbeat out.
    handle.controller.borrow_mut().pong_timer.cancel();
    handle.schedule_heartbeat();

    match message {
        ServerMessage::Hello {
            server_version,
            protocol_version,
            schema_version,
            boot_id,
        } => {
            let (greeting, current_url, set_state, revs) = {
                let mut ctrl = handle.controller.borrow_mut();
                let greeting = ctrl.accept_greeting(boot_id, protocol_version);
                (greeting, ctrl.url.clone(), ctrl.set_state, ctrl.revs)
            };
            if greeting == ServerGreeting::ServerRestarted {
                handle.reload_page();
                return;
            }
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
            if greeting == ServerGreeting::Reconnected {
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
