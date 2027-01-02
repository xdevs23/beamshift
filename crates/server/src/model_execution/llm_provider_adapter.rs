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
    ReasoningEncoding, ReasoningRequestConfig, ToolDefinition, apply_openrouter_attribution,
    build_openrouter_wire,
};
use tokio_util::sync::CancellationToken;

use crate::manager_catalog::wire_to_effort;

use super::llm_provider_decisions::execute_decision_as_stream;
use super::llm_provider_stream::{map_llm_error, spawn_stream_bridge};
use super::registry::{
    NativeProviderBackend, NativeProviderBuildError, NativeProviderFactory, NativeStreamFuture,
    ProviderRegistry,
};
use super::types::{NativeToolSpec, NativeTurnError, NativeTurnRequest};

const OPENROUTER_DEFAULT_DECISIONS_PATH: &str = "/api/alpha/decisions";

#[derive(Clone)]
pub struct LlmProviderRuntime {
    health: Arc<ProviderHealthTracker>,
    learned_refusals: Arc<LearnedRefusals>,
    autodiscovery: Arc<CapabilityAutodiscovery>,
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
    let history = FoldedHistory {
        system_prefix: request.system_prefix,
        messages: request.messages,
        active_compaction_cut: None,
    };
    let mut llm_req = LlmRequest::new(request.model_id, request.wire_format, history);
    llm_req.request_kind = request.request_kind;
    llm_req.tools = tools;
    llm_req.max_output_tokens = request.capabilities.max_output_tokens;
    llm_req.reasoning = reasoning;
    llm_req.cancellation = cancel;
    Ok(llm_req)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::error::Error;

    use axum::Router;
    use axum::http::StatusCode;
    use axum::response::IntoResponse;
    use axum::routing::post;
    use beamshift_contracts::ReasoningEffortLevel;
    use beamshift_contracts::llm::{
        Modality, ModelCapabilities, ProviderInstanceId, ProviderKind, RequestKind, WireFormat,
    };
    use beamshift_core::ledger::Role;
    use beamshift_core::llm::{
        NormalizedBaseUrl, ProviderInstanceConfig, ProviderInstanceRecord, SecretString,
    };
    use beamshift_ledger::projection::{ContentPart, NeutralMessage};
    use tokio::net::TcpListener;
    use tokio_util::sync::CancellationToken;

    use super::{LlmProviderRuntime, NativeProviderFactory};
    use crate::model_execution::registry::ProviderRegistry;
    use crate::model_execution::types::{NativeFinishReason, NativeStreamEvent, NativeTurnRequest};

    async fn mock_chat_sse() -> impl IntoResponse {
        let body = concat!(
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"Hello native\"}}]}\n\n",
            "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":5,\"completion_tokens\":2,\"total_tokens\":7}}\n\n",
            "data: [DONE]\n\n"
        );
        (
            StatusCode::OK,
            [("content-type", "text/event-stream")],
            body,
        )
    }

    async fn mock_alpha_decisions() -> impl IntoResponse {
        let body = r#"{"model":"typesafe/jev-1","answers":[{"id":"route","p_yes":0.91,"p_no":0.09}],"usage":{"prompt_tokens":12,"completion_tokens":1,"total_tokens":13}}"#;
        (StatusCode::OK, [("content-type", "application/json")], body)
    }

    type MockServerHandle = (
        std::net::SocketAddr,
        CancellationToken,
        tokio::task::JoinHandle<()>,
    );

