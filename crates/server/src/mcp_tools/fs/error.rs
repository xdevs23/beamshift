// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;

use beamshift_confined_fs::ConfinedPathError;
use beamshift_core::subagent::{SubagentValidationError, normalize_workspace_subdir};
use beamshift_store::StoreError;
use tokio::task;

use crate::mcp_tools::workspace_scope::WorkspaceScopeError;
use crate::task_claims::ClaimPathError;

use super::schema::{
    MAX_FS_MCP_OUTPUT_BYTES, MAX_GLOB_RESULTS, MAX_GREP_MATCHES, MAX_LIST_DEPTH, MAX_LIST_ENTRIES,
};

const MAX_PATTERN_BYTES: usize = 512;

#[derive(Debug)]
pub(in crate::mcp_tools) enum FsToolError {
    ProjectNotFound,
    SubagentNotFound,
    InvalidWorkspaceSubdir(SubagentValidationError),
    WorkspaceUnavailable(Box<ClaimPathError>),
    WorkspaceRootUnavailable {
        source: Box<ConfinedPathError>,
    },
    InvalidPath {
        raw: String,
        reason: &'static str,
        source: Option<SubagentValidationError>,
    },
    ForbiddenPath {
        path: String,
    },
    IgnoredByGitignore {
        path: String,
    },
    PathNotFound {
        path: String,
    },
    NotADirectory {
        path: String,
    },
    SymlinkRejected {
        path: String,
    },
    UnsupportedFileType {
        path: String,
    },
    InvalidPattern {
        reason: &'static str,
    },
    InvalidRegex {
        source: regex::Error,
    },
    InvalidGlob {
        reason: &'static str,
        source: Option<regex::Error>,
    },
    InvalidMaxDepth,
    InvalidMaxEntries,
    InvalidMaxResults,
    InvalidMaxMatches,
    InvalidMaxBytes,
    MaxBytesTooSmall {
        max_bytes: usize,
    },
    Io {
        path: String,
        source: io::Error,
    },
    Serialize(serde_json::Error),
    Store(StoreError),
    BlockingTask(task::JoinError),
}

impl From<WorkspaceScopeError> for FsToolError {
    fn from(err: WorkspaceScopeError) -> Self {
        match err {
            WorkspaceScopeError::ProjectNotFound => Self::ProjectNotFound,
            WorkspaceScopeError::SubagentNotFound => Self::SubagentNotFound,
            WorkspaceScopeError::InvalidWorkspaceSubdir(err) => Self::InvalidWorkspaceSubdir(err),
            WorkspaceScopeError::WorkspaceUnavailable(err) => Self::WorkspaceUnavailable(err),
            WorkspaceScopeError::Store(err) => Self::Store(err),
            WorkspaceScopeError::BlockingTask(err) => Self::BlockingTask(err),
        }
    }
}

