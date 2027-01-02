// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use axum::routing::{get, post};
use beamshift_contracts::llm::{
    HealthEndpointCategory, ProviderInstanceId, ReasoningOrigin, WireFormat,
};
use beamshift_core::ledger::Role;
use beamshift_core::llm::NormalizedBaseUrl;
use beamshift_ledger::projection::{
    ContentPart, FoldedHistory, NeutralMessage, ReasoningPart, ReasoningPartInput,
};
use beamshift_llm_provider::{
    ErrorClass, LearnedRefusals, LlmError, LlmRequest, OutageKind, ProviderHealthStatus,
    ProviderHealthTracker, ProviderWire, ProviderWireConfig, TimeoutStage,
};
use tokio::net::TcpListener;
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

fn simple_request(model: &str, wire_format: WireFormat) -> LlmRequest {
    LlmRequest::new(
        model,
        wire_format,
        FoldedHistory {
            system_prefix: Vec::new(),
            messages: vec![NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("ping"))],
            }],
            active_compaction_cut: None,
        },
    )
}

#[tokio::test]
async fn models_discovery_does_not_clear_chat_outage_and_records_body_read_failure() -> TestResult {
    let app = Router::new().route(
        "/v1/models",
        get(|| async { r#"{"data":[{"id":"gpt-5"}]}"# }),
    );
    let addr = spawn_mock_server(app).await?;

    let id = ProviderInstanceId::parse("sep-health")?;
    let health = Arc::new(ProviderHealthTracker::new());
    health.record_error(
        &id,
        HealthEndpointCategory::Chat,
        &LlmError::Quota {
            status: 402,
            message: String::from("no credits"),
        },
    );
    assert!(!health.is_available(&id, HealthEndpointCategory::Chat));

    let wire = ProviderWire::with_shared_state(
        ProviderWireConfig::new(
            id.clone(),
            NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
        ),
        Arc::clone(&health),
        Arc::new(LearnedRefusals::new()),
        Arc::new(beamshift_llm_provider::DefaultModelMetadataEnricher),
    )?;
    let models = wire.list_models(CancellationToken::new()).await?;
    assert_eq!(models.len(), 1);
    assert!(health.is_discovery_available(&id));
    assert!(matches!(
        health.status(&id, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Quota,
            ..
        }
    ));

    let bad_listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let bad_addr = bad_listener.local_addr()?;
    drop(std::thread::spawn(move || {
        use std::io::{Read, Write};
        if let Ok((mut stream, _)) = bad_listener.accept() {
            let mut buf = [0_u8; 512];
            drop(stream.read(&mut buf));
            drop(stream.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 500\r\n\r\n{\"data\":"));
            drop(stream);
        }
    }));

    let broken_id = ProviderInstanceId::parse("body-drop")?;
    let broken_wire = ProviderWire::with_shared_state(
        ProviderWireConfig::new(
            broken_id.clone(),
            NormalizedBaseUrl::parse(&format!("http://{bad_addr}/v1"))?,
        ),
        Arc::clone(&health),
        Arc::new(LearnedRefusals::new()),
        Arc::new(beamshift_llm_provider::DefaultModelMetadataEnricher),
    )?;
    let err = broken_wire.list_models(CancellationToken::new()).await;
    assert!(err.is_err());
    assert!(matches!(
        health.discovery_status(&broken_id),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Connectivity,
            ..
        }
    ));
    assert!(health.is_available(&broken_id, HealthEndpointCategory::Chat));
    Ok(())
}

#[test]
fn connect_and_tls_timeouts_trip_connectivity_outage_while_stream_timeouts_do_not() -> TestResult {
    let connect_err = LlmError::Timeout {
        stage: TimeoutStage::Connect,
    };
    let tls_err = LlmError::Timeout {
        stage: TimeoutStage::TlsHandshake,
    };
    let headers_err = LlmError::Timeout {
        stage: TimeoutStage::ResponseHeaders,
    };
    let idle_err = LlmError::Timeout {
        stage: TimeoutStage::StreamIdle,
    };

    assert_eq!(
        connect_err.classification(),
        ErrorClass::ProviderOutage(OutageKind::Connectivity)
    );
    assert_eq!(
        tls_err.classification(),
        ErrorClass::ProviderOutage(OutageKind::Connectivity)
    );
    assert_eq!(headers_err.classification(), ErrorClass::StreamError);
    assert_eq!(idle_err.classification(), ErrorClass::StreamError);

    let health = ProviderHealthTracker::new();
    let id = ProviderInstanceId::parse("timeout-health")?;
    health.record_error(&id, HealthEndpointCategory::Chat, &headers_err);
    assert!(health.is_available(&id, HealthEndpointCategory::Chat));
    health.record_error(&id, HealthEndpointCategory::Chat, &connect_err);
    assert!(matches!(
        health.status(&id, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Connectivity,
            ..
        }
    ));
    Ok(())
}

fn sse_ok(payload: &'static str) -> Response<Body> {
    Response::builder()
        .header(CONTENT_TYPE, "text/event-stream")
        .body(Body::from(payload))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

#[tokio::test]
async fn inline_numeric_error_codes_and_server_error_classify_accurately() -> TestResult {
    let app = Router::new()
        .route(
            "/chat-429/chat/completions",
            post(|| async {
                sse_ok("data: {\"error\":{\"code\":429,\"message\":\"rate limited\"}}\n\n")
            }),
        )
        .route(
            "/chat-503/chat/completions",
            post(|| async {
                sse_ok("data: {\"error\":{\"code\":503,\"message\":\"overloaded\"}}\n\n")
            }),
        )
        .route(
            "/resp-401/responses",
            post(|| async {
                sse_ok(
                    "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"error\":{\"code\":401,\"message\":\"unauthorized\"}}}\n\n",
                )
            }),
        )
        .route(
            "/resp-server/responses",
            post(|| async {
                sse_ok(
                    "event: error\ndata: {\"type\":\"error\",\"error\":{\"code\":\"server_error\",\"message\":\"internal boom\"}}\n\n",
                )
            }),
        );
    let addr = spawn_mock_server(app).await?;

    let w1 = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("inline-429")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/chat-429"))?,
    ))?;
    let mut s1 = w1
        .stream(simple_request("m1", WireFormat::ChatCompletions))
        .await?;
    assert!(matches!(
        s1.next_event().await,
        Some(Err(LlmError::Throttle { status: 429, .. }))
    ));

    let id2 = ProviderInstanceId::parse("inline-503")?;
    let w2 = ProviderWire::new(ProviderWireConfig::new(
        id2.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/chat-503"))?,
    ))?;
    let mut s2 = w2
        .stream(simple_request("m1", WireFormat::ChatCompletions))
        .await?;
    assert!(matches!(
        s2.next_event().await,
        Some(Err(LlmError::Connectivity { .. }))
    ));
    assert!(matches!(
        w2.health().status(&id2, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Connectivity,
            ..
        }
    ));

    let id3 = ProviderInstanceId::parse("inline-401")?;
    let w3 = ProviderWire::new(ProviderWireConfig::new(
        id3.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/resp-401"))?,
    ))?;
    let mut s3 = w3
        .stream(simple_request("m1", WireFormat::Responses))
        .await?;
    assert!(matches!(
        s3.next_event().await,
        Some(Err(LlmError::Auth { status: 401, .. }))
    ));
    assert!(matches!(
        w3.health().status(&id3, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Auth,
            ..
        }
    ));

    let id4 = ProviderInstanceId::parse("inline-srv")?;
    let w4 = ProviderWire::new(ProviderWireConfig::new(
        id4.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/resp-server"))?,
    ))?;
    let mut s4 = w4
        .stream(simple_request("m1", WireFormat::Responses))
        .await?;
    assert!(matches!(
        s4.next_event().await,
        Some(Err(LlmError::Connectivity { .. }))
    ));
    assert!(matches!(
        w4.health().status(&id4, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Connectivity,
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn too_many_images_attributes_rejecting_provider_and_extracts_only_cap_phrasing() -> TestResult
{
    let app = Router::new()
        .route(
            "/model-digits/chat/completions",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"code":"too_many_images","message":"Model llama-3.2 and gpt-4o received too many images"}}"#,
                )
            }),
        )
        .route(
            "/cap-phrasing/chat/completions",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"message":"You provided 25 images, maximum is 10 for gpt-4o"}}"#,
                )
            }),
        );
    let addr = spawn_mock_server(app).await?;

    let prior_origin = ReasoningOrigin::try_new("earlier-provider", "earlier-model")?;
    let prior_reasoning = ReasoningPart::try_new(ReasoningPartInput {
        origin: prior_origin,
        id: Some(String::from("r0")),
        text: Some(String::from("old thought")),
        summary: None,
        encrypted: None,
        signature: None,
        scheme: None,
        output_position: Some(0),
    })?;
    let history = FoldedHistory {
        system_prefix: Vec::new(),
        messages: vec![
            NeutralMessage {
                role: Role::Assistant,
                parts: vec![ContentPart::ReasoningPart(prior_reasoning)],
            },
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("imgs"))],
            },
        ],
        active_compaction_cut: None,
    };

    let w1 = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("rejecting-inst")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/model-digits"))?,
    ))?;
    let Err(LlmError::TooManyImages { limit, origin, .. }) = w1
        .stream(LlmRequest::new(
            "gpt-4o",
            WireFormat::ChatCompletions,
            history.clone(),
        ))
        .await
    else {
        return Err("expected TooManyImages".into());
    };
    assert_eq!(limit.max_items, None);
    let origin = origin.ok_or("expected rejecting origin")?;
    assert_eq!(origin.provider(), "rejecting-inst");
    assert_eq!(origin.model(), "gpt-4o");

    let w2 = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("cap-inst")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/cap-phrasing"))?,
    ))?;
    let Err(LlmError::TooManyImages { limit, .. }) = w2
        .stream(LlmRequest::new(
            "gpt-4o",
            WireFormat::ChatCompletions,
            history,
        ))
        .await
    else {
        return Err("expected TooManyImages".into());
    };
    assert_eq!(limit.max_items, Some(10));
    Ok(())
}
