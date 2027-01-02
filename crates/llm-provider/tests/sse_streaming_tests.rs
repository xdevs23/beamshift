// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;

use axum::Router;
use axum::body::Body;
use axum::http::header::CONTENT_TYPE;
use axum::response::Response;
use axum::routing::post;
use beamshift_contracts::llm::{ProviderInstanceId, WireFormat};
use beamshift_core::ledger::Role;
use beamshift_core::llm::NormalizedBaseUrl;
use beamshift_ledger::projection::{ContentPart, FoldedHistory, NeutralMessage};
use beamshift_llm_provider::{
    FinishReason, LlmError, LlmRequest, ProtocolErrorDetail, ProviderWire, ProviderWireConfig,
    SseDecoder, SseFrame, StreamEvent,
};
use bytes::Bytes;
use futures_util::stream;
use tokio::net::TcpListener;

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
        "test-model",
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

fn sse_response_from_chunks(chunks: Vec<Bytes>) -> Response<Body> {
    let body = Body::from_stream(stream::iter(
        chunks.into_iter().map(Ok::<Bytes, std::io::Error>),
    ));
    let mut builder = Response::builder();
    builder = builder.header(CONTENT_TYPE, "text/event-stream");
    match builder.body(body) {
        Ok(response) => response,
        Err(_) => Response::new(Body::empty()),
    }
}

#[test]
fn sse_decoder_handles_one_byte_utf8_splits_crlf_and_bounds() -> TestResult {
    let raw = "\u{feff}: keepalive\r\nevent: message\r\ndata: héllo 🌍\r\ndata: 世界\r\n\r\ndata: [DONE]\n\n";
    let mut decoder = SseDecoder::new(4096);
    let mut frames = Vec::new();
    for byte in raw.as_bytes() {
        frames.extend(decoder.push_chunk(&[*byte])?);
    }
    frames.extend(decoder.finish()?);

    assert_eq!(
        frames,
        vec![
            SseFrame::Event {
                event_type: Some(String::from("message")),
                data: String::from("héllo 🌍\n世界"),
                id: None,
            },
            SseFrame::Done,
        ]
    );

    let mut small = SseDecoder::new(1024);
    let overflow = small.push_chunk(&vec![b'a'; 2048]);
    assert!(matches!(
        overflow,
        Err(ProtocolErrorDetail::SseBufferOverflow { limit_bytes: 1024 })
    ));

    let mut bad_utf8 = SseDecoder::new(1024);
    drop(bad_utf8.push_chunk(&[0xff, 0xfe])?);
    assert!(matches!(
        bad_utf8.finish(),
        Err(ProtocolErrorDetail::InvalidUtf8(_))
    ));
    Ok(())
}

#[tokio::test]
async fn chat_completions_buffers_finish_until_eof_capturing_trailing_usage_and_split_utf8()
-> TestResult {
    let full_sse = concat!(
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"reasoning_content\":\"think\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"content\":\"Olá 🚀\"}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_a\",\"function\":{\"name\":\"search\",\"arguments\":\"{\\\"q\\\":\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"function\":{\"arguments\":\"\\\"rust\\\"}\"}}]},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: {\"id\":\"chatcmpl-1\",\"choices\":[],\"usage\":{\"prompt_tokens\":120,\"completion_tokens\":45,\"prompt_tokens_details\":{\"cached_tokens\":30},\"completion_tokens_details\":{\"reasoning_tokens\":15}}}\n\n",
        "data: [DONE]\n\n",
    );

    let chunks: Vec<Bytes> = full_sse
        .as_bytes()
        .chunks(3)
        .map(Bytes::copy_from_slice)
        .collect();

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || {
            let chunks = chunks.clone();
            async move { sse_response_from_chunks(chunks) }
        }),
    );
    let addr = spawn_mock_server(app).await?;

    let config = ProviderWireConfig::new(
        ProviderInstanceId::parse("local-chat")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
    );
    let wire = ProviderWire::new(config)?;
    let mut stream = wire
        .stream(simple_request(WireFormat::ChatCompletions))
        .await?;

    let mut events = Vec::new();
    while let Some(item) = stream.next_event().await {
        events.push(item?);
    }

    assert!(events.iter().any(|e| matches!(
        e,
        StreamEvent::TextDelta(text) if text == "Olá 🚀"
    )));
    assert!(events.iter().any(|e| matches!(
        e,
        StreamEvent::ToolCall { call_id, name, arguments, .. }
            if call_id == "call_a" && name == "search" && arguments == r#"{"q":"rust"}"#
    )));

    let finish = events.last().ok_or("missing terminal event")?;
    match finish {
        StreamEvent::Finish {
            reason,
            response_id,
            usage: Some(usage),
        } => {
            assert_eq!(*reason, FinishReason::ToolCalls);
            assert_eq!(response_id.as_deref(), Some("chatcmpl-1"));
            assert_eq!(usage.input_tokens, 120);
            assert_eq!(usage.output_tokens, 45);
            assert_eq!(usage.cached_input, Some(30));
            assert_eq!(usage.reasoning_tokens, Some(15));
        }
        other => return Err(format!("unexpected terminal event: {other:?}").into()),
    }
    Ok(())
}

