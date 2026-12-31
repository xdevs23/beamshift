// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::fmt;
use std::io;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use beamshift_actor::lock_unpoison;
use beamshift_agent_protocol::{
    AGENT_PROTOCOL_VERSION, AgentCapability, AgentErrorCode, AgentdToHost, HarnessTurnEvent,
    HostToAgentd, InvalidSessionKey, LiveSessionSnapshot, LiveTurnSnapshot, SessionKey,
    StartSessionSpec, TurnOrigin,
};
use beamshift_contracts::{HarnessId, InvalidHarnessId, ReasoningEffortLevel};
use beamshift_harness::{
    BoxFuture, CancelSessionPolicy, CompactSupport, DriverError, DriverTurnEvent, ForkSupport,
    HarnessCapabilities, HarnessDescriptor, HarnessDiscovery, HarnessDriver, HarnessLayer,
    HarnessLayerError, HarnessManifest, ImagePromptSupport, LiveSessionHandle, SessionCommand,
    SessionStartSpec, StartedSession, TurnEventSink, reply_oneshot,
};
use beamshift_registry::Registry;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{DuplexStream, duplex};
use tokio::signal::unix::{SignalKind, signal};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::{WebSocketStream, accept_async, client_async};

use crate::client::{DiscoveryCoalescer, run_connection};
use crate::relay::OutboundRelay;
use crate::session_worker::SessionRegistry;

#[derive(Debug)]
enum MultiplexTestError {
    Io(io::Error),
    Json(serde_json::Error),
    Ws(Box<tokio_tungstenite::tungstenite::Error>),
    Layer(HarnessLayerError),
    InvalidHarness(InvalidHarnessId),
    InvalidSessionKey(InvalidSessionKey),
    Join(tokio::task::JoinError),
    OneshotRecv(oneshot::error::RecvError),
    Protocol(&'static str),
}

impl fmt::Display for MultiplexTestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(err) => err.fmt(formatter),
            Self::Json(err) => err.fmt(formatter),
            Self::Ws(err) => err.fmt(formatter),
            Self::Layer(err) => err.fmt(formatter),
            Self::InvalidHarness(err) => err.fmt(formatter),
            Self::InvalidSessionKey(err) => err.fmt(formatter),
            Self::Join(err) => err.fmt(formatter),
            Self::OneshotRecv(err) => err.fmt(formatter),
            Self::Protocol(msg) => formatter.write_str(msg),
        }
    }
}

impl Error for MultiplexTestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Json(err) => Some(err),
            Self::Ws(err) => Some(err),
            Self::Layer(err) => Some(err),
            Self::InvalidHarness(err) => Some(err),
            Self::InvalidSessionKey(err) => Some(err),
            Self::Join(err) => Some(err),
            Self::OneshotRecv(err) => Some(err),
            Self::Protocol(_) => None,
        }
    }
}

impl From<io::Error> for MultiplexTestError {
    fn from(err: io::Error) -> Self {
        Self::Io(err)
    }
}

impl From<serde_json::Error> for MultiplexTestError {
    fn from(err: serde_json::Error) -> Self {
        Self::Json(err)
    }
}

impl From<tokio_tungstenite::tungstenite::Error> for MultiplexTestError {
    fn from(err: tokio_tungstenite::tungstenite::Error) -> Self {
        Self::Ws(Box::new(err))
    }
}

impl From<HarnessLayerError> for MultiplexTestError {
    fn from(err: HarnessLayerError) -> Self {
        Self::Layer(err)
    }
}

impl From<InvalidHarnessId> for MultiplexTestError {
    fn from(err: InvalidHarnessId) -> Self {
        Self::InvalidHarness(err)
    }
}

impl From<InvalidSessionKey> for MultiplexTestError {
    fn from(err: InvalidSessionKey) -> Self {
        Self::InvalidSessionKey(err)
    }
}

impl From<tokio::task::JoinError> for MultiplexTestError {
    fn from(err: tokio::task::JoinError) -> Self {
        Self::Join(err)
    }
}

impl From<oneshot::error::RecvError> for MultiplexTestError {
    fn from(err: oneshot::error::RecvError) -> Self {
        Self::OneshotRecv(err)
    }
}

const TEST_CAPS: HarnessCapabilities = HarnessCapabilities {
    fork: ForkSupport::Unsupported,
    compact: CompactSupport::Unsupported,
    native_session_resume: false,
    image_prompt_support: ImagePromptSupport::Unsupported,
    loads_guest_vm_prompt_natively: false,
    supports_mid_turn_steer: true,
    cancel_session_policy: CancelSessionPolicy::KeepSession,
};

const MOCK_DESCRIPTOR: HarnessDescriptor = HarnessDescriptor {
    id: "pi",
    display_name: "Mock",
    short_label: "MK",
    vendor: None,
    package_name: "mock-pkg",
    binary_name: "mock-bin",
    mcp_config_env_var: None,
    mcp_schema_path_prefix: None,
    terminal_entrypoints: &[],
    accent_css_var: "--live",
    sort_order: 10,
    capabilities: TEST_CAPS,
};

struct DriverSharedState {
    next_session_num: AtomicU64,
    live_sessions: AtomicUsize,
    started_specs: Mutex<Vec<(String, SessionStartSpec)>>,
    lifecycle_events: Mutex<Vec<String>>,
    turn_releases: Mutex<HashMap<String, oneshot::Sender<Option<oneshot::Sender<()>>>>>,
    close_gates: Mutex<HashMap<String, oneshot::Receiver<()>>>,
    close_entered: Mutex<HashMap<String, oneshot::Sender<()>>>,
    panic_on_start_cwds: Mutex<HashSet<String>>,
    session_sinks: Mutex<HashMap<String, Arc<dyn TurnEventSink>>>,
}

impl DriverSharedState {
    fn new() -> Self {
        Self {
            next_session_num: AtomicU64::new(0),
            live_sessions: AtomicUsize::new(0),
            started_specs: Mutex::new(Vec::new()),
            lifecycle_events: Mutex::new(Vec::new()),
            turn_releases: Mutex::new(HashMap::new()),
            close_gates: Mutex::new(HashMap::new()),
            close_entered: Mutex::new(HashMap::new()),
            panic_on_start_cwds: Mutex::new(HashSet::new()),
            session_sinks: Mutex::new(HashMap::new()),
        }
    }

    fn emit_session_event(
        &self,
        session_id: &str,
        event: DriverTurnEvent,
    ) -> Result<(), MultiplexTestError> {
        let sink = lock_unpoison(&self.session_sinks)
            .get(session_id)
            .cloned()
            .ok_or(MultiplexTestError::Protocol("session event sink missing"))?;
        sink.emit(event);
        Ok(())
    }

    fn arm_start_panic(&self, cwd: &str) {
        assert!(lock_unpoison(&self.panic_on_start_cwds).insert(cwd.to_owned()));
    }

    fn release_turn(&self, turn_id: &str) -> Result<(), MultiplexTestError> {
        let sender = lock_unpoison(&self.turn_releases)
            .remove(turn_id)
            .ok_or(MultiplexTestError::Protocol("turn release handle missing"))?;
        if let Err(unsent) = sender.send(None) {
            drop(unsent);
            return Err(MultiplexTestError::Protocol("turn receiver dropped"));
        }
        Ok(())
    }

    async fn release_turn_and_wait(&self, turn_id: &str) -> Result<(), MultiplexTestError> {
        let sender = lock_unpoison(&self.turn_releases)
            .remove(turn_id)
            .ok_or(MultiplexTestError::Protocol("turn release handle missing"))?;
        let (done_tx, done_rx) = oneshot::channel();
        if let Err(unsent) = sender.send(Some(done_tx)) {
            drop(unsent);
            return Err(MultiplexTestError::Protocol("turn receiver dropped"));
        }
        done_rx.await?;
        Ok(())
    }

    fn arm_close_gate(&self, session_id: &str) -> (oneshot::Receiver<()>, oneshot::Sender<()>) {
        let (entered_tx, entered_rx) = oneshot::channel();
        let (gate_tx, gate_rx) = oneshot::channel();
        assert!(
            lock_unpoison(&self.close_entered)
                .insert(session_id.to_owned(), entered_tx)
                .is_none()
        );
        assert!(
            lock_unpoison(&self.close_gates)
                .insert(session_id.to_owned(), gate_rx)
                .is_none()
        );
        (entered_rx, gate_tx)
    }

    fn live_count(&self) -> usize {
        self.live_sessions.load(Ordering::SeqCst)
    }

    fn started_specs(&self) -> Vec<(String, SessionStartSpec)> {
        lock_unpoison(&self.started_specs).clone()
    }

    fn lifecycle_events(&self) -> Vec<String> {
        lock_unpoison(&self.lifecycle_events).clone()
    }
}

struct SessionExitGuard {
    session_id: String,
    state: Arc<DriverSharedState>,
}

impl Drop for SessionExitGuard {
    fn drop(&mut self) {
        let prev = self.state.live_sessions.fetch_sub(1, Ordering::SeqCst);
        assert!(prev >= 1);
        lock_unpoison(&self.state.lifecycle_events).push(format!("exit:{}", self.session_id));
    }
}

