// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::harness::HarnessId;
use crate::manager::ReasoningEffortLevel;
use crate::model_roles::ModelRoleWire;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterOriginWire {
    Explicit,
    #[default]
    Defaulted,
    #[serde(other)]
    Unknown,
}

impl ParameterOriginWire {
    #[must_use]
    pub const fn is_explicit(self) -> bool {
        matches!(self, Self::Explicit)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ParameterProvenanceWire {
    Explicit,
    #[default]
    Defaulted,
    EnforcedReadOnly,
    OverriddenReadOnly,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentInvocationSourceWire {
    SubagentSpawn,
    CodeReview,
    #[serde(other)]
    Unknown,
}

impl SubagentInvocationSourceWire {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubagentSpawn => "subagent_spawn",
            Self::CodeReview => "code_review",
            Self::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum SubagentModelSourceWire {
    ExplicitOverride,
    RoleDefault {
        role: ModelRoleWire,
    },
    InheritedFromParent,
    CatalogDefault,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SubagentEffortSourceWire {
    ExplicitOverride,
    AdjustedForModel,
    RoleDefault,
    InheritedFromParent,
    #[default]
    ModelDefault,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CodeReviewTaskSourceWire {
    Explicit,
    ActiveClaim,
    ParentScopedTask,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerSubagentCodeReviewInvocationDto {
    pub lens_id: String,
    pub lens_title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_ref: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_id_source: Option<CodeReviewTaskSourceWire>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_lenses: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author_model: Option<String>,
    #[serde(default)]
    pub author_model_origin: ParameterOriginWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub focus: Option<String>,
    #[serde(default)]
    pub has_author_summary: bool,
    #[serde(default)]
    pub has_previous_findings: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManagerSubagentInvocationDto {
    pub source_tool: SubagentInvocationSourceWire,
    pub raw_arguments_json: String,
    pub harness: HarnessId,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_model: Option<String>,
    pub resolved_model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub initial_resolved_model: Option<String>,
    pub model_source: SubagentModelSourceWire,
    pub reasoning_effort: ReasoningEffortLevel,
    #[serde(default)]
    pub reasoning_effort_source: SubagentEffortSourceWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requested_reasoning_effort: Option<ReasoningEffortLevel>,
    pub skill_role: String,
    #[serde(default)]
    pub skill_role_origin: ParameterOriginWire,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub actions: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub explicit_actions: Vec<String>,
    #[serde(default)]
    pub workspace_subdir: String,
    #[serde(default)]
    pub workspace_subdir_origin: ParameterOriginWire,
    #[serde(default)]
    pub read_only: bool,
    #[serde(default)]
    pub allow_nested_subagents: bool,
    #[serde(default)]
    pub allow_nested_subagents_provenance: ParameterProvenanceWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scoped_task_id: Option<i64>,
    #[serde(default)]
    pub scoped_task_id_origin: ParameterOriginWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_permissions: Option<Vec<String>>,
    #[serde(default)]
    pub allowed_permissions_provenance: ParameterProvenanceWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_tracks: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_target_statuses: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub allowed_subtask_target_statuses: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub code_review: Option<ManagerSubagentCodeReviewInvocationDto>,
}

#[cfg(test)]
mod tests {
    use super::{
        CodeReviewTaskSourceWire, ManagerSubagentCodeReviewInvocationDto,
        ManagerSubagentInvocationDto, ParameterOriginWire, ParameterProvenanceWire,
        SubagentEffortSourceWire, SubagentInvocationSourceWire, SubagentModelSourceWire,
    };
    use crate::{HarnessId, ModelRoleWire, ReasoningEffortLevel};

    #[test]
    fn invocation_dtos_round_trip_and_tolerate_unknown_variants()
    -> Result<(), Box<dyn std::error::Error>> {
        let dto = ManagerSubagentInvocationDto {
            source_tool: SubagentInvocationSourceWire::CodeReview,
            raw_arguments_json: String::from(r#"{"base_ref":"main","task_id":373}"#),
            harness: HarnessId::parse("cc")?,
            requested_model: None,
            resolved_model: String::from("claude-sonnet-4-6"),
            initial_resolved_model: Some(String::from("claude-opus-4-6")),
            model_source: SubagentModelSourceWire::RoleDefault {
                role: ModelRoleWire::CodeReviewer,
            },
            reasoning_effort: ReasoningEffortLevel::Medium,
            reasoning_effort_source: SubagentEffortSourceWire::AdjustedForModel,
            requested_reasoning_effort: Some(ReasoningEffortLevel::XHigh),
            skill_role: String::from("reviewer"),
            skill_role_origin: ParameterOriginWire::Defaulted,
            actions: vec![String::from("writing_rust")],
            explicit_actions: Vec::new(),
            workspace_subdir: String::from("crates/web"),
            workspace_subdir_origin: ParameterOriginWire::Explicit,
            read_only: true,
            allow_nested_subagents: false,
            allow_nested_subagents_provenance: ParameterProvenanceWire::EnforcedReadOnly,
            scoped_task_id: None,
            scoped_task_id_origin: ParameterOriginWire::Defaulted,
            allowed_permissions: Some(vec![
                String::from("git:read"),
                String::from("subagent:submit_result"),
            ]),
            allowed_permissions_provenance: ParameterProvenanceWire::EnforcedReadOnly,
            allowed_tracks: None,
            allowed_target_statuses: None,
            allowed_subtask_target_statuses: None,
            code_review: Some(ManagerSubagentCodeReviewInvocationDto {
                lens_id: String::from("correctness"),
                lens_title: String::from("Correctness, Completeness & Performance"),
                base_ref: Some(String::from("main")),
                task_id: Some(373),
                task_id_source: Some(CodeReviewTaskSourceWire::ParentScopedTask),
                requested_lenses: None,
                author_model: Some(String::from("gemini-4-neon")),
                author_model_origin: ParameterOriginWire::Defaulted,
                focus: Some(String::from("Check invocation persistence")),
                has_author_summary: true,
                has_previous_findings: false,
            }),
        };
        let encoded = serde_json::to_string(&dto)?;
        let decoded: ManagerSubagentInvocationDto = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, dto);

        let unknown_tool: SubagentInvocationSourceWire = serde_json::from_str("\"future_tool\"")?;
        assert_eq!(unknown_tool, SubagentInvocationSourceWire::Unknown);

        let unknown_source: SubagentModelSourceWire =
            serde_json::from_str(r#"{"kind":"future_source"}"#)?;
        assert_eq!(unknown_source, SubagentModelSourceWire::Unknown);

        let unknown_origin: ParameterOriginWire = serde_json::from_str("\"future_origin\"")?;
        assert_eq!(unknown_origin, ParameterOriginWire::Unknown);

        let unknown_prov: ParameterProvenanceWire = serde_json::from_str("\"future_prov\"")?;
        assert_eq!(unknown_prov, ParameterProvenanceWire::Unknown);

        let unknown_effort: SubagentEffortSourceWire = serde_json::from_str("\"future_effort\"")?;
        assert_eq!(unknown_effort, SubagentEffortSourceWire::Unknown);

        let unknown_task_src: CodeReviewTaskSourceWire =
            serde_json::from_str("\"future_task_src\"")?;
        assert_eq!(unknown_task_src, CodeReviewTaskSourceWire::Unknown);
        Ok(())
    }
}
