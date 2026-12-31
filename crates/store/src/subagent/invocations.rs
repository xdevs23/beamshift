// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_core::board::TaskId;
use beamshift_core::model_roles::ModelRole;
use beamshift_core::subagent::SubagentId;
use beamshift_core::subagent_invocation::{SubagentInvocation, SubagentInvocationValidationError};
use rusqlite::{Transaction, params};

use crate::ledger::StoredSpelling;
use crate::{StoreError, SubagentStoreError};

use super::verify_single_row;

const INSERT_INVOCATION_SQL: &str = "INSERT INTO subagent_invocations (
        subagent_id, source_tool, raw_arguments_json, harness,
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
        code_review_has_author_summary, code_review_has_previous_findings
    ) VALUES (
        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
        ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20,
        ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30,
        ?31, ?32, ?33, ?34, ?35, ?36
    );";

fn validate_raw_json_object(raw: &str) -> Result<(), StoreError> {
    let parsed: serde_json::Value = serde_json::from_str(raw)
        .map_err(|source| SubagentStoreError::InvalidInvocationRawJson { source })?;
    if !parsed.is_object() {
        return Err(SubagentStoreError::Validation(
            beamshift_core::subagent::SubagentValidationError::InvalidInvocation(
                SubagentInvocationValidationError::InvalidRawArgumentsJson,
            ),
        )
        .into());
    }
    Ok(())
}

fn serialize_json_column<T: serde::Serialize>(
    id: SubagentId,
    column: &'static str,
    value: &T,
) -> Result<String, StoreError> {
    serde_json::to_string(value).map_err(|source| {
        SubagentStoreError::InvalidStoredInvocationJson { id, column, source }.into()
    })
}

fn serialize_opt_str_set<T, F>(
    id: SubagentId,
    column: &'static str,
    values: Option<&BTreeSet<T>>,
    to_str: F,
) -> Result<Option<String>, StoreError>
where
    F: Fn(&T) -> &'static str,
{
    let Some(set) = values else {
        return Ok(None);
    };
    let items: Vec<&'static str> = set.iter().map(to_str).collect();
    serialize_json_column(id, column, &items).map(Some)
}

struct SerializedInvocationJson {
    actions: String,
    explicit_actions: String,
    allowed_permissions: Option<String>,
    allowed_tracks: Option<String>,
    allowed_target_statuses: Option<String>,
    allowed_subtask_target_statuses: Option<String>,
    cr_requested_lenses: Option<String>,
}

impl SerializedInvocationJson {
    fn encode(id: SubagentId, inv: &SubagentInvocation) -> Result<Self, StoreError> {
        Ok(Self {
            actions: serialize_json_column(id, "actions_json", &inv.actions)?,
            explicit_actions: serialize_json_column(
                id,
                "explicit_actions_json",
                &inv.explicit_actions,
            )?,
            allowed_permissions: serialize_opt_str_set(
                id,
                "allowed_permissions_json",
                inv.allowed_permissions.as_ref(),
                |perm| perm.as_str(),
            )?,
            allowed_tracks: serialize_opt_str_set(
                id,
                "allowed_tracks_json",
                inv.allowed_tracks.as_ref(),
                |track| track.as_str(),
            )?,
            allowed_target_statuses: serialize_opt_str_set(
                id,
                "allowed_target_statuses_json",
                inv.allowed_target_statuses.as_ref(),
                |status| status.as_str(),
            )?,
            allowed_subtask_target_statuses: serialize_opt_str_set(
                id,
                "allowed_subtask_target_statuses_json",
                inv.allowed_subtask_target_statuses.as_ref(),
                |status| status.as_str(),
            )?,
            cr_requested_lenses: inv
                .code_review
                .as_ref()
                .and_then(|meta| meta.requested_lenses.as_ref())
                .map(|lenses| {
                    serialize_json_column(id, "code_review_requested_lenses_json", lenses)
                })
                .transpose()?,
        })
    }
}

pub(super) fn insert_subagent_invocation(
    tx: &Transaction<'_>,
    subagent_id: SubagentId,
    invocation: &SubagentInvocation,
) -> Result<(), StoreError> {
    validate_raw_json_object(&invocation.raw_arguments_json)?;
    let encoded = SerializedInvocationJson::encode(subagent_id, invocation)?;
    let cr = invocation.code_review.as_ref();

    let inserted = tx
        .execute(
            INSERT_INVOCATION_SQL,
            params![
                subagent_id.as_i64(),
                invocation.source_tool.as_str(),
                invocation.raw_arguments_json.as_str(),
                invocation.harness.as_str(),
                invocation.requested_model.as_deref(),
                invocation.resolved_model.as_str(),
                invocation.model_source.kind_str(),
                invocation.model_source.role().map(ModelRole::as_str),
                invocation.reasoning_effort.spelling(),
                i64::from(invocation.reasoning_effort_origin.is_explicit()),
                invocation.skill_role.as_str(),
                i64::from(invocation.skill_role_origin.is_explicit()),
                encoded.actions,
                encoded.explicit_actions,
                invocation.workspace_subdir.as_str(),
                i64::from(invocation.workspace_subdir_origin.is_explicit()),
                i64::from(invocation.read_only),
                i64::from(invocation.allow_nested_subagents),
                i64::from(invocation.allow_nested_subagents_origin.is_explicit()),
                invocation.scoped_task_id.map(TaskId::as_i64),
                encoded.allowed_permissions,
                i64::from(invocation.allowed_permissions_origin.is_explicit()),
                encoded.allowed_tracks,
                encoded.allowed_target_statuses,
                encoded.allowed_subtask_target_statuses,
                cr.map(|meta| meta.lens_id.as_str()),
                cr.map(|meta| meta.lens_title.as_str()),
                cr.and_then(|meta| meta.base_ref.as_deref()),
                cr.and_then(|meta| meta.task_id.map(TaskId::as_i64)),
                i64::from(cr.is_some_and(|meta| meta.task_id_origin.is_explicit())),
                encoded.cr_requested_lenses,
                cr.and_then(|meta| meta.author_model.as_deref()),
                i64::from(cr.is_some_and(|meta| meta.author_model_origin.is_explicit())),
                cr.and_then(|meta| meta.focus.as_deref()),
                i64::from(cr.is_some_and(|meta| meta.has_author_summary)),
                i64::from(cr.is_some_and(|meta| meta.has_previous_findings)),
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "insert subagent invocation",
            source,
        })?;
    verify_single_row("insert subagent invocation", inserted)
}
