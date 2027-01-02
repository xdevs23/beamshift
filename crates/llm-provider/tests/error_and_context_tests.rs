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
use axum::response::Response;
use axum::routing::{get, post};
use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin, RequestKind, WireFormat};
use beamshift_core::ledger::Role;
use beamshift_core::llm::NormalizedBaseUrl;
use beamshift_ledger::projection::{
    ContentPart, FoldedHistory, NeutralMessage, ReasoningPart, ReasoningPartInput,
};
use beamshift_llm_provider::{
    HttpTransportConfig, JsonSchema, LlmError, LlmRequest, ProviderWire, ProviderWireConfig,
    RequestContext, RequestContextError, StreamEvent, TimeoutStage, parse_retry_after,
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

#[test]
fn request_context_hashes_deterministically_and_never_leaks_scope() -> TestResult {
    let a1 = RequestContext::from_opaque_scope("alice@example.com")?;
    let a2 = RequestContext::from_opaque_scope("  alice@example.com  ")?;
    let b = RequestContext::from_opaque_scope("bob@example.com")?;

    assert_eq!(a1.identity_tag(), a2.identity_tag());
    assert_ne!(a1.identity_tag(), b.identity_tag());
    assert_eq!(a1.identity_tag().len(), 32);
    assert!(
        a1.identity_tag()
            .bytes()
            .all(|ch| matches!(ch, b'0'..=b'9' | b'a'..=b'f'))
    );
    assert!(!a1.identity_tag().contains("alice"));
    assert_eq!(
        RequestContext::from_opaque_scope("   "),
        Err(RequestContextError::EmptyScope)
    );
    Ok(())
}

#[test]
fn retry_after_and_json_schema_validation_work() -> TestResult {
    let mut headers = HeaderMap::new();
    drop(headers.insert(RETRY_AFTER, "45".parse()?));
    assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(45)));

    drop(headers.insert(RETRY_AFTER, "9999".parse()?));
    assert_eq!(parse_retry_after(&headers), Some(Duration::from_secs(300)));

    assert!(JsonSchema::parse_str(r#"{"type":"object"}"#).is_ok());
    let not_obj = JsonSchema::parse_str("[1, 2, 3]");
    assert!(not_obj.is_err());
    if let Err(err) = not_obj {
        assert!(err.source().is_none());
    }
    let bad_json = JsonSchema::parse_str("{bad");
    assert!(bad_json.is_err());
    if let Err(err) = bad_json {
        assert!(err.source().is_some());
    }
    Ok(())
}

#[tokio::test]
async fn inline_pre_output_sse_quirk_retries_cleanly() -> TestResult {
    let attempts = Arc::new(AtomicUsize::new(0));
    let pre_output_route = post(|State(attempts): State<Arc<AtomicUsize>>| async move {
        let attempt = attempts.fetch_add(1, Ordering::AcqRel);
        let sse = if attempt == 0 {
            "data: {\"error\":{\"code\":\"SYSTEM_ORDER\",\"message\":\"system message must be first\"}}\n\n"
        } else {
            "data: {\"id\":\"ok2\",\"choices\":[{\"delta\":{\"content\":\"after-retry\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n"
        };
        let mut builder = Response::builder();
        builder = builder.header(CONTENT_TYPE, "text/event-stream");
        match builder.body(Body::from(sse)) {
            Ok(response) => response,
            Err(_) => Response::new(Body::empty()),
        }
    });

    let app = Router::new()
        .route("/inline/chat/completions", pre_output_route)
        .with_state(Arc::clone(&attempts));
    let addr = spawn_mock_server(app).await?;

    let wire_inline = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("inline-retry")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/inline"))?,
    ))?;
    let mut stream = wire_inline
        .stream(LlmRequest::new(
            "m1",
            WireFormat::ChatCompletions,
            FoldedHistory {
                system_prefix: vec![String::from("sys")],
                messages: vec![NeutralMessage {
                    role: Role::System,
                    parts: vec![ContentPart::Text(String::from("late sys"))],
                }],
                active_compaction_cut: None,
            },
        ))
        .await?;
    let mut collected = String::new();
    while let Some(ev) = stream.next_event().await {
        if let StreamEvent::TextDelta(t) = ev? {
            collected.push_str(&t);
        }
    }
    assert_eq!(collected, "after-retry");
    assert_eq!(attempts.load(Ordering::Acquire), 2);
    Ok(())
}

