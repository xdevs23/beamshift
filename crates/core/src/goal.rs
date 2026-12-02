// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::project::ProjectId;

// Product decision: ten priority bands P0 (highest) through P9.
pub const MAX_PRIORITY: u8 = 9;
// Product decision: one-line evidence stays concise enough to scan on a goal card.
pub const MAX_EVIDENCE_CHARS: usize = 80;
pub const MAX_GOAL_TEXT_CHARS: usize = 1_000;
pub const MAX_ENTRY_NUMBER_CHARS: usize = 32;
pub const MAX_TODO_TITLE_CHARS: usize = 240;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GoalId(i64);

impl GoalId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for GoalId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct GoalNumber(u32);

impl GoalNumber {
    #[must_use]
    pub const fn new(value: u32) -> Option<Self> {
        if value == 0 { None } else { Some(Self(value)) }
    }

    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self.0
    }
}

impl fmt::Display for GoalNumber {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "G{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Priority(u8);

impl Priority {
    #[must_use]
    pub const fn new(value: u8) -> Option<Self> {
        if value <= MAX_PRIORITY {
            Some(Self(value))
        } else {
            None
        }
    }

    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self.0
    }
}

impl fmt::Display for Priority {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "P{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EvidenceValidationError {
    Blank,
    NotOneLine,
    TooLong,
}

impl fmt::Display for EvidenceValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Blank => write!(formatter, "Done evidence cannot be empty."),
            Self::NotOneLine => write!(
                formatter,
                "Done evidence must be a single line without control characters."
            ),
            Self::TooLong => write!(
                formatter,
                "Done evidence must be at most {MAX_EVIDENCE_CHARS} characters."
            ),
        }
    }
}

impl Error for EvidenceValidationError {}

/// Validates and trims a done-mark evidence string (non-empty, single line, <= 80 Unicode scalar values).
///
/// # Errors
/// Returns [`EvidenceValidationError`] when the evidence is blank, contains line-breaking or
/// control characters, or exceeds [`MAX_EVIDENCE_CHARS`].
pub fn validate_evidence(raw: &str) -> Result<String, EvidenceValidationError> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(EvidenceValidationError::Blank);
    }
    if trimmed.chars().any(is_line_breaking_or_control) {
        return Err(EvidenceValidationError::NotOneLine);
    }
    if trimmed.chars().count() > MAX_EVIDENCE_CHARS {
        return Err(EvidenceValidationError::TooLong);
    }
    Ok(trimmed.to_owned())
}

const fn is_line_breaking_or_control(ch: char) -> bool {
    matches!(ch, '\u{0000}'..='\u{001f}' | '\u{007f}'..='\u{009f}' | '\u{2028}' | '\u{2029}')
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachedTodo {
    pub entry_number: String,
    pub title: String,
    pub attached_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Goal {
    pub id: GoalId,
    pub project_id: ProjectId,
    pub number: GoalNumber,
    pub text: String,
    pub priority: Option<Priority>,
    pub depends_on_id: Option<GoalId>,
    pub done_evidence: Option<String>,
    pub done_at: Option<i64>,
    pub cleared_at: Option<i64>,
    pub created_at: i64,
    pub updated_at: i64,
    pub todos: Vec<AttachedTodo>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewGoal {
    pub project_id: ProjectId,
    pub text: String,
    pub priority: Option<Priority>,
    pub depends_on_id: Option<GoalId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GoalTextEdit {
    pub id: GoalId,
    pub text: String,
    pub edited_from: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TodoAttachment {
    pub entry_number: String,
    pub title: String,
}

pub trait GoalStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// Lists all goals (open and cleared) for a project, with attached entries.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying the store fails.
    fn list_goals(&self, project_id: &ProjectId) -> Result<Vec<Goal>, Self::Error>;

    /// Creates a new goal in a project under the next unused per-project number.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the project or dependency is missing/closed or storage fails.
    fn create_goal(&self, input: &NewGoal) -> Result<Goal, Self::Error>;

    /// Edits the text of an open goal, removing its done mark and cascading to dependents if needed.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the goal is missing/closed, text diverged from `edited_from`, or
    /// storage fails.
    fn edit_goal_text(&self, input: &GoalTextEdit) -> Result<Goal, Self::Error>;

    /// Sets or clears the priority of an open goal.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the goal is missing/closed or storage fails.
    fn set_priority(&self, id: GoalId, priority: Option<Priority>) -> Result<Goal, Self::Error>;

    /// Sets or clears the dependency of an open goal, rejecting cycles and cascade-unmarking waiting goals.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the goal or dependency is missing/closed, a cycle would form, or
    /// storage fails.
    fn set_dependency(
        &self,
        id: GoalId,
        depends_on_id: Option<GoalId>,
    ) -> Result<Goal, Self::Error>;

    /// Marks an open goal as done with validated one-line evidence.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the goal is missing/closed, its open dependency is unfinished, or
    /// storage fails.
    fn mark_done(&self, id: GoalId, evidence: &str) -> Result<Goal, Self::Error>;

    /// Removes the done mark from an open goal and cascades to any open goals depending on it.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the goal is missing/closed, not marked done, or storage fails.
    fn unmark_done(&self, id: GoalId) -> Result<Goal, Self::Error>;

    /// Retires an open goal by setting `cleared_at`, permanently retiring its per-project number.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the goal is missing/closed or storage fails.
    fn clear_goal(&self, id: GoalId) -> Result<Goal, Self::Error>;

    /// Attaches or updates a TODO entry chip on an open goal.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the goal is missing/closed or storage fails.
    fn attach_todo(&self, id: GoalId, attachment: &TodoAttachment) -> Result<Goal, Self::Error>;

    /// Detaches a TODO entry chip from an open goal.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the goal is missing/closed, the entry is not attached, or storage fails.
    fn detach_todo(&self, id: GoalId, entry_number: &str) -> Result<Goal, Self::Error>;
}
