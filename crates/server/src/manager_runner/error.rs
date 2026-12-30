// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::path::PathBuf;

use beamshift_contracts::{HarnessAuthRequiredDetails, HarnessId};
use beamshift_store::StoreError;
use tokio::task;

use crate::agentd_bridge::AgentdBridgeError;
use crate::harness_auth::auth_required_message;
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
    CreateWorktree {
        source: crate::git_repos::GitRepoError,
    },
    CodingProjectDirMissing {
        path: PathBuf,
    },
    CodingWorktreeMissing,
    LoadScratchSession {
        source: StoreError,
    },
    ScratchSessionMissing,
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
    LoadSubagents {
        source: StoreError,
    },
    UnknownHarness {
        harness: HarnessId,
    },
    HarnessConsentRequired {
        harness: HarnessId,
        display_name: String,
    },
    HarnessAuthRequired(Box<HarnessAuthRequiredDetails>),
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
    UnseededSlashCommand,
    CompactionRecordEmpty,
    CommandOutputRecordEmpty,
    Cancelled,
}

impl ManagerRunnerError {
    fn store_failure_label(&self) -> Option<(&'static str, &StoreError)> {
        match self {
            Self::LoadConversation { source } => Some(("Failed to load conversation", source)),
            Self::LoadBlocks { source } => Some(("Failed to load conversation blocks", source)),
            Self::LoadParentBlocks { source } => {
                Some(("Failed to load parent conversation blocks", source))
            }
            Self::LoadProject { source } => Some(("Failed to load project", source)),
            Self::LoadPrimaryWorktree { source } => {
                Some(("Failed to load primary worktree", source))
            }
            Self::LoadWorktrees { source } => Some(("Failed to load project worktrees", source)),
            Self::PersistWorktree { source } => {
                Some(("Failed to persist conversation worktree", source))
            }
            Self::LoadScratchSession { source } => {
                Some(("Failed to load scratch session metadata", source))
            }
            Self::LoadSession { source } => Some(("Failed to load manager session state", source)),
            Self::LoadParentSession { source } => {
                Some(("Failed to load parent manager session state", source))
            }
            Self::LoadCatalog { source } => Some(("Failed to load manager model catalog", source)),
            Self::LoadConsent { source } => Some(("Failed to load harness consent state", source)),
            Self::LoadSubagents { source } => {
                Some(("Failed to load conversation subagents", source))
            }
            Self::AppendBlocks { source } => {
                Some(("Failed to append manager ledger blocks", source))
            }
            _ => None,
        }
    }
}

impl fmt::Display for ManagerRunnerError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some((label, source)) = self.store_failure_label() {
            return write!(formatter, "{label}: {source}");
        }
        match self {
            Self::CodingProjectDirMissing { path } => {
                write!(
                    formatter,
                    "Project directory {} is missing on disk.",
                    path.display()
                )
            }
            Self::CreateWorktree { .. } => formatter.write_str(
                "Failed to create an isolated session worktree. The failure was recorded in server logs. Check the repository state or select an existing worktree, then retry.",
            ),
            Self::CodingWorktreeMissing => formatter
                .write_str("No existing worktree directory is available on disk for this session."),
            Self::ScratchSessionMissing => {
                formatter.write_str("Scratch session metadata not found.")
            }
            Self::ProjectNotFound => {
                formatter.write_str("Project not found for manager conversation.")
            }
            Self::ConversationNotFound => formatter.write_str("Conversation not found."),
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
            Self::HarnessAuthRequired(details) => {
                formatter.write_str(&auth_required_message(details))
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
            Self::UnseededSlashCommand => formatter.write_str(
                "Send a message first to initialize this resumed or switched session before running a slash command.",
            ),
            Self::CompactionRecordEmpty => {
                formatter.write_str("Failed to record context compaction block.")
            }
            Self::CommandOutputRecordEmpty => {
                formatter.write_str("Failed to record slash command output block.")
            }
            Self::Cancelled => formatter.write_str("Manager turn was cancelled."),
            Self::LoadConversation { .. }
            | Self::LoadBlocks { .. }
            | Self::LoadParentBlocks { .. }
            | Self::LoadProject { .. }
            | Self::LoadPrimaryWorktree { .. }
            | Self::LoadWorktrees { .. }
            | Self::PersistWorktree { .. }
            | Self::LoadScratchSession { .. }
            | Self::LoadSession { .. }
            | Self::LoadParentSession { .. }
            | Self::LoadCatalog { .. }
            | Self::LoadConsent { .. }
            | Self::LoadSubagents { .. }
            | Self::AppendBlocks { .. } => Ok(()),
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
            | Self::LoadScratchSession { source }
            | Self::LoadSession { source }
            | Self::LoadParentSession { source }
            | Self::LoadCatalog { source }
            | Self::LoadConsent { source }
            | Self::LoadSubagents { source }
            | Self::AppendBlocks { source } => Some(source),
            Self::BlockingTask { source, .. } => Some(source),
            Self::ConfigSelection { source } => Some(source),
            Self::CreateWorktree { source } => Some(source),
            Self::AcquireVm { source } => Some(source),
            Self::Agentd { source, .. } => Some(source),
            Self::ProjectNotFound
            | Self::ConversationNotFound
            | Self::CodingProjectDirMissing { .. }
            | Self::CodingWorktreeMissing
            | Self::ScratchSessionMissing
            | Self::UnknownHarness { .. }
            | Self::HarnessConsentRequired { .. }
            | Self::HarnessAuthRequired(_)
            | Self::InvalidPathEncoding { .. }
            | Self::InvalidAttachmentName { .. }
            | Self::UnseededSlashCommand
            | Self::CompactionRecordEmpty
            | Self::CommandOutputRecordEmpty
            | Self::Cancelled => None,
        }
    }
}
