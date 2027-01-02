// SPDX-License-Identifier: AGPL-3.0-only

mod accounting;
mod capabilities;
mod capability_resolution;
mod compaction;
#[cfg(test)]
mod hardening_tests;
mod modality;
mod money;
mod pricing;
#[cfg(test)]
mod tests;

use std::error::Error;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

pub use accounting::{
    ManualCompactionOutcomeDto, ManualCompactionRequest, ManualCompactionResponse,
    ModelSwitchTargetDto, SessionContextUsageDto, SessionCurrencySpendDto, SessionSpendDto,
};
pub use capabilities::{
    CapabilityFeature, CapabilityFeatureParseError, CapabilitySource, CapabilitySourceParseError,
    CapabilitySources, CatalogCapabilityRecord, DeclaredCapabilities, GenerationNeeds,
    LearnedCapabilityLimits, MessageTextLimit, ModelCapabilities, ModelSpecialization,
    ModelSpecializationParseError, ResolvedCapabilities, TextUnit, TextUnitParseError,
};
pub use capability_resolution::resolve_capabilities;
pub use compaction::{
    COMPACTION_SUMMARY_JSON_SCHEMA, COMPACTION_SUMMARY_SCHEMA_NAME, CompactionSummary,
};
pub use modality::{
    HealthEndpointCategory, HealthEndpointCategoryParseError, Modality, ModalityParseError,
    RequestKind, RequestKindParseError, WireFormat, WireFormatParseError, wire_format_for,
};
pub use money::{
    Currency, CurrencyParseError, MoneyAmount, PICOS_PER_MICRO, PICOS_PER_UNIT, PricingMathError,
};
pub use pricing::{
    LongContextPricing, ModelPricing, ReportedCost, RequestUsage, SpendTotals,
    calculate_request_spend,
};

pub const MAX_PROVIDER_INSTANCE_ID_LEN: usize = 64;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InvalidProviderInstanceId {
    Empty,
    TooLong { len: usize, max: usize },
    InvalidChar { ch: char },
}

impl fmt::Display for InvalidProviderInstanceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Empty => formatter.write_str("provider instance id must not be empty"),
            Self::TooLong { len, max } => {
                write!(
                    formatter,
                    "provider instance id length {len} exceeds maximum {max}"
                )
            }
            Self::InvalidChar { ch } => {
                write!(
                    formatter,
                    "invalid character in provider instance id: {ch:?}"
                )
            }
        }
    }
}

impl Error for InvalidProviderInstanceId {}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct ProviderInstanceId(String);

impl ProviderInstanceId {
    pub fn parse(raw: &str) -> Result<Self, InvalidProviderInstanceId> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(InvalidProviderInstanceId::Empty);
        }
        if trimmed.len() > MAX_PROVIDER_INSTANCE_ID_LEN {
            return Err(InvalidProviderInstanceId::TooLong {
                len: trimmed.len(),
                max: MAX_PROVIDER_INSTANCE_ID_LEN,
            });
        }
        for ch in trimmed.chars() {
            if !matches!(ch, 'a'..='z' | '0'..='9' | '-' | '_') {
                return Err(InvalidProviderInstanceId::InvalidChar { ch });
            }
        }
        Ok(Self(trimmed.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProviderInstanceId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl FromStr for ProviderInstanceId {
    type Err = InvalidProviderInstanceId;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)
    }
}

impl TryFrom<String> for ProviderInstanceId {
    type Error = InvalidProviderInstanceId;

    fn try_from(raw: String) -> Result<Self, Self::Error> {
        Self::parse(&raw)
    }
}

impl From<ProviderInstanceId> for String {
    fn from(id: ProviderInstanceId) -> Self {
        id.0
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProviderKindParseError {
    pub raw: String,
}

impl fmt::Display for ProviderKindParseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "unknown provider kind: {}", self.raw)
    }
}

impl Error for ProviderKindParseError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub enum ProviderKind {
    #[serde(rename = "openai_compatible")]
    OpenAiCompatible,
    #[serde(rename = "openrouter")]
    OpenRouter,
}

impl ProviderKind {
    pub const ALL: &'static [Self] = &[Self::OpenAiCompatible, Self::OpenRouter];

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::OpenAiCompatible => "openai_compatible",
            Self::OpenRouter => "openrouter",
        }
    }
}

impl fmt::Display for ProviderKind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl FromStr for ProviderKind {
    type Err = ProviderKindParseError;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        match raw {
            "openai_compatible" => Ok(Self::OpenAiCompatible),
            "openrouter" => Ok(Self::OpenRouter),
            other => Err(ProviderKindParseError {
                raw: other.to_owned(),
            }),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReasoningOriginError {
    EmptyProvider,
    EmptyModel,
}

impl fmt::Display for ReasoningOriginError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyProvider => {
                formatter.write_str("reasoning origin provider must not be empty")
            }
            Self::EmptyModel => formatter.write_str("reasoning origin model must not be empty"),
        }
    }
}

impl Error for ReasoningOriginError {}

#[derive(Deserialize)]
struct RawReasoningOrigin {
    provider: String,
    model: String,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "RawReasoningOrigin")]
pub struct ReasoningOrigin {
    provider: String,
    model: String,
}

impl TryFrom<RawReasoningOrigin> for ReasoningOrigin {
    type Error = ReasoningOriginError;

    fn try_from(raw: RawReasoningOrigin) -> Result<Self, Self::Error> {
        Self::try_new(raw.provider, raw.model)
    }
}

impl ReasoningOrigin {
    pub fn try_new(
        provider: impl Into<String>,
        model: impl Into<String>,
    ) -> Result<Self, ReasoningOriginError> {
        let provider_raw = provider.into();
        let provider = provider_raw.trim();
        if provider.is_empty() {
            return Err(ReasoningOriginError::EmptyProvider);
        }
        let model_raw = model.into();
        let model = model_raw.trim();
        if model.is_empty() {
            return Err(ReasoningOriginError::EmptyModel);
        }
        Ok(Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
        })
    }

    #[must_use]
    pub fn provider(&self) -> &str {
        &self.provider
    }

    #[must_use]
    pub fn model(&self) -> &str {
        &self.model
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CatalogModelMetadata {
    pub capability_source: CapabilitySource,
    pub capabilities: ModelCapabilities,
    pub pricing: Option<ModelPricing>,
}

impl Default for CatalogModelMetadata {
    fn default() -> Self {
        Self {
            capability_source: CapabilitySource::Inferred,
            capabilities: ModelCapabilities::default(),
            pricing: None,
        }
    }
}
