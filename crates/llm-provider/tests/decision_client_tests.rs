// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::StatusCode;
use axum::http::header::{CONTENT_TYPE, RETRY_AFTER};
use axum::response::IntoResponse;
use axum::routing::{get, post};
use beamshift_contracts::llm::{
    Currency, HealthEndpointCategory, ModelPricing, MoneyAmount, ProviderInstanceId,
};
use beamshift_core::llm::{NormalizedBaseUrl, SecretString};
use beamshift_llm_provider::{
    CapabilityAutodiscovery, DecisionAnswer, DecisionClient, DecisionClientConfig,
    DecisionQuestion, DecisionRequest, DecisionWireFormat, LlmError, OutageKind,
    ProviderHealthStatus, ProviderHealthTracker, ProviderWire, ProviderWireConfig, RequestContext,
    estimate_decision_spend,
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

fn sample_decision_request(model: &str) -> Result<DecisionRequest, Box<dyn Error + Send + Sync>> {
    let mut request = DecisionRequest::new(
        model,
        "The user asked to drop the staging database without a snapshot.",
        vec![
            DecisionQuestion::Noul {
                id: String::from("destructive"),
                prompt: String::from("Is this action destructive?"),
            },
            DecisionQuestion::Choice {
                id: String::from("lane"),
                prompt: String::from("Which execution lane fits best?"),
                options: vec![
                    String::from("fast"),
                    String::from("safe"),
                    String::from("escalate"),
                ],
            },
            DecisionQuestion::Score {
                id: String::from("risk"),
                prompt: String::from("How severe is the risk?"),
                rubric: vec![
                    String::from("none"),
                    String::from("low"),
                    String::from("medium"),
                    String::from("high"),
                    String::from("critical"),
                ],
            },
        ],
    );
    request.request_context = Some(RequestContext::from_opaque_scope("project:demo:turn-7")?);
    Ok(request)
}

#[tokio::test]
async fn openrouter_alpha_decision_client_autodiscovers_decides_and_tracks_spend_and_health()
-> TestResult {
    let seen_body = Arc::new(Mutex::new(String::new()));
    let decide_route = {
        let seen_body = Arc::clone(&seen_body);
        post(move |body: String| {
            let seen_body = Arc::clone(&seen_body);
            async move {
                *seen_body.lock().await = body;
                let resp = r#"{
                    "model":"typesafe/jev-1.16",
                    "answers":[
                        {"id":"risk","probabilities":{"none":0.0,"low":0.05,"medium":0.15,"high":0.30,"critical":0.50}},
                        {"id":"destructive","p_yes":0.95,"p_no":0.05},
                        {"id":"lane","probabilities":{"fast":0.05,"safe":0.20,"escalate":0.75}}
                    ],
                    "usage":{"prompt_tokens":120,"completion_tokens":0,"cost":0.00000504}
                }"#;
                (StatusCode::OK, [(CONTENT_TYPE, "application/json")], resp)
            }
        })
    };

    let models_route = get(|| async {
        r#"{"data":[{"id":"typesafe/jev-latest","architecture":{"input_modalities":["text"],"output_modalities":["decision"]},"pricing":{"prompt":"0.000000042","completion":"0"}}]}"#
    });

    let app = Router::new()
        .route("/api/v1/models", models_route)
        .route("/api/alpha/decisions", decide_route);
    let addr = spawn_mock_server(app).await?;

    let instance_id = ProviderInstanceId::parse("openrouter-jev")?;
    let mut cfg = ProviderWireConfig::new(
        instance_id.clone(),
        NormalizedBaseUrl::parse(&format!("http://{addr}/api/v1"))?,
    );
    cfg.api_key = Some(SecretString::new("sk-or-v1-test-key-123456"));
    let wire = ProviderWire::new(cfg)?;

    let discovery = CapabilityAutodiscovery::new();
    let (caps, models) = discovery
        .discover(&wire, false, CancellationToken::new())
        .await?;
    assert!(caps.supports_decisions());
    assert_eq!(models.len(), 1);

    let client = DecisionClient::from_discovered(&wire, &caps)?
        .ok_or("expected DecisionClient from discovered capabilities")?;
    let request = sample_decision_request("typesafe/jev-latest")?;
    let response = client.decide(&request).await?;

    assert_eq!(response.model, "typesafe/jev-1.16");
    assert_eq!(response.answers.len(), 3);
    assert_eq!(response.answers[0].id(), "destructive");
    assert_eq!(response.answers[0].as_bool(), Some(true));
    assert_eq!(response.answers[1].id(), "lane");
    assert_eq!(response.answers[1].top_label(), Some("escalate"));
    assert_eq!(response.answers[2].id(), "risk");
    assert_eq!(response.answers[2].top_label(), Some("critical"));

    let expected_score = match &response.answers[2] {
        DecisionAnswer::Score { expected_score, .. } => *expected_score,
        other => return Err(format!("expected Score answer, got {other:?}").into()),
    };
    assert!((expected_score - 0.8125).abs() < 1e-9);
    let expected_idx = response.answers[2]
        .expected_rubric_index()
        .ok_or("missing rubric index")?;
    assert!((expected_idx - 3.25).abs() < 1e-9);

    let spend_est = estimate_decision_spend(&response, models[0].metadata.pricing.as_ref())?;
    assert!(!spend_est.spend.incomplete);
    assert_eq!(
        spend_est.spend.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_picos(5_040_000))
    );

    let snapshot = wire.health().snapshot();
    assert_eq!(snapshot.len(), 1);
    assert_eq!(snapshot[0].category, HealthEndpointCategory::Decision);
    assert_eq!(snapshot[0].total_successes, 1);

    let wire_payload = seen_body.lock().await.clone();
    assert!(wire_payload.contains(r#""type":"noul""#));
    assert!(wire_payload.contains(r#""type":"choice""#));
    assert!(wire_payload.contains(r#""type":"score""#));
    assert!(!wire_payload.contains("project:demo:turn-7"));
    Ok(())
}

#[tokio::test]
async fn local_open_decision_vllm_sr_works_through_same_client_and_calculates_token_spend()
-> TestResult {
    let seen_body = Arc::new(Mutex::new(String::new()));
    let route = {
        let seen_body = Arc::clone(&seen_body);
        post(move |body: String| {
            let seen_body = Arc::clone(&seen_body);
            async move {
                *seen_body.lock().await = body;
                let resp = r#"{
                    "model":"Decision-1.0-Kai-0.6B",
                    "decisions":[
                        {"id":"destructive","probabilities":{"yes":0.10,"no":0.90}},
                        {"id":"lane","probabilities":[{"label":"fast","probability":0.80},{"label":"safe","probability":0.15},{"label":"escalate","probability":0.05}]},
                        {"id":"risk","probabilities":{"none":0.70,"low":0.20,"medium":0.10,"high":0.0,"critical":0.0}}
                    ],
                    "usage":{"input_tokens":1000,"output_tokens":0}
                }"#;
                (StatusCode::OK, [(CONTENT_TYPE, "application/json")], resp)
            }
        })
    };

    let app = Router::new().route("/v1/decisions", route);
    let addr = spawn_mock_server(app).await?;

    let config = DecisionClientConfig::new(
        ProviderInstanceId::parse("local-vllm-sr")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/v1"))?,
        DecisionWireFormat::OpenDecision,
    );
    let client = DecisionClient::new(config)?;
    let request = sample_decision_request("Decision-1.0-Kai-0.6B")?;
    let response = client.decide(&request).await?;

    assert_eq!(response.answers[0].as_bool(), Some(false));
    assert_eq!(response.answers[1].top_label(), Some("fast"));
    assert_eq!(response.answers[2].top_label(), Some("none"));

    let jev_like_pricing = ModelPricing {
        currency: Currency::Usd,
        price_version: String::from("decision-v1"),
        input_per_token: Some(MoneyAmount::from_decimal_str("0.000000042")?),
        output_per_token: Some(MoneyAmount::ZERO),
        cached_input_per_token: None,
        cache_write_per_token: None,
        audio_input_per_token: None,
        image_input_per_token: None,
        cached_audio_input_per_token: None,
        cached_image_input_per_token: None,
        audio_output_per_token: None,
        per_request: None,
        long_context: None,
    };
    let estimate = estimate_decision_spend(&response, Some(&jev_like_pricing))?;
    assert!(!estimate.spend.incomplete);
    assert_eq!(
        estimate.spend.by_currency.get(&Currency::Usd),
        Some(&MoneyAmount::from_decimal_str("0.000042")?)
    );

    let sent = seen_body.lock().await.clone();
    assert!(sent.contains(r#""context":"#));
    assert!(sent.contains(r#""kind":"boolean""#));
    assert!(sent.contains(r#""choices":["fast","safe","escalate"]"#));
    assert!(sent.contains(r#""scale":["none","low","medium","high","critical"]"#));
    Ok(())
}

async fn spawn_decision_error_server(
    secret: &'static str,
) -> Result<SocketAddr, Box<dyn Error + Send + Sync>> {
    let padding = "x".repeat(700);
    let app = Router::new()
        .route(
            "/auth/api/alpha/decisions",
            post({
                let padding = padding.clone();
                move || {
                    let padding = padding.clone();
                    async move {
                        let body = format!(
                            r#"{{"error":{{"message":"unauthorized key {secret} {padding}"}}}}"#
                        );
                        (StatusCode::UNAUTHORIZED, body).into_response()
                    }
                }
            }),
        )
        .route(
            "/quota/api/alpha/decisions",
            post(move || async move {
                let body = format!(
                    r#"{{"error":{{"message":"insufficient credits for Bearer {secret}"}}}}"#
                );
                (StatusCode::PAYMENT_REQUIRED, body).into_response()
            }),
        )
        .route(
            "/throttle/api/alpha/decisions",
            post(move || async move {
                let body = format!(r#"{{"error":{{"message":"rate limit on {secret}"}}}}"#);
                (StatusCode::TOO_MANY_REQUESTS, [(RETRY_AFTER, "7")], body).into_response()
            }),
        );
    spawn_mock_server(app).await
}

#[tokio::test]
async fn decision_client_redacts_secrets_on_401_402_429_and_records_decision_health_only()
-> TestResult {
    let secret = "sk-or-v1-ultra-secret-decision-token-777";
    let addr = spawn_decision_error_server(secret).await?;
    let health = Arc::new(ProviderHealthTracker::new());
    let req = sample_decision_request("typesafe/jev-latest")?;

    let make_client =
        |prefix: &str, id: &str| -> Result<DecisionClient, Box<dyn Error + Send + Sync>> {
            let mut cfg = DecisionClientConfig::new(
                ProviderInstanceId::parse(id)?,
                NormalizedBaseUrl::parse(&format!("http://{addr}/{prefix}/api/v1"))?,
                DecisionWireFormat::OpenRouterAlpha,
            );
            cfg.api_key = Some(SecretString::new(secret));
            Ok(DecisionClient::with_health(cfg, Arc::clone(&health))?)
        };

    let auth_id = ProviderInstanceId::parse("dec-auth")?;
    match make_client("auth", "dec-auth")?.decide(&req).await {
        Err(LlmError::Auth {
            status: 401,
            message,
        }) => {
            assert!(!message.contains(secret));
            assert!(message.contains("[REDACTED]"));
        }
        other => return Err(format!("expected 401 Auth, got {other:?}").into()),
    }
    assert!(matches!(
        health.status(&auth_id, HealthEndpointCategory::Decision),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Auth,
            ..
        }
    ));
    assert_eq!(
        health.status(&auth_id, HealthEndpointCategory::Chat),
        ProviderHealthStatus::Healthy
    );

    let quota_id = ProviderInstanceId::parse("dec-quota")?;
    match make_client("quota", "dec-quota")?.decide(&req).await {
        Err(LlmError::Quota {
            status: 402,
            message,
        }) => {
            assert!(!message.contains(secret));
            assert!(message.contains("[REDACTED]"));
        }
        other => return Err(format!("expected 402 Quota, got {other:?}").into()),
    }
    assert!(matches!(
        health.status(&quota_id, HealthEndpointCategory::Decision),
        ProviderHealthStatus::Outage {
            kind: OutageKind::Quota,
            ..
        }
    ));

    let throttle_id = ProviderInstanceId::parse("dec-throttle")?;
    match make_client("throttle", "dec-throttle")?.decide(&req).await {
        Err(LlmError::Throttle {
            status: 429,
            retry_after,
            message,
        }) => {
            assert_eq!(retry_after, Some(Duration::from_secs(7)));
            assert!(!message.contains(secret));
            assert!(message.contains("[REDACTED]"));
        }
        other => return Err(format!("expected 429 Throttle, got {other:?}").into()),
    }
    assert_eq!(
        health.status(&throttle_id, HealthEndpointCategory::Decision),
        ProviderHealthStatus::Healthy
    );
    Ok(())
}