struct ControlledDriver {
    state: Arc<DriverSharedState>,
}

impl HarnessDriver for ControlledDriver {
    fn descriptor(&self) -> &'static HarnessDescriptor {
        &MOCK_DESCRIPTOR
    }

    fn discover(
        &self,
        manifest: &HarnessManifest,
    ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>> {
        assert_eq!(manifest.binary_for(self.descriptor()), None);
        Box::pin(async { Ok(HarnessDiscovery::default()) })
    }

    fn start_session(
        &self,
        spec: SessionStartSpec,
        _manifest: &HarnessManifest,
        events: Arc<dyn TurnEventSink>,
    ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
        let state = Arc::clone(&self.state);
        Box::pin(async move {
            assert!(
                !lock_unpoison(&state.panic_on_start_cwds).remove(&spec.cwd),
                "simulated harness start_session panic for {}",
                spec.cwd
            );
            let num = state.next_session_num.fetch_add(1, Ordering::SeqCst) + 1;
            let session_id = format!("sess-{num}");
            let prev = state.live_sessions.fetch_add(1, Ordering::SeqCst);
            assert!(prev < usize::MAX);
            lock_unpoison(&state.started_specs).push((session_id.clone(), spec));
            lock_unpoison(&state.lifecycle_events).push(format!("start:{session_id}"));
            assert!(
                lock_unpoison(&state.session_sinks)
                    .insert(session_id.clone(), Arc::clone(&events))
                    .is_none()
            );

            let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
            let actor_state = Arc::clone(&state);
            let actor_sid = session_id.clone();
            let task = tokio::spawn(run_mock_session(actor_sid, actor_state, events, cmd_rx));
            Ok(StartedSession {
                session_id,
                commands: Vec::new(),
                handle: LiveSessionHandle::new(cmd_tx, task),
            })
        })
    }
}

struct ActiveMockTurn {
    turn_id: String,
    prompt: String,
    release_rx: oneshot::Receiver<Option<oneshot::Sender<()>>>,
}

async fn run_mock_session(
    session_id: String,
    state: Arc<DriverSharedState>,
    events: Arc<dyn TurnEventSink>,
    mut cmd_rx: mpsc::UnboundedReceiver<SessionCommand>,
) {
    let exit_guard = SessionExitGuard {
        session_id: session_id.clone(),
        state: Arc::clone(&state),
    };
    let mut active_turn: Option<ActiveMockTurn> = None;

    loop {
        if let Some(mut turn) = active_turn.take() {
            tokio::select! {
                release = &mut turn.release_rx => {
                    if let Ok(done_tx) = release {
                        events.emit(DriverTurnEvent {
                            turn_id: turn.turn_id.clone(),
                            event: HarnessTurnEvent::TextDelta {
                                stream_id: String::from("s1"),
                                delta: format!("end:{}", turn.prompt),
                            },
                        });
                        events.emit(DriverTurnEvent {
                            turn_id: turn.turn_id,
                            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
                        });
                        if let Some(done_tx) = done_tx
                            && done_tx.send(()).is_err()
                        {
                            tracing::debug!("turn completion observer dropped");
                        }
                    }
                }
                cmd = cmd_rx.recv() => {
                    let Some(cmd) = cmd else {
                        break;
                    };
                    if handle_command_during_turn(
                        &session_id,
                        &state,
                        &events,
                        cmd,
                        &mut turn,
                        &mut active_turn,
                    )
                    .await
                    {
                        break;
                    }
                }
            }
        } else {
            let Some(cmd) = cmd_rx.recv().await else {
                break;
            };
            if handle_idle_command(&session_id, &state, &events, cmd, &mut active_turn).await {
                break;
            }
        }
    }
    drop(exit_guard);
}

fn handle_steer_during_turn(
    turn: &ActiveMockTurn,
    request: &beamshift_harness::SteerTurnRequest,
    reply: oneshot::Sender<Result<Option<u64>, DriverError>>,
    events: &Arc<dyn TurnEventSink>,
) {
    if turn.turn_id != request.turn_id {
        reply_oneshot(reply, Err(DriverError::NoActiveTurn));
        return;
    }
    if request.prompt == "flush-before-ack" {
        events.emit(DriverTurnEvent {
            turn_id: turn.turn_id.clone(),
            event: HarnessTurnEvent::TextEnd {
                stream_id: String::from("s1"),
                content: format!("start:{}", turn.prompt),
            },
        });
        let flushed_seq = events.current_event_seq(&turn.turn_id);
        reply_oneshot(reply, Ok(flushed_seq));
        for event in [
            HarnessTurnEvent::TextStart {
                stream_id: String::from("s2"),
            },
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("s2"),
                delta: String::from("post-steer"),
            },
            HarnessTurnEvent::TextEnd {
                stream_id: String::from("s2"),
                content: String::from("post-steer"),
            },
        ] {
            events.emit(DriverTurnEvent {
                turn_id: turn.turn_id.clone(),
                event,
            });
        }
    } else {
        let flushed_seq = events.current_event_seq(&turn.turn_id);
        reply_oneshot(reply, Ok(flushed_seq));
        events.emit(DriverTurnEvent {
            turn_id: turn.turn_id.clone(),
            event: HarnessTurnEvent::TextDelta {
                stream_id: String::from("s1"),
                delta: format!("steer:{}", request.prompt),
            },
        });
    }
}

async fn handle_command_during_turn(
    session_id: &str,
    state: &Arc<DriverSharedState>,
    events: &Arc<dyn TurnEventSink>,
    cmd: SessionCommand,
    turn: &mut ActiveMockTurn,
    active_turn: &mut Option<ActiveMockTurn>,
) -> bool {
    match cmd {
        SessionCommand::CancelTurn { turn_id, reply } => {
            if turn.turn_id == turn_id {
                assert!(
                    lock_unpoison(&state.turn_releases)
                        .remove(&turn_id)
                        .is_some()
                );
                reply_oneshot(reply, Ok(()));
                events.emit(DriverTurnEvent {
                    turn_id,
                    event: HarnessTurnEvent::TurnCompleted { cancelled: true },
                });
            } else {
                reply_oneshot(reply, Ok(()));
                *active_turn = Some(ActiveMockTurn {
                    turn_id: std::mem::take(&mut turn.turn_id),
                    prompt: std::mem::take(&mut turn.prompt),
                    release_rx: std::mem::replace(&mut turn.release_rx, oneshot::channel().1),
                });
            }
            false
        }
        SessionCommand::SteerTurn { request, reply } => {
            handle_steer_during_turn(turn, &request, reply, events);
            *active_turn = Some(ActiveMockTurn {
                turn_id: std::mem::take(&mut turn.turn_id),
                prompt: std::mem::take(&mut turn.prompt),
                release_rx: std::mem::replace(&mut turn.release_rx, oneshot::channel().1),
            });
            false
        }
        SessionCommand::Close { reply } => {
            assert!(
                lock_unpoison(&state.turn_releases)
                    .remove(&turn.turn_id)
                    .is_some()
            );
            run_close_gate(session_id, state).await;
            reply_oneshot(reply, Ok(()));
            true
        }
        SessionCommand::RunTurn { reply, .. } | SessionCommand::RunCommand { reply, .. } => {
            reply_oneshot(reply, Err(DriverError::TurnAlreadyRunning));
            *active_turn = Some(ActiveMockTurn {
                turn_id: std::mem::take(&mut turn.turn_id),
                prompt: std::mem::take(&mut turn.prompt),
                release_rx: std::mem::replace(&mut turn.release_rx, oneshot::channel().1),
            });
            false
        }
        SessionCommand::ForkSession { reply, .. }
        | SessionCommand::CompactSession { reply, .. } => {
            reply_oneshot(reply, Err(DriverError::TurnAlreadyRunning));
            *active_turn = Some(ActiveMockTurn {
                turn_id: std::mem::take(&mut turn.turn_id),
                prompt: std::mem::take(&mut turn.prompt),
                release_rx: std::mem::replace(&mut turn.release_rx, oneshot::channel().1),
            });
            false
        }
    }
}

async fn handle_idle_command(
    session_id: &str,
    state: &Arc<DriverSharedState>,
    events: &Arc<dyn TurnEventSink>,
    cmd: SessionCommand,
    active_turn: &mut Option<ActiveMockTurn>,
) -> bool {
    match cmd {
        SessionCommand::RunTurn { request, reply } => {
            let (release_tx, release_rx) = oneshot::channel();
            assert!(
                lock_unpoison(&state.turn_releases)
                    .insert(request.turn_id.clone(), release_tx)
                    .is_none()
            );
            reply_oneshot(reply, Ok(()));
            events.emit(DriverTurnEvent {
                turn_id: request.turn_id.clone(),
                event: HarnessTurnEvent::TextDelta {
                    stream_id: String::from("s1"),
                    delta: format!("start:{}", request.prompt),
                },
            });
            *active_turn = Some(ActiveMockTurn {
                turn_id: request.turn_id,
                prompt: request.prompt,
                release_rx,
            });
            false
        }
        SessionCommand::RunCommand { request, reply } => {
            let outcome = match MOCK_DESCRIPTOR.harness_id() {
                Ok(harness) => Err(DriverError::CommandUnsupported {
                    harness,
                    command: request.name,
                    reason: String::from("not implemented in mock driver"),
                }),
                Err(_) => Err(DriverError::Protocol {
                    message: format!("unsupported command {}", request.name),
                }),
            };
            reply_oneshot(reply, outcome);
            false
        }
        SessionCommand::CancelTurn { reply, .. } => {
            reply_oneshot(reply, Ok(()));
            false
        }
        SessionCommand::SteerTurn { reply, .. } => {
            reply_oneshot(reply, Err(DriverError::NoActiveTurn));
            false
        }
        SessionCommand::ForkSession { reply, .. } => {
            reply_oneshot(reply, Ok(format!("{session_id}-fork")));
            false
        }
        SessionCommand::CompactSession { reply, .. } => {
            reply_oneshot(reply, Ok(format!("{session_id}-summary")));
            false
        }
        SessionCommand::Close { reply } => {
            run_close_gate(session_id, state).await;
            reply_oneshot(reply, Ok(()));
            true
        }
    }
}

