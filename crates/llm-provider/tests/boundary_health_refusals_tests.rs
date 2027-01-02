// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use beamshift_contracts::llm::{HealthEndpointCategory, Modality, ProviderInstanceId, WireFormat};
use beamshift_core::ledger::Role;
use beamshift_core::llm::NormalizedBaseUrl;
use beamshift_ledger::projection::{ContentPart, FoldedHistory, InlineMedia, NeutralMessage};
use beamshift_llm_provider::{
    LearnedRefusalFlag, LearnedRefusals, LlmError, LlmRequest, OutageKind, ProviderHealthStatus,
    ProviderHealthTracker, ProviderWire, ProviderWireConfig, StreamEvent,
};
use bytes::Bytes;
use tokio::net::TcpListener;
use tokio::sync::{Mutex, mpsc};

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

type ChunkRxSlot = Arc<Mutex<Option<mpsc::Receiver<Result<Bytes, std::io::Error>>>>>;

fn build_hold_and_finish_router(rx_slot: ChunkRxSlot) -> Router {
    let hold_route = post(move || {
        let rx_slot = Arc::clone(&rx_slot);
        async move {
            let maybe_rx = rx_slot.lock().await.take();
            let stream = futures_util::stream::unfold(maybe_rx, |mut slot| async move {
                let rx = slot.as_mut()?;
                let item = rx.recv().await?;
                Some((item, slot))
            });
            let body = Body::from_stream(stream);
            let mut builder = Response::builder();
            builder = builder.header(CONTENT_TYPE, "text/event-stream");
            match builder.body(body) {
                Ok(response) => response,
                Err(_) => Response::new(Body::empty()),
            }
        }
    });

    let finish_route = post(|| async {
        let sse = concat!(
            "data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\n",
            "data: [DONE]\n\n",
        );
        let mut builder = Response::builder();
        builder = builder.header(CONTENT_TYPE, "text/event-stream");
        match builder.body(Body::from(sse)) {
            Ok(response) => response,
            Err(_) => Response::new(Body::empty()),
        }
    });

    Router::new()
        .route("/hold/chat/completions", hold_route)
        .route("/finish/chat/completions", finish_route)
}

#[tokio::test]
async fn stream_boundary_raii_drop_clears_inflight_and_reports_health_before_finish() -> TestResult
{
    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let rx_slot = Arc::new(Mutex::new(Some(chunk_rx)));
    let addr = spawn_mock_server(build_hold_and_finish_router(rx_slot)).await?;

    let instance_id = ProviderInstanceId::parse("raii-test")?;
    let health = Arc::new(ProviderHealthTracker::new());

    let hold_wire = ProviderWire::with_shared_state(
        ProviderWireConfig::new(
            instance_id.clone(),
            NormalizedBaseUrl::parse(&format!("http://{addr}/hold"))?,
        ),
        Arc::clone(&health),
        Arc::new(LearnedRefusals::new()),
        Arc::new(beamshift_llm_provider::DefaultModelMetadataEnricher),
    )?;

    let req = LlmRequest::new(
        "m1",
        WireFormat::ChatCompletions,
        FoldedHistory {
            system_prefix: Vec::new(),
            messages: vec![NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("hi"))],
            }],
            active_compaction_cut: None,
        },
    );

    let mut held_stream = hold_wire.stream(req.clone()).await?;
    assert_eq!(health.in_flight_count(), 1);
    chunk_tx
        .send(Ok(Bytes::from_static(
            b"data: {\"id\":\"h1\",\"choices\":[{\"delta\":{\"content\":\"part\"}}]}\n\n",
        )))
        .await?;
    let first = held_stream.next_event().await.ok_or("missing delta")??;
    assert_eq!(first, StreamEvent::TextDelta(String::from("part")));
    assert_eq!(health.in_flight_count(), 1);

    drop(held_stream);
    assert_eq!(health.in_flight_count(), 0);
    assert!(
        tokio::time::timeout(Duration::from_secs(2), chunk_tx.closed())
            .await
            .is_ok(),
        "server should observe client disconnect immediately when StreamBoundary drops"
    );
    drop(chunk_tx);

    health.record_error(
        &instance_id,
        HealthEndpointCategory::Chat,
        &LlmError::Auth {
            status: 401,
            message: String::from("expired"),
        },
    );
    assert!(!health.is_available(&instance_id, HealthEndpointCategory::Chat));

    let finish_wire = ProviderWire::with_shared_state(
        ProviderWireConfig::new(
            instance_id.clone(),
            NormalizedBaseUrl::parse(&format!("http://{addr}/finish"))?,
        ),
        Arc::clone(&health),
        Arc::new(LearnedRefusals::new()),
        Arc::new(beamshift_llm_provider::DefaultModelMetadataEnricher),
    )?;
    let mut finish_stream = finish_wire.stream(req).await?;
    let ev1 = finish_stream.next_event().await.ok_or("missing text")??;
    assert_eq!(ev1, StreamEvent::TextDelta(String::from("done")));
    let ev2 = finish_stream.next_event().await.ok_or("missing finish")??;
    assert!(matches!(ev2, StreamEvent::Finish { .. }));

    assert_eq!(
        health.status(&instance_id, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Healthy
    );
    assert_eq!(health.in_flight_count(), 0);
    drop(finish_stream);
    Ok(())
}

