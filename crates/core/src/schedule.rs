// SPDX-License-Identifier: AGPL-3.0-only

mod enums;
mod error;
mod eval;
mod model;
mod store;
#[cfg(test)]
mod tests;

pub use enums::{
    MisfirePolicy, MisfirePolicyParseError, OverlapPolicy, OverlapPolicyParseError,
    ScheduleActionKind, ScheduleActionKindParseError, ScheduleOutcomeKind,
    ScheduleOutcomeKindParseError, ScheduleOwnerKind, ScheduleOwnerKindParseError, ScheduleStatus,
    ScheduleStatusParseError, ScheduleTriggerKind, ScheduleTriggerKindParseError,
};
pub use error::{InvalidScheduleRunId, ScheduleValidationError};
pub use eval::{
    compute_initial_next_fire, compute_next_fire_after, validate_new_schedule,
    validate_schedule_action, validate_trigger,
};
pub use model::{
    AUTO_PAUSE_FAILURE_THRESHOLD, ClaimDueResult, ClaimedSchedule, DEFAULT_VM_TIMEZONE,
    MAX_ACTIVE_SCHEDULES_PER_CONVERSATION, MIN_RECURRING_INTERVAL_SECS, NewSchedule,
    NextFireResolution, RecordOutcomeResult, Schedule, ScheduleAction, ScheduleActionPatch,
    ScheduleFilter, ScheduleId, ScheduleOutcome, ScheduleOwner, SchedulePatch, ScheduleRunId,
    ScheduleStatusChange, ScheduleTrigger, ScheduleUpdate,
};
pub use store::ScheduleStore;