#[tokio::test]
async fn recoverable_refusals_preserve_reasoning_origin_and_context_overflow() -> TestResult {
    let app = Router::new()
        .route(
            "/refuse/responses",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"code":"invalid_encrypted_content","message":"encrypted_content cannot be decrypted"}}"#,
                )
            }),
        )
        .route(
            "/overflow/chat/completions",
            post(|| async {
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"code":"context_length_exceeded","message":"maximum context length is 128000 tokens"}}"#,
                )
            }),
        );
    let addr = spawn_mock_server(app).await?;

    let origin = ReasoningOrigin::try_new("openai", "o3")?;
    let reasoning_part = ReasoningPart::try_new(ReasoningPartInput {
        origin: origin.clone(),
        id: Some(String::from("rs_1")),
        text: None,
        summary: None,
        encrypted: Some(String::from("stale_blob")),
        signature: None,
        scheme: None,
        output_position: Some(0),
    })?;
    let wire_refuse = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("refuse-test")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/refuse"))?,
    ))?;
    let Err(refuse_err) = wire_refuse
        .stream(LlmRequest::new(
            "o3",
            WireFormat::Responses,
            FoldedHistory {
                system_prefix: Vec::new(),
                messages: vec![NeutralMessage {
                    role: Role::Assistant,
                    parts: vec![ContentPart::ReasoningPart(reasoning_part)],
                }],
                active_compaction_cut: None,
            },
        ))
        .await
    else {
        return Err("expected reasoning refusal".into());
    };
    assert!(refuse_err.is_recoverable_refusal());
    assert!(matches!(
        refuse_err,
        LlmError::ReasoningRefused { origin: ref returned, .. } if *returned == origin
    ));

    let wire_overflow = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("overflow-test")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/overflow"))?,
    ))?;
    let Err(overflow_err) = wire_overflow
        .stream(LlmRequest::new(
            "gpt-4o",
            WireFormat::ChatCompletions,
            FoldedHistory {
                system_prefix: Vec::new(),
                messages: vec![NeutralMessage {
                    role: Role::User,
                    parts: vec![ContentPart::Text(String::from("huge"))],
                }],
                active_compaction_cut: None,
            },
        ))
        .await
    else {
        return Err("expected context overflow".into());
    };
    assert!(overflow_err.is_recoverable_refusal());
    assert!(matches!(overflow_err, LlmError::ContextOverflow { .. }));
    Ok(())
}

#[tokio::test]
async fn response_size_limit_idle_timeout_and_cancellation_are_enforced() -> TestResult {
    let app = Router::new()
        .route("/huge/models", get(|| async { "x".repeat(4096) }))
        .route(
            "/slow/chat/completions",
            post(|| async {
                tokio::time::sleep(Duration::from_secs(5)).await;
                "never"
            }),
        );
    let addr = spawn_mock_server(app).await?;

    let mut huge_cfg = ProviderWireConfig::new(
        ProviderInstanceId::parse("bounded-test")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/huge"))?,
    );
    huge_cfg.transport = HttpTransportConfig {
        max_response_bytes: 512,
        ..HttpTransportConfig::default()
    };
    let huge_wire = ProviderWire::new(huge_cfg)?;
    let huge_err = huge_wire.list_models(CancellationToken::new()).await;
    assert!(matches!(
        huge_err,
        Err(LlmError::ResponseTooLarge { limit_bytes: 512 })
    ));

    let mut slow_cfg = ProviderWireConfig::new(
        ProviderInstanceId::parse("timeout-test")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/slow"))?,
    );
    slow_cfg.transport = HttpTransportConfig {
        idle_timeout: Duration::from_millis(80),
        ..HttpTransportConfig::default()
    };
    let slow_wire = ProviderWire::new(slow_cfg)?;
    let req = LlmRequest::new(
        "m1",
        WireFormat::ChatCompletions,
        FoldedHistory {
            system_prefix: Vec::new(),
            messages: vec![NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("ping"))],
            }],
            active_compaction_cut: None,
        },
    );
    let Err(timeout_err) = slow_wire.stream(req.clone()).await else {
        return Err("expected timeout".into());
    };
    assert!(matches!(
        timeout_err,
        LlmError::Timeout {
            stage: TimeoutStage::ResponseHeaders
        }
    ));

    let cancelled_req = req;
    cancelled_req.cancellation.cancel();
    let Err(cancel_err) = slow_wire.stream(cancelled_req).await else {
        return Err("expected cancellation".into());
    };
    assert!(matches!(cancel_err, LlmError::Cancelled));

    let mut bad_wire_req = LlmRequest::new(
        "m1",
        WireFormat::Decisions,
        FoldedHistory {
            system_prefix: vec![String::from("sys")],
            messages: Vec::new(),
            active_compaction_cut: None,
        },
    );
    bad_wire_req.request_kind = RequestKind::Chat;
    let unsupported = slow_wire.stream(bad_wire_req).await;
    assert!(matches!(
        unsupported,
        Err(LlmError::UnsupportedWireFormat { .. })
    ));
    Ok(())
}
