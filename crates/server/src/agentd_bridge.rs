// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, HashMap};
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::hint::black_box;
use std::io;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex as StdMutex, MutexGuard, PoisonError};
use std::time::Duration;

use axum::extract::State;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::http::header::AUTHORIZATION;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentErrorCode, AgentdClientConfig, AgentdToHost, DiscoveredHarness,
    HarnessDiscoveryError, HarnessTurnEvent, HostToAgentd,
};
use beamshift_contracts::ManagerHarnessId;
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::{CatalogModel, ManagerCatalogStore};
use beamshift_store::{SqliteStore, StoreError};
use futures_util::{SinkExt, StreamExt};
use tokio::process::Command;
use tokio::sync::{Mutex as AsyncMutex, mpsc, oneshot};
use tokio::task;
use tokio::time::timeout;
use tracing::{debug, info, warn};
use uuid::Uuid;

use crate::manager_catalog::{harness_to_stored, wire_to_effort};
use crate::private_files::{PreviousAccess, create_private_dir, write_private_file_atomic};
use crate::routes::ServerContext;

const AGENTD_BINARY_NAME: &str = "beamshift-agentd";
const VM_AGENTD_CONFIG_FILE_NAME: &str = "beamshift-agentd.json";
const TOKEN_BYTES: usize = 32;
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const DISCOVERY_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Debug)]
pub enum AgentdBridgeError {
    CreateRuntimeDir {
        path: PathBuf,
        source: io::Error,
    },
    RandomToken {
        source: getrandom::Error,
    },
    EncodeConfig {
        source: serde_json::Error,
    },
    WriteConfig {
        path: PathBuf,
        source: io::Error,
    },
    NoAgentdAvailable,
    ConnectionClosed,
    CommandFailed {
        code: AgentErrorCode,
        message: String,
    },
    UnexpectedReply,
    TimedOut,
    SpawnLocal {
        path: PathBuf,
        source: io::Error,
    },
    LocalFailed {
        status: Option<i32>,
        stderr: String,
    },
    DecodeLocalOutput {
        source: serde_json::Error,
    },
    Store(StoreError),
    StorageTaskFailed,
}

impl fmt::Display for AgentdBridgeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRuntimeDir { path, .. } => {
                write!(
                    formatter,
                    "failed to create agentd runtime directory {}",
                    path.display()
                )
            }
            Self::RandomToken { .. } => formatter.write_str("failed to generate agentd token"),
            Self::EncodeConfig { .. } => {
                formatter.write_str("failed to encode agentd client config")
            }
            Self::WriteConfig { path, .. } => {
                write!(
                    formatter,
                    "failed to write agentd client config {}",
                    path.display()
                )
            }
            Self::NoAgentdAvailable => {
                formatter.write_str("no connected VM agentd or local beamshift-agentd binary found")
            }
            Self::ConnectionClosed => formatter.write_str("agentd websocket connection closed"),
            Self::CommandFailed { code, message } => {
                write!(formatter, "agentd command failed ({code:?}): {message}")
            }
            Self::UnexpectedReply => formatter.write_str("agentd returned an unexpected reply"),
            Self::TimedOut => formatter.write_str("agentd request timed out"),
            Self::SpawnLocal { path, .. } => {
                write!(
                    formatter,
                    "failed to spawn local agentd binary {}",
                    path.display()
                )
            }
            Self::LocalFailed { status, stderr } => {
                write!(
                    formatter,
                    "local agentd discover exited with status {status:?}: {stderr}"
                )
            }
            Self::DecodeLocalOutput { .. } => {
                formatter.write_str("failed to decode local agentd catalog output")
            }
            Self::Store(err) => write!(formatter, "failed to persist manager catalog: {err}"),
            Self::StorageTaskFailed => {
                formatter.write_str("catalog storage task terminated abnormally")
            }
        }
    }
}

