// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{
    CreateScheduleTriggerRequest, DEFAULT_VM_TIMEZONE, MisfirePolicyWire, OverlapPolicyWire,
    PatchField, ScheduleActionWire, ScheduleDto, ScheduleOutcomeDto, ScheduleOutcomeKindWire,
    ScheduleOwnerWire, ScheduleStatusChangeWire, ScheduleStatusWire, ScheduleTriggerWire,
};
use beamshift_core::board::FieldPatch;
use beamshift_core::schedule::{
    MisfirePolicy, OverlapPolicy, Schedule, ScheduleAction, ScheduleOutcome, ScheduleOutcomeKind,
    ScheduleOwner, ScheduleStatus, ScheduleStatusChange, ScheduleTrigger,
};

use super::error::SchedulesApiError;
use crate::manager_catalog::effort_to_wire;

pub(super) fn trigger_request_to_domain(
    trigger: CreateScheduleTriggerRequest,
) -> Result<ScheduleTrigger, SchedulesApiError> {
    match trigger {
        CreateScheduleTriggerRequest::Once { fire_at } => Ok(ScheduleTrigger::Once { fire_at }),
        CreateScheduleTriggerRequest::Interval { every_secs } => {
            Ok(ScheduleTrigger::Interval { every_secs })
        }
        CreateScheduleTriggerRequest::Cron { expr, timezone } => Ok(ScheduleTrigger::Cron {
            expr,
            timezone: timezone.unwrap_or_else(|| DEFAULT_VM_TIMEZONE.to_owned()),
        }),
        CreateScheduleTriggerRequest::Unknown => Err(SchedulesApiError::InvalidTriggerKind),
    }
}

pub(super) const fn misfire_from_wire(
    wire: MisfirePolicyWire,
) -> Result<MisfirePolicy, SchedulesApiError> {
    match wire {
        MisfirePolicyWire::Skip => Ok(MisfirePolicy::Skip),
        MisfirePolicyWire::FireOnce => Ok(MisfirePolicy::FireOnce),
        MisfirePolicyWire::Unknown => Err(SchedulesApiError::InvalidMisfirePolicy),
    }
}

pub(super) const fn overlap_from_wire(
    wire: OverlapPolicyWire,
) -> Result<OverlapPolicy, SchedulesApiError> {
    match wire {
        OverlapPolicyWire::SkipIfBusy => Ok(OverlapPolicy::SkipIfBusy),
        OverlapPolicyWire::Coalesce => Ok(OverlapPolicy::Coalesce),
        OverlapPolicyWire::Queue => Ok(OverlapPolicy::Queue),
        OverlapPolicyWire::Unknown => Err(SchedulesApiError::InvalidOverlapPolicy),
    }
}

pub(super) const fn status_change_from_wire(
    wire: ScheduleStatusChangeWire,
) -> Result<ScheduleStatusChange, SchedulesApiError> {
    match wire {
        ScheduleStatusChangeWire::Pause => Ok(ScheduleStatusChange::Pause),
        ScheduleStatusChangeWire::Resume => Ok(ScheduleStatusChange::Resume),
        ScheduleStatusChangeWire::Unknown => Err(SchedulesApiError::InvalidStatusChange),
    }
}

pub(super) fn map_patch_field<T>(field: PatchField<T>) -> FieldPatch<T> {
    match field {
        PatchField::Unchanged => FieldPatch::Unchanged,
        PatchField::Clear => FieldPatch::Clear,
        PatchField::Set(value) => FieldPatch::Set(value),
    }
}

pub(super) fn schedule_to_dto(schedule: Schedule) -> ScheduleDto {
    ScheduleDto {
        id: schedule.id.as_i64(),
        owner: owner_to_wire(schedule.owner),
        label: schedule.label,
        trigger: trigger_to_wire(schedule.trigger),
        action: action_to_wire(schedule.action),
        misfire_policy: misfire_to_wire(schedule.misfire_policy),
        overlap_policy: overlap_to_wire(schedule.overlap_policy),
        status: status_to_wire(schedule.status),
        next_fire_at: schedule.next_fire_at,
        last_fired_at: schedule.last_fired_at,
        fire_count: schedule.fire_count,
        max_fires: schedule.max_fires,
        consecutive_failures: schedule.consecutive_failures,
        last_outcome: schedule.last_outcome.map(outcome_to_dto),
        created_at: schedule.created_at,
        updated_at: schedule.updated_at,
    }
}

