// SPDX-License-Identifier: AGPL-3.0-only

pub mod autodiscovery;
pub mod capabilities;
mod model_schema;
pub mod models_enricher;
pub mod pricing;
pub mod routing;

use std::sync::Arc;

use crate::error::LlmError;
use crate::health::ProviderHealthTracker;
use crate::provider::{ProviderWire, ProviderWireConfig};
use crate::refusals::LearnedRefusals;

pub use autodiscovery::{CapabilityAutodiscovery, discover_from_models_payload};
pub use capabilities::{
    CapabilityDiscoveryCache, EndpointCapabilities, EndpointFeature, EndpointFeatureParseError,
};
pub use models_enricher::OpenRouterModelMetadataEnricher;
pub use pricing::{
    ParsedOpenRouterPricing, parse_non_negative_decimal_picos, parse_raw_decimal_picos,
    parse_reported_usd_cost_raw,
};
pub use routing::{
    DataCollectionPolicy, OpenRouterAttribution, ProviderRoutingPreferences, ProviderRoutingSort,
    RoutingPolicyParseError,
};

pub fn apply_openrouter_attribution(
    config: &mut ProviderWireConfig,
    attribution: &OpenRouterAttribution,
) -> Result<(), LlmError> {
    let headers = attribution.to_headers()?;
    for header in headers {
        config
            .custom_headers
            .retain(|existing| !existing.name().eq_ignore_ascii_case(header.name()));
        config.custom_headers.push(header);
    }
    Ok(())
}

pub fn build_openrouter_wire(
    config: ProviderWireConfig,
    health: Arc<ProviderHealthTracker>,
    learned_refusals: Arc<LearnedRefusals>,
    supports_responses: bool,
) -> Result<ProviderWire, LlmError> {
    ProviderWire::with_shared_state(
        config,
        health,
        learned_refusals,
        Arc::new(OpenRouterModelMetadataEnricher::with_responses_support(
            supports_responses,
        )),
    )
}
