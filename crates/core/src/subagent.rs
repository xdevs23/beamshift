// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::HarnessId;
use crate::board::{TaskId, TaskStatus, TaskTrack};
use crate::code_review::{
    CodeReviewGroup, CodeReviewGroupValidationError, NewCodeReviewGroup, ReviewGroupId,
    SubagentReviewLink,
};
use crate::ledger::{BlockId, ConversationId, NewBlock, ReasoningEffort, StreamId};
use crate::manager_session::{TurnId, TurnReplayCursor};
use crate::mcp_auth::McpPermission;
use crate::project::ProjectId;
use crate::subagent_invocation::{
    SubagentInvocation, SubagentInvocationSource, SubagentInvocationValidationError,
};

pub const MAX_SUBAGENT_DEPTH: u32 = 2;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SubagentId(i64);

impl SubagentId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for SubagentId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubagentStatus {
    Running,
    Completed,
    Failed,
    Stopped,
}

impl SubagentStatus {
    pub const ALL: &'static [Self] = &[Self::Running, Self::Completed, Self::Failed, Self::Stopped];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::Stopped => "stopped",
        }
    }

    #[must_use]
    pub const fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

impl fmt::Display for SubagentStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentStatusParseError {
    pub raw: String,
}

impl fmt::Display for SubagentStatusParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown subagent status: {}", self.raw)
    }
}

impl Error for SubagentStatusParseError {}

