// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex, PoisonError};
use std::time::Duration;

use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentErrorCode, AgentdClientConfig, AgentdToHost, DiscoveredHarness,
    HarnessDiscoveryError, HostToAgentd, StartSessionSpec,
};
use beamshift_contracts::ManagerHarnessId;
use futures_util::{SinkExt, StreamExt};
use http::HeaderValue;
use http::header::AUTHORIZATION;
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio_tungstenite::connect_async;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tracing::{debug, info, warn};

use crate::driver::{
    DriverError, DriverRegistry, LiveSessionHandle, SessionCommand, TurnRequest, emit_event,
};

const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(30);

type DiscoveryOutcome = (Vec<DiscoveredHarness>, Vec<HarnessDiscoveryError>);
type ActiveSessionSender = Arc<StdMutex<Option<mpsc::UnboundedSender<SessionCommand>>>>;

#[derive(Debug)]
pub enum ClientError {
    ReadConfig {
        path: String,
        source: io::Error,
    },
    ParseConfig {
        path: String,
        source: serde_json::Error,
    },
    InvalidAuthHeader {
        source: http::header::InvalidHeaderValue,
    },
    BuildRequest {
        source: tokio_tungstenite::tungstenite::Error,
    },
    SignalSetup {
        source: io::Error,
    },
}

impl fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadConfig { path, source } => {
                write!(formatter, "failed to read agentd config {path}: {source}")
            }
            Self::ParseConfig { path, source } => {
                write!(formatter, "failed to parse agentd config {path}: {source}")
            }
            Self::InvalidAuthHeader { source } => {
                write!(formatter, "invalid agentd authorization token: {source}")
            }
            Self::BuildRequest { source } => {
                write!(formatter, "invalid agentd websocket url: {source}")
            }
            Self::SignalSetup { source } => {
                write!(
                    formatter,
                    "failed to install shutdown signal handler: {source}"
                )
            }
        }
    }
}

impl Error for ClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadConfig { source, .. } | Self::SignalSetup { source } => Some(source),
            Self::ParseConfig { source, .. } => Some(source),
            Self::InvalidAuthHeader { source } => Some(source),
            Self::BuildRequest { source } => Some(source),
        }
    }
}

struct InFlightDiscovery {
    waiters: Vec<oneshot::Sender<DiscoveryOutcome>>,
    task: Option<JoinHandle<()>>,
}

struct DiscoveryCoalescer {
    registry: Arc<DriverRegistry>,
    in_flight: Arc<StdMutex<HashMap<Vec<ManagerHarnessId>, InFlightDiscovery>>>,
}