async fn run_close_gate(session_id: &str, state: &Arc<DriverSharedState>) {
    if let Some(entered_tx) = lock_unpoison(&state.close_entered).remove(session_id)
        && entered_tx.send(()).is_err()
    {
        tracing::debug!(%session_id, "close gate observer dropped before close entered");
    }
    let gate = lock_unpoison(&state.close_gates).remove(session_id);
    if let Some(gate_rx) = gate
        && gate_rx.await.is_err()
    {
        tracing::debug!(%session_id, "close gate sender dropped before release");
    }
}

struct DisconnectedAgentd {
    driver_state: Arc<DriverSharedState>,
    coalescer: Arc<DiscoveryCoalescer>,
    relay: Arc<OutboundRelay>,
    cancel_tx: watch::Sender<bool>,
    sessions: SessionRegistry,
}

impl DisconnectedAgentd {
    async fn reconnect(
        self,
    ) -> Result<(AgentdHarness, Vec<LiveSessionSnapshot>), MultiplexTestError> {
        let (host_io, client_io) = duplex(64 * 1024);
        let server_task = tokio::spawn(accept_async(host_io));
        let (client_ws, _) = client_async("ws://localhost/agentd", client_io).await?;
        let host_ws = server_task.await??;

        let coalescer = Arc::clone(&self.coalescer);
        let relay = Arc::clone(&self.relay);
        let mut sessions = self.sessions;
        let conn_task = tokio::spawn(async move {
            let Ok(mut sigterm) = signal(SignalKind::terminate()) else {
                return (false, sessions);
            };
            let shutdown =
                run_connection(client_ws, coalescer, relay, &mut sessions, &mut sigterm).await;
            (shutdown, sessions)
        });

        let mut harness = AgentdHarness {
            host_ws,
            driver_state: self.driver_state,
            coalescer: self.coalescer,
            relay: self.relay,
            cancel_tx: self.cancel_tx,
            conn_task,
        };
        let hello = harness.recv().await?;
        match hello {
            AgentdToHost::Hello {
                protocol_version,
                capabilities,
            } => {
                assert_eq!(protocol_version, AGENT_PROTOCOL_VERSION);
                let parsed: BTreeSet<AgentCapability> = capabilities
                    .iter()
                    .filter_map(|cap| cap.parse::<AgentCapability>().ok())
                    .collect();
                assert!(parsed.contains(&AgentCapability::Multiplex));
                assert!(parsed.contains(&AgentCapability::ReconnectResume));
            }
            _ => return Err(MultiplexTestError::Protocol("expected hello frame first")),
        }
        let AgentdToHost::ActiveSessionsSnapshot { sessions: snapshot } = harness.recv().await?
        else {
            return Err(MultiplexTestError::Protocol(
                "expected active_sessions_snapshot immediately after hello",
            ));
        };
        Ok((harness, snapshot))
    }

    async fn shutdown_daemon(self) -> Arc<DriverSharedState> {
        if self.cancel_tx.send(true).is_err() {
            tracing::debug!("all test workers exited before daemon shutdown");
        }
        self.sessions.shutdown_all().await;
        self.driver_state
    }
}

struct AgentdHarness {
    host_ws: WebSocketStream<DuplexStream>,
    driver_state: Arc<DriverSharedState>,
    coalescer: Arc<DiscoveryCoalescer>,
    relay: Arc<OutboundRelay>,
    cancel_tx: watch::Sender<bool>,
    conn_task: JoinHandle<(bool, SessionRegistry)>,
}

impl AgentdHarness {
    async fn start() -> Result<Self, MultiplexTestError> {
        let driver_state = Arc::new(DriverSharedState::new());
        let mut registry = Registry::new();
        registry.push::<dyn HarnessDriver>(Arc::new(ControlledDriver {
            state: Arc::clone(&driver_state),
        }));
        let layer = Arc::new(HarnessLayer::from_registry(
            &registry,
            HarnessManifest::default(),
        )?);
        let coalescer = Arc::new(DiscoveryCoalescer::new(Arc::clone(&layer)));
        let relay = Arc::new(OutboundRelay::new());
        let (cancel_tx, cancel_rx) = watch::channel(false);
        let sessions = SessionRegistry::new(layer, Arc::clone(&relay), cancel_rx);

        let disconnected = DisconnectedAgentd {
            driver_state,
            coalescer,
            relay,
            cancel_tx,
            sessions,
        };
        let (harness, initial_snapshot) = disconnected.reconnect().await?;
        assert!(initial_snapshot.is_empty());
        Ok(harness)
    }

    async fn send(&mut self, msg: &HostToAgentd) -> Result<(), MultiplexTestError> {
        let encoded = serde_json::to_string(msg)?;
        self.send_raw_text(&encoded).await
    }

    async fn send_raw_text(&mut self, text: &str) -> Result<(), MultiplexTestError> {
        self.host_ws.send(Message::Text(text.into())).await?;
        Ok(())
    }

    async fn recv(&mut self) -> Result<AgentdToHost, MultiplexTestError> {
        while let Some(frame) = self.host_ws.next().await {
            if let Message::Text(text) = frame? {
                return Ok(serde_json::from_str(text.as_str())?);
            }
        }
        Err(MultiplexTestError::Protocol(
            "websocket closed before expected message",
        ))
    }

    async fn disconnect(mut self) -> Result<DisconnectedAgentd, MultiplexTestError> {
        self.host_ws.close(None).await?;
        drop(self.host_ws);
        let (shutdown_flag, sessions) = self.conn_task.await?;
        assert!(!shutdown_flag);
        Ok(DisconnectedAgentd {
            driver_state: self.driver_state,
            coalescer: self.coalescer,
            relay: self.relay,
            cancel_tx: self.cancel_tx,
            sessions,
        })
    }

    async fn shutdown(self) -> Result<Arc<DriverSharedState>, MultiplexTestError> {
        let disconnected = self.disconnect().await?;
        Ok(disconnected.shutdown_daemon().await)
    }
}

fn test_spec(
    cwd: &str,
    mcp_config_path: Option<&str>,
    disable_subagents: bool,
) -> Result<StartSessionSpec, MultiplexTestError> {
    Ok(StartSessionSpec {
        harness: HarnessId::parse("pi")?,
        cwd: cwd.to_owned(),
        session_dir: format!("{cwd}/sessions"),
        attachments_root: None,
        resume_session_id: None,
        fork_on_resume: false,
        model: String::from("mock-model"),
        reasoning_effort: ReasoningEffortLevel::High,
        system_prompt_append: None,
        mcp_config_path: mcp_config_path.map(str::to_owned),
        beamshift_mcp_config_path: None,
        tool_policy: beamshift_agent_protocol::ProtocolToolPolicy {
            disable_subagents,
            disable_tools: false,
            read_only: false,
        },
    })
}

async fn start_session_expect_ready(
    harness: &mut AgentdHarness,
    request_id: &str,
    session_key: &SessionKey,
    spec: StartSessionSpec,
) -> Result<String, MultiplexTestError> {
    harness
        .send(&HostToAgentd::StartSession {
            request_id: request_id.to_owned(),
            session_key: session_key.clone(),
            spec,
        })
        .await?;
    match harness.recv().await? {
        AgentdToHost::SessionReady {
            request_id: got_req,
            session_key: got_key,
            session_id,
            ..
        } => {
            assert_eq!(got_req, request_id);
            assert_eq!(got_key, *session_key);
            Ok(session_id)
        }
        _ => Err(MultiplexTestError::Protocol("expected SessionReady")),
    }
}

async fn send_run_turn(
    harness: &mut AgentdHarness,
    request_id: &str,
    session_key: &SessionKey,
    turn_id: &str,
    prompt: &str,
) -> Result<(), MultiplexTestError> {
    harness
        .send(&HostToAgentd::RunTurn {
            request_id: request_id.to_owned(),
            session_key: session_key.clone(),
            turn_id: turn_id.to_owned(),
            prompt: prompt.to_owned(),
            attachments: Vec::new(),
            model: None,
            reasoning_effort: None,
        })
        .await
}

