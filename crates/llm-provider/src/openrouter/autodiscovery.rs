// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::time::{SystemTime, UNIX_EPOCH};

use beamshift_contracts::llm::{ProviderInstanceId, RequestKind, WireFormat};
use beamshift_core::llm::NormalizedBaseUrl;
use http::{HeaderMap, Method, StatusCode};
use serde::Deserialize;
use serde_json::value::RawValue;
use tokio_util::sync::CancellationToken;

use crate::decisions::types::DecisionWireFormat;
use crate::decisions::wire::resolve_decision_target;
use crate::error::{LlmError, ProtocolErrorDetail};
use crate::http_client::HttpRequestParams;
use crate::openai::models::parse_models_response;
use crate::openrouter::capabilities::{
    CapabilityDiscoveryCache, EndpointCapabilities, EndpointFeature,
};
use crate::openrouter::model_schema::{
    RawOpenRouterModel, classify_decision_model, has_openrouter_pricing, is_rich_openrouter_model,
    model_advertises_responses, parse_raw_openrouter_model,
};
use crate::openrouter::models_enricher::OpenRouterModelMetadataEnricher;
use crate::provider::ProviderWire;
use crate::types::DiscoveredModel;

const OPENROUTER_DECISIONS_PATH: &str = "/api/alpha/decisions";
const OPEN_DECISION_V1_PATH: &str = "/v1/decisions";

#[derive(Debug, Deserialize)]
struct ModelsListRawEnvelope {
    data: Vec<Box<RawValue>>,
}

pub fn discover_from_models_payload(
    base_url: &NormalizedBaseUrl,
    raw_models_body: &[u8],
    discovered_at_ms: u64,
) -> Result<EndpointCapabilities, LlmError> {
    let envelope: ModelsListRawEnvelope =
        serde_json::from_slice(raw_models_body).map_err(|err| LlmError::ProtocolError {
            operation: "discover_capabilities_from_models",
            detail: ProtocolErrorDetail::InvalidJson(err),
        })?;

    let mut has_rich_schema = false;
    let mut has_pricing_schema = false;
    let mut has_reasoning_params = false;
    let mut has_explicit_responses = false;
    let mut has_decision_model = false;
    let mut has_openrouter_decision_model = false;
    let mut explicit_decision_path: Option<String> = None;

    for raw_item in envelope.data {
        let Some(model) = parse_raw_openrouter_model(raw_item.get(), None) else {
            continue;
        };
        if is_rich_openrouter_model(&model) {
            has_rich_schema = true;
        }
        if has_openrouter_pricing(&model) {
            has_pricing_schema = true;
        }
        if model_has_reasoning_signal(&model) {
            has_reasoning_params = true;
        }
        if model_advertises_responses(&model) {
            has_explicit_responses = true;
        }
        if let Some(signal) = classify_decision_model(&model) {
            has_decision_model = true;
            if signal.is_openrouter_family {
                has_openrouter_decision_model = true;
            }
            if explicit_decision_path.is_none() {
                explicit_decision_path = signal.explicit_endpoint_path;
            }
        }
    }

    let openrouter_host = is_openrouter_host(base_url);
    let openrouter_api_path = has_openrouter_api_v1_path(base_url);
    let openrouter_gateway = openrouter_host || (has_rich_schema && openrouter_api_path);
    let supports_usage_cost = has_pricing_schema || openrouter_gateway;
    let supports_provider_routing = openrouter_gateway || (has_rich_schema && has_pricing_schema);
    let supports_reasoning_details = has_reasoning_params || supports_provider_routing;
    let supports_responses = has_explicit_responses || openrouter_gateway;

    let mut features = BTreeSet::new();
    if has_rich_schema {
        features.extend([EndpointFeature::RichModelCatalog]);
    }
    if supports_responses {
        features.extend([EndpointFeature::Responses]);
    }
    if has_decision_model {
        features.extend([EndpointFeature::Decisions]);
    }
    if supports_usage_cost {
        features.extend([EndpointFeature::UsageCost]);
    }
    if supports_reasoning_details {
        features.extend([EndpointFeature::ReasoningDetails]);
    }
    if supports_provider_routing {
        features.extend([EndpointFeature::ProviderRouting]);
    }

    let (decision_wire_format, decision_endpoint_path) = if has_decision_model {
        resolve_discovered_decision_endpoint(
            openrouter_gateway,
            has_openrouter_decision_model,
            explicit_decision_path,
        )
    } else {
        (None, None)
    };

    Ok(EndpointCapabilities {
        features,
        decision_endpoint_path,
        decision_wire_format,
        discovered_at_ms,
    })
}

