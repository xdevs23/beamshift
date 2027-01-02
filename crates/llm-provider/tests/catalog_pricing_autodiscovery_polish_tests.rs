// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::header::ALLOW;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::routing::{get, options};
use beamshift_contracts::llm::{
    Currency, Modality, ModelSpecialization, MoneyAmount, ProviderInstanceId, ReportedCost,
    RequestKind, RequestUsage, WireFormat, calculate_request_spend,
};
use beamshift_core::llm::NormalizedBaseUrl;
use beamshift_llm_provider::{
    CapabilityAutodiscovery, DecisionWireFormat, OpenRouterModelMetadataEnricher, ProviderWire,
    ProviderWireConfig, discover_from_models_payload, parse_models_response,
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
fn malformed_optional_catalog_fields_do_not_break_decision_classification() -> TestResult {
    let payload = br#"{"data":[
        {
            "id":"typesafe/jev-latest",
            "context_length":-1,
            "endpoints":[{"path":"/api/alpha/decisions"},{"unknown":123}]
        },
        {
            "id":"Decision-1.0-Kai-0.6B",
            "context_length":32768.0,
            "top_provider":{"context_length":"bad"},
            "endpoints":[{"endpoint":"/v1/decisions"}]
        }
    ]}"#;

    let enricher = OpenRouterModelMetadataEnricher::with_responses_support(true);
    let models = parse_models_response(payload, &enricher, None)?;
    assert_eq!(models.len(), 2);

    let jev = models
        .iter()
        .find(|m| m.id == "typesafe/jev-latest")
        .ok_or("missing jev")?;
    assert_eq!(
        jev.metadata.capabilities.request_kinds,
        BTreeSet::from([RequestKind::Decision])
    );
    assert_eq!(
        jev.metadata.capabilities.supported_wire_formats,
        BTreeSet::from([WireFormat::Decisions])
    );

    let kai = models
        .iter()
        .find(|m| m.id == "Decision-1.0-Kai-0.6B")
        .ok_or("missing kai")?;
    assert_eq!(
        kai.metadata.capabilities.request_kinds,
        BTreeSet::from([RequestKind::Decision])
    );
    assert_eq!(
        kai.metadata.capabilities.supported_wire_formats,
        BTreeSet::from([WireFormat::Decisions])
    );

    let or_url = NormalizedBaseUrl::parse("https://openrouter.ai/api/v1")?;
    let caps = discover_from_models_payload(&or_url, payload, 123)?;
    assert!(caps.supports_decisions());
    assert_eq!(
        caps.decision_wire_format,
        Some(DecisionWireFormat::OpenRouterAlpha)
    );
    assert_eq!(
        caps.decision_endpoint_path.as_deref(),
        Some("/api/alpha/decisions")
    );
    Ok(())
}

#[test]
fn non_chat_output_modalities_are_not_misclassified_as_chat() -> TestResult {
    let payload = br#"{"data":[
        {
            "id":"cohere/rerank-v3",
            "architecture":{"input_modalities":["text"],"output_modalities":["rerank"]}
        },
        {
            "id":"openai/tts-1",
            "architecture":{"input_modalities":["text"],"output_modalities":["audio"]}
        },
        {
            "id":"black-forest-labs/flux-pro",
            "architecture":{"input_modalities":["text"],"output_modalities":["image"]}
        }
    ]}"#;

    let enricher = OpenRouterModelMetadataEnricher::with_responses_support(true);
    let models = parse_models_response(payload, &enricher, None)?;

    let rerank = models
        .iter()
        .find(|m| m.id == "cohere/rerank-v3")
        .ok_or("missing rerank")?;
    assert!(rerank.metadata.capabilities.output_modalities.is_empty());
    assert!(rerank.metadata.capabilities.request_kinds.is_empty());
    assert!(
        rerank
            .metadata
            .capabilities
            .supported_wire_formats
            .is_empty()
    );

    let tts = models
        .iter()
        .find(|m| m.id == "openai/tts-1")
        .ok_or("missing tts")?;
    assert_eq!(
        tts.metadata.capabilities.request_kinds,
        BTreeSet::from([RequestKind::Speech])
    );
    assert!(tts.metadata.capabilities.supported_wire_formats.is_empty());
    assert!(
        tts.metadata
            .capabilities
            .specializations
            .contains(&ModelSpecialization::Audio)
    );

    let flux = models
        .iter()
        .find(|m| m.id == "black-forest-labs/flux-pro")
        .ok_or("missing flux")?;
    assert_eq!(
        flux.metadata.capabilities.output_modalities,
        BTreeSet::from([Modality::Image])
    );
    assert!(
        !flux
            .metadata
            .capabilities
            .request_kinds
            .contains(&RequestKind::Chat)
    );
    assert!(flux.metadata.capabilities.supported_wire_formats.is_empty());
    Ok(())
}

