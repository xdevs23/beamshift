// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;

use beamshift_core::llm::NormalizedBaseUrl;
use beamshift_llm_provider::{
    DecisionQuestion, DecisionRequest, DecisionWireFormat, LlmError, ProtocolErrorDetail,
    RequestValidationError, parse_decision_response, resolve_decision_target,
};

type TestResult = Result<(), Box<dyn Error + Send + Sync>>;

fn sample_request() -> DecisionRequest {
    DecisionRequest::new(
        "typesafe/jev-latest",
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
    )
}

#[test]
fn decision_target_url_derives_alpha_and_local_paths_without_doubling_prefixes() -> TestResult {
    let or_base = NormalizedBaseUrl::parse("https://openrouter.ai/api/v1")?;
    let (base, path) =
        resolve_decision_target(&or_base, DecisionWireFormat::OpenRouterAlpha, None)?;
    assert_eq!(base.as_str(), "https://openrouter.ai");
    assert_eq!(path, "/api/alpha/decisions");

    let proxy_base = NormalizedBaseUrl::parse("http://127.0.0.1:8080/gw/api/v1")?;
    let (base, path) =
        resolve_decision_target(&proxy_base, DecisionWireFormat::OpenRouterAlpha, None)?;
    assert_eq!(base.as_str(), "http://127.0.0.1:8080/gw");
    assert_eq!(path, "/api/alpha/decisions");

    let local_v1 = NormalizedBaseUrl::parse("http://127.0.0.1:8000/v1")?;
    let (base, path) = resolve_decision_target(&local_v1, DecisionWireFormat::OpenDecision, None)?;
    assert_eq!(base.as_str(), "http://127.0.0.1:8000/v1");
    assert_eq!(path, "/decisions");

    let (base, path) = resolve_decision_target(
        &local_v1,
        DecisionWireFormat::OpenDecision,
        Some("/v1/decisions"),
    )?;
    assert_eq!(base.as_str(), "http://127.0.0.1:8000");
    assert_eq!(path, "/v1/decisions");

    let bad = resolve_decision_target(
        &local_v1,
        DecisionWireFormat::OpenDecision,
        Some("/v1/../secret"),
    );
    assert!(matches!(
        bad,
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidEndpointPath { .. }
        })
    ));
    Ok(())
}

