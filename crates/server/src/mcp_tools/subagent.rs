// SPDX-License-Identifier: AGPL-3.0-only

mod schema;
pub(crate) mod types;

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use beamshift_core::board::{
    TaskId, TaskStatus, TaskStatusParseError, TaskTrack, TaskTrackParseError,
};
use beamshift_core::mcp_auth::{McpPermission, McpPermissionParseError, McpPrincipal, McpSubject};
use beamshift_core::subagent::{
    SubagentAttenuation, SubagentId, SubagentStatus, SubagentStatusParseError,
};
use beamshift_core::subagent_invocation::SubagentInvocationSource;
use beamshift_skills::{SkillAction, SkillActionParseError, SkillRole, SkillRoleParseError};
use serde_json::Value;

use crate::subagent_manager::invocation::{
    SUBAGENT_SPAWN_ALLOWED_KEYS, extract_allowlisted_json_object, has_json_key,
};
use crate::subagent_manager::{
    SpawnSubagentRequest, SubagentInvocationCapture, SubagentRuntimeError,
};

use super::media::{MAX_MCP_TEXT_BYTES, StrPageError, paginate_utf8_str};
use super::types::CallToolResult;
use super::{McpToolContext, ToolCallError, encode_json_result, parse_args, require_permission};
use types::{
    GetSubagentResultArgs, ListModelsArgs, ListModelsOutput, ListSubagentsArgs,
    SendSubagentMessageArgs, SendSubagentMessageOutput, SpawnSubagentArgs, StopSubagentArgs,
    SubagentListOutput, SubagentResultOutput, SubagentSpawnOutput, SubagentSummaryOutput,
    SubmitSubagentResultArgs, SubmitSubagentResultOutput, model_guidance_outputs_for,
};

pub(super) use schema::{
    schema_subagent_get_result, schema_subagent_list, schema_subagent_list_models,
    schema_subagent_send_message, schema_subagent_spawn, schema_subagent_stop,
    schema_subagent_submit_result,
};

#[derive(Debug)]
pub(super) enum SubagentToolError {
    RequiresSubagentSession,
    InvalidSkillRole(SkillRoleParseError),
    InvalidSkillAction(SkillActionParseError),
    InvalidPermission(McpPermissionParseError),
    InvalidTrack(TaskTrackParseError),
    InvalidStatus(TaskStatusParseError),
    InvalidSubagentStatus(SubagentStatusParseError),
    InvalidMaxBytes,
    OffsetOutOfRange {
        offset_bytes: u64,
        size_bytes: u64,
    },
    OffsetNotCharBoundary {
        offset_bytes: u64,
    },
    MaxBytesTooSmall {
        max_bytes: usize,
        offset_bytes: u64,
    },
    ByteCountOverflow,
    ResultNotAvailable {
        id: SubagentId,
        status: SubagentStatus,
        error_message: Option<String>,
    },
    Runtime(SubagentRuntimeError),
}

