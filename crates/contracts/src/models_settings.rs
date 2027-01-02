// SPDX-License-Identifier: AGPL-3.0-only

use serde::{Deserialize, Serialize};

use crate::harness::HarnessId;
use crate::llm::ProviderInstanceId;
use crate::manager::{ModelDiscoveryStatusDto, ReasoningEffortLevel};
use crate::model_capabilities::{ModelCapabilitiesDto, ModelPricingSummaryDto};
use crate::model_roles::ModelRoleDefaultDto;

const fn default_enabled_true() -> bool {
    true
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ModelEntrySourceWire {
    Discovered,
    Custom,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelsSettingsHarnessDto {
    pub id: HarnessId,
    pub display_name: String,
    pub short_label: String,
    pub allowed: bool,
    #[serde(default)]
    pub is_native_provider: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CuratedModelEntryDto {
    pub harness: HarnessId,
    pub id: String,
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovered_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_name_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context_override: Option<String>,
    pub default_effort: ReasoningEffortLevel,
    pub supported_efforts: Vec<ReasoningEffortLevel>,
    pub source: ModelEntrySourceWire,
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub enabled_override: Option<bool>,
    pub has_override: bool,
    #[serde(default)]
    pub undiscovered: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub capabilities: Option<ModelCapabilitiesDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pricing: Option<ModelPricingSummaryDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provider_instance_id: Option<ProviderInstanceId>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ModelsSettingsResponse {
    pub enforce_allowlist: bool,
    pub harnesses: Vec<ModelsSettingsHarnessDto>,
    pub models: Vec<CuratedModelEntryDto>,
    #[serde(default)]
    pub role_defaults: Vec<ModelRoleDefaultDto>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discovering_harnesses: Vec<HarnessId>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub discovery_statuses: Vec<ModelDiscoveryStatusDto>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateModelsPolicyRequest {
    pub enforce_allowlist: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateDiscoveredModelRequest {
    pub harness: HarnessId,
    pub model_id: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub display_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteDiscoveredModelOverrideRequest {
    pub harness: HarnessId,
    pub model_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpsertCustomModelRequest {
    pub harness: HarnessId,
    pub model_id: String,
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
    pub default_effort: ReasoningEffortLevel,
    pub supported_efforts: Vec<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateCustomModelRequest {
    pub harness: HarnessId,
    pub model_id: String,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub provider: Option<String>,
    #[serde(default)]
    pub context: Option<String>,
    pub default_effort: ReasoningEffortLevel,
    pub supported_efforts: Vec<ReasoningEffortLevel>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeleteCustomModelRequest {
    pub harness: HarnessId,
    pub model_id: String,
}

#[cfg(test)]
mod tests {
    use super::{
        CuratedModelEntryDto, DeleteCustomModelRequest, DeleteDiscoveredModelOverrideRequest,
        ModelEntrySourceWire, ModelsSettingsHarnessDto, ModelsSettingsResponse,
        UpdateCustomModelRequest, UpdateDiscoveredModelRequest, UpdateModelsPolicyRequest,
        UpsertCustomModelRequest,
    };
    use crate::{HarnessId, ReasoningEffortLevel};

    #[test]
    fn models_settings_wire_dtos_round_trip() -> Result<(), Box<dyn std::error::Error>> {
        let pi = HarnessId::parse("pi")?;
        let response = ModelsSettingsResponse {
            enforce_allowlist: true,
            harnesses: vec![ModelsSettingsHarnessDto {
                id: pi.clone(),
                display_name: String::from("Pi"),
                short_label: String::from("Pi"),
                allowed: true,
                is_native_provider: false,
            }],
            models: vec![CuratedModelEntryDto {
                harness: pi.clone(),
                id: String::from("openai/gpt-5"),
                name: String::from("GPT-5"),
                discovered_name: None,
                display_name_override: Some(String::from("GPT-5")),
                provider: Some(String::from("openai")),
                context: Some(String::from("1M")),
                provider_override: Some(String::from("openai")),
                context_override: Some(String::from("1M")),
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High],
                source: ModelEntrySourceWire::Custom,
                enabled: true,
                enabled_override: Some(true),
                has_override: true,
                undiscovered: false,
                capabilities: None,
                pricing: None,
                provider_instance_id: None,
            }],
            role_defaults: Vec::new(),
            discovering_harnesses: vec![pi.clone()],
            discovery_statuses: vec![crate::ModelDiscoveryStatusDto {
                stage: crate::ModelDiscoveryStage::FetchingModels,
                harnesses: vec![pi.clone()],
                nix: None,
                progress_bps: crate::ModelDiscoveryStage::FetchingModels.progress_bps(),
            }],
        };
        let encoded = serde_json::to_string(&response)?;
        let decoded: ModelsSettingsResponse = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, response);

        let policy = UpdateModelsPolicyRequest {
            enforce_allowlist: true,
        };
        assert_eq!(
            serde_json::from_str::<UpdateModelsPolicyRequest>(&serde_json::to_string(&policy)?)?,
            policy
        );

        let discovered = UpdateDiscoveredModelRequest {
            harness: pi.clone(),
            model_id: String::from("pi-fast"),
            enabled: None,
            display_name: Some(String::from("Fast")),
        };
        assert_eq!(
            serde_json::from_str::<UpdateDiscoveredModelRequest>(&serde_json::to_string(
                &discovered
            )?)?,
            discovered
        );

        let delete_discovered = DeleteDiscoveredModelOverrideRequest {
            harness: pi.clone(),
            model_id: String::from("pi-fast"),
        };
        assert_eq!(
            serde_json::from_str::<DeleteDiscoveredModelOverrideRequest>(&serde_json::to_string(
                &delete_discovered
            )?)?,
            delete_discovered
        );

        let custom: UpsertCustomModelRequest = serde_json::from_str(
            r#"{
                "harness": "pi",
                "model_id": "openai/gpt-5",
                "default_effort": "medium",
                "supported_efforts": ["low", "medium"]
            }"#,
        )?;
        assert!(custom.enabled);
        assert_eq!(custom.harness, pi);

        let patch_custom: UpdateCustomModelRequest = serde_json::from_str(
            r#"{
                "harness": "pi",
                "model_id": "openai/gpt-5",
                "default_effort": "medium",
                "supported_efforts": ["low", "medium"]
            }"#,
        )?;
        assert_eq!(patch_custom.enabled, None);

        let delete_req = DeleteCustomModelRequest {
            harness: pi,
            model_id: String::from("openai/gpt-5"),
        };
        assert_eq!(
            serde_json::from_str::<DeleteCustomModelRequest>(&serde_json::to_string(&delete_req)?)?,
            delete_req
        );
        Ok(())
    }
}