#[tokio::test]
async fn throttle_429_does_not_trip_breaker_while_auth_quota_and_503_do() -> TestResult {
    let app = Router::new()
        .route(
            "/throttle/chat/completions",
            post(|| async {
                let mut headers = HeaderMap::new();
                if let Ok(val) = "12".parse() {
                    drop(headers.insert(RETRY_AFTER, val));
                }
                (
                    StatusCode::TOO_MANY_REQUESTS,
                    headers,
                    r#"{"error":{"message":"slow down","type":"rate_limit_error"}}"#,
                )
            }),
        )
        .route(
            "/auth/chat/completions",
            post(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    r#"{"error":{"message":"bad key","code":"invalid_api_key"}}"#,
                )
            }),
        )
        .route(
            "/quota/chat/completions",
            post(|| async {
                (
                    StatusCode::PAYMENT_REQUIRED,
                    r#"{"error":{"message":"out of credits","code":"insufficient_quota"}}"#,
                )
            }),
        )
        .route(
            "/down/chat/completions",
            post(|| async { (StatusCode::SERVICE_UNAVAILABLE, "upstream down") }),
        );
    let addr = spawn_mock_server(app).await?;

    let req = LlmRequest::new(
        "m1",
        WireFormat::ChatCompletions,
        FoldedHistory {
            system_prefix: Vec::new(),
            messages: vec![NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("hi"))],
            }],
            active_compaction_cut: None,
        },
    );

    let throttle_id = ProviderInstanceId::parse("p-throttle")?;
    let throttle_wire = ProviderWire::new(ProviderWireConfig::new(
        throttle_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/throttle"))?,
    ))?;
    let Err(err) = throttle_wire.stream(req.clone()).await else {
        return Err("expected throttle error".into());
    };
    assert!(matches!(
        err,
        LlmError::Throttle {
            retry_after: Some(d),
            ..
        } if d == Duration::from_secs(12)
    ));
    assert!(
        throttle_wire
            .health()
            .is_available(&throttle_id, HealthEndpointCategory::Chat)
    );
    assert_eq!(throttle_wire.health().in_flight_count(), 0);

    for (path, id_str, expected_kind) in [
        ("auth", "p-auth", OutageKind::Auth),
        ("quota", "p-quota", OutageKind::Quota),
        ("down", "p-down", OutageKind::Connectivity),
    ] {
        let id = ProviderInstanceId::parse(id_str)?;
        let wire = ProviderWire::new(ProviderWireConfig::new(
            id.clone(),
            NormalizedBaseUrl::parse(&format!("http://{addr}/{path}"))?,
        ))?;
        let res = wire.stream(req.clone()).await;
        assert!(res.is_err());
        assert!(matches!(
            wire.health().status(&id, HealthEndpointCategory::Chat),
            ProviderHealthStatus::Outage { kind, .. } if kind == expected_kind
        ));
    }
    Ok(())
}

#[derive(Clone, Default)]
struct RefusalServerState {
    chat_bodies: Arc<Mutex<Vec<String>>>,
    responses_bodies: Arc<Mutex<Vec<String>>>,
    post_output_calls: Arc<AtomicUsize>,
}

async fn handle_chat_refusal(State(state): State<RefusalServerState>, body: String) -> Response {
    state.chat_bodies.lock().await.push(body.clone());
    if body.contains(r#"{"role":"system","content":"Later sys"}"#) {
        return (
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"SYSTEM_ORDER","message":"system message must be first"}}"#,
        )
            .into_response();
    }
    if body.contains("\"stream_options\"") {
        return (
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"NO_STREAM_OPTIONS","message":"unknown parameter stream_options"}}"#,
        )
            .into_response();
    }
    let sse = "data: {\"id\":\"ok\",\"choices\":[{\"delta\":{\"content\":\"recovered\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n";
    let mut builder = Response::builder();
    builder = builder.header(CONTENT_TYPE, "text/event-stream");
    match builder.body(Body::from(sse)) {
        Ok(response) => response,
        Err(_) => Response::new(Body::empty()),
    }
}

async fn handle_responses_refusal(
    State(state): State<RefusalServerState>,
    body: String,
) -> Response {
    state.responses_bodies.lock().await.push(body.clone());
    if body.contains(r#""type":"input_image""#) && body.contains(r#""output":["#) {
        return (
            StatusCode::BAD_REQUEST,
            r#"{"error":{"code":"TOOL_OUTPUT","message":"function_call_output must be a string"}}"#,
        )
            .into_response();
    }
    let sse = "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_ok\"}}\n\n";
    let mut builder = Response::builder();
    builder = builder.header(CONTENT_TYPE, "text/event-stream");
    match builder.body(Body::from(sse)) {
        Ok(response) => response,
        Err(_) => Response::new(Body::empty()),
    }
}

