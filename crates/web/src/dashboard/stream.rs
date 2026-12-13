// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;
use std::error::Error;
use std::fmt;
use std::rc::Rc;

use beamshift_contracts::{
    DashboardSnapshot, HostCpuVitals, HostDiskVitals, HostMemoryVitals, HostNetworkVitals,
    HostSystemPill, VitalsHistoryPoint, VitalsSourceWire, VmObservabilityRecord,
    WorkspaceAttentionSummary,
};
use leptos::prelude::*;
use wasm_bindgen::closure::Closure;
use wasm_bindgen::{JsCast, JsValue};
use wasm_bindgen_futures::spawn_local;
use web_sys::{CloseEvent, Event, MessageEvent, WebSocket, Window};

use crate::api::{self, ClientApiError};
use crate::socket::{SocketInitError, same_origin_websocket_url};
use crate::timer::BrowserTimer;

const INITIAL_RETRY_MS: u32 = 500;
const MAX_RETRY_MS: u32 = 10_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum DashboardStreamError {
    MissingWindow,
    SocketUrl(SocketInitError),
    Fetch(ClientApiError),
}

impl fmt::Display for DashboardStreamError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingWindow => formatter.write_str("browser window is unavailable"),
            Self::SocketUrl(err) => err.fmt(formatter),
            Self::Fetch(err) => err.fmt(formatter),
        }
    }
}

impl Error for DashboardStreamError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::MissingWindow => None,
            Self::SocketUrl(err) => Some(err),
            Self::Fetch(err) => Some(err),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum StreamStatus {
    Connecting,
    Live,
    Paused,
    Reconnecting { attempt: u32 },
    Error(DashboardStreamError),
}

#[derive(Clone, Copy)]
pub(super) struct DashboardSignals {
    pub source: RwSignal<VitalsSourceWire>,
    pub system: RwSignal<HostSystemPill>,
    pub cpu: RwSignal<HostCpuVitals>,
    pub memory: RwSignal<HostMemoryVitals>,
    pub network: RwSignal<HostNetworkVitals>,
    pub disk: RwSignal<HostDiskVitals>,
    pub history_capacity: RwSignal<u32>,
    pub history: RwSignal<Vec<VitalsHistoryPoint>>,
    pub attention: RwSignal<WorkspaceAttentionSummary>,
    pub vms: RwSignal<Vec<VmObservabilityRecord>>,
}

impl DashboardSignals {
    fn from_snapshot(snapshot: DashboardSnapshot) -> Self {
        Self {
            source: RwSignal::new(snapshot.vitals.source),
            system: RwSignal::new(snapshot.vitals.system),
            cpu: RwSignal::new(snapshot.vitals.cpu),
            memory: RwSignal::new(snapshot.vitals.memory),
            network: RwSignal::new(snapshot.vitals.network),
            disk: RwSignal::new(snapshot.vitals.disk),
            history_capacity: RwSignal::new(snapshot.vitals.history_capacity),
            history: RwSignal::new(snapshot.vitals.history),
            attention: RwSignal::new(snapshot.attention),
            vms: RwSignal::new(snapshot.vms),
        }
    }

    fn apply(self, next: DashboardSnapshot) {
        self.source
            .maybe_update(|cur| replace_if_changed(cur, next.vitals.source));
        self.system
            .maybe_update(|cur| replace_if_changed(cur, next.vitals.system));
        self.cpu
            .maybe_update(|cur| replace_if_changed(cur, next.vitals.cpu));
        self.memory
            .maybe_update(|cur| replace_if_changed(cur, next.vitals.memory));
        self.network
            .maybe_update(|cur| replace_if_changed(cur, next.vitals.network));
        self.disk
            .maybe_update(|cur| replace_if_changed(cur, next.vitals.disk));
        self.history_capacity
            .maybe_update(|cur| replace_if_changed(cur, next.vitals.history_capacity));
        self.history
            .maybe_update(|cur| replace_if_changed(cur, next.vitals.history));
        self.attention
            .maybe_update(|cur| replace_if_changed(cur, next.attention));
        self.vms
            .maybe_update(|cur| replace_if_changed(cur, next.vms));
    }
}

fn replace_if_changed<T: PartialEq>(slot: &mut T, next: T) -> bool {
    if *slot == next {
        false
    } else {
        *slot = next;
        true
    }
}

#[derive(Clone, Copy)]
pub(super) struct DashboardSink {
    pub owner: StoredValue<Option<Owner>, LocalStorage>,
    pub loaded: RwSignal<Option<DashboardSignals>>,
    pub latest_timestamp_ms: StoredValue<Option<i64>, LocalStorage>,
}

