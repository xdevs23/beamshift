// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use beamshift_contracts::HarnessId;
use beamshift_store::StoreError;
use tokio::task;

use crate::agentd_bridge::AgentdBridgeError;
use crate::manager_catalog::CatalogSelectionError;
use crate::manager_vm::ManagerVmLeaseError;

#[derive(Debug)]
pub enum ManagerRunnerError {
    LoadConversation {
        source: StoreError,
    },
    LoadBlocks {
        source: StoreError,
    },
    LoadParentBlocks {
        source: StoreError,
    },
    LoadProject {
        source: StoreError,
    },
    LoadPrimaryWorktree {
        source: StoreError,
    },
    LoadWorktrees {
        source: StoreError,
    },
    PersistWorktree {
        source: StoreError,
    },
    CodingProjectDirMissing {
        path: PathBuf,
    },
    CodingWorktreeMissing,
    ProjectNotFound,
    ConversationNotFound,
    LoadSession {
        source: StoreError,
    },
    LoadParentSession {
        source: StoreError,
    },
    LoadCatalog {
        source: StoreError,
    },
    LoadConsent {
        source: StoreError,
    },
    UnknownHarness {
        harness: HarnessId,
    },
    HarnessConsentRequired {
        harness: HarnessId,
        display_name: String,
    },
    AppendBlocks {
        source: StoreError,
    },
    BlockingTask {
        operation: &'static str,
        source: task::JoinError,
    },
    ConfigSelection {
        source: CatalogSelectionError,
    },
    InvalidPathEncoding {
        kind: &'static str,
    },
    InvalidAttachmentName {
        name: String,
    },
    AcquireVm {
        source: ManagerVmLeaseError,
    },
    Agentd {
        operation: &'static str,
        source: AgentdBridgeError,
    },
    Cancelled,
}

impl fmt::Display for ManagerRunnerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::LoadConversation { source } => {
                write!(formatter, "Failed to load conversation: {source}")
            }
            Self::LoadBlocks { source } => {
                write!(formatter, "Failed to load conversation blocks: {source}")
            }
            Self::LoadParentBlocks { source } => {
                write!(
                    formatter,
                    "Failed to load parent conversation blocks: {source}"
                )
            }
            Self::LoadProject { source } => write!(formatter, "Failed to load project: {source}"),
            Self::LoadPrimaryWorktree { source } => {
                write!(formatter, "Failed to load primary worktree: {source}")
            }
            Self::LoadWorktrees { source } => {
                write!(formatter, "Failed to load project worktrees: {source}")
            }
            Self::PersistWorktree { source } => {
                write!(
                    formatter,
                    "Failed to persist conversation worktree: {source}"
                )
            }
            Self::CodingProjectDirMissing { path } => {
                write!(
                    formatter,
                    "Project directory {} is missing on disk.",
                    path.display()
                )
            }
            Self::CodingWorktreeMissing => formatter
                .write_str("No existing worktree directory is available on disk for this session."),
            Self::ProjectNotFound => {
                formatter.write_str("Project not found for manager conversation.")
            }
            Self::ConversationNotFound => formatter.write_str("Conversation not found."),
            Self::LoadSession { source } => {
                write!(formatter, "Failed to load manager session state: {source}")
            }
            Self::LoadParentSession { source } => {
                write!(
                    formatter,
                    "Failed to load parent manager session state: {source}"
                )
            }
            Self::LoadCatalog { source } => {
                write!(formatter, "Failed to load manager model catalog: {source}")
            }
            Self::LoadConsent { source } => {
                write!(formatter, "Failed to load harness consent state: {source}")
            }
            Self::UnknownHarness { harness } => {
                write!(
                    formatter,
                    "Harness '{harness}' is not available in this installation.",
                )
            }
            Self::HarnessConsentRequired {
                harness,
                display_name,
            } => {
                write!(
                    formatter,
                    "{display_name} ({harness}) requires consent before running. Enable it in Harness access.",
                )
            }
            Self::AppendBlocks { source } => {
                write!(
                    formatter,
                    "Failed to append manager ledger blocks: {source}"
                )
            }
            Self::BlockingTask { operation, source } => {
                write!(formatter, "Manager {operation} task failed: {source}")
            }
            Self::ConfigSelection { source } => {
                write!(formatter, "Invalid manager model configuration: {source}")
            }
            Self::InvalidPathEncoding { kind } => {
                write!(formatter, "Manager {kind} path is not valid UTF-8.")
            }
            Self::InvalidAttachmentName { name } => {
                write!(formatter, "Invalid manager attachment filename: {name}")
            }
            Self::AcquireVm { source } => source.fmt(formatter),
            Self::Agentd { operation, source } => {
                write!(formatter, "Manager agentd {operation} failed: {source}")
            }
            Self::Cancelled => formatter.write_str("Manager turn was cancelled."),
        }
    }
}

impl Error for ManagerRunnerError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::LoadConversation { source }
            | Self::LoadBlocks { source }
            | Self::LoadParentBlocks { source }
            | Self::LoadProject { source }
            | Self::LoadPrimaryWorktree { source }
            | Self::LoadWorktrees { source }
            | Self::PersistWorktree { source }
            | Self::LoadSession { source }
            | Self::LoadParentSession { source }
            | Self::LoadCatalog { source }
            | Self::LoadConsent { source }
            | Self::AppendBlocks { source } => Some(source),
            Self::BlockingTask { source, .. } => Some(source),
            Self::ConfigSelection { source } => Some(source),
            Self::AcquireVm { source } => Some(source),
            Self::Agentd { source, .. } => Some(source),
            Self::ProjectNotFound
            | Self::ConversationNotFound
            | Self::CodingProjectDirMissing { .. }
            | Self::CodingWorktreeMissing
            | Self::UnknownHarness { .. }
            | Self::HarnessConsentRequired { .. }
            | Self::InvalidPathEncoding { .. }
            | Self::InvalidAttachmentName { .. }
            | Self::Cancelled => None,
        }
    }
}