async fn handle_post_output_error(State(state): State<RefusalServerState>) -> Response {
    let count = state.post_output_calls.fetch_add(1, Ordering::AcqRel);
    tracing::trace!(calls = count.saturating_add(1), "post-output sse error hit");
    let sse = concat!(
        "data: {\"id\":\"mid\",\"choices\":[{\"delta\":{\"content\":\"already started\"}}]}\n\n",
        "data: {\"error\":{\"code\":\"SYSTEM_ORDER\",\"message\":\"system message must be first\"}}\n\n",
    );
    let mut builder = Response::builder();
    builder = builder.header(CONTENT_TYPE, "text/event-stream");
    match builder.body(Body::from(sse)) {
        Ok(response) => response,
        Err(_) => Response::new(Body::empty()),
    }
}

fn refusal_test_history() -> FoldedHistory {
    FoldedHistory {
        system_prefix: vec![String::from("Prefix")],
        messages: vec![
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("hi"))],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("Later sys"))],
            },
            NeutralMessage {
                role: Role::Tool,
                parts: vec![
                    ContentPart::ToolResult {
                        call_id: String::from("c1"),
                        content: String::from("img"),
                        is_error: false,
                    },
                    ContentPart::InlineMedia(InlineMedia {
                        media_type: String::from("image/png"),
                        data: vec![1, 2, 3],
                        display_name: None,
                        modality: Modality::Image,
                    }),
                ],
            },
        ],
        active_compaction_cut: None,
    }
}

#[tokio::test]
async fn learned_refusals_retry_pre_output_share_across_wire_formats_and_never_retry_after_begun()
-> TestResult {
    let state = RefusalServerState::default();
    let app = Router::new()
        .route("/v1/chat/completions", post(handle_chat_refusal))
        .route("/v1/responses", post(handle_responses_refusal))
        .route("/post/chat/completions", post(handle_post_output_error))
        .with_state(state.clone());
    let addr = spawn_mock_server(app).await?;

    let instance_id = ProviderInstanceId::parse("shared-refusal")?;
    let refusals = Arc::new(LearnedRefusals::new());
    let wire = ProviderWire::with_shared_state(
        ProviderWireConfig::new(
            instance_id.clone(),
            NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
        ),
        Arc::new(ProviderHealthTracker::new()),
        Arc::clone(&refusals),
        Arc::new(beamshift_llm_provider::DefaultModelMetadataEnricher),
    )?;

    let history = refusal_test_history();

    let mut chat_stream = wire
        .stream(LlmRequest::new(
            "shared-model",
            WireFormat::ChatCompletions,
            history.clone(),
        ))
        .await?;
    let mut got_text = String::new();
    while let Some(item) = chat_stream.next_event().await {
        if let StreamEvent::TextDelta(t) = item? {
            got_text.push_str(&t);
        }
    }
    assert_eq!(got_text, "recovered");
    assert_eq!(state.chat_bodies.lock().await.len(), 3);

    let snap = refusals.snapshot(&instance_id, "shared-model");
    assert!(snap.contains(LearnedRefusalFlag::LaterSystemAsUser));
    assert!(snap.contains(LearnedRefusalFlag::OmitStreamOptions));

    let mut resp_stream = wire
        .stream(LlmRequest::new(
            "shared-model",
            WireFormat::Responses,
            history.clone(),
        ))
        .await?;
    while let Some(item) = resp_stream.next_event().await {
        drop(item?);
    }
    let resp_bodies = state.responses_bodies.lock().await.clone();
    assert_eq!(resp_bodies.len(), 2);
    assert!(
        resp_bodies[0]
            .contains(r#""role":"user","content":[{"type":"input_text","text":"Later sys"}]"#)
    );
    assert!(resp_bodies[1].contains(r#""function_call_output","call_id":"c1","output":"img""#));
    assert!(
        refusals
            .snapshot(&instance_id, "shared-model")
            .contains(LearnedRefusalFlag::ToolMediaAsUser)
    );

    let post_wire = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("no-retry-after-begun")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/post"))?,
    ))?;
    let mut post_stream = post_wire
        .stream(LlmRequest::new(
            "m-post",
            WireFormat::ChatCompletions,
            history,
        ))
        .await?;
    let first = post_stream.next_event().await.ok_or("missing text")??;
    assert_eq!(
        first,
        StreamEvent::TextDelta(String::from("already started"))
    );
    let second = post_stream.next_event().await.ok_or("missing err")?;
    assert!(matches!(second, Err(LlmError::WireQuirk { .. })));
    assert_eq!(state.post_output_calls.load(Ordering::Acquire), 1);
    Ok(())
}