#[test]
fn decision_parser_rejects_invalid_probabilities_missing_ids_and_mismatched_labels() {
    let req = sample_request();

    let negative_prob = br#"{"answers":[
        {"id":"destructive","p_yes":-0.1,"p_no":1.1},
        {"id":"lane","probabilities":{"fast":0.5,"safe":0.3,"escalate":0.2}},
        {"id":"risk","probabilities":{"none":0.2,"low":0.2,"medium":0.2,"high":0.2,"critical":0.2}}
    ]}"#;
    assert!(matches!(
        parse_decision_response(&req, negative_prob, 5, None),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::InvalidProbability { .. },
            ..
        })
    ));

    let out_of_range = br#"{"answers":[
        {"id":"destructive","p_yes":1.5,"p_no":0.0},
        {"id":"lane","probabilities":{"fast":0.5,"safe":0.3,"escalate":0.2}},
        {"id":"risk","probabilities":{"none":0.2,"low":0.2,"medium":0.2,"high":0.2,"critical":0.2}}
    ]}"#;
    assert!(matches!(
        parse_decision_response(&req, out_of_range, 5, None),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::InvalidProbability { .. },
            ..
        })
    ));

    let nan_json = br#"{"answers":[{"id":"destructive","p_yes":NaN,"p_no":1.0}]}"#;
    assert!(matches!(
        parse_decision_response(&req, nan_json, 5, None),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::InvalidJson(_),
            ..
        })
    ));

    let bad_sum = br#"{"answers":[
        {"id":"destructive","p_yes":0.4,"p_no":0.4},
        {"id":"lane","probabilities":{"fast":0.5,"safe":0.3,"escalate":0.2}},
        {"id":"risk","probabilities":{"none":0.2,"low":0.2,"medium":0.2,"high":0.2,"critical":0.2}}
    ]}"#;
    assert!(matches!(
        parse_decision_response(&req, bad_sum, 5, None),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::InvalidProbability { .. },
            ..
        })
    ));

    let missing_question = br#"{"answers":[
        {"id":"destructive","p_yes":0.9,"p_no":0.1},
        {"id":"lane","probabilities":{"fast":0.5,"safe":0.3,"escalate":0.2}}
    ]}"#;
    assert!(matches!(
        parse_decision_response(&req, missing_question, 5, None),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::MissingDecisionAnswer { .. },
            ..
        })
    ));

    let duplicate_question = br#"{"answers":[
        {"id":"destructive","p_yes":0.9,"p_no":0.1},
        {"id":"destructive","p_yes":0.8,"p_no":0.2},
        {"id":"lane","probabilities":{"fast":0.5,"safe":0.3,"escalate":0.2}},
        {"id":"risk","probabilities":{"none":0.2,"low":0.2,"medium":0.2,"high":0.2,"critical":0.2}}
    ]}"#;
    assert!(matches!(
        parse_decision_response(&req, duplicate_question, 5, None),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::DuplicateDecisionAnswer { .. },
            ..
        })
    ));

    let unknown_question = br#"{"answers":[
        {"id":"ghost","p_yes":0.9,"p_no":0.1},
        {"id":"destructive","p_yes":0.9,"p_no":0.1},
        {"id":"lane","probabilities":{"fast":0.5,"safe":0.3,"escalate":0.2}},
        {"id":"risk","probabilities":{"none":0.2,"low":0.2,"medium":0.2,"high":0.2,"critical":0.2}}
    ]}"#;
    assert!(matches!(
        parse_decision_response(&req, unknown_question, 5, None),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::UnexpectedDecisionAnswer { .. },
            ..
        })
    ));

    let mismatched_options = br#"{"answers":[
        {"id":"destructive","p_yes":0.9,"p_no":0.1},
        {"id":"lane","probabilities":{"fast":0.5,"safe":0.3,"wrong_option":0.2}},
        {"id":"risk","probabilities":{"none":0.2,"low":0.2,"medium":0.2,"high":0.2,"critical":0.2}}
    ]}"#;
    assert!(matches!(
        parse_decision_response(&req, mismatched_options, 5, None),
        Err(LlmError::ProtocolError {
            detail: ProtocolErrorDetail::MismatchedDecisionOptions { .. },
            ..
        })
    ));
}

#[test]
fn decision_request_validator_enforces_structural_invariants() {
    let empty_state = DecisionRequest::new(
        "typesafe/jev-latest",
        "   ",
        vec![DecisionQuestion::Noul {
            id: String::from("q1"),
            prompt: String::from("Proceed?"),
        }],
    );
    assert!(matches!(
        empty_state.validate(),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::EmptyDecisionState
        })
    ));

    let too_few = DecisionRequest::new(
        "typesafe/jev-latest",
        "state",
        vec![DecisionQuestion::Choice {
            id: String::from("q1"),
            prompt: String::from("Pick one"),
            options: vec![String::from("only_one")],
        }],
    );
    assert!(matches!(
        too_few.validate(),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::TooFewDecisionOptions { min: 2, .. }
        })
    ));

    let dup_ids = DecisionRequest::new(
        "typesafe/jev-latest",
        "state",
        vec![
            DecisionQuestion::Noul {
                id: String::from("dup"),
                prompt: String::from("First"),
            },
            DecisionQuestion::Noul {
                id: String::from("dup"),
                prompt: String::from("Second"),
            },
        ],
    );
    assert!(matches!(
        dup_ids.validate(),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::DuplicateDecisionQuestionId { .. }
        })
    ));

    let dup_opts = DecisionRequest::new(
        "typesafe/jev-latest",
        "state",
        vec![DecisionQuestion::Score {
            id: String::from("score"),
            prompt: String::from("Rate"),
            rubric: vec![String::from("low"), String::from("low")],
        }],
    );
    assert!(matches!(
        dup_opts.validate(),
        Err(LlmError::InvalidRequest {
            reason: RequestValidationError::DuplicateDecisionOption { .. }
        })
    ));
}
