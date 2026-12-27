// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};

use axum::Router;
use axum::body::Bytes;
use axum::extract::ws::{Message as AxumWsMessage, WebSocket, WebSocketUpgrade};
use axum::extract::{OriginalUri, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::any;
use beamshift_contracts::{ClientMessage, PROTOCOL_VERSION, ServerMessage};
use futures_util::StreamExt;
use serde::Serialize;
use serde_json::Value;
use tokio::net::TcpListener;
use tokio::sync::watch;
use tokio::task::JoinHandle;
use url::form_urlencoded;

use crate::error::{HarnessError, HarnessResult};
use crate::receipt::{BoundaryRecord, FixtureDeliveryRecord};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum HttpMethod {
    Get,
    Post,
    Put,
    Patch,
    Delete,
    Head,
    Options,
}

impl HttpMethod {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Get => "GET",
            Self::Post => "POST",
            Self::Put => "PUT",
            Self::Patch => "PATCH",
            Self::Delete => "DELETE",
            Self::Head => "HEAD",
            Self::Options => "OPTIONS",
        }
    }

    pub const fn is_write(self) -> bool {
        matches!(self, Self::Post | Self::Put | Self::Patch | Self::Delete)
    }

    pub fn from_axum(method: &Method) -> Option<Self> {
        match *method {
            Method::GET => Some(Self::Get),
            Method::POST => Some(Self::Post),
            Method::PUT => Some(Self::Put),
            Method::PATCH => Some(Self::Patch),
            Method::DELETE => Some(Self::Delete),
            Method::HEAD => Some(Self::Head),
            Method::OPTIONS => Some(Self::Options),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum FixtureProtocol {
    Http(HttpMethod),
    WebSocket,
}

impl FixtureProtocol {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Http(method) => method.as_str(),
            Self::WebSocket => "WS",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FixturePolicy {
    Once,
    Repeat,
    Held,
}

impl FixturePolicy {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Once => "once",
            Self::Repeat => "repeat",
            Self::Held => "held",
        }
    }
}

#[derive(Debug, Clone)]
pub enum FixtureBody {
    Json(Value),
    Bytes { content_type: String, data: Vec<u8> },
}

pub type DynamicResponseFn = Arc<dyn Fn(&BTreeMap<String, Value>) -> Value + Send + Sync>;
pub type WriteMutationFn = Arc<dyn Fn(&Value, &mut BTreeMap<String, Value>) -> Value + Send + Sync>;

#[derive(Clone)]
pub struct ResponseFixture {
    pub key: String,
    pub protocol: FixtureProtocol,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub expected_body: Option<Value>,
    pub status: u16,
    pub policy: FixturePolicy,
    pub exact_count: Option<usize>,
    pub required_read: bool,
    pub response: FixtureBody,
    pub dynamic_read: Option<DynamicResponseFn>,
    pub write_mutation: Option<WriteMutationFn>,
}

impl ResponseFixture {
    pub fn get_json<T: Serialize>(
        key: impl Into<String>,
        path: impl Into<String>,
        policy: FixturePolicy,
        payload: &T,
    ) -> HarnessResult<Self> {
        let value = serde_json::to_value(payload)
            .map_err(|err| HarnessError::json("serialize JSON fixture", err))?;
        Ok(Self {
            key: key.into(),
            protocol: FixtureProtocol::Http(HttpMethod::Get),
            path: path.into(),
            query: Vec::new(),
            expected_body: None,
            status: 200,
            policy,
            exact_count: None,
            required_read: true,
            response: FixtureBody::Json(value),
            dynamic_read: None,
            write_mutation: None,
        })
    }

    pub fn get_bytes(
        key: impl Into<String>,
        path: impl Into<String>,
        content_type: impl Into<String>,
        data: Vec<u8>,
        policy: FixturePolicy,
    ) -> Self {
        Self {
            key: key.into(),
            protocol: FixtureProtocol::Http(HttpMethod::Get),
            path: path.into(),
            query: Vec::new(),
            expected_body: None,
            status: 200,
            policy,
            exact_count: None,
            required_read: true,
            response: FixtureBody::Bytes {
                content_type: content_type.into(),
                data,
            },
            dynamic_read: None,
            write_mutation: None,
        }
    }

    pub fn held_ws(key: impl Into<String>, path: impl Into<String>) -> Self {
        Self {
            key: key.into(),
            protocol: FixtureProtocol::WebSocket,
            path: path.into(),
            query: Vec::new(),
            expected_body: None,
            status: 101,
            policy: FixturePolicy::Held,
            exact_count: None,
            required_read: true,
            response: FixtureBody::Json(Value::Null),
            dynamic_read: None,
            write_mutation: None,
        }
    }

    pub fn write_json<Req: Serialize, Resp: Serialize>(
        key: impl Into<String>,
        method: HttpMethod,
        path: impl Into<String>,
        expected_body: &Req,
        response: &Resp,
        policy: FixturePolicy,
    ) -> HarnessResult<Self> {
        if !method.is_write() {
            return Err(HarnessError::fixture(format!(
                "write_json fixture must use a write HTTP method, got {}",
                method.as_str()
            )));
        }
        let expected = serde_json::to_value(expected_body)
            .map_err(|err| HarnessError::json("serialize expected write body", err))?;
        let resp = serde_json::to_value(response)
            .map_err(|err| HarnessError::json("serialize write response", err))?;
        Ok(Self {
            key: key.into(),
            protocol: FixtureProtocol::Http(method),
            path: path.into(),
            query: Vec::new(),
            expected_body: Some(expected),
            status: 200,
            policy,
            exact_count: None,
            required_read: false,
            response: FixtureBody::Json(resp),
            dynamic_read: None,
            write_mutation: None,
        })
    }

    pub fn with_query(mut self, pairs: &[(&str, &str)]) -> Self {
        self.query = pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect();
        self.query.sort();
        self
    }

    pub fn with_optional(mut self) -> Self {
        self.required_read = false;
        self
    }

    pub fn with_exact_count(mut self, count: usize) -> Self {
        self.exact_count = Some(count);
        self
    }

    pub fn with_status(mut self, status: u16) -> Self {
        self.status = status;
        self
    }

    pub fn with_dynamic_read(mut self, handler: DynamicResponseFn) -> Self {
        self.dynamic_read = Some(handler);
        self
    }

    pub fn with_write_mutation(mut self, handler: WriteMutationFn) -> Self {
        self.write_mutation = Some(handler);
        self
    }

    fn validate(&self) -> HarnessResult<()> {
        if self.key.trim().is_empty() {
            return Err(HarnessError::fixture("fixture key must not be empty"));
        }
        if !self.path.starts_with('/') {
            return Err(HarnessError::fixture(format!(
                "fixture {:?} path {:?} must start with '/'",
                self.key, self.path
            )));
        }
        if StatusCode::from_u16(self.status).is_err() {
            return Err(HarnessError::fixture(format!(
                "fixture {:?} has invalid HTTP status code {}",
                self.key, self.status
            )));
        }
        if let FixtureBody::Bytes { content_type, .. } = &self.response
            && HeaderValue::from_str(content_type).is_err()
        {
            return Err(HarnessError::fixture(format!(
                "fixture {:?} has invalid content-type header {content_type:?}",
                self.key
            )));
        }
        Ok(())
    }
}

pub struct FixtureSet {
    pub projection_version: u32,
    pub provenance: String,
    pub fixtures: Vec<ResponseFixture>,
    pub initial_state: BTreeMap<String, Value>,
}

impl FixtureSet {
    pub fn validate(&self) -> HarnessResult<()> {
        let mut seen_keys = BTreeSet::new();
        for (idx, fixture) in self.fixtures.iter().enumerate() {
            fixture.validate()?;
            if !seen_keys.insert(fixture.key.as_str()) {
                return Err(HarnessError::fixture(format!(
                    "duplicate fixture key {:?}",
                    fixture.key
                )));
            }
            for other in self.fixtures.iter().skip(idx + 1) {
                if fixtures_overlap(fixture, other) {
                    return Err(HarnessError::fixture(format!(
                        "overlapping fixtures {:?} and {:?} both match {} {}",
                        fixture.key,
                        other.key,
                        fixture.protocol.as_str(),
                        fixture.path
                    )));
                }
            }
        }
        Ok(())
    }

    pub fn digest(&self) -> HarnessResult<String> {
        let mut summary = Vec::with_capacity(self.fixtures.len());
        for f in &self.fixtures {
            let body_summary = match &f.response {
                FixtureBody::Json(v) => v.clone(),
                FixtureBody::Bytes { content_type, data } => serde_json::json!({
                    "content_type": content_type,
                    "sha256": crate::env::sha256_bytes(data),
                    "len": data.len(),
                }),
            };
            summary.push(serde_json::json!({
                "key": f.key,
                "protocol": f.protocol.as_str(),
                "path": f.path,
                "query": f.query,
                "expected_body": f.expected_body,
                "status": f.status,
                "policy": f.policy.as_str(),
                "exact_count": f.exact_count,
                "required_read": f.required_read,
                "response": body_summary,
            }));
        }
        crate::env::sha256_json(&serde_json::json!({
            "projection_version": self.projection_version,
            "provenance": self.provenance,
            "fixtures": summary,
            "initial_state": self.initial_state,
        }))
    }
}

fn fixtures_overlap(a: &ResponseFixture, b: &ResponseFixture) -> bool {
    if a.protocol != b.protocol || a.path != b.path || a.query != b.query {
        return false;
    }
    match (&a.expected_body, &b.expected_body) {
        (None, _) | (_, None) => true,
        (Some(ea), Some(eb)) => ea == eb,
    }
}

pub fn normalize_query(raw_query: Option<&str>) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = raw_query
        .map(|q| {
            form_urlencoded::parse(q.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        })
        .unwrap_or_default();
    pairs.sort();
    pairs
}

struct FixtureSlot {
    fixture: ResponseFixture,
    matched_count: usize,
    delivered_count: usize,
}

struct BoundaryState {
    variant: String,
    slots: Vec<FixtureSlot>,
    stored_state: BTreeMap<String, Value>,
    failures: Vec<String>,
    pending_local_assets: Vec<String>,
    ws_client_messages: Vec<(String, String)>,
    closed: bool,
}

#[derive(Clone)]
struct ServerAppState {
    web_dist: PathBuf,
    fonts_dir: PathBuf,
    boundary: Arc<Mutex<BoundaryState>>,
    shutdown_rx: watch::Receiver<bool>,
}

#[derive(Clone)]
pub struct BoundaryHandle {
    boundary: Arc<Mutex<BoundaryState>>,
}

impl BoundaryHandle {
    fn lock_state(&self) -> HarnessResult<std::sync::MutexGuard<'_, BoundaryState>> {
        self.boundary
            .lock()
            .map_err(|_| HarnessError::poisoned("data boundary mutex poisoned"))
    }

    pub fn record_external_failure(&self, message: String) -> HarnessResult<()> {
        let mut guard = self.lock_state()?;
        if !guard.closed {
            guard.failures.push(message);
        }
        Ok(())
    }

    pub fn expected_failing_fixtures(&self) -> HarnessResult<Vec<(String, u16)>> {
        let guard = self.lock_state()?;
        Ok(guard
            .slots
            .iter()
            .filter(|slot| slot.fixture.status >= 400)
            .map(|slot| (slot.fixture.path.clone(), slot.fixture.status))
            .collect())
    }

    pub fn ws_client_messages(&self) -> HarnessResult<Vec<(String, String)>> {
        let guard = self.lock_state()?;
        Ok(guard.ws_client_messages.clone())
    }

    pub fn verify_checkpoint_delivery(&self) -> HarnessResult<()> {
        let guard = self.lock_state()?;
        let mut errors = Vec::new();
        for f in &guard.failures {
            errors.push(f.clone());
        }
        for pending in &guard.pending_local_assets {
            errors.push(format!("local asset still pending or missing: {pending}"));
        }
        for slot in &guard.slots {
            if slot.fixture.required_read
                && slot.fixture.policy != FixturePolicy::Held
                && slot.delivered_count == 0
            {
                errors.push(format!(
                    "required fixture {:?} ({} {}) was never delivered; supply the consumer of this response and wait for it before capturing",
                    slot.fixture.key,
                    slot.fixture.protocol.as_str(),
                    slot.fixture.path
                ));
            }
            if slot.fixture.required_read
                && slot.fixture.policy == FixturePolicy::Held
                && slot.matched_count == 0
            {
                errors.push(format!(
                    "required held fixture {:?} ({} {}) was never requested; supply the consumer before capturing",
                    slot.fixture.key,
                    slot.fixture.protocol.as_str(),
                    slot.fixture.path
                ));
            }
            if slot.fixture.status >= 400 && slot.delivered_count == 0 {
                errors.push(format!(
                    "declared failing fixture {:?} ({} {} status {}) never occurred",
                    slot.fixture.key,
                    slot.fixture.protocol.as_str(),
                    slot.fixture.path,
                    slot.fixture.status
                ));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(HarnessError::boundary(errors.join(" | ")))
        }
    }

    pub fn verify_variant_end(&self) -> HarnessResult<()> {
        let guard = self.lock_state()?;
        let mut errors = Vec::new();
        for f in &guard.failures {
            errors.push(f.clone());
        }
        for slot in &guard.slots {
            if let Some(expected) = slot.fixture.exact_count {
                let observed = if slot.fixture.policy == FixturePolicy::Held {
                    slot.matched_count
                } else {
                    slot.delivered_count
                };
                if observed != expected {
                    errors.push(format!(
                        "fixture {:?} expected exact count {expected}, observed {observed}; run all interactions or reloads defined in the scene",
                        slot.fixture.key
                    ));
                }
            } else if slot.fixture.policy == FixturePolicy::Once
                && slot.fixture.required_read
                && slot.delivered_count != 1
            {
                errors.push(format!(
                    "once fixture {:?} expected delivery count 1, observed {}; run the interactions defined in the scene",
                    slot.fixture.key, slot.delivered_count
                ));
            }
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(HarnessError::boundary(errors.join(" | ")))
        }
    }

    pub fn mark_closed(&self) -> HarnessResult<()> {
        let mut guard = self.lock_state()?;
        guard.closed = true;
        Ok(())
    }

    pub fn snapshot_record(&self) -> HarnessResult<BoundaryRecord> {
        let guard = self.lock_state()?;
        Ok(BoundaryRecord {
            variant: guard.variant.clone(),
            required_keys: guard
                .slots
                .iter()
                .filter(|s| s.fixture.required_read)
                .map(|s| s.fixture.key.clone())
                .collect(),
            deliveries: guard
                .slots
                .iter()
                .map(|s| FixtureDeliveryRecord {
                    key: s.fixture.key.clone(),
                    method: s.fixture.protocol.as_str().to_owned(),
                    path: s.fixture.path.clone(),
                    policy: s.fixture.policy.as_str().to_owned(),
                    matched_count: s.matched_count,
                    delivered_count: s.delivered_count,
                    expected_count: s.fixture.exact_count,
                    expected_status: s.fixture.status,
                })
                .collect(),
            held_keys: guard
                .slots
                .iter()
                .filter(|s| s.fixture.policy == FixturePolicy::Held)
                .map(|s| s.fixture.key.clone())
                .collect(),
            failures: guard.failures.clone(),
            pending_local_assets: guard.pending_local_assets.clone(),
        })
    }
}

pub struct LoopbackServer {
    pub port: u16,
    pub origin: String,
    pub boundary: BoundaryHandle,
    shutdown_tx: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl LoopbackServer {
    pub async fn start(
        web_dist: PathBuf,
        fonts_dir: PathBuf,
        variant: String,
        fixtures: FixtureSet,
        requested_port: Option<u16>,
    ) -> HarnessResult<Self> {
        fixtures.validate()?;

        let bind_port = requested_port.unwrap_or(0);
        let addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), bind_port);
        let listener = TcpListener::bind(addr).await.map_err(|err| {
            HarnessError::io(
                format!("bind loopback server on 127.0.0.1:{bind_port}"),
                err,
            )
        })?;
        let actual_port = listener
            .local_addr()
            .map_err(|err| HarnessError::io("read loopback server local_addr", err))?
            .port();

        let slots = fixtures
            .fixtures
            .into_iter()
            .map(|fixture| FixtureSlot {
                fixture,
                matched_count: 0,
                delivered_count: 0,
            })
            .collect();

        let boundary_arc = Arc::new(Mutex::new(BoundaryState {
            variant,
            slots,
            stored_state: fixtures.initial_state,
            failures: Vec::new(),
            pending_local_assets: Vec::new(),
            ws_client_messages: Vec::new(),
            closed: false,
        }));

        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let mut serve_shutdown_rx = shutdown_rx.clone();

        let state = ServerAppState {
            web_dist,
            fonts_dir,
            boundary: Arc::clone(&boundary_arc),
            shutdown_rx,
        };

        let router = Router::new()
            .route("/ws", any(handle_ws))
            .route("/ws/dashboard", any(handle_ws))
            .fallback(any(handle_http))
            .with_state(state);

        let task = tokio::spawn(async move {
            let serve = axum::serve(listener, router).with_graceful_shutdown(async move {
                while !*serve_shutdown_rx.borrow_and_update() {
                    if serve_shutdown_rx.changed().await.is_err() {
                        break;
                    }
                }
            });
            if let Err(err) = serve.await {
                eprintln!("loopback server exited with error: {err}");
            }
        });

        Ok(Self {
            port: actual_port,
            origin: format!("http://127.0.0.1:{actual_port}"),
            boundary: BoundaryHandle {
                boundary: boundary_arc,
            },
            shutdown_tx,
            task,
        })
    }

    pub async fn shutdown(self) {
        if let Err(err) = self.boundary.mark_closed() {
            eprintln!("boundary close warning: {err}");
        }
        if self.shutdown_tx.send(true).is_err() {
            eprintln!("loopback server already stopped");
        }
        if let Err(err) = self.task.await {
            eprintln!("loopback server task join error: {err}");
        }
    }
}

