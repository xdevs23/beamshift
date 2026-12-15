// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::future::Future;
use std::io;
use std::path::PathBuf;
use std::pin::Pin;
use std::string::FromUtf8Error;
use std::sync::Arc;

use beamshift_agent_protocol::{
    AgentErrorCode, AgentdToHost, DiscoveredHarness, DiscoveredModel, HarnessDiscoveryError,
    StartSessionSpec, TurnAttachment,
};
use beamshift_contracts::{ManagerHarnessId, ReasoningEffortLevel};
use futures_util::future::join_all;
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::warn;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

#[derive(Debug)]
pub enum DriverError {
    SpawnFailed {
        program: &'static str,
        resolved_program: PathBuf,
        cwd: Option<PathBuf>,
        cwd_missing: bool,
        source: io::Error,
    },
    Io {
        context: &'static str,
        source: io::Error,
    },
    Serialize {
        source: serde_json::Error,
    },
    Deserialize {
        source: serde_json::Error,
    },
    InvalidUtf8 {
        source: FromUtf8Error,
    },
    Protocol {
        message: String,
    },
    SessionClosed,
    TurnAlreadyRunning,
    ForkUnsupported {
        harness: ManagerHarnessId,
        reason: &'static str,
    },
    SignalFailed {
        source: nix::errno::Errno,
    },
}

impl DriverError {
    #[must_use]
    pub const fn error_code(&self) -> AgentErrorCode {
        match self {
            Self::SpawnFailed { .. } => AgentErrorCode::HarnessUnavailable,
            Self::ForkUnsupported { .. } => AgentErrorCode::ForkUnsupported,
            Self::SessionClosed => AgentErrorCode::SessionNotActive,
            Self::TurnAlreadyRunning => AgentErrorCode::InvalidRequest,
            Self::Io { .. }
            | Self::Serialize { .. }
            | Self::Deserialize { .. }
            | Self::InvalidUtf8 { .. }
            | Self::Protocol { .. }
            | Self::SignalFailed { .. } => AgentErrorCode::Internal,
        }
    }
}

impl fmt::Display for DriverError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::SpawnFailed {
                program,
                resolved_program,
                cwd,
                cwd_missing,
                source,
            } => {
                if *cwd_missing && let Some(dir) = cwd.as_ref() {
                    write!(
                        formatter,
                        "failed to spawn {program} ({}): working directory {} does not exist ({source})",
                        resolved_program.display(),
                        dir.display()
                    )
                } else {
                    write!(
                        formatter,
                        "failed to spawn {program} ({}): {source}",
                        resolved_program.display()
                    )
                }
            }
            Self::Io { context, source } => write!(formatter, "{context}: {source}"),
            Self::Serialize { source } => {
                write!(formatter, "failed to serialize message: {source}")
            }
            Self::Deserialize { source } => {
                write!(formatter, "failed to deserialize message: {source}")
            }
            Self::InvalidUtf8 { source } => {
                write!(
                    formatter,
                    "harness output contained invalid utf-8: {source}"
                )
            }
            Self::Protocol { message } => write!(formatter, "protocol error: {message}"),
            Self::SessionClosed => formatter.write_str("harness session is closed"),
            Self::TurnAlreadyRunning => formatter.write_str("a turn is already running"),
            Self::ForkUnsupported { harness, reason } => {
                write!(
                    formatter,
                    "session fork is not supported by {harness:?}: {reason}"
                )
            }
            Self::SignalFailed { source } => {
                write!(formatter, "failed to signal harness process: {source}")
            }
        }
    }
}

