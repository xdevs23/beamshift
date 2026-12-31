// SPDX-License-Identifier: AGPL-3.0-only

mod provenance;
#[cfg(test)]
mod tests;

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;

use crate::HarnessId;
use crate::board::{TaskId, TaskStatus, TaskTrack};
use crate::ledger::ReasoningEffort;
use crate::mcp_auth::McpPermission;
use crate::subagent::normalize_workspace_subdir;

pub use provenance::{
    CodeReviewTaskSource, CodeReviewTaskSourceParseError, ParameterOrigin, ParameterProvenance,
    ParameterProvenanceParseError, SubagentEffortSource, SubagentEffortSourceParseError,
    SubagentInvocationSource, SubagentInvocationSourceParseError, SubagentModelSource,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentCodeReviewInvocation {
    pub lens_id: String,
    pub lens_title: String,
    pub base_ref: Option<String>,
    pub task_id: Option<TaskId>,
    pub task_id_source: Option<CodeReviewTaskSource>,
    pub requested_lenses: Option<Vec<String>>,
    pub author_model: Option<String>,
    pub author_model_origin: ParameterOrigin,
    pub focus: Option<String>,
    pub has_author_summary: bool,
    pub has_previous_findings: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentInvocation {
    pub source_tool: SubagentInvocationSource,
    pub raw_arguments_json: String,
    pub harness: HarnessId,
    pub requested_model: Option<String>,
    pub resolved_model: String,
    pub initial_resolved_model: Option<String>,
    pub model_source: SubagentModelSource,
    pub reasoning_effort: ReasoningEffort,
    pub reasoning_effort_source: SubagentEffortSource,
    pub requested_reasoning_effort: Option<ReasoningEffort>,
    pub skill_role: String,
    pub skill_role_origin: ParameterOrigin,
    pub actions: Vec<String>,
    pub explicit_actions: Vec<String>,
    pub workspace_subdir: String,
    pub workspace_subdir_origin: ParameterOrigin,
    pub read_only: bool,
    pub allow_nested_subagents: bool,
    pub allow_nested_subagents_provenance: ParameterProvenance,
    pub scoped_task_id: Option<TaskId>,
    pub scoped_task_id_origin: ParameterOrigin,
    pub allowed_permissions: Option<BTreeSet<McpPermission>>,
    pub allowed_permissions_provenance: ParameterProvenance,
    pub allowed_tracks: Option<BTreeSet<TaskTrack>>,
    pub allowed_target_statuses: Option<BTreeSet<TaskStatus>>,
    pub allowed_subtask_target_statuses: Option<BTreeSet<TaskStatus>>,
    pub code_review: Option<SubagentCodeReviewInvocation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SubagentInvocationValidationError {
    InvalidRawArgumentsJson,
    BlankResolvedModel,
    BlankSkillRole,
    InvalidWorkspaceSubdir { raw: String },
    MissingRequestedEffortForAdjustedSource,
    MissingCodeReviewMetadata,
    UnexpectedCodeReviewMetadata,
    BlankReviewLensId,
    BlankReviewLensTitle,
    InconsistentCodeReviewTaskSource,
}

impl fmt::Display for SubagentInvocationValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidRawArgumentsJson => {
                formatter.write_str("subagent invocation raw arguments must be a JSON object")
            }
            Self::BlankResolvedModel => {
                formatter.write_str("subagent invocation resolved model cannot be blank")
            }
            Self::BlankSkillRole => {
                formatter.write_str("subagent invocation skill role cannot be blank")
            }
            Self::InvalidWorkspaceSubdir { raw } => write!(
                formatter,
                "subagent invocation workspace subdir '{raw}' must be a relative path without '..' or separators"
            ),
            Self::MissingRequestedEffortForAdjustedSource => formatter.write_str(
                "adjusted_for_model effort source requires requested_reasoning_effort",
            ),
            Self::MissingCodeReviewMetadata => formatter
                .write_str("code_review subagent invocation requires code review lens metadata"),
            Self::UnexpectedCodeReviewMetadata => formatter
                .write_str("subagent_spawn invocation cannot carry code review lens metadata"),
            Self::BlankReviewLensId => {
                formatter.write_str("code_review invocation lens_id cannot be blank")
            }
            Self::BlankReviewLensTitle => {
                formatter.write_str("code_review invocation lens_title cannot be blank")
            }
            Self::InconsistentCodeReviewTaskSource => formatter.write_str(
                "code_review task_id and task_id_source must either both be present or both be absent",
            ),
        }
    }
}

impl Error for SubagentInvocationValidationError {}

fn normalize_optional_text(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|text| !text.is_empty())
        .map(str::to_owned)
}

fn normalize_string_list(items: &[String]) -> Vec<String> {
    let set: BTreeSet<String> = items
        .iter()
        .map(|item| item.trim())
        .filter(|trimmed| !trimmed.is_empty())
        .map(str::to_owned)
        .collect();
    set.into_iter().collect()
}

