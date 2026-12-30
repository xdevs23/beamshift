// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use beamshift_confined_fs::ConfinedPathError;
use beamshift_core::subagent::SubagentValidationError;

use crate::git_hardening::{CapturedGitOutput, HardenedGitExecError, is_dubious_ownership_stderr};
use crate::skill_detect::is_not_git_repo_stderr;

#[derive(Debug)]
pub enum DiffInspectError {
    InvalidWorkspaceSubdir(SubagentValidationError),
    WorkspaceSubdirUnavailable {
        path: PathBuf,
        source: ConfinedPathError,
    },
    InvalidBaseRef {
        raw: String,
        reason: &'static str,
    },
    NotAGitRepo,
    DubiousOwnership,
    UnsafeGitConfig {
        path: PathBuf,
    },
    OutputTooLarge {
        operation: &'static str,
    },
    GitTimedOut {
        operation: &'static str,
        timeout: Duration,
    },
    GitIo {
        operation: &'static str,
        source: io::Error,
    },
    GitCommandFailed {
        operation: &'static str,
        status: Option<i32>,
        stderr: String,
    },
    ReadAgentsMd {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for DiffInspectError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorkspaceSubdir(err) => err.fmt(f),
            Self::WorkspaceSubdirUnavailable { path, source } => write!(
                f,
                "Workspace subdirectory {} is not accessible: {source}",
                path.display()
            ),
            Self::InvalidBaseRef { raw, reason } => write!(f, "Invalid base_ref '{raw}': {reason}"),
            Self::NotAGitRepo => f.write_str("Workspace directory is not a Git repository."),
            Self::DubiousOwnership => f.write_str(
                "Git refused to inspect this repository due to directory ownership (safe.directory).",
            ),
            Self::UnsafeGitConfig { path } => write!(
                f,
                "Git configuration path {} is not a safe regular file.",
                path.display()
            ),
            Self::OutputTooLarge { operation } => {
                write!(f, "git {operation} output exceeded capture limit.")
            }
            Self::GitTimedOut { operation, timeout } => write!(
                f,
                "git {operation} timed out after {} seconds.",
                timeout.as_secs()
            ),
            Self::GitIo { operation, source } => {
                write!(f, "Failed to run git {operation}: {source}")
            }
            Self::GitCommandFailed {
                operation,
                status: Some(code),
                stderr,
            } if stderr.is_empty() => write!(f, "git {operation} exited with status {code}."),
            Self::GitCommandFailed {
                operation,
                status: None,
                stderr,
            } if stderr.is_empty() => write!(f, "git {operation} terminated by signal."),
            Self::GitCommandFailed {
                operation, stderr, ..
            } => write!(f, "git {operation} failed: {stderr}"),
            Self::ReadAgentsMd { path, .. } => write!(f, "Failed to read {}.", path.display()),
        }
    }
}

impl Error for DiffInspectError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidWorkspaceSubdir(err) => Some(err),
            Self::WorkspaceSubdirUnavailable { source, .. } => Some(source),
            Self::GitIo { source, .. } | Self::ReadAgentsMd { source, .. } => Some(source),
            Self::InvalidBaseRef { .. }
            | Self::NotAGitRepo
            | Self::DubiousOwnership
            | Self::UnsafeGitConfig { .. }
            | Self::OutputTooLarge { .. }
            | Self::GitTimedOut { .. }
            | Self::GitCommandFailed { .. } => None,
        }
    }
}

pub(crate) fn map_hardened_error(
    operation: &'static str,
    err: HardenedGitExecError,
) -> DiffInspectError {
    match err {
        HardenedGitExecError::UnsafeConfigFile { path } => {
            DiffInspectError::UnsafeGitConfig { path }
        }
        HardenedGitExecError::ConfigInspectFailed {
            status: Some(128),
            stderr,
        } if is_not_git_repo_stderr(&stderr) => DiffInspectError::NotAGitRepo,
        HardenedGitExecError::ConfigInspectFailed { status, stderr } => {
            git_failed_err("config", status, &stderr)
        }
        HardenedGitExecError::DubiousOwnership => DiffInspectError::DubiousOwnership,
        HardenedGitExecError::OutputTooLarge => DiffInspectError::OutputTooLarge { operation },
        HardenedGitExecError::TimedOut { timeout } => {
            DiffInspectError::GitTimedOut { operation, timeout }
        }
        HardenedGitExecError::Cancelled => {
            git_failed_err(operation, None, "Git operation was cancelled.")
        }
        HardenedGitExecError::Spawn(source) | HardenedGitExecError::ReadOutput(source) => {
            DiffInspectError::GitIo { operation, source }
        }
    }
}

pub(crate) fn map_failed_git_output(
    operation: &'static str,
    output: &CapturedGitOutput,
) -> DiffInspectError {
    let stderr = String::from_utf8_lossy(&output.stderr);
    if output.status.code() == Some(128) && is_not_git_repo_stderr(&stderr) {
        return DiffInspectError::NotAGitRepo;
    }
    if output.status.code() == Some(128) && is_dubious_ownership_stderr(&stderr) {
        return DiffInspectError::DubiousOwnership;
    }
    git_failed_err(operation, output.status.code(), &stderr)
}

fn git_failed_err(operation: &'static str, status: Option<i32>, raw: &str) -> DiffInspectError {
    DiffInspectError::GitCommandFailed {
        operation,
        status,
        stderr: raw.trim().to_owned(),
    }
}
