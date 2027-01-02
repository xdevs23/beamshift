// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_contracts::ReasoningEffortLevel;
use beamshift_contracts::llm::{
    ProviderInstanceId, ProviderKind, ReasoningOrigin, RequestKind, WireFormat,
};
use beamshift_core::llm::{ProviderInstanceRecord, SecretString};
use beamshift_ledger::projection::FoldedHistory;
use beamshift_llm_provider::{
    CapabilityAutodiscovery, DecisionClient, DecisionWireFormat, DefaultModelMetadataEnricher,
    JsonSchema, LearnedRefusals, LlmError, LlmRequest, OpenRouterAttribution,
    OpenRouterModelMetadataEnricher, ProviderHealthTracker, ProviderWire, ProviderWireConfig,
    ReasoningEncoding, ReasoningRequestConfig, StructuredOutputSpec, ToolChoice, ToolDefinition,
    apply_openrouter_attribution, build_openrouter_wire,
};
use tokio_util::sync::CancellationToken;

use crate::manager_catalog::wire_to_effort;

use super::llm_provider_decisions::execute_decision_as_stream;
use super::llm_provider_stream::{map_llm_error, spawn_stream_bridge};
use super::probe_gate::ProviderProbeGate;
use super::registry::{
    NativeProviderBackend, NativeProviderBuildError, NativeProviderFactory, NativeStreamFuture,
    ProviderRegistry,
};
use super::types::{
    NativeStructuredOutput, NativeToolChoice, NativeToolSpec, NativeTurnError, NativeTurnRequest,
};

const OPENROUTER_DEFAULT_DECISIONS_PATH: &str = "/api/alpha/decisions";

#[derive(Clone)]
pub struct LlmProviderRuntime {
    health: Arc<ProviderHealthTracker>,
    learned_refusals: Arc<LearnedRefusals>,
    autodiscovery: Arc<CapabilityAutodiscovery>,
    probe_gate: Arc<ProviderProbeGate>,
}

impl Default for LlmProviderRuntime {
    fn default() -> Self {
        Self::new()
    }
}

impl LlmProviderRuntime {
    #[must_use]
    pub fn new() -> Self {
        Self {
            health: Arc::new(ProviderHealthTracker::new()),
            learned_refusals: Arc::new(LearnedRefusals::new()),
            autodiscovery: Arc::new(CapabilityAutodiscovery::new()),
            probe_gate: Arc::new(ProviderProbeGate::new()),
        }
    }

    #[must_use]
    pub const fn health(&self) -> &Arc<ProviderHealthTracker> {
        &self.health
    }

    #[must_use]
    pub const fn autodiscovery(&self) -> &Arc<CapabilityAutodiscovery> {
        &self.autodiscovery
    }

    #[must_use]
    pub const fn probe_gate(&self) -> &Arc<ProviderProbeGate> {
        &self.probe_gate
    }

    pub fn evict_instance(&self, instance_id: &ProviderInstanceId) {
        self.autodiscovery.remove_instance(instance_id);
        self.health.remove_instance(instance_id);
        self.learned_refusals.remove_instance(instance_id);
    }

    pub fn register_factories(&self, registry: &ProviderRegistry) {
        registry.register_factory(Arc::new(LlmProviderFactory::new(
            ProviderKind::OpenRouter,
            self.clone(),
        )));
        registry.register_factory(Arc::new(LlmProviderFactory::new(
            ProviderKind::OpenAiCompatible,
            self.clone(),
        )));
    }

