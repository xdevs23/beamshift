// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use axum::routing::post;
use beamshift_contracts::llm::{
    Currency, HealthEndpointCategory, MoneyAmount, ProviderInstanceId, WireFormat,
};
use beamshift_core::ledger::{ReasoningEffort, Role};
use beamshift_core::llm::NormalizedBaseUrl;
use beamshift_ledger::projection::{ContentPart, FoldedHistory, NeutralMessage};
use beamshift_llm_provider::{
    AppliedRefusals, FinishReason, LearnedRefusals, LlmError, LlmRequest, ProtocolErrorDetail,
    ProviderHealthStatus, ProviderHealthTracker, ProviderWire, ProviderWireConfig,
    ReasoningEncoding, ReasoningRequestConfig, StreamEvent, render_chat_completions_json,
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

fn simple_request(wire_format: WireFormat) -> LlmRequest {
    LlmRequest::new(
        "m-fidelity",
        wire_format,
        FoldedHistory {
            system_prefix: Vec::new(),
            messages: vec![NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("go"))],
            }],
            active_compaction_cut: None,
        },
    )
}

fn sse_response(payload: &'static str) -> Response<Body> {
    Response::builder()
        .header(CONTENT_TYPE, "text/event-stream")
        .body(Body::from(payload))
        .unwrap_or_else(|_| Response::new(Body::empty()))
}

#[tokio::test]
async fn truncated_streams_and_bare_done_return_unexpected_eof() -> TestResult {
    let app = Router::new()
        .route(
            "/chat-eof/chat/completions",
            post(|| async {
                sse_response("data: {\"id\":\"c1\",\"choices\":[{\"delta\":{\"content\":\"half\"}}]}\n\n")
            }),
        )
        .route(
            "/chat-bare-done/chat/completions",
            post(|| async { sse_response("data: [DONE]\n\n") }),
        )
        .route(
            "/resp-eof/responses",
            post(|| async {
                sse_response(
                    "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"half\"}\n\n",
                )
            }),
        );
    let addr = spawn_mock_server(app).await?;

    for (path, wire_format) in [
        ("chat-eof", WireFormat::ChatCompletions),
        ("chat-bare-done", WireFormat::ChatCompletions),
        ("resp-eof", WireFormat::Responses),
    ] {
        let id = ProviderInstanceId::parse("trunc-test")?;
        let health = Arc::new(ProviderHealthTracker::new());
        health.record_error(
            &id,
            HealthEndpointCategory::Chat,
            &LlmError::Auth {
                status: 401,
                message: String::from("prior outage"),
            },
        );
        let wire = ProviderWire::with_shared_state(
            ProviderWireConfig::new(
                id.clone(),
                NormalizedBaseUrl::parse(&format!("http://{addr}/{path}"))?,
            ),
            Arc::clone(&health),
            Arc::new(LearnedRefusals::new()),
            Arc::new(beamshift_llm_provider::DefaultModelMetadataEnricher),
        )?;
        let mut stream = wire.stream(simple_request(wire_format)).await?;
        let mut saw_eof = false;
        while let Some(item) = stream.next_event().await {
            match item {
                Ok(StreamEvent::Finish { .. }) => {
                    return Err("truncated stream must never emit Finish".into());
                }
                Ok(_) => {}
                Err(LlmError::ProtocolError {
                    detail: ProtocolErrorDetail::UnexpectedEof,
                    ..
                }) => {
                    saw_eof = true;
                }
                Err(other) => return Err(format!("unexpected error: {other}").into()),
            }
        }
        assert!(saw_eof);
        assert!(matches!(
            health.status(&id, HealthEndpointCategory::Chat),
            ProviderHealthStatus::Outage { .. }
        ));
    }
    Ok(())
}