impl Error for AgentdBridgeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateRuntimeDir { source, .. }
            | Self::WriteConfig { source, .. }
            | Self::SpawnLocal { source, .. } => Some(source),
            Self::RandomToken { source } => Some(source),
            Self::EncodeConfig { source } | Self::DecodeLocalOutput { source } => Some(source),
            Self::Store(source) => Some(source),
            Self::NoAgentdAvailable
            | Self::ConnectionClosed
            | Self::CommandFailed { .. }
            | Self::UnexpectedReply
            | Self::TimedOut
            | Self::LocalFailed { .. }
            | Self::StorageTaskFailed => None,
        }
    }
}

struct ProvisionedVm {
    token: beamshift_agent_protocol::AgentdToken,
    host_file: PathBuf,
}

struct PeerHandle {
    conn_id: Uuid,
    outbound_tx: mpsc::UnboundedSender<HostToAgentd>,
    pending_requests: HashMap<String, oneshot::Sender<AgentdToHost>>,
    turn_subscribers: HashMap<String, mpsc::UnboundedSender<HarnessTurnEvent>>,
}

#[derive(Default)]
struct BrokerState {
    tokens: HashMap<String, ProvisionedVm>,
    peers: BTreeMap<String, PeerHandle>,
}

pub struct AgentdBroker {
    ws_url: String,
    runtime_dir: PathBuf,
    agentd_bin: Option<PathBuf>,
    state: StdMutex<BrokerState>,
    refresh_lock: AsyncMutex<()>,
}

impl AgentdBroker {
    #[must_use]
    pub fn new(ws_url: String, runtime_dir: PathBuf, agentd_bin: Option<PathBuf>) -> Self {
        if let Err(err) = create_private_dir(&runtime_dir) {
            warn!(
                path = %runtime_dir.display(),
                %err,
                "failed to create agentd runtime directory"
            );
        }
        Self {
            ws_url,
            runtime_dir,
            agentd_bin,
            state: StdMutex::new(BrokerState::default()),
            refresh_lock: AsyncMutex::new(()),
        }
    }

    pub fn shutdown(&self) {
        lock_unpoison(&self.state).peers.clear();
    }

    /// # Errors
    pub fn provision_vm(&self, vm_id: &str) -> Result<PathBuf, AgentdBridgeError> {
        let token = generate_token()?;
        let config = AgentdClientConfig {
            url: self.ws_url.clone(),
            token: token.clone(),
        };
        let encoded = serde_json::to_string(&config)
            .map_err(|source| AgentdBridgeError::EncodeConfig { source })?;
        let target_path = self.config_path_for_vm(vm_id)?;
        write_private_file_atomic(&target_path, encoded.as_bytes()).map_err(|source| {
            AgentdBridgeError::WriteConfig {
                path: target_path.clone(),
                source,
            }
        })?;
        let replaced = lock_unpoison(&self.state).tokens.insert(
            vm_id.to_owned(),
            ProvisionedVm {
                token,
                host_file: target_path.clone(),
            },
        );
        if let Some(previous) = replaced
            && previous.host_file != target_path
        {
            remove_config_file(&previous.host_file);
        }
        Ok(target_path)
    }

    pub fn adopt_or_provision_vm(&self, vm_id: &str) {
        if let Some(vm_dir) = beamshift_pty::vm_data_dir(vm_id) {
            let config_path = vm_dir.join(VM_AGENTD_CONFIG_FILE_NAME);
            if let Some(token) = read_persisted_token(&config_path) {
                let replaced = lock_unpoison(&self.state).tokens.insert(
                    vm_id.to_owned(),
                    ProvisionedVm {
                        token,
                        host_file: config_path,
                    },
                );
                if replaced.is_some() {
                    debug!(%vm_id, "refreshed adopted agentd token registration");
                }
                return;
            }
        }
        if let Err(err) = self.provision_vm(vm_id) {
            warn!(
                %vm_id,
                error = &err as &dyn Error,
                "failed to provision agentd credentials for VM"
            );
        }
    }