impl Error for DriverError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::SpawnFailed { source, .. } | Self::Io { source, .. } => Some(source),
            Self::Serialize { source } | Self::Deserialize { source } => Some(source),
            Self::InvalidUtf8 { source } => Some(source),
            Self::SignalFailed { source } => Some(source),
            Self::Protocol { .. }
            | Self::SessionClosed
            | Self::TurnAlreadyRunning
            | Self::ForkUnsupported { .. } => None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct TurnRequest {
    pub turn_id: String,
    pub prompt: String,
    pub attachments: Vec<TurnAttachment>,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

pub enum SessionCommand {
    RunTurn {
        request: TurnRequest,
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    CancelTurn {
        turn_id: String,
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    ForkSession {
        source_session_id: String,
        target_entry_id: Option<String>,
        reply: oneshot::Sender<Result<String, DriverError>>,
    },
    CompactSession {
        instructions: Option<String>,
        reply: oneshot::Sender<Result<String, DriverError>>,
    },
    Close {
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
}

pub struct LiveSessionHandle {
    commands: mpsc::UnboundedSender<SessionCommand>,
    task: Option<JoinHandle<()>>,
}

impl LiveSessionHandle {
    #[must_use]
    pub fn new(commands: mpsc::UnboundedSender<SessionCommand>, task: JoinHandle<()>) -> Self {
        Self {
            commands,
            task: Some(task),
        }
    }

    #[must_use]
    pub fn commands_sender(&self) -> mpsc::UnboundedSender<SessionCommand> {
        self.commands.clone()
    }

    pub async fn run_turn(&self, request: TurnRequest) -> Result<(), DriverError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(SessionCommand::RunTurn {
                request,
                reply: reply_tx,
            })
            .map_err(|_| DriverError::SessionClosed)?;
        reply_rx.await.map_err(|_| DriverError::SessionClosed)?
    }

    pub async fn fork_session(
        &self,
        source_session_id: String,
        target_entry_id: Option<String>,
    ) -> Result<String, DriverError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(SessionCommand::ForkSession {
                source_session_id,
                target_entry_id,
                reply: reply_tx,
            })
            .map_err(|_| DriverError::SessionClosed)?;
        reply_rx.await.map_err(|_| DriverError::SessionClosed)?
    }

    pub async fn compact_session(
        &self,
        instructions: Option<String>,
    ) -> Result<String, DriverError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(SessionCommand::CompactSession {
                instructions,
                reply: reply_tx,
            })
            .map_err(|_| DriverError::SessionClosed)?;
        reply_rx.await.map_err(|_| DriverError::SessionClosed)?
    }

    pub async fn close(mut self) -> Result<(), DriverError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        if self
            .commands
            .send(SessionCommand::Close { reply: reply_tx })
            .is_ok()
        {
            match reply_rx.await {
                Ok(result) => {
                    self.join_task().await;
                    return result;
                }
                Err(err) => {
                    warn!(error = %err, "session actor dropped close reply channel");
                }
            }
        }
        self.join_task().await;
        Ok(())
    }

    pub async fn abort_and_join(mut self) {
        if let Some(handle) = self.task.as_ref() {
            handle.abort();
        }
        self.join_task().await;
    }

    async fn join_task(&mut self) {
        if let Some(handle) = self.task.take()
            && let Err(err) = handle.await
            && !err.is_cancelled()
        {
            warn!(error = %err, "session actor task join failed");
        }
    }
}

impl Drop for LiveSessionHandle {
    fn drop(&mut self) {
        if let Some(handle) = self.task.take() {
            handle.abort();
        }
    }
}

pub struct StartedSession {
    pub session_id: String,
    pub handle: LiveSessionHandle,
}

pub trait HarnessDriver: Send + Sync {
    fn harness_id(&self) -> ManagerHarnessId;
    fn discover_models(&self) -> BoxFuture<'_, Result<Vec<DiscoveredModel>, DriverError>>;
    fn start_session(
        &self,
        spec: StartSessionSpec,
        events: mpsc::UnboundedSender<AgentdToHost>,
    ) -> BoxFuture<'_, Result<StartedSession, DriverError>>;
}

pub struct DriverRegistry {
    drivers: Vec<Arc<dyn HarnessDriver>>,
}

impl DriverRegistry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            drivers: Vec::new(),
        }
    }

    pub fn register(&mut self, driver: Arc<dyn HarnessDriver>) {
        self.drivers.push(driver);
    }

    #[must_use]
    pub fn get(&self, harness: ManagerHarnessId) -> Option<Arc<dyn HarnessDriver>> {
        self.drivers
            .iter()
            .find(|driver| driver.harness_id() == harness)
            .cloned()
    }

    pub async fn discover(
        &self,
        requested: &[ManagerHarnessId],
    ) -> (Vec<DiscoveredHarness>, Vec<HarnessDiscoveryError>) {
        if requested.is_empty() {
            return (Vec::new(), Vec::new());
        }
        let targets: Vec<ManagerHarnessId> = requested.to_vec();

        let futures = targets.into_iter().map(|harness_id| {
            let driver = self.get(harness_id);
            async move {
                let Some(driver) = driver else {
                    return Err(HarnessDiscoveryError {
                        harness: harness_id,
                        message: format!("unsupported harness: {harness_id:?}"),
                    });
                };
                match driver.discover_models().await {
                    Ok(models) => Ok(DiscoveredHarness {
                        id: driver.harness_id(),
                        models,
                    }),
                    Err(err) => Err(HarnessDiscoveryError {
                        harness: harness_id,
                        message: err.to_string(),
                    }),
                }
            }
        });

        let mut harnesses = Vec::new();
        let mut errors = Vec::new();
        for outcome in join_all(futures).await {
            match outcome {
                Ok(harness) => harnesses.push(harness),
                Err(error) => errors.push(error),
            }
        }
        (harnesses, errors)
    }
}

