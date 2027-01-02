// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::header::{ALLOW, CONTENT_TYPE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, options, post};
use beamshift_contracts::llm::{
    CapabilitySource, Currency, MoneyAmount, ProviderInstanceId, ReasoningOrigin, RequestKind,
    WireFormat,
};
use beamshift_core::ledger::{ReasoningEffort, Role};
use beamshift_core::llm::NormalizedBaseUrl;
use beamshift_ledger::projection::{
    ContentPart, FoldedHistory, NeutralMessage, ReasoningPart, ReasoningPartInput,
};
use beamshift_llm_provider::{
    AppliedRefusals, CapabilityAutodiscovery, DataCollectionPolicy, DecisionWireFormat, LlmError,
    LlmRequest, OpenRouterAttribution, ProviderHealthStatus, ProviderHealthTracker,
    ProviderRoutingPreferences, ProviderRoutingSort, ProviderWire, ProviderWireConfig,
    ReasoningEncoding, ReasoningRequestConfig, RequestValidationError, StreamEvent,
    apply_openrouter_attribution, discover_from_models_payload, render_chat_completions_json,
    render_responses_json,
};
use tokio::net::TcpListener;
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

async fn spawn_mock_server(router: Router) -> Result<SocketAddr, Box<dyn Error + Send + Sync>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    drop(tokio::spawn(async move {
        if let Err(err) = axum::serve(listener, router).await {
            tracing::debug!(error = %err, "mock server exited");
        }
    }));
    Ok(addr)
}

#[test]
fn autodiscovery_distinguishes_openrouter_generic_openai_and_local_decision_servers() -> TestResult
{
    let openrouter_payload = br#"{"data":[
        {"id":"anthropic/claude-sonnet-4.5","context_length":200000,"architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},"pricing":{"prompt":"0.000003","completion":"0.000015"},"supported_parameters":["tools","reasoning"]},
        {"id":"typesafe/jev-latest","architecture":{"input_modalities":["text"],"output_modalities":["decision"]},"pricing":{"prompt":"0.000000042","completion":"0"}}
    ]}"#;
    let or_url = NormalizedBaseUrl::parse("https://openrouter.ai/api/v1")?;
    let or_caps = discover_from_models_payload(&or_url, openrouter_payload, 1_700_000_000)?;
    assert!(or_caps.rich_model_catalog());
    assert!(or_caps.supports_responses());
    assert!(or_caps.supports_decisions());
    assert_eq!(
        or_caps.decision_endpoint_path.as_deref(),
        Some("/api/alpha/decisions")
    );
    assert_eq!(
        or_caps.decision_wire_format,
        Some(DecisionWireFormat::OpenRouterAlpha)
    );
    assert!(or_caps.supports_usage_cost());
    assert!(or_caps.supports_reasoning_details());
    assert!(or_caps.supports_provider_routing());
    assert_eq!(or_caps.discovered_at_ms, 1_700_000_000);

    let generic_payload =
        br#"{"data":[{"id":"llama3.2","owned_by":"local","created":1700000000}]}"#;
    let generic_url = NormalizedBaseUrl::parse("http://127.0.0.1:11434/v1")?;
    let generic_caps = discover_from_models_payload(&generic_url, generic_payload, 42)?;
    assert!(!generic_caps.rich_model_catalog());
    assert!(!generic_caps.supports_responses());
    assert!(!generic_caps.supports_decisions());
    assert_eq!(generic_caps.decision_endpoint_path, None);
    assert_eq!(generic_caps.decision_wire_format, None);
    assert!(!generic_caps.supports_usage_cost());
    assert!(!generic_caps.supports_provider_routing());

    let local_decision_payload = br#"{"data":[
        {"id":"Decision-1.0-Kai-0.6B","owned_by":"vllm-sr"},
        {"id":"Decision-1.0-Eos-0.8B","owned_by":"vllm-sr"}
    ]}"#;
    let local_url = NormalizedBaseUrl::parse("http://127.0.0.1:8000/v1")?;
    let local_caps = discover_from_models_payload(&local_url, local_decision_payload, 99)?;
    assert!(!local_caps.rich_model_catalog());
    assert!(local_caps.supports_decisions());
    assert_eq!(
        local_caps.decision_wire_format,
        Some(DecisionWireFormat::OpenDecision)
    );
    assert_eq!(
        local_caps.decision_endpoint_path.as_deref(),
        Some("/v1/decisions")
    );
    Ok(())
}