impl DashboardSink {
    pub(super) fn new() -> Self {
        Self {
            owner: StoredValue::new_local(Owner::current()),
            loaded: RwSignal::new(None),
            latest_timestamp_ms: StoredValue::new_local(None),
        }
    }

    pub(super) fn has_snapshot(self) -> bool {
        !self.loaded.is_disposed() && self.loaded.with_untracked(Option::is_some)
    }

    pub(super) fn publish(self, next: DashboardSnapshot) {
        if self.loaded.is_disposed() {
            return;
        }
        let is_stale = self
            .latest_timestamp_ms
            .with_value(|latest| latest.is_some_and(|prev| next.timestamp_ms < prev));
        if is_stale {
            return;
        }
        self.latest_timestamp_ms.set_value(Some(next.timestamp_ms));
        if let Some(existing) = self.loaded.get_untracked() {
            existing.apply(next);
            return;
        }
        let signals = self.owner.with_value(|opt| match opt {
            Some(owner) => owner.with(|| DashboardSignals::from_snapshot(next)),
            None => DashboardSignals::from_snapshot(next),
        });
        self.loaded.set(Some(signals));
    }
}

pub(super) fn refresh_without_socket(
    sink: DashboardSink,
    status: RwSignal<StreamStatus>,
    paused: RwSignal<bool>,
    refreshing: RwSignal<bool>,
    show_toast: Callback<(String, bool)>,
) {
    if refreshing.is_disposed() || refreshing.get_untracked() {
        return;
    }
    refreshing.set(true);
    spawn_local(async move {
        let result = api::fetch_dashboard().await;
        if refreshing.is_disposed() {
            return;
        }
        refreshing.set(false);
        match result {
            Ok(next) => {
                sink.publish(next);
            }
            Err(err) => {
                let is_paused = !paused.is_disposed() && paused.get_untracked();
                let message = err.to_string();
                if !is_paused && !sink.has_snapshot() && !status.is_disposed() {
                    status.set(StreamStatus::Error(DashboardStreamError::Fetch(err)));
                }
                show_toast.run((message, true));
            }
        }
    });
}

#[derive(Clone)]
pub(super) struct DashboardStreamHandle {
    controller: Rc<RefCell<StreamController>>,
}

struct LiveDashboardSocket {
    socket: WebSocket,
    _on_open: Closure<dyn FnMut()>,
    _on_message: Closure<dyn FnMut(MessageEvent)>,
    _on_close: Closure<dyn FnMut(CloseEvent)>,
    _on_error: Closure<dyn FnMut(Event)>,
}

struct StreamController {
    window: Window,
    url: String,
    sink: DashboardSink,
    status: RwSignal<StreamStatus>,
    paused: bool,
    disposed: bool,
    attempts: u32,
    socket_gen: u64,
    active: Option<LiveDashboardSocket>,
    reconnect_timer: BrowserTimer,
}

impl StreamController {
    fn close_active_socket(&mut self) {
        if let Some(live) = self.active.take() {
            live.socket.set_onopen(None);
            live.socket.set_onmessage(None);
            live.socket.set_onclose(None);
            live.socket.set_onerror(None);
            if let Err(err) = live.socket.close() {
                web_sys::console::warn_1(&JsValue::from_str(&format!(
                    "dashboard socket close failed: {err:?}"
                )));
            }
        }
    }
}

impl Drop for StreamController {
    fn drop(&mut self) {
        self.disposed = true;
        self.paused = true;
        self.reconnect_timer.cancel();
        self.close_active_socket();
    }
}

impl DashboardStreamHandle {
    pub(super) fn start(
        sink: DashboardSink,
        status: RwSignal<StreamStatus>,
    ) -> Result<Self, DashboardStreamError> {
        let Some(window) = web_sys::window() else {
            return Err(DashboardStreamError::MissingWindow);
        };
        let url = same_origin_websocket_url(&window, "/ws/dashboard")
            .map_err(DashboardStreamError::SocketUrl)?;

        let controller = Rc::new_cyclic(|weak| {
            RefCell::new(StreamController {
                reconnect_timer: BrowserTimer::new(
                    &window,
                    weak,
                    |ctrl: &mut StreamController| Some(&mut ctrl.reconnect_timer),
                    |controller| Self::from_controller(controller).open_socket(),
                ),
                window,
                url,
                sink,
                status,
                paused: false,
                disposed: false,
                attempts: 0,
                socket_gen: 0,
                active: None,
            })
        });

        let handle = Self { controller };
        handle.fetch_initial();
        handle.open_socket();
        Ok(handle)
    }

