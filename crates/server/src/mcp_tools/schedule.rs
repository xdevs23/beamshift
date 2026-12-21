// SPDX-License-Identifier: AGPL-3.0-only

#[cfg(test)]
mod tests;
mod types;

use std::error::Error;
use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use beamshift_core::access::{AccessStore, McpSubjectKind};
use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_core::ledger::ConversationId;
use beamshift_core::mcp_auth::{McpPermission, McpPrincipal, McpSubject};
use beamshift_core::schedule::{
    MisfirePolicy, MisfirePolicyParseError, NewSchedule, OverlapPolicy, OverlapPolicyParseError,
    ScheduleAction, ScheduleActionPatch, ScheduleFilter, ScheduleId, ScheduleOwner,
    ScheduleOwnerKind, SchedulePatch, ScheduleStatus, ScheduleStatusChange,
    ScheduleStatusParseError, ScheduleStore,
};
use serde_json::Value;

use super::types::CallToolResult;
use super::{
    McpToolContext, ToolCallError, encode_json_result, parse_args, require_permission, run_store,
};
use types::{
    CancelScheduleArgs, CreateScheduleArgs, ListSchedulesArgs, ScheduleCancelOutput,
    ScheduleListOutput, ScheduleOutput, TriggerInput, UpdateScheduleArgs,
};

pub(super) use types::{
    schema_schedule_cancel, schema_schedule_create, schema_schedule_list, schema_schedule_update,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ScheduleStatusChangeParseError {
    pub(super) raw: String,
}

impl fmt::Display for ScheduleStatusChangeParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown schedule status change: {}", self.raw)
    }
}

impl Error for ScheduleStatusChangeParseError {}

#[derive(Debug)]
pub(super) enum ScheduleToolError {
    RequiresManagerSession,
    InvalidStatus(ScheduleStatusParseError),
    InvalidStatusChange(ScheduleStatusChangeParseError),
    InvalidMisfirePolicy(MisfirePolicyParseError),
    InvalidOverlapPolicy(OverlapPolicyParseError),
    NotFound,
}

impl fmt::Display for ScheduleToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequiresManagerSession => formatter.write_str(
                "Permission denied: schedule tools are only available in Project Manager conversation sessions.",
            ),
            Self::InvalidStatus(err) => {
                let allowed = ScheduleStatus::ALL
                    .iter()
                    .map(|status| status.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(formatter, "{err}. Status must be one of: {allowed}.")
            }
            Self::InvalidStatusChange(err) => {
                write!(formatter, "{err}. Status change must be one of: pause, resume.")
            }
            Self::InvalidMisfirePolicy(err) => {
                let allowed = MisfirePolicy::ALL
                    .iter()
                    .map(|policy| policy.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    formatter,
                    "{err}. Misfire policy must be one of: {allowed}."
                )
            }
            Self::InvalidOverlapPolicy(err) => {
                let allowed = OverlapPolicy::ALL
                    .iter()
                    .map(|policy| policy.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(
                    formatter,
                    "{err}. Overlap policy must be one of: {allowed}."
                )
            }
            Self::NotFound => formatter.write_str("Schedule not found."),
        }
    }
}

impl Error for ScheduleToolError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidStatus(err) => Some(err),
            Self::InvalidStatusChange(err) => Some(err),
            Self::InvalidMisfirePolicy(err) => Some(err),
            Self::InvalidOverlapPolicy(err) => Some(err),
            Self::RequiresManagerSession | Self::NotFound => None,
        }
    }
}

pub(super) async fn handle_schedule_create(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let conversation_id = require_manager_schedule_access(principal)?;
    let args: CreateScheduleArgs = parse_args(arguments)?;
    let misfire_policy = match args.misfire_policy.as_deref() {
        Some(raw) => MisfirePolicy::from_str(raw)
            .map_err(|err| ToolCallError::Schedule(ScheduleToolError::InvalidMisfirePolicy(err)))?,
        None => MisfirePolicy::FireOnce,
    };
    let overlap_policy = match args.overlap_policy.as_deref() {
        Some(raw) => OverlapPolicy::from_str(raw)
            .map_err(|err| ToolCallError::Schedule(ScheduleToolError::InvalidOverlapPolicy(err)))?,
        None => OverlapPolicy::Coalesce,
    };
    let input = NewSchedule {
        owner: ScheduleOwner::Conversation {
            project_id: principal.project_id.clone(),
            conversation_id,
        },
        label: args.label,
        trigger: args.trigger.into_domain(),
        action: ScheduleAction::WakeManagerConversation {
            conversation_id,
            prompt: args.prompt,
        },
        misfire_policy,
        overlap_policy,
        max_fires: args.max_fires,
    };
    let store = Arc::clone(ctx.store);
    let role_id = principal.role_id;
    let link_id = principal.link_id;
    let created = run_store(move || {
        let created = store.create_schedule(&input)?;
        if let Some(role_id) = role_id {
            store.set_mcp_subject_binding(
                McpSubjectKind::Schedule,
                &created.id.as_i64().to_string(),
                role_id,
                link_id,
            )?;
        }
        Ok(created)
    })
    .await?;
    notify_schedules_changed(ctx, &principal.project_id);
    encode_json_result(&ScheduleOutput::from(&created))
}