async fn wait_for_shutdown(rx: &mut watch::Receiver<bool>) {
    while !*rx.borrow_and_update() {
        if rx.changed().await.is_err() {
            break;
        }
    }
}

async fn handle_ws(
    State(state): State<ServerAppState>,
    OriginalUri(uri): OriginalUri,
    ws: WebSocketUpgrade,
) -> Response {
    let path = uri.path().to_owned();
    let matched = {
        let Ok(mut guard) = state.boundary.lock() else {
            return (StatusCode::INTERNAL_SERVER_ERROR, "boundary mutex poisoned").into_response();
        };
        if guard.closed {
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
        let matches: Vec<usize> = guard
            .slots
            .iter()
            .enumerate()
            .filter(|(_, s)| {
                s.fixture.protocol == FixtureProtocol::WebSocket && s.fixture.path == path
            })
            .map(|(i, _)| i)
            .collect();
        match matches.as_slice() {
            [idx] => {
                let slot = &mut guard.slots[*idx];
                slot.matched_count += 1;
                slot.delivered_count += 1;
                true
            }
            [] => {
                guard.failures.push(format!(
                    "unexpected WebSocket connection WS {path}; declare a Held WS fixture if this consumer is expected"
                ));
                false
            }
            _ => {
                guard.failures.push(format!(
                    "ambiguous overlapping WebSocket fixtures matched WS {path}"
                ));
                false
            }
        }
    };

    if !matched {
        return (StatusCode::FORBIDDEN, "unexpected websocket").into_response();
    }

    let boundary = Arc::clone(&state.boundary);
    let shutdown_rx = state.shutdown_rx.clone();
    ws.on_upgrade(move |socket| hold_ws_connection(socket, path, boundary, shutdown_rx))
}

async fn hold_ws_connection(
    mut socket: WebSocket,
    path: String,
    boundary: Arc<Mutex<BoundaryState>>,
    mut shutdown_rx: watch::Receiver<bool>,
) {
    if path == "/ws" {
        let hello = ServerMessage::Hello {
            server_version: String::from("0.1.0-vh"),
            protocol_version: PROTOCOL_VERSION,
            schema_version: 1,
            boot_id: Some(String::from("vh-boot-deterministic")),
            web_assets_hash: Some(String::from("vh-web-assets-deterministic")),
            components: beamshift_contracts::ComponentVersions::new().with_known(
                beamshift_contracts::ComponentKind::WebAssets,
                "vh-web-assets-deterministic",
            ),
            realtime_sync: false,
        };
        match serde_json::to_string(&hello) {
            Ok(text) => {
                if let Err(err) = socket.send(AxumWsMessage::Text(text.into())).await {
                    eprintln!("ws hello send failed on {path}: {err}");
                    return;
                }
            }
            Err(err) => {
                if let Ok(mut guard) = boundary.lock()
                    && !guard.closed
                {
                    guard
                        .failures
                        .push(format!("failed to serialize WS Hello on {path}: {err}"));
                }
                return;
            }
        }
    }
    loop {
        tokio::select! {
            () = wait_for_shutdown(&mut shutdown_rx) => {
                break;
            }
            maybe_msg = socket.next() => {
                let Some(msg) = maybe_msg else {
                    break;
                };
                match msg {
                    Ok(AxumWsMessage::Text(text)) => {
                        let raw = text.to_string();
                        if let Ok(mut guard) = boundary.lock()
                            && !guard.closed
                        {
                            guard.ws_client_messages.push((path.clone(), raw.clone()));
                        }
                        if let Ok(ClientMessage::Ping { seq }) =
                            serde_json::from_str::<ClientMessage>(&raw)
                        {
                            match serde_json::to_string(&ServerMessage::Pong { seq }) {
                                Ok(pong) => {
                                    if let Err(err) = socket.send(AxumWsMessage::Text(pong.into())).await {
                                        eprintln!("ws pong send failed on {path}: {err}");
                                        break;
                                    }
                                }
                                Err(err) => {
                                    if let Ok(mut guard) = boundary.lock()
                                        && !guard.closed
                                    {
                                        guard.failures.push(format!(
                                            "failed to serialize WS Pong on {path}: {err}"
                                        ));
                                    }
                                    break;
                                }
                            }
                        }
                    }
                    Ok(AxumWsMessage::Close(_)) | Err(_) => break,
                    Ok(_) => {}
                }
            }
        }
    }
}

async fn handle_http(
    State(state): State<ServerAppState>,
    method: Method,
    OriginalUri(uri): OriginalUri,
    body: Bytes,
) -> Response {
    let path = uri.path();
    let query = normalize_query(uri.query());

    if path.starts_with("/api/") || path == "/health" {
        return handle_api_request(&state, &method, path, &query, &body).await;
    }

    if method == Method::GET {
        if path == "/favicon.ico" {
            return StatusCode::NO_CONTENT.into_response();
        }
        if let Some(font_name) = path.strip_prefix("/assets/fonts/") {
            return serve_static_file(&state, &state.fonts_dir, font_name, path);
        }
        if let Some(asset_name) = path.strip_prefix("/assets/") {
            return serve_static_file(&state, &state.web_dist, asset_name, path);
        }
        if path == "/"
            || path.starts_with("/p/")
            || path.starts_with("/scratch/")
            || path.starts_with("/projects/")
        {
            return serve_static_file(&state, &state.web_dist, "index.html", path);
        }
    }

    if let Ok(mut guard) = state.boundary.lock()
        && !guard.closed
    {
        guard.failures.push(format!(
            "unexpected local request {} {}; add a fixture or fix the route",
            method.as_str(),
            path
        ));
    }
    (StatusCode::NOT_FOUND, "unexpected local request").into_response()
}

fn validate_relative_asset_path(relative: &str) -> Result<PathBuf, &'static str> {
    if relative.is_empty() {
        return Err("empty asset path");
    }
    if relative.starts_with('/') || relative.contains('\\') || relative.contains('\0') {
        return Err("disallowed character or leading slash in asset path");
    }
    let mut clean = PathBuf::new();
    for component in Path::new(relative).components() {
        match component {
            Component::Normal(seg) => clean.push(seg),
            Component::CurDir
            | Component::ParentDir
            | Component::RootDir
            | Component::Prefix(_) => {
                return Err("non-normal path component in asset path");
            }
        }
    }
    if clean.as_os_str().is_empty() {
        return Err("empty normalized asset path");
    }
    Ok(clean)
}