impl FromStr for SubagentStatus {
    type Err = SubagentStatusParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "running" => Ok(Self::Running),
            "completed" => Ok(Self::Completed),
            "failed" => Ok(Self::Failed),
            "stopped" => Ok(Self::Stopped),
            other => Err(SubagentStatusParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentResult {
    pub summary: String,
    pub content: String,
    pub submitted_at: i64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ParentNotification {
    Notify,
    Silent,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentRun {
    pub id: SubagentId,
    pub parent_conversation_id: ConversationId,
    pub parent_subagent_id: Option<SubagentId>,
    pub project_id: ProjectId,
    pub ledger_conversation_id: ConversationId,
    pub role: String,
    pub task_prompt: String,
    pub workspace_subdir: String,
    pub harness: HarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffort,
    pub status: SubagentStatus,
    pub depth: u32,
    pub nudge_count: u32,
    pub result: Option<SubagentResult>,
    pub error_message: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
    pub parent_notification_pending: bool,
    pub review_link: Option<SubagentReviewLink>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSubagentRun {
    pub parent_conversation_id: ConversationId,
    pub parent_subagent_id: Option<SubagentId>,
    pub project_id: ProjectId,
    pub role: String,
    pub task_prompt: String,
    pub workspace_subdir: String,
    pub harness: HarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffort,
    pub depth: u32,
    pub review_link: Option<SubagentReviewLink>,
    pub invocation: Option<SubagentInvocation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedNewSubagentRun {
    pub parent_conversation_id: ConversationId,
    pub parent_subagent_id: Option<SubagentId>,
    pub project_id: ProjectId,
    pub role: String,
    pub task_prompt: String,
    pub workspace_subdir: String,
    pub harness: HarnessId,
    pub model: String,
    pub reasoning_effort: ReasoningEffort,
    pub depth: u32,
    pub review_link: Option<SubagentReviewLink>,
    pub invocation: Option<SubagentInvocation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentValidationError {
    BlankRole,
    BlankTaskPrompt,
    BlankModel,
    InvalidWorkspaceSubdir {
        raw: String,
    },
    DepthOutOfRange {
        depth: u32,
        max_depth: u32,
    },
    ParentSubagentDepthMismatch {
        depth: u32,
        has_parent_subagent: bool,
    },
    BlankResultSummary,
    BlankResultContent,
    BlankErrorMessage,
    InvalidReviewLink(CodeReviewGroupValidationError),
    InvalidInvocation(SubagentInvocationValidationError),
}

impl fmt::Display for SubagentValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlankRole => formatter.write_str("subagent role cannot be blank"),
            Self::BlankTaskPrompt => formatter.write_str("subagent task prompt cannot be blank"),
            Self::BlankModel => formatter.write_str("subagent model cannot be blank"),
            Self::InvalidWorkspaceSubdir { raw } => {
                write!(
                    formatter,
                    "subagent workspace subdir '{raw}' must be a relative path without '..' or separators"
                )
            }
            Self::DepthOutOfRange { depth, max_depth } => {
                write!(
                    formatter,
                    "subagent depth {depth} must be between 1 and {max_depth}"
                )
            }
            Self::ParentSubagentDepthMismatch {
                depth,
                has_parent_subagent,
            } => {
                write!(
                    formatter,
                    "subagent depth {depth} does not match parent_subagent_id presence ({has_parent_subagent})"
                )
            }
            Self::BlankResultSummary => {
                formatter.write_str("subagent result summary cannot be blank")
            }
            Self::BlankResultContent => {
                formatter.write_str("subagent result content cannot be blank")
            }
            Self::BlankErrorMessage => {
                formatter.write_str("subagent error message cannot be blank")
            }
            Self::InvalidReviewLink(err) => err.fmt(formatter),
            Self::InvalidInvocation(err) => err.fmt(formatter),
        }
    }
}

impl Error for SubagentValidationError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidReviewLink(err) => Some(err),
            Self::InvalidInvocation(err) => Some(err),
            Self::BlankRole
            | Self::BlankTaskPrompt
            | Self::BlankModel
            | Self::InvalidWorkspaceSubdir { .. }
            | Self::DepthOutOfRange { .. }
            | Self::ParentSubagentDepthMismatch { .. }
            | Self::BlankResultSummary
            | Self::BlankResultContent
            | Self::BlankErrorMessage => None,
        }
    }
}

impl NewSubagentRun {
    pub fn validate(&self) -> Result<ValidatedNewSubagentRun, SubagentValidationError> {
        let role = self.role.trim();
        if role.is_empty() {
            return Err(SubagentValidationError::BlankRole);
        }
        if self.task_prompt.trim().is_empty() {
            return Err(SubagentValidationError::BlankTaskPrompt);
        }
        let model = validate_model(&self.model)?;
        let workspace_subdir = normalize_workspace_subdir(&self.workspace_subdir)?;
        if self.depth == 0 || self.depth > MAX_SUBAGENT_DEPTH {
            return Err(SubagentValidationError::DepthOutOfRange {
                depth: self.depth,
                max_depth: MAX_SUBAGENT_DEPTH,
            });
        }
        let has_parent_subagent = self.parent_subagent_id.is_some();
        if (self.depth == 1 && has_parent_subagent) || (self.depth > 1 && !has_parent_subagent) {
            return Err(SubagentValidationError::ParentSubagentDepthMismatch {
                depth: self.depth,
                has_parent_subagent,
            });
        }
        let review_link = self
            .review_link
            .as_ref()
            .map(SubagentReviewLink::validate)
            .transpose()
            .map_err(SubagentValidationError::InvalidReviewLink)?;
        let invocation = self
            .invocation
            .as_ref()
            .map(SubagentInvocation::validate)
            .transpose()
            .map_err(SubagentValidationError::InvalidInvocation)?;
        if let Some(inv) = &invocation
            && inv.source_tool == SubagentInvocationSource::CodeReview
            && review_link.is_none()
        {
            return Err(SubagentValidationError::InvalidInvocation(
                SubagentInvocationValidationError::MissingCodeReviewMetadata,
            ));
        }
        Ok(ValidatedNewSubagentRun {
            parent_conversation_id: self.parent_conversation_id,
            parent_subagent_id: self.parent_subagent_id,
            project_id: self.project_id.clone(),
            role: role.to_owned(),
            task_prompt: self.task_prompt.clone(),
            workspace_subdir,
            harness: self.harness.clone(),
            model: model.to_owned(),
            reasoning_effort: self.reasoning_effort,
            depth: self.depth,
            review_link,
            invocation,
        })
    }
}

pub fn normalize_workspace_subdir(raw: &str) -> Result<String, SubagentValidationError> {
    if raw.chars().any(char::is_control) || raw.contains('\\') {
        return Err(SubagentValidationError::InvalidWorkspaceSubdir {
            raw: raw.to_owned(),
        });
    }
    let trimmed = raw.trim();
    if trimmed.starts_with('/') {
        return Err(SubagentValidationError::InvalidWorkspaceSubdir {
            raw: raw.to_owned(),
        });
    }
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    let mut segments = Vec::new();
    for segment in trimmed.split('/') {
        match segment {
            "" | "." => {}
            ".." => {
                return Err(SubagentValidationError::InvalidWorkspaceSubdir {
                    raw: raw.to_owned(),
                });
            }
            other if other.trim().is_empty() => {
                return Err(SubagentValidationError::InvalidWorkspaceSubdir {
                    raw: raw.to_owned(),
                });
            }
            normal => segments.push(normal),
        }
    }
    Ok(segments.join("/"))
}

pub fn validate_model(model: &str) -> Result<&str, SubagentValidationError> {
    let trimmed = model.trim();
    if trimmed.is_empty() {
        return Err(SubagentValidationError::BlankModel);
    }
    Ok(trimmed)
}

pub fn validate_result_submission<'a>(
    summary: &'a str,
    content: &'a str,
) -> Result<(&'a str, &'a str), SubagentValidationError> {
    let trimmed_summary = summary.trim();
    if trimmed_summary.is_empty() {
        return Err(SubagentValidationError::BlankResultSummary);
    }
    if content.trim().is_empty() {
        return Err(SubagentValidationError::BlankResultContent);
    }
    Ok((trimmed_summary, content))
}

