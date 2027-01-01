// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::{Cell, RefCell};
use std::error::Error;
use std::fmt;
use std::future::Future;
use std::rc::Rc;

use beamshift_contracts::{
    ChangeTopic, ChatSubscriptionScope, ClientMessage, DraftScopeKindWire, PutServerDraftRequest,
    ServerMessage, effective_web_assets_hash, normalize_component_hash,
};
use js_sys::Reflect;
use leptos::prelude::{LocalStorage, ReadSignal, Set, StoredValue, Update, WithValue, WriteSignal};
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;
use web_sys::{CloseEvent, Event, EventTarget, MessageEvent, WebSocket, Window};

use crate::api::{ClientApiError, PutServerDraftOutcome};
use crate::http_health;
use crate::server_identity::{check_server_identity, requires_frontend_reload};
use crate::timer::BrowserTimer;

mod realtime;

pub use realtime::{ConversationTailFn, DraftSnapshotFn};
use realtime::{RealtimeLink, RealtimeRegistry};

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
pub struct ServerSocketLifecycle {
    pub connection: ReadSignal<ConnectionState>,
    pub restarting_rev: ReadSignal<u64>,
    pub reconnected_rev: ReadSignal<u64>,
}

#[derive(Clone, Copy)]
pub struct RevSignals {
    pub projects: WriteSignal<u64>,
    pub tabs: WriteSignal<u64>,
    pub board: WriteSignal<u64>,
    pub ledger: WriteSignal<u64>,
    pub catalog: WriteSignal<u64>,
    pub hostdo: WriteSignal<u64>,
    pub voice: WriteSignal<u64>,
    pub schedules: WriteSignal<u64>,
    pub access: WriteSignal<u64>,
    pub host_tls: WriteSignal<u64>,
    pub daemon_rollout: WriteSignal<u64>,
    pub manager_drafts: WriteSignal<u64>,
    pub coding_drafts: WriteSignal<u64>,
    pub board_drafts: WriteSignal<u64>,
    pub git_prompts: WriteSignal<u64>,
    pub terminal_sync: WriteSignal<u64>,
    pub server_restarting: WriteSignal<u64>,
    pub server_reconnected: WriteSignal<u64>,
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
                reconnect_timer: BrowserTimer::new(
                    &window,
                    weak,
                    |ctrl: &mut SocketController| Some(&mut ctrl.reconnect_timer),
                    |controller| Self::from_controller(controller).open_now(),
                ),
                heartbeat_timer: BrowserTimer::new(
                    &window,
                    weak,
                    |ctrl: &mut SocketController| Some(&mut ctrl.heartbeat_timer),
                    |controller| {
                        Self::from_controller(controller).probe_liveness(PONG_DEADLINE_MS);
                    },
                ),
                pong_timer: BrowserTimer::new(
                    &window,
                    weak,
                    |ctrl: &mut SocketController| Some(&mut ctrl.pong_timer),
                    |controller| Self::from_controller(controller).handle_pong_timeout(),
                ),
                window,
                url,
                set_state,
                revs,
                attempts: 0,
                ping_seq: 0,
                socket_gen: 0,
                identity: ServerIdentityState::default(),
                identity_check_in_flight: false,
                paused: false,
                active: None,
                retired_sockets: Vec::new(),
                lifecycle: Vec::new(),
                realtime: RealtimeRegistry::default(),
            })
        });
        let handle = Self { controller };
        handle.install_lifecycle_listeners();
        handle.open_now();
        Ok(handle)
    }

    fn from_controller(controller: &Rc<RefCell<SocketController>>) -> Self {
        Self {
            controller: Rc::clone(controller),
        }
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
        arm_socket_timer(&mut ctrl.heartbeat_timer, HEARTBEAT_INTERVAL_MS);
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
        arm_socket_timer(&mut ctrl.pong_timer, deadline_ms);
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
        arm_socket_timer(&mut ctrl.reconnect_timer, delay_i32);
    }

    fn verify_server_identity(&self) {
        let (expected_boot_id, expected_web_assets_hash) = {
            let mut ctrl = self.controller.borrow_mut();
            if !ctrl.identity.has_connected_once() || ctrl.identity_check_in_flight {
                return;
            }
            ctrl.identity_check_in_flight = true;
            (
                ctrl.identity.boot_id().map(ToOwned::to_owned),
                ctrl.identity.web_assets_hash().map(ToOwned::to_owned),
            )
        };
        let handle = self.clone();
        spawn_local(async move {
            let check = check_server_identity(expected_boot_id, expected_web_assets_hash).await;
            handle.controller.borrow_mut().identity_check_in_flight = false;
            if check.requires_page_reload() {
                handle.reload_page();
            }
        });
    }

    fn reload_page(&self) {
        crate::draft_sync::flush_all_dirty_keepalive();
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

impl SocketHandle {
    #[must_use]
    pub fn supports_realtime_sync(&self) -> bool {
        self.controller.borrow().realtime.link() == RealtimeLink::Ready
    }

    #[must_use]
    pub fn is_realtime_sync_interrupted(&self) -> bool {
        self.controller.borrow().realtime.link() == RealtimeLink::Interrupted
    }

    pub fn subscribe_conversation(
        &self,
        scope: ChatSubscriptionScope,
        conversation_id: i64,
        after_block_id: i64,
        on_tail: ConversationTailFn,
    ) -> ConversationSubGuard {
        let (sub_id, message) = self.controller.borrow_mut().realtime.add_conversation(
            scope,
            conversation_id,
            after_block_id,
            on_tail,
        );
        self.send_all(message);
        ConversationSubGuard {
            socket: self.clone(),
            sub_id: Cell::new(sub_id),
        }
    }

    pub fn subscribe_draft(
        &self,
        project_id: Option<String>,
        scope_kind: DraftScopeKindWire,
        target_id: String,
        on_snapshot: DraftSnapshotFn,
    ) -> DraftSubGuard {
        let (sub_id, message) = self.controller.borrow_mut().realtime.add_draft(
            project_id,
            scope_kind,
            target_id,
            on_snapshot,
        );
        self.send_all(message);
        DraftSubGuard {
            socket: self.clone(),
            sub_id,
        }
    }

    pub fn save_draft(
        &self,
        project_id: Option<String>,
        request: PutServerDraftRequest,
    ) -> impl Future<Output = Result<PutServerDraftOutcome, ClientApiError>> + use<> {
        let started = self
            .controller
            .borrow_mut()
            .realtime
            .begin_save(project_id, request);
        self.await_reply(started)
    }

    pub fn delete_draft(
        &self,
        project_id: Option<String>,
        scope_kind: DraftScopeKindWire,
        target_id: String,
        expected_revision: Option<i64>,
    ) -> impl Future<Output = Result<(), ClientApiError>> + use<> {
        let started = self.controller.borrow_mut().realtime.begin_delete(
            project_id,
            scope_kind,
            target_id,
            expected_revision,
        );
        self.await_reply(started)
    }

    fn await_reply<T, F>(
        &self,
        started: Option<(ClientMessage, F)>,
    ) -> impl Future<Output = Result<T, ClientApiError>> + use<T, F>
    where
        F: Future<Output = Result<T, ClientApiError>>,
    {
        let reply = started.and_then(|(message, reply)| self.send(&message).then_some(reply));
        async move {
            match reply {
                Some(reply) => reply.await,
                None => Err(ClientApiError::Network),
            }
        }
    }

    fn send(&self, message: &ClientMessage) -> bool {
        let socket = self
            .controller
            .borrow()
            .active
            .as_ref()
            .map(|live| live.socket.clone());
        socket.is_some_and(|socket| {
            socket.ready_state() == WebSocket::OPEN
                && serde_json::to_string(message)
                    .is_ok_and(|payload| socket.send_with_str(&payload).is_ok())
        })
    }

    fn send_all(&self, messages: impl IntoIterator<Item = ClientMessage>) {
        for message in messages {
            if !self.send(&message) {
                web_sys::console::debug_1(&JsValue::from_str("realtime message was not sent"));
                return;
            }
        }
    }
}

#[must_use]
pub struct ConversationSubGuard {
    socket: SocketHandle,
    sub_id: Cell<u64>,
}

impl ConversationSubGuard {
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.socket
            .controller
            .borrow()
            .realtime
            .is_conversation_live(self.sub_id.get())
    }

    pub fn restart_after(&self, after_block_id: i64) {
        let restarted = self
            .socket
            .controller
            .borrow_mut()
            .realtime
            .restart_conversation(self.sub_id.get(), after_block_id);
        if let Some((sub_id, messages)) = restarted {
            self.sub_id.set(sub_id);
            self.socket.send_all(messages);
        }
    }
}

