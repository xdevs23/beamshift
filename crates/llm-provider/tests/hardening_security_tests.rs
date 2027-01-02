// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use axum::routing::{get, post};
use beamshift_contracts::llm::{HealthEndpointCategory, ProviderInstanceId, WireFormat};
use beamshift_core::ledger::Role;
use beamshift_core::llm::{NormalizedBaseUrl, ProviderHeader, SecretString};
use beamshift_ledger::projection::{ContentPart, FoldedHistory, NeutralMessage};
use beamshift_llm_provider::{
    HttpTransportConfig, LearnedRefusalFlag, LearnedRefusals, LlmError, LlmRequest,
    ProtocolErrorDetail, ProviderHealthStatus, ProviderHealthTracker, ProviderWire,
    ProviderWireConfig, RequestValidationError,
};
use bytes::Bytes;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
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
                parts: vec![ContentPart::Text(String::from("hi"))],
            }],
            active_compaction_cut: None,
        },
    )
}

#[tokio::test]
async fn upstream_error_diagnostics_redact_secrets_strip_controls_and_bound_code() -> TestResult {
    let huge_code = "c".repeat(4096);
    let huge_code_clone = huge_code.clone();
    let app = Router::new()
        .route(
            "/auth/chat/completions",
            post(|| async {
                (
                    StatusCode::UNAUTHORIZED,
                    "{\"error\":{\"code\":\"invalid_api_key\",\"message\":\"\u{1b}[31mRejected key my-custom-secret-999 and Bearer topsecret-jwt-123 and sk-proj-abc12345\\r\\nline2\"}}",
                )
            }),
        )
        .route(
            "/bad/chat/completions",
            post(move || {
                let code = huge_code_clone.clone();
                async move {
                    let body = format!(
                        "{{\"error\":{{\"code\":\"{code}\",\"message\":\"bad with sk-ant-xyz987\"}}}}"
                    );
                    (StatusCode::BAD_REQUEST, body)
                }
            }),
        );
    let addr = spawn_mock_server(app).await?;

    let auth_id = ProviderInstanceId::parse("redact-auth")?;
    let mut auth_cfg = ProviderWireConfig::new(
        auth_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/auth"))?,
    );
    auth_cfg.api_key = Some(SecretString::new("my-custom-secret-999"));
    let auth_wire = ProviderWire::new(auth_cfg)?;
    let Err(auth_err) = auth_wire
        .stream(simple_request("m1", WireFormat::ChatCompletions))
        .await
    else {
        return Err("expected auth error".into());
    };
    let auth_msg = auth_err.to_string();
    assert!(!auth_msg.contains("my-custom-secret-999"));
    assert!(!auth_msg.contains("topsecret-jwt-123"));
    assert!(!auth_msg.contains("sk-proj-abc12345"));
    assert!(!auth_msg.contains('\x1b'));
    assert!(!auth_msg.contains('\r'));
    assert!(!auth_msg.contains('\n'));
    assert!(auth_msg.contains("[REDACTED]"));

    let status = auth_wire
        .health()
        .status(&auth_id, HealthEndpointCategory::Chat);
    match status {
        ProviderHealthStatus::Outage { last_message, .. } => {
            assert!(!last_message.contains("my-custom-secret-999"));
            assert!(!last_message.contains("topsecret-jwt-123"));
            assert!(!last_message.contains("sk-proj-abc12345"));
            assert!(!last_message.contains('\x1b'));
        }
        ProviderHealthStatus::Healthy => return Err("expected auth outage".into()),
    }

    let bad_wire = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("bound-code")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/bad"))?,
    ))?;
    let Err(LlmError::BadRequest {
        code: Some(code),
        message,
        ..
    }) = bad_wire
        .stream(simple_request("m1", WireFormat::ChatCompletions))
        .await
    else {
        return Err("expected BadRequest with code".into());
    };
    assert!(code.chars().count() <= 131);
    assert!(code.ends_with("..."));
    assert!(!message.contains("sk-ant-xyz987"));
    Ok(())
}