    pub fn revoke_vm(&self, vm_id: &str) {
        let removed_file = {
            let mut guard = lock_unpoison(&self.state);
            if guard.peers.remove(vm_id).is_some() {
                debug!(%vm_id, "closed agentd peer on VM revocation");
            }
            guard.tokens.remove(vm_id).map(|entry| entry.host_file)
        };
        if let Some(path) = removed_file {
            remove_config_file(&path);
        }
        if let Some(vm_dir) = beamshift_pty::vm_data_dir(vm_id) {
            remove_config_file(&vm_dir.join(VM_AGENTD_CONFIG_FILE_NAME));
        }
    }

    /// # Errors
    pub async fn discover_catalog(
        &self,
        harnesses: Vec<ManagerHarnessId>,
    ) -> Result<(Vec<DiscoveredHarness>, Vec<HarnessDiscoveryError>), AgentdBridgeError> {
        if let Some(vm_id) = self.first_connected_vm() {
            let request_id = Uuid::new_v4().to_string();
            let command = HostToAgentd::DiscoverCatalog {
                request_id: request_id.clone(),
                harnesses,
            };
            return match self.send_request(&vm_id, request_id, command).await? {
                AgentdToHost::CatalogResult {
                    harnesses, errors, ..
                } => Ok((harnesses, errors)),
                _ => Err(AgentdBridgeError::UnexpectedReply),
            };
        }

        let Some(agentd_bin) = self.agentd_bin.clone() else {
            return Err(AgentdBridgeError::NoAgentdAvailable);
        };
        discover_catalog_local(&agentd_bin, &harnesses).await
    }

    /// # Errors
    pub async fn refresh_catalog_into_store(
        &self,
        store: &Arc<SqliteStore>,
        harnesses: Vec<ManagerHarnessId>,
    ) -> Result<Vec<HarnessDiscoveryError>, AgentdBridgeError> {
        let refresh_guard = self.refresh_lock.lock().await;
        let (discovered, errors) = self.discover_catalog(harnesses).await?;
        let updates = build_catalog_updates(discovered);
        if !updates.is_empty() {
            let store = Arc::clone(store);
            task::spawn_blocking(move || -> Result<(), AgentdBridgeError> {
                for (stored_harness, models) in updates {
                    store
                        .replace_harness_models(stored_harness, &models)
                        .map_err(AgentdBridgeError::Store)?;
                }
                Ok(())
            })
            .await
            .map_err(|_| AgentdBridgeError::StorageTaskFailed)??;
        }
        drop(refresh_guard);
        Ok(errors)
    }

    fn config_path_for_vm(&self, vm_id: &str) -> Result<PathBuf, AgentdBridgeError> {
        if let Some(vm_dir) = beamshift_pty::vm_data_dir(vm_id) {
            return Ok(vm_dir.join(VM_AGENTD_CONFIG_FILE_NAME));
        }
        let previous = create_private_dir(&self.runtime_dir).map_err(|source| {
            AgentdBridgeError::CreateRuntimeDir {
                path: self.runtime_dir.clone(),
                source,
            }
        })?;
        if let PreviousAccess::Shared { mode } = previous {
            warn!(
                path = %self.runtime_dir.display(),
                mode = format_args!("{mode:#o}"),
                "tightened permissions on agentd runtime directory"
            );
        }
        let safe_id: String = vm_id
            .chars()
            .map(|ch| {
                if ch.is_ascii_alphanumeric() || ch == '-' || ch == '_' {
                    ch
                } else {
                    '_'
                }
            })
            .collect();
        Ok(self.runtime_dir.join(format!("vm-{safe_id}.json")))
    }

    fn verify_bearer(&self, headers: &HeaderMap) -> Option<String> {
        let candidate = extract_bearer_token(headers)?;
        let candidate_bytes = candidate.as_bytes();
        let guard = lock_unpoison(&self.state);
        let mut matched: Option<String> = None;
        for (vm_id, provisioned) in &guard.tokens {
            if constant_time_eq(provisioned.token.as_str().as_bytes(), candidate_bytes) {
                matched = Some(vm_id.clone());
            }
        }
        matched
    }

    fn first_connected_vm(&self) -> Option<String> {
        lock_unpoison(&self.state).peers.keys().next().cloned()
    }