#[tokio::test]
async fn cancel_while_backpressured_closes_socket_and_suppresses_buffered_finish() -> TestResult {
    let (chunk_tx, chunk_rx) = mpsc::channel::<Result<Bytes, std::io::Error>>(128);
    let rx_slot = Arc::new(Mutex::new(Some(chunk_rx)));
    let hold_route = {
        let rx_slot = Arc::clone(&rx_slot);
        post(move || {
            let rx_slot = Arc::clone(&rx_slot);
            async move {
                let maybe_rx = rx_slot.lock().await.take();
                let stream = futures_util::stream::unfold(maybe_rx, |mut slot| async move {
                    let rx = slot.as_mut()?;
                    let item = rx.recv().await?;
                    Some((item, slot))
                });
                Response::builder()
                    .header(CONTENT_TYPE, "text/event-stream")
                    .body(Body::from_stream(stream))
                    .unwrap_or_else(|_| Response::new(Body::empty()))
            }
        })
    };
    let fast_finish = post(|| async {
        sse_response(
            "data: {\"id\":\"f1\",\"choices\":[{\"delta\":{\"content\":\"done\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
        )
    });
    let app = Router::new()
        .route("/bp/chat/completions", hold_route)
        .route("/buf/chat/completions", fast_finish);
    let addr = spawn_mock_server(app).await?;

    let bp_id = ProviderInstanceId::parse("bp-cancel")?;
    let health = Arc::new(ProviderHealthTracker::new());
    let bp_wire = ProviderWire::with_shared_state(
        ProviderWireConfig::new(
            bp_id.clone(),
            NormalizedBaseUrl::parse(&format!("http://{addr}/bp"))?,
        ),
        Arc::clone(&health),
        Arc::new(LearnedRefusals::new()),
        Arc::new(beamshift_llm_provider::DefaultModelMetadataEnricher),
    )?;
    let req = simple_request(WireFormat::ChatCompletions);
    let cancel_token = req.cancellation.clone();
    let stream = bp_wire.stream(req).await?;
    for _ in 0..80 {
        chunk_tx
            .send(Ok(Bytes::from_static(
                b"data: {\"id\":\"bp\",\"choices\":[{\"delta\":{\"content\":\"x\"}}]}\n\n",
            )))
            .await?;
    }
    tokio::time::sleep(Duration::from_millis(50)).await;
    cancel_token.cancel();

    assert!(
        tokio::time::timeout(Duration::from_secs(2), chunk_tx.closed())
            .await
            .is_ok(),
        "backpressured cancel must close server socket"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    while health.in_flight_count() != 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(health.in_flight_count(), 0);
    drop(stream);

    let buf_id = ProviderInstanceId::parse("buf-cancel")?;
    health.record_error(
        &buf_id,
        HealthEndpointCategory::Chat,
        &LlmError::Auth {
            status: 401,
            message: String::from("auth outage"),
        },
    );
    let buf_wire = ProviderWire::with_shared_state(
        ProviderWireConfig::new(
            buf_id.clone(),
            NormalizedBaseUrl::parse(&format!("http://{addr}/buf"))?,
        ),
        Arc::clone(&health),
        Arc::new(LearnedRefusals::new()),
        Arc::new(beamshift_llm_provider::DefaultModelMetadataEnricher),
    )?;
    let mut buf_stream = buf_wire
        .stream(simple_request(WireFormat::ChatCompletions))
        .await?;
    tokio::time::sleep(Duration::from_millis(50)).await;
    buf_stream.cancel();
    let res = buf_stream.next_event().await;
    assert!(matches!(res, Some(Err(LlmError::Cancelled))));
    assert!(!health.is_available(&buf_id, HealthEndpointCategory::Chat));
    Ok(())
}

#[tokio::test]
async fn truncated_tool_args_preserve_length_and_usage_in_chat_and_responses() -> TestResult {
    let chat_len_sse = concat!(
        "data: {\"id\":\"cl1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_len\",\"function\":{\"name\":\"write\",\"arguments\":\"{\\\"k\\\":\"}}]}}]}\n\n",
        "data: {\"id\":\"cl1\",\"choices\":[{\"delta\":{},\"finish_reason\":\"length\"}]}\n\n",
        "data: {\"id\":\"cl1\",\"choices\":[],\"usage\":{\"prompt_tokens\":10,\"completion_tokens\":20}}\n\n",
        "data: [DONE]\n\n",
    );
    let resp_inc_sse = concat!(
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"i1\",\"call_id\":\"c_inc\",\"name\":\"write\"}}\n\n",
        "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"i1\",\"delta\":\"{\\\"partial\\\":\"}\n\n",
        "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"r_inc\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":11,\"output_tokens\":22}}}\n\n",
    );
    let app = Router::new()
        .route(
            "/chat/chat/completions",
            post(move || async move { sse_response(chat_len_sse) }),
        )
        .route(
            "/resp/responses",
            post(move || async move { sse_response(resp_inc_sse) }),
        );
    let addr = spawn_mock_server(app).await?;

    for (path, fmt, expected_out) in [
        ("chat", WireFormat::ChatCompletions, 20_u64),
        ("resp", WireFormat::Responses, 22_u64),
    ] {
        let wire = ProviderWire::new(ProviderWireConfig::new(
            ProviderInstanceId::parse("len-prec")?,
            NormalizedBaseUrl::parse(&format!("http://{addr}/{path}"))?,
        ))?;
        let mut stream = wire.stream(simple_request(fmt)).await?;
        let mut events = Vec::new();
        while let Some(item) = stream.next_event().await {
            events.push(item?);
        }
        assert!(
            !events
                .iter()
                .any(|e| matches!(e, StreamEvent::ToolCall { .. }))
        );
        assert!(
            events
                .iter()
                .any(|e| matches!(e, StreamEvent::ToolCallError { .. }))
        );
        assert!(events.iter().any(|e| matches!(
            e,
            StreamEvent::Finish {
                reason: FinishReason::Length,
                usage: Some(usage),
                ..
            } if usage.output_tokens == expected_out
        )));
    }
    Ok(())
}

#[tokio::test]
async fn chat_deduplicated_reasoning_refusal_indexless_tools_and_full_usage() -> TestResult {
    let chat_sse = concat!(
        "data: {\"id\":\"c_all\",\"choices\":[{\"delta\":{\"reasoning_content\":\"dup-plain\",\"reasoning_details\":[{\"id\":\"rd1\",\"text\":\"structured\"}]}}]}\n\n",
        "data: {\"id\":\"c_all\",\"choices\":[{\"delta\":{\"refusal\":\"cannot comply\"}}]}\n\n",
        "data: {\"id\":\"c_all\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"c_explicit\",\"function\":{\"name\":\"f0\",\"arguments\":\"{\\\"a\\\":1}\"}}]}}]}\n\n",
        "data: {\"id\":\"c_all\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"id\":\"c_noindex\",\"function\":{\"name\":\"f1\",\"arguments\":\"{\\\"b\\\":\"}}]}}]}\n\n",
        "data: {\"id\":\"c_all\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"function\":{\"arguments\":\"2}\"}}]}}]}\n\n",
        "data: {\"id\":\"c_all\",\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"id\":\"c_all\",\"choices\":[],\"usage\":{\"prompt_tokens\":100,\"completion_tokens\":50,\"cache_creation_input_tokens\":12,\"prompt_tokens_details\":{\"cached_tokens\":30,\"image_tokens\":8,\"audio_tokens\":4},\"completion_tokens_details\":{\"reasoning_tokens\":10,\"audio_tokens\":6},\"cost\":0.0125}}\n\n",
        "data: [DONE]\n\n",
    );
    let app = Router::new().route(
        "/chat/chat/completions",
        post(move || async move { sse_response(chat_sse) }),
    );
    let addr = spawn_mock_server(app).await?;

    let chat_wire = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("chat-fid")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/chat"))?,
    ))?;
    let mut cs = chat_wire
        .stream(simple_request(WireFormat::ChatCompletions))
        .await?;
    let mut chat_events = Vec::new();
    while let Some(ev) = cs.next_event().await {
        chat_events.push(ev?);
    }
    let reasoning_texts: Vec<&str> = chat_events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::ReasoningDelta(d) => d.text.as_deref(),
            _ => None,
        })
        .collect();
    assert_eq!(reasoning_texts, vec!["structured"]);
    assert!(
        chat_events
            .iter()
            .any(|e| *e == StreamEvent::RefusalDelta(String::from("cannot comply")))
    );
    assert!(chat_events.iter().any(|e| matches!(
        e,
        StreamEvent::ToolCall { call_id, arguments, .. }
            if call_id == "c_explicit" && arguments == r#"{"a":1}"#
    )));
    assert!(chat_events.iter().any(|e| matches!(
        e,
        StreamEvent::ToolCall { call_id, arguments, .. }
            if call_id == "c_noindex" && arguments == r#"{"b":2}"#
    )));
    let cu = chat_events
        .iter()
        .find_map(|e| match e {
            StreamEvent::Usage(u) => Some(u),
            _ => None,
        })
        .ok_or("missing chat usage")?;
    assert_eq!(cu.cache_write, Some(12));
    assert_eq!(cu.image_input, Some(8));
    assert_eq!(cu.audio_input, Some(4));
    assert_eq!(cu.audio_output, Some(6));
    let expected_chat_cost = MoneyAmount::from_decimal_str("0.0125")?;
    assert_eq!(
        cu.reported_cost.map(|c| (c.currency, c.amount)),
        Some((Currency::Usd, expected_chat_cost))
    );
    Ok(())
}