fn resolve_discovered_decision_endpoint(
    openrouter_gateway: bool,
    has_openrouter_decision_model: bool,
    explicit_decision_path: Option<String>,
) -> (Option<DecisionWireFormat>, Option<String>) {
    if let Some(path) = explicit_decision_path {
        let format = if path == OPENROUTER_DECISIONS_PATH
            || openrouter_gateway
            || has_openrouter_decision_model
        {
            DecisionWireFormat::OpenRouterAlpha
        } else {
            DecisionWireFormat::OpenDecision
        };
        return (Some(format), Some(path));
    }
    if has_openrouter_decision_model || openrouter_gateway {
        return (
            Some(DecisionWireFormat::OpenRouterAlpha),
            Some(OPENROUTER_DECISIONS_PATH.to_owned()),
        );
    }
    (
        Some(DecisionWireFormat::OpenDecision),
        Some(OPEN_DECISION_V1_PATH.to_owned()),
    )
}

fn model_has_reasoning_signal(model: &RawOpenRouterModel) -> bool {
    model.reasoning.is_some()
        || model.supported_parameters.as_ref().is_some_and(|params| {
            params.iter().any(|p| {
                matches!(
                    p.trim().to_ascii_lowercase().as_str(),
                    "reasoning" | "include_reasoning" | "reasoning_effort"
                )
            })
        })
}

fn has_openrouter_api_v1_path(base_url: &NormalizedBaseUrl) -> bool {
    base_url.as_str().trim_end_matches('/').ends_with("/api/v1")
}

fn is_openrouter_host(base_url: &NormalizedBaseUrl) -> bool {
    let raw = base_url.as_str().trim_end_matches('/');
    let rest = raw
        .strip_prefix("https://")
        .or_else(|| raw.strip_prefix("http://"))
        .unwrap_or(raw);
    let authority = rest.split('/').next().unwrap_or("");
    let host = authority
        .split(':')
        .next()
        .unwrap_or("")
        .to_ascii_lowercase();
    host == "openrouter.ai" || host.ends_with(".openrouter.ai")
}

#[derive(Debug, Default)]
pub struct CapabilityAutodiscovery {
    cache: CapabilityDiscoveryCache,
}

impl CapabilityAutodiscovery {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn cached(&self, instance_id: &ProviderInstanceId) -> Option<EndpointCapabilities> {
        self.cache.get(instance_id)
    }

    pub fn remove_instance(&self, instance_id: &ProviderInstanceId) {
        self.cache.remove_instance(instance_id);
    }

    #[must_use]
    pub fn cached_count(&self) -> usize {
        self.cache.entry_count()
    }