    fn from_controller(controller: &Rc<RefCell<StreamController>>) -> Self {
        Self {
            controller: Rc::clone(controller),
        }
    }

    pub(super) fn pause(&self) {
        let mut ctrl = self.controller.borrow_mut();
        if ctrl.disposed {
            return;
        }
        ctrl.paused = true;
        ctrl.attempts = 0;
        ctrl.reconnect_timer.cancel();
        ctrl.close_active_socket();
        let status = ctrl.status;
        drop(ctrl);
        if !status.is_disposed() {
            status.set(StreamStatus::Paused);
        }
    }

    pub(super) fn resume(&self) {
        {
            let mut ctrl = self.controller.borrow_mut();
            if ctrl.disposed {
                return;
            }
            ctrl.paused = false;
            ctrl.attempts = 0;
            ctrl.reconnect_timer.cancel();
            if !ctrl.status.is_disposed() {
                ctrl.status.set(StreamStatus::Connecting);
            }
        }
        self.open_socket();
    }

    pub(super) fn refresh_now(
        &self,
        refreshing: RwSignal<bool>,
        show_toast: Callback<(String, bool)>,
    ) {
        let (sink, status, paused, disposed) = {
            let ctrl = self.controller.borrow();
            (ctrl.sink, ctrl.status, ctrl.paused, ctrl.disposed)
        };
        if disposed || refreshing.get_untracked() {
            return;
        }
        refreshing.set(true);
        let handle = self.clone();
        spawn_local(async move {
            let result = api::fetch_dashboard().await;
            let (still_disposed, still_paused) = {
                let ctrl = handle.controller.borrow();
                (ctrl.disposed, ctrl.paused)
            };
            if still_disposed || refreshing.is_disposed() {
                return;
            }
            refreshing.set(false);
            match result {
                Ok(next) => {
                    sink.publish(next);
                    let need_reconnect =
                        !paused && !still_paused && handle.controller.borrow().active.is_none();
                    if need_reconnect {
                        handle.resume();
                    }
                }
                Err(err) => {
                    let message = err.to_string();
                    if !still_paused && !sink.has_snapshot() && !status.is_disposed() {
                        status.set(StreamStatus::Error(DashboardStreamError::Fetch(err)));
                    }
                    show_toast.run((message, true));
                }
            }
        });
    }

    pub(super) fn close(&self) {
        let mut ctrl = self.controller.borrow_mut();
        ctrl.disposed = true;
        ctrl.paused = true;
        ctrl.reconnect_timer.cancel();
        ctrl.close_active_socket();
    }

    fn fetch_initial(&self) {
        let (sink, status) = {
            let ctrl = self.controller.borrow();
            (ctrl.sink, ctrl.status)
        };
        let handle = self.clone();
        spawn_local(async move {
            let result = api::fetch_dashboard().await;
            let (disposed, paused) = {
                let ctrl = handle.controller.borrow();
                (ctrl.disposed, ctrl.paused)
            };
            if disposed || sink.loaded.is_disposed() {
                return;
            }
            match result {
                Ok(initial) => {
                    sink.publish(initial);
                }
                Err(err) => {
                    if !paused && !sink.has_snapshot() && !status.is_disposed() {
                        status.set(StreamStatus::Error(DashboardStreamError::Fetch(err)));
                    }
                }
            }
        });
    }

