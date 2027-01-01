// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::subagent::normalize_workspace_subdir;
use beamshift_store::StoreError;
use tokio::task;

use crate::code_review::diff::DiffInspectError;
use crate::code_review::git_ref::validate_git_ref as validate_shared_git_ref;
use crate::task_claims::ClaimPathError;

use super::schema::MAX_GIT_MCP_OUTPUT_BYTES;

#[derive(Debug)]
pub(in crate::mcp_tools) enum GitToolError {
    ProjectNotFound,
    SubagentNotFound,
    WorkspaceUnavailable(Box<ClaimPathError>),
    InvalidRef {
        raw: String,
        reason: &'static str,
    },
    InvalidPath {
        raw: String,
        reason: &'static str,
    },
    InvalidMaxBytes,
    InvalidLimit,
    OffsetOutOfRange {
        offset_bytes: usize,
        size_bytes: usize,
    },
    MaxBytesTooSmall {
        max_bytes: usize,
        offset_bytes: usize,
    },
    OffsetOverflow,
    ConflictingDiffOptions,
    FileContentRequiresPath,
    ConflictingShowOptions,
    NotAGitRepo,
    MultiRepoRequiresPath {
        tool: &'static str,
        topology: &'static str,
        total_repos: usize,
        sample_repos: Vec<String>,
    },
    Inspect(Box<DiffInspectError>),
    Store(StoreError),
    BlockingTask(task::JoinError),
}

impl fmt::Display for GitToolError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ProjectNotFound => f.write_str("Project not found."),
            Self::SubagentNotFound => f.write_str("Subagent session not found for this project."),
            Self::WorkspaceUnavailable(err) => {
                write!(f, "Failed to resolve workspace directory: {err}")
            }
            Self::InvalidRef { raw, reason } => write!(f, "Invalid Git ref '{raw}': {reason}"),
            Self::InvalidPath { raw, reason } => write!(f, "Invalid Git path '{raw}': {reason}"),
            Self::InvalidMaxBytes => write!(
                f,
                "Invalid tool arguments: max_bytes must be between 1 and {MAX_GIT_MCP_OUTPUT_BYTES}."
            ),
            Self::InvalidLimit => f.write_str("Invalid tool arguments: limit must be at least 1."),
            Self::OffsetOutOfRange {
                offset_bytes,
                size_bytes,
            } => write!(
                f,
                "Invalid tool arguments: offset_bytes ({offset_bytes}) exceeds output size ({size_bytes} bytes)."
            ),
            Self::MaxBytesTooSmall {
                max_bytes,
                offset_bytes,
            } => write!(
                f,
                "Invalid tool arguments: max_bytes ({max_bytes}) is too small to fit the next UTF-8 character at offset_bytes ({offset_bytes})."
            ),
            Self::OffsetOverflow => f.write_str("Invalid tool arguments: byte offset overflow."),
            Self::ConflictingDiffOptions => f.write_str(
                "Invalid tool arguments: specify either staged=true or base_ref, not both.",
            ),
            Self::FileContentRequiresPath => {
                f.write_str("Invalid tool arguments: path is required when file_content is true.")
            }
            Self::ConflictingShowOptions => f.write_str(
                "Invalid tool arguments: stat_only cannot be combined with file_content=true.",
            ),
            Self::NotAGitRepo => f.write_str("Workspace directory is not a Git repository."),
            Self::MultiRepoRequiresPath {
                tool,
                topology,
                total_repos,
                sample_repos,
            } => {
                if sample_repos.is_empty() {
                    write!(
                        f,
                        "Workspace uses multi-repository topology '{topology}' ({total_repos} repositories). Pass a repo-relative `path` to `{tool}`."
                    )
                } else {
                    write!(
                        f,
                        "Workspace uses multi-repository topology '{topology}' ({total_repos} repositories). Pass a repo-relative `path` to `{tool}` (sample repos: {}).",
                        sample_repos.join(", ")
                    )
                }
            }
            Self::Inspect(err) => err.fmt(f),
            Self::Store(err) => write!(f, "Git tool storage lookup failed: {err}"),
            Self::BlockingTask(err) => write!(f, "Git inspection task failed: {err}"),
        }
    }
}

impl Error for GitToolError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::WorkspaceUnavailable(err) => Some(err.as_ref()),
            Self::Inspect(err) => Some(err.as_ref()),
            Self::Store(err) => Some(err),
            Self::BlockingTask(err) => Some(err),
            Self::ProjectNotFound
            | Self::SubagentNotFound
            | Self::InvalidRef { .. }
            | Self::InvalidPath { .. }
            | Self::InvalidMaxBytes
            | Self::InvalidLimit
            | Self::OffsetOutOfRange { .. }
            | Self::MaxBytesTooSmall { .. }
            | Self::OffsetOverflow
            | Self::ConflictingDiffOptions
            | Self::FileContentRequiresPath
            | Self::ConflictingShowOptions
            | Self::NotAGitRepo
            | Self::MultiRepoRequiresPath { .. } => None,
        }
    }
}

pub(super) fn validate_git_ref(raw: &str, allow_range: bool) -> Result<String, GitToolError> {
    validate_shared_git_ref(raw, allow_range).map_err(|reason| GitToolError::InvalidRef {
        raw: raw.to_owned(),
        reason,
    })
}

pub(super) fn validate_optional_path(raw: Option<&str>) -> Result<String, GitToolError> {
    let Some(raw_value) = raw else {
        return Ok(String::new());
    };
    let trimmed = raw_value.trim();
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    if trimmed.starts_with('-') {
        return Err(GitToolError::InvalidPath {
            raw: raw_value.to_owned(),
            reason: "path cannot start with '-'.",
        });
    }
    if trimmed.starts_with(':') {
        return Err(GitToolError::InvalidPath {
            raw: raw_value.to_owned(),
            reason: "path cannot start with ':'.",
        });
    }
    let normalized = normalize_workspace_subdir(trimmed).map_err(|_| GitToolError::InvalidPath {
        raw: raw_value.to_owned(),
        reason: "path must be a relative path without '..', leading '/', backslashes, or control characters.",
    })?;
    if normalized.starts_with('-') || normalized.starts_with(':') {
        return Err(GitToolError::InvalidPath {
            raw: raw_value.to_owned(),
            reason: "normalized path cannot start with '-' or ':'.",
        });
    }
    Ok(normalized)
}

pub(super) const fn validate_max_bytes(raw: Option<usize>) -> Result<usize, GitToolError> {
    match raw {
        None => Ok(MAX_GIT_MCP_OUTPUT_BYTES),
        Some(value) if value >= 1 && value <= MAX_GIT_MCP_OUTPUT_BYTES => Ok(value),
        Some(_) => Err(GitToolError::InvalidMaxBytes),
    }
}

pub(super) const fn validate_limit(raw: Option<u32>) -> Result<Option<u32>, GitToolError> {
    match raw {
        None => Ok(None),
        Some(value) if value >= 1 => Ok(Some(value)),
        Some(_) => Err(GitToolError::InvalidLimit),
    }
}