impl fmt::Display for FsToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProjectNotFound => f.write_str("Project not found."),
            Self::SubagentNotFound => f.write_str("Subagent session not found for this project."),
            Self::InvalidWorkspaceSubdir(err) => {
                write!(f, "Invalid workspace subdirectory: {err}")
            }
            Self::WorkspaceUnavailable(_) | Self::WorkspaceRootUnavailable { .. } => {
                f.write_str("Workspace directory is not available for this project.")
            }
            Self::InvalidPath { raw, reason, .. } => write!(f, "Invalid path '{raw}': {reason}"),
            Self::ForbiddenPath { path } => {
                write!(f, "Path '{path}' is not accessible.")
            }
            Self::IgnoredByGitignore { path } => write!(
                f,
                "Path '{path}' is ignored by .gitignore. Pass respect_gitignore=false to inspect it."
            ),
            Self::PathNotFound { path } => write!(f, "Path '{path}' not found."),
            Self::NotADirectory { path } => write!(f, "Path '{path}' is not a directory."),
            Self::SymlinkRejected { path } => {
                write!(f, "Path '{path}' traverses or targets a symbolic link.")
            }
            Self::UnsupportedFileType { path } => {
                write!(f, "Path '{path}' is not a regular file or directory.")
            }
            Self::InvalidPattern { reason } => write!(f, "Invalid pattern: {reason}"),
            Self::InvalidRegex { source } => write!(f, "Invalid regular expression: {source}"),
            Self::InvalidGlob { reason, .. } => write!(f, "Invalid glob pattern: {reason}"),
            Self::InvalidMaxDepth => write!(
                f,
                "Invalid tool arguments: max_depth must be between 1 and {MAX_LIST_DEPTH}."
            ),
            Self::InvalidMaxEntries => write!(
                f,
                "Invalid tool arguments: max_entries must be between 1 and {MAX_LIST_ENTRIES}."
            ),
            Self::InvalidMaxResults => write!(
                f,
                "Invalid tool arguments: max_results must be between 1 and {MAX_GLOB_RESULTS}."
            ),
            Self::InvalidMaxMatches => write!(
                f,
                "Invalid tool arguments: max_matches must be between 1 and {MAX_GREP_MATCHES}."
            ),
            Self::InvalidMaxBytes => write!(
                f,
                "Invalid tool arguments: max_bytes must be between 1 and {MAX_FS_MCP_OUTPUT_BYTES}."
            ),
            Self::MaxBytesTooSmall { max_bytes } => write!(
                f,
                "Invalid tool arguments: max_bytes ({max_bytes}) is too small to fit the next entry."
            ),
            Self::Io { path, source } => {
                write!(f, "Failed to inspect '{path}': {}", source.kind())
            }
            Self::Serialize(err) => write!(f, "Failed to serialize filesystem tool output: {err}"),
            Self::Store(err) => write!(f, "Filesystem tool storage lookup failed: {err}"),
            Self::BlockingTask(err) => write!(f, "Filesystem inspection task failed: {err}"),
        }
    }
}

impl Error for FsToolError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidWorkspaceSubdir(err)
            | Self::InvalidPath {
                source: Some(err), ..
            } => Some(err),
            Self::WorkspaceUnavailable(err) => Some(err.as_ref()),
            Self::WorkspaceRootUnavailable { source } => Some(source.as_ref()),
            Self::InvalidRegex { source }
            | Self::InvalidGlob {
                source: Some(source),
                ..
            } => Some(source),
            Self::Io { source, .. } => Some(source),
            Self::Serialize(err) => Some(err),
            Self::Store(err) => Some(err),
            Self::BlockingTask(err) => Some(err),
            Self::ProjectNotFound
            | Self::SubagentNotFound
            | Self::InvalidPath { source: None, .. }
            | Self::ForbiddenPath { .. }
            | Self::IgnoredByGitignore { .. }
            | Self::PathNotFound { .. }
            | Self::NotADirectory { .. }
            | Self::SymlinkRejected { .. }
            | Self::UnsupportedFileType { .. }
            | Self::InvalidPattern { .. }
            | Self::InvalidGlob { source: None, .. }
            | Self::InvalidMaxDepth
            | Self::InvalidMaxEntries
            | Self::InvalidMaxResults
            | Self::InvalidMaxMatches
            | Self::InvalidMaxBytes
            | Self::MaxBytesTooSmall { .. } => None,
        }
    }
}

pub(super) fn validate_optional_fs_path(raw: Option<&str>) -> Result<String, FsToolError> {
    let Some(raw_value) = raw else {
        return Ok(String::new());
    };
    let trimmed = raw_value.trim();
    if trimmed.is_empty() || trimmed == "." {
        return Ok(String::new());
    }
    let normalized = normalize_workspace_subdir(trimmed).map_err(|source| FsToolError::InvalidPath {
        raw: raw_value.to_owned(),
        reason: "path must be a relative path without '..', leading '/', backslashes, or control characters.",
        source: Some(source),
    })?;
    if normalized.split('/').any(|seg| seg == ".git") {
        return Err(FsToolError::ForbiddenPath { path: normalized });
    }
    Ok(normalized)
}

