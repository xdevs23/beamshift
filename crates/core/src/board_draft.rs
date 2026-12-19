// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::board::{MilestoneId, TaskId};
use crate::ledger::ConversationId;
use crate::project::ProjectId;

pub const MAX_DRAFT_TITLE_CHARS: usize = 240;
pub const MAX_DRAFT_FILE_PATH_CHARS: usize = 512;
pub const MAX_DRAFT_STORED_FILE_CHARS: usize = 128;
pub const MAX_DRAFT_AUTHOR_CHARS: usize = 120;
pub const MAX_DRAFT_FEEDBACK_CHARS: usize = 8_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct DraftId(i64);

impl DraftId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for DraftId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DraftKind {
    Design,
    Technical,
}

impl DraftKind {
    pub const ALL: &'static [Self] = &[Self::Design, Self::Technical];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Design => "design",
            Self::Technical => "technical",
        }
    }
}

impl fmt::Display for DraftKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftKindParseError {
    pub raw: String,
}

impl fmt::Display for DraftKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown draft kind: {}", self.raw)
    }
}

impl Error for DraftKindParseError {}

impl FromStr for DraftKind {
    type Err = DraftKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "design" => Ok(Self::Design),
            "technical" => Ok(Self::Technical),
            other => Err(DraftKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DraftStatus {
    Waiting,
    Approved,
    Rejected,
    Dismissed,
}

impl DraftStatus {
    pub const ALL: &'static [Self] = &[
        Self::Waiting,
        Self::Approved,
        Self::Rejected,
        Self::Dismissed,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Waiting => "waiting",
            Self::Approved => "approved",
            Self::Rejected => "rejected",
            Self::Dismissed => "dismissed",
        }
    }
}

impl fmt::Display for DraftStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftStatusParseError {
    pub raw: String,
}

impl fmt::Display for DraftStatusParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown draft status: {}", self.raw)
    }
}

impl Error for DraftStatusParseError {}