async fn await_turns_started(
    harness: &mut AgentdHarness,
    count: usize,
) -> Result<(Vec<(SessionKey, String)>, Vec<(SessionKey, String, String)>), MultiplexTestError> {
    let mut accepted = Vec::new();
    let mut started_deltas = Vec::new();
    while accepted.len() < count || started_deltas.len() < count {
        match harness.recv().await? {
            AgentdToHost::TurnAccepted {
                session_key,
                turn_id,
                ..
            } => accepted.push((session_key, turn_id)),
            AgentdToHost::TurnEvent {
                session_key,
                turn_id,
                event_seq,
                event: HarnessTurnEvent::TextDelta { delta, .. },
            } => {
                assert_eq!(event_seq, Some(1));
                started_deltas.push((session_key, turn_id, delta));
            }
            _ => return Err(MultiplexTestError::Protocol("unexpected startup message")),
        }
    }
    Ok((accepted, started_deltas))
}

async fn recv_command_error(
    harness: &mut AgentdHarness,
    expected_request_id: &str,
    expected_code: AgentErrorCode,
) -> Result<(), MultiplexTestError> {
    match harness.recv().await? {
        AgentdToHost::CommandError {
            request_id, code, ..
        } => {
            assert_eq!(request_id, expected_request_id);
            assert_eq!(code, expected_code);
            Ok(())
        }
        _ => Err(MultiplexTestError::Protocol("expected CommandError")),
    }
}

async fn recv_turn_finish_events(
    harness: &mut AgentdHarness,
    expected_key: &SessionKey,
    expected_turn_id: &str,
) -> Result<Vec<HarnessTurnEvent>, MultiplexTestError> {
    let mut events = Vec::new();
    while events.len() < 2 {
        match harness.recv().await? {
            AgentdToHost::TurnEvent {
                session_key,
                turn_id,
                event_seq,
                event,
            } => {
                assert!(event_seq.is_some());
                assert_eq!(session_key, *expected_key);
                assert_eq!(turn_id, expected_turn_id);
                events.push(event);
            }
            _ => {
                return Err(MultiplexTestError::Protocol(
                    "expected turn completion events",
                ));
            }
        }
    }
    Ok(events)
}

#[tokio::test]
async fn concurrent_sessions_stream_interleaved_turn_events_by_session_key()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sub1 = SessionKey::parse("subagent-1")?;

    let primary_sid = start_session_expect_ready(
        &mut harness,
        "s-p",
        &primary,
        test_spec("/work/p", None, true)?,
    )
    .await?;
    let sibling_sid = start_session_expect_ready(
        &mut harness,
        "s-1",
        &sub1,
        test_spec("/work/s1", None, true)?,
    )
    .await?;
    assert_ne!(primary_sid, sibling_sid);

    send_run_turn(&mut harness, "r-p", &primary, "turn-p", "alpha").await?;
    send_run_turn(&mut harness, "r-s", &sub1, "turn-s", "beta").await?;

    let (accepted, started_deltas) = await_turns_started(&mut harness, 2).await?;
    assert!(accepted.contains(&(primary.clone(), String::from("turn-p"))));
    assert!(accepted.contains(&(sub1.clone(), String::from("turn-s"))));
    assert!(started_deltas.contains(&(
        primary.clone(),
        String::from("turn-p"),
        String::from("start:alpha"),
    )));
    assert!(started_deltas.contains(&(
        sub1.clone(),
        String::from("turn-s"),
        String::from("start:beta"),
    )));

    harness.driver_state.release_turn("turn-s")?;
    let sub_finished = recv_turn_finish_events(&mut harness, &sub1, "turn-s").await?;
    assert_eq!(
        sub_finished,
        vec![
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("s1"),
                delta: String::from("end:beta"),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ]
    );

    harness.driver_state.release_turn("turn-p")?;
    let primary_finished = recv_turn_finish_events(&mut harness, &primary, "turn-p").await?;
    assert_eq!(
        primary_finished,
        vec![
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("s1"),
                delta: String::from("end:alpha"),
            },
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ]
    );

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn cancelling_one_session_does_not_disturb_sibling_session() -> Result<(), MultiplexTestError>
{
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sub1 = SessionKey::parse("subagent-1")?;

    let primary_sid = start_session_expect_ready(
        &mut harness,
        "s-p",
        &primary,
        test_spec("/work/p", None, true)?,
    )
    .await?;
    let sibling_sid = start_session_expect_ready(
        &mut harness,
        "s-1",
        &sub1,
        test_spec("/work/s1", None, true)?,
    )
    .await?;
    assert_ne!(primary_sid, sibling_sid);

    send_run_turn(&mut harness, "r-p", &primary, "turn-p", "primary").await?;
    send_run_turn(&mut harness, "r-s", &sub1, "turn-s", "sibling").await?;
    let (accepted, _) = await_turns_started(&mut harness, 2).await?;
    assert_eq!(accepted.len(), 2);

    harness
        .send(&HostToAgentd::CancelTurn {
            request_id: String::from("c-p"),
            session_key: primary.clone(),
            turn_id: String::from("turn-p"),
        })
        .await?;

    match harness.recv().await? {
        AgentdToHost::TurnEvent {
            session_key,
            turn_id,
            event_seq,
            event: HarnessTurnEvent::TurnCompleted { cancelled },
        } => {
            assert_eq!(event_seq, Some(2));
            assert_eq!(session_key, primary);
            assert_eq!(turn_id, "turn-p");
            assert!(cancelled);
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected cancelled primary turn",
            ));
        }
    }

    harness.driver_state.release_turn("turn-s")?;
    let sibling_events = recv_turn_finish_events(&mut harness, &sub1, "turn-s").await?;
    assert_eq!(
        sibling_events.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
    );

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn closing_sibling_cleans_up_worker_and_rejects_further_turns_without_disturbing_primary()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sub1 = SessionKey::parse("subagent-1")?;

    let primary_sid = start_session_expect_ready(
        &mut harness,
        "s-p",
        &primary,
        test_spec("/work/p", None, true)?,
    )
    .await?;
    let sibling_sid = start_session_expect_ready(
        &mut harness,
        "s-1",
        &sub1,
        test_spec("/work/s1", None, true)?,
    )
    .await?;
    assert_ne!(primary_sid, sibling_sid);
    assert_eq!(harness.driver_state.live_count(), 2);

    send_run_turn(&mut harness, "r-p", &primary, "turn-p", "still-running").await?;
    let (accepted, _) = await_turns_started(&mut harness, 1).await?;
    assert_eq!(accepted, vec![(primary.clone(), String::from("turn-p"))]);

    harness
        .send(&HostToAgentd::CloseSession {
            request_id: String::from("close-s1"),
            session_key: sub1.clone(),
        })
        .await?;

    match harness.recv().await? {
        AgentdToHost::SessionClosed {
            request_id,
            session_key,
        } => {
            assert_eq!(request_id, "close-s1");
            assert_eq!(session_key, sub1);
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected SessionClosed for sub1",
            ));
        }
    }
    assert_eq!(harness.driver_state.live_count(), 1);

    send_run_turn(&mut harness, "r-s-after-close", &sub1, "turn-s2", "nope").await?;
    recv_command_error(
        &mut harness,
        "r-s-after-close",
        AgentErrorCode::SessionNotActive,
    )
    .await?;

    harness.driver_state.release_turn("turn-p")?;
    let finished = recv_turn_finish_events(&mut harness, &primary, "turn-p").await?;
    assert_eq!(
        finished.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
    );

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn restarting_primary_with_new_spec_keeps_sibling_running() -> Result<(), MultiplexTestError>
{
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sub1 = SessionKey::parse("subagent-1")?;

    let initial_primary_sid = start_session_expect_ready(
        &mut harness,
        "s-p1",
        &primary,
        test_spec("/work/p1", Some("/run/mcp-p1.json"), true)?,
    )
    .await?;
    let sibling_sid = start_session_expect_ready(
        &mut harness,
        "s-1",
        &sub1,
        test_spec("/work/s1", Some("/run/mcp-s1.json"), false)?,
    )
    .await?;
    assert_ne!(initial_primary_sid, sibling_sid);

    send_run_turn(&mut harness, "r-s", &sub1, "turn-s", "keep-alive").await?;
    let (accepted, _) = await_turns_started(&mut harness, 1).await?;
    assert_eq!(accepted, vec![(sub1.clone(), String::from("turn-s"))]);

    let restarted_primary_sid = start_session_expect_ready(
        &mut harness,
        "s-p2",
        &primary,
        test_spec("/work/p2", Some("/run/mcp-p2.json"), false)?,
    )
    .await?;
    assert_eq!(harness.driver_state.live_count(), 2);

    let specs = harness.driver_state.started_specs();
    let restarted = specs
        .iter()
        .find(|(sid, _)| sid == &restarted_primary_sid)
        .ok_or(MultiplexTestError::Protocol("missing restarted spec"))?;
    assert_eq!(restarted.1.cwd, "/work/p2");
    assert_eq!(
        restarted.1.mcp_config_path.as_deref(),
        Some("/run/mcp-p2.json")
    );
    assert!(!restarted.1.tool_policy.disable_subagents);

    harness.driver_state.release_turn("turn-s")?;
    let finished = recv_turn_finish_events(&mut harness, &sub1, "turn-s").await?;
    assert_eq!(
        finished.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
    );

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn rapid_close_and_restart_same_key_serializes_cleanly() -> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let sub1 = SessionKey::parse("subagent-1")?;
    let sid_s1 = start_session_expect_ready(
        &mut harness,
        "s-1",
        &sub1,
        test_spec("/work/s1", Some("/run/mcp-s1.json"), false)?,
    )
    .await?;

    let (close_entered_rx, close_gate_tx) = harness.driver_state.arm_close_gate(&sid_s1);
    harness
        .send(&HostToAgentd::CloseSession {
            request_id: String::from("close-s1"),
            session_key: sub1.clone(),
        })
        .await?;
    harness
        .send(&HostToAgentd::StartSession {
            request_id: String::from("restart-s1"),
            session_key: sub1.clone(),
            spec: test_spec("/work/s1-v2", Some("/run/mcp-s1-v2.json"), true)?,
        })
        .await?;

    close_entered_rx.await?;
    close_gate_tx
        .send(())
        .map_err(|()| MultiplexTestError::Protocol("close gate receiver dropped"))?;

    let first = harness.recv().await?;
    let second = harness.recv().await?;
    match (first, second) {
        (
            AgentdToHost::SessionClosed {
                request_id: close_req,
                session_key: close_key,
            },
            AgentdToHost::SessionReady {
                request_id: start_req,
                session_key: start_key,
                session_id: sid_s2,
                ..
            },
        ) => {
            assert_eq!(close_req, "close-s1");
            assert_eq!(close_key, sub1);
            assert_eq!(start_req, "restart-s1");
            assert_eq!(start_key, sub1);

            let events = harness.driver_state.lifecycle_events();
            let exit_idx = events
                .iter()
                .position(|entry| entry == &format!("exit:{sid_s1}"))
                .ok_or(MultiplexTestError::Protocol("missing old session exit"))?;
            let start_idx = events
                .iter()
                .position(|entry| entry == &format!("start:{sid_s2}"))
                .ok_or(MultiplexTestError::Protocol("missing new session start"))?;
            assert!(exit_idx < start_idx);
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected SessionClosed strictly before SessionReady on rapid restart",
            ));
        }
    }

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

