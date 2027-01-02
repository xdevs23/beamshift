// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_contracts::llm::{
    CatalogCapabilityRecord, CatalogModelMetadata, DeclaredCapabilities, LearnedCapabilityLimits,
    ProviderInstanceId, ReasoningOrigin, ResolvedCapabilities, WireFormat, resolve_capabilities,
};
use beamshift_core::llm::{NormalizedBaseUrl, ProviderHeader, SecretString};
use bytes::Bytes;
use http::Method;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::error::LlmError;
use crate::error_classify::classify_http_error;
use crate::health::{ProviderHealthTracker, SharedInFlightGuard};
use crate::http_client::{HttpClient, HttpRequestParams, HttpResponseStream, HttpTransportConfig};
use crate::openai::chat_render::render_chat_completions_json;
use crate::openai::models::parse_models_response;
use crate::openai::non_streaming::{CompletionResponse, execute_non_streaming_completion};
use crate::openai::responses_render::render_responses_json;
use crate::openai::{extract_active_reasoning_origin, validate_llm_request};
use crate::openrouter::routing::ProviderRoutingPreferences;
use crate::refusals::{
    AppliedRefusals, LearnedRefusalFlag, LearnedRefusals, quirk_applies_to_request,
};
use crate::stream_boundary::StreamBoundary;
use crate::stream_driver::{DriveStreamArgs, drive_sse_stream};
use crate::types::{
    DefaultModelMetadataEnricher, DiscoveredModel, LlmRequest, ModelMetadataEnricher,
};

const STREAM_CHANNEL_CAPACITY: usize = 64;

#[derive(Debug, Clone)]
pub struct ProviderWireConfig {
    pub instance_id: ProviderInstanceId,
    pub base_url: NormalizedBaseUrl,
    pub api_key: Option<SecretString>,
    pub custom_headers: Vec<ProviderHeader>,
    pub declared_capabilities: Option<DeclaredCapabilities>,
    pub default_wire_format: Option<WireFormat>,
    pub provider_routing: Option<ProviderRoutingPreferences>,
    pub transport: HttpTransportConfig,
}

impl ProviderWireConfig {
    #[must_use]
    pub fn new(instance_id: ProviderInstanceId, base_url: NormalizedBaseUrl) -> Self {
        Self {
            instance_id,
            base_url,
            api_key: None,
            custom_headers: Vec::new(),
            declared_capabilities: None,
            default_wire_format: None,
            provider_routing: None,
            transport: HttpTransportConfig::default(),
        }
    }
}

#[derive(Clone)]
pub struct ProviderWire {
    config: Arc<ProviderWireConfig>,
    http: HttpClient,
    health: Arc<ProviderHealthTracker>,
    learned_refusals: Arc<LearnedRefusals>,
    enricher: Arc<dyn ModelMetadataEnricher>,
}

impl ProviderWire {
    pub fn new(config: ProviderWireConfig) -> Result<Self, LlmError> {
        Self::with_shared_state(
            config,
            Arc::new(ProviderHealthTracker::new()),
            Arc::new(LearnedRefusals::new()),
            Arc::new(DefaultModelMetadataEnricher),
        )
    }

    pub fn with_shared_state(
        config: ProviderWireConfig,
        health: Arc<ProviderHealthTracker>,
        learned_refusals: Arc<LearnedRefusals>,
        enricher: Arc<dyn ModelMetadataEnricher>,
    ) -> Result<Self, LlmError> {
        let http = HttpClient::new(config.transport.clone())?;
        Ok(Self {
            config: Arc::new(config),
            http,
            health,
            learned_refusals,
            enricher,
        })
    }

    #[must_use]
    pub fn config(&self) -> &ProviderWireConfig {
        &self.config
    }

    #[must_use]
    pub const fn health(&self) -> &Arc<ProviderHealthTracker> {
        &self.health
    }

    #[must_use]
    pub const fn learned_refusals(&self) -> &Arc<LearnedRefusals> {
        &self.learned_refusals
    }

    #[must_use]
    pub(crate) const fn http(&self) -> &HttpClient {
        &self.http
    }

    #[must_use]
    pub(crate) const fn enricher(&self) -> &Arc<dyn ModelMetadataEnricher> {
        &self.enricher
    }

