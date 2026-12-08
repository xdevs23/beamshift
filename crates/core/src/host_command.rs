// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use uuid::Uuid;

pub const MAX_HOST_DENY_REASON_CHARS: usize = 2_000;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct HostCommandId(String);

impl HostCommandId {
    /// # Errors
    /// Returns [`HostCommandIdBlank`] if `raw` is empty after trimming.
    pub fn new(raw: &str) -> Result<Self, HostCommandIdBlank> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(HostCommandIdBlank);
        }
        Ok(Self(trimmed.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<Uuid> for HostCommandId {
    fn from(id: Uuid) -> Self {
        Self(id.to_string())
    }
}

impl fmt::Display for HostCommandId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCommandIdBlank;

impl fmt::Display for HostCommandIdBlank {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("host command id cannot be empty")
    }
}

impl Error for HostCommandIdBlank {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostCommandStatus {
    Pending,
    Approved,
    Denied,
    Answered,
    Cancelled,
    Expired,
}

impl HostCommandStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Pending => "pending",
            Self::Approved => "approved",
            Self::Denied => "denied",
            Self::Answered => "answered",
            Self::Cancelled => "cancelled",
            Self::Expired => "expired",
        }
    }
}

impl fmt::Display for HostCommandStatus {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCommandStatusParseError {
    pub raw: String,
}

impl fmt::Display for HostCommandStatusParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown host command status: {}", self.raw)
    }
}

impl Error for HostCommandStatusParseError {}

impl FromStr for HostCommandStatus {
    type Err = HostCommandStatusParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "pending" => Ok(Self::Pending),
            "approved" => Ok(Self::Approved),
            "denied" => Ok(Self::Denied),
            "answered" => Ok(Self::Answered),
            "cancelled" => Ok(Self::Cancelled),
            "expired" => Ok(Self::Expired),
            other => Err(HostCommandStatusParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostPromptKind {
    Input,
    Notification,
}

impl HostPromptKind {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Input => "input",
            Self::Notification => "notification",
        }
    }
}

impl fmt::Display for HostPromptKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPromptKindParseError {
    pub raw: String,
}

impl fmt::Display for HostPromptKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown host prompt kind: {}", self.raw)
    }
}

impl Error for HostPromptKindParseError {}