impl DiscoveryCoalescer {
    fn new(registry: Arc<DriverRegistry>) -> Self {
        Self {
            registry,
            in_flight: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    async fn discover(&self, requested: Vec<ManagerHarnessId>) -> Option<DiscoveryOutcome> {
        let key = normalize_harness_targets(&self.registry, requested);
        let (waiter_tx, waiter_rx) = oneshot::channel();
        let should_spawn = {
            let mut guard = lock_unpoison(&self.in_flight);
            if let Some(entry) = guard.get_mut(&key) {
                entry.waiters.push(waiter_tx);
                false
            } else {
                if guard
                    .insert(
                        key.clone(),
                        InFlightDiscovery {
                            waiters: vec![waiter_tx],
                            task: None,
                        },
                    )
                    .is_some()
                {
                    debug!("replaced existing discovery entry for normalized key");
                }
                true
            }
        };

        if should_spawn {
            let registry = Arc::clone(&self.registry);
            let in_flight = Arc::clone(&self.in_flight);
            let task_key = key.clone();
            let handle = tokio::spawn(async move {
                let mut guard = DiscoveryKeyGuard {
                    in_flight: Arc::clone(&in_flight),
                    key: task_key.clone(),
                    armed: true,
                };
                let outcome = registry.discover(&task_key).await;
                let waiters = {
                    let mut map = lock_unpoison(&in_flight);
                    guard.armed = false;
                    map.remove(&task_key)
                        .map(|entry| entry.waiters)
                        .unwrap_or_default()
                };
                for waiter in waiters {
                    if waiter.send(outcome.clone()).is_err() {
                        debug!("discovery waiter dropped before result arrived");
                    }
                }
            });
            let mut guard = lock_unpoison(&self.in_flight);
            if let Some(entry) = guard.get_mut(&key) {
                entry.task = Some(handle);
            }
        }

        waiter_rx.await.ok()
    }

    async fn abort_all(&self) {
        let tasks: Vec<JoinHandle<()>> = {
            let mut guard = lock_unpoison(&self.in_flight);
            guard.drain().filter_map(|(_, entry)| entry.task).collect()
        };
        for task in tasks {
            task.abort();
            if let Err(err) = task.await
                && !err.is_cancelled()
            {
                debug!(error = %err, "aborted discovery task ended abnormally");
            }
        }
    }
}

struct DiscoveryKeyGuard {
    in_flight: Arc<StdMutex<HashMap<Vec<ManagerHarnessId>, InFlightDiscovery>>>,
    key: Vec<ManagerHarnessId>,
    armed: bool,
}

impl Drop for DiscoveryKeyGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if lock_unpoison(&self.in_flight).remove(&self.key).is_some() {
            debug!("cleaned up aborted in-flight discovery slot");
        }
    }
}

fn normalize_harness_targets(
    registry: &DriverRegistry,
    requested: Vec<ManagerHarnessId>,
) -> Vec<ManagerHarnessId> {
    let mut targets = if requested.is_empty() {
        registry.harness_ids()
    } else {
        requested
    };
    targets.sort_by_key(|id| harness_sort_key(*id));
    targets.dedup();
    targets
}

const fn harness_sort_key(id: ManagerHarnessId) -> u8 {
    match id {
        ManagerHarnessId::Cc => 0,
        ManagerHarnessId::Agy => 1,
        ManagerHarnessId::Pi => 2,
        ManagerHarnessId::Unknown => 3,
    }
}

struct CloseCommand {
    seq: u64,
    request_id: String,
}

enum SessionWorkerCommand {
    StartSession {
        seq: u64,
        request_id: String,
        spec: StartSessionSpec,
    },
    RunTurn {
        seq: u64,
        request_id: String,
        request: TurnRequest,
    },
    ForkSession {
        seq: u64,
        request_id: String,
        source_session_id: String,
        target_entry_id: Option<String>,
    },
    CompactSession {
        seq: u64,
        request_id: String,
        instructions: Option<String>,
    },
}

impl SessionWorkerCommand {
    const fn seq(&self) -> u64 {
        match self {
            Self::StartSession { seq, .. }
            | Self::RunTurn { seq, .. }
            | Self::ForkSession { seq, .. }
            | Self::CompactSession { seq, .. } => *seq,
        }
    }

    fn request_id(&self) -> &str {
        match self {
            Self::StartSession { request_id, .. }
            | Self::RunTurn { request_id, .. }
            | Self::ForkSession { request_id, .. }
            | Self::CompactSession { request_id, .. } => request_id,
        }
    }
}

struct ConnectionDispatch {
    coalescer: Arc<DiscoveryCoalescer>,
    outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
    session_tx: mpsc::UnboundedSender<SessionWorkerCommand>,
    close_tx: mpsc::UnboundedSender<CloseCommand>,
    active_sender: ActiveSessionSender,
}

enum WorkerStep {
    Disconnect,
    Close(CloseCommand),
    Command(SessionWorkerCommand),
}

enum WorkerFlow {
    Continue,
    Disconnect,
}

enum CommandOutcome {
    Completed,
    Disconnected,
    CloseRequested(CloseCommand),
}