#[test]
fn openrouter_pricing_omits_per_image_token_rate_and_keeps_internal_reasoning_honest() -> TestResult
{
    let payload = br#"{"data":[
        {
            "id":"vendor/vision-model",
            "architecture":{"input_modalities":["text","image"],"output_modalities":["text"]},
            "pricing":{"prompt":"0.000003","completion":"0.000015","image":"0.0048"}
        },
        {
            "id":"vendor/ir-only",
            "architecture":{"input_modalities":["text"],"output_modalities":["text"]},
            "pricing":{"internal_reasoning":"0.00002"}
        },
        {
            "id":"vendor/ir-divergent",
            "architecture":{"input_modalities":["text"],"output_modalities":["text"]},
            "pricing":{"prompt":"0.000003","completion":"0.000015","internal_reasoning":"0.000030"}
        },
        {
            "id":"vendor/ir-divergent-no-prompt",
            "architecture":{"input_modalities":["text"],"output_modalities":["text"]},
            "pricing":{"completion":"0.000015","internal_reasoning":"0.000030"}
        }
    ]}"#;

    let enricher = OpenRouterModelMetadataEnricher::new();
    let models = parse_models_response(payload, &enricher, None)?;
    let find = |id: &str| models.iter().find(|m| m.id == id);

    let vision = find("vendor/vision-model").ok_or("missing vision")?;
    let vision_pricing = vision
        .metadata
        .pricing
        .as_ref()
        .ok_or("missing vision pricing")?;
    assert_eq!(vision_pricing.image_input_per_token, None);

    let img_spend = calculate_request_spend(
        &RequestUsage {
            input_tokens: 2000,
            output_tokens: 100,
            image_input: Some(1600),
            ..RequestUsage::default()
        },
        Some(vision_pricing),
    )?;
    assert!(img_spend.incomplete);

    let reported_spend = calculate_request_spend(
        &RequestUsage {
            input_tokens: 2000,
            output_tokens: 100,
            image_input: Some(1600),
            reported_cost: Some(ReportedCost {
                currency: Currency::Usd,
                amount: MoneyAmount::from_decimal_str("0.006")?,
            }),
            ..RequestUsage::default()
        },
        Some(vision_pricing),
    )?;
    assert!(!reported_spend.incomplete);

    let ir_only = find("vendor/ir-only").ok_or("missing ir-only")?;
    assert!(!ir_only.metadata.capabilities.priced);
    assert!(ir_only.metadata.pricing.is_none());

    let ir_div = find("vendor/ir-divergent").ok_or("missing ir-divergent")?;
    assert!(ir_div.metadata.capabilities.priced);
    let ir_div_pricing = ir_div
        .metadata
        .pricing
        .as_ref()
        .ok_or("missing ir-div pricing")?;
    assert!(ir_div_pricing.input_per_token.is_some());
    assert_eq!(ir_div_pricing.output_per_token, None);

    let ir_div_no_prompt =
        find("vendor/ir-divergent-no-prompt").ok_or("missing ir-div-no-prompt")?;
    assert!(!ir_div_no_prompt.metadata.capabilities.priced);
    assert!(ir_div_no_prompt.metadata.pricing.is_none());
    Ok(())
}

#[test]
fn generic_api_v1_with_context_length_is_not_misclassified_as_openrouter() -> TestResult {
    let payload = br#"{"data":[{"id":"llama-3.1-8b","owned_by":"vllm","context_length":131072}]}"#;
    let url = NormalizedBaseUrl::parse("http://127.0.0.1:8080/api/v1")?;
    let caps = discover_from_models_payload(&url, payload, 1000)?;
    assert!(!caps.rich_model_catalog());
    assert!(!caps.supports_responses());
    assert!(!caps.supports_usage_cost());
    assert!(!caps.supports_reasoning_details());
    assert!(!caps.supports_provider_routing());
    assert!(!caps.supports_decisions());
    Ok(())
}