#[tokio::test]
async fn non_2xx_error_body_preserves_prefix_over_limit_and_propagates_cancel() -> TestResult {
    let (body_tx, body_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(2);
    let body_rx = std::sync::Arc::new(tokio::sync::Mutex::new(Some(body_rx)));
    let cancel_route = {
        let body_rx = std::sync::Arc::clone(&body_rx);
        post(move || {
            let body_rx = std::sync::Arc::clone(&body_rx);
            async move {
                let maybe_rx = body_rx.lock().await.take();
                let stream = futures_util::stream::unfold(maybe_rx, |mut slot| async move {
                    let rx = slot.as_mut()?;
                    let item = rx.recv().await?;
                    Some((item, slot))
                });
                let mut builder = Response::builder().status(StatusCode::UNAUTHORIZED);
                builder = builder.header(CONTENT_TYPE, "application/json");
                match builder.body(Body::from_stream(stream)) {
                    Ok(resp) => resp,
                    Err(_) => Response::new(Body::empty()),
                }
            }
        })
    };

    let app = Router::new()
        .route(
            "/verbose/chat/completions",
            post(|| async {
                let padding = "x".repeat(4096);
                let body = format!(
                    "{{\"error\":{{\"code\":\"insufficient_quota\",\"message\":\"You exceeded your current quota {padding}\"}}}}"
                );
                (StatusCode::BAD_REQUEST, body)
            }),
        )
        .route("/slow-err/chat/completions", cancel_route);
    let addr = spawn_mock_server(app).await?;

    let mut verbose_cfg = ProviderWireConfig::new(
        ProviderInstanceId::parse("verbose-err")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/verbose"))?,
    );
    verbose_cfg.transport = HttpTransportConfig {
        max_error_body_bytes: 160,
        ..HttpTransportConfig::default()
    };
    let verbose_wire = ProviderWire::new(verbose_cfg)?;
    let Err(verbose_err) = verbose_wire
        .stream(simple_request("m1", WireFormat::ChatCompletions))
        .await
    else {
        return Err("expected quota error from truncated prefix".into());
    };
    assert!(matches!(verbose_err, LlmError::Quota { .. }));

    let cancel_id = ProviderInstanceId::parse("cancel-err")?;
    let cancel_wire = ProviderWire::new(ProviderWireConfig::new(
        cancel_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/slow-err"))?,
    ))?;
    let req = simple_request("m1", WireFormat::ChatCompletions);
    let token = req.cancellation.clone();
    let cancel_task = tokio::spawn(async move {
        tokio::time::sleep(Duration::from_millis(50)).await;
        token.cancel();
    });
    let Err(cancel_err) = cancel_wire.stream(req).await else {
        return Err("expected cancelled error".into());
    };
    cancel_task.await?;
    assert!(matches!(cancel_err, LlmError::Cancelled));
    assert!(
        cancel_wire
            .health()
            .is_available(&cancel_id, HealthEndpointCategory::Chat)
    );
    drop(body_tx);
    drop(body_rx.lock().await.take());
    Ok(())
}

#[tokio::test]
async fn forbidden_custom_headers_and_unsafe_base_urls_fail_as_invalid_request() -> TestResult {
    let app = Router::new().route("/v1/models", get(|| async { r#"{"data":[]}"# }));
    let addr = spawn_mock_server(app).await?;

    for forbidden in [
        "Host",
        "Transfer-Encoding",
        "Content-Length",
        "Connection",
        "Accept",
        "Content-Type",
        "User-Agent",
    ] {
        let id = ProviderInstanceId::parse("bad-hdr")?;
        let mut cfg = ProviderWireConfig::new(
            id.clone(),
            NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
        );
        cfg.custom_headers
            .push(ProviderHeader::try_new(forbidden, "injected")?);
        let wire = ProviderWire::new(cfg)?;
        let res = wire.list_models(CancellationToken::new()).await;
        assert!(matches!(
            res,
            Err(LlmError::InvalidRequest {
                reason: RequestValidationError::ForbiddenCustomHeader { .. }
            })
        ));
        assert!(wire.health().is_discovery_available(&id));
    }

    for bad_path in [
        format!("http://{addr}//evil.com/v1"),
        format!("http://{addr}/v1//nested"),
        format!("http://{addr}/v1/../admin"),
        format!("http://{addr}/v1/./here"),
        format!("http://{addr}/v1/%2e%2e/admin"),
    ] {
        let id = ProviderInstanceId::parse("bad-url")?;
        let cfg = ProviderWireConfig::new(id.clone(), NormalizedBaseUrl::parse(&bad_path)?);
        let wire = ProviderWire::new(cfg)?;
        let res = wire.list_models(CancellationToken::new()).await;
        assert!(matches!(
            res,
            Err(LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidBaseUrl { .. }
            })
        ));
        assert!(wire.health().is_discovery_available(&id));
    }
    Ok(())
}

fn sse_body_response(body: String) -> Response<Body> {
    Response::builder()
        .header(CONTENT_TYPE, "text/event-stream")
        .body(Body::from(body))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

#[tokio::test]
async fn sse_tool_call_count_and_byte_caps_return_protocol_error() -> TestResult {
    let mut many_chat_sse = String::new();
    for idx in 0..260_u32 {
        write!(
            many_chat_sse,
            "data: {{\"id\":\"m\",\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":{idx},\"id\":\"c{idx}\",\"function\":{{\"name\":\"f\",\"arguments\":\"{{}}\"}}}}]}}}}]}}\n\n"
        )?;
    }
    let big_arg = "a".repeat(256 * 1024);
    let mut huge_chat_sse = String::new();
    for chunk_idx in 0..20 {
        let prefix = if chunk_idx == 0 { r#"{\"k\":\""# } else { "" };
        write!(
            huge_chat_sse,
            "data: {{\"id\":\"b\",\"choices\":[{{\"delta\":{{\"tool_calls\":[{{\"index\":0,\"id\":\"c0\",\"function\":{{\"arguments\":\"{prefix}{big_arg}\"}}}}]}}}}]}}\n\n"
        )?;
    }
    let mut many_resp_sse = String::new();
    for idx in 0..260_u32 {
        write!(
            many_resp_sse,
            "event: response.output_item.added\ndata: {{\"type\":\"response.output_item.added\",\"output_index\":{idx},\"item\":{{\"type\":\"function_call\",\"id\":\"i{idx}\",\"call_id\":\"c{idx}\",\"name\":\"f\"}}}}\n\n"
        )?;
    }
    let mut huge_resp_sse = String::from(
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"i0\",\"call_id\":\"c0\",\"name\":\"f\"}}\n\n",
    );
    for _ in 0..20 {
        write!(
            huge_resp_sse,
            "event: response.function_call_arguments.delta\ndata: {{\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"i0\",\"delta\":\"{big_arg}\"}}\n\n"
        )?;
    }

    let app = Router::new()
        .route(
            "/many-chat/chat/completions",
            post(move || {
                let body = many_chat_sse.clone();
                async move { sse_body_response(body) }
            }),
        )
        .route(
            "/huge-chat/chat/completions",
            post(move || {
                let body = huge_chat_sse.clone();
                async move { sse_body_response(body) }
            }),
        )
        .route(
            "/many-resp/responses",
            post(move || {
                let body = many_resp_sse.clone();
                async move { sse_body_response(body) }
            }),
        )
        .route(
            "/huge-resp/responses",
            post(move || {
                let body = huge_resp_sse.clone();
                async move { sse_body_response(body) }
            }),
        );
    let addr = spawn_mock_server(app).await?;

    for (path, format, expect_too_many) in [
        ("many-chat", WireFormat::ChatCompletions, true),
        ("huge-chat", WireFormat::ChatCompletions, false),
        ("many-resp", WireFormat::Responses, true),
        ("huge-resp", WireFormat::Responses, false),
    ] {
        let wire = ProviderWire::new(ProviderWireConfig::new(
            ProviderInstanceId::parse("cap-test")?,
            NormalizedBaseUrl::parse(&format!("http://{addr}/{path}"))?,
        ))?;
        let mut stream = wire.stream(simple_request("m1", format)).await?;
        let mut terminal_err = None;
        while let Some(item) = stream.next_event().await {
            if let Err(err) = item {
                terminal_err = Some(err);
                break;
            }
        }
        if expect_too_many {
            assert!(matches!(
                terminal_err,
                Some(LlmError::ProtocolError {
                    detail: ProtocolErrorDetail::TooManyToolCalls { limit: 256 },
                    ..
                })
            ));
        } else {
            assert!(matches!(
                terminal_err,
                Some(LlmError::ProtocolError {
                    detail: ProtocolErrorDetail::ToolCallBufferOverflow { .. },
                    ..
                })
            ));
        }
    }
    Ok(())
}

#[tokio::test]
async fn model_validation_and_bounded_map_eviction_and_remove_instance() -> TestResult {
    let wire = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("val-test")?,
        NormalizedBaseUrl::parse("http://127.0.0.1:1/v1")?,
    ))?;

    let long_model = "m".repeat(257);
    let res_long = wire
        .stream(simple_request(&long_model, WireFormat::ChatCompletions))
        .await;
    assert!(matches!(
        res_long,
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::ModelTooLong { len: 257, max: 256 }
        })
    ));

    let res_ctrl = wire
        .stream(simple_request("gpt\n4", WireFormat::ChatCompletions))
        .await;
    assert!(matches!(
        res_ctrl,
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidModelCharacter
        })
    ));

    let refusals = LearnedRefusals::new();
    let inst_a = ProviderInstanceId::parse("inst-a")?;
    let inst_b = ProviderInstanceId::parse("inst-b")?;
    for idx in 0..4200_u32 {
        assert!(refusals.learn(
            &inst_a,
            &format!("model-{idx}"),
            LearnedRefusalFlag::OmitStreamOptions,
        ));
    }
    assert!(refusals.entry_count() <= 4096);
    assert!(refusals.learn(&inst_b, "keep", LearnedRefusalFlag::LaterSystemAsUser));
    refusals.remove_instance(&inst_a);
    assert_eq!(refusals.entry_count(), 1);
    assert!(refusals.snapshot(&inst_b, "keep").later_system_as_user());

    let health = ProviderHealthTracker::new();
    for idx in 0..1100_u32 {
        let id = ProviderInstanceId::parse(&format!("p-{idx}"))?;
        health.record_success(&id, HealthEndpointCategory::Chat);
    }
    assert!(health.snapshot().len() <= 1024);
    let removable = ProviderInstanceId::parse("p-1099")?;
    health.record_error(
        &removable,
        HealthEndpointCategory::Chat,
        &LlmError::Auth {
            status: 401,
            message: String::from("bad"),
        },
    );
    health.remove_instance(&removable);
    assert!(health.is_available(&removable, HealthEndpointCategory::Chat));
    Ok(())
}