pub async fn run_client(
    config_path: &Path,
    registry: Arc<DriverRegistry>,
) -> Result<(), ClientError> {
    let raw = tokio::fs::read_to_string(config_path)
        .await
        .map_err(|source| ClientError::ReadConfig {
            path: config_path.display().to_string(),
            source,
        })?;
    let config: AgentdClientConfig =
        serde_json::from_str(&raw).map_err(|source| ClientError::ParseConfig {
            path: config_path.display().to_string(),
            source,
        })?;

    let coalescer = Arc::new(DiscoveryCoalescer::new(Arc::clone(&registry)));
    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|source| ClientError::SignalSetup { source })?;
    let mut backoff = INITIAL_RECONNECT_DELAY;

    loop {
        let request = build_ws_request(&config)?;
        info!(url = %config.url, "connecting to beamshift host");
        let connect_outcome = tokio::select! {
            res = connect_async(request) => res,
            _ = tokio::signal::ctrl_c() => {
                info!("received SIGINT during connect, exiting");
                coalescer.abort_all().await;
                return Ok(());
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM during connect, exiting");
                coalescer.abort_all().await;
                return Ok(());
            }
        };

        match connect_outcome {
            Ok((stream, _response)) => {
                backoff = INITIAL_RECONNECT_DELAY;
                info!(url = %config.url, "connected to beamshift host");
                let shutdown = run_connection(
                    stream,
                    Arc::clone(&registry),
                    Arc::clone(&coalescer),
                    &mut sigterm,
                )
                .await;
                if shutdown {
                    coalescer.abort_all().await;
                    return Ok(());
                }
                warn!("disconnected from beamshift host, reconnecting");
            }
            Err(err) => {
                warn!(error = %err, delay_secs = backoff.as_secs(), "failed to connect to beamshift host");
            }
        }

        tokio::select! {
            () = tokio::time::sleep(backoff) => {}
            _ = tokio::signal::ctrl_c() => {
                info!("received SIGINT during reconnect wait, exiting");
                coalescer.abort_all().await;
                return Ok(());
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM during reconnect wait, exiting");
                coalescer.abort_all().await;
                return Ok(());
            }
        }
        backoff = backoff
            .checked_mul(2)
            .map_or(MAX_RECONNECT_DELAY, |next| next.min(MAX_RECONNECT_DELAY));
    }
}

fn build_ws_request(config: &AgentdClientConfig) -> Result<http::Request<()>, ClientError> {
    let mut request = config
        .url
        .as_str()
        .into_client_request()
        .map_err(|source| ClientError::BuildRequest { source })?;
    let auth_value = HeaderValue::from_str(&format!("Bearer {}", config.token.as_str()))
        .map_err(|source| ClientError::InvalidAuthHeader { source })?;
    if request
        .headers_mut()
        .insert(AUTHORIZATION, auth_value)
        .is_some()
    {
        debug!("replaced existing authorization header on websocket request");
    }
    Ok(request)
}

