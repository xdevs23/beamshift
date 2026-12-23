// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessId, ReasoningEffortLevel};
use beamshift_core::board::{TaskStatus, TaskTrack};
use beamshift_core::subagent::{SubagentRun, SubagentStatus};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::manager_catalog::effort_to_wire;
use crate::mcp_tools::media::MAX_MCP_TEXT_BYTES;
use crate::subagent_manager::CatalogListing;

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct ListModelsArgs {}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub(super) struct SpawnSubagentArgs {
    pub(super) role: String,
    pub(super) prompt: String,
    pub(super) harness: Option<String>,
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
pub(super) struct SubagentHarnessOutput {
    id: HarnessId,
    display_name: String,
    nonfree: bool,
}

#[derive(Serialize)]
pub(super) struct SubagentModelOutput {
    id: String,
    name: String,
    harness: HarnessId,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<String>,
    context: Option<String>,
    default_effort: ReasoningEffortLevel,
    supported_efforts: Vec<ReasoningEffortLevel>,
}

#[derive(Serialize)]
pub(super) struct ListModelsOutput {
    harnesses: Vec<SubagentHarnessOutput>,
    models: Vec<SubagentModelOutput>,
}

impl From<CatalogListing> for ListModelsOutput {
    fn from(listing: CatalogListing) -> Self {
        Self {
            harnesses: listing
                .harnesses
                .into_iter()
                .map(|harness| SubagentHarnessOutput {
                    id: harness.id,
                    display_name: harness.display_name,
                    nonfree: harness.nonfree,
                })
                .collect(),
            models: listing
                .models
                .into_iter()
                .map(|model| SubagentModelOutput {
                    id: model.id,
                    name: model.name,
                    harness: model.harness,
                    provider: model.provider,
                    context: model.context,
                    default_effort: effort_to_wire(model.default_effort),
                    supported_efforts: model
                        .supported_efforts
                        .into_iter()
                        .map(effort_to_wire)
                        .collect(),
                })
                .collect(),
        }
    }
}

#[derive(Serialize)]
pub(crate) struct SubagentSummaryOutput {
    subagent_id: i64,
    role: String,
    status: &'static str,
    harness: HarnessId,
    model: String,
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

impl From<&SubagentRun> for SubagentSummaryOutput {
    fn from(run: &SubagentRun) -> Self {
        Self {
            subagent_id: run.id.as_i64(),
            role: run.role.clone(),
            status: run.status.as_str(),
            harness: run.harness.clone(),
            model: run.model.clone(),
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
}

#[derive(Serialize)]
pub(super) struct SubagentResultOutput<'a> {
    pub(super) subagent_id: i64,
    pub(super) role: &'a str,
    pub(super) status: &'static str,
    pub(super) summary: &'a str,
    pub(super) submitted_at: i64,
    pub(super) size_bytes: u64,
    pub(super) offset_bytes: u64,
    pub(super) truncated: bool,
    pub(super) next_offset_bytes: Option<u64>,
    pub(super) content: &'a str,
}

#[derive(Serialize)]
pub(super) struct SubmitSubagentResultOutput {
    pub(super) subagent_id: i64,
    pub(super) status: &'static str,
    pub(super) submitted_at: i64,
}

pub(in crate::mcp_tools) fn schema_subagent_list_models() -> Value {
    json!({
        "type": "object",
        "properties": {},
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_spawn() -> Value {
    let efforts: Vec<&str> = ReasoningEffortLevel::ALL
        .iter()
        .map(|effort| effort.as_str())
        .collect();
    let tracks: Vec<&str> = TaskTrack::ALL.iter().map(|track| track.as_str()).collect();
    let statuses: Vec<&str> = TaskStatus::ALL
        .iter()
        .map(|status| status.as_str())
        .collect();
    json!({
        "type": "object",
        "required": ["role", "prompt"],
        "properties": {
            "role": {
                "type": "string",
                "description": "Short descriptive role for the subagent (e.g. researcher, reviewer, drafter)."
            },
            "prompt": {
                "type": "string",
                "description": "Complete task prompt for the subagent."
            },
            "harness": {
                "type": "string",
                "description": "Optional consented harness ID. Defaults to the parent conversation harness."
            },
            "model": {
                "type": "string",
                "description": "Optional discovered model ID or custom model slug (requires harness when using a custom slug). Defaults to the parent conversation model."
            },
            "reasoning_effort": {
                "type": "string",
                "enum": efforts,
                "description": "Optional reasoning effort level."
            },
            "workspace_subdir": {
                "type": "string",
                "description": "Optional relative subdirectory inside the conversation workspace."
            },
            "allowed_permissions": {
                "type": "array",
                "items": { "type": "string" },
                "description": "Optional subset of parent MCP permissions to delegate (strict attenuation only)."
            },
            "allow_nested_subagents": {
                "type": "boolean",
                "description": "Whether this subagent may spawn nested child subagents (subject to maximum depth)."
            },
            "allowed_tracks": {
                "type": "array",
                "items": { "type": "string", "enum": tracks },
                "description": "Optional subset of parent board task tracks."
            },
            "allowed_target_statuses": {
                "type": "array",
                "items": { "type": "string", "enum": statuses },
                "description": "Optional subset of parent allowed target task statuses."
            },
            "allowed_subtask_target_statuses": {
                "type": "array",
                "items": { "type": "string", "enum": statuses },
                "description": "Optional subset of parent allowed subtask target statuses."
            },
            "scoped_task_id": {
                "type": "integer",
                "description": "Optional task ID to restrict board access to a single task and its subtree."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_send_message() -> Value {
    json!({
        "type": "object",
        "required": ["subagent_id", "message"],
        "properties": {
            "subagent_id": {
                "type": "integer",
                "description": "ID of the running subagent to steer."
            },
            "message": {
                "type": "string",
                "description": "Follow-up steering message for the running subagent."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_stop() -> Value {
    json!({
        "type": "object",
        "required": ["subagent_id"],
        "properties": {
            "subagent_id": {
                "type": "integer",
                "description": "ID of the running subagent to stop permanently."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_list() -> Value {
    let statuses: Vec<&str> = SubagentStatus::ALL
        .iter()
        .map(|status| status.as_str())
        .collect();
    json!({
        "type": "object",
        "properties": {
            "status": {
                "type": "string",
                "enum": statuses,
                "description": "Optional status filter."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_get_result() -> Value {
    json!({
        "type": "object",
        "required": ["subagent_id"],
        "properties": {
            "subagent_id": {
                "type": "integer",
                "description": "ID of the completed subagent."
            },
            "offset_bytes": {
                "type": "integer",
                "minimum": 0,
                "description": "UTF-8 byte offset into the submitted result content (default 0)."
            },
            "max_bytes": {
                "type": "integer",
                "minimum": 1,
                "maximum": MAX_MCP_TEXT_BYTES,
                "description": "Maximum UTF-8 bytes to return per page."
            }
        },
        "additionalProperties": false
    })
}

pub(in crate::mcp_tools) fn schema_subagent_submit_result() -> Value {
    json!({
        "type": "object",
        "required": ["summary", "content"],
        "properties": {
            "summary": {
                "type": "string",
                "description": "Concise summary of the completed work delivered directly to the parent."
            },
            "content": {
                "type": "string",
                "description": "Complete deliverable output stored durably for the parent to read."
            }
        },
        "additionalProperties": false
    })
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::HarnessId;
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::manager_catalog::CatalogModel;

    use super::ListModelsOutput;
    use crate::subagent_manager::CatalogListing;

    #[test]
    fn list_models_output_serializes_present_provider_and_omits_none()
    -> Result<(), Box<dyn std::error::Error>> {
        let pi = HarnessId::parse("pi")?;
        let output = ListModelsOutput::from(CatalogListing {
            harnesses: Vec::new(),
            models: vec![
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("openrouter/minimax/minimax-m2.5"),
                    name: String::from("MiniMax M2.5"),
                    provider: Some(String::from("openrouter")),
                    context: Some(String::from("1M")),
                    default_effort: ReasoningEffort::High,
                    supported_efforts: vec![ReasoningEffort::High],
                },
                CatalogModel {
                    harness: pi,
                    id: String::from("standalone"),
                    name: String::from("Standalone"),
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffort::Medium,
                    supported_efforts: vec![ReasoningEffort::Medium],
                },
            ],
        });
        let value = serde_json::to_value(&output)?;
        assert_eq!(value["models"][0]["provider"], "openrouter");
        assert!(value["models"][1].get("provider").is_none());
        Ok(())
    }
}
