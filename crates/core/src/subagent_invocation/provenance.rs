// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use crate::model_roles::ModelRole;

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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum ParameterProvenance {
    Explicit,
    #[default]
    Defaulted,
    EnforcedReadOnly,
    OverriddenReadOnly,
}

impl ParameterProvenance {
    pub const ALL: &'static [Self] = &[
        Self::Explicit,
        Self::Defaulted,
        Self::EnforcedReadOnly,
        Self::OverriddenReadOnly,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::Defaulted => "defaulted",
            Self::EnforcedReadOnly => "enforced_read_only",
            Self::OverriddenReadOnly => "overridden_read_only",
        }
    }
}

impl fmt::Display for ParameterProvenance {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParameterProvenanceParseError {
    pub raw: String,
}

impl fmt::Display for ParameterProvenanceParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown parameter provenance: {}", self.raw)
    }
}

impl Error for ParameterProvenanceParseError {}

impl FromStr for ParameterProvenance {
    type Err = ParameterProvenanceParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "explicit" => Ok(Self::Explicit),
            "defaulted" => Ok(Self::Defaulted),
            "enforced_read_only" => Ok(Self::EnforcedReadOnly),
            "overridden_read_only" => Ok(Self::OverriddenReadOnly),
            other => Err(ParameterProvenanceParseError {
                raw: other.to_owned(),
            }),
        }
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

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum SubagentEffortSource {
    ExplicitOverride,
    AdjustedForModel,
    RoleDefault,
    InheritedFromParent,
    #[default]
    ModelDefault,
}

impl SubagentEffortSource {
    pub const ALL: &'static [Self] = &[
        Self::ExplicitOverride,
        Self::AdjustedForModel,
        Self::RoleDefault,
        Self::InheritedFromParent,
        Self::ModelDefault,
    ];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ExplicitOverride => "explicit_override",
            Self::AdjustedForModel => "adjusted_for_model",
            Self::RoleDefault => "role_default",
            Self::InheritedFromParent => "inherited_from_parent",
            Self::ModelDefault => "model_default",
        }
    }
}

impl fmt::Display for SubagentEffortSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SubagentEffortSourceParseError {
    pub raw: String,
}

impl fmt::Display for SubagentEffortSourceParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown subagent effort source: {}", self.raw)
    }
}

impl Error for SubagentEffortSourceParseError {}

impl FromStr for SubagentEffortSource {
    type Err = SubagentEffortSourceParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "explicit_override" => Ok(Self::ExplicitOverride),
            "adjusted_for_model" => Ok(Self::AdjustedForModel),
            "role_default" => Ok(Self::RoleDefault),
            "inherited_from_parent" => Ok(Self::InheritedFromParent),
            "model_default" => Ok(Self::ModelDefault),
            other => Err(SubagentEffortSourceParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CodeReviewTaskSource {
    Explicit,
    ActiveClaim,
    ParentScopedTask,
}

impl CodeReviewTaskSource {
    pub const ALL: &'static [Self] = &[Self::Explicit, Self::ActiveClaim, Self::ParentScopedTask];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Explicit => "explicit",
            Self::ActiveClaim => "active_claim",
            Self::ParentScopedTask => "parent_scoped_task",
        }
    }
}

impl fmt::Display for CodeReviewTaskSource {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CodeReviewTaskSourceParseError {
    pub raw: String,
}

impl fmt::Display for CodeReviewTaskSourceParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown code review task source: {}", self.raw)
    }
}

impl Error for CodeReviewTaskSourceParseError {}

impl FromStr for CodeReviewTaskSource {
    type Err = CodeReviewTaskSourceParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "explicit" => Ok(Self::Explicit),
            "active_claim" => Ok(Self::ActiveClaim),
            "parent_scoped_task" => Ok(Self::ParentScopedTask),
            other => Err(CodeReviewTaskSourceParseError {
                raw: other.to_owned(),
            }),
        }
    }
}
