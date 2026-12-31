// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::subagent::SubagentAttenuation;
use beamshift_core::subagent_invocation::{
    ParameterOrigin, SubagentCodeReviewInvocation, SubagentInvocation, SubagentInvocationSource,
    SubagentModelSource,
};
use beamshift_skills::{SkillAction, SkillRole};
use serde_json::{Map, Value};

use crate::code_review::CodeReviewRequest;

pub(crate) const SUBAGENT_SPAWN_ALLOWED_KEYS: &[&str] = &[
    "role",
    "skill_role",
    "actions",
    "prompt",
    "model",
    "reasoning_effort",
    "workspace_subdir",
    "allowed_permissions",
    "allow_nested_subagents",
    "allowed_tracks",
    "allowed_target_statuses",
    "allowed_subtask_target_statuses",
    "scoped_task_id",
];

pub(crate) const CODE_REVIEW_ALLOWED_KEYS: &[&str] = &[
    "focus",
    "base_ref",
    "task_id",
    "author_summary",
    "author_model",
    "previous_findings",
    "workspace_subdir",
    "lenses",
    "model",
    "reasoning_effort",
];

#[derive(Debug, Clone, Default)]
pub struct SubagentInvocationCapture {
    pub source_tool: Option<SubagentInvocationSource>,
    pub raw_arguments_json: Option<String>,
    pub workspace_subdir_explicit: bool,
    pub allow_nested_subagents_explicit: bool,
    pub code_review: Option<SubagentCodeReviewInvocation>,
}

#[must_use]
pub(crate) fn extract_allowlisted_json_object(
    arguments: Option<&Value>,
    allowed_keys: &[&str],
) -> String {
    let filtered: Map<String, Value> = arguments
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|obj| obj.iter())
        .filter(|(key, _)| allowed_keys.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    serde_json::to_string(&Value::Object(filtered)).unwrap_or_else(|_| String::from("{}"))
}

#[must_use]
pub(crate) fn has_json_key(arguments: Option<&Value>, key: &str) -> bool {
    arguments
        .and_then(Value::as_object)
        .is_some_and(|obj| obj.contains_key(key))
}

fn push_map_entry(map: &mut Map<String, Value>, key: &str, value: Value) {
    map.extend([(key.to_owned(), value)]);
}

#[must_use]
pub(crate) fn synthesize_code_review_raw_json(request: &CodeReviewRequest) -> String {
    let mut map = Map::new();
    if let Some(focus) = request
        .focus
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        push_map_entry(&mut map, "focus", Value::String(focus.to_owned()));
    }
    if let Some(base_ref) = request
        .base_ref
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        push_map_entry(&mut map, "base_ref", Value::String(base_ref.to_owned()));
    }
    if let Some(task_id) = request.task_id {
        push_map_entry(&mut map, "task_id", Value::from(task_id));
    }
    if let Some(summary) = request
        .author_summary
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        push_map_entry(
            &mut map,
            "author_summary",
            Value::String(summary.to_owned()),
        );
    }
    if let Some(author_model) = request
        .author_model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        push_map_entry(
            &mut map,
            "author_model",
            Value::String(author_model.to_owned()),
        );
    }
    if let Some(previous) = request
        .previous_findings
        .as_deref()
        .filter(|value| !value.trim().is_empty())
    {
        push_map_entry(
            &mut map,
            "previous_findings",
            Value::String(previous.to_owned()),
        );
    }
    if request.workspace_subdir_explicit || !request.workspace_subdir.trim().is_empty() {
        push_map_entry(
            &mut map,
            "workspace_subdir",
            Value::String(request.workspace_subdir.clone()),
        );
    }
    if let Some(lenses) = &request.lenses {
        let items: Vec<Value> = lenses.iter().cloned().map(Value::String).collect();
        push_map_entry(&mut map, "lenses", Value::Array(items));
    }
    if let Some(model) = request
        .model
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        push_map_entry(&mut map, "model", Value::String(model.to_owned()));
    }
    if let Some(effort) = request.reasoning_effort {
        push_map_entry(
            &mut map,
            "reasoning_effort",
            Value::String(effort.as_str().to_owned()),
        );
    }
    serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| String::from("{}"))
}

