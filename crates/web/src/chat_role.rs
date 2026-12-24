// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatSurfaceRole {
    Manager,
    CodingSession,
    ScratchSession,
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
                "Run an ephemeral headless agent in a temporary folder cleared when the VM stops."
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{ChatScope, ChatSurfaceRole};

    #[test]
    fn role_capability_flags_separate_manager_coding_and_scratch() {
        assert!(ChatSurfaceRole::Manager.supports_board_notifications());
        assert!(ChatSurfaceRole::Manager.supports_transfer());
        assert!(!ChatSurfaceRole::Manager.supports_worktree_selector());
        assert!(ChatSurfaceRole::Manager.supports_subagents());
        assert!(ChatSurfaceRole::Manager.syncs_url_conversation_id());

        assert!(!ChatSurfaceRole::CodingSession.supports_board_notifications());
        assert!(!ChatSurfaceRole::CodingSession.supports_transfer());
        assert!(ChatSurfaceRole::CodingSession.supports_worktree_selector());
        assert!(ChatSurfaceRole::CodingSession.supports_subagents());
        assert!(ChatSurfaceRole::CodingSession.syncs_url_conversation_id());

        assert!(!ChatSurfaceRole::ScratchSession.supports_board_notifications());
        assert!(!ChatSurfaceRole::ScratchSession.supports_transfer());
        assert!(!ChatSurfaceRole::ScratchSession.supports_worktree_selector());
        assert!(!ChatSurfaceRole::ScratchSession.supports_subagents());
        assert!(ChatSurfaceRole::ScratchSession.syncs_url_conversation_id());
        assert_eq!(ChatSurfaceRole::ScratchSession.route_segment(), "scratch");

        assert_eq!(ChatScope::Scratch.project_id(), None);
        assert_eq!(
            ChatScope::Project(String::from("p1")).project_id(),
            Some("p1")
        );
    }
}