async fn run_connection<S>(
    stream: tokio_tungstenite::WebSocketStream<S>,
    registry: Arc<DriverRegistry>,
    coalescer: Arc<DiscoveryCoalescer>,
    sigterm: &mut tokio::signal::unix::Signal,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut ws_tx, mut ws_rx) = stream.split();
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<AgentdToHost>();
    let (session_tx, session_rx) = mpsc::unbounded_channel::<SessionWorkerCommand>();
    let (close_tx, close_rx) = mpsc::unbounded_channel::<CloseCommand>();
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let active_sender: ActiveSessionSender = Arc::new(StdMutex::new(None));
    let mut async_tasks = JoinSet::new();
    let mut next_seq: u64 = 0;

    let session_worker = tokio::spawn(run_session_worker(
        session_rx,
        close_rx,
        registry,
        outbound_tx.clone(),
        Arc::clone(&active_sender),
        cancel_rx,
    ));

    emit_hello(&outbound_tx);

    let dispatch = ConnectionDispatch {
        coalescer,
        outbound_tx,
        session_tx,
        close_tx,
        active_sender,
    };

    let mut shutdown_requested = false;
    loop {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {
                info!("received SIGINT, shutting down agentd");
                shutdown_requested = true;
                break;
            }
            _ = sigterm.recv() => {
                info!("received SIGTERM, shutting down agentd");
                shutdown_requested = true;
                break;
            }
            Some(join_res) = async_tasks.join_next(), if !async_tasks.is_empty() => {
                if let Err(err) = join_res {
                    warn!(error = %err, "async agentd command task failed");
                }
            }
            outbound = outbound_rx.recv() => {
                let Some(message) = outbound else {
                    break;
                };
                if !send_outbound_message(&mut ws_tx, &message).await {
                    break;
                }
            }
            incoming = ws_rx.next() => {
                if !handle_ws_incoming(
                    incoming,
                    &mut ws_tx,
                    &dispatch,
                    &mut next_seq,
                    &mut async_tasks,
                )
                .await
                {
                    break;
                }
            }
        }
    }

    if cancel_tx.send(true).is_err() {
        debug!("session worker exited before disconnect cancellation");
    }
    drop(dispatch);
    async_tasks.abort_all();
    while let Some(res) = async_tasks.join_next().await {
        if let Err(err) = res
            && !err.is_cancelled()
        {
            debug!(error = %err, "aborted async command task on disconnect");
        }
    }
    if let Err(err) = session_worker.await {
        warn!(error = %err, "session worker task ended abnormally");
    }
    if let Err(err) = ws_tx.close().await {
        debug!(error = %err, "websocket close frame send ended with error");
    }

    shutdown_requested
}

fn emit_hello(outbound_tx: &mpsc::UnboundedSender<AgentdToHost>) {
    emit_event(
        outbound_tx,
        AgentdToHost::Hello {
            protocol_version: AGENT_PROTOCOL_VERSION,
            capabilities: vec![
                "discover".to_owned(),
                "session".to_owned(),
                "fork".to_owned(),
                "compact".to_owned(),
            ],
        },
    );
}

async fn send_outbound_message<S>(
    ws_tx: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    message: &AgentdToHost,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let encoded = match serde_json::to_string(message) {
        Ok(json) => json,
        Err(err) => {
            warn!(error = %err, "failed to serialize outbound agentd message");
            return true;
        }
    };
    if let Err(err) = ws_tx.send(Message::Text(encoded.into())).await {
        warn!(error = %err, "failed to send websocket text frame");
        return false;
    }
    true
}

async fn handle_ws_incoming<S>(
    incoming: Option<Result<Message, tokio_tungstenite::tungstenite::Error>>,
    ws_tx: &mut futures_util::stream::SplitSink<tokio_tungstenite::WebSocketStream<S>, Message>,
    dispatch: &ConnectionDispatch,
    next_seq: &mut u64,
    async_tasks: &mut JoinSet<()>,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match incoming {
        Some(Ok(Message::Text(text))) => {
            dispatch_host_text(text.as_str(), dispatch, next_seq, async_tasks);
            true
        }
        Some(Ok(Message::Ping(payload))) => {
            if let Err(err) = ws_tx.send(Message::Pong(payload)).await {
                warn!(error = %err, "failed to reply to websocket ping");
                return false;
            }
            true
        }
        Some(Ok(Message::Close(_))) => {
            info!("host closed websocket connection");
            false
        }
        Some(Ok(Message::Binary(_) | Message::Pong(_) | Message::Frame(_))) => true,
        Some(Err(err)) => {
            warn!(error = %err, "websocket read error");
            false
        }
        None => false,
    }
}