    fn register_connection(
        &self,
        vm_id: &str,
        conn_id: Uuid,
        outbound_tx: mpsc::UnboundedSender<HostToAgentd>,
    ) {
        let replaced = lock_unpoison(&self.state).peers.insert(
            vm_id.to_owned(),
            PeerHandle {
                conn_id,
                outbound_tx,
                pending_requests: HashMap::new(),
                turn_subscribers: HashMap::new(),
            },
        );
        if replaced.is_some() {
            debug!(%vm_id, "replaced previous agentd websocket connection");
        }
    }

    fn unregister_connection(&self, vm_id: &str, conn_id: Uuid) {
        let mut guard = lock_unpoison(&self.state);
        if guard
            .peers
            .get(vm_id)
            .is_some_and(|peer| peer.conn_id == conn_id)
            && guard.peers.remove(vm_id).is_some()
        {
            debug!(%vm_id, "unregistered agentd websocket connection");
        }
    }

    fn handle_incoming(&self, vm_id: &str, conn_id: Uuid, message: AgentdToHost) {
        let mut guard = lock_unpoison(&self.state);
        let Some(peer) = guard
            .peers
            .get_mut(vm_id)
            .filter(|peer| peer.conn_id == conn_id)
        else {
            return;
        };

        match message {
            AgentdToHost::Hello { .. } => {
                debug!(%vm_id, "ignoring duplicate agentd hello message");
            }
            AgentdToHost::TurnEvent { turn_id, event } => {
                let disconnected = peer
                    .turn_subscribers
                    .get(&turn_id)
                    .is_some_and(|tx| tx.send(event).is_err());
                if disconnected && peer.turn_subscribers.remove(&turn_id).is_some() {
                    debug!(%vm_id, %turn_id, "removed closed turn event subscriber");
                }
            }
            reply => {
                let Some(request_id) = reply_request_id(&reply) else {
                    return;
                };
                if let Some(waiter) = peer.pending_requests.remove(request_id)
                    && waiter.send(reply).is_err()
                {
                    debug!(%vm_id, "agentd reply arrived after caller stopped waiting");
                }
            }
        }
    }

    async fn send_request(
        &self,
        vm_id: &str,
        request_id: String,
        command: HostToAgentd,
    ) -> Result<AgentdToHost, AgentdBridgeError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        let conn_id = {
            let mut guard = lock_unpoison(&self.state);
            let Some(peer) = guard.peers.get_mut(vm_id) else {
                return Err(AgentdBridgeError::ConnectionClosed);
            };
            if peer.outbound_tx.send(command).is_err() {
                return Err(AgentdBridgeError::ConnectionClosed);
            }
            if peer
                .pending_requests
                .insert(request_id.clone(), reply_tx)
                .is_some()
            {
                warn!(%vm_id, %request_id, "replaced duplicate pending agentd request");
            }
            peer.conn_id
        };

        let cleanup = PendingRequestGuard {
            broker: self,
            vm_id: vm_id.to_owned(),
            conn_id,
            request_id,
            armed: true,
        };

        let received = timeout(DISCOVERY_TIMEOUT, reply_rx)
            .await
            .map_err(|_| AgentdBridgeError::TimedOut)?
            .map_err(|_| AgentdBridgeError::ConnectionClosed)?;
        cleanup.disarm();

        if let AgentdToHost::CommandError { code, message, .. } = received {
            return Err(AgentdBridgeError::CommandFailed { code, message });
        }
        Ok(received)
    }
}

struct PendingRequestGuard<'a> {
    broker: &'a AgentdBroker,
    vm_id: String,
    conn_id: Uuid,
    request_id: String,
    armed: bool,
}

impl PendingRequestGuard<'_> {
    fn disarm(mut self) {
        self.armed = false;
    }
}

