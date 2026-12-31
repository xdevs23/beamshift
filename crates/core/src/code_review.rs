// SPDX-License-Identifier: AGPL-3.0-only

mod verdict;

use std::error::Error;
use std::fmt;

use crate::ledger::ConversationId;
use crate::project::ProjectId;
use crate::subagent::normalize_workspace_subdir;

pub use verdict::{ReviewVerdict, ReviewVerdictKind, parse_review_verdict};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ReviewGroupId(i64);

impl ReviewGroupId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for ReviewGroupId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SkippedReviewLensRecord {
    pub id: String,
    pub title: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewCodeReviewGroup {
    pub parent_conversation_id: ConversationId,
    pub project_id: ProjectId,
    pub base_ref: Option<String>,
    pub workspace_subdir: String,
    pub board_task_key: Option<String>,
    pub touched_file_count: u32,
    pub is_rereview: bool,
    pub skipped_lenses: Vec<SkippedReviewLensRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedNewCodeReviewGroup {
    pub parent_conversation_id: ConversationId,
    pub project_id: ProjectId,
    pub base_ref: Option<String>,
    pub workspace_subdir: String,
    pub board_task_key: Option<String>,
    pub touched_file_count: u32,
    pub is_rereview: bool,
    pub skipped_lenses: Vec<SkippedReviewLensRecord>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReviewGroup {
    pub id: ReviewGroupId,
    pub parent_conversation_id: ConversationId,
    pub project_id: ProjectId,
    pub base_ref: Option<String>,
    pub workspace_subdir: String,
    pub board_task_key: Option<String>,
    pub touched_file_count: u32,
    pub is_rereview: bool,
    pub skipped_lenses: Vec<SkippedReviewLensRecord>,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentReviewLink {
    pub review_group_id: ReviewGroupId,
    pub lens_id: String,
    pub lens_title: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodeReviewGroupValidationError {
    InvalidWorkspaceSubdir { raw: String },
    BlankLensId,
    BlankLensTitle,
}

impl fmt::Display for CodeReviewGroupValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidWorkspaceSubdir { raw } => write!(
                formatter,
                "review workspace subdir '{raw}' must be a relative path without '..' or separators"
            ),
            Self::BlankLensId => formatter.write_str("review lens id cannot be blank"),
            Self::BlankLensTitle => formatter.write_str("review lens title cannot be blank"),
        }
    }
}

impl Error for CodeReviewGroupValidationError {}

impl SubagentReviewLink {
    pub fn validate(&self) -> Result<Self, CodeReviewGroupValidationError> {
        let lens_id = self.lens_id.trim();
        if lens_id.is_empty() {
            return Err(CodeReviewGroupValidationError::BlankLensId);
        }
        let lens_title = self.lens_title.trim();
        if lens_title.is_empty() {
            return Err(CodeReviewGroupValidationError::BlankLensTitle);
        }
        Ok(Self {
            review_group_id: self.review_group_id,
            lens_id: lens_id.to_owned(),
            lens_title: lens_title.to_owned(),
        })
    }
}

impl NewCodeReviewGroup {
    pub fn validate(&self) -> Result<ValidatedNewCodeReviewGroup, CodeReviewGroupValidationError> {
        let workspace_subdir =
            normalize_workspace_subdir(&self.workspace_subdir).map_err(|_| {
                CodeReviewGroupValidationError::InvalidWorkspaceSubdir {
                    raw: self.workspace_subdir.clone(),
                }
            })?;
        let base_ref = self
            .base_ref
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let board_task_key = self
            .board_task_key
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let mut skipped_lenses = Vec::with_capacity(self.skipped_lenses.len());
        for skipped in &self.skipped_lenses {
            let id = skipped.id.trim();
            if id.is_empty() {
                return Err(CodeReviewGroupValidationError::BlankLensId);
            }
            let title = skipped.title.trim();
            if title.is_empty() {
                return Err(CodeReviewGroupValidationError::BlankLensTitle);
            }
            skipped_lenses.push(SkippedReviewLensRecord {
                id: id.to_owned(),
                title: title.to_owned(),
                reason: skipped.reason.trim().to_owned(),
            });
        }
        Ok(ValidatedNewCodeReviewGroup {
            parent_conversation_id: self.parent_conversation_id,
            project_id: self.project_id.clone(),
            base_ref,
            workspace_subdir,
            board_task_key,
            touched_file_count: self.touched_file_count,
            is_rereview: self.is_rereview,
            skipped_lenses,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        CodeReviewGroupValidationError, NewCodeReviewGroup, ReviewGroupId, SkippedReviewLensRecord,
        SubagentReviewLink,
    };
    use crate::ledger::ConversationId;
    use crate::project::ProjectId;

    #[test]
    fn validates_review_group_and_link_inputs() -> Result<(), CodeReviewGroupValidationError> {
        let group = NewCodeReviewGroup {
            parent_conversation_id: ConversationId::new(1),
            project_id: ProjectId::new("proj-1"),
            base_ref: Some(String::from("  main  ")),
            workspace_subdir: String::from("./crates/web/"),
            board_task_key: Some(String::from(" #372 ")),
            touched_file_count: 14,
            is_rereview: true,
            skipped_lenses: vec![SkippedReviewLensRecord {
                id: String::from(" ui-copy "),
                title: String::from(" UI & Copy "),
                reason: String::from(" no web files touched "),
            }],
        }
        .validate()?;

        assert_eq!(group.base_ref.as_deref(), Some("main"));
        assert_eq!(group.workspace_subdir, "crates/web");
        assert_eq!(group.board_task_key.as_deref(), Some("#372"));
        assert_eq!(group.skipped_lenses[0].id, "ui-copy");
        assert_eq!(group.skipped_lenses[0].title, "UI & Copy");
        assert_eq!(group.skipped_lenses[0].reason, "no web files touched");

        let link = SubagentReviewLink {
            review_group_id: ReviewGroupId::new(7),
            lens_id: String::from(" correctness "),
            lens_title: String::from(" Correctness "),
        }
        .validate()?;
        assert_eq!(link.lens_id, "correctness");
        assert_eq!(link.lens_title, "Correctness");

        assert!(matches!(
            SubagentReviewLink {
                review_group_id: ReviewGroupId::new(7),
                lens_id: String::from("   "),
                lens_title: String::from("Correctness"),
            }
            .validate(),
            Err(CodeReviewGroupValidationError::BlankLensId)
        ));
        Ok(())
    }
}