impl Drop for ConversationSubGuard {
    fn drop(&mut self) {
        let message = self
            .socket
            .controller
            .borrow_mut()
            .realtime
            .remove_conversation(self.sub_id.get());
        self.socket.send_all(message);
    }
}

#[must_use]
pub struct DraftSubGuard {
    socket: SocketHandle,
    sub_id: u64,
}

impl DraftSubGuard {
    #[must_use]
    pub fn is_live(&self) -> bool {
        self.socket
            .controller
            .borrow()
            .realtime
            .is_draft_live(self.sub_id)
    }
}

impl Drop for DraftSubGuard {
    fn drop(&mut self) {
        let message = self
            .socket
            .controller
            .borrow_mut()
            .realtime
            .remove_draft(self.sub_id);
        self.socket.send_all(message);
    }
}

#[derive(Clone, Copy)]
pub struct SocketCtx(pub StoredValue<Result<SocketHandle, SocketInitError>, LocalStorage>);

impl SocketCtx {
    #[must_use]
    pub fn handle(self) -> Option<SocketHandle> {
        self.0
            .try_with_value(|socket| socket.as_ref().ok().cloned())
            .flatten()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ServerGreeting {
    FirstConnection,
    Reconnected,
    ReloadRequired,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ServerIdentityState {
    has_connected_once: bool,
    boot_id: Option<String>,
    web_assets_hash: Option<String>,
}

impl ServerIdentityState {
    const fn has_connected_once(&self) -> bool {
        self.has_connected_once
    }

    fn boot_id(&self) -> Option<&str> {
        self.boot_id.as_deref()
    }

    fn web_assets_hash(&self) -> Option<&str> {
        self.web_assets_hash.as_deref()
    }

    fn accept_greeting(
        &mut self,
        boot_id: Option<String>,
        web_assets_hash: Option<&str>,
        protocol_version: u32,
    ) -> ServerGreeting {
        let normalized_hash = normalize_component_hash(web_assets_hash).map(ToOwned::to_owned);
        if self.has_connected_once {
            if requires_frontend_reload(
                self.boot_id.as_deref(),
                self.web_assets_hash.as_deref(),
                boot_id.as_deref(),
                normalized_hash.as_deref(),
                protocol_version,
            ) {
                return ServerGreeting::ReloadRequired;
            }
            self.boot_id = boot_id;
            if normalized_hash.is_some() {
                self.web_assets_hash = normalized_hash;
            }
            return ServerGreeting::Reconnected;
        }
        self.has_connected_once = true;
        self.boot_id = boot_id;
        self.web_assets_hash = normalized_hash;
        ServerGreeting::FirstConnection
    }
}

struct SocketController {
    window: Window,
    url: String,
    set_state: WriteSignal<ConnectionState>,
    revs: RevSignals,
    attempts: u32,
    ping_seq: u64,
    socket_gen: u64,
    identity: ServerIdentityState,
    identity_check_in_flight: bool,
    paused: bool,
    active: Option<LiveSocket>,
    retired_sockets: Vec<LiveSocket>,
    reconnect_timer: BrowserTimer,
    heartbeat_timer: BrowserTimer,
    pong_timer: BrowserTimer,
    lifecycle: Vec<LifecycleListener>,
    realtime: RealtimeRegistry,
}

impl SocketController {
    fn retire_active(&mut self) {
        self.realtime.interrupt();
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
        web_assets_hash: Option<&str>,
        protocol_version: u32,
    ) -> ServerGreeting {
        let greeting = self
            .identity
            .accept_greeting(boot_id, web_assets_hash, protocol_version);
        if greeting == ServerGreeting::ReloadRequired {
            return greeting;
        }
        if let Some(live) = self.active.as_mut() {
            live.greeted = true;
        }
        self.attempts = 0;
        greeting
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

fn arm_socket_timer(timer: &mut BrowserTimer, delay_ms: i32) {
    if let Err(error) = timer.arm(delay_ms) {
        web_sys::console::warn_2(&JsValue::from_str("timer arm failed"), &error);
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
        handle
            .controller
            .borrow_mut()
            .realtime
            .fail_pending_requests();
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
            web_assets_hash,
            components,
            realtime_sync,
        } => {
            let resolved_web_assets_hash =
                effective_web_assets_hash(web_assets_hash.as_deref(), &components);
            let (greeting, current_url, set_state, revs) = {
                let mut ctrl = handle.controller.borrow_mut();
                let greeting =
                    ctrl.accept_greeting(boot_id, resolved_web_assets_hash, protocol_version);
                (greeting, ctrl.url.clone(), ctrl.set_state, ctrl.revs)
            };
            if greeting == ServerGreeting::ReloadRequired {
                handle.reload_page();
                return;
            }
            let resubscribe = handle
                .controller
                .borrow_mut()
                .realtime
                .accept_hello(realtime_sync);
            handle.send_all(resubscribe);
            http_health::record_server_reached();
            set_state.set(ConnectionState::Connected {
                url: current_url,
                server_version,
                protocol_version,
                schema_version,
            });
            apply_greeting_revs(greeting, revs);
        }
        ServerMessage::Changed { topic } => {
            let revs = handle.controller.borrow().revs;
            if topic == ChangeTopic::Access {
                let resubscribe = handle.controller.borrow_mut().realtime.resubscribe_all();
                handle.send_all(resubscribe);
            }
            revs.bump_topic(topic);
        }
        ServerMessage::ServerRestarting => {
            let revs = handle.controller.borrow().revs;
            bump_rev(revs.server_restarting);
        }
        ServerMessage::Pong { .. } | ServerMessage::Unknown => {}
        realtime_push @ (ServerMessage::ConversationTail { .. }
        | ServerMessage::DraftSnapshot { .. }
        | ServerMessage::DraftSaved { .. }
        | ServerMessage::DraftDeleted { .. }) => handle_realtime_push(handle, realtime_push),
    }
}

fn handle_realtime_push(handle: &SocketHandle, message: ServerMessage) {
    let mut ctrl = handle.controller.borrow_mut();
    match message {
        ServerMessage::ConversationTail { sub_id, tail } => {
            let on_tail = ctrl.realtime.accept_tail(sub_id, &tail);
            drop(ctrl);
            if let Some(on_tail) = on_tail {
                on_tail(*tail);
            }
        }
        ServerMessage::DraftSnapshot { sub_id, response } => {
            let on_snapshot = ctrl.realtime.accept_draft_snapshot(sub_id);
            drop(ctrl);
            if let Some(on_snapshot) = on_snapshot {
                on_snapshot(response);
            }
        }
        ServerMessage::DraftSaved { req_id, outcome } => ctrl.realtime.finish_save(req_id, outcome),
        ServerMessage::DraftDeleted {
            req_id,
            ok,
            status,
            code,
            message,
        } => {
            let result = match (ok, status) {
                (true, _) => Ok(()),
                (false, Some(status)) => Err(ClientApiError::Server {
                    status,
                    code,
                    message: message.unwrap_or_default(),
                    details: None,
                }),
                (false, None) => Err(ClientApiError::InvalidResponse),
            };
            ctrl.realtime.finish_delete(req_id, result);
        }
        ServerMessage::Hello { .. }
        | ServerMessage::Pong { .. }
        | ServerMessage::Changed { .. }
        | ServerMessage::ServerRestarting
        | ServerMessage::Unknown => {}
    }
}

impl RevSignals {
    fn bump_all(self) {
        bump_rev(self.projects);
        bump_rev(self.tabs);
        bump_rev(self.board);
        bump_rev(self.ledger);
        bump_rev(self.catalog);
        bump_rev(self.hostdo);
        bump_rev(self.voice);
        bump_rev(self.schedules);
        bump_rev(self.access);
        bump_rev(self.host_tls);
        bump_rev(self.daemon_rollout);
        bump_rev(self.manager_drafts);
        bump_rev(self.coding_drafts);
        bump_rev(self.board_drafts);
        bump_rev(self.git_prompts);
    }

    fn bump_topic(self, topic: ChangeTopic) {
        match topic {
            ChangeTopic::System => self.bump_all(),
            ChangeTopic::Projects => bump_rev(self.projects),
            ChangeTopic::Tabs => bump_rev(self.tabs),
            ChangeTopic::Board => bump_rev(self.board),
            ChangeTopic::Ledger => bump_rev(self.ledger),
            ChangeTopic::Catalog => bump_rev(self.catalog),
            ChangeTopic::Hostdo => bump_rev(self.hostdo),
            ChangeTopic::Voice => bump_rev(self.voice),
            ChangeTopic::Schedules => bump_rev(self.schedules),
            ChangeTopic::Access => bump_rev(self.access),
            ChangeTopic::HostTls => bump_rev(self.host_tls),
            ChangeTopic::DaemonRollout => bump_rev(self.daemon_rollout),
            ChangeTopic::ManagerDrafts => bump_rev(self.manager_drafts),
            ChangeTopic::CodingDrafts => bump_rev(self.coding_drafts),
            ChangeTopic::BoardDrafts => bump_rev(self.board_drafts),
            ChangeTopic::GitPrompts => bump_rev(self.git_prompts),
            ChangeTopic::Unknown => {}
        }
    }
}

fn apply_greeting_revs(greeting: ServerGreeting, revs: RevSignals) {
    if greeting == ServerGreeting::ReloadRequired {
        return;
    }
    revs.bump_all();
    if greeting == ServerGreeting::Reconnected {
        bump_rev(revs.terminal_sync);
        bump_rev(revs.server_reconnected);
    }
}

fn bump_rev(signal: WriteSignal<u64>) {
    signal.update(|rev| *rev = rev.wrapping_add(1));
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

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        ComponentKind, ComponentVersions, PROTOCOL_VERSION, effective_web_assets_hash,
    };
    use leptos::prelude::{GetUntracked, Owner, signal};

    use super::{RevSignals, ServerGreeting, ServerIdentityState, apply_greeting_revs};

    #[test]
    fn backend_only_restart_updates_boot_id_and_resyncs_without_reload() {
        let owner = Owner::new();
        owner.with(|| {
            let (projects_rev, set_projects_rev) = signal(1_u64);
            let (tabs_rev, set_tabs_rev) = signal(1_u64);
            let (board_rev, set_board_rev) = signal(1_u64);
            let (ledger_rev, set_ledger_rev) = signal(1_u64);
            let (catalog_rev, set_catalog_rev) = signal(1_u64);
            let (hostdo_rev, set_hostdo_rev) = signal(1_u64);
            let (voice_rev, set_voice_rev) = signal(1_u64);
            let (schedules_rev, set_schedules_rev) = signal(1_u64);
            let (access_rev, set_access_rev) = signal(1_u64);
            let (host_tls_rev, set_host_tls_rev) = signal(1_u64);
            let (daemon_rollout_rev, set_daemon_rollout_rev) = signal(1_u64);
            let (manager_drafts_rev, set_manager_drafts_rev) = signal(1_u64);
            let (coding_drafts_rev, set_coding_drafts_rev) = signal(1_u64);
            let (board_drafts_rev, set_board_drafts_rev) = signal(1_u64);
            let (git_prompts_rev, set_git_prompts_rev) = signal(1_u64);
            let (terminal_sync_rev, set_terminal_sync_rev) = signal(0_u64);
            let (_server_restarting_rev, set_server_restarting_rev) = signal(0_u64);
            let (server_reconnected_rev, set_server_reconnected_rev) = signal(0_u64);
            let revs = RevSignals {
                projects: set_projects_rev,
                tabs: set_tabs_rev,
                board: set_board_rev,
                ledger: set_ledger_rev,
                catalog: set_catalog_rev,
                hostdo: set_hostdo_rev,
                voice: set_voice_rev,
                schedules: set_schedules_rev,
                access: set_access_rev,
                host_tls: set_host_tls_rev,
                daemon_rollout: set_daemon_rollout_rev,
                manager_drafts: set_manager_drafts_rev,
                coding_drafts: set_coding_drafts_rev,
                board_drafts: set_board_drafts_rev,
                git_prompts: set_git_prompts_rev,
                terminal_sync: set_terminal_sync_rev,
                server_restarting: set_server_restarting_rev,
                server_reconnected: set_server_reconnected_rev,
            };

            let mut state = ServerIdentityState::default();
            let first = state.accept_greeting(
                Some(String::from("boot-1")),
                Some("assets-aaa"),
                PROTOCOL_VERSION,
            );
            assert_eq!(first, ServerGreeting::FirstConnection);
            assert_eq!(state.boot_id(), Some("boot-1"));
            assert_eq!(state.web_assets_hash(), Some("assets-aaa"));
            apply_greeting_revs(first, revs);
            assert_eq!(projects_rev.get_untracked(), 2);
            assert_eq!(terminal_sync_rev.get_untracked(), 0);
            assert_eq!(server_reconnected_rev.get_untracked(), 0);

            let restarted = state.accept_greeting(
                Some(String::from("boot-2")),
                Some("assets-aaa"),
                PROTOCOL_VERSION,
            );
            assert_eq!(restarted, ServerGreeting::Reconnected);
            assert_eq!(state.boot_id(), Some("boot-2"));
            assert_eq!(state.web_assets_hash(), Some("assets-aaa"));
            apply_greeting_revs(restarted, revs);
            assert_eq!(projects_rev.get_untracked(), 3);
            assert_eq!(tabs_rev.get_untracked(), 3);
            assert_eq!(board_rev.get_untracked(), 3);
            assert_eq!(ledger_rev.get_untracked(), 3);
            assert_eq!(catalog_rev.get_untracked(), 3);
            assert_eq!(hostdo_rev.get_untracked(), 3);
            assert_eq!(voice_rev.get_untracked(), 3);
            assert_eq!(schedules_rev.get_untracked(), 3);
            assert_eq!(access_rev.get_untracked(), 3);
            assert_eq!(host_tls_rev.get_untracked(), 3);
            assert_eq!(daemon_rollout_rev.get_untracked(), 3);
            assert_eq!(manager_drafts_rev.get_untracked(), 3);
            assert_eq!(coding_drafts_rev.get_untracked(), 3);
            assert_eq!(board_drafts_rev.get_untracked(), 3);
            assert_eq!(git_prompts_rev.get_untracked(), 3);
            assert_eq!(terminal_sync_rev.get_untracked(), 1);
            assert_eq!(server_reconnected_rev.get_untracked(), 1);

            let second_restart = state.accept_greeting(
                Some(String::from("boot-3")),
                Some("assets-aaa"),
                PROTOCOL_VERSION,
            );
            assert_eq!(second_restart, ServerGreeting::Reconnected);
            assert_eq!(state.boot_id(), Some("boot-3"));
        });
    }

    #[test]
    fn frontend_asset_change_triggers_reload() {
        let mut state = ServerIdentityState::default();
        assert_eq!(
            state.accept_greeting(
                Some(String::from("boot-1")),
                Some("assets-aaa"),
                PROTOCOL_VERSION,
            ),
            ServerGreeting::FirstConnection
        );
        assert_eq!(
            state.accept_greeting(
                Some(String::from("boot-2")),
                Some("assets-bbb"),
                PROTOCOL_VERSION,
            ),
            ServerGreeting::ReloadRequired
        );
        assert_eq!(
            state.accept_greeting(
                Some(String::from("boot-1")),
                Some("assets-bbb"),
                PROTOCOL_VERSION,
            ),
            ServerGreeting::ReloadRequired
        );
    }

    #[test]
    fn protocol_version_change_triggers_reload_even_with_matching_assets() {
        let mut state = ServerIdentityState::default();
        assert_eq!(
            state.accept_greeting(
                Some(String::from("boot-1")),
                Some("assets-aaa"),
                PROTOCOL_VERSION,
            ),
            ServerGreeting::FirstConnection
        );
        assert_eq!(
            state.accept_greeting(
                Some(String::from("boot-1")),
                Some("assets-aaa"),
                PROTOCOL_VERSION + 1,
            ),
            ServerGreeting::ReloadRequired
        );
    }

    #[test]
    fn missing_web_assets_hash_falls_back_to_boot_id_and_component_map() {
        let components =
            ComponentVersions::new().with_known(ComponentKind::WebAssets, "from-components");
        let resolved = effective_web_assets_hash(None, &components);
        assert_eq!(resolved, Some("from-components"));

        let mut legacy = ServerIdentityState::default();
        assert_eq!(
            legacy.accept_greeting(Some(String::from("boot-1")), None, PROTOCOL_VERSION),
            ServerGreeting::FirstConnection
        );
        assert_eq!(
            legacy.accept_greeting(Some(String::from("boot-1")), None, PROTOCOL_VERSION),
            ServerGreeting::Reconnected
        );
        assert_eq!(
            legacy.accept_greeting(Some(String::from("boot-2")), None, PROTOCOL_VERSION),
            ServerGreeting::ReloadRequired
        );
        assert_eq!(
            legacy.accept_greeting(
                Some(String::from("boot-1")),
                Some("assets-new"),
                PROTOCOL_VERSION,
            ),
            ServerGreeting::ReloadRequired
        );
    }
}
