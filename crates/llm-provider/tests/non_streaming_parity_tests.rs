// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::routing::post;
use beamshift_contracts::llm::{HealthEndpointCategory, Modality, ProviderInstanceId, WireFormat};
use beamshift_core::ledger::Role;
use beamshift_core::llm::{NormalizedBaseUrl, SecretString};
use beamshift_ledger::projection::{ContentPart, FoldedHistory, InlineMedia, NeutralMessage};
use beamshift_llm_provider::{
    LearnedRefusalFlag, LlmError, LlmRequest, OutageKind, ProtocolErrorDetail,
    ProviderHealthStatus, ProviderWire, ProviderWireConfig,
};
use tokio::net::TcpListener;
use tokio::sync::Mutex;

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

fn simple_history() -> FoldedHistory {
    FoldedHistory {
        system_prefix: Vec::new(),
        messages: vec![NeutralMessage {
            role: Role::User,
            parts: vec![ContentPart::Text(String::from("hello"))],
        }],
        active_compaction_cut: None,
    }
}

#[tokio::test]
async fn non_streaming_chat_http_200_inline_error_and_empty_choices_fail_and_record_health()
-> TestResult {
    let secret = "sk-or-v1-inline-secret-token-888";
    let app = Router::new()
        .route(
            "/chat-err/chat/completions",
            post(move || async move {
                let body = format!(r#"{{"error":{{"code":401,"message":"bad key {secret}"}}}}"#);
                (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body)
            }),
        )
        .route(
            "/chat-empty/chat/completions",
            post(|| async {
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "application/json")],
                    r#"{"id":"gen-empty","choices":[]}"#,
                )
            }),
        );
    let addr = spawn_mock_server(app).await?;

    let chat_id = ProviderInstanceId::parse("ns-chat-err")?;
    let mut chat_cfg = ProviderWireConfig::new(
        chat_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/chat-err"))?,
    );
    chat_cfg.api_key = Some(SecretString::new(secret));
    let chat_wire = ProviderWire::new(chat_cfg)?;
    let Err(LlmError::Auth {
        status: 401,
        message,
    }) = chat_wire
        .complete(LlmRequest::new(
            "m1",
            WireFormat::ChatCompletions,
            simple_history(),
        ))
        .await
    else {
        return Err("expected Auth error on HTTP 200 inline 401".into());
    };
    assert!(!message.contains(secret));
    assert!(message.contains("[REDACTED]"));
    assert!(matches!(
        chat_wire
            .health()
            .status(&chat_id, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Auth,
            ..
        }
    ));

    let empty_chat_id = ProviderInstanceId::parse("ns-chat-empty")?;
    let empty_chat_wire = ProviderWire::new(ProviderWireConfig::new(
        empty_chat_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/chat-empty"))?,
    ))?;
    empty_chat_wire.health().record_error(
        &empty_chat_id,
        HealthEndpointCategory::Chat,
        &LlmError::Auth {
            status: 401,
            message: String::from("prior outage"),
        },
    );
    assert!(matches!(
        empty_chat_wire
            .complete(LlmRequest::new(
                "m1",
                WireFormat::ChatCompletions,
                simple_history(),
            ))
            .await,
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::MissingField { field: "choices" },
            ..
        })
    ));
    assert!(matches!(
        empty_chat_wire
            .health()
            .status(&empty_chat_id, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Auth,
            ..
        }
    ));
    assert_eq!(empty_chat_wire.health().snapshot()[0].total_successes, 0);
    Ok(())
}

