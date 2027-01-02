// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::http::header::CONTENT_TYPE;
use axum::routing::post;
use beamshift_contracts::llm::{ProviderInstanceId, WireFormat};
use beamshift_core::ledger::Role;
use beamshift_core::llm::{NormalizedBaseUrl, SecretString};
use beamshift_ledger::projection::{ContentPart, FoldedHistory, NeutralMessage};
use beamshift_llm_provider::{
    DataCollectionPolicy, DecisionClient, DecisionClientConfig, DecisionQuestion, DecisionRequest,
    DecisionWireFormat, LlmError, LlmRequest, OpenRouterAttribution, ProtocolErrorDetail,
    ProviderRoutingPreferences, ProviderRoutingSort, ProviderWire, ProviderWireConfig,
    RequestValidationError, discover_from_models_payload, encode_decision_request_with_routing,
    parse_decision_response, resolve_decision_target,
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

fn minimal_decision_request() -> DecisionRequest {
    DecisionRequest::new(
        "typesafe/jev-latest",
        "context",
        vec![DecisionQuestion::Noul {
            id: String::from("q1"),
            prompt: String::from("Proceed?"),
        }],
    )
}

#[tokio::test]
async fn unexpected_decision_answer_redacts_secrets_and_bounds_id() -> TestResult {
    let secret = "my-decision-secret-token-999";
    let huge = "z".repeat(400);
    let body = format!(
        r#"{{"answers":[{{"id":"\u001b[31m{secret} Bearer jwt-abc sk-proj-xyz {huge}","p_yes":0.9,"p_no":0.1}}]}}"#
    );
    let req = minimal_decision_request();
    let api_key = SecretString::new(secret);

    let Err(LlmError::ProtocolError {
        detail: ProtocolErrorDetail::UnexpectedDecisionAnswer { question_id },
        ..
    }) = parse_decision_response(&req, body.as_bytes(), 3, Some(&api_key))
    else {
        return Err("expected UnexpectedDecisionAnswer".into());
    };
    assert!(!question_id.contains(secret));
    assert!(!question_id.contains("jwt-abc"));
    assert!(!question_id.contains("sk-proj-xyz"));
    assert!(!question_id.contains('\x1b'));
    assert!(question_id.contains("[REDACTED]"));
    assert!(question_id.chars().count() <= 131);

    let body_clone = body.clone();
    let app = Router::new().route(
        "/api/alpha/decisions",
        post(move || {
            let body = body_clone.clone();
            async move { (StatusCode::OK, [(CONTENT_TYPE, "application/json")], body) }
        }),
    );
    let addr = spawn_mock_server(app).await?;
    let mut cfg = DecisionClientConfig::new(
        ProviderInstanceId::parse("dec-unexpected")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/api/v1"))?,
        DecisionWireFormat::OpenRouterAlpha,
    );
    cfg.api_key = Some(api_key);
    let client = DecisionClient::new(cfg)?;
    let Err(LlmError::ProtocolError {
        detail: ProtocolErrorDetail::UnexpectedDecisionAnswer { question_id },
        ..
    }) = client.decide(&req).await
    else {
        return Err("expected UnexpectedDecisionAnswer from client".into());
    };
    assert!(!question_id.contains(secret));
    assert!(question_id.contains("[REDACTED]"));
    Ok(())
}

#[test]
fn openrouter_attribution_hardening_rejects_leaks_and_allows_normal_words() -> TestResult {
    let ok = OpenRouterAttribution::new(
        Some(String::from("https://helpdesk-app.example")),
        Some(String::from("Task-Runner")),
    );
    let headers = ok.to_headers()?;
    assert_eq!(headers.len(), 2);

    for bad_title in [
        "Beamshift /home/alice/project",
        "App in /Users/bob/code",
        "Path /root/secret",
        "Temp /tmp/scratch",
        "Log /var/log/app",
        "Config /etc/passwd",
        "Link file:///etc/hosts",
        "Win C:\\Users\\alice",
        "WinFwd D:/repo/src",
        "Url https://alice:secret@internal.example/app",
        "Key sk-or-v1-abc123",
        "Key sk-proj-abc123",
        "Key sk-ant-abc123",
        "Key sk-0123456789abcdef",
        "Line\nBreak",
    ] {
        let attr = OpenRouterAttribution::new(None, Some(String::from(bad_title)));
        assert!(
            attr.to_headers().is_err(),
            "expected bad title to be rejected: {bad_title}"
        );
    }

    for bad_referer in [
        "https://user:pass@beamshift.example",
        "https://beamshift.example/home/alice/repo",
        "https://beamshift.example/tmp/run",
        "https://beamshift.example/c:/work",
        "https://beamshift.example?token=secret",
        "https://beamshift.example#frag",
        "https://:8080/app",
        "https:///path",
        "https://beamshift.example/sk-or-v1-secret",
        " https://beamshift.example",
    ] {
        let attr = OpenRouterAttribution::new(Some(String::from(bad_referer)), None);
        assert!(
            attr.to_headers().is_err(),
            "expected bad referer to be rejected: {bad_referer}"
        );
    }
    Ok(())
}

#[test]
fn raw_non_trimmed_validation_and_bounds_reject_padding_and_oversized_fields() {
    let padded_id = DecisionRequest::new(
        "typesafe/jev-latest",
        "state",
        vec![DecisionQuestion::Noul {
            id: String::from(" q1 "),
            prompt: String::from("Proceed?"),
        }],
    );
    assert!(matches!(
        padded_id.validate(),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidDecisionQuestionId
        })
    ));

    let ctrl_opt = DecisionRequest::new(
        "typesafe/jev-latest",
        "state",
        vec![DecisionQuestion::Choice {
            id: String::from("q1"),
            prompt: String::from("Pick"),
            options: vec![String::from("\nfast\r\n"), String::from("safe")],
        }],
    );
    assert!(matches!(
        ctrl_opt.validate(),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidDecisionOption { .. }
        })
    ));

    let oversized_prompt = DecisionRequest::new(
        "typesafe/jev-latest",
        "state",
        vec![DecisionQuestion::Noul {
            id: String::from("q1"),
            prompt: "p".repeat(16_385),
        }],
    );
    assert!(matches!(
        oversized_prompt.validate(),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::DecisionPromptTooLarge { max: 16_384, .. }
        })
    ));

    let oversized_opt = DecisionRequest::new(
        "typesafe/jev-latest",
        "state",
        vec![DecisionQuestion::Score {
            id: String::from("q1"),
            prompt: String::from("Rate"),
            rubric: vec!["x".repeat(257), String::from("ok")],
        }],
    );
    assert!(matches!(
        oversized_opt.validate(),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidDecisionOption { .. }
        })
    ));

    for bad_slug in [" Anthropic", "Anthropic ", "\nAnthropic\r\n"] {
        let routing = ProviderRoutingPreferences {
            order: vec![String::from(bad_slug)],
            ..ProviderRoutingPreferences::default()
        };
        assert!(matches!(
            routing.validate(),
            Err(LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidProviderRoutingSlug
            })
        ));
    }
}