fn owner_to_wire(owner: ScheduleOwner) -> ScheduleOwnerWire {
    match owner {
        ScheduleOwner::Project(project_id) => ScheduleOwnerWire::Project {
            project_id: project_id.into_inner(),
        },
        ScheduleOwner::Conversation {
            project_id,
            conversation_id,
        } => ScheduleOwnerWire::ManagerConversation {
            project_id: project_id.into_inner(),
            conversation_id: conversation_id.as_i64(),
        },
    }
}

fn trigger_to_wire(trigger: ScheduleTrigger) -> ScheduleTriggerWire {
    match trigger {
        ScheduleTrigger::Once { fire_at } => ScheduleTriggerWire::Once { fire_at },
        ScheduleTrigger::Interval { every_secs } => ScheduleTriggerWire::Interval { every_secs },
        ScheduleTrigger::Cron { expr, timezone } => ScheduleTriggerWire::Cron { expr, timezone },
    }
}

fn action_to_wire(action: ScheduleAction) -> ScheduleActionWire {
    match action {
        ScheduleAction::WakeManagerConversation {
            conversation_id,
            prompt,
        } => ScheduleActionWire::WakeManagerConversation {
            conversation_id: conversation_id.as_i64(),
            prompt,
        },
        ScheduleAction::StartManagerConversation {
            project_id,
            prompt,
            harness,
            model,
            reasoning_effort,
        } => ScheduleActionWire::StartManagerConversation {
            project_id: project_id.into_inner(),
            prompt,
            harness,
            model,
            reasoning_effort: reasoning_effort.map(effort_to_wire),
        },
    }
}

const fn misfire_to_wire(policy: MisfirePolicy) -> MisfirePolicyWire {
    match policy {
        MisfirePolicy::Skip => MisfirePolicyWire::Skip,
        MisfirePolicy::FireOnce => MisfirePolicyWire::FireOnce,
    }
}

const fn overlap_to_wire(policy: OverlapPolicy) -> OverlapPolicyWire {
    match policy {
        OverlapPolicy::SkipIfBusy => OverlapPolicyWire::SkipIfBusy,
        OverlapPolicy::Coalesce => OverlapPolicyWire::Coalesce,
        OverlapPolicy::Queue => OverlapPolicyWire::Queue,
    }
}

const fn status_to_wire(status: ScheduleStatus) -> ScheduleStatusWire {
    match status {
        ScheduleStatus::Active => ScheduleStatusWire::Active,
        ScheduleStatus::Paused => ScheduleStatusWire::Paused,
        ScheduleStatus::Completed => ScheduleStatusWire::Completed,
        ScheduleStatus::FailedPaused => ScheduleStatusWire::FailedPaused,
    }
}

fn outcome_to_dto(outcome: ScheduleOutcome) -> ScheduleOutcomeDto {
    ScheduleOutcomeDto {
        kind: match outcome.kind {
            ScheduleOutcomeKind::Succeeded => ScheduleOutcomeKindWire::Succeeded,
            ScheduleOutcomeKind::SkippedStopped => ScheduleOutcomeKindWire::SkippedStopped,
            ScheduleOutcomeKind::SkippedBusy => ScheduleOutcomeKindWire::SkippedBusy,
            ScheduleOutcomeKind::Coalesced => ScheduleOutcomeKindWire::Coalesced,
            ScheduleOutcomeKind::MisfiredSkipped => ScheduleOutcomeKindWire::MisfiredSkipped,
            ScheduleOutcomeKind::Failed => ScheduleOutcomeKindWire::Failed,
        },
        detail: outcome.detail,
    }
}