#[tokio::test]
async fn autodiscovery_caches_invalidates_and_safely_probes_optional_endpoints() -> TestResult {
    let app = Router::new()
        .route(
            "/v1/models",
            get(|| async { r#"{"data":[{"id":"local-chat-model","owned_by":"local"}]}"# }),
        )
        .route(
            "/v1/responses",
            options(|| async {
                let mut headers = HeaderMap::new();
                drop(headers.insert(ALLOW, HeaderValue::from_static("POST, OPTIONS")));
                (StatusCode::NO_CONTENT, headers)
            }),
        )
        .route(
            "/v1/decisions",
            options(|| async { (StatusCode::NOT_FOUND, "") }),
        );
    let addr = spawn_mock_server(app).await?;

    let instance_id = ProviderInstanceId::parse("local-probed")?;
    let config = ProviderWireConfig::new(
        instance_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
    );
    let wire = ProviderWire::new(config)?;
    let discovery = CapabilityAutodiscovery::new();

    let (caps, models) = discovery
        .discover(&wire, true, CancellationToken::new())
        .await?;
    assert!(caps.supports_responses());
    assert!(!caps.supports_decisions());
    assert_eq!(models.len(), 1);
    assert_eq!(
        models[0].metadata.capability_source,
        CapabilitySource::Inferred
    );
    assert_eq!(
        wire.health().discovery_status(&instance_id),
        ProviderHealthStatus::Healthy
    );

    assert_eq!(discovery.cached_count(), 1);
    assert_eq!(discovery.cached(&instance_id), Some(caps));
    discovery.remove_instance(&instance_id);
    assert_eq!(discovery.cached(&instance_id), None);
    assert_eq!(discovery.cached_count(), 0);
    Ok(())
}

#[test]
fn routing_preferences_and_attribution_headers_serialize_and_reject_unsafe_values() -> TestResult {
    let history = FoldedHistory {
        system_prefix: Vec::new(),
        messages: vec![NeutralMessage {
            role: Role::User,
            parts: vec![ContentPart::Text(String::from("Ping"))],
        }],
        active_compaction_cut: None,
    };

    let routing = ProviderRoutingPreferences {
        order: vec![String::from("Anthropic"), String::from("Amazon Bedrock")],
        only: vec![String::from("Anthropic")],
        ignore: vec![String::from("Unreliable")],
        allow_fallbacks: Some(false),
        require_parameters: Some(true),
        data_collection: Some(DataCollectionPolicy::Deny),
        zdr: Some(true),
        sort: Some(ProviderRoutingSort::Latency),
    };

    let mut chat_req = LlmRequest::new(
        "anthropic/claude-sonnet-4.5",
        WireFormat::ChatCompletions,
        history.clone(),
    );
    chat_req.provider_routing = Some(routing.clone());
    let chat_json = render_chat_completions_json(&chat_req, &AppliedRefusals::default())?;
    assert!(chat_json.contains(
        r#""provider":{"order":["Anthropic","Amazon Bedrock"],"only":["Anthropic"],"ignore":["Unreliable"],"allow_fallbacks":false,"require_parameters":true,"data_collection":"deny","zdr":true,"sort":"latency"}"#
    ));

    let mut resp_req = LlmRequest::new("openai/gpt-5", WireFormat::Responses, history.clone());
    resp_req.provider_routing = Some(routing);
    let resp_json = render_responses_json(&resp_req, &AppliedRefusals::default())?;
    assert!(resp_json.contains(r#""data_collection":"deny","zdr":true,"sort":"latency""#));

    let mut bad_req = LlmRequest::new("openai/gpt-5", WireFormat::ChatCompletions, history);
    bad_req.provider_routing = Some(ProviderRoutingPreferences {
        order: vec![String::from("   ")],
        ..ProviderRoutingPreferences::default()
    });
    assert!(matches!(
        render_chat_completions_json(&bad_req, &AppliedRefusals::default()),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidProviderRoutingSlug
        })
    ));

    let mut wire_cfg = ProviderWireConfig::new(
        ProviderInstanceId::parse("openrouter-main")?,
        NormalizedBaseUrl::parse("https://openrouter.ai/api/v1")?,
    );
    let ok_attr = OpenRouterAttribution::new(
        Some(String::from("https://beamshift.example")),
        Some(String::from("Beamshift")),
    );
    apply_openrouter_attribution(&mut wire_cfg, &ok_attr)?;
    assert_eq!(wire_cfg.custom_headers.len(), 2);

    let bad_referer = OpenRouterAttribution::new(Some(String::from("/home/user/project")), None);
    assert!(bad_referer.to_headers().is_err());

    let secret_title =
        OpenRouterAttribution::new(None, Some(String::from("Beamshift sk-or-v1-secret")));
    assert!(secret_title.to_headers().is_err());

    let path_title = OpenRouterAttribution::new(None, Some(String::from("/home/alice/workspace")));
    assert!(path_title.to_headers().is_err());
    Ok(())
}

fn build_reasoning_history() -> Result<FoldedHistory, Box<dyn Error + Send + Sync>> {
    let origin = ReasoningOrigin::try_new("openrouter-live", "anthropic/claude-sonnet-4.5")?;
    let prior_reasoning = ReasoningPart::try_new(ReasoningPartInput {
        origin,
        id: Some(String::from("r0")),
        text: None,
        summary: Some(String::from("prior step")),
        encrypted: Some(String::from("enc_prior_blob")),
        signature: Some(String::from("sig_prior")),
        scheme: Some(String::from("anthropic-claude-v1")),
        output_position: Some(0),
    })?;
    Ok(FoldedHistory {
        system_prefix: Vec::new(),
        messages: vec![
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("Step 1"))],
            },
            NeutralMessage {
                role: Role::Assistant,
                parts: vec![
                    ContentPart::ReasoningPart(prior_reasoning),
                    ContentPart::Text(String::from("Ack")),
                ],
            },
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("Step 2"))],
            },
        ],
        active_compaction_cut: None,
    })
}

