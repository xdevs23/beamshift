// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::board::TaskId;
use crate::project::ProjectId;

pub const MAX_TASK_SNIPPET_CONTENT_CHARS: usize = 16_384;
pub const MAX_TASK_SNIPPET_SOURCE_CHARS: usize = 160;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskSnippetId(i64);

impl TaskSnippetId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for TaskSnippetId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskSnippet {
    pub id: TaskSnippetId,
    pub project_id: ProjectId,
    pub task_id: TaskId,
    pub content: String,
    pub source: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskSnippet {
    content: String,
    source: String,
}

impl NewTaskSnippet {
    /// # Errors
    /// Returns [`TaskSnippetRejection`] if `content` is blank or either field is too long.
    pub fn new(content: String, source: &str) -> Result<Self, TaskSnippetRejection> {
        if content.trim().is_empty() {
            return Err(TaskSnippetRejection::ContentBlank);
        }
        if content.chars().count() > MAX_TASK_SNIPPET_CONTENT_CHARS {
            return Err(TaskSnippetRejection::ContentTooLong);
        }
        let source = source.trim();
        if source.chars().count() > MAX_TASK_SNIPPET_SOURCE_CHARS {
            return Err(TaskSnippetRejection::SourceTooLong);
        }
        Ok(Self {
            content,
            source: source.to_owned(),
        })
    }

    #[must_use]
    pub fn content(&self) -> &str {
        &self.content
    }

    #[must_use]
    pub fn source(&self) -> &str {
        &self.source
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskSnippetRejection {
    ContentBlank,
    ContentTooLong,
    SourceTooLong,
}

impl fmt::Display for TaskSnippetRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ContentBlank => formatter.write_str("Quote cannot be empty."),
            Self::ContentTooLong => write!(
                formatter,
                "Quote must be at most {MAX_TASK_SNIPPET_CONTENT_CHARS} characters."
            ),
            Self::SourceTooLong => write!(
                formatter,
                "Source must be at most {MAX_TASK_SNIPPET_SOURCE_CHARS} characters."
            ),
        }
    }
}

impl Error for TaskSnippetRejection {}