#[tokio::test]
async fn responses_deduplicated_reasoning_refusal_and_full_usage() -> TestResult {
    let resp_sse = concat!(
        "event: response.reasoning_summary_text.delta\ndata: {\"type\":\"response.reasoning_summary_text.delta\",\"item_id\":\"rs_1\",\"output_index\":0,\"delta\":\"step 1\"}\n\n",
        "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"output_index\":0,\"item\":{\"type\":\"reasoning\",\"id\":\"rs_1\",\"summary\":[{\"text\":\"step 1\"}],\"encrypted_content\":\"enc_seal\"}}\n\n",
        "event: response.refusal.delta\ndata: {\"type\":\"response.refusal.delta\",\"item_id\":\"m_1\",\"output_index\":1,\"delta\":\"policy refusal\"}\n\n",
        "event: response.refusal.done\ndata: {\"type\":\"response.refusal.done\",\"item_id\":\"m_1\",\"output_index\":1,\"refusal\":\"policy refusal\"}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"r_all\",\"usage\":{\"input_tokens\":80,\"output_tokens\":40,\"input_tokens_details\":{\"cached_tokens\":15,\"cache_write_tokens\":9,\"image_tokens\":5,\"audio_tokens\":3},\"output_tokens_details\":{\"reasoning_tokens\":7,\"audio_tokens\":2},\"cost\":0.005}}}\n\n",
    );
    let app = Router::new().route(
        "/resp/responses",
        post(move || async move { sse_response(resp_sse) }),
    );
    let addr = spawn_mock_server(app).await?;

    let resp_wire = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("resp-fid")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/resp"))?,
    ))?;
    let mut rs = resp_wire
        .stream(simple_request(WireFormat::Responses))
        .await?;
    let mut resp_events = Vec::new();
    while let Some(ev) = rs.next_event().await {
        resp_events.push(ev?);
    }
    let summary_count = resp_events
        .iter()
        .filter(|e| matches!(e, StreamEvent::ReasoningDelta(d) if d.summary.is_some()))
        .count();
    assert_eq!(summary_count, 1);
    assert!(resp_events.iter().any(|e| matches!(
        e,
        StreamEvent::ReasoningDelta(d)
            if d.summary.is_none() && d.encrypted.as_deref() == Some("enc_seal")
    )));
    let refusals: Vec<&str> = resp_events
        .iter()
        .filter_map(|e| match e {
            StreamEvent::RefusalDelta(text) => Some(text.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(refusals, vec!["policy refusal"]);
    let ru = resp_events
        .iter()
        .find_map(|e| match e {
            StreamEvent::Usage(u) => Some(u),
            _ => None,
        })
        .ok_or("missing responses usage")?;
    assert_eq!(ru.cache_write, Some(9));
    assert_eq!(ru.image_input, Some(5));
    assert_eq!(ru.audio_input, Some(3));
    assert_eq!(ru.audio_output, Some(2));
    let expected_resp_cost = MoneyAmount::from_decimal_str("0.005")?;
    assert_eq!(
        ru.reported_cost.map(|c| (c.currency, c.amount)),
        Some((Currency::Usd, expected_resp_cost))
    );
    Ok(())
}

#[test]
fn chat_effort_field_omits_reasoning_effort_when_disabled() -> TestResult {
    let mut req = simple_request(WireFormat::ChatCompletions);
    req.reasoning = Some(ReasoningRequestConfig {
        effort: Some(ReasoningEffort::High),
        enabled: Some(false),
        encoding: ReasoningEncoding::EffortField,
        echo_reasoning_details: false,
    });
    let json = render_chat_completions_json(&req, &AppliedRefusals::default())?;
    assert!(!json.contains("reasoning_effort"));
    Ok(())
}