impl Drop for PendingRequestGuard<'_> {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut guard = lock_unpoison(&self.broker.state);
        if let Some(peer) = guard
            .peers
            .get_mut(&self.vm_id)
            .filter(|peer| peer.conn_id == self.conn_id)
            && peer.pending_requests.remove(&self.request_id).is_some()
        {
            debug!(vm_id = %self.vm_id, request_id = %self.request_id, "cleaned up pending agentd waiter");
        }
    }
}

pub async fn connect_ws(
    headers: HeaderMap,
    ws: WebSocketUpgrade,
    State(context): State<Arc<ServerContext>>,
) -> Response {
    let Some(vm_id) = context.agentd.verify_bearer(&headers) else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    ws.on_upgrade(move |socket| serve_agentd_socket(socket, vm_id, context))
}

async fn serve_agentd_socket(socket: WebSocket, vm_id: String, context: Arc<ServerContext>) {
    let (mut sink, mut stream) = socket.split();
    let shutdown = context.shutdown.clone();

    let hello_ok = tokio::select! {
        () = shutdown.cancelled() => false,
        outcome = read_hello(&mut stream, &vm_id) => outcome,
    };
    if !hello_ok {
        if let Err(err) = sink.send(Message::Close(None)).await {
            debug!(%vm_id, %err, "failed to send close frame after agentd handshake failure");
        }
        return;
    }

    let conn_id = Uuid::new_v4();
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<HostToAgentd>();
    context
        .agentd
        .register_connection(&vm_id, conn_id, outbound_tx);
    info!(%vm_id, "agentd connected");

    let mut connect_refresh = Some(spawn_connect_catalog_refresh(&context, &vm_id));

    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                if let Err(err) = sink.send(Message::Close(None)).await {
                    debug!(%vm_id, %err, "failed to send close frame on server shutdown");
                }
                break;
            }
            join_outcome = async {
                match &mut connect_refresh {
                    Some(handle) => handle.await,
                    None => std::future::pending().await,
                }
            }, if connect_refresh.is_some() => {
                connect_refresh = None;
                if let Err(err) = join_outcome {
                    warn!(%vm_id, %err, "on-connect catalog refresh task failed");
                }
            }
            outbound = outbound_rx.recv() => {
                let Some(command) = outbound else {
                    break;
                };
                if !send_host_command(&mut sink, &vm_id, &command).await {
                    break;
                }
            }
            incoming = stream.next() => {
                let Some(frame_result) = incoming else {
                    break;
                };
                if !handle_socket_frame(&context, &mut sink, &vm_id, conn_id, frame_result).await {
                    break;
                }
            }
        }
    }

    context.agentd.unregister_connection(&vm_id, conn_id);
    if let Some(handle) = connect_refresh {
        handle.abort();
        if let Err(err) = handle.await
            && !err.is_cancelled()
        {
            warn!(%vm_id, %err, "on-connect catalog refresh task ended abnormally");
        }
    }
    info!(%vm_id, "agentd disconnected");
}

fn spawn_connect_catalog_refresh(
    context: &Arc<ServerContext>,
    vm_id: &str,
) -> task::JoinHandle<()> {
    let context = Arc::clone(context);
    let vm_id = vm_id.to_owned();
    tokio::spawn(async move {
        match context
            .agentd
            .refresh_catalog_into_store(&context.store, Vec::new())
            .await
        {
            Ok(errors) => {
                for err in errors {
                    warn!(
                        %vm_id,
                        harness = ?err.harness,
                        message = %err.message,
                        "on-connect manager catalog discovery reported harness error"
                    );
                }
            }
            Err(err) => {
                warn!(
                    %vm_id,
                    error = &err as &dyn Error,
                    "on-connect manager catalog refresh failed"
                );
            }
        }
    })
}

async fn send_host_command(
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    vm_id: &str,
    command: &HostToAgentd,
) -> bool {
    let encoded = match serde_json::to_string(command) {
        Ok(json) => json,
        Err(err) => {
            warn!(%vm_id, %err, "failed to serialize host command for agentd");
            return true;
        }
    };
    if let Err(err) = sink.send(Message::Text(encoded.into())).await {
        debug!(%vm_id, %err, "failed to send websocket message to agentd");
        return false;
    }
    true
}

