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
    AGENTD_MAX_RECONNECT_DELAY, AgentErrorCode, AgentdClientConfig, AgentdToHost,
    DiscoveredHarness, DiscoveredModel, DiscoveredModelAlias, HarnessDiscoveryError, HostToAgentd,
    extract_request_id,
};
use beamshift_harness::{
    HarnessId, HarnessLayer, SlashCommandRequest, SteerTurnRequest, TurnRequest,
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

use crate::relay::OutboundRelay;
use crate::session_worker::{SessionRegistry, SessionWorkerCommand};

const INITIAL_RECONNECT_DELAY: Duration = Duration::from_secs(1);

type DiscoveryOutcome = (Vec<DiscoveredHarness>, Vec<HarnessDiscoveryError>);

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
                    provider: model.provider,
                    context: model.context,
                    default_effort: model.default_effort,
                    supported_efforts: model.supported_efforts,
                })
                .collect();
            let model_aliases = entry
                .model_aliases
                .into_iter()
                .map(|alias| DiscoveredModelAlias {
                    wire_alias: alias.wire_alias,
                    resolved_model_id: alias.resolved_model_id,
                })
                .collect();
            DiscoveredHarness {
                id,
                models,
                commands: entry.commands,
                model_aliases,
            }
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

pub(crate) struct DiscoveryCoalescer {
    layer: Arc<HarnessLayer>,
    in_flight: Arc<StdMutex<HashMap<Vec<HarnessId>, InFlightDiscovery>>>,
}