    pub async fn discover(
        &self,
        wire: &ProviderWire,
        probe_optional_endpoints: bool,
        cancellation: CancellationToken,
    ) -> Result<(EndpointCapabilities, Vec<DiscoveredModel>), LlmError> {
        let raw_body = wire.fetch_models_raw(cancellation.clone()).await?;
        let discovered_at_ms = current_unix_ms();
        let mut capabilities =
            discover_from_models_payload(&wire.config().base_url, &raw_body, discovered_at_ms)?;

        if probe_optional_endpoints {
            probe_missing_endpoints(wire, &mut capabilities, &cancellation).await?;
        }

        let mut models = if capabilities.rich_model_catalog() || capabilities.supports_decisions() {
            let enricher = OpenRouterModelMetadataEnricher::with_responses_support(
                capabilities.supports_responses(),
            );
            parse_models_response(&raw_body, &enricher, wire.config().default_wire_format)?
        } else {
            parse_models_response(
                &raw_body,
                wire.enricher().as_ref(),
                wire.config().default_wire_format,
            )?
        };

        if capabilities.supports_responses() {
            for model in &mut models {
                if model
                    .metadata
                    .capabilities
                    .request_kinds
                    .contains(&RequestKind::Chat)
                {
                    model
                        .metadata
                        .capabilities
                        .supported_wire_formats
                        .extend([WireFormat::Responses]);
                }
            }
        }

        self.cache
            .insert(wire.config().instance_id.clone(), capabilities.clone());
        Ok((capabilities, models))
    }
}

async fn probe_missing_endpoints(
    wire: &ProviderWire,
    capabilities: &mut EndpointCapabilities,
    cancellation: &CancellationToken,
) -> Result<(), LlmError> {
    if !capabilities.supports_responses()
        && probe_options_endpoint(wire, &wire.config().base_url, "/responses", cancellation).await?
    {
        capabilities.set_feature(EndpointFeature::Responses, true);
    }

    if !capabilities.supports_decisions() {
        let is_openrouter_gateway = is_openrouter_host(&wire.config().base_url)
            || (capabilities.rich_model_catalog()
                && has_openrouter_api_v1_path(&wire.config().base_url));
        let (candidate_format, candidate_path) = if is_openrouter_gateway {
            (
                DecisionWireFormat::OpenRouterAlpha,
                OPENROUTER_DECISIONS_PATH,
            )
        } else {
            (DecisionWireFormat::OpenDecision, OPEN_DECISION_V1_PATH)
        };
        if let Ok((target_base, target_path)) = resolve_decision_target(
            &wire.config().base_url,
            candidate_format,
            Some(candidate_path),
        ) && probe_options_endpoint(wire, &target_base, &target_path, cancellation).await?
        {
            capabilities.set_feature(EndpointFeature::Decisions, true);
            capabilities.decision_wire_format = Some(candidate_format);
            capabilities.decision_endpoint_path = Some(candidate_path.to_owned());
        }
    }
    Ok(())
}

async fn probe_options_endpoint(
    wire: &ProviderWire,
    base_url: &NormalizedBaseUrl,
    endpoint_path: &str,
    cancellation: &CancellationToken,
) -> Result<bool, LlmError> {
    let response = wire
        .http()
        .send(HttpRequestParams {
            method: Method::OPTIONS,
            base_url,
            endpoint_path,
            api_key: wire.config().api_key.as_ref(),
            custom_headers: &wire.config().custom_headers,
            accept: "application/json",
            body: None,
            cancellation: cancellation.clone(),
        })
        .await;

    match response {
        Ok(resp) => Ok(options_probe_indicates_post_support(
            resp.status,
            &resp.headers,
        )),
        Err(LlmError::Cancelled) => Err(LlmError::Cancelled),
        Err(err) => {
            tracing::debug!(error = %err, endpoint_path, "optional capability probe failed");
            Ok(false)
        }
    }
}

fn options_probe_indicates_post_support(status: StatusCode, headers: &HeaderMap) -> bool {
    if !status.is_success() {
        return false;
    }
    headers.get_all(http::header::ALLOW).iter().any(|val| {
        val.to_str().is_ok_and(|allow| {
            allow
                .split(',')
                .any(|method| method.trim().eq_ignore_ascii_case("POST"))
        })
    })
}

fn current_unix_ms() -> u64 {
    let duration = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}
