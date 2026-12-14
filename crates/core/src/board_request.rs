// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::board::{BoardAuthor, TaskId};

pub const MAX_REQUEST_QUESTION_CHARS: usize = 8_000;
pub const MAX_REQUEST_ANSWER_CHARS: usize = 16_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct TaskRequestId(i64);

impl TaskRequestId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for TaskRequestId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TaskRequestStatus {
    Open,
    Answered,
    Dismissed,
}

impl TaskRequestStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Answered => "answered",
            Self::Dismissed => "dismissed",
        }
    }

    #[must_use]
    pub const fn display_label(self) -> &'static str {
        match self {
            Self::Open => "Open",
            Self::Answered => "Answered",
            Self::Dismissed => "Dismissed",
        }
    }
}

impl fmt::Display for TaskRequestStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRequestStatusParseError {
    pub raw: String,
}

impl fmt::Display for TaskRequestStatusParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown task request status: {}", self.raw)
    }
}

impl Error for TaskRequestStatusParseError {}

impl FromStr for TaskRequestStatus {
    type Err = TaskRequestStatusParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "open" => Ok(Self::Open),
            "answered" => Ok(Self::Answered),
            "dismissed" => Ok(Self::Dismissed),
            other => Err(TaskRequestStatusParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskRequest {
    pub id: TaskRequestId,
    pub task_id: TaskId,
    pub question: String,
    pub status: TaskRequestStatus,
    pub answer: String,
    pub author: BoardAuthor,
    pub created_at: i64,
    pub updated_at: i64,
    pub resolved_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskRequest {
    question: String,
    author: BoardAuthor,
}

impl NewTaskRequest {
    pub fn new(question: &str, author: BoardAuthor) -> Result<Self, TaskRequestRejection> {
        let question = question.trim();
        if question.is_empty() {
            return Err(TaskRequestRejection::QuestionBlank);
        }
        if question.chars().count() > MAX_REQUEST_QUESTION_CHARS {
            return Err(TaskRequestRejection::QuestionTooLong);
        }
        Ok(Self {
            question: question.to_owned(),
            author,
        })
    }

    #[must_use]
    pub fn question(&self) -> &str {
        &self.question
    }

    #[must_use]
    pub const fn author(&self) -> &BoardAuthor {
        &self.author
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TaskRequestResolution {
    Answered { answer: String },
    Dismissed { answer: String },
}

impl TaskRequestResolution {
    pub fn answered(answer: &str) -> Result<Self, TaskRequestRejection> {
        let answer = answer.trim();
        if answer.is_empty() {
            return Err(TaskRequestRejection::AnswerBlank);
        }
        if answer.chars().count() > MAX_REQUEST_ANSWER_CHARS {
            return Err(TaskRequestRejection::AnswerTooLong);
        }
        Ok(Self::Answered {
            answer: answer.to_owned(),
        })
    }

    pub fn dismissed(answer: &str) -> Result<Self, TaskRequestRejection> {
        let answer = answer.trim();
        if answer.chars().count() > MAX_REQUEST_ANSWER_CHARS {
            return Err(TaskRequestRejection::AnswerTooLong);
        }
        Ok(Self::Dismissed {
            answer: answer.to_owned(),
        })
    }

    #[must_use]
    pub const fn status(&self) -> TaskRequestStatus {
        match self {
            Self::Answered { .. } => TaskRequestStatus::Answered,
            Self::Dismissed { .. } => TaskRequestStatus::Dismissed,
        }
    }

    #[must_use]
    pub fn answer(&self) -> &str {
        match self {
            Self::Answered { answer } | Self::Dismissed { answer } => answer,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskRequestRejection {
    QuestionBlank,
    QuestionTooLong,
    AnswerBlank,
    AnswerTooLong,
}

impl fmt::Display for TaskRequestRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::QuestionBlank => formatter.write_str("Request question cannot be empty."),
            Self::QuestionTooLong => write!(
                formatter,
                "Request question must be at most {MAX_REQUEST_QUESTION_CHARS} characters."
            ),
            Self::AnswerBlank => formatter.write_str("An answer is required to answer a request."),
            Self::AnswerTooLong => write!(
                formatter,
                "Request answer must be at most {MAX_REQUEST_ANSWER_CHARS} characters."
            ),
        }
    }
}

impl Error for TaskRequestRejection {}