    pub fn build_wire(
        &self,
        record: &ProviderInstanceRecord,
        api_key: Option<SecretString>,
    ) -> Result<ProviderWire, LlmError> {
        let mut config = ProviderWireConfig::new(record.id.clone(), record.config.base_url.clone());
        config.api_key = api_key;
        config
            .custom_headers
            .clone_from(&record.config.custom_headers);
        config
            .declared_capabilities
            .clone_from(&record.config.declared_capabilities);
        config.default_wire_format = record.config.default_wire_format;

        let cached_caps = self.autodiscovery.cached(&record.id);
        match record.kind {
            ProviderKind::OpenRouter => {
                let has_title = config
                    .custom_headers
                    .iter()
                    .any(|h| h.name().eq_ignore_ascii_case("x-title"));
                if !has_title {
                    apply_openrouter_attribution(
                        &mut config,
                        &OpenRouterAttribution::new(None, Some(String::from("Beamshift"))),
                    )?;
                }
                let supports_responses = cached_caps.is_none_or(|caps| caps.supports_responses());
                build_openrouter_wire(
                    config,
                    Arc::clone(&self.health),
                    Arc::clone(&self.learned_refusals),
                    supports_responses,
                )
            }
            ProviderKind::OpenAiCompatible => {
                let enricher: Arc<dyn beamshift_llm_provider::ModelMetadataEnricher> =
                    if let Some(caps) = cached_caps
                        .filter(beamshift_llm_provider::EndpointCapabilities::rich_model_catalog)
                    {
                        Arc::new(OpenRouterModelMetadataEnricher::with_responses_support(
                            caps.supports_responses(),
                        ))
                    } else {
                        Arc::new(DefaultModelMetadataEnricher)
                    };
                ProviderWire::with_shared_state(
                    config,
                    Arc::clone(&self.health),
                    Arc::clone(&self.learned_refusals),
                    enricher,
                )
            }
        }
    }

    pub fn build_decision_client(
        &self,
        wire: &ProviderWire,
        kind: ProviderKind,
    ) -> Result<DecisionClient, LlmError> {
        if let Some(cached) = self.autodiscovery.cached(&wire.config().instance_id)
            && let Some(client) = DecisionClient::from_discovered(wire, &cached)?
        {
            return Ok(client);
        }
        match kind {
            ProviderKind::OpenRouter => DecisionClient::from_provider_wire(
                wire,
                DecisionWireFormat::OpenRouterAlpha,
                Some(OPENROUTER_DEFAULT_DECISIONS_PATH.to_owned()),
            ),
            ProviderKind::OpenAiCompatible => {
                DecisionClient::from_provider_wire(wire, DecisionWireFormat::OpenDecision, None)
            }
        }
    }
}

pub struct LlmProviderFactory {
    kind: ProviderKind,
    runtime: LlmProviderRuntime,
}

impl LlmProviderFactory {
    #[must_use]
    pub const fn new(kind: ProviderKind, runtime: LlmProviderRuntime) -> Self {
        Self { kind, runtime }
    }
}

impl NativeProviderFactory for LlmProviderFactory {
    fn kind(&self) -> ProviderKind {
        self.kind
    }

    fn build(
        &self,
        record: &ProviderInstanceRecord,
        api_key: Option<SecretString>,
    ) -> Result<Arc<dyn NativeProviderBackend>, NativeProviderBuildError> {
        if record.kind != self.kind {
            return Err(NativeProviderBuildError::KindMismatch {
                instance_id: record.id.clone(),
                expected: self.kind,
                actual: record.kind,
            });
        }
        let wire = self.runtime.build_wire(record, api_key).map_err(|err| {
            NativeProviderBuildError::Backend {
                instance_id: record.id.clone(),
                detail: err.to_string(),
            }
        })?;
        Ok(Arc::new(LlmProviderBackend {
            instance_id: record.id.clone(),
            kind: record.kind,
            wire,
            runtime: self.runtime.clone(),
        }))
    }
}

pub struct LlmProviderBackend {
    instance_id: ProviderInstanceId,
    kind: ProviderKind,
    wire: ProviderWire,
    runtime: LlmProviderRuntime,
}

impl NativeProviderBackend for LlmProviderBackend {
    fn provider_instance_id(&self) -> &ProviderInstanceId {
        &self.instance_id
    }

    fn provider_kind(&self) -> ProviderKind {
        self.kind
    }