pub fn validate_error_message(message: &str) -> Result<&str, SubagentValidationError> {
    let trimmed = message.trim();
    if trimmed.is_empty() {
        return Err(SubagentValidationError::BlankErrorMessage);
    }
    Ok(trimmed)
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubagentAttenuation {
    pub allowed_permissions: Option<BTreeSet<McpPermission>>,
    pub allow_nested_subagents: bool,
    pub allowed_tracks: Option<BTreeSet<TaskTrack>>,
    pub allowed_target_statuses: Option<BTreeSet<TaskStatus>>,
    pub allowed_subtask_target_statuses: Option<BTreeSet<TaskStatus>>,
    pub scoped_task_id: Option<TaskId>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentAttenuationError {
    ParentCannotManageSubagents,
    InvalidDepth {
        depth: u32,
        max_depth: u32,
    },
    DepthLimitExceeded {
        depth: u32,
        max_depth: u32,
    },
    NestedSubagentsExceedDepth {
        child_depth: u32,
        max_depth: u32,
    },
    NestedSubagentsNotAllowed,
    ForbiddenPermission(McpPermission),
    PermissionEscalation(McpPermission),
    TrackEscalation(TaskTrack),
    TargetStatusEscalation(TaskStatus),
    SubtaskTargetStatusEscalation(TaskStatus),
    ScopedTaskEscalation {
        parent_task_id: TaskId,
        requested_task_id: TaskId,
    },
    BlankJti,
    BlankAuthorLabel,
}

impl fmt::Display for SubagentAttenuationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ParentCannotManageSubagents => {
                formatter.write_str("parent principal is not permitted to spawn subagents")
            }
            Self::InvalidDepth { depth, max_depth } => {
                write!(
                    formatter,
                    "subagent depth {depth} must be between 1 and {max_depth}"
                )
            }
            Self::DepthLimitExceeded { depth, max_depth } => {
                write!(
                    formatter,
                    "subagent depth {depth} exceeds maximum allowed depth {max_depth}"
                )
            }
            Self::NestedSubagentsExceedDepth {
                child_depth,
                max_depth,
            } => {
                write!(
                    formatter,
                    "cannot allow nested subagents at depth {child_depth} with maximum depth {max_depth}"
                )
            }
            Self::NestedSubagentsNotAllowed => formatter.write_str(
                "subagents:manage cannot be granted unless nested subagents are explicitly allowed",
            ),
            Self::ForbiddenPermission(permission) => {
                write!(
                    formatter,
                    "permission '{permission}' cannot be delegated to a subagent"
                )
            }
            Self::PermissionEscalation(permission) => {
                write!(
                    formatter,
                    "cannot grant subagent permission '{permission}' not held by parent"
                )
            }
            Self::TrackEscalation(track) => {
                write!(
                    formatter,
                    "cannot grant subagent track '{track}' not allowed for parent"
                )
            }
            Self::TargetStatusEscalation(status) => {
                write!(
                    formatter,
                    "cannot grant subagent target status '{status}' not allowed for parent"
                )
            }
            Self::SubtaskTargetStatusEscalation(status) => {
                write!(
                    formatter,
                    "cannot grant subagent subtask target status '{status}' not allowed for parent"
                )
            }
            Self::ScopedTaskEscalation {
                parent_task_id,
                requested_task_id,
            } => {
                write!(
                    formatter,
                    "cannot scope subagent to task #{requested_task_id} when parent is scoped to task #{parent_task_id}"
                )
            }
            Self::BlankJti => formatter.write_str("subagent token jti cannot be blank"),
            Self::BlankAuthorLabel => formatter.write_str("subagent author label cannot be blank"),
        }
    }
}