async fn resume_turn_expect_accepted(
    harness: &mut AgentdHarness,
    request_id: &str,
    session_key: &SessionKey,
    turn_id: &str,
    after_seq: u64,
) -> Result<(), MultiplexTestError> {
    harness
        .send(&HostToAgentd::ResumeTurnStream {
            request_id: request_id.to_owned(),
            session_key: session_key.clone(),
            turn_id: turn_id.to_owned(),
            after_seq,
        })
        .await?;
    match harness.recv().await? {
        AgentdToHost::TurnAccepted {
            request_id: got_req,
            session_key: got_key,
            turn_id: got_turn,
        } => {
            assert_eq!(got_req, request_id);
            assert_eq!(got_key, *session_key);
            assert_eq!(got_turn, turn_id);
            Ok(())
        }
        _ => Err(MultiplexTestError::Protocol(
            "expected TurnAccepted for resume",
        )),
    }
}

async fn recv_sequenced_turn_events(
    harness: &mut AgentdHarness,
    expected_key: &SessionKey,
    expected_turn_id: &str,
    count: usize,
) -> Result<Vec<(Option<u64>, HarnessTurnEvent)>, MultiplexTestError> {
    let mut events = Vec::with_capacity(count);
    for _ in 0..count {
        match harness.recv().await? {
            AgentdToHost::TurnEvent {
                session_key,
                turn_id,
                event_seq,
                event,
            } => {
                assert_eq!(session_key, *expected_key);
                assert_eq!(turn_id, expected_turn_id);
                events.push((event_seq, event));
            }
            _ => return Err(MultiplexTestError::Protocol("expected turn event")),
        }
    }
    Ok(events)
}

async fn send_ack(
    harness: &mut AgentdHarness,
    session_key: &SessionKey,
    turn_id: &str,
    through_seq: u64,
) -> Result<(), MultiplexTestError> {
    harness
        .send(&HostToAgentd::AckTurnEvents {
            session_key: session_key.clone(),
            turn_id: turn_id.to_owned(),
            through_seq,
        })
        .await
}

fn expected_turn_finish(prompt: &str) -> Vec<(Option<u64>, HarnessTurnEvent)> {
    vec![
        (
            Some(2),
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("s1"),
                delta: format!("end:{prompt}"),
            },
        ),
        (
            Some(3),
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        ),
    ]
}

async fn verify_reconnected_turn_replay_and_ack(
    harness: &mut AgentdHarness,
    primary: &SessionKey,
    sub1: &SessionKey,
    sub2: &SessionKey,
) -> Result<(), MultiplexTestError> {
    harness
        .send(&HostToAgentd::ResumeTurnStream {
            request_id: String::from("res-missing"),
            session_key: sub2.clone(),
            turn_id: String::from("no-such-turn"),
            after_seq: 0,
        })
        .await?;
    recv_command_error(harness, "res-missing", AgentErrorCode::SessionNotActive).await?;

    resume_turn_expect_accepted(harness, "res-p", primary, "t-p", 1).await?;
    let primary_replayed = recv_sequenced_turn_events(harness, primary, "t-p", 2).await?;
    assert_eq!(primary_replayed, expected_turn_finish("alpha"));
    send_ack(harness, primary, "t-p", 3).await?;

    resume_turn_expect_accepted(harness, "res-1", sub1, "t-1", 1).await?;
    harness.driver_state.release_turn("t-1")?;
    let sub1_live = recv_sequenced_turn_events(harness, sub1, "t-1", 2).await?;
    assert_eq!(sub1_live, expected_turn_finish("beta"));
    send_ack(harness, sub1, "t-1", 3).await?;
    Ok(())
}

