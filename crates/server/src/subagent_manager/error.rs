// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use beamshift_agent_protocol::InvalidSessionKey;
use beamshift_confined_fs::ConfinedPathError;
use beamshift_core::code_review::ReviewGroupId;
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::McpPermission;
use beamshift_core::subagent::{
    SubagentAttenuationError, SubagentId, SubagentStatus, SubagentValidationError,
};
use beamshift_store::StoreError;
use tokio::task;

use crate::manager_catalog::CatalogSelectionError;
use crate::manager_vm::ManagerVmLeaseError;
use crate::mcp_auth::McpAuthError;

#[derive(Debug)]
pub enum SubagentRuntimeError {
    PermissionDenied(McpPermission),
    RequiresManagerOrSubagentSession,
    DepthLimitExceeded {
        depth: u32,
        max_depth: u32,
    },
    ParentConversationNotFound {
        conversation_id: ConversationId,
    },
    ParentSubagentNotRunning {
        id: SubagentId,
        status: SubagentStatus,
    },
    ParentSubagentNotActive {
        id: SubagentId,
    },
    ConversationStopping {
        conversation_id: ConversationId,
    },
    ReviewGroupStopping {
        id: ReviewGroupId,
    },
    ParentVmUnavailable {
        conversation_id: ConversationId,
    },
    ResolveVmPaths {
        source: Box<ManagerVmLeaseError>,
    },
    CodingProjectDirUnavailable {
        conversation_id: ConversationId,
    },
    Validation(SubagentValidationError),
    Attenuation(SubagentAttenuationError),
    UnknownHarness,
    HarnessConsentRequired,
    ConfigSelection {
        source: CatalogSelectionError,
    },
    PrepareDirectory {
        path: PathBuf,
        source: ConfinedPathError,
    },
    InvalidPathEncoding {
        kind: &'static str,
    },
    InvalidSessionKey {
        source: InvalidSessionKey,
    },
    ProvisionMcp {
        source: McpAuthError,
    },
    NotFound {
        id: SubagentId,
    },
    ReviewGroupNotFound {
        id: ReviewGroupId,
    },
    AlreadyTerminal {
        id: SubagentId,
        status: SubagentStatus,
    },
    BlankMessage,
    MissingSealedSystemPrefix {
        subagent_id: SubagentId,
    },
    ShuttingDown,
    Store(StoreError),
    BlockingTask {
        source: task::JoinError,
    },
}

impl fmt::Display for SubagentRuntimeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied(permission) => {
                write!(formatter, "Permission denied: missing '{permission}'.")
            }
            Self::RequiresManagerOrSubagentSession => formatter.write_str(
                "Permission denied: subagent tools require a manager, session, or subagent principal.",
            ),
            Self::DepthLimitExceeded { depth, max_depth } => write!(
                formatter,
                "Subagent nesting depth {depth} exceeds maximum allowed depth {max_depth}."
            ),
            Self::ParentConversationNotFound { conversation_id } => write!(
                formatter,
                "Parent conversation {conversation_id} was not found."
            ),
            Self::ParentSubagentNotRunning { id, status } => write!(
                formatter,
                "Parent subagent #{id} is in terminal state '{status}' and cannot spawn child subagents."
            ),
            Self::ParentSubagentNotActive { id } => write!(
                formatter,
                "Parent subagent #{id} is no longer active and cannot spawn child subagents."
            ),
            Self::ConversationStopping { conversation_id } => write!(
                formatter,
                "Parent conversation {conversation_id} is stopping and cannot spawn subagents."
            ),
            Self::ReviewGroupStopping { id } => write!(
                formatter,
                "Code review group #{id} is stopping and cannot spawn reviewers."
            ),
            Self::ParentVmUnavailable { conversation_id } => write!(
                formatter,
                "Parent conversation {conversation_id} does not have a connected VM available for subagent execution."
            ),
            Self::ResolveVmPaths { source } => write!(
                formatter,
                "Failed to resolve parent VM workspace paths for subagent execution: {source}"
            ),
            Self::CodingProjectDirUnavailable { conversation_id } => write!(
                formatter,
                "Parent session {conversation_id} does not have a mounted project or worktree directory available for subagent execution."
            ),
            Self::Validation(err) => err.fmt(formatter),
            Self::Attenuation(err) => err.fmt(formatter),
            Self::UnknownHarness => {
                formatter.write_str("Requested model is not available in Beamshift.")
            }
            Self::HarnessConsentRequired => {
                formatter.write_str("Requested model is not enabled for use in Beamshift settings.")
            }
            Self::ConfigSelection { source } => formatter.write_str(source.user_message()),
            Self::PrepareDirectory { path, source } => write!(
                formatter,
                "Failed to prepare subagent directory {}: {source}",
                path.display()
            ),
            Self::InvalidPathEncoding { kind } => {
                write!(
                    formatter,
                    "Subagent {kind} directory path is not valid UTF-8."
                )
            }
            Self::InvalidSessionKey { source } => {
                write!(formatter, "Invalid subagent session key: {source}")
            }
            Self::ProvisionMcp { source } => {
                write!(
                    formatter,
                    "Failed to provision subagent MCP credentials: {source}"
                )
            }
            Self::NotFound { id } => write!(formatter, "Subagent #{id} not found."),
            Self::ReviewGroupNotFound { id } => {
                write!(formatter, "Code review group #{id} not found.")
            }
            Self::AlreadyTerminal { id, status } => write!(
                formatter,
                "Subagent #{id} is already in terminal state '{status}' and cannot accept messages or be resumed."
            ),
            Self::BlankMessage => formatter.write_str("Subagent message cannot be blank."),
            Self::MissingSealedSystemPrefix { subagent_id } => write!(
                formatter,
                "Subagent #{subagent_id} ledger is missing its sealed system prompt block."
            ),
            Self::ShuttingDown => {
                formatter.write_str("Server is shutting down and cannot spawn subagents.")
            }
            Self::Store(err) => err.fmt(formatter),
            Self::BlockingTask { source } => {
                write!(formatter, "Subagent storage task failed: {source}")
            }
        }
    }
}

impl Error for SubagentRuntimeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Validation(source) => Some(source),
            Self::Attenuation(source) => Some(source),
            Self::ConfigSelection { source } => Some(source),
            Self::PrepareDirectory { source, .. } => Some(source),
            Self::InvalidSessionKey { source } => Some(source),
            Self::ProvisionMcp { source } => Some(source),
            Self::ResolveVmPaths { source } => Some(source.as_ref()),
            Self::Store(source) => Some(source),
            Self::BlockingTask { source } => Some(source),
            Self::PermissionDenied(_)
            | Self::RequiresManagerOrSubagentSession
            | Self::DepthLimitExceeded { .. }
            | Self::ParentConversationNotFound { .. }
            | Self::ParentSubagentNotRunning { .. }
            | Self::ParentSubagentNotActive { .. }
            | Self::ConversationStopping { .. }
            | Self::ReviewGroupStopping { .. }
            | Self::ParentVmUnavailable { .. }
            | Self::CodingProjectDirUnavailable { .. }
            | Self::UnknownHarness
            | Self::HarnessConsentRequired
            | Self::InvalidPathEncoding { .. }
            | Self::NotFound { .. }
            | Self::ReviewGroupNotFound { .. }
            | Self::AlreadyTerminal { .. }
            | Self::BlankMessage
            | Self::MissingSealedSystemPrefix { .. }
            | Self::ShuttingDown => None,
        }
    }
}