impl fmt::Display for SubagentToolError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RequiresSubagentSession => formatter.write_str(
                "Permission denied: subagent_submit_result may only be called by a subagent session.",
            ),
            Self::InvalidSkillRole(err) => {
                let allowed = SkillRole::SUBAGENT_ROLES
                    .iter()
                    .map(|role| role.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(formatter, "{err}. skill_role must be one of: {allowed}.")
            }
            Self::InvalidSkillAction(err) => {
                let allowed = SkillAction::ALL
                    .iter()
                    .map(|action| action.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(formatter, "{err}. actions entries must be one of: {allowed}.")
            }
            Self::InvalidPermission(err) => write!(formatter, "Invalid permission: {err}"),
            Self::InvalidTrack(err) => write!(
                formatter,
                "{err}. Track must be one of: manual, orchestrated."
            ),
            Self::InvalidStatus(err) => write!(
                formatter,
                "{err}. Status must be one of: recorded, ready, in_progress, in_review, done."
            ),
            Self::InvalidSubagentStatus(err) => {
                let allowed = SubagentStatus::ALL
                    .iter()
                    .map(|status| status.as_str())
                    .collect::<Vec<_>>()
                    .join(", ");
                write!(formatter, "{err}. Status must be one of: {allowed}.")
            }
            Self::InvalidMaxBytes => write!(
                formatter,
                "Invalid tool arguments: max_bytes must be between 1 and {MAX_MCP_TEXT_BYTES}."
            ),
            Self::OffsetOutOfRange {
                offset_bytes,
                size_bytes,
            } => write!(
                formatter,
                "Invalid tool arguments: offset_bytes ({offset_bytes}) exceeds result size ({size_bytes} bytes)."
            ),
            Self::OffsetNotCharBoundary { offset_bytes } => write!(
                formatter,
                "Invalid tool arguments: offset_bytes ({offset_bytes}) is not on a UTF-8 character boundary; use next_offset_bytes from a prior page."
            ),
            Self::MaxBytesTooSmall {
                max_bytes,
                offset_bytes,
            } => write!(
                formatter,
                "Invalid tool arguments: max_bytes ({max_bytes}) is too small to fit the next UTF-8 character at offset_bytes ({offset_bytes})."
            ),
            Self::ByteCountOverflow => formatter.write_str(
                "Invalid tool arguments: result byte offset exceeds supported range.",
            ),
            Self::ResultNotAvailable {
                id,
                status,
                error_message: Some(message),
            } => write!(
                formatter,
                "Subagent #{id} does not have a submitted result (status: '{status}', error: {message})."
            ),
            Self::ResultNotAvailable {
                id,
                status,
                error_message: None,
            } => write!(
                formatter,
                "Subagent #{id} does not have a submitted result (status: '{status}')."
            ),
            Self::Runtime(err) => err.fmt(formatter),
        }
    }
}

impl Error for SubagentToolError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidSkillRole(err) => Some(err),
            Self::InvalidSkillAction(err) => Some(err),
            Self::InvalidPermission(err) => Some(err),
            Self::InvalidTrack(err) => Some(err),
            Self::InvalidStatus(err) => Some(err),
            Self::InvalidSubagentStatus(err) => Some(err),
            Self::Runtime(err) => Some(err),
            Self::RequiresSubagentSession
            | Self::InvalidMaxBytes
            | Self::OffsetOutOfRange { .. }
            | Self::OffsetNotCharBoundary { .. }
            | Self::MaxBytesTooSmall { .. }
            | Self::ByteCountOverflow
            | Self::ResultNotAvailable { .. } => None,
        }
    }
}

pub(super) async fn handle_subagent_list_models(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let ListModelsArgs {} = parse_args(arguments)?;
    let listing = ctx
        .subagents
        .list_models(principal)
        .await
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::Runtime(err)))?;
    encode_json_result(&ListModelsOutput::from(listing))
}