#[tokio::test]
async fn non_streaming_responses_failed_status_and_missing_output_fail_and_record_health()
-> TestResult {
    let secret = "sk-or-v1-inline-secret-token-999";
    let app = Router::new()
        .route(
            "/resp-failed/responses",
            post(move || async move {
                let body = format!(
                    r#"{{"id":"resp-1","status":"failed","error":{{"code":"insufficient_quota","message":"quota hit for {secret}"}}}}"#
                );
                (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body)
            }),
        )
        .route(
            "/resp-no-output/responses",
            post(|| async {
                (
                    StatusCode::OK,
                    [(CONTENT_TYPE, "application/json")],
                    r#"{"id":"resp-empty","status":"completed"}"#,
                )
            }),
        );
    let addr = spawn_mock_server(app).await?;

    let resp_id = ProviderInstanceId::parse("ns-resp-failed")?;
    let mut resp_cfg = ProviderWireConfig::new(
        resp_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/resp-failed"))?,
    );
    resp_cfg.api_key = Some(SecretString::new(secret));
    let resp_wire = ProviderWire::new(resp_cfg)?;
    let Err(LlmError::Quota { message, .. }) = resp_wire
        .complete(LlmRequest::new(
            "m1",
            WireFormat::Responses,
            simple_history(),
        ))
        .await
    else {
        return Err("expected Quota error on Responses status=failed".into());
    };
    assert!(!message.contains(secret));
    assert!(message.contains("[REDACTED]"));
    assert!(matches!(
        resp_wire
            .health()
            .status(&resp_id, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Quota,
            ..
        }
    ));

    let no_out_id = ProviderInstanceId::parse("ns-resp-empty")?;
    let no_out_wire = ProviderWire::new(ProviderWireConfig::new(
        no_out_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/resp-no-output"))?,
    ))?;
    no_out_wire.health().record_error(
        &no_out_id,
        HealthEndpointCategory::Chat,
        &LlmError::Quota {
            status: 402,
            message: String::from("prior quota outage"),
        },
    );
    assert!(matches!(
        no_out_wire
            .complete(LlmRequest::new(
                "m1",
                WireFormat::Responses,
                simple_history(),
            ))
            .await,
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::MissingField { field: "output" },
            ..
        })
    ));
    assert!(matches!(
        no_out_wire
            .health()
            .status(&no_out_id, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Quota,
            ..
        }
    ));
    Ok(())
}

#[tokio::test]
async fn non_streaming_complete_learns_later_system_as_user() -> TestResult {
    let chat_attempts = Arc::new(AtomicUsize::new(0));
    let chat_bodies = Arc::new(Mutex::new(Vec::<String>::new()));
    let chat_route = {
        let attempts = Arc::clone(&chat_attempts);
        let bodies = Arc::clone(&chat_bodies);
        post(move |body: String| {
            let attempts = Arc::clone(&attempts);
            let bodies = Arc::clone(&bodies);
            async move {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                bodies.lock().await.push(body);
                if n == 0 {
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"error":{"code":"SYSTEM_ORDER","message":"system message must be first"}}"#,
                    );
                }
                (
                    StatusCode::OK,
                    r#"{"id":"c1","choices":[{"finish_reason":"stop","message":{"content":"recovered"}}]}"#,
                )
            }
        })
    };

    let app = Router::new().route("/sys/chat/completions", chat_route);
    let addr = spawn_mock_server(app).await?;

    let sys_id = ProviderInstanceId::parse("ns-refusal-sys")?;
    let sys_wire = ProviderWire::new(ProviderWireConfig::new(
        sys_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/sys"))?,
    ))?;
    let history_with_later_sys = FoldedHistory {
        system_prefix: vec![String::from("prefix")],
        messages: vec![
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("u1"))],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("later system"))],
            },
        ],
        active_compaction_cut: None,
    };
    let res = sys_wire
        .complete(LlmRequest::new(
            "m-sys",
            WireFormat::ChatCompletions,
            history_with_later_sys,
        ))
        .await?;
    assert_eq!(res.text.as_deref(), Some("recovered"));
    assert_eq!(chat_attempts.load(Ordering::SeqCst), 2);
    assert!(
        sys_wire
            .learned_refusals()
            .snapshot(&sys_id, "m-sys")
            .contains(LearnedRefusalFlag::LaterSystemAsUser)
    );
    let recorded = chat_bodies.lock().await;
    assert_eq!(recorded.len(), 2);
    assert!(recorded[1].contains(r#""role":"user","content":"later system""#));
    Ok(())
}

#[tokio::test]
async fn non_streaming_complete_skips_stream_options_quirk() -> TestResult {
    let stream_opt_attempts = Arc::new(AtomicUsize::new(0));
    let stream_opt_route = {
        let attempts = Arc::clone(&stream_opt_attempts);
        post(move || {
            let attempts = Arc::clone(&attempts);
            async move {
                let prev = attempts.fetch_add(1, Ordering::SeqCst);
                assert_eq!(prev, 0);
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"code":"NO_STREAM_OPTIONS","message":"stream_options is unsupported"}}"#,
                )
            }
        })
    };

    let app = Router::new().route("/sopt/chat/completions", stream_opt_route);
    let addr = spawn_mock_server(app).await?;

    let sopt_id = ProviderInstanceId::parse("ns-refusal-sopt")?;
    let sopt_wire = ProviderWire::new(ProviderWireConfig::new(
        sopt_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/sopt"))?,
    ))?;
    assert!(matches!(
        sopt_wire
            .complete(LlmRequest::new(
                "m-sopt",
                WireFormat::ChatCompletions,
                simple_history(),
            ))
            .await,
        Err(LlmError::WireQuirk {
            flag: LearnedRefusalFlag::OmitStreamOptions,
            ..
        })
    ));
    assert_eq!(stream_opt_attempts.load(Ordering::SeqCst), 1);
    assert!(
        !sopt_wire
            .learned_refusals()
            .snapshot(&sopt_id, "m-sopt")
            .contains(LearnedRefusalFlag::OmitStreamOptions)
    );
    Ok(())
}

