// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::HarnessId;
use crate::board::{TaskId, TaskStatus, TaskTrack};
use crate::ledger::ReasoningEffort;
use crate::mcp_auth::McpPermission;
use crate::model_roles::ModelRole;
use crate::subagent::normalize_workspace_subdir;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ParameterOrigin {
    Explicit,
    #[default]
    Defaulted,
}

impl ParameterOrigin {
    #[must_use]
    pub const fn from_explicit(explicit: bool) -> Self {
        if explicit {
            Self::Explicit
        } else {
            Self::Defaulted
        }
    }

    #[must_use]
    pub const fn is_explicit(self) -> bool {
        matches!(self, Self::Explicit)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubagentInvocationSource {
    SubagentSpawn,
    CodeReview,
}

impl SubagentInvocationSource {
    pub const ALL: &'static [Self] = &[Self::SubagentSpawn, Self::CodeReview];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SubagentSpawn => "subagent_spawn",
            Self::CodeReview => "code_review",
        }
    }
}

impl fmt::Display for SubagentInvocationSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentInvocationSourceParseError {
    pub raw: String,
}

impl fmt::Display for SubagentInvocationSourceParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "unknown subagent invocation source: {}",
            self.raw
        )
    }
}

impl Error for SubagentInvocationSourceParseError {}

