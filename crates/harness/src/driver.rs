// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::fmt;
use std::future::Future;
use std::io;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::string::FromUtf8Error;
use std::sync::Arc;

use beamshift_agent_protocol::{AgentErrorCode, HarnessTurnEvent, TurnAttachment};
use beamshift_contracts::{HarnessId, ReasoningEffortLevel, SlashCommandDescriptor};
use serde::{Deserialize, Serialize};
use tokio::sync::{mpsc, oneshot};
use tokio::task::JoinHandle;
use tracing::warn;

use crate::auth::{HarnessAuthCheckTarget, HarnessAuthSpec, HarnessAuthStatus};
use crate::descriptor::HarnessDescriptor;
use crate::manifest::HarnessManifest;
use crate::model_identity::{CanonicalModelSlug, HarnessModelAlias, normalize_wire_model_id};
use crate::process::{is_descriptor_available, validate_beamshift_mcp_config_path};
#[cfg(feature = "terminal-session-import")]
use crate::terminal_sessions::TerminalSessionStore;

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
    InvalidConfiguration {
        message: String,
    },
    SessionClosed,
    TurnAlreadyRunning,
    NoActiveTurn,
    ForkUnsupported {
        harness: HarnessId,
        reason: &'static str,
    },
    SteerUnsupported {
        harness: HarnessId,
        reason: &'static str,
    },
    CommandUnsupported {
        harness: HarnessId,
        command: String,
        reason: String,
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
            Self::SteerUnsupported { .. } => AgentErrorCode::SteerUnsupported,
            Self::CommandUnsupported { .. } => AgentErrorCode::CommandUnsupported,
            Self::NoActiveTurn => AgentErrorCode::NoActiveTurn,
            Self::SessionClosed => AgentErrorCode::SessionNotActive,
            Self::TurnAlreadyRunning | Self::InvalidConfiguration { .. } => {
                AgentErrorCode::InvalidRequest
            }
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
            Self::InvalidConfiguration { message } => {
                write!(formatter, "invalid configuration: {message}")
            }
            Self::SessionClosed => formatter.write_str("harness session is closed"),
            Self::TurnAlreadyRunning => formatter.write_str("a turn is already running"),
            Self::NoActiveTurn => formatter.write_str("no active turn is running"),
            Self::ForkUnsupported { harness, reason } => {
                write!(
                    formatter,
                    "session fork is not supported by {harness}: {reason}"
                )
            }
            Self::SteerUnsupported { harness, reason } => {
                write!(
                    formatter,
                    "mid-turn steer is not supported by {harness}: {reason}"
                )
            }
            Self::CommandUnsupported {
                harness,
                command,
                reason,
            } => {
                write!(
                    formatter,
                    "slash command '/{command}' is not supported by {harness}: {reason}"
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
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HarnessModel {
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
    pub default_effort: ReasoningEffortLevel,
    pub supported_efforts: Vec<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HarnessDiscovery {
    pub models: Vec<HarnessModel>,
    pub commands: Option<Vec<SlashCommandDescriptor>>,
    pub model_aliases: Vec<HarnessModelAlias>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionStartSpec {
    pub harness: HarnessId,
    pub cwd: String,
    pub session_dir: String,
    pub attachments_root: Option<String>,
    pub resume_session_id: Option<String>,
    pub fork_on_resume: bool,
    pub model: String,
    pub reasoning_effort: ReasoningEffortLevel,
    pub system_prompt_append: Option<String>,
    pub mcp_config_path: Option<String>,
    pub beamshift_mcp_config_path: Option<String>,
    pub tool_policy: crate::SessionToolPolicy,
}

impl SessionStartSpec {
    #[must_use]
    pub fn attachments_root_path(&self) -> &Path {
        match self.attachments_root.as_deref() {
            Some(raw) if !raw.is_empty() => Path::new(raw),
            _ => Path::new(&self.cwd),
        }
    }

    pub fn effective_beamshift_mcp_config_path(&self) -> Result<Option<&str>, DriverError> {
        if self.tool_policy.disable_tools {
            Ok(None)
        } else {
            validate_beamshift_mcp_config_path(self.beamshift_mcp_config_path.as_deref())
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

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SteerTurnRequest {
    pub turn_id: String,
    pub prompt: String,
    pub attachments: Vec<TurnAttachment>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashCommandRequest {
    pub turn_id: String,
    pub name: String,
    pub args: String,
    pub model: Option<String>,
    pub reasoning_effort: Option<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DriverTurnEvent {
    pub turn_id: String,
    pub event: HarnessTurnEvent,
}

pub trait TurnEventSink: Send + Sync {
    fn emit(&self, event: DriverTurnEvent);
    fn update_commands(&self, commands: Vec<SlashCommandDescriptor>);
    fn record_model_aliases(&self, aliases: Vec<HarnessModelAlias>) {
        drop(aliases);
    }
    fn current_event_seq(&self, _turn_id: &str) -> Option<u64> {
        None
    }
}

pub enum SessionCommand {
    RunTurn {
        request: TurnRequest,
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    RunCommand {
        request: SlashCommandRequest,
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    CancelTurn {
        turn_id: String,
        reply: oneshot::Sender<Result<(), DriverError>>,
    },
    SteerTurn {
        request: SteerTurnRequest,
        reply: oneshot::Sender<Result<Option<u64>, DriverError>>,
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

    pub async fn run_command(&self, request: SlashCommandRequest) -> Result<(), DriverError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(SessionCommand::RunCommand {
                request,
                reply: reply_tx,
            })
            .map_err(|_| DriverError::SessionClosed)?;
        reply_rx.await.map_err(|_| DriverError::SessionClosed)?
    }

    pub async fn steer_turn(&self, request: SteerTurnRequest) -> Result<Option<u64>, DriverError> {
        let (reply_tx, reply_rx) = oneshot::channel();
        self.commands
            .send(SessionCommand::SteerTurn {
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
    pub commands: Vec<SlashCommandDescriptor>,
    pub handle: LiveSessionHandle,
}

pub trait HarnessDriver: Send + Sync {
    fn descriptor(&self) -> &'static HarnessDescriptor;

    fn auth_spec(&self) -> Option<HarnessAuthSpec> {
        None
    }

    fn login_args_for(&self, _provider: Option<&str>) -> Option<Vec<String>> {
        self.auth_spec().and_then(|spec| {
            (!spec.requires_provider_for_login)
                .then(|| crate::auth::owned_login_args(spec.login_args))
        })
    }

    fn check_auth_with_command<'a>(
        &'a self,
        _program: &'a OsStr,
        _prefix_args: &'a [OsString],
        _target: HarnessAuthCheckTarget<'a>,
    ) -> BoxFuture<'a, HarnessAuthStatus> {
        Box::pin(async {
            HarnessAuthStatus::Unknown {
                reason: String::from("auth check is not supported for this harness"),
            }
        })
    }

    fn is_available(&self, manifest: &HarnessManifest) -> bool {
        is_descriptor_available(self.descriptor(), manifest)
    }
    fn canonical_model_slug(&self, wire_model_id: &str) -> CanonicalModelSlug {
        CanonicalModelSlug::new(normalize_wire_model_id(wire_model_id))
    }
    fn is_native_canonical_model(&self, _canonical_slug: &CanonicalModelSlug) -> bool {
        false
    }
    fn discover(
        &self,
        manifest: &HarnessManifest,
    ) -> BoxFuture<'_, Result<HarnessDiscovery, DriverError>>;

    fn start_session(
        &self,
        spec: SessionStartSpec,
        manifest: &HarnessManifest,
        events: Arc<dyn TurnEventSink>,
    ) -> BoxFuture<'_, Result<StartedSession, DriverError>>;

    #[cfg(feature = "terminal-session-import")]
    fn terminal_session_store(&self) -> Option<&dyn TerminalSessionStore> {
        None
    }
}

pub fn reply_oneshot<T>(reply: oneshot::Sender<T>, value: T) {
    if reply.send(value).is_err() {
        warn!("caller dropped session command reply channel");
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use beamshift_contracts::{HarnessId, InvalidHarnessId, ReasoningEffortLevel};

    use super::SessionStartSpec;

    #[test]
    fn attachments_root_path_uses_explicit_root_when_non_empty_and_falls_back_to_cwd()
    -> Result<(), InvalidHarnessId> {
        let mut spec = SessionStartSpec {
            harness: HarnessId::parse("agy")?,
            cwd: String::from("/project/checkout"),
            session_dir: String::from("/sessions"),
            attachments_root: Some(String::from("/workspaces/conv-42")),
            resume_session_id: None,
            fork_on_resume: false,
            model: String::from("model"),
            reasoning_effort: ReasoningEffortLevel::Medium,
            system_prompt_append: None,
            mcp_config_path: None,
            beamshift_mcp_config_path: None,
            tool_policy: crate::SessionToolPolicy::default(),
        };
        assert_eq!(
            spec.attachments_root_path(),
            Path::new("/workspaces/conv-42")
        );

        spec.attachments_root = Some(String::new());
        assert_eq!(spec.attachments_root_path(), Path::new("/project/checkout"));

        spec.attachments_root = None;
        assert_eq!(spec.attachments_root_path(), Path::new("/project/checkout"));
        Ok(())
    }
}