    async fn start_mock_live_server() -> Result<MockServerHandle, Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let app = Router::new()
            .route("/api/v1/chat/completions", post(mock_chat_sse))
            .route("/api/alpha/decisions", post(mock_alpha_decisions));
        let stop = CancellationToken::new();
        let stop_srv = stop.clone();
        let server_task = tokio::spawn(async move {
            let _res = axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop_srv.cancelled().await })
                .await;
        });
        Ok((addr, stop, server_task))
    }

    #[tokio::test]
    async fn live_adapter_streams_chat_and_executes_decisions() -> Result<(), Box<dyn Error>> {
        let (addr, stop, server_task) = start_mock_live_server().await?;

        let runtime = LlmProviderRuntime::new();
        let registry = ProviderRegistry::new();
        runtime.register_factories(&registry);
        assert!(registry.has_factory(ProviderKind::OpenRouter));
        assert!(registry.has_factory(ProviderKind::OpenAiCompatible));

        let instance_id = ProviderInstanceId::parse("or-live")?;
        let record = ProviderInstanceRecord {
            id: instance_id.clone(),
            kind: ProviderKind::OpenRouter,
            display_name: String::from("OpenRouter"),
            enabled: true,
            config: ProviderInstanceConfig {
                base_url: NormalizedBaseUrl::parse(&format!("http://{addr}/api/v1"))?,
                custom_headers: Vec::new(),
                default_wire_format: Some(WireFormat::ChatCompletions),
                declared_capabilities: None,
            },
            has_api_key: true,
            api_key_preview: Some(String::from("sk-...1234")),
            created_at: 1,
            updated_at: 1,
        };
        let factory = super::LlmProviderFactory::new(ProviderKind::OpenRouter, runtime.clone());
        let backend = factory.build(
            &record,
            Some(SecretString::new("sk-or-v1-secret-test-token-1234")),
        )?;

        let chat_req = NativeTurnRequest {
            provider_instance_id: instance_id.clone(),
            model_id: String::from("anthropic/claude-sonnet-4"),
            wire_format: WireFormat::ChatCompletions,
            request_kind: RequestKind::Chat,
            effort: ReasoningEffortLevel::Medium,
            system_prefix: vec![String::from("Be concise.")],
            messages: vec![NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("Hi"))],
            }],
            tools: Vec::new(),
            capabilities: ModelCapabilities {
                input_modalities: BTreeSet::from([Modality::Text]),
                output_modalities: BTreeSet::from([Modality::Text]),
                request_kinds: BTreeSet::from([RequestKind::Chat]),
                supported_wire_formats: BTreeSet::from([WireFormat::ChatCompletions]),
                ..ModelCapabilities::default()
            },
        };
        let mut rx = backend
            .stream_turn(chat_req, CancellationToken::new())
            .await?;
        let mut text = String::new();
        let mut saw_finish = false;
        while let Some(item) = rx.recv().await {
            match item? {
                NativeStreamEvent::TextDelta { delta, .. } => text.push_str(&delta),
                NativeStreamEvent::Finish {
                    finish_reason: NativeFinishReason::Stop,
                    ..
                } => saw_finish = true,
                _ => {}
            }
        }
        assert_eq!(text, "Hello native");
        assert!(saw_finish);

        let decision_req = NativeTurnRequest {
            provider_instance_id: instance_id,
            model_id: String::from("typesafe/jev-1"),
            wire_format: WireFormat::Decisions,
            request_kind: RequestKind::Decision,
            effort: ReasoningEffortLevel::None,
            system_prefix: Vec::new(),
            messages: vec![NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from(
                    r#"{"state":"User asks for SQL migration","questions":[{"kind":"noul","id":"route","prompt":"Needs DB skill?"}]}"#,
                ))],
            }],
            tools: Vec::new(),
            capabilities: ModelCapabilities::default(),
        };
        let mut dec_rx = backend
            .stream_turn(decision_req, CancellationToken::new())
            .await?;
        let mut dec_text = String::new();
        while let Some(item) = dec_rx.recv().await {
            if let NativeStreamEvent::TextDelta { delta, .. } = item? {
                dec_text.push_str(&delta);
            }
        }
        assert!(dec_text.contains(r#""id":"route""#));
        assert!(dec_text.contains(r#""answer":true"#));

        stop.cancel();
        let _joined = server_task.await;
        Ok(())
    }
}