impl DiscoveryCoalescer {
    pub(crate) fn new(layer: Arc<HarnessLayer>) -> Self {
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

struct ConnectionDispatch<'a> {
    coalescer: Arc<DiscoveryCoalescer>,
    relay: Arc<OutboundRelay>,
    sessions: &'a mut SessionRegistry,
}

async fn shutdown_daemon(
    cancel_tx: watch::Sender<bool>,
    coalescer: &DiscoveryCoalescer,
    sessions: SessionRegistry,
) {
    if cancel_tx.send(true).is_err() {
        debug!("all session workers exited before daemon shutdown cancellation");
    }
    coalescer.abort_all().await;
    sessions.shutdown_all().await;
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
    let relay = Arc::new(OutboundRelay::new());
    let (cancel_tx, cancel_rx) = watch::channel(false);
    let mut sessions = SessionRegistry::new(Arc::clone(&layer), Arc::clone(&relay), cancel_rx);
    let mut sigterm =
        signal(SignalKind::terminate()).map_err(|source| ClientError::SignalSetup { source })?;
    let mut backoff = INITIAL_RECONNECT_DELAY;

    loop {
        let request = build_ws_request(&config)?;
        info!(url = %config.url, "connecting to beamshift host");
        let connect_fut = connect_async(request);
        tokio::pin!(connect_fut);
        let connect_outcome = loop {
            tokio::select! {
                res = &mut connect_fut => break Some(res),
                () = sessions.reap_next_task(), if sessions.has_background_tasks() => {}
                _ = tokio::signal::ctrl_c() => {
                    info!("received SIGINT during connect, exiting");
                    break None;
                }
                _ = sigterm.recv() => {
                    info!("received SIGTERM during connect, exiting");
                    break None;
                }
            }
        };
        let Some(connect_outcome) = connect_outcome else {
            shutdown_daemon(cancel_tx, &coalescer, sessions).await;
            return Ok(());
        };

        match connect_outcome {
            Ok((stream, _)) => {
                backoff = INITIAL_RECONNECT_DELAY;
                info!(url = %config.url, "connected to beamshift host");
                let shutdown = run_connection(
                    stream,
                    Arc::clone(&coalescer),
                    Arc::clone(&relay),
                    &mut sessions,
                    &mut sigterm,
                )
                .await;
                if shutdown {
                    shutdown_daemon(cancel_tx, &coalescer, sessions).await;
                    return Ok(());
                }
                warn!("disconnected from beamshift host, reconnecting");
            }
            Err(err) => {
                warn!(error = %err, delay_secs = backoff.as_secs(), "failed to connect to beamshift host");
            }
        }

        let sleep_fut = tokio::time::sleep(backoff);
        tokio::pin!(sleep_fut);
        let wait_completed = loop {
            tokio::select! {
                () = &mut sleep_fut => break true,
                () = sessions.reap_next_task(), if sessions.has_background_tasks() => {}
                _ = tokio::signal::ctrl_c() => {
                    info!("received SIGINT during reconnect wait, exiting");
                    break false;
                }
                _ = sigterm.recv() => {
                    info!("received SIGTERM during reconnect wait, exiting");
                    break false;
                }
            }
        };
        if !wait_completed {
            shutdown_daemon(cancel_tx, &coalescer, sessions).await;
            return Ok(());
        }
        backoff = backoff
            .checked_mul(2)
            .map_or(AGENTD_MAX_RECONNECT_DELAY, |next| {
                next.min(AGENTD_MAX_RECONNECT_DELAY)
            });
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

pub(crate) async fn run_connection<S>(
    stream: tokio_tungstenite::WebSocketStream<S>,
    coalescer: Arc<DiscoveryCoalescer>,
    relay: Arc<OutboundRelay>,
    sessions: &mut SessionRegistry,
    sigterm: &mut tokio::signal::unix::Signal,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    let (mut ws_tx, mut ws_rx) = stream.split();
    let (outbound_tx, mut outbound_rx) = mpsc::unbounded_channel::<AgentdToHost>();
    let mut discovery_tasks = JoinSet::new();

    relay.attach_connection(outbound_tx.clone());

    let mut dispatch = ConnectionDispatch {
        coalescer,
        relay: Arc::clone(&relay),
        sessions,
    };

    let mut shutdown_requested = false;
    let mut failed_outbound: Option<AgentdToHost> = None;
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
            Some(join_res) = discovery_tasks.join_next(), if !discovery_tasks.is_empty() => {
                if let Err(err) = join_res {
                    warn!(error = %err, "async agentd discovery task failed");
                }
            }
            () = dispatch.sessions.reap_next_task(), if dispatch.sessions.has_background_tasks() => {}
            outbound = outbound_rx.recv() => {
                let Some(message) = outbound else {
                    break;
                };
                if !send_outbound_message(&mut ws_tx, &message).await {
                    failed_outbound = Some(message);
                    break;
                }
            }
            incoming = ws_rx.next() => {
                if !handle_ws_incoming(
                    incoming,
                    &mut ws_tx,
                    &mut dispatch,
                    &mut discovery_tasks,
                )
                .await
                {
                    break;
                }
            }
        }
    }

    relay.detach_connection(&outbound_tx);
    drop(dispatch);
    drop(outbound_tx);
    let mut unsent_replies = Vec::new();
    if let Some(message) = failed_outbound {
        unsent_replies.push(message);
    }
    while let Ok(message) = outbound_rx.try_recv() {
        unsent_replies.push(message);
    }
    relay.requeue_unsent_replies(unsent_replies);
    discovery_tasks.abort_all();
    while let Some(res) = discovery_tasks.join_next().await {
        if let Err(err) = res
            && !err.is_cancelled()
        {
            debug!(error = %err, "aborted discovery task on disconnect");
        }
    }
    if let Err(err) = ws_tx.close().await {
        debug!(error = %err, "websocket close frame send ended with error");
    }

    shutdown_requested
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
    dispatch: &mut ConnectionDispatch<'_>,
    discovery_tasks: &mut JoinSet<()>,
) -> bool
where
    S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin,
{
    match incoming {
        Some(Ok(Message::Text(text))) => {
            dispatch_host_text(text.as_str(), dispatch, discovery_tasks);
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
    dispatch: &mut ConnectionDispatch<'_>,
    discovery_tasks: &mut JoinSet<()>,
) {
    let command: HostToAgentd = match serde_json::from_str(text) {
        Ok(cmd) => cmd,
        Err(err) => {
            warn!(error = %err, "failed to parse host command");
            let request_id = extract_request_id(text).unwrap_or_default();
            dispatch.relay.emit_command_error(
                request_id,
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
            let relay = Arc::clone(&dispatch.relay);
            let handle = discovery_tasks.spawn(async move {
                if let Some((discovered, errors)) = coalescer.discover(harnesses).await {
                    relay.emit(AgentdToHost::CatalogResult {
                        request_id,
                        harnesses: discovered,
                        errors,
                    });
                }
            });
            debug!(?handle, "dispatched coalesced catalog discovery task");
        }
        HostToAgentd::CancelTurn {
            request_id,
            session_key,
            turn_id,
        } => {
            dispatch
                .sessions
                .dispatch_cancel(request_id, &session_key, turn_id);
        }
        HostToAgentd::SteerTurn {
            request_id,
            session_key,
            turn_id,
            prompt,
            attachments,
        } => {
            dispatch.sessions.dispatch_steer(
                request_id,
                session_key,
                SteerTurnRequest {
                    turn_id,
                    prompt,
                    attachments,
                },
            );
        }
        HostToAgentd::CloseSession {
            request_id,
            session_key,
        } => {
            dispatch.sessions.dispatch_close(request_id, session_key);
        }
        HostToAgentd::AckTurnEvents {
            session_key,
            turn_id,
            through_seq,
        } => {
            dispatch
                .relay
                .ack_turn_events(&session_key, &turn_id, through_seq);
        }
        HostToAgentd::ResumeTurnStream {
            request_id,
            session_key,
            turn_id,
            after_seq,
        } => {
            dispatch
                .relay
                .resume_turn_stream(request_id, &session_key, &turn_id, after_seq);
        }
        other => dispatch_session_command(other, dispatch.sessions),
    }
}

fn dispatch_session_command(command: HostToAgentd, sessions: &mut SessionRegistry) {
    match command {
        HostToAgentd::StartSession {
            request_id,
            session_key,
            spec,
        } => {
            sessions.dispatch_start(request_id, &session_key, spec);
        }
        HostToAgentd::RunTurn {
            request_id,
            session_key,
            turn_id,
            prompt,
            attachments,
            model,
            reasoning_effort,
        } => {
            sessions.dispatch_existing(&session_key, request_id, |seq, request_id| {
                SessionWorkerCommand::RunTurn {
                    seq,
                    request_id,
                    request: TurnRequest {
                        turn_id,
                        prompt,
                        attachments,
                        model,
                        reasoning_effort,
                    },
                }
            });
        }
        HostToAgentd::RunCommand {
            request_id,
            session_key,
            turn_id,
            name,
            args,
            model,
            reasoning_effort,
        } => {
            sessions.dispatch_existing(&session_key, request_id, |seq, request_id| {
                SessionWorkerCommand::RunCommand {
                    seq,
                    request_id,
                    request: SlashCommandRequest {
                        turn_id,
                        name,
                        args,
                        model,
                        reasoning_effort,
                    },
                }
            });
        }
        HostToAgentd::ForkSession {
            request_id,
            session_key,
            source_session_id,
            target_entry_id,
        } => {
            sessions.dispatch_existing(&session_key, request_id, |seq, request_id| {
                SessionWorkerCommand::ForkSession {
                    seq,
                    request_id,
                    source_session_id,
                    target_entry_id,
                }
            });
        }
        HostToAgentd::CompactSession {
            request_id,
            session_key,
            instructions,
        } => {
            sessions.dispatch_existing(&session_key, request_id, |seq, request_id| {
                SessionWorkerCommand::CompactSession {
                    seq,
                    request_id,
                    instructions,
                }
            });
        }
        HostToAgentd::DiscoverCatalog { .. }
        | HostToAgentd::CancelTurn { .. }
        | HostToAgentd::SteerTurn { .. }
        | HostToAgentd::CloseSession { .. }
        | HostToAgentd::AckTurnEvents { .. }
        | HostToAgentd::ResumeTurnStream { .. } => {}
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::error::Error;
    use std::ffi::OsString;
    use std::fmt;
    use std::fs;
    use std::io;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::sync::{Arc, Mutex};

    use beamshift_agent_protocol::StartSessionSpec;
    use beamshift_contracts::ReasoningEffortLevel;
    use beamshift_harness::{
        BoxFuture, CancelSessionPolicy, CompactSupport, DriverError, ForkSupport,
        HarnessCapabilities, HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessId,
        HarnessLayer, HarnessLayerError, HarnessManifest, HarnessManifestEntry,
        HarnessManifestError, HarnessModel, ImagePromptSupport, InvalidHarnessId, SessionStartSpec,
        StartedSession, TurnEventSink, resolve_harness_program,
    };
    use beamshift_registry::Registry;

    use super::{discover_protocol_harnesses, normalize_harness_targets};
    use crate::session_worker::{load_guest_vm_prompt, session_spec_from_protocol};

    static PROMPT_TEST_SEQ: AtomicU64 = AtomicU64::new(0);

    struct TempPromptFile(PathBuf);

    impl TempPromptFile {
        fn write(content: &str) -> Result<Self, io::Error> {
            let seq = PROMPT_TEST_SEQ.fetch_add(1, Ordering::Relaxed);
            let path = std::env::temp_dir().join(format!(
                "beamshift_agentd_prompt_test_{}_{seq}.md",
                std::process::id()
            ));
            fs::write(&path, content)?;
            Ok(Self(path))
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempPromptFile {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_file(&self.0)
                && err.kind() != io::ErrorKind::NotFound
            {
                tracing::debug!(path = %self.0.display(), error = %err, "failed to clean up temp prompt file");
            }
        }
    }

    #[derive(Debug)]
    enum ClientTestError {
        Io(io::Error),
        Layer(HarnessLayerError),
        Manifest(HarnessManifestError),
        InvalidId(InvalidHarnessId),
    }

    impl fmt::Display for ClientTestError {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Io(err) => err.fmt(formatter),
                Self::Layer(err) => err.fmt(formatter),
                Self::Manifest(err) => err.fmt(formatter),
                Self::InvalidId(err) => err.fmt(formatter),
            }
        }
    }

    impl Error for ClientTestError {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            match self {
                Self::Io(err) => Some(err),
                Self::Layer(err) => Some(err),
                Self::Manifest(err) => Some(err),
                Self::InvalidId(err) => Some(err),
            }
        }
    }

    impl From<io::Error> for ClientTestError {
        fn from(err: io::Error) -> Self {
            Self::Io(err)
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
        compact: CompactSupport::Unsupported,
        native_session_resume: false,
        image_prompt_support: ImagePromptSupport::Unsupported,
        loads_guest_vm_prompt_natively: false,
        supports_mid_turn_steer: false,
        cancel_session_policy: CancelSessionPolicy::KeepSession,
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

        fn discover(
            &self,
            manifest: &HarnessManifest,
        ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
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
                Ok(HarnessDiscovery {
                    models: vec![HarnessModel {
                        id: format!("{}-default", descriptor.id),
                        name: descriptor.display_name.to_owned(),
                        provider: None,
                        context: Some(String::from("200K")),
                        default_effort: ReasoningEffortLevel::High,
                        supported_efforts: vec![
                            ReasoningEffortLevel::Medium,
                            ReasoningEffortLevel::High,
                        ],
                    }],
                    commands: None,
                    model_aliases: Vec::new(),
                })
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
            attachments_root: Some(String::from("/manager-workspaces/conv-9")),
            resume_session_id: Some(String::from("sess-1")),
            fork_on_resume: true,
            model: String::from("model-a"),
            reasoning_effort: ReasoningEffortLevel::High,
            system_prompt_append: Some(String::from("extra")),
            mcp_config_path: Some(String::from("/etc/mcp.json")),
            beamshift_mcp_config_path: Some(String::from("/run/subagent-7.json")),
            tool_policy: beamshift_agent_protocol::ProtocolToolPolicy {
                disable_subagents: true,
                disable_tools: true,
                read_only: true,
            },
        };
        let mapped = session_spec_from_protocol(spec, None);
        assert_eq!(mapped.harness, pi);
        assert_eq!(mapped.cwd, "/workspace");
        assert_eq!(mapped.session_dir, "/sessions");
        assert_eq!(
            mapped.attachments_root.as_deref(),
            Some("/manager-workspaces/conv-9")
        );
        assert_eq!(mapped.resume_session_id.as_deref(), Some("sess-1"));
        assert!(mapped.fork_on_resume);
        assert_eq!(mapped.model, "model-a");
        assert_eq!(mapped.reasoning_effort, ReasoningEffortLevel::High);
        assert_eq!(mapped.system_prompt_append.as_deref(), Some("extra"));
        assert_eq!(mapped.mcp_config_path.as_deref(), Some("/etc/mcp.json"));
        assert_eq!(
            mapped.beamshift_mcp_config_path.as_deref(),
            Some("/run/subagent-7.json")
        );
        assert!(mapped.tool_policy.disable_subagents);
        assert!(mapped.tool_policy.disable_tools);
        assert!(mapped.tool_policy.read_only);
        Ok(())
    }

    #[tokio::test]
    async fn loads_and_merges_guest_vm_prompt() -> Result<(), ClientTestError> {
        let prompt_file = TempPromptFile::write("\nVM sandbox prompt\n")?;
        let empty_prompt_file = TempPromptFile::write("   \n\t  ")?;
        let missing_path = std::env::temp_dir().join(format!(
            "beamshift_missing_prompt_{}.md",
            std::process::id()
        ));

        let loaded = load_guest_vm_prompt(prompt_file.path()).await;
        assert_eq!(loaded.as_deref(), Some("VM sandbox prompt"));
        assert_eq!(load_guest_vm_prompt(empty_prompt_file.path()).await, None);
        assert_eq!(load_guest_vm_prompt(&missing_path).await, None);

        let build_spec = |harness: &str,
                          append: Option<&str>,
                          disable_tools: bool|
         -> Result<StartSessionSpec, ClientTestError> {
            Ok(StartSessionSpec {
                harness: HarnessId::parse(harness)?,
                cwd: String::from("/workspace"),
                session_dir: String::from("/sessions"),
                attachments_root: None,
                resume_session_id: None,
                fork_on_resume: false,
                model: String::from("model-a"),
                reasoning_effort: ReasoningEffortLevel::High,
                system_prompt_append: append.map(str::to_owned),
                mcp_config_path: None,
                beamshift_mcp_config_path: None,
                tool_policy: beamshift_agent_protocol::ProtocolToolPolicy {
                    disable_subagents: false,
                    disable_tools,
                    read_only: false,
                },
            })
        };

        let without_existing =
            session_spec_from_protocol(build_spec("cc", None, false)?, loaded.as_deref());
        assert_eq!(
            without_existing.system_prompt_append.as_deref(),
            Some("VM sandbox prompt")
        );

        let with_existing = session_spec_from_protocol(
            build_spec("pi", Some("session instructions"), false)?,
            loaded.as_deref(),
        );
        assert_eq!(
            with_existing.system_prompt_append.as_deref(),
            Some("VM sandbox prompt\n\nsession instructions")
        );

        let without_vm_prompt = session_spec_from_protocol(
            build_spec("codex", Some("session instructions"), false)?,
            None,
        );
        assert_eq!(
            without_vm_prompt.system_prompt_append.as_deref(),
            Some("session instructions")
        );

        let blank_vm_prompt = session_spec_from_protocol(
            build_spec("cc", Some("session instructions"), false)?,
            Some("   \n\t  "),
        );
        assert_eq!(
            blank_vm_prompt.system_prompt_append.as_deref(),
            Some("session instructions")
        );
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
