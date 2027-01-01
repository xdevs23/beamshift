// SPDX-License-Identifier: AGPL-3.0-only

mod fallback;

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
use std::str::FromStr;

use beamshift_contracts::{ModelRoleWire, normalize_custom_model_slug};

use crate::HarnessId;
use crate::ledger::ReasoningEffort;

pub use fallback::{
    FallbackFailureClass, RoleExecutionFailureKind, classify_provider_error_message,
    classify_role_execution_failure,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ModelRole {
    SessionOrchestrator,
    Implementer,
    LowLevelEngineering,
    CodeReviewer,
    Security,
    Designer,
    Copywriter,
    QuickMechanical,
    TitleGeneration,
}

impl ModelRole {
    pub const ALL: [Self; 9] = [
        Self::SessionOrchestrator,
        Self::Implementer,
        Self::LowLevelEngineering,
        Self::CodeReviewer,
        Self::Security,
        Self::Designer,
        Self::Copywriter,
        Self::QuickMechanical,
        Self::TitleGeneration,
    ];

    #[must_use]
    pub const fn as_wire(self) -> ModelRoleWire {
        match self {
            Self::SessionOrchestrator => ModelRoleWire::SessionOrchestrator,
            Self::Implementer => ModelRoleWire::Implementer,
            Self::LowLevelEngineering => ModelRoleWire::LowLevelEngineering,
            Self::CodeReviewer => ModelRoleWire::CodeReviewer,
            Self::Security => ModelRoleWire::Security,
            Self::Designer => ModelRoleWire::Designer,
            Self::Copywriter => ModelRoleWire::Copywriter,
            Self::QuickMechanical => ModelRoleWire::QuickMechanical,
            Self::TitleGeneration => ModelRoleWire::TitleGeneration,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        self.as_wire().as_str()
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        self.as_wire().display_name()
    }

    #[must_use]
    pub const fn description(self) -> &'static str {
        match self {
            Self::SessionOrchestrator => "Main conversation, architecture and delegation",
            Self::Implementer => "Scoped coding tasks in isolated worktrees",
            Self::LowLevelEngineering => {
                "Low-level implementation details only, never architecture, output reshaped by caller"
            }
            Self::CodeReviewer => "Parallel read-only code_review lenses",
            Self::Security => "Security audits, auth, crypto and safeguard-sensitive work",
            Self::Designer => "Visual design drafts and UI layout",
            Self::Copywriter => "Product and marketing text",
            Self::QuickMechanical => "Small targeted edits and mechanical fixes",
            Self::TitleGeneration => "Automatic and regenerated chat titles",
        }
    }

    #[must_use]
    pub const fn allows_same_as_conversation(self) -> bool {
        !matches!(self, Self::SessionOrchestrator)
    }

    #[must_use]
    pub const fn prefers_lowest_effort(self) -> bool {
        matches!(self, Self::QuickMechanical | Self::TitleGeneration)
    }
}

impl fmt::Display for ModelRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidModelRole {
    raw: String,
}

impl fmt::Display for InvalidModelRole {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown model role: {}", self.raw)
    }
}

impl Error for InvalidModelRole {}

impl FromStr for ModelRole {
    type Err = InvalidModelRole;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        match value {
            "session_orchestrator" => Ok(Self::SessionOrchestrator),
            "implementer" => Ok(Self::Implementer),
            "low_level_engineering" => Ok(Self::LowLevelEngineering),
            "code_reviewer" => Ok(Self::CodeReviewer),
            "security" => Ok(Self::Security),
            "designer" => Ok(Self::Designer),
            "copywriter" => Ok(Self::Copywriter),
            "quick_mechanical" => Ok(Self::QuickMechanical),
            "title_generation" => Ok(Self::TitleGeneration),
            other => Err(InvalidModelRole {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum RoleModelEntry {
    SameAsConversation,
    Specific {
        harness: HarnessId,
        model_id: String,
        reasoning_effort: ReasoningEffort,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRoleDefault {
    pub role: ModelRole,
    pub entries: Vec<RoleModelEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ModelRoleValidationError {
    EmptyEntries { role: ModelRole },
    SameAsConversationDisallowed { role: ModelRole },
    DuplicateEntry { role: ModelRole },
    InvalidModelId { role: ModelRole },
}

impl fmt::Display for ModelRoleValidationError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyEntries { role } => {
                write!(
                    formatter,
                    "role {} must define at least one model entry",
                    role.as_str()
                )
            }
            Self::SameAsConversationDisallowed { role } => {
                write!(
                    formatter,
                    "role {} cannot use same_as_conversation",
                    role.as_str()
                )
            }
            Self::DuplicateEntry { role } => {
                write!(
                    formatter,
                    "role {} contains duplicate model entries",
                    role.as_str()
                )
            }
            Self::InvalidModelId { role } => {
                write!(
                    formatter,
                    "role {} contains an invalid model identifier",
                    role.as_str()
                )
            }
        }
    }
}

impl Error for ModelRoleValidationError {}

pub fn validate_role_entries(
    role: ModelRole,
    entries: &[RoleModelEntry],
) -> Result<Vec<RoleModelEntry>, ModelRoleValidationError> {
    if entries.is_empty() {
        return Err(ModelRoleValidationError::EmptyEntries { role });
    }
    let mut normalized = Vec::with_capacity(entries.len());
    let mut seen_same = false;
    let mut seen_specific: HashSet<(HarnessId, String)> = HashSet::with_capacity(entries.len());

    for entry in entries {
        match entry {
            RoleModelEntry::SameAsConversation => {
                if !role.allows_same_as_conversation() {
                    return Err(ModelRoleValidationError::SameAsConversationDisallowed { role });
                }
                if seen_same {
                    return Err(ModelRoleValidationError::DuplicateEntry { role });
                }
                seen_same = true;
                normalized.push(RoleModelEntry::SameAsConversation);
            }
            RoleModelEntry::Specific {
                harness,
                model_id,
                reasoning_effort,
            } => {
                let Some(slug) = normalize_custom_model_slug(model_id) else {
                    return Err(ModelRoleValidationError::InvalidModelId { role });
                };
                let key = (harness.clone(), slug.to_owned());
                if !seen_specific.insert(key.clone()) {
                    return Err(ModelRoleValidationError::DuplicateEntry { role });
                }
                normalized.push(RoleModelEntry::Specific {
                    harness: key.0,
                    model_id: key.1,
                    reasoning_effort: *reasoning_effort,
                });
            }
        }
    }
    Ok(normalized)
}

pub trait ModelRolesStore: Send + Sync {
    type Error: Error + Send + Sync + 'static;

    fn list_model_role_defaults(&self) -> Result<Vec<ModelRoleDefault>, Self::Error>;

    fn get_model_role_default(
        &self,
        role: ModelRole,
    ) -> Result<Option<Vec<RoleModelEntry>>, Self::Error>;

    fn set_model_role_default(
        &self,
        role: ModelRole,
        entries: &[RoleModelEntry],
    ) -> Result<(), Self::Error>;
}

#[cfg(test)]
mod tests;
