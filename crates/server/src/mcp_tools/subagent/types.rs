// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_core::subagent::SubagentRun;
use beamshift_harness::CanonicalModelSlug;
use beamshift_skills::{ModelGuidanceEntry, resolve_guidance_for_models, resolve_model_guidance};
use serde::{Deserialize, Serialize};

use crate::manager_catalog::effort_to_wire;
use crate::model_identity::CanonicalCatalogModel;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListModelsArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SpawnSubagentArgs {
    pub(super) role: String,
    pub(super) skill_role: Option<String>,
    pub(super) actions: Option<Vec<String>>,
    pub(super) prompt: String,
    pub(super) model: Option<String>,
    pub(super) reasoning_effort: Option<ReasoningEffortLevel>,
    #[serde(default)]
    pub(super) workspace_subdir: String,
    pub(super) allowed_permissions: Option<Vec<String>>,
    #[serde(default)]
    pub(super) allow_nested_subagents: bool,
    pub(super) allowed_tracks: Option<Vec<String>>,
    pub(super) allowed_target_statuses: Option<Vec<String>>,
    pub(super) allowed_subtask_target_statuses: Option<Vec<String>>,
    pub(super) scoped_task_id: Option<i64>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SendSubagentMessageArgs {
    pub(super) subagent_id: i64,
    pub(super) message: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct StopSubagentArgs {
    pub(super) subagent_id: i64,
}

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListSubagentsArgs {
    pub(super) status: Option<String>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct GetSubagentResultArgs {
    pub(super) subagent_id: i64,
    #[serde(default)]
    pub(super) offset_bytes: u64,
    pub(super) max_bytes: Option<usize>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SubmitSubagentResultArgs {
    pub(super) summary: String,
    pub(super) content: String,
}

#[derive(Serialize)]
pub(super) struct SubagentModelOutput {
    id: CanonicalModelSlug,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    context: Option<String>,
    default_effort: ReasoningEffortLevel,
    supported_efforts: Vec<ReasoningEffortLevel>,
}

#[derive(Serialize)]
pub(super) struct ModelGuidanceOutput {
    id: &'static str,
    models: &'static [&'static str],
    content: &'static str,
}

impl From<&ModelGuidanceEntry> for ModelGuidanceOutput {
    fn from(entry: &ModelGuidanceEntry) -> Self {
        Self {
            id: entry.id,
            models: entry.models,
            content: entry.body,
        }
    }
}

pub(super) fn model_guidance_outputs_for(
    canonical_model: &CanonicalModelSlug,
) -> Vec<ModelGuidanceOutput> {
    resolve_model_guidance(canonical_model.as_str())
        .into_iter()
        .map(ModelGuidanceOutput::from)
        .collect()
}

#[derive(Serialize)]
pub(super) struct ListModelsOutput {
    models: Vec<SubagentModelOutput>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    model_guidance: Vec<ModelGuidanceOutput>,
}

impl From<Vec<CanonicalCatalogModel>> for ListModelsOutput {
    fn from(models: Vec<CanonicalCatalogModel>) -> Self {
        let model_guidance: Vec<ModelGuidanceOutput> =
            resolve_guidance_for_models(models.iter().map(|model| model.slug.as_str()))
                .into_iter()
                .map(ModelGuidanceOutput::from)
                .collect();
        Self {
            models: models
                .into_iter()
                .map(|model| SubagentModelOutput {
                    id: model.slug,
                    name: model.name,
                    context: model.target.context,
                    default_effort: effort_to_wire(model.target.default_effort),
                    supported_efforts: model
                        .target
                        .supported_efforts
                        .into_iter()
                        .map(effort_to_wire)
                        .collect(),
                })
                .collect(),
            model_guidance,
        }
    }
}

#[derive(Serialize)]
pub(super) struct SubagentSpawnOutput {
    #[serde(flatten)]
    subagent: SubagentSummaryOutput,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    model_guidance: Vec<ModelGuidanceOutput>,
}

impl SubagentSpawnOutput {
    pub(super) fn from_run(run: &SubagentRun, canonical_model: CanonicalModelSlug) -> Self {
        let model_guidance = model_guidance_outputs_for(&canonical_model);
        Self {
            subagent: SubagentSummaryOutput::from_run(run, canonical_model),
            model_guidance,
        }
    }
}

#[derive(Serialize)]
pub(crate) struct SubagentSummaryOutput {
    subagent_id: i64,
    role: String,
    status: &'static str,
    model: CanonicalModelSlug,
    reasoning_effort: ReasoningEffortLevel,
    workspace_subdir: String,
    depth: u32,
    nudge_count: u32,
    summary: Option<String>,
    error_message: Option<String>,
    has_result: bool,
    created_at: i64,
    updated_at: i64,
    finished_at: Option<i64>,
}

impl SubagentSummaryOutput {
    pub(crate) fn from_run(run: &SubagentRun, canonical_model: CanonicalModelSlug) -> Self {
        Self {
            subagent_id: run.id.as_i64(),
            role: run.role.clone(),
            status: run.status.as_str(),
            model: canonical_model,
            reasoning_effort: effort_to_wire(run.reasoning_effort),
            workspace_subdir: run.workspace_subdir.clone(),
            depth: run.depth,
            nudge_count: run.nudge_count,
            summary: run.result.as_ref().map(|result| result.summary.clone()),
            error_message: run.error_message.clone(),
            has_result: run.result.is_some(),
            created_at: run.created_at,
            updated_at: run.updated_at,
            finished_at: run.finished_at,
        }
    }
}

#[derive(Serialize)]
pub(super) struct SubagentListOutput {
    pub(super) subagents: Vec<SubagentSummaryOutput>,
}

#[derive(Serialize)]
pub(super) struct SendSubagentMessageOutput {
    pub(super) subagent_id: i64,
    pub(super) status: &'static str,
    pub(super) queued: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) model_guidance: Vec<ModelGuidanceOutput>,
}

#[derive(Serialize)]
pub(super) struct SubagentResultOutput<'a> {
    pub(super) subagent_id: i64,
    pub(super) role: &'a str,
    pub(super) model: &'a str,
    pub(super) status: &'static str,
    pub(super) summary: &'a str,
    pub(super) submitted_at: i64,
    pub(super) size_bytes: u64,
    pub(super) offset_bytes: u64,
    pub(super) truncated: bool,
    pub(super) next_offset_bytes: Option<u64>,
    pub(super) content: &'a str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(super) model_guidance: Vec<ModelGuidanceOutput>,
}

#[derive(Serialize)]
pub(super) struct SubmitSubagentResultOutput {
    pub(super) subagent_id: i64,
    pub(super) status: &'static str,
    pub(super) submitted_at: i64,
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::HarnessId;
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::manager_catalog::CatalogModel;
    use beamshift_harness::CanonicalModelSlug;

    use super::ListModelsOutput;
    use crate::model_identity::CanonicalCatalogModel;

    #[test]
    fn list_models_output_serializes_exact_agent_facing_key_set()
    -> Result<(), Box<dyn std::error::Error>> {
        let pi = HarnessId::parse("pi")?;
        let output = ListModelsOutput::from(vec![
            CanonicalCatalogModel {
                slug: CanonicalModelSlug::new("minimax-m2.5"),
                name: String::from("MiniMax M2.5"),
                target: CatalogModel {
                    harness: pi.clone(),
                    id: String::from("openrouter/minimax/minimax-m2.5"),
                    name: String::from("MiniMax M2.5"),
                    provider: Some(String::from("openrouter")),
                    context: Some(String::from("1M")),
                    default_effort: ReasoningEffort::High,
                    supported_efforts: vec![ReasoningEffort::High],
                },
            },
            CanonicalCatalogModel {
                slug: CanonicalModelSlug::new("standalone"),
                name: String::from("Standalone"),
                target: CatalogModel {
                    harness: pi,
                    id: String::from("standalone"),
                    name: String::from("Standalone"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::Medium,
                    supported_efforts: vec![ReasoningEffort::Medium],
                },
            },
        ]);
        let value = serde_json::to_value(&output)?;
        let top_keys: Vec<&str> = value
            .as_object()
            .ok_or("expected object")?
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(top_keys, vec!["models"]);

        let first_keys: Vec<&str> = value["models"][0]
            .as_object()
            .ok_or("expected model object")?
            .keys()
            .map(String::as_str)
            .collect();
        assert_eq!(
            first_keys,
            vec![
                "context",
                "default_effort",
                "id",
                "name",
                "supported_efforts"
            ]
        );
        assert_eq!(value["models"][0]["id"], "minimax-m2.5");
        assert!(value["models"][1].get("context").is_none());
        Ok(())
    }
}