#[tokio::test]
async fn chat_completions_malformed_tool_arguments_errors_loudly_without_coercion() -> TestResult {
    let bad_sse = concat!(
        "data: {\"id\":\"chatcmpl-bad\",\"choices\":[{\"delta\":{\"tool_calls\":[{\"index\":0,\"id\":\"call_bad\",\"function\":{\"name\":\"edit_file\",\"arguments\":\"{\\\"path\\\":\\\"a.rs\\\"\"}}]}}]}\n\n",
        "data: {\"id\":\"chatcmpl-bad\",\"choices\":[{\"delta\":{},\"finish_reason\":\"tool_calls\"}]}\n\n",
        "data: [DONE]\n\n",
    );

    let app = Router::new().route(
        "/v1/chat/completions",
        post(move || async move {
            sse_response_from_chunks(vec![Bytes::from_static(bad_sse.as_bytes())])
        }),
    );
    let addr = spawn_mock_server(app).await?;

    let config = ProviderWireConfig::new(
        ProviderInstanceId::parse("chat-malformed")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
    );
    let wire = ProviderWire::new(config)?;
    let mut stream = wire
        .stream(simple_request(WireFormat::ChatCompletions))
        .await?;

    let mut saw_tool_call_error = false;
    let mut saw_malformed_err = false;
    while let Some(item) = stream.next_event().await {
        match item {
            Ok(StreamEvent::ToolCall { .. }) => {
                return Err("malformed arguments must never coerce into ToolCall".into());
            }
            Ok(StreamEvent::ToolCallError {
                call_id,
                name,
                raw_arguments,
                ..
            }) => {
                assert_eq!(call_id, "call_bad");
                assert_eq!(name, "edit_file");
                assert_eq!(raw_arguments, r#"{"path":"a.rs""#);
                saw_tool_call_error = true;
            }
            Ok(_) => {}
            Err(LlmError::MalformedToolArguments {
                call_id,
                tool_name,
                raw_arguments,
                ..
            }) => {
                assert_eq!(call_id, "call_bad");
                assert_eq!(tool_name, "edit_file");
                assert_eq!(raw_arguments, r#"{"path":"a.rs""#);
                saw_malformed_err = true;
            }
            Err(other) => return Err(format!("unexpected error: {other}").into()),
        }
    }

    assert!(saw_tool_call_error);
    assert!(saw_malformed_err);
    assert!(wire.health().is_available(
        &ProviderInstanceId::parse("chat-malformed")?,
        beamshift_contracts::llm::HealthEndpointCategory::Chat,
    ));
    Ok(())
}

#[tokio::test]
async fn responses_incomplete_maps_max_output_tokens_to_length_and_inline_failed_to_typed_error()
-> TestResult {
    let incomplete_sse = concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_inc\"}}\n\n",
        "event: response.output_text.delta\ndata: {\"type\":\"response.output_text.delta\",\"delta\":\"partial\"}\n\n",
        "event: response.incomplete\ndata: {\"type\":\"response.incomplete\",\"response\":{\"id\":\"resp_inc\",\"incomplete_details\":{\"reason\":\"max_output_tokens\"},\"usage\":{\"input_tokens\":10,\"output_tokens\":50}}}\n\n",
    );
    let failed_sse = "event: response.failed\ndata: {\"type\":\"response.failed\",\"response\":{\"id\":\"resp_fail\",\"error\":{\"code\":\"too_many_images\",\"message\":\"Request exceeds maximum of 10 images\"}}}\n\n";

    let app = Router::new()
        .route(
            "/incomplete/responses",
            post(move || async move {
                sse_response_from_chunks(vec![Bytes::from_static(incomplete_sse.as_bytes())])
            }),
        )
        .route(
            "/failed/responses",
            post(move || async move {
                sse_response_from_chunks(vec![Bytes::from_static(failed_sse.as_bytes())])
            }),
        );
    let addr = spawn_mock_server(app).await?;

    let wire_inc = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("resp-inc")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/incomplete"))?,
    ))?;
    let mut stream = wire_inc
        .stream(simple_request(WireFormat::Responses))
        .await?;
    let mut events = Vec::new();
    while let Some(item) = stream.next_event().await {
        events.push(item?);
    }
    assert!(events.iter().any(|e| matches!(
        e,
        StreamEvent::Finish {
            reason: FinishReason::Length,
            response_id: Some(id),
            usage: Some(usage),
        } if id == "resp_inc" && usage.output_tokens == 50
    )));

    let wire_fail = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("resp-fail")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/failed"))?,
    ))?;
    let mut fail_stream = wire_fail
        .stream(simple_request(WireFormat::Responses))
        .await?;
    let first = fail_stream
        .next_event()
        .await
        .ok_or("expected error event")?;
    match first {
        Err(LlmError::TooManyImages { limit, .. }) => {
            assert_eq!(limit.max_items, Some(10));
        }
        other => return Err(format!("expected TooManyImages, got {other:?}").into()),
    }
    Ok(())
}

