// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::llm::{DeclaredCapabilities, ProviderInstanceId, ProviderKind, WireFormat};

const fn default_enabled_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum NullablePatch<T> {
    #[default]
    Unchanged,
    Clear,
    Set(T),
}

impl<T> NullablePatch<T> {
    #[must_use]
    pub const fn is_unchanged(&self) -> bool {
        matches!(self, Self::Unchanged)
    }

    #[must_use]
    pub fn from_option(value: Option<T>) -> Self {
        match value {
            Some(inner) => Self::Set(inner),
            None => Self::Clear,
        }
    }
}

impl<T: Serialize> Serialize for NullablePatch<T> {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        match self {
            Self::Unchanged | Self::Clear => serializer.serialize_none(),
            Self::Set(value) => serializer.serialize_some(value),
        }
    }
}

impl<'de, T: Deserialize<'de>> Deserialize<'de> for NullablePatch<T> {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        match Option::<T>::deserialize(deserializer)? {
            Some(value) => Ok(Self::Set(value)),
            None => Ok(Self::Clear),
        }
    }
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHeaderDto {
    pub name: String,
    pub value: String,
}

impl fmt::Debug for ProviderHeaderDto {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderHeaderDto")
            .field("name", &self.name)
            .field("value", &"[REDACTED]")
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHeaderSummaryDto {
    pub name: String,
    pub value_preview: String,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderHeaderPatchDto {
    pub name: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub value: Option<String>,
}

impl fmt::Debug for ProviderHeaderPatchDto {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ProviderHeaderPatchDto")
            .field("name", &self.name)
            .field("value", &self.value.as_ref().map(|_| "[REDACTED]"))
            .finish()
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProviderHealthStatusWire {
    Healthy,
    AuthError,
    QuotaExceeded,
    ConnectivityError,
    #[default]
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
    pub custom_headers: Vec<ProviderHeaderSummaryDto>,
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

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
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

impl fmt::Debug for CreateProviderInstanceRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("CreateProviderInstanceRequest")
            .field("id", &self.id)
            .field("kind", &self.kind)
            .field("display_name", &self.display_name)
            .field("base_url", &self.base_url)
            .field("enabled", &self.enabled)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("default_wire_format", &self.default_wire_format)
            .field("custom_headers", &self.custom_headers)
            .field("declared_capabilities", &self.declared_capabilities)
            .finish()
    }
}

#[derive(Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    #[serde(default, skip_serializing_if = "NullablePatch::is_unchanged")]
    pub default_wire_format: NullablePatch<WireFormat>,
    #[serde(default)]
    pub custom_headers: Option<Vec<ProviderHeaderPatchDto>>,
    #[serde(default, skip_serializing_if = "NullablePatch::is_unchanged")]
    pub declared_capabilities: NullablePatch<DeclaredCapabilities>,
}

impl fmt::Debug for UpdateProviderInstanceRequest {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("UpdateProviderInstanceRequest")
            .field("display_name", &self.display_name)
            .field("base_url", &self.base_url)
            .field("enabled", &self.enabled)
            .field("api_key", &self.api_key.as_ref().map(|_| "[REDACTED]"))
            .field("clear_api_key", &self.clear_api_key)
            .field("default_wire_format", &self.default_wire_format)
            .field("custom_headers", &self.custom_headers)
            .field("declared_capabilities", &self.declared_capabilities)
            .finish()
    }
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
        CreateProviderInstanceRequest, NullablePatch, ProviderActionResponse,
        ProviderDiscoveredCapabilitiesDto, ProviderEndpointCapability, ProviderHeaderDto,
        ProviderHeaderPatchDto, ProviderHeaderSummaryDto, ProviderHealthStatusWire,
        ProviderInstanceSummaryDto, ProvidersSettingsResponse, UpdateProviderInstanceRequest,
    };
    use crate::llm::{DeclaredCapabilities, ProviderInstanceId, ProviderKind, WireFormat};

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
            custom_headers: vec![ProviderHeaderSummaryDto {
                name: String::from("X-Title"),
                value_preview: String::from("****"),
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
        assert_eq!(
            ProviderHealthStatusWire::default(),
            ProviderHealthStatusWire::Unknown
        );
        Ok(())
    }

    #[test]
    fn update_provider_nullable_patch_distinguishes_absent_null_and_value()
    -> Result<(), Box<dyn std::error::Error>> {
        let absent: UpdateProviderInstanceRequest = serde_json::from_str(r#"{"enabled":true}"#)?;
        assert_eq!(absent.default_wire_format, NullablePatch::Unchanged);
        assert_eq!(absent.declared_capabilities, NullablePatch::Unchanged);

        let cleared: UpdateProviderInstanceRequest =
            serde_json::from_str(r#"{"default_wire_format":null,"declared_capabilities":null}"#)?;
        assert_eq!(cleared.default_wire_format, NullablePatch::Clear);
        assert_eq!(cleared.declared_capabilities, NullablePatch::Clear);
        let reencoded = serde_json::to_string(&cleared)?;
        let redecoded: UpdateProviderInstanceRequest = serde_json::from_str(&reencoded)?;
        assert_eq!(redecoded.default_wire_format, NullablePatch::Clear);
        assert_eq!(redecoded.declared_capabilities, NullablePatch::Clear);

        let with_values = UpdateProviderInstanceRequest {
            default_wire_format: NullablePatch::Set(WireFormat::Responses),
            declared_capabilities: NullablePatch::Set(DeclaredCapabilities {
                context_window: Some(128_000),
                ..DeclaredCapabilities::default()
            }),
            ..UpdateProviderInstanceRequest::default()
        };
        let encoded_values = serde_json::to_string(&with_values)?;
        let decoded_values: UpdateProviderInstanceRequest = serde_json::from_str(&encoded_values)?;
        assert_eq!(
            decoded_values.default_wire_format,
            NullablePatch::Set(WireFormat::Responses)
        );
        assert!(matches!(
            decoded_values.declared_capabilities,
            NullablePatch::Set(ref caps) if caps.context_window == Some(128_000)
        ));
        Ok(())
    }

    #[test]
    fn provider_request_debug_redacts_secrets_and_header_values() {
        let create = CreateProviderInstanceRequest {
            id: None,
            kind: ProviderKind::OpenRouter,
            display_name: String::from("OR"),
            base_url: String::from("https://openrouter.ai/api/v1"),
            enabled: true,
            api_key: Some(String::from("sk-or-super-secret-999")),
            default_wire_format: None,
            custom_headers: vec![ProviderHeaderDto {
                name: String::from("X-Custom-Token"),
                value: String::from("header-secret-777"),
            }],
            declared_capabilities: None,
        };
        let create_dbg = format!("{create:?}");
        assert!(!create_dbg.contains("sk-or-super-secret-999"));
        assert!(!create_dbg.contains("header-secret-777"));
        assert!(create_dbg.contains("[REDACTED]"));

        let update = UpdateProviderInstanceRequest {
            api_key: Some(String::from("sk-or-rotated-secret-888")),
            custom_headers: Some(vec![
                ProviderHeaderPatchDto {
                    name: String::from("X-Keep"),
                    value: None,
                },
                ProviderHeaderPatchDto {
                    name: String::from("X-New"),
                    value: Some(String::from("header-patch-secret-666")),
                },
            ]),
            ..UpdateProviderInstanceRequest::default()
        };
        let update_dbg = format!("{update:?}");
        assert!(!update_dbg.contains("sk-or-rotated-secret-888"));
        assert!(!update_dbg.contains("header-patch-secret-666"));
        assert!(update_dbg.contains("[REDACTED]"));
    }
}