pub(super) async fn handle_subagent_spawn(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let raw_arguments_json =
        extract_allowlisted_json_object(arguments.as_ref(), SUBAGENT_SPAWN_ALLOWED_KEYS)
            .map_err(ToolCallError::SerializeInvocationArgs)?;
    let workspace_subdir_explicit = has_json_key(arguments.as_ref(), "workspace_subdir");
    let allow_nested_subagents_explicit =
        has_json_key(arguments.as_ref(), "allow_nested_subagents");
    let args: SpawnSubagentArgs = parse_args(arguments)?;
    let skill_role = match args.skill_role.as_deref() {
        Some(raw) => {
            let parsed = SkillRole::from_str(raw.trim())
                .map_err(|err| ToolCallError::Subagent(SubagentToolError::InvalidSkillRole(err)))?;
            if !SkillRole::SUBAGENT_ROLES.contains(&parsed) {
                return Err(ToolCallError::Subagent(
                    SubagentToolError::InvalidSkillRole(SkillRoleParseError {
                        value: raw.trim().to_owned(),
                    }),
                ));
            }
            Some(parsed)
        }
        None => None,
    };
    let actions = parse_opt_set(args.actions, SkillAction::from_str)
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::InvalidSkillAction(err)))?
        .unwrap_or_default();
    let allowed_permissions = parse_opt_set(args.allowed_permissions, McpPermission::from_str)
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::InvalidPermission(err)))?;
    let allowed_tracks = parse_opt_set(args.allowed_tracks, TaskTrack::from_str)
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::InvalidTrack(err)))?;
    let allowed_target_statuses = parse_opt_set(args.allowed_target_statuses, TaskStatus::from_str)
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::InvalidStatus(err)))?;
    let allowed_subtask_target_statuses =
        parse_opt_set(args.allowed_subtask_target_statuses, TaskStatus::from_str)
            .map_err(|err| ToolCallError::Subagent(SubagentToolError::InvalidStatus(err)))?;

    let request = SpawnSubagentRequest {
        role: args.role,
        skill_role,
        actions,
        prompt: args.prompt,
        model: args.model,
        reasoning_effort: args.reasoning_effort,
        workspace_subdir: args.workspace_subdir,
        attenuation: SubagentAttenuation {
            allowed_permissions,
            allow_nested_subagents: args.allow_nested_subagents,
            allowed_tracks,
            allowed_target_statuses,
            allowed_subtask_target_statuses,
            scoped_task_id: args.scoped_task_id.map(TaskId::new),
        },
        read_only: false,
        skip_default_skills: false,
        extra_context_items: Vec::new(),
        review_link: None,
        invocation_capture: Some(SubagentInvocationCapture {
            source_tool: SubagentInvocationSource::SubagentSpawn,
            raw_arguments_json,
            workspace_subdir_explicit,
            allow_nested_subagents_explicit,
            code_review: None,
        }),
    };
    let run = ctx
        .subagents
        .spawn_subagent(principal, request)
        .await
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::Runtime(err)))?;
    let canonical_model = ctx
        .subagents
        .canonical_model_slug(&run.harness, &run.model)
        .await;
    encode_json_result(&SubagentSpawnOutput::from_run(&run, canonical_model))
}

pub(super) async fn handle_subagent_send_message(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let args: SendSubagentMessageArgs = parse_args(arguments)?;
    let run = ctx
        .subagents
        .send_message(principal, SubagentId::new(args.subagent_id), &args.message)
        .await
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::Runtime(err)))?;
    let canonical_model = ctx
        .subagents
        .canonical_model_slug(&run.harness, &run.model)
        .await;
    encode_json_result(&SendSubagentMessageOutput {
        subagent_id: run.id.as_i64(),
        status: run.status.as_str(),
        queued: true,
        model_guidance: model_guidance_outputs_for(&canonical_model),
    })
}

pub(super) async fn handle_subagent_stop(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let args: StopSubagentArgs = parse_args(arguments)?;
    let run = ctx
        .subagents
        .stop_owned_subagent(principal, SubagentId::new(args.subagent_id))
        .await
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::Runtime(err)))?;
    let canonical_model = ctx
        .subagents
        .canonical_model_slug(&run.harness, &run.model)
        .await;
    encode_json_result(&SubagentSummaryOutput::from_run(&run, canonical_model))
}

pub(super) async fn handle_subagent_list(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let args: ListSubagentsArgs = parse_args(arguments)?;
    let status_filter = args
        .status
        .as_deref()
        .map(SubagentStatus::from_str)
        .transpose()
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::InvalidSubagentStatus(err)))?;
    let runs = ctx
        .subagents
        .list_subagents(principal, status_filter)
        .await
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::Runtime(err)))?;
    let aliases = ctx.subagents.load_model_aliases().await;
    let subagents = runs
        .iter()
        .map(|run| {
            let canonical_model =
                ctx.subagents
                    .canonical_model_slug_with_aliases(&aliases, &run.harness, &run.model);
            SubagentSummaryOutput::from_run(run, canonical_model)
        })
        .collect();
    encode_json_result(&SubagentListOutput { subagents })
}