    #[must_use]
    pub fn resolve_model_capabilities(
        &self,
        wire_format: WireFormat,
        catalog: Option<&CatalogModelMetadata>,
        learned_limits: Option<&LearnedCapabilityLimits>,
    ) -> ResolvedCapabilities {
        let catalog_record = catalog.map(|meta| CatalogCapabilityRecord {
            source: meta.capability_source,
            capabilities: meta.capabilities.clone(),
        });
        resolve_capabilities(
            wire_format,
            self.config.declared_capabilities.as_ref(),
            catalog_record.as_ref(),
            learned_limits,
        )
    }

    #[must_use]
    pub(crate) const fn max_sse_event_bytes(&self) -> usize {
        self.http.config().max_sse_event_bytes
    }

    pub async fn list_models(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Vec<DiscoveredModel>, LlmError> {
        let body = self.fetch_models_raw(cancellation).await?;
        parse_models_response(
            &body,
            self.enricher.as_ref(),
            self.config.default_wire_format,
        )
    }

    pub(crate) async fn fetch_models_raw(
        &self,
        cancellation: CancellationToken,
    ) -> Result<Vec<u8>, LlmError> {
        let in_flight_guard = self.health.acquire_in_flight();
        let response = self
            .http
            .send(HttpRequestParams {
                method: Method::GET,
                base_url: &self.config.base_url,
                endpoint_path: "/models",
                api_key: self.config.api_key.as_ref(),
                custom_headers: &self.config.custom_headers,
                accept: "application/json",
                body: None,
                cancellation,
            })
            .await;

        let mut raw_response = match response {
            Ok(resp) => resp,
            Err(err) => {
                self.health
                    .record_discovery_error(&self.config.instance_id, &err);
                return Err(err);
            }
        };

        if !raw_response.status.is_success() {
            let error_body = raw_response
                .stream
                .read_prefix_bounded(self.http.config().max_error_body_bytes)
                .await?;
            let err = classify_http_error(
                raw_response.status.as_u16(),
                &raw_response.headers,
                &error_body,
                "",
                &self.config.instance_id,
                None,
                self.config.api_key.as_ref(),
            );
            self.health
                .record_discovery_error(&self.config.instance_id, &err);
            return Err(err);
        }

        let body = match raw_response
            .stream
            .read_bounded(self.http.config().max_response_bytes)
            .await
        {
            Ok(bytes) => bytes,
            Err(err) => {
                self.health
                    .record_discovery_error(&self.config.instance_id, &err);
                return Err(err);
            }
        };
        self.health
            .record_discovery_success(&self.config.instance_id);
        drop(in_flight_guard);
        Ok(body)
    }

    pub async fn complete(&self, request: LlmRequest) -> Result<CompletionResponse, LlmError> {
        let effective = self.apply_default_routing(request)?;
        execute_non_streaming_completion(self, effective).await
    }

    pub async fn stream(&self, request: LlmRequest) -> Result<StreamBoundary, LlmError> {
        let request = self.apply_default_routing(request)?;
        validate_llm_request(&request)?;
        let category = request.request_kind.health_category();
        let reasoning_origin = extract_active_reasoning_origin(&request.history);
        let child_cancel = request.cancellation.child_token();
        let in_flight_guard = self.health.acquire_in_flight();

        let (initial_stream, initial_applied) = match self
            .open_stream_with_refusal_retry(
                &request,
                reasoning_origin.as_ref(),
                &child_cancel,
                &AppliedRefusals::default(),
            )
            .await
        {
            Ok(pair) => pair,
            Err(err) => {
                self.health
                    .record_error(&self.config.instance_id, category, &err);
                drop(in_flight_guard);
                return Err(err);
            }
        };

        let shared_guard = SharedInFlightGuard::new(in_flight_guard);
        let driver_guard = shared_guard.clone();
        let (tx, rx) = mpsc::channel(STREAM_CHANNEL_CAPACITY);
        let driver_wire = self.clone();
        let driver_cancel = child_cancel.clone();
        let driver_handle = tokio::spawn(async move {
            drive_sse_stream(DriveStreamArgs {
                wire: driver_wire,
                request,
                reasoning_origin,
                http_stream: initial_stream,
                applied: initial_applied,
                cancel: driver_cancel,
                tx,
                in_flight: driver_guard,
            })
            .await;
        });

        Ok(StreamBoundary::new(
            rx,
            child_cancel,
            Arc::clone(&self.health),
            self.config.instance_id.clone(),
            category,
            shared_guard,
            driver_handle,
        ))
    }

    pub(crate) async fn open_stream_with_refusal_retry(
        &self,
        request: &LlmRequest,
        reasoning_origin: Option<&ReasoningOrigin>,
        cancellation: &CancellationToken,
        base_flags: &AppliedRefusals,
    ) -> Result<(HttpResponseStream, AppliedRefusals), LlmError> {
        let mut local_flags = base_flags.clone();
        let max_attempts = LearnedRefusalFlag::ALL.len() + 1;
        for _ in 0..max_attempts {
            let applied = self
                .learned_refusals
                .snapshot(&self.config.instance_id, &request.model)
                .union(&local_flags);
            match self
                .open_single_stream(request, &applied, reasoning_origin, cancellation)
                .await
            {
                Ok(stream) => return Ok((stream, applied)),
                Err(err) => {
                    if let Some(flag) = err.wire_quirk_flag()
                        && !applied.contains(flag)
                        && quirk_applies_to_request(flag, request, true)
                    {
                        let newly_learned = self.learned_refusals.learn(
                            &self.config.instance_id,
                            &request.model,
                            flag,
                        );
                        tracing::debug!(
                            flag = %flag,
                            newly_learned,
                            "learned pre-output wire quirk before retry"
                        );
                        local_flags = local_flags.with_flag(flag);
                        continue;
                    }
                    return Err(err);
                }
            }
        }
        let applied = self
            .learned_refusals
            .snapshot(&self.config.instance_id, &request.model)
            .union(&local_flags);
        let stream = self
            .open_single_stream(request, &applied, reasoning_origin, cancellation)
            .await?;
        Ok((stream, applied))
    }

    async fn open_single_stream(
        &self,
        request: &LlmRequest,
        applied: &AppliedRefusals,
        reasoning_origin: Option<&ReasoningOrigin>,
        cancellation: &CancellationToken,
    ) -> Result<HttpResponseStream, LlmError> {
        let (endpoint, payload) = match request.wire_format {
            WireFormat::ChatCompletions => (
                "/chat/completions",
                render_chat_completions_json(request, applied)?,
            ),
            WireFormat::Responses => ("/responses", render_responses_json(request, applied)?),
            WireFormat::Decisions => {
                return Err(LlmError::UnsupportedWireFormat {
                    wire_format: request.wire_format,
                    request_kind: request.request_kind,
                });
            }
        };

        let mut response = self
            .http
            .send(HttpRequestParams {
                method: Method::POST,
                base_url: &self.config.base_url,
                endpoint_path: endpoint,
                api_key: self.config.api_key.as_ref(),
                custom_headers: &self.config.custom_headers,
                accept: "text/event-stream",
                body: Some(Bytes::from(payload)),
                cancellation: cancellation.clone(),
            })
            .await?;

        if !response.status.is_success() {
            let body = response
                .stream
                .read_prefix_bounded(self.http.config().max_error_body_bytes)
                .await?;
            return Err(classify_http_error(
                response.status.as_u16(),
                &response.headers,
                &body,
                &request.model,
                &self.config.instance_id,
                reasoning_origin,
                self.config.api_key.as_ref(),
            ));
        }

        Ok(response.stream)
    }

    fn apply_default_routing(&self, mut request: LlmRequest) -> Result<LlmRequest, LlmError> {
        if let Some(ref req_routing) = request.provider_routing {
            req_routing.validate()?;
        }
        if let Some(ref instance_routing) = self.config.provider_routing {
            instance_routing.validate()?;
            request.provider_routing = Some(match &request.provider_routing {
                Some(req_routing) => ProviderRoutingPreferences::merge_with_instance_defaults(
                    instance_routing,
                    req_routing,
                ),
                None => instance_routing.clone(),
            });
        }
        Ok(request)
    }
}
