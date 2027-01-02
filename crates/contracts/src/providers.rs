// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use serde::{Deserialize, Serialize};

use crate::llm::{DeclaredCapabilities, ProviderInstanceId, ProviderKind, WireFormat};

const fn default_enabled_true() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHeaderDto {
    pub name: String,
    pub value: String,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderHealthStatusWire {
    #[default]
    Healthy,
    AuthError,
    QuotaExceeded,
    ConnectivityError,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderEndpointCapability {
    Chat,
    Responses,
    Decisions,
    Cost,
    ReasoningDetails,
    ProviderRouting,
    RichModelCatalog,
    #[serde(other)]
    Unknown,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderDiscoveredCapabilitiesDto {
    #[serde(default)]
    pub capabilities: BTreeSet<ProviderEndpointCapability>,
}

impl ProviderDiscoveredCapabilitiesDto {
    #[must_use]
    pub fn supports(&self, cap: ProviderEndpointCapability) -> bool {
        self.capabilities.contains(&cap)
    }

    #[must_use]
    pub fn has_chat(&self) -> bool {
        self.supports(ProviderEndpointCapability::Chat)
    }

    #[must_use]
    pub fn has_responses(&self) -> bool {
        self.supports(ProviderEndpointCapability::Responses)
    }

    #[must_use]
    pub fn has_decisions(&self) -> bool {
        self.supports(ProviderEndpointCapability::Decisions)
    }

    #[must_use]
    pub fn has_cost(&self) -> bool {
        self.supports(ProviderEndpointCapability::Cost)
    }

    #[must_use]
    pub fn has_reasoning_details(&self) -> bool {
        self.supports(ProviderEndpointCapability::ReasoningDetails)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderInstanceSummaryDto {
    pub id: ProviderInstanceId,
    pub kind: ProviderKind,
    pub display_name: String,
    pub base_url: String,
    pub enabled: bool,
    pub has_api_key: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub api_key_preview: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_wire_format: Option<WireFormat>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub custom_headers: Vec<ProviderHeaderDto>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub declared_capabilities: Option<DeclaredCapabilities>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub discovered_capabilities: Option<ProviderDiscoveredCapabilitiesDto>,
    #[serde(default)]
    pub model_count: usize,
    #[serde(default)]
    pub health_status: ProviderHealthStatusWire,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub health_message: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProvidersSettingsResponse {
    pub providers: Vec<ProviderInstanceSummaryDto>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreateProviderInstanceRequest {
    #[serde(default)]
    pub id: Option<String>,
    pub kind: ProviderKind,
    pub display_name: String,
    pub base_url: String,
    #[serde(default = "default_enabled_true")]
    pub enabled: bool,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub default_wire_format: Option<WireFormat>,
    #[serde(default)]
    pub custom_headers: Vec<ProviderHeaderDto>,
    #[serde(default)]
    pub declared_capabilities: Option<DeclaredCapabilities>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct UpdateProviderInstanceRequest {
    #[serde(default)]
    pub display_name: Option<String>,
    #[serde(default)]
    pub base_url: Option<String>,
    #[serde(default)]
    pub enabled: Option<bool>,
    #[serde(default)]
    pub api_key: Option<String>,
    #[serde(default)]
    pub clear_api_key: bool,
    #[serde(default)]
    pub default_wire_format: Option<Option<WireFormat>>,
    #[serde(default)]
    pub custom_headers: Option<Vec<ProviderHeaderDto>>,
    #[serde(default)]
    pub declared_capabilities: Option<Option<DeclaredCapabilities>>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderActionResponse {
    pub provider: ProviderInstanceSummaryDto,
    pub discovered_capabilities: ProviderDiscoveredCapabilitiesDto,
    pub model_count: usize,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use super::{
        CreateProviderInstanceRequest, ProviderActionResponse, ProviderDiscoveredCapabilitiesDto,
        ProviderEndpointCapability, ProviderHeaderDto, ProviderHealthStatusWire,
        ProviderInstanceSummaryDto, ProvidersSettingsResponse, UpdateProviderInstanceRequest,
    };
    use crate::llm::{ProviderInstanceId, ProviderKind, WireFormat};

    #[test]
    fn provider_dtos_round_trip_and_handle_defaults() -> Result<(), Box<dyn std::error::Error>> {
        let id = ProviderInstanceId::parse("openrouter-main")?;
        let summary = ProviderInstanceSummaryDto {
            id,
            kind: ProviderKind::OpenRouter,
            display_name: String::from("OpenRouter"),
            base_url: String::from("https://openrouter.ai/api/v1"),
            enabled: true,
            has_api_key: true,
            api_key_preview: Some(String::from("sk-...abcd")),
            default_wire_format: Some(WireFormat::Responses),
            custom_headers: vec![ProviderHeaderDto {
                name: String::from("X-Title"),
                value: String::from("Beamshift"),
            }],
            declared_capabilities: None,
            discovered_capabilities: Some(ProviderDiscoveredCapabilitiesDto {
                capabilities: BTreeSet::from([
                    ProviderEndpointCapability::Chat,
                    ProviderEndpointCapability::Responses,
                    ProviderEndpointCapability::Decisions,
                    ProviderEndpointCapability::Cost,
                    ProviderEndpointCapability::ReasoningDetails,
                    ProviderEndpointCapability::ProviderRouting,
                    ProviderEndpointCapability::RichModelCatalog,
                ]),
            }),
            model_count: 142,
            health_status: ProviderHealthStatusWire::Healthy,
            health_message: None,
        };
        let list = ProvidersSettingsResponse {
            providers: vec![summary.clone()],
        };
        let encoded = serde_json::to_string(&list)?;
        let decoded: ProvidersSettingsResponse = serde_json::from_str(&encoded)?;
        assert_eq!(decoded, list);

        let create: CreateProviderInstanceRequest = serde_json::from_str(
            r#"{
                "kind": "openrouter",
                "display_name": "OpenRouter",
                "base_url": "https://openrouter.ai/api/v1"
            }"#,
        )?;
        assert!(create.enabled);
        assert!(create.api_key.is_none());

        let patch: UpdateProviderInstanceRequest = serde_json::from_str(r#"{"enabled": false}"#)?;
        assert_eq!(patch.enabled, Some(false));
        assert!(!patch.clear_api_key);

        let action = ProviderActionResponse {
            provider: summary,
            discovered_capabilities: ProviderDiscoveredCapabilitiesDto {
                capabilities: BTreeSet::from([
                    ProviderEndpointCapability::Chat,
                    ProviderEndpointCapability::Responses,
                    ProviderEndpointCapability::Cost,
                    ProviderEndpointCapability::RichModelCatalog,
                ]),
            },
            model_count: 142,
            message: String::from("Discovered 142 models"),
        };
        let action_json = serde_json::to_string(&action)?;
        assert_eq!(
            serde_json::from_str::<ProviderActionResponse>(&action_json)?,
            action
        );

        let unknown_health: ProviderHealthStatusWire = serde_json::from_str(r#""future_state""#)?;
        assert_eq!(unknown_health, ProviderHealthStatusWire::Unknown);
        Ok(())
    }
}