fn dispatch_host_text(
    text: &str,
    dispatch: &ConnectionDispatch,
    next_seq: &mut u64,
    async_tasks: &mut JoinSet<()>,
) {
    let command: HostToAgentd = match serde_json::from_str(text) {
        Ok(cmd) => cmd,
        Err(err) => {
            warn!(error = %err, "failed to parse host command");
            emit_command_error(
                &dispatch.outbound_tx,
                String::new(),
                AgentErrorCode::InvalidRequest,
                format!("invalid host message: {err}"),
            );
            return;
        }
    };

    match command {
        HostToAgentd::DiscoverCatalog {
            request_id,
            harnesses,
        } => {
            let coalescer = Arc::clone(&dispatch.coalescer);
            let tx = dispatch.outbound_tx.clone();
            let handle = async_tasks.spawn(async move {
                if let Some((discovered, errors)) = coalescer.discover(harnesses).await {
                    emit_event(
                        &tx,
                        AgentdToHost::CatalogResult {
                            request_id,
                            harnesses: discovered,
                            errors,
                        },
                    );
                }
            });
            debug!(?handle, "dispatched coalesced catalog discovery task");
        }
        HostToAgentd::CancelTurn {
            request_id,
            turn_id,
        } => {
            let sender = lock_unpoison(&dispatch.active_sender).clone();
            let tx = dispatch.outbound_tx.clone();
            let handle = async_tasks.spawn(async move {
                handle_cancel_turn(request_id, turn_id, &tx, sender).await;
            });
            debug!(?handle, "dispatched turn cancel task");
        }
        HostToAgentd::CloseSession { request_id } => {
            *next_seq += 1;
            let seq = *next_seq;
            if dispatch
                .close_tx
                .send(CloseCommand {
                    seq,
                    request_id: request_id.clone(),
                })
                .is_err()
            {
                emit_command_error(
                    &dispatch.outbound_tx,
                    request_id,
                    AgentErrorCode::Internal,
                    "session worker is not running".to_owned(),
                );
            }
        }
        other => {
            dispatch_session_command(other, next_seq, &dispatch.session_tx, &dispatch.outbound_tx);
        }
    }
}

fn dispatch_session_command(
    command: HostToAgentd,
    next_seq: &mut u64,
    session_tx: &mpsc::UnboundedSender<SessionWorkerCommand>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
) {
    let (request_id, worker_cmd) = match command {
        HostToAgentd::StartSession { request_id, spec } => {
            *next_seq += 1;
            (
                request_id.clone(),
                SessionWorkerCommand::StartSession {
                    seq: *next_seq,
                    request_id,
                    spec,
                },
            )
        }
        HostToAgentd::RunTurn {
            request_id,
            turn_id,
            prompt,
            model,
            reasoning_effort,
        } => {
            *next_seq += 1;
            (
                request_id.clone(),
                SessionWorkerCommand::RunTurn {
                    seq: *next_seq,
                    request_id,
                    request: TurnRequest {
                        turn_id,
                        prompt,
                        model,
                        reasoning_effort,
                    },
                },
            )
        }
        HostToAgentd::ForkSession {
            request_id,
            source_session_id,
            target_entry_id,
        } => {
            *next_seq += 1;
            (
                request_id.clone(),
                SessionWorkerCommand::ForkSession {
                    seq: *next_seq,
                    request_id,
                    source_session_id,
                    target_entry_id,
                },
            )
        }
        HostToAgentd::CompactSession {
            request_id,
            instructions,
        } => {
            *next_seq += 1;
            (
                request_id.clone(),
                SessionWorkerCommand::CompactSession {
                    seq: *next_seq,
                    request_id,
                    instructions,
                },
            )
        }
        HostToAgentd::DiscoverCatalog { .. }
        | HostToAgentd::CancelTurn { .. }
        | HostToAgentd::CloseSession { .. } => return,
    };
    enqueue_session_command(session_tx, outbound_tx, &request_id, worker_cmd);
}

fn enqueue_session_command(
    session_tx: &mpsc::UnboundedSender<SessionWorkerCommand>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    request_id: &str,
    command: SessionWorkerCommand,
) {
    if session_tx.send(command).is_err() {
        emit_command_error(
            outbound_tx,
            request_id.to_owned(),
            AgentErrorCode::Internal,
            "session worker is not running".to_owned(),
        );
    }
}