async fn handle_socket_frame(
    context: &ServerContext,
    sink: &mut futures_util::stream::SplitSink<WebSocket, Message>,
    vm_id: &str,
    conn_id: Uuid,
    frame_result: Result<Message, axum::Error>,
) -> bool {
    match frame_result {
        Ok(Message::Text(text)) => {
            match serde_json::from_str::<AgentdToHost>(text.as_str()) {
                Ok(message) => context.agentd.handle_incoming(vm_id, conn_id, message),
                Err(err) => warn!(%vm_id, %err, "ignoring invalid JSON frame from agentd"),
            }
            true
        }
        Ok(Message::Ping(payload)) => {
            if let Err(err) = sink.send(Message::Pong(payload)).await {
                debug!(%vm_id, %err, "failed to reply to agentd ping");
                return false;
            }
            true
        }
        Ok(Message::Close(_)) => false,
        Ok(Message::Binary(_) | Message::Pong(_)) => true,
        Err(err) => {
            debug!(%vm_id, %err, "agentd websocket read ended");
            false
        }
    }
}

async fn read_hello(
    stream: &mut futures_util::stream::SplitStream<WebSocket>,
    vm_id: &str,
) -> bool {
    let Ok(Some(Ok(frame))) = timeout(HANDSHAKE_TIMEOUT, stream.next()).await else {
        warn!(%vm_id, "agentd closed or timed out before hello");
        return false;
    };
    let Message::Text(text) = frame else {
        warn!(%vm_id, "agentd sent non-text frame before hello");
        return false;
    };
    let Ok(message) = serde_json::from_str::<AgentdToHost>(text.as_str()) else {
        warn!(%vm_id, "agentd sent malformed hello payload");
        return false;
    };
    match message {
        AgentdToHost::Hello {
            protocol_version,
            capabilities,
        } if protocol_version == AGENT_PROTOCOL_VERSION => {
            debug!(%vm_id, ?capabilities, "validated agentd hello");
            true
        }
        AgentdToHost::Hello {
            protocol_version, ..
        } => {
            warn!(
                %vm_id,
                protocol_version,
                expected = AGENT_PROTOCOL_VERSION,
                "rejecting agentd with incompatible protocol version"
            );
            false
        }
        _ => {
            warn!(%vm_id, "rejecting agentd that did not send hello first");
            false
        }
    }
}

async fn discover_catalog_local(
    agentd_bin: &Path,
    harnesses: &[ManagerHarnessId],
) -> Result<(Vec<DiscoveredHarness>, Vec<HarnessDiscoveryError>), AgentdBridgeError> {
    let harness_args: Vec<&str> = harnesses
        .iter()
        .copied()
        .filter_map(harness_cli_arg)
        .flat_map(|flag| ["--harness", flag])
        .collect();
    let mut cmd = Command::new(agentd_bin);
    let output = timeout(
        DISCOVERY_TIMEOUT,
        cmd.arg("discover")
            .args(harness_args)
            .kill_on_drop(true)
            .output(),
    )
    .await
    .map_err(|_| AgentdBridgeError::TimedOut)?
    .map_err(|source| AgentdBridgeError::SpawnLocal {
        path: agentd_bin.to_path_buf(),
        source,
    })?;
    if !output.status.success() {
        return Err(AgentdBridgeError::LocalFailed {
            status: output.status.code(),
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        });
    }
    let parsed: AgentdToHost = serde_json::from_slice(&output.stdout)
        .map_err(|source| AgentdBridgeError::DecodeLocalOutput { source })?;
    match parsed {
        AgentdToHost::CatalogResult {
            harnesses, errors, ..
        } => Ok((harnesses, errors)),
        _ => Err(AgentdBridgeError::UnexpectedReply),
    }
}

#[must_use]
pub fn resolve_agentd_bin(explicit: Option<PathBuf>) -> Option<PathBuf> {
    explicit
        .filter(|path| is_executable_file(path))
        .or_else(sibling_agentd_bin)
        .or_else(path_agentd_bin)
}