pub(super) struct InvocationBuildInput<'a> {
    pub(super) role: &'a str,
    pub(super) prompt: &'a str,
    pub(super) explicit_skill_role: Option<SkillRole>,
    pub(super) resolved_skill_role: SkillRole,
    pub(super) explicit_actions: &'a BTreeSet<SkillAction>,
    pub(super) resolved_actions: &'a BTreeSet<SkillAction>,
    pub(super) requested_model: Option<&'a str>,
    pub(super) requested_reasoning_effort: Option<ReasoningEffortLevel>,
    pub(super) harness: &'a HarnessId,
    pub(super) resolved_model: &'a str,
    pub(super) model_source: SubagentModelSource,
    pub(super) resolved_reasoning_effort: ReasoningEffort,
    pub(super) normalized_subdir: &'a str,
    pub(super) effective_read_only: bool,
    pub(super) explicit_allowed_permissions: bool,
    pub(super) effective_attenuation: &'a SubagentAttenuation,
    pub(super) capture: SubagentInvocationCapture,
}

fn synthesize_spawn_raw_json(input: &InvocationBuildInput<'_>) -> String {
    let mut map = Map::new();
    push_map_entry(&mut map, "role", Value::String(input.role.to_owned()));
    if let Some(skill_role) = input.explicit_skill_role {
        push_map_entry(
            &mut map,
            "skill_role",
            Value::String(skill_role.as_str().to_owned()),
        );
    }
    if !input.explicit_actions.is_empty() {
        let items: Vec<Value> = input
            .explicit_actions
            .iter()
            .map(|action| Value::String(action.as_str().to_owned()))
            .collect();
        push_map_entry(&mut map, "actions", Value::Array(items));
    }
    push_map_entry(&mut map, "prompt", Value::String(input.prompt.to_owned()));
    if let Some(model) = input
        .requested_model
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        push_map_entry(&mut map, "model", Value::String(model.to_owned()));
    }
    if let Some(effort) = input.requested_reasoning_effort {
        push_map_entry(
            &mut map,
            "reasoning_effort",
            Value::String(effort.as_str().to_owned()),
        );
    }
    if input.capture.workspace_subdir_explicit || !input.normalized_subdir.is_empty() {
        push_map_entry(
            &mut map,
            "workspace_subdir",
            Value::String(input.normalized_subdir.to_owned()),
        );
    }
    if input.explicit_allowed_permissions
        && let Some(perms) = &input.effective_attenuation.allowed_permissions
    {
        let items: Vec<Value> = perms
            .iter()
            .map(|perm| Value::String(perm.as_str().to_owned()))
            .collect();
        push_map_entry(&mut map, "allowed_permissions", Value::Array(items));
    }
    if input.capture.allow_nested_subagents_explicit
        || input.effective_attenuation.allow_nested_subagents
    {
        push_map_entry(
            &mut map,
            "allow_nested_subagents",
            Value::Bool(input.effective_attenuation.allow_nested_subagents),
        );
    }
    if let Some(tracks) = &input.effective_attenuation.allowed_tracks {
        let items: Vec<Value> = tracks
            .iter()
            .map(|track| Value::String(track.as_str().to_owned()))
            .collect();
        push_map_entry(&mut map, "allowed_tracks", Value::Array(items));
    }
    if let Some(statuses) = &input.effective_attenuation.allowed_target_statuses {
        let items: Vec<Value> = statuses
            .iter()
            .map(|status| Value::String(status.as_str().to_owned()))
            .collect();
        push_map_entry(&mut map, "allowed_target_statuses", Value::Array(items));
    }
    if let Some(statuses) = &input.effective_attenuation.allowed_subtask_target_statuses {
        let items: Vec<Value> = statuses
            .iter()
            .map(|status| Value::String(status.as_str().to_owned()))
            .collect();
        push_map_entry(
            &mut map,
            "allowed_subtask_target_statuses",
            Value::Array(items),
        );
    }
    if let Some(task_id) = input.effective_attenuation.scoped_task_id {
        push_map_entry(&mut map, "scoped_task_id", Value::from(task_id.as_i64()));
    }
    serde_json::to_string(&Value::Object(map)).unwrap_or_else(|_| String::from("{}"))
}

