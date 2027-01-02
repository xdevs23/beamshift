// SPDX-License-Identifier: AGPL-3.0-only

mod provider;
#[cfg(test)]
mod tests;

pub use beamshift_contracts::llm::{
    COMPACTION_SUMMARY_JSON_SCHEMA, COMPACTION_SUMMARY_SCHEMA_NAME, CapabilityFeature,
    CapabilityFeatureParseError, CapabilitySource, CapabilitySourceParseError, CapabilitySources,
    CatalogCapabilityRecord, CatalogModelMetadata, CompactionSummary, Currency, CurrencyParseError,
    DeclaredCapabilities, GenerationNeeds, HealthEndpointCategory,
    HealthEndpointCategoryParseError, InvalidProviderInstanceId, LearnedCapabilityLimits,
    LongContextPricing, MAX_PROVIDER_INSTANCE_ID_LEN, ManualCompactionOutcomeDto,
    ManualCompactionRequest, ManualCompactionResponse, MessageTextLimit, Modality,
    ModalityParseError, ModelCapabilities, ModelPricing, ModelSpecialization,
    ModelSpecializationParseError, MoneyAmount, PICOS_PER_MICRO, PICOS_PER_UNIT, PricingMathError,
    ProviderInstanceId, ProviderKind, ProviderKindParseError, ReasoningOrigin,
    ReasoningOriginError, ReportedCost, RequestKind, RequestKindParseError, RequestUsage,
    ResolvedCapabilities, SessionContextUsageDto, SessionCurrencySpendDto, SessionSpendDto,
    SpendTotals, TextUnit, TextUnitParseError, WireFormat, WireFormatParseError,
    calculate_request_spend, resolve_capabilities, wire_format_for,
};
pub use provider::{
    NewProviderInstance, NormalizedBaseUrl, ProviderConfigError, ProviderHeader,
    ProviderInstanceConfig, ProviderInstanceRecord, ProviderInstanceStore, SecretString,
};
