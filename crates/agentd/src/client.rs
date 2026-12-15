// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentErrorCode, AgentdClientConfig, AgentdToHost, DiscoveredHarness,
    DiscoveredModel, HarnessDiscoveryError, HostToAgentd, StartSessionSpec,
};
use beamshift_harness::{
    DriverError, DriverTurnEvent, HarnessId, HarnessLayer, LiveSessionHandle, SessionCommand,
    SessionStartSpec, TurnEventSink, TurnRequest,
};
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

struct OutboundTurnSink {
    outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
}

impl TurnEventSink for OutboundTurnSink {
    fn emit(&self, event: DriverTurnEvent) {
        emit_event(
            &self.outbound_tx,
            AgentdToHost::TurnEvent {
                turn_id: event.turn_id,
                event: event.event,
            },
        );
    }
}

fn emit_event(events: &mpsc::UnboundedSender<AgentdToHost>, message: AgentdToHost) {
    if events.send(message).is_err() {
        warn!("host outbound channel closed while emitting turn event");
    }
}

fn session_spec_from_protocol(spec: StartSessionSpec) -> SessionStartSpec {
    let StartSessionSpec {
        harness,
        cwd,
        session_dir,
        resume_session_id,
        model,
        reasoning_effort,
        system_prompt_append,
        mcp_config_path,
        disable_subagents,
    } = spec;
    SessionStartSpec {
        harness,
        cwd,
        session_dir,
        resume_session_id,
        model,
        reasoning_effort,
        system_prompt_append,
        mcp_config_path,
        disable_subagents,
    }
}

async fn discover_protocol_harnesses(
    layer: &HarnessLayer,
    requested: &[HarnessId],
) -> DiscoveryOutcome {
    let (discovered, probe_errors) = layer.discover(requested).await;
    let harnesses = discovered
        .into_iter()
        .map(|entry| {
            let id = entry.id;
            let models = entry
                .models
                .into_iter()
                .map(|model| DiscoveredModel {
                    id: model.id,
                    name: model.name,
                    harness: id.clone(),
                    context: model.context,
                    default_effort: model.default_effort,
                    supported_efforts: model.supported_efforts,
                })
                .collect();
            DiscoveredHarness { id, models }
        })
        .collect();
    let errors = probe_errors
        .into_iter()
        .map(|err| HarnessDiscoveryError {
            harness: err.harness,
            message: err.message,
        })
        .collect();
    (harnesses, errors)
}

struct InFlightDiscovery {
    waiters: Vec<oneshot::Sender<DiscoveryOutcome>>,
    task: Option<JoinHandle<()>>,
}

struct DiscoveryCoalescer {
    layer: Arc<HarnessLayer>,
    in_flight: Arc<StdMutex<HashMap<Vec<HarnessId>, InFlightDiscovery>>>,
}

impl DiscoveryCoalescer {
    fn new(layer: Arc<HarnessLayer>) -> Self {
        Self {
            layer,
            in_flight: Arc::new(StdMutex::new(HashMap::new())),
        }
    }