    fn stream_turn(
        &self,
        request: NativeTurnRequest,
        cancel: CancellationToken,
    ) -> NativeStreamFuture<'_> {
        let wire = self.wire.clone();
        let runtime = self.runtime.clone();
        let kind = self.kind;
        let instance_id = self.instance_id.clone();
        Box::pin(async move {
            if cancel.is_cancelled() {
                return Err(NativeTurnError::Cancelled);
            }
            if request.request_kind == RequestKind::Decision
                && request.wire_format == WireFormat::Decisions
            {
                let client = runtime
                    .build_decision_client(&wire, kind)
                    .map_err(map_llm_error)?;
                return execute_decision_as_stream(Arc::new(client), request, cancel).await;
            }
            let origin = ReasoningOrigin::try_new(instance_id.as_str(), request.model_id.as_str())
                .map_err(|err| NativeTurnError::ClientError {
                    status_code: None,
                    message: err.to_string(),
                })?;
            let llm_request = build_llm_request(request, kind, &runtime, cancel.clone())?;
            let boundary = wire.stream(llm_request).await.map_err(map_llm_error)?;
            Ok(spawn_stream_bridge(boundary, origin, cancel))
        })
    }
}

fn convert_tools(tools: Vec<NativeToolSpec>) -> Result<Vec<ToolDefinition>, NativeTurnError> {
    let mut out = Vec::with_capacity(tools.len());
    for spec in tools {
        let raw_schema = serde_json::to_string(&spec.input_schema).map_err(|err| {
            NativeTurnError::ClientError {
                status_code: None,
                message: err.to_string(),
            }
        })?;
        let parameters =
            JsonSchema::parse_str(&raw_schema).map_err(|err| NativeTurnError::ClientError {
                status_code: None,
                message: err.to_string(),
            })?;
        out.push(ToolDefinition {
            name: spec.name,
            description: (!spec.description.trim().is_empty()).then_some(spec.description),
            parameters,
            strict: false,
        });
    }
    Ok(out)
}

fn build_reasoning_config(
    effort: ReasoningEffortLevel,
    supports_reasoning: bool,
    echo_reasoning_details: bool,
) -> Option<ReasoningRequestConfig> {
    if !supports_reasoning {
        return None;
    }
    let core_effort = wire_to_effort(effort).ok()?;
    Some(ReasoningRequestConfig {
        effort: Some(core_effort),
        enabled: None,
        encoding: ReasoningEncoding::EffortField,
        echo_reasoning_details,
    })
}

fn build_llm_request(
    request: NativeTurnRequest,
    kind: ProviderKind,
    runtime: &LlmProviderRuntime,
    cancel: CancellationToken,
) -> Result<LlmRequest, NativeTurnError> {
    let echo_reasoning_details = kind == ProviderKind::OpenRouter
        || runtime
            .autodiscovery()
            .cached(&request.provider_instance_id)
            .is_some_and(|caps| caps.supports_reasoning_details());
    let reasoning = build_reasoning_config(
        request.effort,
        request.capabilities.supports_reasoning(),
        echo_reasoning_details,
    );
    let tools = convert_tools(request.tools)?;
    let tool_choice = request.tool_choice.map(|choice| match choice {
        NativeToolChoice::Auto => ToolChoice::Auto,
        NativeToolChoice::None => ToolChoice::None,
        NativeToolChoice::Required => ToolChoice::Required,
    });
    let response_format = request
        .structured_output
        .map(convert_structured_output)
        .transpose()?;
    let history = FoldedHistory {
        system_prefix: request.system_prefix,
        messages: request.messages,
        active_compaction_cut: None,
    };
    let mut llm_req = LlmRequest::new(request.model_id, request.wire_format, history);
    llm_req.request_kind = request.request_kind;
    llm_req.tools = tools;
    llm_req.tool_choice = tool_choice;
    llm_req.response_format = response_format;
    llm_req.max_output_tokens = request.capabilities.max_output_tokens;
    llm_req.reasoning = reasoning;
    llm_req.cancellation = cancel;
    Ok(llm_req)
}

fn convert_structured_output(
    spec: NativeStructuredOutput,
) -> Result<StructuredOutputSpec, NativeTurnError> {
    let raw_schema =
        serde_json::to_string(&spec.schema).map_err(|err| NativeTurnError::ClientError {
            status_code: None,
            message: err.to_string(),
        })?;
    let schema =
        JsonSchema::parse_str(&raw_schema).map_err(|err| NativeTurnError::ClientError {
            status_code: None,
            message: err.to_string(),
        })?;
    Ok(StructuredOutputSpec {
        name: spec.name,
        description: None,
        schema,
        strict: spec.strict,
    })
}

#[cfg(test)]
#[path = "llm_provider_adapter_tests.rs"]
mod tests;