pub(super) async fn handle_schedule_list(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let conversation_id = require_manager_schedule_access(principal)?;
    let args: ListSchedulesArgs = parse_args(arguments)?;
    let status = args
        .status
        .as_deref()
        .map(ScheduleStatus::from_str)
        .transpose()
        .map_err(|err| ToolCallError::Schedule(ScheduleToolError::InvalidStatus(err)))?;
    let filter = ScheduleFilter {
        project_id: Some(principal.project_id.clone()),
        conversation_id: Some(conversation_id),
        owner_kind: Some(ScheduleOwnerKind::Conversation),
        status,
    };
    let store = Arc::clone(ctx.store);
    let schedules = run_store(move || store.list_schedules(&filter)).await?;
    let output = ScheduleListOutput {
        schedules: schedules.iter().map(ScheduleOutput::from).collect(),
    };
    encode_json_result(&output)
}

pub(super) async fn handle_schedule_update(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let conversation_id = require_manager_schedule_access(principal)?;
    let args: UpdateScheduleArgs = parse_args(arguments)?;
    let has_update = args.label.is_changed()
        || args.prompt.is_some()
        || args.trigger.is_some()
        || args.misfire_policy.is_some()
        || args.overlap_policy.is_some()
        || args.max_fires.is_changed()
        || args.status.is_some();
    if !has_update {
        return Err(ToolCallError::NoFieldsToUpdate);
    }

    let misfire_policy = args
        .misfire_policy
        .as_deref()
        .map(MisfirePolicy::from_str)
        .transpose()
        .map_err(|err| ToolCallError::Schedule(ScheduleToolError::InvalidMisfirePolicy(err)))?;
    let overlap_policy = args
        .overlap_policy
        .as_deref()
        .map(OverlapPolicy::from_str)
        .transpose()
        .map_err(|err| ToolCallError::Schedule(ScheduleToolError::InvalidOverlapPolicy(err)))?;
    let status = args
        .status
        .as_deref()
        .map(parse_status_change)
        .transpose()?;
    let action = args.prompt.map_or(
        ScheduleActionPatch::Unchanged,
        ScheduleActionPatch::UpdatePrompt,
    );
    let patch = SchedulePatch {
        label: args.label.into_field_patch(),
        trigger: args.trigger.map(TriggerInput::into_domain),
        action,
        misfire_policy,
        overlap_policy,
        max_fires: args.max_fires.into_field_patch(),
        status,
    };

    let schedule_id = ScheduleId::new(args.schedule_id);
    let expected_owner = ScheduleOwner::Conversation {
        project_id: principal.project_id.clone(),
        conversation_id,
    };
    let store = Arc::clone(ctx.store);
    let role_id = principal.role_id;
    let link_id = principal.link_id;
    let updated = run_store(move || {
        let updated = store.update_owned_schedule(schedule_id, &expected_owner, &patch)?;
        if let Some(ref record) = updated
            && let Some(role_id) = role_id
        {
            store.set_mcp_subject_binding(
                McpSubjectKind::Schedule,
                &record.schedule.id.as_i64().to_string(),
                role_id,
                link_id,
            )?;
        }
        Ok(updated)
    })
    .await?;
    let Some(updated) = updated else {
        return Err(ToolCallError::Schedule(ScheduleToolError::NotFound));
    };
    if updated.changed {
        notify_schedules_changed(ctx, &principal.project_id);
    }
    encode_json_result(&ScheduleOutput::from(&updated.schedule))
}

pub(super) async fn handle_schedule_cancel(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let conversation_id = require_manager_schedule_access(principal)?;
    let args: CancelScheduleArgs = parse_args(arguments)?;
    let schedule_id = ScheduleId::new(args.schedule_id);
    let expected_owner = ScheduleOwner::Conversation {
        project_id: principal.project_id.clone(),
        conversation_id,
    };
    let store = Arc::clone(ctx.store);
    let removed = run_store(move || {
        let removed = store.delete_owned_schedule(schedule_id, &expected_owner)?;
        if let Some(ref record) = removed {
            store.delete_mcp_subject_binding(
                McpSubjectKind::Schedule,
                &record.id.as_i64().to_string(),
            )?;
        }
        Ok(removed)
    })
    .await?;
    let Some(removed) = removed else {
        return Err(ToolCallError::Schedule(ScheduleToolError::NotFound));
    };
    notify_schedules_changed(ctx, &principal.project_id);
    encode_json_result(&ScheduleCancelOutput {
        id: removed.id.as_i64(),
        label: removed.label,
        deleted: true,
    })
}

fn require_manager_schedule_access(
    principal: &McpPrincipal,
) -> Result<ConversationId, ToolCallError> {
    require_permission(principal, McpPermission::SchedulesManageOwn)?;
    match principal.sub {
        McpSubject::ManagerConversation(conversation_id) => Ok(conversation_id),
        McpSubject::Tab(_)
        | McpSubject::Vm(_)
        | McpSubject::Subagent(_)
        | McpSubject::CodingConversation(_) => Err(ToolCallError::Schedule(
            ScheduleToolError::RequiresManagerSession,
        )),
    }
}

fn parse_status_change(raw: &str) -> Result<ScheduleStatusChange, ToolCallError> {
    match raw {
        "pause" => Ok(ScheduleStatusChange::Pause),
        "resume" => Ok(ScheduleStatusChange::Resume),
        other => Err(ToolCallError::Schedule(
            ScheduleToolError::InvalidStatusChange(ScheduleStatusChangeParseError {
                raw: other.to_owned(),
            }),
        )),
    }
}

fn notify_schedules_changed(
    ctx: &McpToolContext<'_>,
    project_id: &beamshift_core::project::ProjectId,
) {
    ctx.bus.push(ChangeSignal::for_project(
        ChangeTopic::Schedules,
        project_id.clone(),
    ));
    ctx.schedule_notify.notify_one();
}
