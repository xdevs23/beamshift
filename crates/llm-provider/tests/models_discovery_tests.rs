// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::HeaderMap;
use axum::http::header::AUTHORIZATION;
use axum::routing::get;
use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, DeclaredCapabilities, ProviderInstanceId, RequestKind,
    WireFormat,
};
use beamshift_core::llm::{NormalizedBaseUrl, ProviderHeader, SecretString};
use beamshift_llm_provider::{
    DiscoveredModel, LearnedRefusals, ModelMetadataEnricher, ProviderHealthTracker, ProviderWire,
    ProviderWireConfig, RawModelEntry,
};
use serde::Deserialize;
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

#[derive(Debug, Deserialize)]
struct CustomVendorFields {
    context_length: Option<u64>,
    supports_tools: Option<bool>,
}

struct CustomTestEnricher;

impl ModelMetadataEnricher for CustomTestEnricher {
    fn enrich(&self, raw: &RawModelEntry, model: &mut DiscoveredModel) {
        if let Ok(extra) = raw.deserialize_raw::<CustomVendorFields>() {
            model.metadata.capability_source = CapabilitySource::Fetched;
            model.metadata.capabilities.context_window = extra.context_length;
            if extra.supports_tools == Some(true) {
                model
                    .metadata
                    .capabilities
                    .set_feature(CapabilityFeature::ToolCalls, true);
            }
        }
    }
}

#[tokio::test]
async fn models_discovery_runs_custom_enricher_and_sends_redacted_auth_and_headers() -> TestResult {
    let seen_headers = Arc::new(Mutex::new(Vec::<(String, String)>::new()));
    let route = {
        let seen_headers = Arc::clone(&seen_headers);
        get(move |headers: HeaderMap| {
            let seen_headers = Arc::clone(&seen_headers);
            async move {
                let mut guard = seen_headers.lock().await;
                if let Some(auth) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok()) {
                    guard.push((String::from("authorization"), auth.to_owned()));
                }
                if let Some(title) = headers.get("x-title").and_then(|v| v.to_str().ok()) {
                    guard.push((String::from("x-title"), title.to_owned()));
                }
                r#"{"data":[{"id":"z-model","owned_by":"vendor","context_length":128000,"supports_tools":true},{"id":"a-model","owned_by":"vendor","context_length":32000}]}"#
            }
        })
    };

    let app = Router::new().route("/v1/models", route);
    let addr = spawn_mock_server(app).await?;

    let mut config = ProviderWireConfig::new(
        ProviderInstanceId::parse("openrouter-like")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
    );
    config.api_key = Some(SecretString::new("sk-super-secret-token-9999"));
    config
        .custom_headers
        .push(ProviderHeader::try_new("X-Title", "Beamshift")?);

    let debug_cfg = format!("{config:?}");
    assert!(!debug_cfg.contains("sk-super-secret-token-9999"));
    assert!(debug_cfg.contains("[REDACTED]"));

    let wire = ProviderWire::with_shared_state(
        config,
        Arc::new(ProviderHealthTracker::new()),
        Arc::new(LearnedRefusals::new()),
        Arc::new(CustomTestEnricher),
    )?;

    let models = wire.list_models(CancellationToken::new()).await?;
    assert_eq!(models.len(), 2);
    assert_eq!(models[0].id, "a-model");
    assert_eq!(models[0].metadata.capabilities.context_window, Some(32_000));
    assert_eq!(models[1].id, "z-model");
    assert_eq!(
        models[1].metadata.capabilities.context_window,
        Some(128_000)
    );
    assert!(models[1].metadata.capabilities.supports_tool_calls());
    assert_eq!(
        models[1].metadata.capability_source,
        CapabilitySource::Fetched
    );

    let captured = seen_headers.lock().await;
    assert!(captured.contains(&(
        String::from("authorization"),
        String::from("Bearer sk-super-secret-token-9999"),
    )));
    assert!(captured.contains(&(String::from("x-title"), String::from("Beamshift"))));
    Ok(())
}

struct FullCatalogEnricher;

impl ModelMetadataEnricher for FullCatalogEnricher {
    fn enrich(&self, _raw: &RawModelEntry, model: &mut DiscoveredModel) {
        model.metadata.capability_source = CapabilitySource::Fetched;
        model
            .metadata
            .capabilities
            .request_kinds
            .extend([RequestKind::Chat, RequestKind::Decision]);
        model.metadata.capabilities.supported_wire_formats.extend([
            WireFormat::ChatCompletions,
            WireFormat::Responses,
            WireFormat::Decisions,
        ]);
        model
            .metadata
            .capabilities
            .set_feature(CapabilityFeature::NativePdf, true);
    }
}

#[tokio::test]
async fn models_discovery_preserves_catalog_capabilities_until_request_time_resolution()
-> TestResult {
    let app = Router::new().route(
        "/v1/models",
        get(|| async { r#"{"data":[{"id":"multi-wire-model"}]}"# }),
    );
    let addr = spawn_mock_server(app).await?;

    let mut config = ProviderWireConfig::new(
        ProviderInstanceId::parse("local-llama")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
    );
    config.default_wire_format = Some(WireFormat::ChatCompletions);
    config.declared_capabilities = Some(DeclaredCapabilities {
        supports_reasoning: Some(true),
        context_window: Some(65_536),
        ..DeclaredCapabilities::default()
    });

    let wire = ProviderWire::with_shared_state(
        config,
        Arc::new(ProviderHealthTracker::new()),
        Arc::new(LearnedRefusals::new()),
        Arc::new(FullCatalogEnricher),
    )?;
    let models = wire.list_models(CancellationToken::new()).await?;
    assert_eq!(models.len(), 1);
    assert_eq!(models[0].id, "multi-wire-model");
    assert_eq!(
        models[0].metadata.capability_source,
        CapabilitySource::Fetched
    );
    assert!(
        models[0]
            .metadata
            .capabilities
            .request_kinds
            .contains(&RequestKind::Decision)
    );
    assert!(models[0].metadata.capabilities.supports_native_pdf());

    let resolved_responses =
        wire.resolve_model_capabilities(WireFormat::Responses, Some(&models[0].metadata), None);
    assert!(resolved_responses.capabilities.supports_reasoning());
    assert!(resolved_responses.capabilities.supports_native_pdf());
    assert_eq!(resolved_responses.capabilities.context_window, Some(65_536));
    assert_eq!(
        resolved_responses.sources.supports_reasoning,
        CapabilitySource::Declared
    );

    let resolved_decisions =
        wire.resolve_model_capabilities(WireFormat::Decisions, Some(&models[0].metadata), None);
    assert!(
        resolved_decisions
            .capabilities
            .request_kinds
            .contains(&RequestKind::Decision)
    );
    Ok(())
}