impl FromStr for DraftStatus {
    type Err = DraftStatusParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "waiting" => Ok(Self::Waiting),
            "approved" => Ok(Self::Approved),
            "rejected" => Ok(Self::Rejected),
            "dismissed" => Ok(Self::Dismissed),
            other => Err(DraftStatusParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DraftTarget {
    Task(TaskId),
    Milestone(MilestoneId),
}

impl DraftTarget {
    #[must_use]
    pub const fn task_id(self) -> Option<TaskId> {
        match self {
            Self::Task(id) => Some(id),
            Self::Milestone(_) => None,
        }
    }

    #[must_use]
    pub const fn milestone_id(self) -> Option<MilestoneId> {
        match self {
            Self::Task(_) => None,
            Self::Milestone(id) => Some(id),
        }
    }

    #[must_use]
    pub fn display_key(self) -> String {
        match self {
            Self::Task(task_id) => task_id.display_key(),
            Self::Milestone(milestone_id) => milestone_id.display_key(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BoardDraft {
    pub id: DraftId,
    pub project_id: ProjectId,
    pub target: DraftTarget,
    pub kind: DraftKind,
    pub title: String,
    pub file_path: String,
    pub stored_file: Option<String>,
    pub author: String,
    pub status: DraftStatus,
    pub feedback: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub decided_at: Option<i64>,
    pub last_touched_conversation_id: Option<ConversationId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingDraftRejection {
    pub draft: BoardDraft,
    pub event_seq: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PendingDraftRejectionRef {
    pub draft_id: DraftId,
    pub event_seq: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewBoardDraft {
    kind: DraftKind,
    title: String,
    file_path: String,
    stored_file: Option<String>,
    author: String,
    last_touched_conversation_id: Option<ConversationId>,
}

impl NewBoardDraft {
    pub fn new(
        kind: DraftKind,
        title: &str,
        file_path: &str,
        author: &str,
    ) -> Result<Self, BoardDraftRejection> {
        let title = title.trim();
        if title.is_empty() {
            return Err(BoardDraftRejection::TitleBlank);
        }
        if title.chars().count() > MAX_DRAFT_TITLE_CHARS {
            return Err(BoardDraftRejection::TitleTooLong);
        }
        let file_path = validate_file_path(file_path.trim())?;
        let author = author.trim();
        if author.chars().count() > MAX_DRAFT_AUTHOR_CHARS {
            return Err(BoardDraftRejection::AuthorTooLong);
        }
        Ok(Self {
            kind,
            title: title.to_owned(),
            file_path: file_path.to_owned(),
            stored_file: None,
            author: author.to_owned(),
            last_touched_conversation_id: None,
        })
    }

    pub fn with_stored_file(mut self, stored_file: &str) -> Result<Self, BoardDraftRejection> {
        let validated = validate_stored_file_name(stored_file)?;
        self.stored_file = Some(validated.to_owned());
        Ok(self)
    }

    #[must_use]
    pub const fn with_touched_conversation(mut self, conversation_id: ConversationId) -> Self {
        self.last_touched_conversation_id = Some(conversation_id);
        self
    }

    #[must_use]
    pub const fn kind(&self) -> DraftKind {
        self.kind
    }

    #[must_use]
    pub fn title(&self) -> &str {
        &self.title
    }

    #[must_use]
    pub fn file_path(&self) -> &str {
        &self.file_path
    }

    #[must_use]
    pub fn stored_file(&self) -> Option<&str> {
        self.stored_file.as_deref()
    }

    #[must_use]
    pub fn author(&self) -> &str {
        &self.author
    }

    #[must_use]
    pub const fn last_touched_conversation_id(&self) -> Option<ConversationId> {
        self.last_touched_conversation_id
    }
}

pub fn validate_stored_file_name(name: &str) -> Result<&str, BoardDraftRejection> {
    if name.is_empty()
        || name != name.trim()
        || name.len() > MAX_DRAFT_STORED_FILE_CHARS
        || name.contains('\0')
        || name.contains('/')
        || name.contains('\\')
        || name == "."
        || name.contains("..")
        || name.chars().any(char::is_control)
    {
        return Err(BoardDraftRejection::StoredFileInvalid);
    }
    Ok(name)
}

fn validate_file_path(path: &str) -> Result<&str, BoardDraftRejection> {
    if path.is_empty() {
        return Err(BoardDraftRejection::FilePathBlank);
    }
    if path.chars().count() > MAX_DRAFT_FILE_PATH_CHARS {
        return Err(BoardDraftRejection::FilePathTooLong);
    }
    if path.contains('\0') {
        return Err(BoardDraftRejection::FilePathHasNul);
    }
    if path.starts_with(['/', '\\']) {
        return Err(BoardDraftRejection::FilePathAbsolute);
    }
    if path.contains('\\') {
        return Err(BoardDraftRejection::FilePathHasBackslash);
    }
    if path
        .split('/')
        .any(|segment| matches!(segment, "" | "." | ".."))
    {
        return Err(BoardDraftRejection::FilePathHasUnsafeSegment);
    }
    Ok(path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum DraftDecisionAction {
    Approve,
    Reject,
    Dismiss,
}

impl DraftDecisionAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Reject => "reject",
            Self::Dismiss => "dismiss",
        }
    }
}

impl fmt::Display for DraftDecisionAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DraftDecisionActionParseError {
    pub raw: String,
}

impl fmt::Display for DraftDecisionActionParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown draft decision: {}", self.raw)
    }
}

impl Error for DraftDecisionActionParseError {}

impl FromStr for DraftDecisionAction {
    type Err = DraftDecisionActionParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "approve" => Ok(Self::Approve),
            "reject" => Ok(Self::Reject),
            "dismiss" => Ok(Self::Dismiss),
            other => Err(DraftDecisionActionParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DraftDecision {
    Approve,
    Reject { feedback: String },
    Dismiss,
}

impl DraftDecision {
    pub fn new(action: DraftDecisionAction, feedback: &str) -> Result<Self, BoardDraftRejection> {
        let feedback = feedback.trim();
        match action {
            DraftDecisionAction::Reject if feedback.is_empty() => {
                Err(BoardDraftRejection::FeedbackBlank)
            }
            DraftDecisionAction::Reject if feedback.chars().count() > MAX_DRAFT_FEEDBACK_CHARS => {
                Err(BoardDraftRejection::FeedbackTooLong)
            }
            DraftDecisionAction::Reject => Ok(Self::Reject {
                feedback: feedback.to_owned(),
            }),
            DraftDecisionAction::Approve | DraftDecisionAction::Dismiss if !feedback.is_empty() => {
                Err(BoardDraftRejection::FeedbackWithoutRejection)
            }
            DraftDecisionAction::Approve => Ok(Self::Approve),
            DraftDecisionAction::Dismiss => Ok(Self::Dismiss),
        }
    }

    #[must_use]
    pub const fn status(&self) -> DraftStatus {
        match self {
            Self::Approve => DraftStatus::Approved,
            Self::Reject { .. } => DraftStatus::Rejected,
            Self::Dismiss => DraftStatus::Dismissed,
        }
    }

    #[must_use]
    pub fn feedback(&self) -> &str {
        match self {
            Self::Reject { feedback } => feedback,
            Self::Approve | Self::Dismiss => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BoardDraftRejection {
    TitleBlank,
    TitleTooLong,
    FilePathBlank,
    FilePathTooLong,
    FilePathHasNul,
    FilePathAbsolute,
    FilePathHasBackslash,
    FilePathHasUnsafeSegment,
    StoredFileInvalid,
    AuthorTooLong,
    FeedbackBlank,
    FeedbackTooLong,
    FeedbackWithoutRejection,
}

impl fmt::Display for BoardDraftRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TitleBlank => formatter.write_str("Draft title cannot be empty."),
            Self::TitleTooLong => write!(
                formatter,
                "Draft title must be at most {MAX_DRAFT_TITLE_CHARS} characters."
            ),
            Self::FilePathBlank => formatter.write_str("File path cannot be empty."),
            Self::FilePathTooLong => write!(
                formatter,
                "File path must be at most {MAX_DRAFT_FILE_PATH_CHARS} characters."
            ),
            Self::FilePathHasNul => formatter.write_str("File path cannot contain NUL bytes."),
            Self::FilePathAbsolute => formatter.write_str(
                "File path must be relative to the project root, without a leading slash.",
            ),
            Self::FilePathHasBackslash => {
                formatter.write_str("File path must use / as the separator.")
            }
            Self::FilePathHasUnsafeSegment => {
                formatter.write_str("File path cannot contain empty, '.' or '..' segments.")
            }
            Self::StoredFileInvalid => {
                formatter.write_str("Stored draft file name must be a single safe file name.")
            }
            Self::AuthorTooLong => write!(
                formatter,
                "Author must be at most {MAX_DRAFT_AUTHOR_CHARS} characters."
            ),
            Self::FeedbackBlank => formatter.write_str("Rejection feedback is required."),
            Self::FeedbackTooLong => write!(
                formatter,
                "Feedback must be at most {MAX_DRAFT_FEEDBACK_CHARS} characters."
            ),
            Self::FeedbackWithoutRejection => {
                formatter.write_str("Feedback is only allowed when rejecting a draft.")
            }
        }
    }
}

impl Error for BoardDraftRejection {}