#[tokio::test]
async fn non_streaming_complete_learns_tool_media_as_user_on_responses() -> TestResult {
    let resp_attempts = Arc::new(AtomicUsize::new(0));
    let resp_route = {
        let attempts = Arc::clone(&resp_attempts);
        post(move |body: String| {
            let attempts = Arc::clone(&attempts);
            async move {
                let n = attempts.fetch_add(1, Ordering::SeqCst);
                if n == 0 {
                    assert!(body.contains("input_image"));
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"error":{"code":"TOOL_OUTPUT","message":"function_call_output only supports text"}}"#,
                    );
                }
                (
                    StatusCode::OK,
                    r#"{"id":"r1","status":"completed","output":[{"type":"message","content":[{"type":"output_text","text":"ok-tool-media"}]}]}"#,
                )
            }
        })
    };
    let app = Router::new().route("/media/responses", resp_route);
    let addr = spawn_mock_server(app).await?;

    let media_id = ProviderInstanceId::parse("ns-refusal-media")?;
    let media_wire = ProviderWire::new(ProviderWireConfig::new(
        media_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/media"))?,
    ))?;
    let history_with_tool_media = FoldedHistory {
        system_prefix: Vec::new(),
        messages: vec![
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("show image"))],
            },
            NeutralMessage {
                role: Role::Tool,
                parts: vec![
                    ContentPart::ToolResult {
                        call_id: String::from("c1"),
                        content: String::from("done"),
                        is_error: false,
                    },
                    ContentPart::InlineMedia(InlineMedia {
                        modality: Modality::Image,
                        media_type: String::from("image/png"),
                        data: vec![1, 2, 3],
                        display_name: None,
                    }),
                ],
            },
        ],
        active_compaction_cut: None,
    };
    let media_res = media_wire
        .complete(LlmRequest::new(
            "m-media",
            WireFormat::Responses,
            history_with_tool_media,
        ))
        .await?;
    assert_eq!(media_res.text.as_deref(), Some("ok-tool-media"));
    assert_eq!(resp_attempts.load(Ordering::SeqCst), 2);
    assert!(
        media_wire
            .learned_refusals()
            .snapshot(&media_id, "m-media")
            .contains(LearnedRefusalFlag::ToolMediaAsUser)
    );
    Ok(())
}