impl Error for SubagentAttenuationError {}

pub trait SubagentStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn create_code_review_group(
        &self,
        new_group: &NewCodeReviewGroup,
    ) -> Result<CodeReviewGroup, Self::Error>;

    fn get_code_review_group(
        &self,
        id: ReviewGroupId,
    ) -> Result<Option<CodeReviewGroup>, Self::Error>;

    fn list_code_review_groups_for_conversation(
        &self,
        parent_conversation_id: ConversationId,
    ) -> Result<Vec<CodeReviewGroup>, Self::Error>;

    fn list_subagents_for_review_group(
        &self,
        review_group_id: ReviewGroupId,
    ) -> Result<Vec<SubagentRun>, Self::Error>;

    fn create_subagent(&self, new_run: &NewSubagentRun) -> Result<SubagentRun, Self::Error>;

    fn get_subagent(&self, id: SubagentId) -> Result<Option<SubagentRun>, Self::Error>;

    fn get_subagent_invocation(
        &self,
        id: SubagentId,
    ) -> Result<Option<SubagentInvocation>, Self::Error>;

    fn list_subagents_for_conversation(
        &self,
        parent_conversation_id: ConversationId,
    ) -> Result<Vec<SubagentRun>, Self::Error>;

    fn list_direct_subagents_for_conversation(
        &self,
        parent_conversation_id: ConversationId,
    ) -> Result<Vec<SubagentRun>, Self::Error>;

    fn list_running_subagents(&self) -> Result<Vec<SubagentRun>, Self::Error>;

    fn increment_subagent_nudge(&self, id: SubagentId) -> Result<SubagentRun, Self::Error>;

    fn update_subagent_execution_model(
        &self,
        id: SubagentId,
        harness: &HarnessId,
        model: &str,
        reasoning_effort: ReasoningEffort,
    ) -> Result<SubagentRun, Self::Error>;

    fn complete_subagent(
        &self,
        id: SubagentId,
        summary: &str,
        content: &str,
    ) -> Result<SubagentRun, Self::Error>;

    fn fail_subagent(
        &self,
        id: SubagentId,
        error_message: &str,
        notification: ParentNotification,
    ) -> Result<SubagentRun, Self::Error>;

    fn stop_subagent(
        &self,
        id: SubagentId,
        notification: ParentNotification,
    ) -> Result<SubagentRun, Self::Error>;

    fn list_conversations_with_pending_parent_notifications(
        &self,
    ) -> Result<Vec<ConversationId>, Self::Error>;

    fn mark_parent_notification_pending(&self, id: SubagentId) -> Result<bool, Self::Error>;

    fn deliver_pending_parent_notifications(
        &self,
        parent_conversation_id: ConversationId,
    ) -> Result<Vec<BlockId>, Self::Error>;

    fn discard_pending_parent_notifications(
        &self,
        parent_conversation_id: ConversationId,
        subagent_ids: &[SubagentId],
    ) -> Result<usize, Self::Error>;

    fn get_subagent_turn_cursor(
        &self,
        id: SubagentId,
    ) -> Result<Option<TurnReplayCursor>, Self::Error>;

    fn set_subagent_turn_cursor(
        &self,
        id: SubagentId,
        turn_id: &TurnId,
        event_seq: u64,
        completed: bool,
    ) -> Result<(), Self::Error>;

    fn append_subagent_blocks_with_turn_cursor(
        &self,
        id: SubagentId,
        ledger_conversation_id: ConversationId,
        blocks: &[NewBlock],
        cursor: &TurnReplayCursor,
    ) -> Result<Vec<BlockId>, Self::Error>;

    fn finalize_subagent_streaming_block_with_turn_cursor(
        &self,
        id: SubagentId,
        ledger_conversation_id: ConversationId,
        stream_id: &StreamId,
        block: &NewBlock,
        cursor: &TurnReplayCursor,
    ) -> Result<BlockId, Self::Error>;
}

