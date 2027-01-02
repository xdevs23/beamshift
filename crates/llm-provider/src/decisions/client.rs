// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;
use std::time::Instant;

use beamshift_contracts::llm::HealthEndpointCategory;
use bytes::Bytes;
use http::Method;

use crate::decisions::response_parse::parse_decision_response;
use crate::decisions::types::{
    DecisionClientConfig, DecisionRequest, DecisionResponse, DecisionWireFormat,
};
use crate::decisions::wire::{
    encode_decision_request_with_routing, resolve_decision_target,
    validate_decision_provider_routing,
};
use crate::error::LlmError;
use crate::error_classify::classify_http_error;
use crate::health::ProviderHealthTracker;
use crate::http_client::{HttpClient, HttpRequestParams};
use crate::openrouter::capabilities::EndpointCapabilities;
use crate::provider::ProviderWire;

#[derive(Clone)]
pub struct DecisionClient {
    config: Arc<DecisionClientConfig>,
    http: HttpClient,
    health: Arc<ProviderHealthTracker>,
}

impl DecisionClient {
    pub fn new(config: DecisionClientConfig) -> Result<Self, LlmError> {
        Self::with_health(config, Arc::new(ProviderHealthTracker::new()))
    }

    pub fn with_health(
        config: DecisionClientConfig,
        health: Arc<ProviderHealthTracker>,
    ) -> Result<Self, LlmError> {
        validate_decision_provider_routing(config.wire_format, config.provider_routing.as_ref())?;
        let http = HttpClient::new(config.transport.clone())?;
        Ok(Self {
            config: Arc::new(config),
            http,
            health,
        })
    }

    pub fn from_provider_wire(
        wire: &ProviderWire,
        wire_format: DecisionWireFormat,
        endpoint_path: Option<String>,
    ) -> Result<Self, LlmError> {
        let config =
            DecisionClientConfig::from_wire_config(wire.config(), wire_format, endpoint_path);
        validate_decision_provider_routing(config.wire_format, config.provider_routing.as_ref())?;
        drop(resolve_decision_target(
            &config.base_url,
            config.wire_format,
            config.endpoint_path.as_deref(),
        )?);
        Ok(Self {
            config: Arc::new(config),
            http: wire.http().clone(),
            health: Arc::clone(wire.health()),
        })
    }

    pub fn from_discovered(
        wire: &ProviderWire,
        capabilities: &EndpointCapabilities,
    ) -> Result<Option<Self>, LlmError> {
        if !capabilities.supports_decisions() {
            return Ok(None);
        }
        let wire_format = capabilities
            .decision_wire_format
            .unwrap_or(DecisionWireFormat::OpenDecision);
        let client = Self::from_provider_wire(
            wire,
            wire_format,
            capabilities.decision_endpoint_path.clone(),
        )?;
        Ok(Some(client))
    }

    #[must_use]
    pub fn config(&self) -> &DecisionClientConfig {
        &self.config
    }

    #[must_use]
    pub const fn health(&self) -> &Arc<ProviderHealthTracker> {
        &self.health
    }

    pub async fn decide(&self, request: &DecisionRequest) -> Result<DecisionResponse, LlmError> {
        let payload = encode_decision_request_with_routing(
            self.config.wire_format,
            request,
            self.config.provider_routing.as_ref(),
        )?;
        let (target_base, endpoint_path) = resolve_decision_target(
            &self.config.base_url,
            self.config.wire_format,
            self.config.endpoint_path.as_deref(),
        )?;

        let started = Instant::now();
        let in_flight_guard = self.health.acquire_in_flight();
        let outcome = self
            .execute_decision_http(request, &target_base, &endpoint_path, payload, started)
            .await;

        match outcome {
            Ok(parsed) => {
                self.health
                    .record_success(&self.config.instance_id, HealthEndpointCategory::Decision);
                drop(in_flight_guard);
                Ok(parsed)
            }
            Err(err) => {
                self.health.record_error(
                    &self.config.instance_id,
                    HealthEndpointCategory::Decision,
                    &err,
                );
                drop(in_flight_guard);
                Err(err)
            }
        }
    }

    async fn execute_decision_http(
        &self,
        request: &DecisionRequest,
        target_base: &beamshift_core::llm::NormalizedBaseUrl,
        endpoint_path: &str,
        payload: String,
        started: Instant,
    ) -> Result<DecisionResponse, LlmError> {
        let mut raw_response = self
            .http
            .send(HttpRequestParams {
                method: Method::POST,
                base_url: target_base,
                endpoint_path,
                api_key: self.config.api_key.as_ref(),
                custom_headers: &self.config.custom_headers,
                accept: "application/json",
                body: Some(Bytes::from(payload)),
                cancellation: request.cancellation.clone(),
            })
            .await?;

        if !raw_response.status.is_success() {
            let error_body = raw_response
                .stream
                .read_prefix_bounded(self.http.config().max_error_body_bytes)
                .await?;
            return Err(classify_http_error(
                raw_response.status.as_u16(),
                &raw_response.headers,
                &error_body,
                &request.model,
                &self.config.instance_id,
                None,
                self.config.api_key.as_ref(),
            ));
        }

        let body = raw_response
            .stream
            .read_bounded(self.http.config().max_response_bytes)
            .await?;
        let latency_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        parse_decision_response(request, &body, latency_ms, self.config.api_key.as_ref())
    }
}