#[tokio::test]
async fn disconnect_preserves_sessions_and_replays_buffered_events_on_reconnect()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sub1 = SessionKey::parse("subagent-1")?;
    let sub2 = SessionKey::parse("subagent-2")?;
    let pi = HarnessId::parse("pi")?;

    let primary_sid = start_session_expect_ready(
        &mut harness,
        "s-p",
        &primary,
        test_spec("/work/p", None, true)?,
    )
    .await?;
    let first_sub_sid = start_session_expect_ready(
        &mut harness,
        "s-1",
        &sub1,
        test_spec("/work/s1", None, true)?,
    )
    .await?;
    let second_sub_sid = start_session_expect_ready(
        &mut harness,
        "s-2",
        &sub2,
        test_spec("/work/s2", None, true)?,
    )
    .await?;
    assert_eq!(harness.driver_state.live_count(), 3);

    send_run_turn(&mut harness, "r-p", &primary, "t-p", "alpha").await?;
    send_run_turn(&mut harness, "r-1", &sub1, "t-1", "beta").await?;
    let (accepted, _) = await_turns_started(&mut harness, 2).await?;
    assert_eq!(accepted.len(), 2);
    send_ack(&mut harness, &primary, "t-p", 1).await?;

    let disconnected = harness.disconnect().await?;
    assert_eq!(disconnected.driver_state.live_count(), 3);
    disconnected
        .driver_state
        .release_turn_and_wait("t-p")
        .await?;

    let (mut harness, snapshot) = disconnected.reconnect().await?;
    assert_eq!(
        snapshot,
        vec![
            LiveSessionSnapshot {
                session_key: primary.clone(),
                session_id: primary_sid,
                harness: pi.clone(),
                commands: Vec::new(),
                active_turn: Some(LiveTurnSnapshot {
                    turn_id: String::from("t-p"),
                    origin: TurnOrigin::Prompt,
                    completed: true,
                    first_available_seq: 2,
                    last_seq: 3,
                    buffered_count: 2,
                    background_tasks: Vec::new(),
                    waiting_for_background: false,
                }),
                completed_unacked_turns: Vec::new(),
            },
            LiveSessionSnapshot {
                session_key: sub1.clone(),
                session_id: first_sub_sid,
                harness: pi.clone(),
                commands: Vec::new(),
                active_turn: Some(LiveTurnSnapshot {
                    turn_id: String::from("t-1"),
                    origin: TurnOrigin::Prompt,
                    completed: false,
                    first_available_seq: 1,
                    last_seq: 1,
                    buffered_count: 1,
                    background_tasks: Vec::new(),
                    waiting_for_background: false,
                }),
                completed_unacked_turns: Vec::new(),
            },
            LiveSessionSnapshot {
                session_key: sub2.clone(),
                session_id: second_sub_sid,
                harness: pi,
                commands: Vec::new(),
                active_turn: None,
                completed_unacked_turns: Vec::new(),
            },
        ]
    );

    verify_reconnected_turn_replay_and_ack(&mut harness, &primary, &sub1, &sub2).await?;

    let disconnected_again = harness.disconnect().await?;
    assert_eq!(disconnected_again.driver_state.live_count(), 3);
    let (harness, cleared_snapshot) = disconnected_again.reconnect().await?;
    assert!(
        cleared_snapshot
            .iter()
            .all(|entry| entry.active_turn.is_none() && entry.completed_unacked_turns.is_empty())
    );

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn daemon_shutdown_cleans_up_all_concurrent_sessions() -> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sub1 = SessionKey::parse("subagent-1")?;
    let sub2 = SessionKey::parse("subagent-2")?;

    let primary_sid = start_session_expect_ready(
        &mut harness,
        "s-p",
        &primary,
        test_spec("/work/p", None, true)?,
    )
    .await?;
    let first_sub_sid = start_session_expect_ready(
        &mut harness,
        "s-1",
        &sub1,
        test_spec("/work/s1", None, true)?,
    )
    .await?;
    let second_sub_sid = start_session_expect_ready(
        &mut harness,
        "s-2",
        &sub2,
        test_spec("/work/s2", None, true)?,
    )
    .await?;
    assert_ne!(primary_sid, first_sub_sid);
    assert_ne!(first_sub_sid, second_sub_sid);
    assert_eq!(harness.driver_state.live_count(), 3);

    send_run_turn(&mut harness, "r-p", &primary, "t-p", "p").await?;
    send_run_turn(&mut harness, "r-1", &sub1, "t-1", "1").await?;
    let (accepted, _) = await_turns_started(&mut harness, 2).await?;
    assert_eq!(accepted.len(), 2);

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn panicked_session_worker_reaps_slot_and_allows_restart_without_disturbing_sibling()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let session_a = SessionKey::primary();
    let session_b = SessionKey::parse("session-b")?;

    let sibling_sid = start_session_expect_ready(
        &mut harness,
        "start-b",
        &session_b,
        test_spec("/work/b", None, true)?,
    )
    .await?;
    assert!(!sibling_sid.is_empty());

    send_run_turn(&mut harness, "turn-b-req", &session_b, "turn-b", "steady").await?;
    let (accepted_b, _) = await_turns_started(&mut harness, 1).await?;
    assert_eq!(
        accepted_b,
        vec![(session_b.clone(), String::from("turn-b"))]
    );

    harness.driver_state.arm_start_panic("/work/panic-a");
    harness
        .send(&HostToAgentd::StartSession {
            request_id: String::from("start-a-panic"),
            session_key: session_a.clone(),
            spec: test_spec("/work/panic-a", None, true)?,
        })
        .await?;
    recv_command_error(&mut harness, "start-a-panic", AgentErrorCode::Internal).await?;

    send_run_turn(
        &mut harness,
        "turn-a-before-restart",
        &session_a,
        "turn-a0",
        "stale",
    )
    .await?;
    recv_command_error(
        &mut harness,
        "turn-a-before-restart",
        AgentErrorCode::SessionNotActive,
    )
    .await?;

    let recovered_sid = start_session_expect_ready(
        &mut harness,
        "start-a-recover",
        &session_a,
        test_spec("/work/a-ok", None, true)?,
    )
    .await?;
    assert_ne!(recovered_sid, sibling_sid);
    assert_eq!(harness.driver_state.live_count(), 2);

    send_run_turn(
        &mut harness,
        "turn-a-req",
        &session_a,
        "turn-a",
        "recovered",
    )
    .await?;
    let (accepted_a, deltas_a) = await_turns_started(&mut harness, 1).await?;
    assert_eq!(
        accepted_a,
        vec![(session_a.clone(), String::from("turn-a"))]
    );
    assert_eq!(
        deltas_a,
        vec![(
            session_a.clone(),
            String::from("turn-a"),
            String::from("start:recovered"),
        )]
    );

    harness.driver_state.release_turn("turn-a")?;
    let finished_a = recv_turn_finish_events(&mut harness, &session_a, "turn-a").await?;
    assert_eq!(
        finished_a.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
    );

    harness.driver_state.release_turn("turn-b")?;
    let finished_b = recv_turn_finish_events(&mut harness, &session_b, "turn-b").await?;
    assert_eq!(
        finished_b.last(),
        Some(&HarnessTurnEvent::TurnCompleted { cancelled: false })
    );

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn malformed_wire_frame_preserves_request_id_in_command_error()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    harness
        .send_raw_text(
            r#"{"type":"run_turn","request_id":"req-bad","session_key":"","turn_id":"t1","prompt":"hi"}"#,
        )
        .await?;
    recv_command_error(&mut harness, "req-bad", AgentErrorCode::InvalidRequest).await?;

    harness.send_raw_text("{not-json").await?;
    recv_command_error(&mut harness, "", AgentErrorCode::InvalidRequest).await?;

    let primary = SessionKey::primary();
    let sid = start_session_expect_ready(
        &mut harness,
        "after-bad-frame",
        &primary,
        test_spec("/work/ok", None, true)?,
    )
    .await?;
    assert!(!sid.is_empty());

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn resume_after_partial_ack_reports_first_available_seq_and_replays_remaining_tail()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sid = start_session_expect_ready(
        &mut harness,
        "s-trim",
        &primary,
        test_spec("/work/trim", None, true)?,
    )
    .await?;

    send_run_turn(&mut harness, "r-trim", &primary, "t-trim", "delta").await?;
    let (accepted, _) = await_turns_started(&mut harness, 1).await?;
    assert_eq!(accepted, vec![(primary.clone(), String::from("t-trim"))]);

    harness.driver_state.release_turn("t-trim")?;
    let live_finish = recv_sequenced_turn_events(&mut harness, &primary, "t-trim", 2).await?;
    assert_eq!(live_finish, expected_turn_finish("delta"));

    send_ack(&mut harness, &primary, "t-trim", 2).await?;

    let disconnected = harness.disconnect().await?;
    let (mut harness, snapshot) = disconnected.reconnect().await?;
    assert_eq!(
        snapshot,
        vec![LiveSessionSnapshot {
            session_key: primary.clone(),
            session_id: sid,
            harness: HarnessId::parse("pi")?,
            commands: Vec::new(),
            active_turn: Some(LiveTurnSnapshot {
                turn_id: String::from("t-trim"),
                origin: TurnOrigin::Prompt,
                completed: true,
                first_available_seq: 3,
                last_seq: 3,
                buffered_count: 1,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
            completed_unacked_turns: Vec::new(),
        }]
    );

    resume_turn_expect_accepted(&mut harness, "res-trim", &primary, "t-trim", 0).await?;
    let replayed = recv_sequenced_turn_events(&mut harness, &primary, "t-trim", 1).await?;
    assert_eq!(
        replayed,
        vec![(
            Some(3),
            HarnessTurnEvent::TurnCompleted { cancelled: false },
        )]
    );
    send_ack(&mut harness, &primary, "t-trim", 3).await?;

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn resume_on_same_connection_does_not_duplicate_already_forwarded_live_events()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sid = start_session_expect_ready(
        &mut harness,
        "s-dedup",
        &primary,
        test_spec("/work/dedup", None, true)?,
    )
    .await?;
    assert!(!sid.is_empty());

    send_run_turn(&mut harness, "r-dedup", &primary, "t-dedup", "live").await?;
    let (accepted, _) = await_turns_started(&mut harness, 1).await?;
    assert_eq!(accepted, vec![(primary.clone(), String::from("t-dedup"))]);

    resume_turn_expect_accepted(&mut harness, "res-dedup", &primary, "t-dedup", 0).await?;
    harness.driver_state.release_turn("t-dedup")?;
    let live_finish = recv_sequenced_turn_events(&mut harness, &primary, "t-dedup", 2).await?;
    assert_eq!(live_finish, expected_turn_finish("live"));
    send_ack(&mut harness, &primary, "t-dedup", 3).await?;

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn starting_new_turn_preserves_unacked_completed_turn_for_resume_and_snapshot()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sid = start_session_expect_ready(
        &mut harness,
        "s-multi",
        &primary,
        test_spec("/work/multi", None, true)?,
    )
    .await?;

    send_run_turn(&mut harness, "r-1", &primary, "t-1", "first").await?;
    let (accepted, _) = await_turns_started(&mut harness, 1).await?;
    assert_eq!(accepted, vec![(primary.clone(), String::from("t-1"))]);
    harness.driver_state.release_turn("t-1")?;
    let first_finish = recv_sequenced_turn_events(&mut harness, &primary, "t-1", 2).await?;
    assert_eq!(first_finish, expected_turn_finish("first"));

    send_run_turn(&mut harness, "r-2", &primary, "t-2", "second").await?;
    let (accepted2, _) = await_turns_started(&mut harness, 1).await?;
    assert_eq!(accepted2, vec![(primary.clone(), String::from("t-2"))]);

    let disconnected = harness.disconnect().await?;
    let (mut harness, snapshot) = disconnected.reconnect().await?;
    assert_eq!(
        snapshot,
        vec![LiveSessionSnapshot {
            session_key: primary.clone(),
            session_id: sid.clone(),
            harness: HarnessId::parse("pi")?,
            commands: Vec::new(),
            active_turn: Some(LiveTurnSnapshot {
                turn_id: String::from("t-2"),
                origin: TurnOrigin::Prompt,
                completed: false,
                first_available_seq: 1,
                last_seq: 1,
                buffered_count: 1,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }),
            completed_unacked_turns: vec![LiveTurnSnapshot {
                turn_id: String::from("t-1"),
                origin: TurnOrigin::Prompt,
                completed: true,
                first_available_seq: 1,
                last_seq: 3,
                buffered_count: 3,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }],
        }]
    );

    resume_turn_expect_accepted(&mut harness, "res-t1", &primary, "t-1", 1).await?;
    let replayed_t1 = recv_sequenced_turn_events(&mut harness, &primary, "t-1", 2).await?;
    assert_eq!(replayed_t1, expected_turn_finish("first"));

    resume_turn_expect_accepted(&mut harness, "res-t2", &primary, "t-2", 1).await?;
    harness.driver_state.release_turn("t-2")?;
    let live_t2 = recv_sequenced_turn_events(&mut harness, &primary, "t-2", 2).await?;
    assert_eq!(live_t2, expected_turn_finish("second"));
    send_ack(&mut harness, &primary, "t-2", 3).await?;

    let disconnected_again = harness.disconnect().await?;
    let (mut harness, snapshot_unacked) = disconnected_again.reconnect().await?;
    assert_eq!(
        snapshot_unacked,
        vec![LiveSessionSnapshot {
            session_key: primary.clone(),
            session_id: sid,
            harness: HarnessId::parse("pi")?,
            commands: Vec::new(),
            active_turn: None,
            completed_unacked_turns: vec![LiveTurnSnapshot {
                turn_id: String::from("t-1"),
                origin: TurnOrigin::Prompt,
                completed: true,
                first_available_seq: 1,
                last_seq: 3,
                buffered_count: 3,
                background_tasks: Vec::new(),
                waiting_for_background: false,
            }],
        }]
    );

    send_ack(&mut harness, &primary, "t-1", 3).await?;
    let disconnected_clean = harness.disconnect().await?;
    let (harness, clean_snapshot) = disconnected_clean.reconnect().await?;
    assert!(
        clean_snapshot
            .iter()
            .all(|entry| entry.active_turn.is_none() && entry.completed_unacked_turns.is_empty())
    );

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

async fn send_steer_turn(
    harness: &mut AgentdHarness,
    request_id: &str,
    session_key: &SessionKey,
    turn_id: &str,
    prompt: &str,
) -> Result<(), MultiplexTestError> {
    harness
        .send(&HostToAgentd::SteerTurn {
            request_id: String::from(request_id),
            session_key: session_key.clone(),
            turn_id: String::from(turn_id),
            prompt: String::from(prompt),
            attachments: Vec::new(),
        })
        .await
}

#[tokio::test]
async fn steer_turn_dispatches_out_of_band_during_active_turn_and_rejects_idle()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sid = start_session_expect_ready(
        &mut harness,
        "start-1",
        &primary,
        test_spec("/work/steer", None, false)?,
    )
    .await?;
    assert!(!sid.is_empty());

    send_steer_turn(&mut harness, "steer-idle", &primary, "turn-1", "idle").await?;
    recv_command_error(&mut harness, "steer-idle", AgentErrorCode::NoActiveTurn).await?;

    send_run_turn(&mut harness, "run-1", &primary, "turn-1", "initial").await?;

    let (mut saw_accepted, mut saw_initial_delta) = (false, false);
    while !saw_accepted || !saw_initial_delta {
        match harness.recv().await? {
            AgentdToHost::TurnAccepted {
                request_id,
                turn_id,
                ..
            } => {
                assert_eq!((request_id.as_str(), turn_id.as_str()), ("run-1", "turn-1"));
                saw_accepted = true;
            }
            AgentdToHost::TurnEvent {
                turn_id,
                event: HarnessTurnEvent::TextDelta { delta, .. },
                ..
            } => {
                assert_eq!(
                    (turn_id.as_str(), delta.as_str()),
                    ("turn-1", "start:initial")
                );
                saw_initial_delta = true;
            }
            _ => {
                return Err(MultiplexTestError::Protocol(
                    "unexpected message before steer",
                ));
            }
        }
    }

    send_steer_turn(&mut harness, "steer-1", &primary, "turn-1", "pivot").await?;

    let (mut saw_steered, mut saw_steer_delta) = (false, false);
    while !saw_steered || !saw_steer_delta {
        match harness.recv().await? {
            AgentdToHost::TurnSteered {
                request_id,
                session_key,
                turn_id,
                flushed_event_seq,
            } => {
                assert_eq!(request_id, "steer-1");
                assert_eq!(session_key, primary);
                assert_eq!(turn_id, "turn-1");
                assert_eq!(flushed_event_seq, Some(1));
                saw_steered = true;
            }
            AgentdToHost::TurnEvent {
                turn_id,
                event: HarnessTurnEvent::TextDelta { delta, .. },
                ..
            } => {
                assert_eq!(
                    (turn_id.as_str(), delta.as_str()),
                    ("turn-1", "steer:pivot")
                );
                saw_steer_delta = true;
            }
            _ => {
                return Err(MultiplexTestError::Protocol(
                    "unexpected message during steer",
                ));
            }
        }
    }

    harness.driver_state.release_turn("turn-1")?;
    loop {
        if let AgentdToHost::TurnEvent {
            event: HarnessTurnEvent::TurnCompleted { cancelled },
            ..
        } = harness.recv().await?
        {
            assert!(!cancelled);
            break;
        }
    }

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rapid_back_to_back_steers_preserve_fifo_order() -> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sid = start_session_expect_ready(
        &mut harness,
        "start-fifo",
        &primary,
        test_spec("/work/fifo", None, false)?,
    )
    .await?;
    assert!(!sid.is_empty());

    send_run_turn(&mut harness, "run-fifo", &primary, "turn-fifo", "initial").await?;
    let (mut saw_accepted, mut saw_initial) = (false, false);
    while !saw_accepted || !saw_initial {
        match harness.recv().await? {
            AgentdToHost::TurnAccepted { .. } => saw_accepted = true,
            AgentdToHost::TurnEvent {
                event: HarnessTurnEvent::TextDelta { delta, .. },
                ..
            } if delta == "start:initial" => saw_initial = true,
            _ => {
                return Err(MultiplexTestError::Protocol(
                    "unexpected message while starting fifo steer turn",
                ));
            }
        }
    }

    let count = 12_u32;
    for idx in 1..=count {
        send_steer_turn(
            &mut harness,
            &format!("steer-{idx}"),
            &primary,
            "turn-fifo",
            &format!("step-{idx}"),
        )
        .await?;
    }

    let mut deltas = Vec::new();
    let mut acks = 0_u32;
    while deltas.len() < count as usize || acks < count {
        match harness.recv().await? {
            AgentdToHost::TurnSteered { turn_id, .. } => {
                assert_eq!(turn_id, "turn-fifo");
                acks += 1;
            }
            AgentdToHost::TurnEvent {
                event: HarnessTurnEvent::TextDelta { delta, .. },
                ..
            } => {
                deltas.push(delta);
            }
            _ => {
                return Err(MultiplexTestError::Protocol(
                    "unexpected message during fifo steer burst",
                ));
            }
        }
    }

    let expected: Vec<String> = (1..=count).map(|idx| format!("steer:step-{idx}")).collect();
    assert_eq!(deltas, expected);

    harness.driver_state.release_turn("turn-fifo")?;
    loop {
        if let AgentdToHost::TurnEvent {
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
            ..
        } = harness.recv().await?
        {
            break;
        }
    }

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

async fn assert_post_steer_events(
    harness: &mut AgentdHarness,
    expected_turn_id: &str,
    text_end_seq: u64,
) -> Result<(), MultiplexTestError> {
    for (offset, expected_event) in [
        (
            1,
            HarnessTurnEvent::TextStart {
                stream_id: String::from("s2"),
            },
        ),
        (
            2,
            HarnessTurnEvent::TextDelta {
                stream_id: String::from("s2"),
                delta: String::from("post-steer"),
            },
        ),
        (
            3,
            HarnessTurnEvent::TextEnd {
                stream_id: String::from("s2"),
                content: String::from("post-steer"),
            },
        ),
    ] {
        match harness.recv().await? {
            AgentdToHost::TurnEvent {
                turn_id,
                event_seq,
                event,
                ..
            } => {
                assert_eq!(turn_id, expected_turn_id);
                assert_eq!(event_seq, Some(text_end_seq + offset));
                assert_eq!(event, expected_event);
            }
            _ => {
                return Err(MultiplexTestError::Protocol(
                    "expected post-steer TurnEvent strictly after TurnSteered",
                ));
            }
        }
    }
    Ok(())
}

#[tokio::test]
async fn steer_turn_reports_flushed_event_seq_covering_flushed_text_end()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sid = start_session_expect_ready(
        &mut harness,
        "start-flush",
        &primary,
        test_spec("/work/steer-flush", None, false)?,
    )
    .await?;
    assert!(!sid.is_empty());

    send_run_turn(&mut harness, "run-flush", &primary, "turn-flush", "pre").await?;
    let (mut saw_accepted, mut saw_initial) = (false, false);
    while !saw_accepted || !saw_initial {
        match harness.recv().await? {
            AgentdToHost::TurnAccepted { .. } => saw_accepted = true,
            AgentdToHost::TurnEvent {
                event_seq,
                event: HarnessTurnEvent::TextDelta { delta, .. },
                ..
            } if delta == "start:pre" => {
                assert_eq!(event_seq, Some(1));
                saw_initial = true;
            }
            _ => {
                return Err(MultiplexTestError::Protocol(
                    "unexpected message before flush steer",
                ));
            }
        }
    }

    send_steer_turn(
        &mut harness,
        "steer-flush",
        &primary,
        "turn-flush",
        "flush-before-ack",
    )
    .await?;

    let first = harness.recv().await?;
    let text_end_seq = match first {
        AgentdToHost::TurnEvent {
            turn_id,
            event_seq: Some(seq),
            event: HarnessTurnEvent::TextEnd { stream_id, content },
            ..
        } => {
            assert_eq!(turn_id, "turn-flush");
            assert_eq!(stream_id, "s1");
            assert_eq!(content, "start:pre");
            seq
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected flushed TextEnd TurnEvent before TurnSteered",
            ));
        }
    };

    match harness.recv().await? {
        AgentdToHost::TurnSteered {
            request_id,
            session_key,
            turn_id,
            flushed_event_seq,
        } => {
            assert_eq!(request_id, "steer-flush");
            assert_eq!(session_key, primary);
            assert_eq!(turn_id, "turn-flush");
            assert_eq!(flushed_event_seq, Some(text_end_seq));
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected TurnSteered immediately after flushed TextEnd",
            ));
        }
    }

    assert_post_steer_events(&mut harness, "turn-flush", text_end_seq).await?;

    harness.driver_state.release_turn("turn-flush")?;
    loop {
        if let AgentdToHost::TurnEvent {
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
            ..
        } = harness.recv().await?
        {
            break;
        }
    }

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