fn build_options_probe_router(probed_paths: Arc<Mutex<Vec<String>>>) -> Router {
    Router::new()
        .route(
            "/cors-only/v1/models",
            get(|| async { r#"{"data":[{"id":"m1"}]}"# }),
        )
        .route(
            "/cors-only/v1/responses",
            options(|| async { (StatusCode::OK, "") }),
        )
        .route(
            "/cors-only/v1/decisions",
            options(|| async {
                let mut h = HeaderMap::new();
                drop(h.insert(ALLOW, HeaderValue::from_static("POST")));
                (StatusCode::UNAUTHORIZED, h)
            }),
        )
        .route(
            "/redirect-err/v1/models",
            get(|| async { r#"{"data":[{"id":"m2"}]}"# }),
        )
        .route(
            "/redirect-err/v1/responses",
            options(|| async {
                let mut h = HeaderMap::new();
                drop(h.insert(ALLOW, HeaderValue::from_static("POST")));
                (StatusCode::MOVED_PERMANENTLY, h)
            }),
        )
        .route(
            "/redirect-err/v1/decisions",
            options(|| async {
                let mut h = HeaderMap::new();
                drop(h.insert(ALLOW, HeaderValue::from_static("POST")));
                (StatusCode::BAD_GATEWAY, h)
            }),
        )
        .route(
            "/v1/models",
            get(|| async { r#"{"data":[{"id":"local-chat","context_length":8192}]}"# }),
        )
        .route(
            "/v1/responses",
            options(|| async {
                let mut h = HeaderMap::new();
                drop(h.insert(ALLOW, HeaderValue::from_static("POST, OPTIONS")));
                (StatusCode::NO_CONTENT, h)
            }),
        )
        .route(
            "/v1/decisions",
            options({
                let paths = Arc::clone(&probed_paths);
                move || {
                    let paths = Arc::clone(&paths);
                    async move {
                        paths.lock().await.push(String::from("/v1/decisions"));
                        let mut h = HeaderMap::new();
                        drop(h.insert(ALLOW, HeaderValue::from_static("POST, OPTIONS")));
                        (StatusCode::NO_CONTENT, h)
                    }
                }
            }),
        )
        .route(
            "/api/alpha/decisions",
            options(move || {
                let paths = Arc::clone(&probed_paths);
                async move {
                    paths
                        .lock()
                        .await
                        .push(String::from("/api/alpha/decisions"));
                    (StatusCode::NOT_FOUND, "")
                }
            }),
        )
}

#[tokio::test]
async fn options_probe_requires_2xx_and_allow_post_propagates_responses_and_probes_local_decisions()
-> TestResult {
    let probed_paths = Arc::new(Mutex::new(Vec::<String>::new()));
    let addr = spawn_mock_server(build_options_probe_router(Arc::clone(&probed_paths))).await?;
    let discovery = CapabilityAutodiscovery::new();

    let cors_wire = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("cors-only")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/cors-only/v1"))?,
    ))?;
    let (cors_caps, cors_models) = discovery
        .discover(&cors_wire, true, CancellationToken::new())
        .await?;
    assert!(!cors_caps.supports_responses());
    assert!(!cors_caps.supports_decisions());
    assert!(
        !cors_models[0]
            .metadata
            .capabilities
            .supported_wire_formats
            .contains(&WireFormat::Responses)
    );

    let err_wire = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("redirect-err")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/redirect-err/v1"))?,
    ))?;
    let (err_caps, _) = discovery
        .discover(&err_wire, true, CancellationToken::new())
        .await?;
    assert!(!err_caps.supports_responses());
    assert!(!err_caps.supports_decisions());

    let local_wire = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("local-v1-probe")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
    ))?;
    let (local_caps, local_models) = discovery
        .discover(&local_wire, true, CancellationToken::new())
        .await?;
    assert!(local_caps.supports_responses());
    assert!(local_caps.supports_decisions());
    assert_eq!(
        local_caps.decision_wire_format,
        Some(DecisionWireFormat::OpenDecision)
    );
    assert_eq!(
        local_caps.decision_endpoint_path.as_deref(),
        Some("/v1/decisions")
    );
    assert!(
        local_models[0]
            .metadata
            .capabilities
            .supported_wire_formats
            .contains(&WireFormat::Responses)
    );
    let seen = probed_paths.lock().await;
    assert_eq!(seen.as_slice(), &["/v1/decisions"]);
    Ok(())
}
