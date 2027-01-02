// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use axum::Router;
use axum::body::Body;
use axum::extract::State;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use beamshift_contracts::llm::{ProviderInstanceId, WireFormat};
use beamshift_core::ledger::Role;
use beamshift_core::llm::NormalizedBaseUrl;
use beamshift_ledger::projection::{ContentPart, FoldedHistory, NeutralMessage};
use beamshift_llm_provider::{
    LearnedRefusalFlag, LlmError, LlmRequest, ProviderWire, ProviderWireConfig, StreamEvent,
    classify_pre_output_quirk,
};
use tokio::net::TcpListener;
use tokio::sync::Barrier;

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
async fn concurrent_learned_refusal_retry_race_recovers_both_requests() -> TestResult {
    let barrier = Arc::new(Barrier::new(2));
    let route = {
        let barrier = Arc::clone(&barrier);
        post(move |body: String| {
            let barrier = Arc::clone(&barrier);
            async move {
                if body.contains(r#"{"role":"system","content":"Later"}"#) {
                    let wait = barrier.wait().await;
                    tracing::trace!(leader = wait.is_leader(), "race barrier released");
                    return (
                        StatusCode::BAD_REQUEST,
                        r#"{"error":{"code":"SYSTEM_ORDER","message":"system message must be first"}}"#,
                    )
                        .into_response();
                }
                Response::builder()
                    .header(CONTENT_TYPE, "text/event-stream")
                    .body(Body::from(
                        "data: {\"id\":\"ok\",\"choices\":[{\"delta\":{\"content\":\"both-ok\"},\"finish_reason\":\"stop\"}]}\n\ndata: [DONE]\n\n",
                    ))
                    .unwrap_or_else(|_| Response::new(Body::empty()))
            }
        })
    };
    let app = Router::new().route("/race/chat/completions", route);
    let addr = spawn_mock_server(app).await?;

    let wire = ProviderWire::new(ProviderWireConfig::new(
        ProviderInstanceId::parse("race-inst")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/race"))?,
    ))?;
    let history = FoldedHistory {
        system_prefix: vec![String::from("First")],
        messages: vec![
            NeutralMessage {
                role: Role::User,
                parts: vec![ContentPart::Text(String::from("hi"))],
            },
            NeutralMessage {
                role: Role::System,
                parts: vec![ContentPart::Text(String::from("Later"))],
            },
        ],
        active_compaction_cut: None,
    };

    let req1 = LlmRequest::new("m-race", WireFormat::ChatCompletions, history.clone());
    let req2 = LlmRequest::new("m-race", WireFormat::ChatCompletions, history);
    let (r1, r2) = tokio::join!(wire.stream(req1), wire.stream(req2));
    let mut s1 = r1?;
    let mut s2 = r2?;
    let mut t1 = String::new();
    while let Some(ev) = s1.next_event().await {
        if let StreamEvent::TextDelta(t) = ev? {
            t1.push_str(&t);
        }
    }
    let mut t2 = String::new();
    while let Some(ev) = s2.next_event().await {
        if let StreamEvent::TextDelta(t) = ev? {
            t2.push_str(&t);
        }
    }
    assert_eq!(t1, "both-ok");
    assert_eq!(t2, "both-ok");
    Ok(())
}

#[tokio::test]
async fn inapplicable_quirks_do_not_retry_or_learn_and_tool_schema_errors_do_not_false_positive()
-> TestResult {
    assert_eq!(
        classify_pre_output_quirk(Some(400), None, "tools[0].function.name must be a string"),
        None
    );
    assert_eq!(
        classify_pre_output_quirk(Some(400), None, "function_call_output must be a string"),
        Some(LearnedRefusalFlag::ToolMediaAsUser)
    );

    let hits = Arc::new(AtomicUsize::new(0));
    let app = Router::new()
        .route(
            "/chat-tool/chat/completions",
            post(|State(hits): State<Arc<AtomicUsize>>| async move {
                let count = hits.fetch_add(1, Ordering::AcqRel);
                tracing::trace!(count, "chat-tool hit");
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"code":"TOOL_OUTPUT","message":"tool output must be a string"}}"#,
                )
            }),
        )
        .route(
            "/resp-stream-opts/responses",
            post(|State(hits): State<Arc<AtomicUsize>>| async move {
                let count = hits.fetch_add(1, Ordering::AcqRel);
                tracing::trace!(count, "resp-stream-opts hit");
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"code":"NO_STREAM_OPTIONS","message":"unknown parameter stream_options"}}"#,
                )
            }),
        )
        .route(
            "/chat-no-late-sys/chat/completions",
            post(|State(hits): State<Arc<AtomicUsize>>| async move {
                let count = hits.fetch_add(1, Ordering::AcqRel);
                tracing::trace!(count, "chat-no-late-sys hit");
                (
                    StatusCode::BAD_REQUEST,
                    r#"{"error":{"code":"SYSTEM_ORDER","message":"system message must be first"}}"#,
                )
            }),
        )
        .with_state(Arc::clone(&hits));
    let addr = spawn_mock_server(app).await?;

    let chat_id = ProviderInstanceId::parse("no-learn-chat")?;
    let chat_wire = ProviderWire::new(ProviderWireConfig::new(
        chat_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/chat-tool"))?,
    ))?;
    let res1 = chat_wire
        .stream(simple_request("m1", WireFormat::ChatCompletions))
        .await;
    assert!(matches!(res1, Err(LlmError::WireQuirk { .. })));
    assert_eq!(hits.load(Ordering::Acquire), 1);
    assert!(
        chat_wire
            .learned_refusals()
            .snapshot(&chat_id, "m1")
            .is_empty()
    );

    let resp_id = ProviderInstanceId::parse("no-learn-resp")?;
    let resp_wire = ProviderWire::new(ProviderWireConfig::new(
        resp_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/resp-stream-opts"))?,
    ))?;
    let res2 = resp_wire
        .stream(simple_request("m1", WireFormat::Responses))
        .await;
    assert!(matches!(res2, Err(LlmError::WireQuirk { .. })));
    assert_eq!(hits.load(Ordering::Acquire), 2);
    assert!(
        resp_wire
            .learned_refusals()
            .snapshot(&resp_id, "m1")
            .is_empty()
    );

    let sys_id = ProviderInstanceId::parse("no-learn-sys")?;
    let sys_wire = ProviderWire::new(ProviderWireConfig::new(
        sys_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/chat-no-late-sys"))?,
    ))?;
    let res3 = sys_wire
        .stream(simple_request("m1", WireFormat::ChatCompletions))
        .await;
    assert!(matches!(res3, Err(LlmError::WireQuirk { .. })));
    assert_eq!(hits.load(Ordering::Acquire), 3);
    assert!(
        sys_wire
            .learned_refusals()
            .snapshot(&sys_id, "m1")
            .is_empty()
    );
    Ok(())
}