#[cfg(test)]
mod tests {
    use super::{
        MAX_SUBAGENT_DEPTH, NewSubagentRun, SubagentId, SubagentStatus, SubagentStatusParseError,
        SubagentValidationError, normalize_workspace_subdir, validate_error_message,
        validate_result_submission,
    };
    use crate::HarnessId;
    use crate::ledger::{ConversationId, ReasoningEffort};
    use crate::project::ProjectId;

    fn sample_new_run() -> Result<NewSubagentRun, crate::InvalidHarnessId> {
        Ok(NewSubagentRun {
            parent_conversation_id: ConversationId::new(10),
            parent_subagent_id: None,
            project_id: ProjectId::new("proj-1"),
            role: String::from("researcher"),
            task_prompt: String::from("Inspect the storage layer"),
            workspace_subdir: String::from("research/storage"),
            harness: "claude".parse::<HarnessId>()?,
            model: String::from("claude-opus-4-6"),
            reasoning_effort: ReasoningEffort::High,
            depth: 1,
            review_link: None,
            invocation: None,
        })
    }

    #[test]
    fn subagent_status_round_trips_and_forbids_paused() -> Result<(), SubagentStatusParseError> {
        assert_eq!(SubagentStatus::ALL.len(), 4);
        for &status in SubagentStatus::ALL {
            let parsed: SubagentStatus = status.as_str().parse()?;
            assert_eq!(parsed, status);
            assert_eq!(status.to_string(), status.as_str());
            assert_eq!(status.is_terminal(), status != SubagentStatus::Running);
        }
        assert!("paused".parse::<SubagentStatus>().is_err());
        assert!("".parse::<SubagentStatus>().is_err());
        Ok(())
    }

    #[test]
    fn workspace_subdir_normalizes_relative_paths_and_rejects_escapes()
    -> Result<(), SubagentValidationError> {
        assert_eq!(normalize_workspace_subdir("")?, "");
        assert_eq!(normalize_workspace_subdir("   ")?, "");
        assert_eq!(normalize_workspace_subdir(".")?, "");
        assert_eq!(normalize_workspace_subdir("./")?, "");
        assert_eq!(normalize_workspace_subdir("drafts")?, "drafts");
        assert_eq!(normalize_workspace_subdir("./drafts/v1/")?, "drafts/v1");
        assert_eq!(normalize_workspace_subdir("a//b/./c")?, "a/b/c");

        for invalid in [
            "/etc",
            "/workspace",
            "..",
            "../outside",
            "a/../b",
            "a/..",
            "a\\b",
            "sub\0dir",
            "sub\ndir",
            "sub\rdir",
            "sub\tdir",
            "a/ /b",
        ] {
            assert!(
                matches!(
                    normalize_workspace_subdir(invalid),
                    Err(SubagentValidationError::InvalidWorkspaceSubdir { .. })
                ),
                "expected {invalid:?} to fail validation"
            );
        }
        Ok(())
    }

