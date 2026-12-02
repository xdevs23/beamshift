// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::goal::GoalId;
use crate::project::ProjectId;

// Product decision: keep single recorded verbatim ideas bounded while roomy enough for full notes.
pub const MAX_IDEA_WORDS_CHARS: usize = 8_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct IdeaId(i64);

impl IdeaId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for IdeaId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FormerLinkKind {
    Entry,
    Goal,
}

impl FormerLinkKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Entry => "entry",
            Self::Goal => "goal",
        }
    }
}

impl FromStr for FormerLinkKind {
    type Err = ();

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "entry" => Ok(Self::Entry),
            "goal" => Ok(Self::Goal),
            _ => Err(()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdeaLink {
    Entry {
        entry_number: String,
    },
    Goal {
        goal_id: GoalId,
        goal_number: Option<u32>,
        goal_text: Option<String>,
    },
    Project {
        was_for_kind: Option<FormerLinkKind>,
        was_for_label: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Idea {
    pub id: IdeaId,
    pub project_id: ProjectId,
    pub link: IdeaLink,
    pub words: String,
    pub recorded_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NewIdeaLink {
    Entry { entry_number: String },
    Goal { goal_id: GoalId },
    Project,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewIdea {
    pub project_id: ProjectId,
    pub link: NewIdeaLink,
    pub words: String,
}

pub trait IdeaStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// Lists all recorded ideas for a project ordered Entries -> Goals -> Project, oldest first.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying the store fails.
    fn list_ideas(&self, project_id: &ProjectId) -> Result<Vec<Idea>, Self::Error>;

    /// Persists a new verbatim idea in a project.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the project or target open goal is missing/closed or storage fails.
    fn create_idea(&self, input: &NewIdea) -> Result<Idea, Self::Error>;

    /// Relinks a single entry- or goal-linked idea to the project, preserving its former label.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the idea does not exist or storage fails.
    fn relink_idea_to_project(&self, id: IdeaId) -> Result<Idea, Self::Error>;

    /// Relinks every idea linked to `entry_number` or any dotted sub-entry under it to the project.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if the project does not exist or storage fails.
    fn unlink_entry_ideas(
        &self,
        project_id: &ProjectId,
        entry_number: &str,
    ) -> Result<usize, Self::Error>;

    /// Deletes an idea by identifier, returning `true` when a row was removed.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if deleting fails.
    fn delete_idea(&self, id: IdeaId) -> Result<bool, Self::Error>;
}