pub fn reply_oneshot<T>(reply: oneshot::Sender<T>, value: T) {
    if reply.send(value).is_err() {
        warn!("caller dropped session command reply channel");
    }
}

pub fn emit_event(events: &mpsc::UnboundedSender<AgentdToHost>, message: AgentdToHost) {
    if events.send(message).is_err() {
        warn!("host outbound channel closed while emitting turn event");
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use beamshift_agent_protocol::{AgentdToHost, DiscoveredModel, StartSessionSpec};
    use beamshift_contracts::{ManagerHarnessId, ReasoningEffortLevel};
    use tokio::sync::mpsc;

    use super::{BoxFuture, DriverError, DriverRegistry, HarnessDriver, StartedSession};

    struct CountingDriver {
        id: ManagerHarnessId,
        discover_calls: Arc<AtomicUsize>,
    }

    impl HarnessDriver for CountingDriver {
        fn harness_id(&self) -> ManagerHarnessId {
            self.id
        }

        fn discover_models(&self) -> BoxFuture<'_, Result<Vec<DiscoveredModel>, DriverError>> {
            let calls = Arc::clone(&self.discover_calls);
            let id = self.id;
            Box::pin(async move {
                let prior = calls.fetch_add(1, Ordering::SeqCst);
                assert_eq!(prior, 0);
                Ok(vec![DiscoveredModel {
                    id: format!("{}-model", id.entrypoint_id()),
                    name: id.display_name().to_owned(),
                    harness: id,
                    context: None,
                    default_effort: ReasoningEffortLevel::Medium,
                    supported_efforts: vec![ReasoningEffortLevel::Medium],
                }])
            })
        }

        fn start_session(
            &self,
            _spec: StartSessionSpec,
            _events: mpsc::UnboundedSender<AgentdToHost>,
        ) -> BoxFuture<'_, Result<StartedSession, DriverError>> {
            Box::pin(async { Err(DriverError::SessionClosed) })
        }
    }

    #[tokio::test]
    async fn discover_empty_targets_probes_no_drivers_and_explicit_targets_skip_others() {
        let pi_calls = Arc::new(AtomicUsize::new(0));
        let cc_calls = Arc::new(AtomicUsize::new(0));
        let agy_calls = Arc::new(AtomicUsize::new(0));

        let mut registry = DriverRegistry::new();
        registry.register(Arc::new(CountingDriver {
            id: ManagerHarnessId::Pi,
            discover_calls: Arc::clone(&pi_calls),
        }));
        registry.register(Arc::new(CountingDriver {
            id: ManagerHarnessId::Cc,
            discover_calls: Arc::clone(&cc_calls),
        }));
        registry.register(Arc::new(CountingDriver {
            id: ManagerHarnessId::Agy,
            discover_calls: Arc::clone(&agy_calls),
        }));

        let (empty_harnesses, empty_errors) = registry.discover(&[]).await;
        assert!(empty_harnesses.is_empty());
        assert!(empty_errors.is_empty());
        assert_eq!(pi_calls.load(Ordering::SeqCst), 0);
        assert_eq!(cc_calls.load(Ordering::SeqCst), 0);
        assert_eq!(agy_calls.load(Ordering::SeqCst), 0);

        let (pi_only, pi_errors) = registry.discover(&[ManagerHarnessId::Pi]).await;
        assert!(pi_errors.is_empty());
        assert_eq!(pi_only.len(), 1);
        assert_eq!(pi_only[0].id, ManagerHarnessId::Pi);
        assert_eq!(pi_calls.load(Ordering::SeqCst), 1);
        assert_eq!(cc_calls.load(Ordering::SeqCst), 0);
        assert_eq!(agy_calls.load(Ordering::SeqCst), 0);
    }
}