pub(super) fn build_subagent_invocation(input: InvocationBuildInput<'_>) -> SubagentInvocation {
    let source_tool = input
        .capture
        .source_tool
        .unwrap_or(SubagentInvocationSource::SubagentSpawn);
    let raw_arguments_json = input
        .capture
        .raw_arguments_json
        .clone()
        .unwrap_or_else(|| synthesize_spawn_raw_json(&input));
    let workspace_subdir_explicit =
        input.capture.workspace_subdir_explicit || !input.normalized_subdir.is_empty();
    let skill_role_explicit = source_tool == SubagentInvocationSource::SubagentSpawn
        && input.explicit_skill_role.is_some();
    let explicit_actions: Vec<String> = if source_tool == SubagentInvocationSource::SubagentSpawn {
        input
            .explicit_actions
            .iter()
            .map(|action| action.as_str().to_owned())
            .collect()
    } else {
        Vec::new()
    };
    let actions: Vec<String> = input
        .resolved_actions
        .iter()
        .map(|action| action.as_str().to_owned())
        .collect();
    SubagentInvocation {
        source_tool,
        raw_arguments_json,
        harness: input.harness.clone(),
        requested_model: input
            .requested_model
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        resolved_model: input.resolved_model.to_owned(),
        model_source: input.model_source,
        reasoning_effort: input.resolved_reasoning_effort,
        reasoning_effort_origin: ParameterOrigin::from_explicit(
            input.requested_reasoning_effort.is_some(),
        ),
        skill_role: input.resolved_skill_role.as_str().to_owned(),
        skill_role_origin: ParameterOrigin::from_explicit(skill_role_explicit),
        actions,
        explicit_actions,
        workspace_subdir: input.normalized_subdir.to_owned(),
        workspace_subdir_origin: ParameterOrigin::from_explicit(workspace_subdir_explicit),
        read_only: input.effective_read_only,
        allow_nested_subagents: input.effective_attenuation.allow_nested_subagents,
        allow_nested_subagents_origin: ParameterOrigin::from_explicit(
            input.capture.allow_nested_subagents_explicit,
        ),
        scoped_task_id: input.effective_attenuation.scoped_task_id,
        allowed_permissions: input.effective_attenuation.allowed_permissions.clone(),
        allowed_permissions_origin: ParameterOrigin::from_explicit(
            input.explicit_allowed_permissions,
        ),
        allowed_tracks: input.effective_attenuation.allowed_tracks.clone(),
        allowed_target_statuses: input.effective_attenuation.allowed_target_statuses.clone(),
        allowed_subtask_target_statuses: input
            .effective_attenuation
            .allowed_subtask_target_statuses
            .clone(),
        code_review: input.capture.code_review,
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Value, json};

    use super::{
        CODE_REVIEW_ALLOWED_KEYS, SUBAGENT_SPAWN_ALLOWED_KEYS, extract_allowlisted_json_object,
        has_json_key,
    };

    #[test]
    fn allowlist_extraction_strips_unknown_and_secret_keys() -> Result<(), serde_json::Error> {
        let raw_spawn = json!({
            "role": "designer",
            "skill_role": "designer",
            "prompt": "Polish draft",
            "allow_nested_subagents": false,
            "authorization": "Bearer top-secret",
            "token": "secret-token",
            "api_key": "sk-live"
        });
        let extracted =
            extract_allowlisted_json_object(Some(&raw_spawn), SUBAGENT_SPAWN_ALLOWED_KEYS);
        let parsed: Value = serde_json::from_str(&extracted)?;
        assert_eq!(parsed["role"], "designer");
        assert_eq!(parsed["skill_role"], "designer");
        assert_eq!(parsed["allow_nested_subagents"], false);
        assert!(parsed.get("authorization").is_none());
        assert!(parsed.get("token").is_none());
        assert!(parsed.get("api_key").is_none());
        assert!(has_json_key(Some(&raw_spawn), "allow_nested_subagents"));
        assert!(!has_json_key(Some(&raw_spawn), "workspace_subdir"));

        let raw_review = json!({
            "base_ref": "main",
            "task_id": 373,
            "focus": "Check invocation persistence",
            "secret_header": "never-store"
        });
        let extracted_review =
            extract_allowlisted_json_object(Some(&raw_review), CODE_REVIEW_ALLOWED_KEYS);
        let parsed_review: Value = serde_json::from_str(&extracted_review)?;
        assert_eq!(parsed_review["base_ref"], "main");
        assert_eq!(parsed_review["task_id"], 373);
        assert!(parsed_review.get("secret_header").is_none());
        Ok(())
    }
}