    fn open_socket(&self) {
        let (url, status, socket_gen, attempts) = {
            let mut ctrl = self.controller.borrow_mut();
            if ctrl.disposed || ctrl.paused {
                return;
            }
            ctrl.reconnect_timer.cancel();
            ctrl.close_active_socket();
            ctrl.socket_gen = ctrl.socket_gen.wrapping_add(1);
            (
                ctrl.url.clone(),
                ctrl.status,
                ctrl.socket_gen,
                ctrl.attempts,
            )
        };

        if !status.is_disposed() {
            if attempts == 0 {
                status.set(StreamStatus::Connecting);
            } else {
                status.set(StreamStatus::Reconnecting { attempt: attempts });
            }
        }

        let socket = match WebSocket::new(&url) {
            Ok(socket) => socket,
            Err(err) => {
                web_sys::console::warn_1(&JsValue::from_str(&format!(
                    "dashboard websocket creation failed: {err:?}"
                )));
                self.schedule_reconnect();
                return;
            }
        };

        let open_handle = self.clone();
        let on_open = Closure::<dyn FnMut()>::new(move || {
            open_handle.handle_open(socket_gen);
        });

        let msg_handle = self.clone();
        let on_message = Closure::<dyn FnMut(MessageEvent)>::new(move |event: MessageEvent| {
            msg_handle.handle_message(socket_gen, &event);
        });

        let close_handle = self.clone();
        let on_close = Closure::<dyn FnMut(CloseEvent)>::new(move |_event: CloseEvent| {
            close_handle.handle_close(socket_gen);
        });

        let err_handle = self.clone();
        let on_error = Closure::<dyn FnMut(Event)>::new(move |_event: Event| {
            err_handle.handle_error(socket_gen);
        });

        socket.set_onopen(Some(on_open.as_ref().unchecked_ref()));
        socket.set_onmessage(Some(on_message.as_ref().unchecked_ref()));
        socket.set_onclose(Some(on_close.as_ref().unchecked_ref()));
        socket.set_onerror(Some(on_error.as_ref().unchecked_ref()));

        let mut ctrl = self.controller.borrow_mut();
        if ctrl.disposed || ctrl.paused || ctrl.socket_gen != socket_gen {
            socket.set_onopen(None);
            socket.set_onmessage(None);
            socket.set_onclose(None);
            socket.set_onerror(None);
            if let Err(err) = socket.close() {
                web_sys::console::warn_1(&JsValue::from_str(&format!(
                    "dashboard socket close failed: {err:?}"
                )));
            }
            return;
        }
        ctrl.active = Some(LiveDashboardSocket {
            socket,
            _on_open: on_open,
            _on_message: on_message,
            _on_close: on_close,
            _on_error: on_error,
        });
    }

    fn handle_open(&self, socket_gen: u64) {
        let status = {
            let mut ctrl = self.controller.borrow_mut();
            if ctrl.disposed || ctrl.paused || ctrl.socket_gen != socket_gen {
                return;
            }
            ctrl.attempts = 0;
            ctrl.status
        };
        if !status.is_disposed() {
            status.set(StreamStatus::Live);
        }
    }

    fn handle_message(&self, socket_gen: u64, event: &MessageEvent) {
        let (sink, status) = {
            let mut ctrl = self.controller.borrow_mut();
            if ctrl.disposed || ctrl.paused || ctrl.socket_gen != socket_gen {
                return;
            }
            ctrl.attempts = 0;
            (ctrl.sink, ctrl.status)
        };
        let Some(raw) = event.data().as_string() else {
            return;
        };
        match serde_json::from_str::<DashboardSnapshot>(&raw) {
            Ok(parsed) => {
                sink.publish(parsed);
                if !status.is_disposed() {
                    status.set(StreamStatus::Live);
                }
            }
            Err(err) => {
                leptos::logging::warn!("ignoring unreadable dashboard snapshot: {err}");
            }
        }
    }

    fn handle_close(&self, socket_gen: u64) {
        let should_retry = {
            let ctrl = self.controller.borrow();
            !ctrl.disposed && !ctrl.paused && ctrl.socket_gen == socket_gen
        };
        if should_retry {
            self.schedule_reconnect();
        }
    }

    fn handle_error(&self, socket_gen: u64) {
        let should_retry = {
            let ctrl = self.controller.borrow();
            !ctrl.disposed && !ctrl.paused && ctrl.socket_gen == socket_gen
        };
        if should_retry {
            self.schedule_reconnect();
        }
    }

    fn schedule_reconnect(&self) {
        let (status, attempt) = {
            let mut ctrl = self.controller.borrow_mut();
            ctrl.close_active_socket();
            if ctrl.disposed || ctrl.paused || ctrl.reconnect_timer.is_pending() {
                return;
            }
            ctrl.attempts = ctrl.attempts.saturating_add(1);
            let attempt = ctrl.attempts;
            let delay_ms = backoff_ms(&ctrl.window, attempt);
            let delay_i32 = i32::try_from(delay_ms).unwrap_or(i32::MAX);
            if let Err(err) = ctrl.reconnect_timer.arm(delay_i32) {
                web_sys::console::warn_1(&JsValue::from_str(&format!(
                    "dashboard reconnect timer failed: {err:?}"
                )));
            }
            (ctrl.status, attempt)
        };
        if !status.is_disposed() {
            status.set(StreamStatus::Reconnecting { attempt });
        }
    }
}

fn backoff_ms(window: &Window, attempt: u32) -> u32 {
    let shift = attempt.saturating_sub(1).min(5);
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