#[tokio::test]
async fn encoded_slash_traversal_is_blocked_and_models_decision_paths_are_allowlisted() -> TestResult
{
    let local_v1 = NormalizedBaseUrl::parse("http://127.0.0.1:8000/v1")?;

    for bad_path in [
        "/v1/a%2f..%2fadmin",
        "/v1/a%2F..%2Fadmin",
        "/v1/a%5cb",
        "/v1/a%5Cb",
        "/v1/%2e%2e/admin",
        "/v1/%2E/admin",
        " /v1/decisions",
    ] {
        assert!(
            resolve_decision_target(&local_v1, DecisionWireFormat::OpenDecision, Some(bad_path))
                .is_err(),
            "expected invalid endpoint path: {bad_path}"
        );
    }

    for bad_base in [
        "http://127.0.0.1:8000/v1%2f..%2fadmin",
        "http://127.0.0.1:8000/v1%5cadmin",
        "http://127.0.0.1:8000/v1/%2E/admin",
    ] {
        let wire = ProviderWire::new(ProviderWireConfig::new(
            ProviderInstanceId::parse("enc-base")?,
            NormalizedBaseUrl::parse(bad_base)?,
        ))?;
        assert!(matches!(
            wire.list_models(CancellationToken::new()).await,
            Err(LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidBaseUrl { .. }
            })
        ));
    }

    let (base, path) = resolve_decision_target(
        &local_v1,
        DecisionWireFormat::OpenRouterAlpha,
        Some("/api/alpha/decisions"),
    )?;
    assert_eq!(base.as_str(), "http://127.0.0.1:8000");
    assert_eq!(path, "/api/alpha/decisions");

    let (base, path) = resolve_decision_target(
        &local_v1,
        DecisionWireFormat::OpenDecision,
        Some("/api/v1/decisions"),
    )?;
    assert_eq!(base.as_str(), "http://127.0.0.1:8000");
    assert_eq!(path, "/api/v1/decisions");

    let malicious_models = br#"{"data":[
        {
            "id":"typesafe/jev-latest",
            "endpoints":["/admin/billing/decisions","/v1/%2f..%2fsecret"]
        }
    ]}"#;
    let or_url = NormalizedBaseUrl::parse("https://openrouter.ai/api/v1")?;
    let caps = discover_from_models_payload(&or_url, malicious_models, 10)?;
    assert!(caps.supports_decisions());
    assert_eq!(
        caps.decision_endpoint_path.as_deref(),
        Some("/api/alpha/decisions")
    );
    Ok(())
}