fn sibling_agentd_bin() -> Option<PathBuf> {
    let current_exe = env::current_exe().ok()?;
    let sibling = current_exe.parent()?.join(AGENTD_BINARY_NAME);
    is_executable_file(&sibling).then_some(sibling)
}

fn path_agentd_bin() -> Option<PathBuf> {
    let path_var = env::var_os("PATH")?;
    env::split_paths(&path_var)
        .map(|dir| dir.join(AGENTD_BINARY_NAME))
        .find(|candidate| is_executable_file(candidate))
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(metadata) = fs::metadata(path) else {
        return false;
    };
    metadata.is_file() && (metadata.permissions().mode() & 0o111) != 0
}

fn build_catalog_updates(
    discovered: Vec<DiscoveredHarness>,
) -> Vec<(&'static str, Vec<CatalogModel>)> {
    let mut updates = Vec::new();
    for harness in discovered {
        if harness.models.is_empty() {
            continue;
        }
        let Ok(stored_harness) = harness_to_stored(harness.id) else {
            continue;
        };
        let models: Vec<CatalogModel> = harness
            .models
            .into_iter()
            .map(|model| {
                let default_effort =
                    wire_to_effort(model.default_effort).unwrap_or(ReasoningEffort::Medium);
                let supported_efforts: Vec<ReasoningEffort> = model
                    .supported_efforts
                    .into_iter()
                    .filter_map(|effort| wire_to_effort(effort).ok())
                    .collect();
                CatalogModel {
                    harness: stored_harness.to_owned(),
                    id: model.id,
                    name: model.name,
                    context: model.context,
                    default_effort,
                    supported_efforts,
                }
            })
            .collect();
        if !models.is_empty() {
            updates.push((stored_harness, models));
        }
    }
    updates
}

const fn harness_cli_arg(harness: ManagerHarnessId) -> Option<&'static str> {
    match harness {
        ManagerHarnessId::Agy => Some("agy"),
        ManagerHarnessId::Cc => Some("cc"),
        ManagerHarnessId::Pi => Some("pi"),
        ManagerHarnessId::Unknown => None,
    }
}

fn reply_request_id(message: &AgentdToHost) -> Option<&str> {
    match message {
        AgentdToHost::CatalogResult { request_id, .. }
        | AgentdToHost::SessionReady { request_id, .. }
        | AgentdToHost::TurnAccepted { request_id, .. }
        | AgentdToHost::ForkResult { request_id, .. }
        | AgentdToHost::CompactResult { request_id, .. }
        | AgentdToHost::SessionClosed { request_id }
        | AgentdToHost::CommandError { request_id, .. } => Some(request_id.as_str()),
        AgentdToHost::Hello { .. } | AgentdToHost::TurnEvent { .. } => None,
    }
}

fn generate_token() -> Result<beamshift_agent_protocol::AgentdToken, AgentdBridgeError> {
    let mut bytes = [0_u8; TOKEN_BYTES];
    getrandom::fill(&mut bytes).map_err(|source| AgentdBridgeError::RandomToken { source })?;
    Ok(beamshift_agent_protocol::AgentdToken::new(
        URL_SAFE_NO_PAD.encode(bytes),
    ))
}

fn extract_bearer_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get(AUTHORIZATION)?
        .to_str()
        .ok()?
        .strip_prefix("Bearer ")
        .map(str::trim)
        .filter(|token| !token.is_empty())
}

fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    let mut diff = 0_u8;
    for (&a, &b) in left.iter().zip(right.iter()) {
        diff |= black_box(a ^ b);
    }
    black_box(diff) == 0
}

fn read_persisted_token(path: &Path) -> Option<beamshift_agent_protocol::AgentdToken> {
    let raw = fs::read_to_string(path).ok()?;
    let config: AgentdClientConfig = serde_json::from_str(&raw).ok()?;
    (!config.token.as_str().trim().is_empty()).then_some(config.token)
}

fn remove_config_file(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove agentd credential file");
    }
}

fn lock_unpoison<T>(mutex: &StdMutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