#[tokio::test]
async fn responses_split_function_call_and_malformed_arguments() -> TestResult {
    let valid_sse = concat!(
        "event: response.created\ndata: {\"type\":\"response.created\",\"response\":{\"id\":\"resp_fc\"}}\n\n",
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"item_1\",\"call_id\":\"call_1\",\"name\":\"lookup\"}}\n\n",
        "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"item_1\",\"delta\":\"{\\\"id\\\":\"}\n\n",
        "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"item_1\",\"delta\":\"42}\"}\n\n",
        "event: response.function_call_arguments.done\ndata: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"item_id\":\"item_1\"}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_fc\",\"usage\":{\"input_tokens\":5,\"output_tokens\":8}}}\n\n",
    );
    let bad_sse = concat!(
        "event: response.output_item.added\ndata: {\"type\":\"response.output_item.added\",\"output_index\":0,\"item\":{\"type\":\"function_call\",\"id\":\"item_bad\",\"call_id\":\"call_bad\",\"name\":\"lookup\"}}\n\n",
        "event: response.function_call_arguments.delta\ndata: {\"type\":\"response.function_call_arguments.delta\",\"output_index\":0,\"item_id\":\"item_bad\",\"delta\":\"not-json\"}\n\n",
        "event: response.function_call_arguments.done\ndata: {\"type\":\"response.function_call_arguments.done\",\"output_index\":0,\"item_id\":\"item_bad\"}\n\n",
        "event: response.completed\ndata: {\"type\":\"response.completed\",\"response\":{\"id\":\"resp_fc_bad\",\"usage\":{\"input_tokens\":4,\"output_tokens\":6}}}\n\n",
    );

    let app = Router::new()
        .route(
            "/ok/responses",
            post(move || async move {
                sse_response_from_chunks(vec![Bytes::from_static(valid_sse.as_bytes())])
            }),
        )
        .route(
            "/bad/responses",
            post(move || async move {
                sse_response_from_chunks(vec![Bytes::from_static(bad_sse.as_bytes())])
            }),
        );
    let addr = spawn_mock_server(app).await?;

    let wire_ok = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("resp-fc-ok")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/ok"))?,
    ))?;
    let mut ok_stream = wire_ok
        .stream(simple_request(WireFormat::Responses))
        .await?;
    let mut ok_events = Vec::new();
    while let Some(item) = ok_stream.next_event().await {
        ok_events.push(item?);
    }
    assert!(ok_events.iter().any(|e| matches!(
        e,
        StreamEvent::ToolCall { call_id, name, arguments, .. }
            if call_id == "call_1" && name == "lookup" && arguments == r#"{"id":42}"#
    )));
    assert!(ok_events.iter().any(|e| matches!(
        e,
        StreamEvent::Finish {
            reason: FinishReason::ToolCalls,
            ..
        }
    )));

    let wire_bad = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("resp-fc-bad")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/bad"))?,
    ))?;
    let mut bad_stream = wire_bad
        .stream(simple_request(WireFormat::Responses))
        .await?;
    let first = bad_stream.next_event().await.ok_or("expected tool error")?;
    assert!(matches!(first, Ok(StreamEvent::ToolCallError { .. })));
    let second = bad_stream.next_event().await.ok_or("expected usage")?;
    assert!(matches!(
        second,
        Ok(StreamEvent::Usage(ref usage)) if usage.input_tokens == 4 && usage.output_tokens == 6
    ));
    let third = bad_stream.next_event().await.ok_or("expected err")?;
    assert!(matches!(
        third,
        Err(LlmError::MalformedToolArguments { .. })
    ));
    Ok(())
}