struct SessionWorker {
    rx: mpsc::UnboundedReceiver<SessionWorkerCommand>,
    close_rx: mpsc::UnboundedReceiver<CloseCommand>,
    registry: Arc<DriverRegistry>,
    outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
    active_sender: ActiveSessionSender,
    cancel_rx: watch::Receiver<bool>,
    active_session: Option<LiveSessionHandle>,
    pending_cmd: Option<SessionWorkerCommand>,
    interrupted_in_flight: bool,
}

impl SessionWorker {
    async fn run(mut self) {
        loop {
            let flow = match self.next_step().await {
                WorkerStep::Disconnect => WorkerFlow::Disconnect,
                WorkerStep::Close(close_cmd) => self.run_idle_close(close_cmd).await,
                WorkerStep::Command(cmd) => self.run_command(cmd).await,
            };
            if matches!(flow, WorkerFlow::Disconnect) {
                break;
            }
        }

        *lock_unpoison(&self.active_sender) = None;
        if let Some(session) = self.active_session.take() {
            if self.interrupted_in_flight {
                session.abort_and_join().await;
            } else if let Err(err) = session.close().await {
                warn!(error = %err, "failed to close active session on disconnect");
            }
        }
    }

    async fn next_step(&mut self) -> WorkerStep {
        if *self.cancel_rx.borrow() {
            WorkerStep::Disconnect
        } else if let Ok(close_cmd) = self.close_rx.try_recv() {
            WorkerStep::Close(close_cmd)
        } else if let Some(cmd) = self.pending_cmd.take() {
            WorkerStep::Command(cmd)
        } else {
            tokio::select! {
                biased;
                () = wait_cancelled(&mut self.cancel_rx) => WorkerStep::Disconnect,
                Some(close_cmd) = self.close_rx.recv() => WorkerStep::Close(close_cmd),
                cmd = self.rx.recv() => match cmd {
                    Some(cmd) => WorkerStep::Command(cmd),
                    None => WorkerStep::Disconnect,
                },
            }
        }
    }

    async fn run_idle_close(&mut self, close_cmd: CloseCommand) -> WorkerFlow {
        drain_stale_commands(
            close_cmd.seq,
            &mut self.pending_cmd,
            &mut self.rx,
            &self.outbound_tx,
        );
        tokio::select! {
            biased;
            () = wait_cancelled(&mut self.cancel_rx) => WorkerFlow::Disconnect,
            () = handle_close_session(
                close_cmd.request_id,
                &self.outbound_tx,
                &self.active_sender,
                &mut self.active_session,
            ) => WorkerFlow::Continue,
        }
    }

    async fn run_command(&mut self, cmd: SessionWorkerCommand) -> WorkerFlow {
        if let Ok(close_cmd) = self.close_rx.try_recv() {
            if close_cmd.seq < cmd.seq() {
                self.pending_cmd = Some(cmd);
            } else {
                emit_command_error(
                    &self.outbound_tx,
                    cmd.request_id().to_owned(),
                    AgentErrorCode::SessionNotActive,
                    "session closed before command completed".to_owned(),
                );
            }
            return self.run_idle_close(close_cmd).await;
        }
        let cmd_seq = cmd.seq();
        let interrupted_req_id = cmd.request_id().to_owned();
        let outcome = tokio::select! {
            biased;
            () = wait_cancelled(&mut self.cancel_rx) => CommandOutcome::Disconnected,
            Some(close_cmd) = self.close_rx.recv() => CommandOutcome::CloseRequested(close_cmd),
            () = process_session_command(
                cmd,
                &self.registry,
                &self.outbound_tx,
                &self.active_sender,
                &mut self.active_session,
            ) => CommandOutcome::Completed,
        };
        match outcome {
            CommandOutcome::Completed => WorkerFlow::Continue,
            CommandOutcome::Disconnected => {
                self.interrupted_in_flight = true;
                WorkerFlow::Disconnect
            }
            CommandOutcome::CloseRequested(close_cmd) => {
                if close_cmd.seq <= cmd_seq {
                    warn!(
                        close_seq = close_cmd.seq,
                        cmd_seq, "close command sequence did not follow in-flight command"
                    );
                }
                emit_command_error(
                    &self.outbound_tx,
                    interrupted_req_id,
                    AgentErrorCode::SessionNotActive,
                    "session closed before command completed".to_owned(),
                );
                *lock_unpoison(&self.active_sender) = None;
                if let Some(session) = self.active_session.take() {
                    session.abort_and_join().await;
                }
                drain_stale_commands(
                    close_cmd.seq,
                    &mut self.pending_cmd,
                    &mut self.rx,
                    &self.outbound_tx,
                );
                emit_event(
                    &self.outbound_tx,
                    AgentdToHost::SessionClosed {
                        request_id: close_cmd.request_id,
                    },
                );
                WorkerFlow::Continue
            }
        }
    }
}