pub(super) async fn handle_subagent_get_result(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    let args: GetSubagentResultArgs = parse_args(arguments)?;
    let max_bytes = args.max_bytes.unwrap_or(MAX_MCP_TEXT_BYTES);
    if max_bytes == 0 || max_bytes > MAX_MCP_TEXT_BYTES {
        return Err(ToolCallError::Subagent(SubagentToolError::InvalidMaxBytes));
    }
    let run = ctx
        .subagents
        .get_owned_subagent(principal, SubagentId::new(args.subagent_id))
        .await
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::Runtime(err)))?;
    let Some(result) = run.result.as_ref() else {
        return Err(ToolCallError::Subagent(
            SubagentToolError::ResultNotAvailable {
                id: run.id,
                status: run.status,
                error_message: run.error_message,
            },
        ));
    };
    let page = paginate_utf8_str(&result.content, args.offset_bytes, max_bytes).map_err(|err| {
        ToolCallError::Subagent(match err {
            StrPageError::OffsetOutOfRange {
                offset_bytes,
                size_bytes,
            } => SubagentToolError::OffsetOutOfRange {
                offset_bytes,
                size_bytes,
            },
            StrPageError::OffsetNotCharBoundary { offset_bytes } => {
                SubagentToolError::OffsetNotCharBoundary { offset_bytes }
            }
            StrPageError::MaxBytesTooSmall {
                max_bytes,
                offset_bytes,
            } => SubagentToolError::MaxBytesTooSmall {
                max_bytes,
                offset_bytes,
            },
            StrPageError::ByteCountOverflow => SubagentToolError::ByteCountOverflow,
        })
    })?;
    let canonical_model = ctx
        .subagents
        .canonical_model_slug(&run.harness, &run.model)
        .await;
    let model_guidance = if page.offset_bytes == 0 {
        model_guidance_outputs_for(&canonical_model)
    } else {
        Vec::new()
    };
    encode_json_result(&SubagentResultOutput {
        subagent_id: run.id.as_i64(),
        role: &run.role,
        model: canonical_model.as_str(),
        status: run.status.as_str(),
        summary: &result.summary,
        submitted_at: result.submitted_at,
        size_bytes: page.size_bytes,
        offset_bytes: page.offset_bytes,
        truncated: page.truncated,
        next_offset_bytes: page.next_offset_bytes,
        content: page.content,
        model_guidance,
    })
}

pub(super) async fn handle_subagent_submit_result(
    ctx: &McpToolContext<'_>,
    principal: &McpPrincipal,
    arguments: Option<Value>,
) -> Result<CallToolResult, ToolCallError> {
    require_permission(principal, McpPermission::SubagentSubmitResult)?;
    let McpSubject::Subagent(subagent_id) = principal.sub else {
        return Err(ToolCallError::Subagent(
            SubagentToolError::RequiresSubagentSession,
        ));
    };
    let args: SubmitSubagentResultArgs = parse_args(arguments)?;
    let completed = ctx
        .subagents
        .submit_result(
            subagent_id,
            &principal.project_id,
            &args.summary,
            &args.content,
        )
        .await
        .map_err(|err| ToolCallError::Subagent(SubagentToolError::Runtime(err)))?;
    let submitted_at = completed
        .result
        .as_ref()
        .map_or(completed.updated_at, |result| result.submitted_at);
    encode_json_result(&SubmitSubagentResultOutput {
        subagent_id: completed.id.as_i64(),
        status: completed.status.as_str(),
        submitted_at,
    })
}

fn parse_opt_set<T: Ord, E>(
    values: Option<Vec<String>>,
    parse: impl Fn(&str) -> Result<T, E>,
) -> Result<Option<BTreeSet<T>>, E> {
    let Some(items) = values else {
        return Ok(None);
    };
    let mut out = BTreeSet::new();
    for raw in items {
        let parsed = parse(raw.trim())?;
        if !out.insert(parsed) {
            tracing::debug!(raw = %raw, "ignored duplicate entry in subagent attenuation set");
        }
    }
    Ok(Some(out))
}