pub(super) fn validate_glob_pattern(raw: &str) -> Result<String, FsToolError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(FsToolError::InvalidGlob {
            reason: "glob pattern must not be empty.",
            source: None,
        });
    }
    if trimmed.len() > MAX_PATTERN_BYTES {
        return Err(FsToolError::InvalidGlob {
            reason: "glob pattern exceeds maximum length.",
            source: None,
        });
    }
    if trimmed.starts_with('/') || trimmed.chars().any(char::is_control) {
        return Err(FsToolError::InvalidGlob {
            reason: "glob pattern must be a relative pattern without leading '/' or control characters.",
            source: None,
        });
    }
    if trimmed.split('/').any(|seg| seg == "..") {
        return Err(FsToolError::InvalidGlob {
            reason: "glob pattern must not contain '..' segments.",
            source: None,
        });
    }
    Ok(trimmed.to_owned())
}

pub(super) fn validate_grep_pattern(raw: &str) -> Result<String, FsToolError> {
    if raw.is_empty() {
        return Err(FsToolError::InvalidPattern {
            reason: "search pattern must not be empty.",
        });
    }
    if raw.len() > MAX_PATTERN_BYTES {
        return Err(FsToolError::InvalidPattern {
            reason: "search pattern exceeds maximum length.",
        });
    }
    if raw.contains('\0') {
        return Err(FsToolError::InvalidPattern {
            reason: "search pattern must not contain NUL bytes.",
        });
    }
    if raw.contains(['\n', '\r']) {
        return Err(FsToolError::InvalidPattern {
            reason: "fs_grep matches single lines and does not support newline characters in pattern.",
        });
    }
    Ok(raw.to_owned())
}

pub(super) const fn validate_max_depth(raw: Option<usize>) -> Result<usize, FsToolError> {
    match raw {
        None => Ok(super::schema::DEFAULT_LIST_MAX_DEPTH),
        Some(value) if value >= 1 && value <= MAX_LIST_DEPTH => Ok(value),
        Some(_) => Err(FsToolError::InvalidMaxDepth),
    }
}

pub(super) const fn validate_max_entries(raw: Option<usize>) -> Result<usize, FsToolError> {
    match raw {
        None => Ok(super::schema::DEFAULT_MAX_LIST_ENTRIES),
        Some(value) if value >= 1 && value <= MAX_LIST_ENTRIES => Ok(value),
        Some(_) => Err(FsToolError::InvalidMaxEntries),
    }
}

pub(super) const fn validate_max_results(raw: Option<usize>) -> Result<usize, FsToolError> {
    match raw {
        None => Ok(super::schema::DEFAULT_MAX_GLOB_RESULTS),
        Some(value) if value >= 1 && value <= MAX_GLOB_RESULTS => Ok(value),
        Some(_) => Err(FsToolError::InvalidMaxResults),
    }
}

pub(super) const fn validate_max_matches(raw: Option<usize>) -> Result<usize, FsToolError> {
    match raw {
        None => Ok(super::schema::DEFAULT_MAX_GREP_MATCHES),
        Some(value) if value >= 1 && value <= MAX_GREP_MATCHES => Ok(value),
        Some(_) => Err(FsToolError::InvalidMaxMatches),
    }
}

pub(super) const fn validate_max_bytes(raw: Option<usize>) -> Result<usize, FsToolError> {
    match raw {
        None => Ok(MAX_FS_MCP_OUTPUT_BYTES),
        Some(value) if value >= 1 && value <= MAX_FS_MCP_OUTPUT_BYTES => Ok(value),
        Some(_) => Err(FsToolError::InvalidMaxBytes),
    }
}
