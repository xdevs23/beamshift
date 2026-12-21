// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use crate::access::AccessLinkId;
use crate::attachment::StoredAttachment;
use crate::board::{BoardAuthor, TaskId};
use crate::project::ProjectId;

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

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct CommentAttachmentId(String);

impl CommentAttachmentId {
    #[must_use]
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn into_inner(self) -> String {
        self.0
    }
}

impl fmt::Display for CommentAttachmentId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CommentBlock {
    Text {
        content: String,
    },
    Attachment {
        attachment_id: CommentAttachmentId,
        attachment: StoredAttachment,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CommentAttachmentRecord {
    pub attachment_id: CommentAttachmentId,
    pub comment_id: TaskCommentId,
    pub task_id: TaskId,
    pub project_id: ProjectId,
    pub attachment: StoredAttachment,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DeletedTaskComment {
    pub project_id: ProjectId,
    pub attachment_files: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskComment {
    pub id: TaskCommentId,
    pub task_id: TaskId,
    pub parent_comment_id: Option<TaskCommentId>,
    pub author: BoardAuthor,
    pub actor_link_id: Option<AccessLinkId>,
    pub actor_link_label: Option<String>,
    pub blocks: Vec<CommentBlock>,
    pub created_at: i64,
    pub updated_at: i64,
}

impl TaskComment {
    #[must_use]
    pub fn text_content(&self) -> Option<&str> {
        self.blocks.iter().find_map(|block| match block {
            CommentBlock::Text { content } => Some(content.as_str()),
            CommentBlock::Attachment { .. } => None,
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewTaskComment {
    parent_comment_id: Option<TaskCommentId>,
    author: BoardAuthor,
    actor_link_id: Option<AccessLinkId>,
    blocks: Vec<CommentBlock>,
}

impl NewTaskComment {
    pub fn new(
        parent_comment_id: Option<TaskCommentId>,
        author: BoardAuthor,
        body: String,
    ) -> Result<Self, TaskCommentRejection> {
        Self::from_parts(parent_comment_id, author, Some(body), Vec::new())
    }

    pub fn from_parts(
        parent_comment_id: Option<TaskCommentId>,
        author: BoardAuthor,
        body: Option<String>,
        attachments: Vec<(CommentAttachmentId, StoredAttachment)>,
    ) -> Result<Self, TaskCommentRejection> {
        let mut blocks = Vec::with_capacity(attachments.len() + 1);
        for (attachment_id, attachment) in attachments {
            blocks.push(CommentBlock::Attachment {
                attachment_id,
                attachment,
            });
        }
        if let Some(text) = body
            && !text.trim().is_empty()
        {
            if text.chars().count() > MAX_COMMENT_BODY_CHARS {
                return Err(TaskCommentRejection::BodyTooLong);
            }
            blocks.push(CommentBlock::Text { content: text });
        }
        if blocks.is_empty() {
            return Err(TaskCommentRejection::BodyBlank);
        }
        Ok(Self {
            parent_comment_id,
            author,
            actor_link_id: None,
            blocks,
        })
    }

    #[must_use]
    pub const fn with_actor_link(mut self, actor_link_id: Option<AccessLinkId>) -> Self {
        self.actor_link_id = actor_link_id;
        self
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
    pub const fn actor_link_id(&self) -> Option<AccessLinkId> {
        self.actor_link_id
    }

    #[must_use]
    pub fn blocks(&self) -> &[CommentBlock] {
        &self.blocks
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
            Self::BodyBlank => formatter.write_str("Comment cannot be empty."),
            Self::BodyTooLong => write!(
                formatter,
                "Comment body must be at most {MAX_COMMENT_BODY_CHARS} characters."
            ),
        }
    }
}

impl Error for TaskCommentRejection {}
