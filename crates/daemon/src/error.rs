// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;

use beamshift_daemon_protocol::protocol::{DaemonErrorWire, InvalidHostFileReasonWire};
use beamshift_pty::{InvalidHostFileReason, PtyError};

#[derive(Debug)]
pub enum DaemonError {
    CreateRunDirectory { path: PathBuf, source: io::Error },
    OpenLock { path: PathBuf, source: io::Error },
    Lock { path: PathBuf, source: io::Error },
    AlreadyRunning { lock_path: PathBuf },
    InspectStaleSocket { path: PathBuf, source: io::Error },
    StaleSocketNotASocket { path: PathBuf },
    RemoveStaleSocket { path: PathBuf, source: io::Error },
    Bind { path: PathBuf, source: io::Error },
    RestrictSocket { path: PathBuf, source: io::Error },
    SignalHandler { source: io::Error },
    EncodeReadiness { source: serde_json::Error },
    AnnounceReadiness { source: io::Error },
}

impl fmt::Display for DaemonError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateRunDirectory { path, .. } => {
                write!(
                    formatter,
                    "failed to create run directory {}",
                    path.display()
                )
            }
            Self::OpenLock { path, .. } => {
                write!(formatter, "failed to open lock file {}", path.display())
            }
            Self::Lock { path, .. } => write!(formatter, "failed to lock {}", path.display()),
            Self::AlreadyRunning { lock_path } => write!(
                formatter,
                "another beamshift-daemon holds {}",
                lock_path.display()
            ),
            Self::InspectStaleSocket { path, .. } => {
                write!(formatter, "failed to inspect {}", path.display())
            }
            Self::StaleSocketNotASocket { path } => write!(
                formatter,
                "refusing to replace {} because it is not a socket",
                path.display()
            ),
            Self::RemoveStaleSocket { path, .. } => {
                write!(
                    formatter,
                    "failed to remove stale socket {}",
                    path.display()
                )
            }
            Self::Bind { path, .. } => write!(formatter, "failed to bind {}", path.display()),
            Self::RestrictSocket { path, .. } => write!(
                formatter,
                "failed to restrict {} to its owner",
                path.display()
            ),
            Self::SignalHandler { .. } => formatter.write_str("failed to install signal handlers"),
            Self::EncodeReadiness { .. } => {
                formatter.write_str("failed to encode readiness report")
            }
            Self::AnnounceReadiness { .. } => {
                formatter.write_str("failed to write readiness report to standard output")
            }
        }
    }
}

impl Error for DaemonError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateRunDirectory { source, .. }
            | Self::OpenLock { source, .. }
            | Self::Lock { source, .. }
            | Self::InspectStaleSocket { source, .. }
            | Self::RemoveStaleSocket { source, .. }
            | Self::Bind { source, .. }
            | Self::RestrictSocket { source, .. }
            | Self::SignalHandler { source }
            | Self::AnnounceReadiness { source } => Some(source),
            Self::EncodeReadiness { source } => Some(source),
            Self::AlreadyRunning { .. } | Self::StaleSocketNotASocket { .. } => None,
        }
    }
}

pub fn pty_error_to_wire(err: &PtyError) -> DaemonErrorWire {
    match err {
        PtyError::ToolchainNotConfigured { .. } => DaemonErrorWire::ToolchainNotConfigured {
            message: err.to_string(),
        },
        PtyError::TabNotFound { id } => DaemonErrorWire::TabNotFound { tab_id: id.clone() },
        PtyError::DuplicateTabId { id } => DaemonErrorWire::DuplicateTabId { tab_id: id.clone() },
        PtyError::OpenCancelled { id } => DaemonErrorWire::OpenCancelled { tab_id: id.clone() },
        PtyError::ShuttingDown => DaemonErrorWire::ShuttingDown,
        PtyError::InvalidHostFile { env_var, reason } => DaemonErrorWire::InvalidHostFile {
            env_var: env_var.clone(),
            reason: match reason {
                InvalidHostFileReason::InvalidEnvVarName => {
                    InvalidHostFileReasonWire::InvalidEnvVarName
                }
                InvalidHostFileReason::DuplicateEnvVar => {
                    InvalidHostFileReasonWire::DuplicateEnvVar
                }
                InvalidHostFileReason::EmptyPath => InvalidHostFileReasonWire::EmptyPath,
                InvalidHostFileReason::PathContainsNul => {
                    InvalidHostFileReasonWire::PathContainsNul
                }
            },
        },
        PtyError::SpawnCommand { .. } | PtyError::StopVm { .. } => DaemonErrorWire::CommandFailed {
            message: err.to_string(),
        },
        PtyError::OpenPty { .. }
        | PtyError::CloneReader { .. }
        | PtyError::TakeWriter { .. }
        | PtyError::SpawnWriter { .. }
        | PtyError::WriteInput { .. }
        | PtyError::Resize { .. }
        | PtyError::Clock { .. }
        | PtyError::InvalidTimestamp { .. } => DaemonErrorWire::TerminalFailed {
            message: err.to_string(),
        },
    }
}
