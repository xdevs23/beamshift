// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::board::{BoardAuthor, TaskId};

pub const MAX_COMMENT_BODY_CHARS: usize = 32_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskCommentId(i64);

impl TaskCommentId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for TaskCommentId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskComment {
    pub id: TaskCommentId,
    pub task_id: TaskId,
    pub parent_comment_id: Option<TaskCommentId>,
    pub author: BoardAuthor,
    pub body: String,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskComment {
    parent_comment_id: Option<TaskCommentId>,
    author: BoardAuthor,
    body: String,
}

impl NewTaskComment {
    /// # Errors
    pub fn new(
        parent_comment_id: Option<TaskCommentId>,
        author: BoardAuthor,
        body: String,
    ) -> Result<Self, TaskCommentRejection> {
        if body.trim().is_empty() {
            return Err(TaskCommentRejection::BodyBlank);
        }
        if body.chars().count() > MAX_COMMENT_BODY_CHARS {
            return Err(TaskCommentRejection::BodyTooLong);
        }
        Ok(Self {
            parent_comment_id,
            author,
            body,
        })
    }

    #[must_use]
    pub const fn parent_comment_id(&self) -> Option<TaskCommentId> {
        self.parent_comment_id
    }

    #[must_use]
    pub const fn author(&self) -> &BoardAuthor {
        &self.author
    }

    #[must_use]
    pub fn body(&self) -> &str {
        &self.body
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskCommentRejection {
    BodyBlank,
    BodyTooLong,
}

impl fmt::Display for TaskCommentRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BodyBlank => formatter.write_str("Comment body cannot be empty."),
            Self::BodyTooLong => write!(
                formatter,
                "Comment body must be at most {MAX_COMMENT_BODY_CHARS} characters."
            ),
        }
    }
}

impl Error for TaskCommentRejection {}
