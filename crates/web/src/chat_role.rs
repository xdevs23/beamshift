// SPDX-License-Identifier: AGPL-3.0-only

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ChatSurfaceRole {
    Manager,
    CodingSession,
}

impl ChatSurfaceRole {
    #[must_use]
    pub const fn route_segment(self) -> &'static str {
        match self {
            Self::Manager => "manager",
            Self::CodingSession => "sessions",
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
    pub const fn syncs_url_conversation_id(self) -> bool {
        matches!(self, Self::CodingSession)
    }

    #[must_use]
    pub const fn draft_key_prefix(self) -> &'static str {
        match self {
            Self::Manager => "beamshift:manager-draft:",
            Self::CodingSession => "beamshift:session-draft:",
        }
    }

    #[must_use]
    pub const fn railbar_aria_label(self) -> &'static str {
        match self {
            Self::Manager => "Project Manager chats",
            Self::CodingSession => "Coding session chats",
        }
    }

    #[must_use]
    pub const fn composer_aria_label(self) -> &'static str {
        match self {
            Self::Manager => "Message to Project Manager",
            Self::CodingSession => "Message coding session",
        }
    }

    #[must_use]
    pub const fn composer_placeholder(self) -> &'static str {
        match self {
            Self::Manager => "Message the Project Manager…",
            Self::CodingSession => "Describe a task or question…",
        }
    }

    #[must_use]
    pub const fn run_turn_tooltip(self) -> &'static str {
        match self {
            Self::Manager => "Send this unanswered message to the Project Manager",
            Self::CodingSession => "Send this unanswered message to the coding session",
        }
    }

    #[must_use]
    pub const fn empty_state_heading(self) -> &'static str {
        match self {
            Self::Manager => "Project Manager",
            Self::CodingSession => "Coding Session",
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
        }
    }
}

#[cfg(test)]
mod tests {
    use super::ChatSurfaceRole;

    #[test]
    fn role_capability_flags_separate_manager_and_coding_session() {
        assert!(ChatSurfaceRole::Manager.supports_board_notifications());
        assert!(ChatSurfaceRole::Manager.supports_transfer());
        assert!(!ChatSurfaceRole::Manager.supports_worktree_selector());
        assert!(!ChatSurfaceRole::Manager.syncs_url_conversation_id());

        assert!(!ChatSurfaceRole::CodingSession.supports_board_notifications());
        assert!(!ChatSurfaceRole::CodingSession.supports_transfer());
        assert!(ChatSurfaceRole::CodingSession.supports_worktree_selector());
        assert!(ChatSurfaceRole::CodingSession.syncs_url_conversation_id());
        assert_ne!(
            ChatSurfaceRole::Manager.draft_key_prefix(),
            ChatSurfaceRole::CodingSession.draft_key_prefix()
        );
    }
}