async fn run_session_worker(
    rx: mpsc::UnboundedReceiver<SessionWorkerCommand>,
    close_rx: mpsc::UnboundedReceiver<CloseCommand>,
    registry: Arc<DriverRegistry>,
    outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
    active_sender: ActiveSessionSender,
    cancel_rx: watch::Receiver<bool>,
) {
    SessionWorker {
        rx,
        close_rx,
        registry,
        outbound_tx,
        active_sender,
        cancel_rx,
        active_session: None,
        pending_cmd: None,
        interrupted_in_flight: false,
    }
    .run()
    .await;
}

fn drain_stale_commands(
    close_seq: u64,
    pending_cmd: &mut Option<SessionWorkerCommand>,
    rx: &mut mpsc::UnboundedReceiver<SessionWorkerCommand>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
) {
    if let Some(cmd) = pending_cmd.take() {
        if cmd.seq() < close_seq {
            emit_command_error(
                outbound_tx,
                cmd.request_id().to_owned(),
                AgentErrorCode::SessionNotActive,
                "session closed before command started".to_owned(),
            );
        } else {
            *pending_cmd = Some(cmd);
            return;
        }
    }
    while let Ok(queued) = rx.try_recv() {
        if queued.seq() < close_seq {
            emit_command_error(
                outbound_tx,
                queued.request_id().to_owned(),
                AgentErrorCode::SessionNotActive,
                "session closed before command started".to_owned(),
            );
        } else {
            *pending_cmd = Some(queued);
            break;
        }
    }
}

async fn wait_cancelled(cancel_rx: &mut watch::Receiver<bool>) {
    if *cancel_rx.borrow() {
        return;
    }
    while cancel_rx.changed().await.is_ok() {
        if *cancel_rx.borrow() {
            return;
        }
    }
}

async fn process_session_command(
    command: SessionWorkerCommand,
    registry: &Arc<DriverRegistry>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_sender: &ActiveSessionSender,
    active_session: &mut Option<LiveSessionHandle>,
) {
    match command {
        SessionWorkerCommand::StartSession {
            request_id, spec, ..
        } => {
            handle_start_session(
                request_id,
                spec,
                registry,
                outbound_tx,
                active_sender,
                active_session,
            )
            .await;
        }
        SessionWorkerCommand::RunTurn {
            request_id,
            request,
            ..
        } => {
            handle_run_turn(request_id, request, outbound_tx, active_session.as_ref()).await;
        }
        SessionWorkerCommand::ForkSession {
            request_id,
            source_session_id,
            target_entry_id,
            ..
        } => {
            handle_fork_session(
                request_id,
                source_session_id,
                target_entry_id,
                outbound_tx,
                active_session.as_ref(),
            )
            .await;
        }
        SessionWorkerCommand::CompactSession {
            request_id,
            instructions,
            ..
        } => {
            handle_compact_session(
                request_id,
                instructions,
                outbound_tx,
                active_session.as_ref(),
            )
            .await;
        }
    }
}

