// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use beamshift_contracts::llm::{CatalogModelMetadata, RequestKind, RequestUsage, WireFormat};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_ledger::projection::FoldedHistory;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::openrouter::routing::ProviderRoutingPreferences;
use crate::request_context::RequestContext;

#[derive(Debug)]
pub enum JsonSchemaError {
    InvalidJson(serde_json::Error),
    NotAnObject,
}

impl fmt::Display for JsonSchemaError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidJson(err) => write!(formatter, "invalid JSON schema: {err}"),
            Self::NotAnObject => formatter.write_str("JSON schema root must be a JSON object"),
        }
    }
}

impl Error for JsonSchemaError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidJson(err) => Some(err),
            Self::NotAnObject => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonSchema {
    canonical_json: String,
}

impl JsonSchema {
    pub fn parse_str(raw: &str) -> Result<Self, JsonSchemaError> {
        let parsed: serde_json::Value =
            serde_json::from_str(raw).map_err(JsonSchemaError::InvalidJson)?;
        if !parsed.is_object() {
            return Err(JsonSchemaError::NotAnObject);
        }
        let canonical_json =
            serde_json::to_string(&parsed).map_err(JsonSchemaError::InvalidJson)?;
        Ok(Self { canonical_json })
    }

    #[must_use]
    pub fn as_json_str(&self) -> &str {
        &self.canonical_json
    }

    pub(crate) fn to_raw_value(
        &self,
    ) -> Result<Box<serde_json::value::RawValue>, serde_json::Error> {
        serde_json::value::RawValue::from_string(self.canonical_json.clone())
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolDefinition {
    pub name: String,
    pub description: Option<String>,
    pub parameters: JsonSchema,
    pub strict: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StructuredOutputSpec {
    pub name: String,
    pub description: Option<String>,
    pub schema: JsonSchema,
    pub strict: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReasoningEncoding {
    EffortField,
    EnabledField,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReasoningRequestConfig {
    pub effort: Option<ReasoningEffort>,
    pub enabled: Option<bool>,
    pub encoding: ReasoningEncoding,
    pub echo_reasoning_details: bool,
}

impl Default for ReasoningRequestConfig {
    fn default() -> Self {
        Self {
            effort: None,
            enabled: None,
            encoding: ReasoningEncoding::EffortField,
            echo_reasoning_details: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ToolChoice {
    Auto,
    None,
    Required,
}

impl ToolChoice {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::None => "none",
            Self::Required => "required",
        }
    }
}

#[derive(Debug, Clone)]
pub struct LlmRequest {
    pub model: String,
    pub wire_format: WireFormat,
    pub request_kind: RequestKind,
    pub history: FoldedHistory,
    pub tools: Vec<ToolDefinition>,
    pub tool_choice: Option<ToolChoice>,
    pub response_format: Option<StructuredOutputSpec>,
    pub max_output_tokens: Option<u64>,
    pub temperature: Option<f32>,
    pub reasoning: Option<ReasoningRequestConfig>,
    pub provider_routing: Option<ProviderRoutingPreferences>,
    pub context: Option<RequestContext>,
    pub cancellation: CancellationToken,
}

impl LlmRequest {
    #[must_use]
    pub fn new(model: impl Into<String>, wire_format: WireFormat, history: FoldedHistory) -> Self {
        Self {
            model: model.into(),
            wire_format,
            request_kind: RequestKind::Chat,
            history,
            tools: Vec::new(),
            tool_choice: None,
            response_format: None,
            max_output_tokens: None,
            temperature: None,
            reasoning: None,
            provider_routing: None,
            context: None,
            cancellation: CancellationToken::new(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    Incomplete,
    Other { raw: String },
}

impl FinishReason {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Stop => "stop",
            Self::Length => "length",
            Self::ToolCalls => "tool_calls",
            Self::ContentFilter => "content_filter",
            Self::Incomplete => "incomplete",
            Self::Other { raw } => raw.as_str(),
        }
    }

    #[must_use]
    pub fn parse_wire(raw: &str) -> Self {
        match raw {
            "stop" | "completed" => Self::Stop,
            "length" | "max_output_tokens" | "max_tokens" => Self::Length,
            "tool_calls" | "function_call" => Self::ToolCalls,
            "content_filter" => Self::ContentFilter,
            "incomplete" => Self::Incomplete,
            other => Self::Other {
                raw: other.to_owned(),
            },
        }
    }
}

impl fmt::Display for FinishReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for FinishReason {
    type Err = std::convert::Infallible;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Ok(Self::parse_wire(raw))
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReasoningDelta {
    pub id: Option<String>,
    pub text: Option<String>,
    pub summary: Option<String>,
    pub encrypted: Option<String>,
    pub signature: Option<String>,
    pub scheme: Option<String>,
    pub output_position: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamEvent {
    TextDelta(String),
    RefusalDelta(String),
    ReasoningDelta(ReasoningDelta),
    ToolCall {
        call_id: String,
        name: String,
        arguments: String,
        output_position: Option<u32>,
    },
    ToolCallError {
        call_id: String,
        name: String,
        raw_arguments: String,
        reason: String,
    },
    Usage(RequestUsage),
    Finish {
        reason: FinishReason,
        response_id: Option<String>,
        usage: Option<RequestUsage>,
    },
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReasoningDescriptor {
    pub supported_efforts: Vec<ReasoningEffort>,
    pub default_effort: Option<ReasoningEffort>,
    pub supports_reasoning_details_echo: bool,
    pub supports_enabled_toggle: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredModel {
    pub id: String,
    pub display_name: Option<String>,
    pub owned_by: Option<String>,
    pub created: Option<i64>,
    pub metadata: CatalogModelMetadata,
    pub reasoning: Option<ReasoningDescriptor>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RawModelEntry {
    pub id: String,
    pub owned_by: Option<String>,
    pub created: Option<i64>,
    raw_json: String,
}

impl RawModelEntry {
    pub(crate) const fn new(
        id: String,
        owned_by: Option<String>,
        created: Option<i64>,
        raw_json: String,
    ) -> Self {
        Self {
            id,
            owned_by,
            created,
            raw_json,
        }
    }

    pub fn deserialize_raw<T: DeserializeOwned>(&self) -> Result<T, serde_json::Error> {
        serde_json::from_str(&self.raw_json)
    }

    #[must_use]
    pub(crate) fn raw_json(&self) -> &str {
        &self.raw_json
    }
}

pub trait ModelMetadataEnricher: Send + Sync {
    fn enrich(&self, raw: &RawModelEntry, model: &mut DiscoveredModel);
}

#[derive(Debug, Default, Clone, Copy)]
pub struct DefaultModelMetadataEnricher;

impl ModelMetadataEnricher for DefaultModelMetadataEnricher {
    fn enrich(&self, raw: &RawModelEntry, model: &mut DiscoveredModel) {
        tracing::trace!(raw_id = %raw.id, discovered_id = %model.id, "default model enricher");
    }
}