impl FromStr for SubagentInvocationSource {
    type Err = SubagentInvocationSourceParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "subagent_spawn" => Ok(Self::SubagentSpawn),
            "code_review" => Ok(Self::CodeReview),
            other => Err(SubagentInvocationSourceParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SubagentModelSource {
    ExplicitOverride,
    RoleDefault(ModelRole),
    InheritedFromParent,
    CatalogDefault,
}

impl SubagentModelSource {
    #[must_use]
    pub const fn kind_str(self) -> &'static str {
        match self {
            Self::ExplicitOverride => "explicit_override",
            Self::RoleDefault(_) => "role_default",
            Self::InheritedFromParent => "inherited_from_parent",
            Self::CatalogDefault => "catalog_default",
        }
    }

    #[must_use]
    pub const fn role(self) -> Option<ModelRole> {
        match self {
            Self::RoleDefault(role) => Some(role),
            Self::ExplicitOverride | Self::InheritedFromParent | Self::CatalogDefault => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentCodeReviewInvocation {
    pub lens_id: String,
    pub lens_title: String,
    pub base_ref: Option<String>,
    pub task_id: Option<TaskId>,
    pub task_id_origin: ParameterOrigin,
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
    pub model_source: SubagentModelSource,
    pub reasoning_effort: ReasoningEffort,
    pub reasoning_effort_origin: ParameterOrigin,
    pub skill_role: String,
    pub skill_role_origin: ParameterOrigin,
    pub actions: Vec<String>,
    pub explicit_actions: Vec<String>,
    pub workspace_subdir: String,
    pub workspace_subdir_origin: ParameterOrigin,
    pub read_only: bool,
    pub allow_nested_subagents: bool,
    pub allow_nested_subagents_origin: ParameterOrigin,
    pub scoped_task_id: Option<TaskId>,
    pub allowed_permissions: Option<BTreeSet<McpPermission>>,
    pub allowed_permissions_origin: ParameterOrigin,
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
    MissingCodeReviewMetadata,
    UnexpectedCodeReviewMetadata,
    BlankReviewLensId,
    BlankReviewLensTitle,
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
        let requested_lenses = self
            .requested_lenses
            .as_ref()
            .map(|items| normalize_string_list(items));
        let author_model = normalize_optional_text(self.author_model.as_deref());
        let task_id_origin = ParameterOrigin::from_explicit(
            self.task_id.is_some() && self.task_id_origin.is_explicit(),
        );
        let author_model_origin = ParameterOrigin::from_explicit(
            author_model.is_some() && self.author_model_origin.is_explicit(),
        );
        Ok(Self {
            lens_id: lens_id.to_owned(),
            lens_title: lens_title.to_owned(),
            base_ref: normalize_optional_text(self.base_ref.as_deref()),
            task_id: self.task_id,
            task_id_origin,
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
        Ok(Self {
            source_tool: self.source_tool,
            raw_arguments_json: trimmed_json.to_owned(),
            harness: self.harness.clone(),
            requested_model: normalize_optional_text(self.requested_model.as_deref()),
            resolved_model: resolved_model.to_owned(),
            model_source: self.model_source,
            reasoning_effort: self.reasoning_effort,
            reasoning_effort_origin: self.reasoning_effort_origin,
            skill_role: skill_role.to_owned(),
            skill_role_origin: self.skill_role_origin,
            actions: normalize_string_list(&self.actions),
            explicit_actions: normalize_string_list(&self.explicit_actions),
            workspace_subdir,
            workspace_subdir_origin: self.workspace_subdir_origin,
            read_only: self.read_only,
            allow_nested_subagents: self.allow_nested_subagents,
            allow_nested_subagents_origin: self.allow_nested_subagents_origin,
            scoped_task_id: self.scoped_task_id,
            allowed_permissions: self.allowed_permissions.clone(),
            allowed_permissions_origin: self.allowed_permissions_origin,
            allowed_tracks: self.allowed_tracks.clone(),
            allowed_target_statuses: self.allowed_target_statuses.clone(),
            allowed_subtask_target_statuses: self.allowed_subtask_target_statuses.clone(),
            code_review,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{
        ParameterOrigin, SubagentCodeReviewInvocation, SubagentInvocation,
        SubagentInvocationSource, SubagentInvocationSourceParseError,
        SubagentInvocationValidationError, SubagentModelSource,
    };
    use crate::HarnessId;
    use crate::board::TaskId;
    use crate::ledger::ReasoningEffort;
    use crate::model_roles::ModelRole;

    #[test]
    fn invocation_source_round_trips() -> Result<(), SubagentInvocationSourceParseError> {
        for &source in SubagentInvocationSource::ALL {
            let parsed: SubagentInvocationSource = source.as_str().parse()?;
            assert_eq!(parsed, source);
            assert_eq!(source.to_string(), source.as_str());
        }
        assert!("unknown".parse::<SubagentInvocationSource>().is_err());
        Ok(())
    }

    #[test]
    fn validates_invocation_invariants() -> Result<(), Box<dyn std::error::Error>> {
        let base = SubagentInvocation {
            source_tool: SubagentInvocationSource::SubagentSpawn,
            raw_arguments_json: String::from(r#"{"role":"designer","prompt":"polish"}"#),
            harness: HarnessId::parse("cc")?,
            requested_model: Some(String::from(" claude-opus-4-6 ")),
            resolved_model: String::from(" claude-opus-4-6 "),
            model_source: SubagentModelSource::ExplicitOverride,
            reasoning_effort: ReasoningEffort::High,
            reasoning_effort_origin: ParameterOrigin::Explicit,
            skill_role: String::from(" designer "),
            skill_role_origin: ParameterOrigin::Explicit,
            actions: vec![
                String::from("design_ui"),
                String::from("design_drafts"),
                String::from("design_ui"),
            ],
            explicit_actions: vec![String::from("design_ui"), String::from("design_drafts")],
            workspace_subdir: String::from("./crates/web/"),
            workspace_subdir_origin: ParameterOrigin::Explicit,
            read_only: false,
            allow_nested_subagents: false,
            allow_nested_subagents_origin: ParameterOrigin::Explicit,
            scoped_task_id: Some(TaskId::new(373)),
            allowed_permissions: None,
            allowed_permissions_origin: ParameterOrigin::Defaulted,
            allowed_tracks: None,
            allowed_target_statuses: None,
            allowed_subtask_target_statuses: None,
            code_review: None,
        };
        let validated = base.validate()?;
        assert_eq!(validated.resolved_model, "claude-opus-4-6");
        assert_eq!(validated.skill_role, "designer");
        assert_eq!(validated.workspace_subdir, "crates/web");
        assert_eq!(validated.actions, vec!["design_drafts", "design_ui"]);

        let mut bad_json = base.clone();
        bad_json.raw_arguments_json = String::from("[]");
        assert_eq!(
            bad_json.validate(),
            Err(SubagentInvocationValidationError::InvalidRawArgumentsJson)
        );

        let mut missing_review = base.clone();
        missing_review.source_tool = SubagentInvocationSource::CodeReview;
        assert_eq!(
            missing_review.validate(),
            Err(SubagentInvocationValidationError::MissingCodeReviewMetadata)
        );

        let mut unexpected_review = base;
        unexpected_review.code_review = Some(SubagentCodeReviewInvocation {
            lens_id: String::from("correctness"),
            lens_title: String::from("Correctness"),
            base_ref: Some(String::from("main")),
            task_id: Some(TaskId::new(373)),
            task_id_origin: ParameterOrigin::Explicit,
            requested_lenses: None,
            author_model: None,
            author_model_origin: ParameterOrigin::Defaulted,
            focus: None,
            has_author_summary: false,
            has_previous_findings: false,
        });
        assert_eq!(
            unexpected_review.validate(),
            Err(SubagentInvocationValidationError::UnexpectedCodeReviewMetadata)
        );

        unexpected_review.source_tool = SubagentInvocationSource::CodeReview;
        unexpected_review.model_source = SubagentModelSource::RoleDefault(ModelRole::CodeReviewer);
        assert!(unexpected_review.validate().is_ok());
        Ok(())
    }
}