fn emit_command_error(
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    request_id: String,
    code: AgentErrorCode,
    message: String,
) {
    emit_event(
        outbound_tx,
        AgentdToHost::CommandError {
            request_id,
            code,
            message,
        },
    );
}

async fn handle_start_session(
    request_id: String,
    spec: StartSessionSpec,
    registry: &Arc<DriverRegistry>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_sender: &ActiveSessionSender,
    active_session: &mut Option<LiveSessionHandle>,
) {
    *lock_unpoison(active_sender) = None;
    if let Some(existing) = active_session.take()
        && let Err(err) = existing.close().await
    {
        warn!(error = %err, "failed to close prior session before start");
    }
    let harness = spec.harness;
    let Some(driver) = registry.get(harness) else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::UnsupportedHarness,
            format!("unsupported harness: {harness:?}"),
        );
        return;
    };
    match driver.start_session(spec, outbound_tx.clone()).await {
        Ok(started) => {
            *lock_unpoison(active_sender) = Some(started.handle.commands_sender());
            *active_session = Some(started.handle);
            emit_event(
                outbound_tx,
                AgentdToHost::SessionReady {
                    request_id,
                    session_id: started.session_id,
                    harness,
                },
            );
        }
        Err(err) => {
            emit_command_error(
                outbound_tx,
                request_id,
                AgentErrorCode::SessionStartFailed,
                err.to_string(),
            );
        }
    }
}

async fn handle_run_turn(
    request_id: String,
    request: TurnRequest,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    let turn_id = request.turn_id.clone();
    match session.run_turn(request).await {
        Ok(()) => emit_event(
            outbound_tx,
            AgentdToHost::TurnAccepted {
                request_id,
                turn_id,
            },
        ),
        Err(err) => emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::TurnFailed,
            err.to_string(),
        ),
    }
}

async fn handle_cancel_turn(
    request_id: String,
    turn_id: String,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    sender: Option<mpsc::UnboundedSender<SessionCommand>>,
) {
    let Some(sender) = sender else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    let (reply_tx, reply_rx) = oneshot::channel();
    if sender
        .send(SessionCommand::CancelTurn {
            turn_id,
            reply: reply_tx,
        })
        .is_err()
    {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            DriverError::SessionClosed.to_string(),
        );
        return;
    }
    let outcome = reply_rx.await.unwrap_or(Err(DriverError::SessionClosed));
    if let Err(err) = outcome {
        emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string());
    }
}

async fn handle_fork_session(
    request_id: String,
    source_session_id: String,
    target_entry_id: Option<String>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    match session
        .fork_session(source_session_id, target_entry_id)
        .await
    {
        Ok(session_id) => {
            emit_event(
                outbound_tx,
                AgentdToHost::ForkResult {
                    request_id,
                    session_id,
                },
            );
        }
        Err(err) => emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string()),
    }
}

async fn handle_compact_session(
    request_id: String,
    instructions: Option<String>,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_session: Option<&LiveSessionHandle>,
) {
    let Some(session) = active_session else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::SessionNotActive,
            "no active session".to_owned(),
        );
        return;
    };
    match session.compact_session(instructions).await {
        Ok(summary) => {
            emit_event(
                outbound_tx,
                AgentdToHost::CompactResult {
                    request_id,
                    summary,
                },
            );
        }
        Err(err) => emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string()),
    }
}

async fn handle_close_session(
    request_id: String,
    outbound_tx: &mpsc::UnboundedSender<AgentdToHost>,
    active_sender: &ActiveSessionSender,
    active_session: &mut Option<LiveSessionHandle>,
) {
    *lock_unpoison(active_sender) = None;
    if let Some(session) = active_session.take()
        && let Err(err) = session.close().await
    {
        emit_command_error(outbound_tx, request_id, err.error_code(), err.to_string());
        return;
    }
    emit_event(outbound_tx, AgentdToHost::SessionClosed { request_id });
}

fn lock_unpoison<T>(mutex: &StdMutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}
