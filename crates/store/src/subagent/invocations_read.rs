// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::board::{TaskId, TaskStatus, TaskTrack};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::mcp_auth::McpPermission;
use beamshift_core::model_roles::ModelRole;
use beamshift_core::subagent::SubagentId;
use beamshift_core::subagent_invocation::{
    ParameterOrigin, SubagentCodeReviewInvocation, SubagentInvocation, SubagentInvocationSource,
    SubagentModelSource,
};
use rusqlite::{Connection, OptionalExtension, Row, params};

use crate::ledger::StoredSpelling;
use crate::{StoreError, SubagentStoreError};

const INVOCATION_SELECT_COLUMNS: &str = "source_tool, raw_arguments_json, harness,
    requested_model, resolved_model, model_source, model_role,
    reasoning_effort, reasoning_effort_explicit,
    skill_role, skill_role_explicit, actions_json, explicit_actions_json,
    workspace_subdir, workspace_subdir_explicit,
    read_only, allow_nested_subagents, allow_nested_subagents_explicit,
    scoped_task_id, allowed_permissions_json, allowed_permissions_explicit,
    allowed_tracks_json, allowed_target_statuses_json, allowed_subtask_target_statuses_json,
    code_review_lens_id, code_review_lens_title, code_review_base_ref,
    code_review_task_id, code_review_task_id_explicit, code_review_requested_lenses_json,
    code_review_author_model, code_review_author_model_explicit, code_review_focus,
    code_review_has_author_summary, code_review_has_previous_findings";

pub(super) fn query_subagent_invocation(
    connection: &Connection,
    id: SubagentId,
) -> Result<Option<SubagentInvocation>, StoreError> {
    let sql = format!(
        "SELECT {INVOCATION_SELECT_COLUMNS}
         FROM subagent_invocations
         WHERE subagent_id = ?1;"
    );
    let raw = connection
        .query_row(&sql, params![id.as_i64()], read_raw_invocation_row)
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get subagent invocation",
            source,
        })?;
    raw.map(|row| parse_raw_invocation(id, row)).transpose()
}

struct RawInvocationRow {
    source_tool: String,
    raw_arguments_json: String,
    harness: String,
    requested_model: Option<String>,
    resolved_model: String,
    model_source: String,
    model_role: Option<String>,
    reasoning_effort: String,
    reasoning_effort_explicit: i64,
    skill_role: String,
    skill_role_explicit: i64,
    actions_json: String,
    explicit_actions_json: String,
    workspace_subdir: String,
    workspace_subdir_explicit: i64,
    read_only: i64,
    allow_nested_subagents: i64,
    allow_nested_subagents_explicit: i64,
    scoped_task_id: Option<i64>,
    allowed_permissions_json: Option<String>,
    allowed_permissions_explicit: i64,
    allowed_tracks_json: Option<String>,
    allowed_target_statuses_json: Option<String>,
    allowed_subtask_target_statuses_json: Option<String>,
    code_review_lens_id: Option<String>,
    code_review_lens_title: Option<String>,
    code_review_base_ref: Option<String>,
    code_review_task_id: Option<i64>,
    code_review_task_id_explicit: i64,
    code_review_requested_lenses_json: Option<String>,
    code_review_author_model: Option<String>,
    code_review_author_model_explicit: i64,
    code_review_focus: Option<String>,
    code_review_has_author_summary: i64,
    code_review_has_previous_findings: i64,
}

fn read_raw_invocation_row(row: &Row<'_>) -> rusqlite::Result<RawInvocationRow> {
    Ok(RawInvocationRow {
        source_tool: row.get(0)?,
        raw_arguments_json: row.get(1)?,
        harness: row.get(2)?,
        requested_model: row.get(3)?,
        resolved_model: row.get(4)?,
        model_source: row.get(5)?,
        model_role: row.get(6)?,
        reasoning_effort: row.get(7)?,
        reasoning_effort_explicit: row.get(8)?,
        skill_role: row.get(9)?,
        skill_role_explicit: row.get(10)?,
        actions_json: row.get(11)?,
        explicit_actions_json: row.get(12)?,
        workspace_subdir: row.get(13)?,
        workspace_subdir_explicit: row.get(14)?,
        read_only: row.get(15)?,
        allow_nested_subagents: row.get(16)?,
        allow_nested_subagents_explicit: row.get(17)?,
        scoped_task_id: row.get(18)?,
        allowed_permissions_json: row.get(19)?,
        allowed_permissions_explicit: row.get(20)?,
        allowed_tracks_json: row.get(21)?,
        allowed_target_statuses_json: row.get(22)?,
        allowed_subtask_target_statuses_json: row.get(23)?,
        code_review_lens_id: row.get(24)?,
        code_review_lens_title: row.get(25)?,
        code_review_base_ref: row.get(26)?,
        code_review_task_id: row.get(27)?,
        code_review_task_id_explicit: row.get(28)?,
        code_review_requested_lenses_json: row.get(29)?,
        code_review_author_model: row.get(30)?,
        code_review_author_model_explicit: row.get(31)?,
        code_review_focus: row.get(32)?,
        code_review_has_author_summary: row.get(33)?,
        code_review_has_previous_findings: row.get(34)?,
    })
}

