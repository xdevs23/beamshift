// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::ExitStatus;
use std::time::Duration;

use beamshift_core::host_command::HostCommandIdBlank;

use crate::frame::FrameError;
use crate::protocol::{
    DaemonCapability, DaemonErrorWire, LEGACY_WIRE_COMPAT_VERSION, RpcResponse, ServerEvent,
    SubscribeTabInit,
};

#[derive(Debug)]
pub enum DaemonClientError {
    CreateRunDirectory {
        path: PathBuf,
        source: io::Error,
    },
    OpenLog {
        path: PathBuf,
        source: io::Error,
    },
    Spawn {
        program: PathBuf,
        source: io::Error,
    },
    ReadReadiness {
        source: io::Error,
    },
    DecodeReadiness {
        source: serde_json::Error,
    },
    WaitForExit {
        source: io::Error,
    },
    ExitedBeforeReady {
        status: ExitStatus,
        log_path: PathBuf,
    },
    Connect {
        path: PathBuf,
        source: io::Error,
    },
    PeerCred {
        source: io::Error,
    },
    Exchange {
        source: FrameError,
    },
    TimedOut {
        stage: DaemonExchangeStage,
        limit: Duration,
    },
    ClosedWithoutReply,
    Replaced,
    UnexpectedReply {
        reply: Box<RpcResponse>,
    },
    UnexpectedSubscribeReply {
        reply: Box<SubscribeTabInit>,
    },
    UnexpectedEvent {
        event: Box<ServerEvent>,
    },
    InvalidHostCommandId {
        source: HostCommandIdBlank,
    },
    ProtocolMismatch {
        daemon_protocol_version: u32,
        daemon_pid: u32,
    },
    IncompatibleLegacyDaemon {
        daemon_protocol_version: Option<u32>,
        daemon_pid: u32,
    },
    UnsupportedCapability(DaemonCapability),
    Daemon(DaemonErrorWire),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonExchangeStage {
    Connect,
    SendRequest,
    AwaitReply,
    SpawnReadiness,
    SpawnExit,
}

impl fmt::Display for DaemonExchangeStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Connect => "accept the connection",
            Self::SendRequest => "take the request",
            Self::AwaitReply => "reply",
            Self::SpawnReadiness => "report readiness after starting",
            Self::SpawnExit => "exit after closing its readiness report",
        })
    }
}

impl DaemonClientError {
    pub(crate) const fn exchange(source: FrameError) -> Self {
        Self::Exchange { source }
    }

    #[must_use]
    pub fn is_daemon_absent(&self) -> bool {
        matches!(
            self,
            Self::Connect { source, .. }
                if matches!(
                    source.kind(),
                    io::ErrorKind::NotFound | io::ErrorKind::ConnectionRefused
                )
        )
    }
}

impl fmt::Display for DaemonClientError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRunDirectory { path, .. } => write!(
                formatter,
                "failed to create terminal daemon directory {}",
                path.display()
            ),
            Self::OpenLog { path, .. } => write!(
                formatter,
                "failed to open terminal daemon log {}",
                path.display()
            ),
            Self::Spawn { program, .. } => write!(
                formatter,
                "failed to start terminal daemon {}",
                program.display()
            ),
            Self::ReadReadiness { .. } => {
                formatter.write_str("failed to read the terminal daemon readiness report")
            }
            Self::DecodeReadiness { .. } => {
                formatter.write_str("terminal daemon sent an unreadable readiness report")
            }
            Self::WaitForExit { .. } => {
                formatter.write_str("failed to wait for the terminal daemon to exit")
            }
            Self::ExitedBeforeReady { status, log_path } => write!(
                formatter,
                "terminal daemon exited with {status} before accepting connections, see {}",
                log_path.display()
            ),
            Self::Connect { path, .. } => write!(
                formatter,
                "failed to connect to terminal daemon socket {}",
                path.display()
            ),
            Self::PeerCred { .. } => {
                formatter.write_str("failed to read terminal daemon socket peer credentials")
            }
            Self::Exchange { .. } => {
                formatter.write_str("failed to exchange messages with the terminal daemon")
            }
            Self::TimedOut { stage, limit } => write!(
                formatter,
                "terminal daemon did not {stage} within {} ms",
                limit.as_millis()
            ),
            Self::ClosedWithoutReply => {
                formatter.write_str("terminal daemon closed the connection without replying")
            }
            Self::Replaced => formatter.write_str("another server took over the terminal daemon"),
            Self::UnexpectedReply { reply } => write!(
                formatter,
                "terminal daemon sent a reply that does not match the request: {reply:?}"
            ),
            Self::UnexpectedSubscribeReply { reply } => write!(
                formatter,
                "terminal daemon sent an unexpected tab subscription reply: {reply:?}"
            ),
            Self::UnexpectedEvent { event } => write!(
                formatter,
                "terminal daemon sent an event out of order: {event:?}"
            ),
            Self::InvalidHostCommandId { .. } => {
                formatter.write_str("terminal daemon sent a host command request without an id")
            }
            Self::ProtocolMismatch {
                daemon_protocol_version,
                daemon_pid,
            } => write!(
                formatter,
                "terminal daemon (pid {daemon_pid}) refused attachment because it requires \
                 protocol version {daemon_protocol_version}"
            ),
            Self::IncompatibleLegacyDaemon {
                daemon_protocol_version: Some(version),
                daemon_pid,
            } => write!(
                formatter,
                "terminal daemon (pid {daemon_pid}) uses legacy protocol version {version} \
                 without capabilities; this server requires capabilities or legacy protocol \
                 version {LEGACY_WIRE_COMPAT_VERSION}"
            ),
            Self::IncompatibleLegacyDaemon {
                daemon_protocol_version: None,
                daemon_pid,
            } => write!(
                formatter,
                "terminal daemon (pid {daemon_pid}) advertised neither capabilities nor a \
                 protocol version; this server requires capabilities or legacy protocol \
                 version {LEGACY_WIRE_COMPAT_VERSION}"
            ),
            Self::UnsupportedCapability(capability) => write!(
                formatter,
                "terminal daemon does not advertise the {capability} capability"
            ),
            Self::Daemon(_) => formatter.write_str("terminal daemon refused the request"),
        }
    }
}

impl Error for DaemonClientError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateRunDirectory { source, .. }
            | Self::OpenLog { source, .. }
            | Self::Spawn { source, .. }
            | Self::ReadReadiness { source }
            | Self::WaitForExit { source }
            | Self::Connect { source, .. }
            | Self::PeerCred { source } => Some(source),
            Self::DecodeReadiness { source } => Some(source),
            Self::Exchange { source } => Some(source),
            Self::Daemon(source) => Some(source),
            Self::InvalidHostCommandId { source } => Some(source),
            Self::ExitedBeforeReady { .. }
            | Self::TimedOut { .. }
            | Self::ClosedWithoutReply
            | Self::Replaced
            | Self::UnexpectedReply { .. }
            | Self::UnexpectedSubscribeReply { .. }
            | Self::UnexpectedEvent { .. }
            | Self::ProtocolMismatch { .. }
            | Self::IncompatibleLegacyDaemon { .. }
            | Self::UnsupportedCapability(_) => None,
        }
    }
}
