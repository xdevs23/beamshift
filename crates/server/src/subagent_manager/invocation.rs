// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_contracts::HarnessId;
use beamshift_core::board::TaskId;
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::subagent::SubagentAttenuation;
use beamshift_core::subagent_invocation::{
    ParameterOrigin, ParameterProvenance, SubagentCodeReviewInvocation, SubagentEffortSource,
    SubagentInvocation, SubagentInvocationSource, SubagentModelSource,
};
use beamshift_skills::{SkillAction, SkillRole};
use serde_json::{Map, Value};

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

#[derive(Debug, Clone)]
pub struct SubagentInvocationCapture {
    pub source_tool: SubagentInvocationSource,
    pub raw_arguments_json: String,
    pub workspace_subdir_explicit: bool,
    pub allow_nested_subagents_explicit: bool,
    pub code_review: Option<SubagentCodeReviewInvocation>,
}

pub(crate) fn extract_allowlisted_json_object(
    arguments: Option<&Value>,
    allowed_keys: &[&str],
) -> Result<String, serde_json::Error> {
    let filtered: Map<String, Value> = arguments
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(|obj| obj.iter())
        .filter(|(key, _)| allowed_keys.contains(&key.as_str()))
        .map(|(key, value)| (key.clone(), value.clone()))
        .collect();
    serde_json::to_string(&Value::Object(filtered))
}

#[must_use]
pub(crate) fn has_json_key(arguments: Option<&Value>, key: &str) -> bool {
    arguments
        .and_then(Value::as_object)
        .is_some_and(|obj| obj.contains_key(key))
}

pub(super) struct InvocationBuildInput<'a> {
    pub(super) explicit_skill_role: Option<SkillRole>,
    pub(super) resolved_skill_role: SkillRole,
    pub(super) explicit_actions: &'a BTreeSet<SkillAction>,
    pub(super) resolved_actions: &'a BTreeSet<SkillAction>,
    pub(super) requested_model: Option<&'a str>,
    pub(super) harness: &'a HarnessId,
    pub(super) resolved_model: &'a str,
    pub(super) model_source: SubagentModelSource,
    pub(super) resolved_reasoning_effort: ReasoningEffort,
    pub(super) reasoning_effort_source: SubagentEffortSource,
    pub(super) requested_reasoning_effort: Option<ReasoningEffort>,
    pub(super) normalized_subdir: &'a str,
    pub(super) effective_read_only: bool,
    pub(super) allow_nested_subagents_provenance: ParameterProvenance,
    pub(super) effective_scoped_task_id: Option<TaskId>,
    pub(super) scoped_task_id_origin: ParameterOrigin,
    pub(super) allowed_permissions_provenance: ParameterProvenance,
    pub(super) effective_attenuation: &'a SubagentAttenuation,
    pub(super) capture: SubagentInvocationCapture,
}

pub(super) fn build_subagent_invocation(input: InvocationBuildInput<'_>) -> SubagentInvocation {
    let source_tool = input.capture.source_tool;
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
        raw_arguments_json: input.capture.raw_arguments_json,
        harness: input.harness.clone(),
        requested_model: input
            .requested_model
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned),
        resolved_model: input.resolved_model.to_owned(),
        initial_resolved_model: None,
        model_source: input.model_source,
        reasoning_effort: input.resolved_reasoning_effort,
        reasoning_effort_source: input.reasoning_effort_source,
        requested_reasoning_effort: input.requested_reasoning_effort,
        skill_role: input.resolved_skill_role.as_str().to_owned(),
        skill_role_origin: ParameterOrigin::from_explicit(skill_role_explicit),
        actions,
        explicit_actions,
        workspace_subdir: input.normalized_subdir.to_owned(),
        workspace_subdir_origin: ParameterOrigin::from_explicit(workspace_subdir_explicit),
        read_only: input.effective_read_only,
        allow_nested_subagents: input.effective_attenuation.allow_nested_subagents,
        allow_nested_subagents_provenance: input.allow_nested_subagents_provenance,
        scoped_task_id: input.effective_scoped_task_id,
        scoped_task_id_origin: input.scoped_task_id_origin,
        allowed_permissions: input.effective_attenuation.allowed_permissions.clone(),
        allowed_permissions_provenance: input.allowed_permissions_provenance,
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
            extract_allowlisted_json_object(Some(&raw_spawn), SUBAGENT_SPAWN_ALLOWED_KEYS)?;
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
            extract_allowlisted_json_object(Some(&raw_review), CODE_REVIEW_ALLOWED_KEYS)?;
        let parsed_review: Value = serde_json::from_str(&extracted_review)?;
        assert_eq!(parsed_review["base_ref"], "main");
        assert_eq!(parsed_review["task_id"], 373);
        assert!(parsed_review.get("secret_header").is_none());
        Ok(())
    }
}
