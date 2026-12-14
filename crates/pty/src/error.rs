// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::time::SystemTimeError;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InvalidHostFileReason {
    InvalidEnvVarName,
    DuplicateEnvVar,
    EmptyPath,
    PathContainsNul,
}

#[derive(Debug)]
pub enum PtyError {
    ToolchainNotConfigured {
        tool: &'static str,
    },
    InvalidHostFile {
        env_var: String,
        reason: InvalidHostFileReason,
    },
    OpenPty {
        detail: String,
    },
    SpawnCommand {
        command: String,
        detail: String,
    },
    CloneReader {
        detail: String,
    },
    TakeWriter {
        detail: String,
    },
    SpawnWriter {
        source: io::Error,
    },
    TabNotFound {
        id: String,
    },
    DuplicateTabId {
        id: String,
    },
    OpenCancelled {
        id: String,
    },
    ShuttingDown,
    WriteInput {
        id: String,
        source: io::Error,
    },
    Resize {
        id: String,
        detail: String,
    },
    StopVm {
        vm_id: String,
        detail: String,
    },
    Clock {
        source: SystemTimeError,
    },
    InvalidTimestamp {
        raw: u128,
    },
}

impl fmt::Display for PtyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ToolchainNotConfigured { tool } => {
                write!(formatter, "{tool} is not configured for this server")
            }
            Self::InvalidHostFile { env_var, reason } => match reason {
                InvalidHostFileReason::InvalidEnvVarName => write!(
                    formatter,
                    "host file environment variable {env_var:?} must match BEAMSHIFT_<NAME>_HOST_FILE"
                ),
                InvalidHostFileReason::DuplicateEnvVar => write!(
                    formatter,
                    "duplicate host file environment variable {env_var:?}"
                ),
                InvalidHostFileReason::EmptyPath => write!(
                    formatter,
                    "host file path for {env_var:?} must not be empty"
                ),
                InvalidHostFileReason::PathContainsNul => write!(
                    formatter,
                    "host file path for {env_var:?} must not contain NUL"
                ),
            },
            Self::OpenPty { detail } => write!(formatter, "failed to open PTY: {detail}"),
            Self::SpawnCommand { command, detail } => {
                write!(formatter, "failed to start {command}: {detail}")
            }
            Self::CloneReader { detail } => {
                write!(formatter, "failed to clone PTY reader: {detail}")
            }
            Self::TakeWriter { detail } => {
                write!(formatter, "failed to take PTY writer: {detail}")
            }
            Self::SpawnWriter { .. } => formatter.write_str("failed to start PTY writer thread"),
            Self::TabNotFound { id } => write!(formatter, "terminal tab not found: {id}"),
            Self::DuplicateTabId { id } => write!(formatter, "terminal tab already exists: {id}"),
            Self::OpenCancelled { id } => {
                write!(formatter, "terminal tab was closed while opening: {id}")
            }
            Self::ShuttingDown => formatter.write_str("terminal runtime is shutting down"),
            Self::WriteInput { id, .. } => {
                write!(formatter, "failed to write input to terminal tab {id}")
            }
            Self::Resize { id, detail } => {
                write!(formatter, "failed to resize terminal tab {id}: {detail}")
            }
            Self::StopVm { vm_id, detail } => {
                write!(formatter, "failed to stop VM {vm_id}: {detail}")
            }
            Self::Clock { .. } => write!(formatter, "system clock is before Unix epoch"),
            Self::InvalidTimestamp { raw } => {
                write!(formatter, "timestamp {raw} ms exceeds integer range")
            }
        }
    }
}

impl Error for PtyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::WriteInput { source, .. } | Self::SpawnWriter { source } => Some(source),
            Self::Clock { source } => Some(source),
            Self::ToolchainNotConfigured { .. }
            | Self::InvalidHostFile { .. }
            | Self::OpenPty { .. }
            | Self::SpawnCommand { .. }
            | Self::CloneReader { .. }
            | Self::TakeWriter { .. }
            | Self::TabNotFound { .. }
            | Self::DuplicateTabId { .. }
            | Self::OpenCancelled { .. }
            | Self::ShuttingDown
            | Self::Resize { .. }
            | Self::StopVm { .. }
            | Self::InvalidTimestamp { .. } => None,
        }
    }
}