    #[test]
    fn new_subagent_run_validation_enforces_fields_and_depth_invariants()
    -> Result<(), crate::InvalidHarnessId> {
        let valid = sample_new_run()?;
        let validated = valid.validate();
        assert!(validated.is_ok());

        let mut blank_role = sample_new_run()?;
        blank_role.role = String::from("   ");
        assert_eq!(
            blank_role.validate(),
            Err(SubagentValidationError::BlankRole)
        );

        let mut blank_prompt = sample_new_run()?;
        blank_prompt.task_prompt = String::from("\n\t ");
        assert_eq!(
            blank_prompt.validate(),
            Err(SubagentValidationError::BlankTaskPrompt)
        );

        let mut blank_model = sample_new_run()?;
        blank_model.model = String::new();
        assert_eq!(
            blank_model.validate(),
            Err(SubagentValidationError::BlankModel)
        );

        let mut zero_depth = sample_new_run()?;
        zero_depth.depth = 0;
        assert_eq!(
            zero_depth.validate(),
            Err(SubagentValidationError::DepthOutOfRange {
                depth: 0,
                max_depth: MAX_SUBAGENT_DEPTH,
            })
        );

        let mut too_deep = sample_new_run()?;
        too_deep.depth = MAX_SUBAGENT_DEPTH + 1;
        too_deep.parent_subagent_id = Some(SubagentId::new(1));
        assert_eq!(
            too_deep.validate(),
            Err(SubagentValidationError::DepthOutOfRange {
                depth: MAX_SUBAGENT_DEPTH + 1,
                max_depth: MAX_SUBAGENT_DEPTH,
            })
        );

        let mut depth_one_with_parent = sample_new_run()?;
        depth_one_with_parent.parent_subagent_id = Some(SubagentId::new(9));
        assert_eq!(
            depth_one_with_parent.validate(),
            Err(SubagentValidationError::ParentSubagentDepthMismatch {
                depth: 1,
                has_parent_subagent: true,
            })
        );

        let mut depth_two_without_parent = sample_new_run()?;
        depth_two_without_parent.depth = 2;
        assert_eq!(
            depth_two_without_parent.validate(),
            Err(SubagentValidationError::ParentSubagentDepthMismatch {
                depth: 2,
                has_parent_subagent: false,
            })
        );

        let mut depth_two_valid = sample_new_run()?;
        depth_two_valid.depth = 2;
        depth_two_valid.parent_subagent_id = Some(SubagentId::new(4));
        assert!(depth_two_valid.validate().is_ok());

        Ok(())
    }

    #[test]
    fn result_and_error_message_validators_reject_blank_inputs()
    -> Result<(), SubagentValidationError> {
        let (summary, content) = validate_result_submission("  Done  ", "  full body\n")?;
        assert_eq!(summary, "Done");
        assert_eq!(content, "  full body\n");
        assert_eq!(
            validate_result_submission("  ", "body"),
            Err(SubagentValidationError::BlankResultSummary)
        );
        assert_eq!(
            validate_result_submission("ok", " \n "),
            Err(SubagentValidationError::BlankResultContent)
        );
        assert_eq!(validate_error_message("  crashed  ")?, "crashed");
        assert_eq!(
            validate_error_message("   "),
            Err(SubagentValidationError::BlankErrorMessage)
        );
        Ok(())
    }
}