fn parse_flag(id: SubagentId, column: &'static str, raw: i64) -> Result<bool, StoreError> {
    match raw {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(SubagentStoreError::InvalidStoredFlag {
            column,
            id,
            raw: other,
        }
        .into()),
    }
}

fn parse_origin(
    id: SubagentId,
    column: &'static str,
    raw: i64,
) -> Result<ParameterOrigin, StoreError> {
    parse_flag(id, column, raw).map(ParameterOrigin::from_explicit)
}

fn parse_string_vec_json(
    id: SubagentId,
    column: &'static str,
    raw: &str,
) -> Result<Vec<String>, StoreError> {
    serde_json::from_str(raw).map_err(|source| {
        SubagentStoreError::InvalidStoredInvocationJson { id, column, source }.into()
    })
}

fn parse_opt_parsed_set<T, E, F>(
    id: SubagentId,
    column: &'static str,
    raw: Option<&str>,
    parse: fn(&str) -> Result<T, E>,
    map_err: F,
) -> Result<Option<BTreeSet<T>>, StoreError>
where
    T: Ord,
    F: Fn(E) -> SubagentStoreError,
{
    let Some(json) = raw else {
        return Ok(None);
    };
    let strings = parse_string_vec_json(id, column, json)?;
    let out: BTreeSet<T> = strings
        .iter()
        .map(|item| parse(item).map_err(|err| StoreError::from(map_err(err))))
        .collect::<Result<BTreeSet<T>, StoreError>>()?;
    Ok(Some(out))
}

fn parse_model_source(
    id: SubagentId,
    raw_source: &str,
    raw_role: Option<&str>,
) -> Result<SubagentModelSource, StoreError> {
    match (raw_source, raw_role) {
        ("explicit_override", None) => Ok(SubagentModelSource::ExplicitOverride),
        ("inherited_from_parent", None) => Ok(SubagentModelSource::InheritedFromParent),
        ("catalog_default", None) => Ok(SubagentModelSource::CatalogDefault),
        ("role_default", Some(role_str)) => {
            let role = ModelRole::from_str(role_str).map_err(|source| {
                SubagentStoreError::InvalidStoredInvocationModelRole { id, source }
            })?;
            Ok(SubagentModelSource::RoleDefault(role))
        }
        _ => Err(SubagentStoreError::InvalidStoredInvocationModelSource {
            id,
            raw: raw_source.to_owned(),
        }
        .into()),
    }
}

fn parse_raw_code_review(
    id: SubagentId,
    source_tool: SubagentInvocationSource,
    raw: &RawInvocationRow,
) -> Result<Option<SubagentCodeReviewInvocation>, StoreError> {
    match (
        source_tool,
        raw.code_review_lens_id.as_deref(),
        raw.code_review_lens_title.as_deref(),
    ) {
        (SubagentInvocationSource::CodeReview, Some(lens_id), Some(lens_title)) => {
            let requested_lenses = raw
                .code_review_requested_lenses_json
                .as_deref()
                .map(|json| parse_string_vec_json(id, "code_review_requested_lenses_json", json))
                .transpose()?;
            Ok(Some(SubagentCodeReviewInvocation {
                lens_id: lens_id.to_owned(),
                lens_title: lens_title.to_owned(),
                base_ref: raw.code_review_base_ref.clone(),
                task_id: raw.code_review_task_id.map(TaskId::new),
                task_id_origin: parse_origin(
                    id,
                    "code_review_task_id_explicit",
                    raw.code_review_task_id_explicit,
                )?,
                requested_lenses,
                author_model: raw.code_review_author_model.clone(),
                author_model_origin: parse_origin(
                    id,
                    "code_review_author_model_explicit",
                    raw.code_review_author_model_explicit,
                )?,
                focus: raw.code_review_focus.clone(),
                has_author_summary: parse_flag(
                    id,
                    "code_review_has_author_summary",
                    raw.code_review_has_author_summary,
                )?,
                has_previous_findings: parse_flag(
                    id,
                    "code_review_has_previous_findings",
                    raw.code_review_has_previous_findings,
                )?,
            }))
        }
        (SubagentInvocationSource::SubagentSpawn, None, None) => Ok(None),
        _ => Err(SubagentStoreError::InvalidStoredInvocationCodeReview { id }.into()),
    }
}