async fn assert_replayed_oob_events(
    harness: &mut AgentdHarness,
    primary: &SessionKey,
) -> Result<(), MultiplexTestError> {
    harness
        .send(&HostToAgentd::ResumeTurnStream {
            request_id: String::from("resume-oob"),
            session_key: primary.clone(),
            turn_id: String::from("agy-oob-1"),
            after_seq: 2,
        })
        .await?;

    match harness.recv().await? {
        AgentdToHost::TurnAccepted {
            request_id,
            session_key,
            turn_id,
        } => {
            assert_eq!(request_id, "resume-oob");
            assert_eq!(session_key, *primary);
            assert_eq!(turn_id, "agy-oob-1");
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected TurnAccepted on oob resume",
            ));
        }
    }
    match harness.recv().await? {
        AgentdToHost::TurnEvent {
            turn_id,
            event_seq,
            event: HarnessTurnEvent::TextEnd { content, .. },
            ..
        } => {
            assert_eq!(turn_id, "agy-oob-1");
            assert_eq!(event_seq, Some(3));
            assert_eq!(content, "first chunk");
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected replayed oob TextEnd seq 3",
            ));
        }
    }
    match harness.recv().await? {
        AgentdToHost::TurnEvent {
            turn_id,
            event_seq,
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
            ..
        } => {
            assert_eq!(turn_id, "agy-oob-1");
            assert_eq!(event_seq, Some(4));
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected replayed oob TurnCompleted seq 4",
            ));
        }
    }
    Ok(())
}

