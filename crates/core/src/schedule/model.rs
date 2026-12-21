// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

use uuid::Uuid;

use crate::HarnessId;
use crate::board::FieldPatch;
use crate::ledger::{ConversationId, ReasoningEffort};
use crate::project::ProjectId;
use crate::schedule::enums::{
    MisfirePolicy, OverlapPolicy, ScheduleActionKind, ScheduleOutcomeKind, ScheduleOwnerKind,
    ScheduleStatus, ScheduleTriggerKind,
};
use crate::schedule::error::InvalidScheduleRunId;

pub use beamshift_contracts::{DEFAULT_VM_TIMEZONE, MIN_RECURRING_INTERVAL_SECS};

pub const AUTO_PAUSE_FAILURE_THRESHOLD: u32 = 5;
pub const MAX_ACTIVE_SCHEDULES_PER_CONVERSATION: usize = 16;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScheduleId(i64);

impl ScheduleId {
    #[must_use]
    pub const fn new(value: i64) -> Self {
        Self(value)
    }

    #[must_use]
    pub const fn as_i64(self) -> i64 {
        self.0
    }
}

impl fmt::Display for ScheduleId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ScheduleRunId(String);

impl ScheduleRunId {
    pub fn parse(raw: impl Into<String>) -> Result<Self, InvalidScheduleRunId> {
        let value = raw.into();
        if value.trim().is_empty() {
            return Err(InvalidScheduleRunId);
        }
        Ok(Self(value))
    }

    #[must_use]
    pub fn from_uuid(value: Uuid) -> Self {
        Self(value.to_string())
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

impl fmt::Display for ScheduleRunId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl AsRef<str> for ScheduleRunId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScheduleOwner {
    Project(ProjectId),
    Conversation {
        project_id: ProjectId,
        conversation_id: ConversationId,
    },
}

impl ScheduleOwner {
    #[must_use]
    pub const fn kind(&self) -> ScheduleOwnerKind {
        match self {
            Self::Project(_) => ScheduleOwnerKind::Project,
            Self::Conversation { .. } => ScheduleOwnerKind::Conversation,
        }
    }

    #[must_use]
    pub const fn project_id(&self) -> &ProjectId {
        match self {
            Self::Project(project_id) | Self::Conversation { project_id, .. } => project_id,
        }
    }

    #[must_use]
    pub const fn conversation_id(&self) -> Option<ConversationId> {
        match self {
            Self::Project(_) => None,
            Self::Conversation {
                conversation_id, ..
            } => Some(*conversation_id),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScheduleTrigger {
    Once { fire_at: i64 },
    Interval { every_secs: u64 },
    Cron { expr: String, timezone: String },
}

impl ScheduleTrigger {
    #[must_use]
    pub const fn kind(&self) -> ScheduleTriggerKind {
        match self {
            Self::Once { .. } => ScheduleTriggerKind::Once,
            Self::Interval { .. } => ScheduleTriggerKind::Interval,
            Self::Cron { .. } => ScheduleTriggerKind::Cron,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ScheduleAction {
    WakeManagerConversation {
        conversation_id: ConversationId,
        prompt: String,
    },
    StartManagerConversation {
        project_id: ProjectId,
        prompt: String,
        harness: Option<HarnessId>,
        model: Option<String>,
        reasoning_effort: Option<ReasoningEffort>,
    },
}

impl ScheduleAction {
    #[must_use]
    pub const fn kind(&self) -> ScheduleActionKind {
        match self {
            Self::WakeManagerConversation { .. } => ScheduleActionKind::WakeManagerConversation,
            Self::StartManagerConversation { .. } => ScheduleActionKind::StartManagerConversation,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleOutcome {
    pub kind: ScheduleOutcomeKind,
    pub detail: Option<String>,
}

impl ScheduleOutcome {
    #[must_use]
    pub const fn new(kind: ScheduleOutcomeKind, detail: Option<String>) -> Self {
        Self { kind, detail }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    pub id: ScheduleId,
    pub owner: ScheduleOwner,
    pub label: Option<String>,
    pub trigger: ScheduleTrigger,
    pub action: ScheduleAction,
    pub misfire_policy: MisfirePolicy,
    pub overlap_policy: OverlapPolicy,
    pub status: ScheduleStatus,
    pub max_fires: Option<u32>,
    pub fire_count: u32,
    pub consecutive_failures: u32,
    pub next_fire_at: Option<i64>,
    pub last_fired_at: Option<i64>,
    pub last_run_id: Option<ScheduleRunId>,
    pub last_outcome: Option<ScheduleOutcome>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NewSchedule {
    pub owner: ScheduleOwner,
    pub label: Option<String>,
    pub trigger: ScheduleTrigger,
    pub action: ScheduleAction,
    pub misfire_policy: MisfirePolicy,
    pub overlap_policy: OverlapPolicy,
    pub max_fires: Option<u32>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ScheduleStatusChange {
    Pause,
    Resume,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum ScheduleActionPatch {
    #[default]
    Unchanged,
    UpdatePrompt(String),
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SchedulePatch {
    pub label: FieldPatch<String>,
    pub trigger: Option<ScheduleTrigger>,
    pub action: ScheduleActionPatch,
    pub misfire_policy: Option<MisfirePolicy>,
    pub overlap_policy: Option<OverlapPolicy>,
    pub max_fires: FieldPatch<u32>,
    pub status: Option<ScheduleStatusChange>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ScheduleFilter {
    pub project_id: Option<ProjectId>,
    pub conversation_id: Option<ConversationId>,
    pub owner_kind: Option<ScheduleOwnerKind>,
    pub status: Option<ScheduleStatus>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClaimedSchedule {
    pub schedule: Schedule,
    pub run_id: ScheduleRunId,
    pub scheduled_for: i64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ClaimDueResult {
    pub claimed: Vec<ClaimedSchedule>,
    pub skipped_misfires: usize,
    pub skipped_project_ids: Vec<ProjectId>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NextFireResolution {
    pub should_fire: bool,
    pub misfired: bool,
    pub next_fire_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScheduleUpdate {
    pub schedule: Schedule,
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RecordOutcomeResult {
    Applied(Schedule),
    StaleOrDuplicate(Schedule),
    NotFound,
}