fn parse_raw_invocation(
    id: SubagentId,
    raw: RawInvocationRow,
) -> Result<SubagentInvocation, StoreError> {
    let source_tool = SubagentInvocationSource::from_str(&raw.source_tool)
        .map_err(|source| SubagentStoreError::InvalidStoredInvocationSource { id, source })?;
    let harness = HarnessId::from_str(&raw.harness)
        .map_err(|source| SubagentStoreError::InvalidStoredHarnessId { id, source })?;
    let model_source = parse_model_source(id, &raw.model_source, raw.model_role.as_deref())?;
    let reasoning_effort = ReasoningEffort::parse_stored(&raw.reasoning_effort)
        .map_err(|source| SubagentStoreError::InvalidStoredReasoningEffort { id, source })?;
    let code_review = parse_raw_code_review(id, source_tool, &raw)?;

    Ok(SubagentInvocation {
        source_tool,
        raw_arguments_json: raw.raw_arguments_json,
        harness,
        requested_model: raw.requested_model,
        resolved_model: raw.resolved_model,
        model_source,
        reasoning_effort,
        reasoning_effort_origin: parse_origin(
            id,
            "reasoning_effort_explicit",
            raw.reasoning_effort_explicit,
        )?,
        skill_role: raw.skill_role,
        skill_role_origin: parse_origin(id, "skill_role_explicit", raw.skill_role_explicit)?,
        actions: parse_string_vec_json(id, "actions_json", &raw.actions_json)?,
        explicit_actions: parse_string_vec_json(
            id,
            "explicit_actions_json",
            &raw.explicit_actions_json,
        )?,
        workspace_subdir: raw.workspace_subdir,
        workspace_subdir_origin: parse_origin(
            id,
            "workspace_subdir_explicit",
            raw.workspace_subdir_explicit,
        )?,
        read_only: parse_flag(id, "read_only", raw.read_only)?,
        allow_nested_subagents: parse_flag(
            id,
            "allow_nested_subagents",
            raw.allow_nested_subagents,
        )?,
        allow_nested_subagents_origin: parse_origin(
            id,
            "allow_nested_subagents_explicit",
            raw.allow_nested_subagents_explicit,
        )?,
        scoped_task_id: raw.scoped_task_id.map(TaskId::new),
        allowed_permissions: parse_opt_parsed_set(
            id,
            "allowed_permissions_json",
            raw.allowed_permissions_json.as_deref(),
            McpPermission::from_str,
            |source| SubagentStoreError::InvalidStoredInvocationPermission { id, source },
        )?,
        allowed_permissions_origin: parse_origin(
            id,
            "allowed_permissions_explicit",
            raw.allowed_permissions_explicit,
        )?,
        allowed_tracks: parse_opt_parsed_set(
            id,
            "allowed_tracks_json",
            raw.allowed_tracks_json.as_deref(),
            TaskTrack::from_str,
            |source| SubagentStoreError::InvalidStoredInvocationTrack { id, source },
        )?,
        allowed_target_statuses: parse_opt_parsed_set(
            id,
            "allowed_target_statuses_json",
            raw.allowed_target_statuses_json.as_deref(),
            TaskStatus::from_str,
            |source| SubagentStoreError::InvalidStoredInvocationStatus { id, source },
        )?,
        allowed_subtask_target_statuses: parse_opt_parsed_set(
            id,
            "allowed_subtask_target_statuses_json",
            raw.allowed_subtask_target_statuses_json.as_deref(),
            TaskStatus::from_str,
            |source| SubagentStoreError::InvalidStoredInvocationStatus { id, source },
        )?,
        code_review,
    })
}
