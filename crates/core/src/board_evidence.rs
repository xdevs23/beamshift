// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::board::{BoardAuthor, TaskId};

pub const MAX_EVIDENCE_TITLE_CHARS: usize = 240;
pub const MAX_EVIDENCE_SUMMARY_CHARS: usize = 8_000;
pub const MAX_EVIDENCE_REFERENCE_CHARS: usize = 2_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskEvidenceId(i64);

impl TaskEvidenceId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for TaskEvidenceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskEvidenceKind {
    Command,
    File,
    Link,
    Note,
}

impl TaskEvidenceKind {
    pub const ALL: &'static [Self] = &[Self::Command, Self::File, Self::Link, Self::Note];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Command => "command",
            Self::File => "file",
            Self::Link => "link",
            Self::Note => "note",
        }
    }
}

impl fmt::Display for TaskEvidenceKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEvidenceKindParseError {
    pub raw: String,
}

impl fmt::Display for TaskEvidenceKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown task evidence kind: {}", self.raw)
    }
}

impl Error for TaskEvidenceKindParseError {}

impl FromStr for TaskEvidenceKind {
    type Err = TaskEvidenceKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "command" => Ok(Self::Command),
            "file" => Ok(Self::File),
            "link" => Ok(Self::Link),
            "note" => Ok(Self::Note),
            other => Err(TaskEvidenceKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskEvidence {
    pub id: TaskEvidenceId,
    pub task_id: TaskId,
    pub kind: TaskEvidenceKind,
    pub title: String,
    pub summary: String,
    pub reference: String,
    pub author: BoardAuthor,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskEvidence {
    kind: TaskEvidenceKind,
    title: String,
    summary: String,
    reference: String,
    author: BoardAuthor,
}

impl NewTaskEvidence {
    /// # Errors
    pub fn new(
        kind: TaskEvidenceKind,
        title: &str,
        summary: String,
        reference: &str,
        author: BoardAuthor,
    ) -> Result<Self, TaskEvidenceRejection> {
        let title = title.trim();
        if title.is_empty() {
            return Err(TaskEvidenceRejection::TitleBlank);
        }
        if title.chars().count() > MAX_EVIDENCE_TITLE_CHARS {
            return Err(TaskEvidenceRejection::TitleTooLong);
        }
        if summary.chars().count() > MAX_EVIDENCE_SUMMARY_CHARS {
            return Err(TaskEvidenceRejection::SummaryTooLong);
        }
        let reference = reference.trim();
        if reference.chars().count() > MAX_EVIDENCE_REFERENCE_CHARS {
            return Err(TaskEvidenceRejection::ReferenceTooLong);
        }
        Ok(Self {
            kind,
            title: title.to_owned(),
            summary,
            reference: reference.to_owned(),
            author,
        })
    }

    #[must_use]
    pub const fn kind(&self) -> TaskEvidenceKind {
        self.kind
    }

    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    #[must_use]
    pub fn summary(&self) -> &str {
        &self.summary
    }

    #[must_use]
    pub fn reference(&self) -> &str {
        &self.reference
    }

    #[must_use]
    pub const fn author(&self) -> &BoardAuthor {
        &self.author
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskEvidenceRejection {
    TitleBlank,
    TitleTooLong,
    SummaryTooLong,
    ReferenceTooLong,
}

impl fmt::Display for TaskEvidenceRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TitleBlank => formatter.write_str("Evidence title cannot be empty."),
            Self::TitleTooLong => write!(
                formatter,
                "Evidence title must be at most {MAX_EVIDENCE_TITLE_CHARS} characters."
            ),
            Self::SummaryTooLong => write!(
                formatter,
                "Evidence summary must be at most {MAX_EVIDENCE_SUMMARY_CHARS} characters."
            ),
            Self::ReferenceTooLong => write!(
                formatter,
                "Evidence reference must be at most {MAX_EVIDENCE_REFERENCE_CHARS} characters."
            ),
        }
    }
}

impl Error for TaskEvidenceRejection {}