fn build_openrouter_test_wire(
    addr: SocketAddr,
) -> Result<ProviderWire, Box<dyn Error + Send + Sync>> {
    let mut cfg = ProviderWireConfig::new(
        ProviderInstanceId::parse("openrouter-live")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/api/v1"))?,
    );
    cfg.provider_routing = Some(ProviderRoutingPreferences {
        zdr: Some(true),
        sort: Some(ProviderRoutingSort::Price),
        ..ProviderRoutingPreferences::default()
    });
    Ok(ProviderWire::with_shared_state(
        cfg,
        Arc::new(ProviderHealthTracker::new()),
        Arc::new(beamshift_llm_provider::LearnedRefusals::new()),
        Arc::new(
            beamshift_llm_provider::OpenRouterModelMetadataEnricher::with_responses_support(true),
        ),
    )?)
}

#[tokio::test]
async fn openrouter_streaming_chat_echoes_reasoning_details_sends_routing_and_captures_cost()
-> TestResult {
    let seen_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let chat_route = {
        let seen_bodies = Arc::clone(&seen_bodies);
        post(move |body: String| {
            let seen_bodies = Arc::clone(&seen_bodies);
            async move {
                seen_bodies.lock().await.push(body);
                let sse = concat!(
                    "data: {\"id\":\"gen-1\",\"choices\":[{\"delta\":{\"reasoning_details\":[{\"id\":\"r1\",\"type\":\"reasoning.encrypted\",\"data\":\"enc_out_1\",\"signature\":\"sig_out\",\"format\":\"anthropic-claude-v1\",\"index\":0}]}}]}\n\n",
                    "data: {\"id\":\"gen-1\",\"choices\":[{\"delta\":{\"content\":\"Done.\"},\"finish_reason\":\"stop\"}]}\n\n",
                    "data: {\"id\":\"gen-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":20,\"cost\":0.000123456}}\n\n",
                    "data: [DONE]\n\n"
                );
                (StatusCode::OK, [(CONTENT_TYPE, "text/event-stream")], sse).into_response()
            }
        })
    };

    let app = Router::new().route("/api/v1/chat/completions", chat_route);
    let addr = spawn_mock_server(app).await?;
    let wire = build_openrouter_test_wire(addr)?;

    let mut req = LlmRequest::new(
        "anthropic/claude-sonnet-4.5",
        WireFormat::ChatCompletions,
        build_reasoning_history()?,
    );
    req.request_kind = RequestKind::Chat;
    req.reasoning = Some(ReasoningRequestConfig {
        effort: Some(ReasoningEffort::High),
        enabled: Some(true),
        encoding: ReasoningEncoding::EnabledField,
        echo_reasoning_details: true,
    });

    let mut stream = wire.stream(req).await?;
    let mut events = Vec::new();
    while let Some(ev) = stream.next_event().await {
        events.push(ev?);
    }

    assert!(events.iter().any(|ev| matches!(
        ev,
        StreamEvent::ReasoningDelta(delta) if delta.encrypted.as_deref() == Some("enc_out_1")
    )));
    let stream_cost = events
        .iter()
        .find_map(|ev| match ev {
            StreamEvent::Finish { usage, .. } => usage.as_ref().and_then(|u| u.reported_cost),
            _ => None,
        })
        .ok_or("missing streaming reported_cost")?;
    assert_eq!(stream_cost.currency, Currency::Usd);
    assert_eq!(stream_cost.amount, MoneyAmount::from_picos(123_456_000));

    let bodies = seen_bodies.lock().await;
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains(r#""data":"enc_prior_blob""#));
    assert!(bodies[0].contains(r#""provider":{"zdr":true,"sort":"price"}"#));
    Ok(())
}

#[tokio::test]
async fn openrouter_non_streaming_chat_and_responses_capture_reasoning_and_cost() -> TestResult {
    let seen_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let chat_route = {
        let seen_bodies = Arc::clone(&seen_bodies);
        post(move |body: String| {
            let seen_bodies = Arc::clone(&seen_bodies);
            async move {
                seen_bodies.lock().await.push(body);
                let json = r#"{
                    "id":"gen-2",
                    "model":"anthropic/claude-sonnet-4.5",
                    "choices":[{
                        "finish_reason":"stop",
                        "message":{
                            "role":"assistant",
                            "content":"Non-stream ok.",
                            "reasoning_details":[{
                                "id":"r2",
                                "type":"reasoning.encrypted",
                                "summary":"checked inputs",
                                "data":"enc_nonstream_blob",
                                "signature":"sig_ns",
                                "format":"anthropic-claude-v1",
                                "index":0
                            }]
                        }
                    }],
                    "usage":{"prompt_tokens":50,"completion_tokens":10,"cost":0.0000789}
                }"#;
                (StatusCode::OK, [(CONTENT_TYPE, "application/json")], json)
            }
        })
    };
    let responses_route = post(|| async {
        let json = r#"{
            "id":"resp-nonstream-1",
            "model":"openai/gpt-5",
            "status":"completed",
            "output":[
                {"type":"reasoning","id":"rs_ns","summary":[{"text":"thought"}],"encrypted_content":"enc_resp_1"},
                {"type":"message","content":[{"type":"output_text","text":"Responses ok."}]}
            ],
            "usage":{"input_tokens":80,"output_tokens":15,"cost":0.0004567}
        }"#;
        (StatusCode::OK, [(CONTENT_TYPE, "application/json")], json)
    });

    let app = Router::new()
        .route("/api/v1/chat/completions", chat_route)
        .route("/api/v1/responses", responses_route);
    let addr = spawn_mock_server(app).await?;
    let wire = build_openrouter_test_wire(addr)?;
    let history = build_reasoning_history()?;

    let chat_req = LlmRequest::new(
        "anthropic/claude-sonnet-4.5",
        WireFormat::ChatCompletions,
        history.clone(),
    );
    let non_stream = wire.complete(chat_req).await?;
    assert_eq!(non_stream.text.as_deref(), Some("Non-stream ok."));
    assert_eq!(
        non_stream.reasoning[0].encrypted.as_deref(),
        Some("enc_nonstream_blob")
    );
    assert_eq!(
        non_stream
            .usage
            .as_ref()
            .and_then(|u| u.reported_cost)
            .map(|c| c.amount),
        Some(MoneyAmount::from_picos(78_900_000))
    );

    let resp_req = LlmRequest::new("openai/gpt-5", WireFormat::Responses, history);
    let non_stream_resp = wire.complete(resp_req).await?;
    assert_eq!(non_stream_resp.text.as_deref(), Some("Responses ok."));
    assert_eq!(
        non_stream_resp.reasoning[0].encrypted.as_deref(),
        Some("enc_resp_1")
    );
    assert_eq!(
        non_stream_resp
            .usage
            .as_ref()
            .and_then(|u| u.reported_cost)
            .map(|c| c.amount),
        Some(MoneyAmount::from_picos(456_700_000))
    );

    let bodies = seen_bodies.lock().await;
    assert_eq!(bodies.len(), 1);
    assert!(bodies[0].contains(r#""stream":false"#));
    assert!(!bodies[0].contains(r#""stream_options""#));
    Ok(())
}