fn strict_instance_routing() -> ProviderRoutingPreferences {
    ProviderRoutingPreferences {
        only: vec![String::from("Anthropic"), String::from("Bedrock")],
        ignore: vec![String::from("UnsafeA")],
        allow_fallbacks: Some(false),
        require_parameters: Some(true),
        data_collection: Some(DataCollectionPolicy::Deny),
        zdr: Some(true),
        sort: Some(ProviderRoutingSort::Price),
        ..ProviderRoutingPreferences::default()
    }
}

#[test]
fn instance_privacy_routing_merge_only_tightens_constraints() {
    let instance = strict_instance_routing();
    let request = ProviderRoutingPreferences {
        only: vec![String::from("Anthropic"), String::from("Other")],
        ignore: vec![String::from("UnsafeB")],
        allow_fallbacks: Some(true),
        require_parameters: Some(false),
        data_collection: Some(DataCollectionPolicy::Allow),
        zdr: Some(false),
        sort: Some(ProviderRoutingSort::Latency),
        ..ProviderRoutingPreferences::default()
    };
    let merged = ProviderRoutingPreferences::merge_with_instance_defaults(&instance, &request);
    assert_eq!(merged.zdr, Some(true));
    assert_eq!(merged.data_collection, Some(DataCollectionPolicy::Deny));
    assert_eq!(merged.only, vec![String::from("Anthropic")]);
    assert_eq!(
        merged.ignore,
        vec![String::from("UnsafeA"), String::from("UnsafeB")]
    );
    assert_eq!(merged.allow_fallbacks, Some(false));
    assert_eq!(merged.require_parameters, Some(true));
    assert_eq!(merged.sort, Some(ProviderRoutingSort::Latency));

    let disjoint_req = ProviderRoutingPreferences {
        only: vec![String::from("OtherOnly")],
        ..ProviderRoutingPreferences::default()
    };
    let merged_disjoint =
        ProviderRoutingPreferences::merge_with_instance_defaults(&instance, &disjoint_req);
    assert_eq!(merged_disjoint.only, instance.only);
}

#[tokio::test]
async fn instance_privacy_routing_is_enforced_across_chat_and_decision_clients() -> TestResult {
    let instance = strict_instance_routing();
    let seen_chat = Arc::new(Mutex::new(String::new()));
    let app = Router::new().route(
        "/api/v1/chat/completions",
        post({
            let seen_chat = Arc::clone(&seen_chat);
            move |body: String| {
                let seen_chat = Arc::clone(&seen_chat);
                async move {
                    *seen_chat.lock().await = body;
                    (
                        StatusCode::OK,
                        [(CONTENT_TYPE, "application/json")],
                        r#"{"id":"g1","choices":[{"finish_reason":"stop","message":{"content":"ok"}}]}"#,
                    )
                }
            }
        }),
    );
    let addr = spawn_mock_server(app).await?;
    let mut wire_cfg = ProviderWireConfig::new(
        ProviderInstanceId::parse("priv-merge")?,
        NormalizedBaseUrl::parse(&format!("http://{addr}/api/v1"))?,
    );
    wire_cfg.provider_routing = Some(instance.clone());
    let wire = ProviderWire::new(wire_cfg)?;

    let mut llm_req = LlmRequest::new(
        "anthropic/claude-sonnet-4.5",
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
    llm_req.provider_routing = Some(ProviderRoutingPreferences {
        sort: Some(ProviderRoutingSort::Latency),
        ..ProviderRoutingPreferences::default()
    });
    let resp = wire.complete(llm_req).await?;
    assert_eq!(resp.text.as_deref(), Some("ok"));
    let body = seen_chat.lock().await.clone();
    assert!(body.contains(r#""zdr":true"#));
    assert!(body.contains(r#""data_collection":"deny""#));
    assert!(body.contains(r#""sort":"latency""#));

    let dec_req = minimal_decision_request();
    let alpha_json = encode_decision_request_with_routing(
        DecisionWireFormat::OpenRouterAlpha,
        &dec_req,
        Some(&instance),
    )?;
    assert!(alpha_json.contains(r#""zdr":true"#));
    assert!(alpha_json.contains(r#""data_collection":"deny""#));

    assert!(matches!(
        encode_decision_request_with_routing(
            DecisionWireFormat::OpenDecision,
            &dec_req,
            Some(&instance),
        ),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::UnsupportedStrictPrivacyRouting {
                wire_format: DecisionWireFormat::OpenDecision
            }
        })
    ));

    let dec_alpha =
        DecisionClient::from_provider_wire(&wire, DecisionWireFormat::OpenRouterAlpha, None)?;
    assert_eq!(dec_alpha.config().provider_routing, Some(instance));

    assert!(matches!(
        DecisionClient::from_provider_wire(&wire, DecisionWireFormat::OpenDecision, None),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::UnsupportedStrictPrivacyRouting {
                wire_format: DecisionWireFormat::OpenDecision
            }
        })
    ));
    Ok(())
}
