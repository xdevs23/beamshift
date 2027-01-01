// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ConversationKindWire;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatSurfaceRole {
    Manager,
    CodingSession,
    ScratchSession,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ImportTargetKind {
    #[default]
    Coding,
    Manager,
}

impl ImportTargetKind {
    #[must_use]
    pub const fn as_wire(self) -> ConversationKindWire {
        match self {
            Self::Coding => ConversationKindWire::Coding,
            Self::Manager => ConversationKindWire::Manager,
        }
    }

    #[must_use]
    pub const fn query_value(self) -> &'static str {
        match self {
            Self::Coding => "coding",
            Self::Manager => "manager",
        }
    }

    #[must_use]
    pub fn from_query_value(raw: &str) -> Option<Self> {
        match raw {
            "coding" => Some(Self::Coding),
            "manager" => Some(Self::Manager),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChatScope {
    Project(String),
    Scratch,
}

impl ChatScope {
    #[must_use]
    pub fn project_id(&self) -> Option<&str> {
        match self {
            Self::Project(id) => Some(id.as_str()),
            Self::Scratch => None,
        }
    }
}

impl ChatSurfaceRole {
    #[must_use]
    pub const fn route_segment(self) -> &'static str {
        match self {
            Self::Manager => "manager",
            Self::CodingSession => "sessions",
            Self::ScratchSession => "scratch",
        }
    }

    #[must_use]
    pub const fn supports_board_notifications(self) -> bool {
        matches!(self, Self::Manager)
    }

    #[must_use]
    pub const fn supports_transfer(self) -> bool {
        matches!(self, Self::Manager)
    }

    #[must_use]
    pub const fn supports_worktree_selector(self) -> bool {
        matches!(self, Self::CodingSession)
    }

    #[must_use]
    pub const fn supports_subagents(self) -> bool {
        matches!(self, Self::Manager | Self::CodingSession)
    }

    #[must_use]
    pub const fn import_target_kind(self) -> Option<ImportTargetKind> {
        match self {
            Self::CodingSession => Some(ImportTargetKind::Coding),
            Self::Manager => Some(ImportTargetKind::Manager),
            Self::ScratchSession => None,
        }
    }

    #[must_use]
    pub const fn requires_conversation_before_send(self) -> bool {
        matches!(self, Self::CodingSession | Self::ScratchSession)
    }

    #[must_use]
    pub const fn syncs_url_conversation_id(self) -> bool {
        matches!(
            self,
            Self::Manager | Self::CodingSession | Self::ScratchSession
        )
    }

    #[must_use]
    pub const fn railbar_aria_label(self) -> &'static str {
        match self {
            Self::Manager => "Project Manager chats",
            Self::CodingSession => "Session chats",
            Self::ScratchSession => "Scratch sessions",
        }
    }

    #[must_use]
    pub const fn composer_aria_label(self) -> &'static str {
        match self {
            Self::Manager => "Message to Project Manager",
            Self::CodingSession => "Message session",
            Self::ScratchSession => "Message scratch session",
        }
    }

    #[must_use]
    pub const fn composer_placeholder(self) -> &'static str {
        match self {
            Self::Manager => "Message the Project Manager…",
            Self::CodingSession => "Describe a task or question…",
            Self::ScratchSession => "Describe a task or experiment…",
        }
    }

    #[must_use]
    pub const fn run_turn_tooltip(self) -> &'static str {
        match self {
            Self::Manager => "Send this unanswered message to the Project Manager",
            Self::CodingSession => "Send this unanswered message to the session",
            Self::ScratchSession => "Send this unanswered message to the scratch session",
        }
    }

    #[must_use]
    pub const fn empty_state_heading(self) -> &'static str {
        match self {
            Self::Manager => "Project Manager",
            Self::CodingSession => "Session",
            Self::ScratchSession => "Scratch session",
        }
    }

    #[must_use]
    pub const fn empty_state_description(self) -> &'static str {
        match self {
            Self::Manager => {
                "Plan milestones, inspect code, and organize Board tasks with the Project Manager."
            }
            Self::CodingSession => {
                "Run headless coding agents on this project and switch to a terminal anytime."
            }
            Self::ScratchSession => {
                "Run a headless agent in a scratch folder whose files are kept on disk."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::ConversationKindWire;

    use super::{ChatScope, ChatSurfaceRole, ImportTargetKind};

    #[test]
    fn role_capability_flags_separate_manager_coding_and_scratch() {
        assert!(ChatSurfaceRole::Manager.supports_board_notifications());
        assert!(ChatSurfaceRole::Manager.supports_transfer());
        assert!(!ChatSurfaceRole::Manager.supports_worktree_selector());
        assert!(ChatSurfaceRole::Manager.supports_subagents());
        assert!(ChatSurfaceRole::Manager.syncs_url_conversation_id());
        assert_eq!(
            ChatSurfaceRole::Manager.import_target_kind(),
            Some(ImportTargetKind::Manager)
        );

        assert!(!ChatSurfaceRole::CodingSession.supports_board_notifications());
        assert!(!ChatSurfaceRole::CodingSession.supports_transfer());
        assert!(ChatSurfaceRole::CodingSession.supports_worktree_selector());
        assert!(ChatSurfaceRole::CodingSession.supports_subagents());
        assert!(ChatSurfaceRole::CodingSession.syncs_url_conversation_id());
        assert_eq!(
            ChatSurfaceRole::CodingSession.import_target_kind(),
            Some(ImportTargetKind::Coding)
        );

        assert!(!ChatSurfaceRole::ScratchSession.supports_board_notifications());
        assert!(!ChatSurfaceRole::ScratchSession.supports_transfer());
        assert!(!ChatSurfaceRole::ScratchSession.supports_worktree_selector());
        assert!(!ChatSurfaceRole::ScratchSession.supports_subagents());
        assert!(ChatSurfaceRole::ScratchSession.syncs_url_conversation_id());
        assert_eq!(ChatSurfaceRole::ScratchSession.import_target_kind(), None);
        assert_eq!(ChatSurfaceRole::ScratchSession.route_segment(), "scratch");

        assert_eq!(
            ImportTargetKind::Manager.as_wire(),
            ConversationKindWire::Manager
        );
        assert_eq!(
            ImportTargetKind::Coding.as_wire(),
            ConversationKindWire::Coding
        );
        assert_eq!(
            ImportTargetKind::from_query_value("manager"),
            Some(ImportTargetKind::Manager)
        );
        assert_eq!(
            ImportTargetKind::from_query_value("coding"),
            Some(ImportTargetKind::Coding)
        );
        assert_eq!(ImportTargetKind::from_query_value("scratch"), None);

        assert_eq!(ChatScope::Scratch.project_id(), None);
        assert_eq!(
            ChatScope::Project(String::from("p1")).project_id(),
            Some("p1")
        );
    }
}
