// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::harness::HarnessId;
use crate::llm::GenerationNeeds;
use crate::manager::ReasoningEffortLevel;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelRoleWire {
    SessionOrchestrator,
    Implementer,
    LowLevelEngineering,
    CodeReviewer,
    Security,
    Designer,
    Copywriter,
    QuickMechanical,
    TitleGeneration,
    #[serde(other)]
    Unknown,
}

impl ModelRoleWire {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::SessionOrchestrator => "session_orchestrator",
            Self::Implementer => "implementer",
            Self::LowLevelEngineering => "low_level_engineering",
            Self::CodeReviewer => "code_reviewer",
            Self::Security => "security",
            Self::Designer => "designer",
            Self::Copywriter => "copywriter",
            Self::QuickMechanical => "quick_mechanical",
            Self::TitleGeneration => "title_generation",
            Self::Unknown => "unknown",
        }
    }

    #[must_use]
    pub const fn display_name(self) -> &'static str {
        match self {
            Self::SessionOrchestrator => "Session / Orchestrator",
            Self::Implementer => "Implementer",
            Self::LowLevelEngineering => "Advanced/Low-Level Engineering",
            Self::CodeReviewer => "Code Reviewer",
            Self::Security => "Security",
            Self::Designer => "Designer",
            Self::Copywriter => "Copywriter",
            Self::QuickMechanical => "Quick / Mechanical",
            Self::TitleGeneration => "Title generation",
            Self::Unknown => "Role",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RoleModelEntryWire {
    SameAsConversation,
    Specific {
        harness: HarnessId,
        model_id: String,
        reasoning_effort: ReasoningEffortLevel,
    },
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelRoleDefaultDto {
    pub role: ModelRoleWire,
    pub label: String,
    pub description: String,
    pub allow_same_as_conversation: bool,
    #[serde(default)]
    pub prefers_lowest_effort: bool,
    #[serde(default)]
    pub generation_needs: GenerationNeeds,
    pub entries: Vec<RoleModelEntryWire>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateModelRoleDefaultRequest {
    pub entries: Vec<RoleModelEntryWire>,
}

#[cfg(test)]
mod tests {
    use super::{
        ModelRoleDefaultDto, ModelRoleWire, RoleModelEntryWire, UpdateModelRoleDefaultRequest,
    };
    use crate::{HarnessId, ReasoningEffortLevel};

    #[test]
    fn model_role_wire_dtos_round_trip_and_handle_unknowns()
    -> Result<(), Box<dyn std::error::Error>> {
        let harness = HarnessId::parse("harness-a")?;
        let dto = ModelRoleDefaultDto {
            role: ModelRoleWire::TitleGeneration,
            label: String::from("Title generation"),
            description: String::from("Automatic and regenerated chat titles"),
            allow_same_as_conversation: true,
            prefers_lowest_effort: true,
            generation_needs: crate::role_generation_needs(ModelRoleWire::TitleGeneration),
            entries: vec![
                RoleModelEntryWire::SameAsConversation,
                RoleModelEntryWire::Specific {
                    harness: harness.clone(),
                    model_id: String::from("model-alpha"),
                    reasoning_effort: ReasoningEffortLevel::Low,
                },
            ],
        };
        let encoded = serde_json::to_string(&dto)?;
        let decoded: ModelRoleDefaultDto = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, dto);

        let request = UpdateModelRoleDefaultRequest {
            entries: vec![RoleModelEntryWire::Specific {
                harness,
                model_id: String::from("model-alpha"),
                reasoning_effort: ReasoningEffortLevel::High,
            }],
        };
        let req_encoded = serde_json::to_string(&request)?;
        assert_eq!(
            serde_json::from_str::<UpdateModelRoleDefaultRequest>(&req_encoded)?,
            request
        );

        let security_role: ModelRoleWire = serde_json::from_str("\"security\"")?;
        assert_eq!(security_role, ModelRoleWire::Security);
        assert_eq!(security_role.as_str(), "security");
        assert_eq!(serde_json::to_string(&security_role)?, "\"security\"");

        let low_level_role: ModelRoleWire = serde_json::from_str("\"low_level_engineering\"")?;
        assert_eq!(low_level_role, ModelRoleWire::LowLevelEngineering);
        assert_eq!(low_level_role.as_str(), "low_level_engineering");
        assert_eq!(
            low_level_role.display_name(),
            "Advanced/Low-Level Engineering"
        );
        assert_eq!(
            serde_json::to_string(&low_level_role)?,
            "\"low_level_engineering\""
        );

        let unknown_role: ModelRoleWire = serde_json::from_str("\"future_role\"")?;
        assert_eq!(unknown_role, ModelRoleWire::Unknown);

        let unknown_entry: RoleModelEntryWire = serde_json::from_str(r#"{"kind":"future_entry"}"#)?;
        assert_eq!(unknown_entry, RoleModelEntryWire::Unknown);
        Ok(())
    }
}