#[tokio::test]
async fn out_of_turn_continuation_events_register_relay_and_replay_across_reconnect()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sid = start_session_expect_ready(
        &mut harness,
        "start-oob",
        &primary,
        test_spec("/work/oob", None, false)?,
    )
    .await?;

    harness.driver_state.emit_session_event(
        &sid,
        DriverTurnEvent {
            turn_id: String::from("agy-oob-1"),
            event: HarnessTurnEvent::TextStart {
                stream_id: String::from("oob-s1"),
            },
        },
    )?;
    harness.driver_state.emit_session_event(
        &sid,
        DriverTurnEvent {
            turn_id: String::from("agy-oob-1"),
            event: HarnessTurnEvent::TextDelta {
                stream_id: String::from("oob-s1"),
                delta: String::from("first chunk"),
            },
        },
    )?;

    match harness.recv().await? {
        AgentdToHost::TurnEvent {
            session_key,
            turn_id,
            event_seq,
            event: HarnessTurnEvent::TextStart { stream_id },
        } => {
            assert_eq!(session_key, primary);
            assert_eq!(turn_id, "agy-oob-1");
            assert_eq!(event_seq, Some(1));
            assert_eq!(stream_id, "oob-s1");
        }
        _ => return Err(MultiplexTestError::Protocol("expected oob TextStart seq 1")),
    }
    match harness.recv().await? {
        AgentdToHost::TurnEvent {
            session_key,
            turn_id,
            event_seq,
            event: HarnessTurnEvent::TextDelta { delta, .. },
        } => {
            assert_eq!(session_key, primary);
            assert_eq!(turn_id, "agy-oob-1");
            assert_eq!(event_seq, Some(2));
            assert_eq!(delta, "first chunk");
        }
        _ => return Err(MultiplexTestError::Protocol("expected oob TextDelta seq 2")),
    }

    let disconnected = harness.disconnect().await?;

    disconnected.driver_state.emit_session_event(
        &sid,
        DriverTurnEvent {
            turn_id: String::from("agy-oob-1"),
            event: HarnessTurnEvent::TextEnd {
                stream_id: String::from("oob-s1"),
                content: String::from("first chunk"),
            },
        },
    )?;
    disconnected.driver_state.emit_session_event(
        &sid,
        DriverTurnEvent {
            turn_id: String::from("agy-oob-1"),
            event: HarnessTurnEvent::TurnCompleted { cancelled: false },
        },
    )?;

    let (mut harness, snapshot) = disconnected.reconnect().await?;
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].session_key, primary);
    assert_eq!(
        snapshot[0].active_turn,
        Some(LiveTurnSnapshot {
            turn_id: String::from("agy-oob-1"),
            origin: TurnOrigin::Continuation,
            completed: true,
            first_available_seq: 1,
            last_seq: 4,
            buffered_count: 4,
            background_tasks: Vec::new(),
            waiting_for_background: false,
        })
    );

    assert_replayed_oob_events(&mut harness, &primary).await?;

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}

#[tokio::test]
async fn disconnected_non_turn_replies_flush_in_order_on_reconnect()
-> Result<(), MultiplexTestError> {
    let mut harness = AgentdHarness::start().await?;
    let primary = SessionKey::primary();
    let sid = start_session_expect_ready(
        &mut harness,
        "start-buf-1",
        &primary,
        test_spec("/work/buf-replies", None, false)?,
    )
    .await?;
    assert!(!sid.is_empty());

    let disconnected = harness.disconnect().await?;

    let sub_key = SessionKey::parse("subagent:42")?;
    let instance_id = disconnected.relay.allocate_instance_id();
    disconnected
        .relay
        .register_session_and_emit_ready(crate::relay::StartedSessionRegistration {
            request_id: String::from("req-ready-disconnected"),
            session_key: sub_key.clone(),
            instance_id,
            worker_generation: 99,
            session_id: String::from("sess-sub-42"),
            harness: HarnessId::parse("pi")?,
            commands: Vec::new(),
        });
    let (steer_tx, steer_rx) = oneshot::channel();
    let ack_id = disconnected.relay.register_steer_ack(
        String::from("req-steer-disconnected"),
        primary.clone(),
        String::from("turn-disconnected"),
        steer_rx,
    );
    assert!(steer_tx.send(Ok(Some(5))).is_ok());
    disconnected.relay.await_steer_ack(ack_id).await;
    disconnected.relay.emit_command_error(
        String::from("req-err-disconnected"),
        AgentErrorCode::TurnFailed,
        String::from("disconnected failure"),
    );

    let (mut harness, snapshot) = disconnected.reconnect().await?;
    assert_eq!(snapshot.len(), 2);

    match harness.recv().await? {
        AgentdToHost::SessionReady {
            request_id,
            session_key,
            session_id,
            ..
        } => {
            assert_eq!(request_id, "req-ready-disconnected");
            assert_eq!(session_key, sub_key);
            assert_eq!(session_id, "sess-sub-42");
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected buffered SessionReady first after snapshot",
            ));
        }
    }
    match harness.recv().await? {
        AgentdToHost::TurnSteered {
            request_id,
            session_key,
            turn_id,
            flushed_event_seq,
        } => {
            assert_eq!(request_id, "req-steer-disconnected");
            assert_eq!(session_key, primary);
            assert_eq!(turn_id, "turn-disconnected");
            assert_eq!(flushed_event_seq, Some(5));
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected buffered TurnSteered second after snapshot",
            ));
        }
    }
    match harness.recv().await? {
        AgentdToHost::CommandError {
            request_id,
            code,
            message,
        } => {
            assert_eq!(request_id, "req-err-disconnected");
            assert_eq!(code, AgentErrorCode::TurnFailed);
            assert_eq!(message, "disconnected failure");
        }
        _ => {
            return Err(MultiplexTestError::Protocol(
                "expected buffered CommandError third after snapshot",
            ));
        }
    }

    let state = harness.shutdown().await?;
    assert_eq!(state.live_count(), 0);
    Ok(())
}