    async fn discover(&self, requested: Vec<HarnessId>) -> Option<DiscoveryOutcome> {
        let key = normalize_harness_targets(&self.layer, requested);
        if key.is_empty() {
            return Some((Vec::new(), Vec::new()));
        }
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
            let layer = Arc::clone(&self.layer);
            let in_flight = Arc::clone(&self.in_flight);
            let task_key = key.clone();
            let handle = tokio::spawn(async move {
                let mut guard = DiscoveryKeyGuard {
                    in_flight: Arc::clone(&in_flight),
                    key: task_key.clone(),
                    armed: true,
                };
                let outcome = discover_protocol_harnesses(&layer, &task_key).await;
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
    in_flight: Arc<StdMutex<HashMap<Vec<HarnessId>, InFlightDiscovery>>>,
    key: Vec<HarnessId>,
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

fn normalize_harness_targets(layer: &HarnessLayer, mut targets: Vec<HarnessId>) -> Vec<HarnessId> {
    targets
        .sort_by(|left, right| harness_sort_key(layer, left).cmp(&harness_sort_key(layer, right)));
    targets.dedup();
    targets
}

fn harness_sort_key<'a>(layer: &HarnessLayer, id: &'a HarnessId) -> (u16, &'a str) {
    let sort_order = layer
        .get(id)
        .map_or(u16::MAX, |driver| driver.descriptor().sort_order);
    (sort_order, id.as_str())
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

pub async fn run_client(config_path: &Path, layer: Arc<HarnessLayer>) -> Result<(), ClientError> {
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

    let coalescer = Arc::new(DiscoveryCoalescer::new(Arc::clone(&layer)));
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
            Ok((stream, _)) => {
                backoff = INITIAL_RECONNECT_DELAY;
                info!(url = %config.url, "connected to beamshift host");
                let shutdown = run_connection(
                    stream,
                    Arc::clone(&layer),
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
    layer: Arc<HarnessLayer>,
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
        layer,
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
            attachments,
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
                        attachments,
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
    layer: Arc<HarnessLayer>,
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
                &self.layer,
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
    layer: Arc<HarnessLayer>,
    outbound_tx: mpsc::UnboundedSender<AgentdToHost>,
    active_sender: ActiveSessionSender,
    cancel_rx: watch::Receiver<bool>,
) {
    SessionWorker {
        rx,
        close_rx,
        layer,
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
    layer: &Arc<HarnessLayer>,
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
                layer,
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
    layer: &Arc<HarnessLayer>,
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
    let start_spec = session_spec_from_protocol(spec);
    let harness = start_spec.harness.clone();
    let Some(driver) = layer.get(&start_spec.harness) else {
        emit_command_error(
            outbound_tx,
            request_id,
            AgentErrorCode::UnsupportedHarness,
            format!("unsupported harness: {}", start_spec.harness),
        );
        return;
    };
    let sink: Arc<dyn TurnEventSink> = Arc::new(OutboundTurnSink {
        outbound_tx: outbound_tx.clone(),
    });
    match driver
        .start_session(start_spec, layer.manifest(), sink)
        .await
    {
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

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::ffi::OsString;
    use std::fmt;
    use std::sync::{Arc, Mutex};

    use beamshift_agent_protocol::StartSessionSpec;
    use beamshift_contracts::ReasoningEffortLevel;
    use beamshift_harness::{
        BoxFuture, DriverError, ForkSupport, HarnessCapabilities, HarnessDescriptor, HarnessDriver,
        HarnessId, HarnessLayer, HarnessLayerError, HarnessManifest, HarnessManifestEntry,
        HarnessManifestError, HarnessModel, ImagePromptSupport, InvalidHarnessId, SessionStartSpec,
        StartedSession, TurnEventSink, resolve_harness_program,
    };
    use beamshift_registry::Registry;

    use super::{
        discover_protocol_harnesses, normalize_harness_targets, session_spec_from_protocol,
    };

    #[derive(Debug)]
    enum ClientTestError {
        Layer(HarnessLayerError),
        Manifest(HarnessManifestError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for ClientTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Layer(err) => err.fmt(formatter),
                Self::Manifest(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for ClientTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Layer(err) => Some(err),
                Self::Manifest(err) => Some(err),
                Self::InvalidId(err) => Some(err),
            }
        }
    }

    impl From<HarnessLayerError> for ClientTestError {
        fn from(err: HarnessLayerError) -> Self {
            Self::Layer(err)
        }
    }

    impl From<HarnessManifestError> for ClientTestError {
        fn from(err: HarnessManifestError) -> Self {
            Self::Manifest(err)
        }
    }

    impl From<InvalidHarnessId> for ClientTestError {
        fn from(err: InvalidHarnessId) -> Self {
            Self::InvalidId(err)
        }
    }

    const TEST_CAPS: HarnessCapabilities = HarnessCapabilities {
        fork: ForkSupport::Unsupported,
        native_compact: false,
        native_session_resume: false,
        image_prompt_support: ImagePromptSupport::Unsupported,
    };

    const FIRST_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "pi",
        display_name: "First",
        short_label: "F1",
        vendor: None,
        package_name: "first-pkg",
        binary_name: "first-bin",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--live",
        sort_order: 10,
        capabilities: TEST_CAPS,
    };

    const SECOND_DESC: HarnessDescriptor = HarnessDescriptor {
        id: "cc",
        display_name: "Second",
        short_label: "S2",
        vendor: None,
        package_name: "second-pkg",
        binary_name: "second-bin",
        mcp_config_env_var: None,
        mcp_schema_path_prefix: None,
        terminal_entrypoints: &[],
        accent_css_var: "--brand",
        sort_order: 20,
        capabilities: TEST_CAPS,
    };

    struct StubDriver {
        descriptor: &'static HarnessDescriptor,
        fail_discovery: bool,
        observed_programs: Arc<Mutex<Vec<OsString>>>,
    }

    impl HarnessDriver for StubDriver {
        fn descriptor(&self) -> &'static HarnessDescriptor {
            self.descriptor
        }

        fn discover_models(
            &self,
            manifest: &HarnessManifest,
        ) -> BoxFuture<'_, Result<Vec<HarnessModel>, DriverError>> {
            let program = resolve_harness_program(self.descriptor, manifest);
            if let Ok(mut guard) = self.observed_programs.lock() {
                guard.push(program);
            }
            let descriptor = self.descriptor;
            let fail = self.fail_discovery;
            Box::pin(async move {
                if fail {
                    return Err(DriverError::Protocol {
                        message: format!("{} probe failed", descriptor.id),
                    });
                }
                Ok(vec![HarnessModel {
                    id: format!("{}-default", descriptor.id),
                    name: descriptor.display_name.to_owned(),
                    context: Some(String::from("200K")),
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: vec![
                        ReasoningEffortLevel::Medium,
                        ReasoningEffortLevel::High,
                    ],
                }])
            })
        }

        fn start_session(
            &self,
            spec: SessionStartSpec,
            manifest: &HarnessManifest,
            events: Arc<dyn TurnEventSink>,
        ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
            let program = resolve_harness_program(self.descriptor, manifest);
            if let Ok(mut guard) = self.observed_programs.lock() {
                guard.push(program);
            }
            drop(spec);
            drop(events);
            Box::pin(async { Err(DriverError::SessionClosed) })
        }
    }

    fn build_test_layer() -> Result<HarnessLayer, HarnessLayerError> {
        let mut registry = Registry::new();
        registry.push::<dyn HarnessDriver>(Arc::new(StubDriver {
            descriptor: &SECOND_DESC,
            fail_discovery: true,
            observed_programs: Arc::new(Mutex::new(Vec::new())),
        }));
        registry.push::<dyn HarnessDriver>(Arc::new(StubDriver {
            descriptor: &FIRST_DESC,
            fail_discovery: false,
            observed_programs: Arc::new(Mutex::new(Vec::new())),
        }));
        HarnessLayer::from_registry(&registry, HarnessManifest::default())
    }

    #[test]
    fn converts_protocol_session_spec_directly() -> Result<(), ClientTestError> {
        let pi = HarnessId::parse("pi")?;
        let spec = StartSessionSpec {
            harness: pi.clone(),
            cwd: String::from("/workspace"),
            session_dir: String::from("/sessions"),
            resume_session_id: Some(String::from("sess-1")),
            model: String::from("model-a"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: Some(String::from("extra")),
            mcp_config_path: Some(String::from("/etc/mcp.json")),
            disable_subagents: true,
        };
        let mapped = session_spec_from_protocol(spec);
        assert_eq!(mapped.harness, pi);
        assert_eq!(mapped.cwd, "/workspace");
        assert_eq!(mapped.session_dir, "/sessions");
        assert_eq!(mapped.resume_session_id.as_deref(), Some("sess-1"));
        assert_eq!(mapped.model, "model-a");
        assert_eq!(mapped.reasoning_effort, ReasoningEffortLevel::High);
        assert_eq!(mapped.system_prompt_append.as_deref(), Some("extra"));
        assert_eq!(mapped.mcp_config_path.as_deref(), Some("/etc/mcp.json"));
        assert!(mapped.disable_subagents);
        Ok(())
    }

    #[test]
    fn normalizes_targets_by_descriptor_order_and_deduplicates() -> Result<(), ClientTestError> {
        let layer = build_test_layer()?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let custom = HarnessId::parse("zebra")?;
        let normalized = normalize_harness_targets(
            &layer,
            vec![
                custom.clone(),
                agy.clone(),
                cc.clone(),
                pi.clone(),
                cc.clone(),
                custom.clone(),
            ],
        );
        assert_eq!(normalized, vec![pi, cc, agy, custom]);
        Ok(())
    }

    #[tokio::test]
    async fn discovers_protocol_harnesses_and_reports_unregistered_and_probe_errors()
    -> Result<(), ClientTestError> {
        let layer = build_test_layer()?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let agy = HarnessId::parse("agy")?;
        let (harnesses, errors) =
            discover_protocol_harnesses(&layer, &[pi.clone(), cc.clone(), agy.clone()]).await;

        assert_eq!(harnesses.len(), 1);
        assert_eq!(harnesses[0].id, pi);
        assert_eq!(harnesses[0].models.len(), 1);
        assert_eq!(harnesses[0].models[0].id, "pi-default");
        assert_eq!(harnesses[0].models[0].harness, pi);

        let error_harnesses: Vec<HarnessId> = errors.into_iter().map(|err| err.harness).collect();
        assert_eq!(error_harnesses, vec![cc, agy]);
        Ok(())
    }

    #[tokio::test]
    async fn discover_protocol_harnesses_passes_populated_manifest_binary_to_driver()
    -> Result<(), ClientTestError> {
        let observed = Arc::new(Mutex::new(Vec::new()));
        let mut registry = Registry::new();
        registry.push::<dyn HarnessDriver>(Arc::new(StubDriver {
            descriptor: &FIRST_DESC,
            fail_discovery: false,
            observed_programs: Arc::clone(&observed),
        }));
        let manifest = HarnessManifest::new(
            BTreeMap::new(),
            BTreeMap::from([(
                String::from("first-pkg"),
                HarnessManifestEntry {
                    nonfree: false,
                    binary: Some(String::from("/nix/store/demo/bin/first-bin")),
                },
            )]),
        )?;
        let layer = HarnessLayer::from_registry(&registry, manifest)?;
        let pi = HarnessId::parse("pi")?;
        let (harnesses, errors) =
            discover_protocol_harnesses(&layer, std::slice::from_ref(&pi)).await;
        assert!(errors.is_empty());
        assert_eq!(harnesses.len(), 1);
        assert_eq!(
            observed
                .lock()
                .ok()
                .map(|guard| guard.clone())
                .unwrap_or_default(),
            vec![OsString::from("/nix/store/demo/bin/first-bin")]
        );
        Ok(())
    }
}