impl SubagentCodeReviewInvocation {
    pub fn validate(&self) -> Result<Self, SubagentInvocationValidationError> {
        let lens_id = self.lens_id.trim();
        if lens_id.is_empty() {
            return Err(SubagentInvocationValidationError::BlankReviewLensId);
        }
        let lens_title = self.lens_title.trim();
        if lens_title.is_empty() {
            return Err(SubagentInvocationValidationError::BlankReviewLensTitle);
        }
        if self.task_id.is_some() != self.task_id_source.is_some() {
            return Err(SubagentInvocationValidationError::InconsistentCodeReviewTaskSource);
        }
        let requested_lenses = self
            .requested_lenses
            .as_ref()
            .map(|items| normalize_string_list(items));
        let author_model = normalize_optional_text(self.author_model.as_deref());
        let author_model_origin = ParameterOrigin::from_explicit(
            author_model.is_some() && self.author_model_origin.is_explicit(),
        );
        Ok(Self {
            lens_id: lens_id.to_owned(),
            lens_title: lens_title.to_owned(),
            base_ref: normalize_optional_text(self.base_ref.as_deref()),
            task_id: self.task_id,
            task_id_source: self.task_id_source,
            requested_lenses,
            author_model,
            author_model_origin,
            focus: normalize_optional_text(self.focus.as_deref()),
            has_author_summary: self.has_author_summary,
            has_previous_findings: self.has_previous_findings,
        })
    }
}

impl SubagentInvocation {
    pub fn validate(&self) -> Result<Self, SubagentInvocationValidationError> {
        let trimmed_json = self.raw_arguments_json.trim();
        if !trimmed_json.starts_with('{') || !trimmed_json.ends_with('}') {
            return Err(SubagentInvocationValidationError::InvalidRawArgumentsJson);
        }
        let resolved_model = self.resolved_model.trim();
        if resolved_model.is_empty() {
            return Err(SubagentInvocationValidationError::BlankResolvedModel);
        }
        let skill_role = self.skill_role.trim();
        if skill_role.is_empty() {
            return Err(SubagentInvocationValidationError::BlankSkillRole);
        }
        let workspace_subdir =
            normalize_workspace_subdir(&self.workspace_subdir).map_err(|_| {
                SubagentInvocationValidationError::InvalidWorkspaceSubdir {
                    raw: self.workspace_subdir.clone(),
                }
            })?;
        if self.reasoning_effort_source == SubagentEffortSource::AdjustedForModel
            && self.requested_reasoning_effort.is_none()
        {
            return Err(SubagentInvocationValidationError::MissingRequestedEffortForAdjustedSource);
        }
        let code_review = match (self.source_tool, &self.code_review) {
            (SubagentInvocationSource::CodeReview, Some(meta)) => Some(meta.validate()?),
            (SubagentInvocationSource::CodeReview, None) => {
                return Err(SubagentInvocationValidationError::MissingCodeReviewMetadata);
            }
            (SubagentInvocationSource::SubagentSpawn, Some(_)) => {
                return Err(SubagentInvocationValidationError::UnexpectedCodeReviewMetadata);
            }
            (SubagentInvocationSource::SubagentSpawn, None) => None,
        };
        let initial_resolved_model =
            normalize_optional_text(self.initial_resolved_model.as_deref())
                .filter(|initial| initial != resolved_model);
        let scoped_task_id_origin = ParameterOrigin::from_explicit(
            self.scoped_task_id.is_some() && self.scoped_task_id_origin.is_explicit(),
        );
        Ok(Self {
            source_tool: self.source_tool,
            raw_arguments_json: trimmed_json.to_owned(),
            harness: self.harness.clone(),
            requested_model: normalize_optional_text(self.requested_model.as_deref()),
            resolved_model: resolved_model.to_owned(),
            initial_resolved_model,
            model_source: self.model_source,
            reasoning_effort: self.reasoning_effort,
            reasoning_effort_source: self.reasoning_effort_source,
            requested_reasoning_effort: self.requested_reasoning_effort,
            skill_role: skill_role.to_owned(),
            skill_role_origin: self.skill_role_origin,
            actions: normalize_string_list(&self.actions),
            explicit_actions: normalize_string_list(&self.explicit_actions),
            workspace_subdir,
            workspace_subdir_origin: self.workspace_subdir_origin,
            read_only: self.read_only,
            allow_nested_subagents: self.allow_nested_subagents,
            allow_nested_subagents_provenance: self.allow_nested_subagents_provenance,
            scoped_task_id: self.scoped_task_id,
            scoped_task_id_origin,
            allowed_permissions: self.allowed_permissions.clone(),
            allowed_permissions_provenance: self.allowed_permissions_provenance,
            allowed_tracks: self.allowed_tracks.clone(),
            allowed_target_statuses: self.allowed_target_statuses.clone(),
            allowed_subtask_target_statuses: self.allowed_subtask_target_statuses.clone(),
            code_review,
        })
    }
}
