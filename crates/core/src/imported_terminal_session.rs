// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::HarnessId;
use crate::ledger::{Conversation, ConversationId, ConversationKind, NewBlock};
use crate::manager_session::{HarnessSessionId, VmId};
use crate::project::ProjectId;
use crate::worktree::WorktreeId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnknownTerminalSessionImportMode {
    raw: String,
}

impl UnknownTerminalSessionImportMode {
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.raw
    }
}

impl fmt::Display for UnknownTerminalSessionImportMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "unknown terminal session import mode '{}'",
            self.raw
        )
    }
}

impl Error for UnknownTerminalSessionImportMode {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TerminalSessionImportMode {
    Resume,
    Fork,
}

impl TerminalSessionImportMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Resume => "resume",
            Self::Fork => "fork",
        }
    }
}

impl fmt::Display for TerminalSessionImportMode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for TerminalSessionImportMode {
    type Err = UnknownTerminalSessionImportMode;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "resume" => Ok(Self::Resume),
            "fork" => Ok(Self::Fork),
            other => Err(UnknownTerminalSessionImportMode {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedTerminalSessionRecord {
    pub conversation_id: ConversationId,
    pub project_id: ProjectId,
    pub conversation_kind: ConversationKind,
    pub harness: HarnessId,
    pub source_session_id: HarnessSessionId,
    pub import_mode: TerminalSessionImportMode,
    pub source_root: String,
    pub pending_fork: bool,
    pub history_truncated: bool,
    pub imported_turn_count: u32,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportTerminalSessionTx {
    pub project_id: ProjectId,
    pub kind: ConversationKind,
    pub worktree_id: Option<WorktreeId>,
    pub in_tree: bool,
    pub harness: HarnessId,
    pub source_session_id: HarnessSessionId,
    pub import_mode: TerminalSessionImportMode,
    pub source_root: String,
    pub history_truncated: bool,
    pub imported_turn_count: u32,
    pub initial_blocks: Vec<NewBlock>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ImportedConversationOutcome {
    pub conversation: Conversation,
    pub record: ImportedTerminalSessionRecord,
    pub reused_existing: bool,
}

pub trait ImportedTerminalSessionStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn get_imported_terminal_session(
        &self,
        conversation_id: ConversationId,
    ) -> Result<Option<ImportedTerminalSessionRecord>, Self::Error>;

    fn list_imported_terminal_sessions_for_project(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<ImportedTerminalSessionRecord>, Self::Error>;

    fn list_native_harness_sessions_for_project(
        &self,
        project_id: &ProjectId,
    ) -> Result<Vec<(HarnessId, HarnessSessionId)>, Self::Error>;

    fn import_terminal_session_conversation(
        &self,
        input: &ImportTerminalSessionTx,
    ) -> Result<ImportedConversationOutcome, Self::Error>;

    fn update_imported_terminal_session_source_root(
        &self,
        conversation_id: ConversationId,
        source_root: &str,
    ) -> Result<(), Self::Error>;

    fn clear_imported_terminal_session_pending_fork(
        &self,
        conversation_id: ConversationId,
    ) -> Result<(), Self::Error>;

    fn commit_imported_terminal_session_fork(
        &self,
        conversation_id: ConversationId,
        harness: &HarnessId,
        forked_session_id: &HarnessSessionId,
        vm_id: Option<&VmId>,
    ) -> Result<(), Self::Error>;
}