impl FromStr for HostPromptKind {
    type Err = HostPromptKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "input" => Ok(Self::Input),
            "notification" => Ok(Self::Notification),
            other => Err(HostPromptKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostCommandRequest {
    pub id: HostCommandId,
    pub vm_id: String,
    pub project: String,
    pub cwd: String,
    pub description: String,
    pub reason: String,
    pub command: String,
    pub detached: bool,
    pub prompt_kind: Option<HostPromptKind>,
    pub prompt_text: String,
    pub status: HostCommandStatus,
    pub deny_reason: String,
    pub created_at: i64,
    pub updated_at: i64,
    pub decided_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostPrompt {
    pub kind: HostPromptKind,
    pub text: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewHostCommandRequest {
    pub id: HostCommandId,
    pub vm_id: String,
    pub project: String,
    pub cwd: String,
    pub description: String,
    pub reason: String,
    pub command: String,
    pub detached: bool,
    pub prompt: Option<HostPrompt>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostCommandSnapshot {
    pub open: Vec<HostCommandRequest>,
    pub recent: Vec<HostCommandRequest>,
}

#[derive(Clone, PartialEq, Eq)]
pub struct SecretAnswer(String);

impl SecretAnswer {
    #[must_use]
    pub const fn new(answer: String) -> Self {
        Self(answer)
    }

    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn is_blank(&self) -> bool {
        self.0.trim().is_empty()
    }
}

impl fmt::Debug for SecretAnswer {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum HostCommandDecisionAction {
    Approve,
    Deny,
    Answer,
    Acknowledge,
}

impl HostCommandDecisionAction {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Approve => "approve",
            Self::Deny => "deny",
            Self::Answer => "answer",
            Self::Acknowledge => "acknowledge",
        }
    }

    const fn fits(self, prompt_kind: Option<HostPromptKind>) -> bool {
        matches!(
            (self, prompt_kind),
            (Self::Deny, _)
                | (Self::Approve, None)
                | (Self::Answer, Some(HostPromptKind::Input))
                | (Self::Acknowledge, Some(HostPromptKind::Notification))
        )
    }
}

impl fmt::Display for HostCommandDecisionAction {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommandDecision {
    Approve,
    Deny { reason: String },
    Answer(SecretAnswer),
    Acknowledge,
}

impl HostCommandDecision {
    /// Validates `action` against the kind of request it decides.
    ///
    /// # Errors
    /// Returns [`HostCommandDecisionRejection`] if the action does not fit the request kind, an
    /// answer is blank or given without the answer action, or a deny reason is too long or given
    /// without the deny action.
    pub fn new(
        action: HostCommandDecisionAction,
        prompt_kind: Option<HostPromptKind>,
        reason: &str,
        answer: SecretAnswer,
    ) -> Result<Self, HostCommandDecisionRejection> {
        if !action.fits(prompt_kind) {
            return Err(HostCommandDecisionRejection::ActionDoesNotFit {
                action,
                prompt_kind,
            });
        }
        let reason = reason.trim();
        if action != HostCommandDecisionAction::Deny && !reason.is_empty() {
            return Err(HostCommandDecisionRejection::ReasonWithoutDeny);
        }
        if action != HostCommandDecisionAction::Answer && !answer.expose().is_empty() {
            return Err(HostCommandDecisionRejection::AnswerWithoutAnswerAction);
        }
        match action {
            HostCommandDecisionAction::Approve => Ok(Self::Approve),
            HostCommandDecisionAction::Acknowledge => Ok(Self::Acknowledge),
            HostCommandDecisionAction::Deny
                if reason.chars().count() > MAX_HOST_DENY_REASON_CHARS =>
            {
                Err(HostCommandDecisionRejection::ReasonTooLong)
            }
            HostCommandDecisionAction::Deny => Ok(Self::Deny {
                reason: reason.to_owned(),
            }),
            HostCommandDecisionAction::Answer if answer.is_blank() => {
                Err(HostCommandDecisionRejection::AnswerBlank)
            }
            HostCommandDecisionAction::Answer => Ok(Self::Answer(answer)),
        }
    }

    #[must_use]
    pub const fn status(&self) -> HostCommandStatus {
        match self {
            Self::Approve => HostCommandStatus::Approved,
            Self::Deny { .. } => HostCommandStatus::Denied,
            Self::Answer(_) | Self::Acknowledge => HostCommandStatus::Answered,
        }
    }

    #[must_use]
    pub fn deny_reason(&self) -> &str {
        match self {
            Self::Deny { reason } => reason,
            Self::Approve | Self::Answer(_) | Self::Acknowledge => "",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HostCommandDecisionRejection {
    ActionDoesNotFit {
        action: HostCommandDecisionAction,
        prompt_kind: Option<HostPromptKind>,
    },
    ReasonWithoutDeny,
    ReasonTooLong,
    AnswerWithoutAnswerAction,
    AnswerBlank,
}

impl fmt::Display for HostCommandDecisionRejection {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ActionDoesNotFit {
                action,
                prompt_kind: None,
            } => write!(formatter, "A host command cannot be decided with {action}."),
            Self::ActionDoesNotFit {
                action,
                prompt_kind: Some(kind),
            } => write!(
                formatter,
                "A {kind} prompt cannot be decided with {action}."
            ),
            Self::ReasonWithoutDeny => formatter.write_str("Only a denial can carry a reason."),
            Self::ReasonTooLong => write!(
                formatter,
                "Deny reason must be at most {MAX_HOST_DENY_REASON_CHARS} characters."
            ),
            Self::AnswerWithoutAnswerAction => {
                formatter.write_str("Only an answer can carry answer text.")
            }
            Self::AnswerBlank => formatter.write_str("Answer cannot be empty."),
        }
    }
}

impl Error for HostCommandDecisionRejection {}

pub trait HostCommandStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    /// # Errors
    /// Returns [`Self::Error`] if querying or inserting fails.
    fn ensure_host_command(
        &self,
        input: &NewHostCommandRequest,
    ) -> Result<HostCommandRequest, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if querying fails.
    fn get_host_command(
        &self,
        id: &HostCommandId,
    ) -> Result<Option<HostCommandRequest>, Self::Error>;

    /// Moves a pending request to `status`; returns `None` if the request is missing or no longer
    /// pending.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if `status` is [`HostCommandStatus::Pending`] or updating fails.
    fn decide_host_command(
        &self,
        id: &HostCommandId,
        status: HostCommandStatus,
        deny_reason: &str,
    ) -> Result<Option<HostCommandRequest>, Self::Error>;

    /// Marks a pending request as cancelled; returns whether it was still pending.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if updating fails.
    fn cancel_pending_host_command(&self, id: &HostCommandId) -> Result<bool, Self::Error>;

    /// # Errors
    /// Returns [`Self::Error`] if querying or updating fails.
    fn expire_pending_host_commands_except(
        &self,
        keep_ids: &[HostCommandId],
    ) -> Result<usize, Self::Error>;

    /// Lists every pending request oldest first and up to `recent_limit` decided requests newest
    /// first.
    ///
    /// # Errors
    /// Returns [`Self::Error`] if querying fails.
    fn list_host_commands(&self, recent_limit: usize) -> Result<HostCommandSnapshot, Self::Error>;
}