fn insert_unique_header(headers: &mut HeaderMap, name: header::HeaderName, val: HeaderValue) {
    if headers.insert(name, val).is_some() {
        eprintln!("duplicate header overwritten in loopback server response");
    }
}

fn serve_static_file(
    state: &ServerAppState,
    base_dir: &Path,
    relative: &str,
    request_path: &str,
) -> Response {
    let clean_rel = match validate_relative_asset_path(relative) {
        Ok(rel) => rel,
        Err(reason) => {
            if let Ok(mut guard) = state.boundary.lock()
                && !guard.closed
            {
                guard.failures.push(format!(
                    "rejected invalid static asset path {request_path:?}: {reason}"
                ));
            }
            return (StatusCode::BAD_REQUEST, "invalid asset path").into_response();
        }
    };

    let Ok(canon_base) = fs::canonicalize(base_dir) else {
        if let Ok(mut guard) = state.boundary.lock()
            && !guard.closed
        {
            guard.failures.push(format!(
                "static asset base directory unreadable for {request_path}"
            ));
        }
        return (
            StatusCode::INTERNAL_SERVER_ERROR,
            "asset base directory unavailable",
        )
            .into_response();
    };

    let candidate = canon_base.join(&clean_rel);
    let Ok(canon_target) = fs::canonicalize(&candidate) else {
        if let Ok(mut guard) = state.boundary.lock()
            && !guard.closed
        {
            guard.pending_local_assets.push(request_path.to_owned());
            guard
                .failures
                .push(format!("missing local static asset GET {request_path}"));
        }
        return (StatusCode::NOT_FOUND, format!("missing asset {relative}")).into_response();
    };

    if !canon_target.starts_with(&canon_base) {
        if let Ok(mut guard) = state.boundary.lock()
            && !guard.closed
        {
            guard.failures.push(format!(
                "blocked path traversal outside static root for GET {request_path}"
            ));
        }
        return (StatusCode::FORBIDDEN, "asset path escapes root").into_response();
    }

    let Ok(bytes) = fs::read(&canon_target) else {
        if let Ok(mut guard) = state.boundary.lock()
            && !guard.closed
        {
            guard.pending_local_assets.push(request_path.to_owned());
            guard
                .failures
                .push(format!("unreadable local static asset GET {request_path}"));
        }
        return (StatusCode::NOT_FOUND, format!("missing asset {relative}")).into_response();
    };

    let content_type = match clean_rel.extension().and_then(|ext| ext.to_str()) {
        Some("html") => "text/html; charset=utf-8",
        Some("css") => "text/css; charset=utf-8",
        Some("js") => "application/javascript; charset=utf-8",
        Some("wasm") => "application/wasm",
        Some("svg") => "image/svg+xml",
        Some("woff2") => "font/woff2",
        Some("png") => "image/png",
        _ => "application/octet-stream",
    };
    let mut headers = HeaderMap::new();
    if let Ok(val) = HeaderValue::from_str(content_type) {
        insert_unique_header(&mut headers, header::CONTENT_TYPE, val);
    }
    insert_unique_header(
        &mut headers,
        header::CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    (StatusCode::OK, headers, bytes).into_response()
}

fn format_unmatched_request_error(
    slots: &[FixtureSlot],
    method: HttpMethod,
    path: &str,
    query: &[(String, String)],
) -> String {
    let target_protocol = FixtureProtocol::Http(method);
    let same_path_keys: Vec<(String, String)> = slots
        .iter()
        .filter(|s| s.fixture.path == path)
        .map(|s| {
            let reason = if s.fixture.protocol != target_protocol {
                format!(
                    "method mismatch (expected {}, got {})",
                    s.fixture.protocol.as_str(),
                    method.as_str()
                )
            } else if s.fixture.query != query {
                format!(
                    "query mismatch (expected {:?}, got {query:?})",
                    s.fixture.query
                )
            } else {
                String::from("request body mismatch")
            };
            (s.fixture.key.clone(), reason)
        })
        .collect();

    if same_path_keys.is_empty() {
        format!(
            "unmatched data request {} {path} query={query:?}; declare exact method, path, and query in the scene fixture set",
            method.as_str()
        )
    } else {
        let details: Vec<String> = same_path_keys
            .into_iter()
            .map(|(k, r)| format!("fixture {k:?}: {r}"))
            .collect();
        format!(
            "data request {} {path} did not match declared fixture(s): {}",
            method.as_str(),
            details.join("; ")
        )
    }
}

enum ApiMatchOutcome {
    Response(Response),
    HoldUntilShutdown,
}

async fn handle_api_request(
    state: &ServerAppState,
    raw_method: &Method,
    path: &str,
    query: &[(String, String)],
    body: &Bytes,
) -> Response {
    let outcome = resolve_api_match(state, raw_method, path, query, body);
    match outcome {
        ApiMatchOutcome::Response(resp) => resp,
        ApiMatchOutcome::HoldUntilShutdown => {
            let mut rx = state.shutdown_rx.clone();
            wait_for_shutdown(&mut rx).await;
            (StatusCode::SERVICE_UNAVAILABLE, "held fixture closed").into_response()
        }
    }
}

fn render_matched_slot(
    guard: &mut BoundaryState,
    idx: usize,
    parsed_write_body: Option<Value>,
) -> ApiMatchOutcome {
    guard.slots[idx].matched_count += 1;
    if guard.slots[idx].fixture.policy == FixturePolicy::Held {
        return ApiMatchOutcome::HoldUntilShutdown;
    }

    guard.slots[idx].delivered_count += 1;

    let Ok(status) = StatusCode::from_u16(guard.slots[idx].fixture.status) else {
        let key = guard.slots[idx].fixture.key.clone();
        let bad_status = guard.slots[idx].fixture.status;
        guard.failures.push(format!(
            "fixture {key:?} has invalid HTTP status code {bad_status}"
        ));
        return ApiMatchOutcome::Response(
            (StatusCode::INTERNAL_SERVER_ERROR, "invalid fixture status").into_response(),
        );
    };

    if let Some(mutator) = guard.slots[idx].fixture.write_mutation.clone() {
        let req_val = parsed_write_body.unwrap_or(Value::Null);
        let resp_val = mutator(&req_val, &mut guard.stored_state);
        return ApiMatchOutcome::Response(json_response(status, &resp_val, guard));
    }

    if let Some(reader) = guard.slots[idx].fixture.dynamic_read.clone() {
        let resp_val = reader(&guard.stored_state);
        return ApiMatchOutcome::Response(json_response(status, &resp_val, guard));
    }

    match &guard.slots[idx].fixture.response {
        FixtureBody::Json(val) => {
            let cloned = val.clone();
            ApiMatchOutcome::Response(json_response(status, &cloned, guard))
        }
        FixtureBody::Bytes { content_type, data } => {
            let Ok(ct_val) = HeaderValue::from_str(content_type) else {
                let key = guard.slots[idx].fixture.key.clone();
                let bad_ct = content_type.clone();
                guard.failures.push(format!(
                    "fixture {key:?} has invalid content-type header {bad_ct:?}"
                ));
                return ApiMatchOutcome::Response(
                    (
                        StatusCode::INTERNAL_SERVER_ERROR,
                        "invalid fixture content-type",
                    )
                        .into_response(),
                );
            };
            let mut headers = HeaderMap::new();
            insert_unique_header(&mut headers, header::CONTENT_TYPE, ct_val);
            insert_unique_header(
                &mut headers,
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            ApiMatchOutcome::Response((status, headers, data.clone()).into_response())
        }
    }
}

fn parse_api_request_body(
    guard: &mut BoundaryState,
    method: HttpMethod,
    path: &str,
    body: &Bytes,
) -> Result<Option<Value>, (StatusCode, &'static str)> {
    if !method.is_write() && !body.is_empty() {
        guard.failures.push(format!(
            "unexpected non-empty request body on {} {path} ({} bytes)",
            method.as_str(),
            body.len()
        ));
        return Err((
            StatusCode::BAD_REQUEST,
            "unexpected request body on read method",
        ));
    }
    if method.is_write() && !body.is_empty() {
        match serde_json::from_slice::<Value>(body) {
            Ok(v) => Ok(Some(v)),
            Err(err) => {
                guard.failures.push(format!(
                    "write request {} {path} had invalid JSON body: {err}",
                    method.as_str()
                ));
                Err((StatusCode::BAD_REQUEST, "invalid JSON write body"))
            }
        }
    } else {
        Ok(None)
    }
}

fn resolve_api_match(
    state: &ServerAppState,
    raw_method: &Method,
    path: &str,
    query: &[(String, String)],
    body: &Bytes,
) -> ApiMatchOutcome {
    let Ok(mut guard) = state.boundary.lock() else {
        return ApiMatchOutcome::Response(
            (StatusCode::INTERNAL_SERVER_ERROR, "boundary lock failed").into_response(),
        );
    };
    if guard.closed {
        return ApiMatchOutcome::Response(
            (StatusCode::SERVICE_UNAVAILABLE, "boundary closed").into_response(),
        );
    }

    let Some(method) = HttpMethod::from_axum(raw_method) else {
        guard.failures.push(format!(
            "unsupported HTTP method {} for {path}",
            raw_method.as_str()
        ));
        return ApiMatchOutcome::Response(
            (StatusCode::METHOD_NOT_ALLOWED, "unsupported HTTP method").into_response(),
        );
    };

    let parsed_write_body = match parse_api_request_body(&mut guard, method, path, body) {
        Ok(v) => v,
        Err(resp) => return ApiMatchOutcome::Response(resp.into_response()),
    };

    let target_protocol = FixtureProtocol::Http(method);
    let matches: Vec<usize> = guard
        .slots
        .iter()
        .enumerate()
        .filter(|(_, slot)| {
            slot.fixture.protocol == target_protocol
                && slot.fixture.path == path
                && slot.fixture.query == query
                && (slot.fixture.expected_body.is_none()
                    || slot.fixture.expected_body == parsed_write_body)
        })
        .map(|(idx, _)| idx)
        .collect();

    let idx = match matches.as_slice() {
        [single] => *single,
        [] => {
            let msg = format_unmatched_request_error(&guard.slots, method, path, query);
            guard.failures.push(msg);
            return ApiMatchOutcome::Response(
                (StatusCode::FORBIDDEN, "unmatched fixture").into_response(),
            );
        }
        many => {
            let keys: Vec<String> = many
                .iter()
                .map(|&i| guard.slots[i].fixture.key.clone())
                .collect();
            guard.failures.push(format!(
                "ambiguous overlapping fixtures matched {} {path}: {}",
                method.as_str(),
                keys.join(", ")
            ));
            return ApiMatchOutcome::Response(
                (StatusCode::INTERNAL_SERVER_ERROR, "overlapping fixtures").into_response(),
            );
        }
    };

    let max_allowed = if let Some(exact) = guard.slots[idx].fixture.exact_count {
        Some(exact)
    } else if guard.slots[idx].fixture.policy == FixturePolicy::Once {
        Some(1)
    } else {
        None
    };

    if let Some(limit) = max_allowed
        && guard.slots[idx].matched_count >= limit
    {
        let key = guard.slots[idx].fixture.key.clone();
        guard.failures.push(format!(
            "exhausted fixture {key:?} ({} {path}) after {limit} delivery/deliveries",
            method.as_str()
        ));
        return ApiMatchOutcome::Response(
            (StatusCode::TOO_MANY_REQUESTS, "exhausted fixture").into_response(),
        );
    }

    render_matched_slot(&mut guard, idx, parsed_write_body)
}

fn json_response(status: StatusCode, value: &Value, guard: &mut BoundaryState) -> Response {
    match serde_json::to_vec(value) {
        Ok(bytes) => {
            let mut headers = HeaderMap::new();
            insert_unique_header(
                &mut headers,
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            );
            insert_unique_header(
                &mut headers,
                header::CACHE_CONTROL,
                HeaderValue::from_static("no-store"),
            );
            (status, headers, bytes).into_response()
        }
        Err(err) => {
            guard
                .failures
                .push(format!("failed to serialize fixture JSON response: {err}"));
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                "fixture JSON serialization failed",
            )
                .into_response()
        }
    }
}
