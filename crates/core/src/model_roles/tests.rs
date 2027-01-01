// SPDX-License-Identifier: AGPL-3.0-only

use std::str::FromStr;

use crate::HarnessId;
use crate::ledger::ReasoningEffort;

use super::{
    FallbackFailureClass, ModelRole, ModelRoleValidationError, RoleExecutionFailureKind,
    RoleModelEntry, classify_provider_error_message, classify_role_execution_failure,
    validate_role_entries,
};

#[test]
fn model_role_parses_all_nine_built_in_roles_and_rejects_unknown()
-> Result<(), Box<dyn std::error::Error>> {
    assert_eq!(ModelRole::ALL.len(), 9);
    for role in ModelRole::ALL {
        assert_eq!(ModelRole::from_str(role.as_str())?, role);
        assert!(!role.display_name().is_empty());
        assert!(!role.description().is_empty());
        assert!(!role.description().contains('—'));
        assert!(!role.description().contains(';'));
        if role == ModelRole::SessionOrchestrator {
            assert!(!role.allows_same_as_conversation());
        } else {
            assert!(role.allows_same_as_conversation());
        }
    }
    assert_eq!(ModelRole::from_str("security")?, ModelRole::Security);
    assert_eq!(ModelRole::Security.as_str(), "security");
    assert_eq!(ModelRole::Security.display_name(), "Security");
    assert_eq!(
        ModelRole::Security.description(),
        "Security audits, auth, crypto and safeguard-sensitive work"
    );
    assert!(ModelRole::Security.allows_same_as_conversation());
    assert!(!ModelRole::Security.prefers_lowest_effort());
    assert_eq!(
        ModelRole::from_str("low_level_engineering")?,
        ModelRole::LowLevelEngineering
    );
    assert_eq!(
        ModelRole::LowLevelEngineering.as_str(),
        "low_level_engineering"
    );
    assert_eq!(
        ModelRole::LowLevelEngineering.display_name(),
        "Advanced/Low-Level Engineering"
    );
    assert_eq!(
        ModelRole::LowLevelEngineering.description(),
        "Low-level details, no architecture, orchestrator reshapes"
    );
    assert!(ModelRole::LowLevelEngineering.allows_same_as_conversation());
    assert!(!ModelRole::LowLevelEngineering.prefers_lowest_effort());
    assert!(ModelRole::from_str("unknown_role").is_err());
    Ok(())
}

#[test]
fn validate_role_entries_enforces_non_empty_unique_slug_and_orchestrator_rules()
-> Result<(), Box<dyn std::error::Error>> {
    let harness_a = HarnessId::parse("harness-a")?;
    let harness_b = HarnessId::parse("harness-b")?;

    assert_eq!(
        validate_role_entries(ModelRole::Implementer, &[]),
        Err(ModelRoleValidationError::EmptyEntries {
            role: ModelRole::Implementer
        })
    );

    assert_eq!(
        validate_role_entries(
            ModelRole::SessionOrchestrator,
            &[RoleModelEntry::SameAsConversation],
        ),
        Err(ModelRoleValidationError::SameAsConversationDisallowed {
            role: ModelRole::SessionOrchestrator
        })
    );

    assert_eq!(
        validate_role_entries(
            ModelRole::TitleGeneration,
            &[
                RoleModelEntry::SameAsConversation,
                RoleModelEntry::SameAsConversation,
            ],
        ),
        Err(ModelRoleValidationError::DuplicateEntry {
            role: ModelRole::TitleGeneration
        })
    );

    assert_eq!(
        validate_role_entries(
            ModelRole::CodeReviewer,
            &[
                RoleModelEntry::Specific {
                    harness: harness_a.clone(),
                    model_id: String::from("model-alpha"),
                    reasoning_effort: ReasoningEffort::High,
                },
                RoleModelEntry::Specific {
                    harness: harness_a,
                    model_id: String::from("  model-alpha  "),
                    reasoning_effort: ReasoningEffort::Medium,
                },
            ],
        ),
        Err(ModelRoleValidationError::DuplicateEntry {
            role: ModelRole::CodeReviewer
        })
    );

    for bad_slug in ["   ", "--bad-flag", "model with space", "bad\x07slug"] {
        assert_eq!(
            validate_role_entries(
                ModelRole::Designer,
                &[RoleModelEntry::Specific {
                    harness: harness_b.clone(),
                    model_id: bad_slug.to_owned(),
                    reasoning_effort: ReasoningEffort::High,
                }],
            ),
            Err(ModelRoleValidationError::InvalidModelId {
                role: ModelRole::Designer
            })
        );
    }

    let valid = validate_role_entries(
        ModelRole::TitleGeneration,
        &[
            RoleModelEntry::Specific {
                harness: harness_b,
                model_id: String::from("  fast-model  "),
                reasoning_effort: ReasoningEffort::Low,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;
    assert_eq!(valid.len(), 2);
    assert_eq!(
        valid[0],
        RoleModelEntry::Specific {
            harness: HarnessId::parse("harness-b")?,
            model_id: String::from("fast-model"),
            reasoning_effort: ReasoningEffort::Low,
        }
    );
    assert_eq!(valid[1], RoleModelEntry::SameAsConversation);
    Ok(())
}

#[test]
fn validate_role_entries_accepts_security_specific_and_same_as_conversation()
-> Result<(), Box<dyn std::error::Error>> {
    let harness_b = HarnessId::parse("harness-b")?;
    let security_valid = validate_role_entries(
        ModelRole::Security,
        &[
            RoleModelEntry::Specific {
                harness: harness_b.clone(),
                model_id: String::from("  sec-model  "),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;
    assert_eq!(
        security_valid,
        vec![
            RoleModelEntry::Specific {
                harness: harness_b,
                model_id: String::from("sec-model"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::SameAsConversation,
        ]
    );
    Ok(())
}

#[test]
fn validate_role_entries_accepts_low_level_engineering_specific_and_same_as_conversation()
-> Result<(), Box<dyn std::error::Error>> {
    let harness_a = HarnessId::parse("harness-a")?;
    let valid = validate_role_entries(
        ModelRole::LowLevelEngineering,
        &[
            RoleModelEntry::Specific {
                harness: harness_a.clone(),
                model_id: String::from("  systems-model  "),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::SameAsConversation,
        ],
    )?;
    assert_eq!(
        valid,
        vec![
            RoleModelEntry::Specific {
                harness: harness_a,
                model_id: String::from("systems-model"),
                reasoning_effort: ReasoningEffort::High,
            },
            RoleModelEntry::SameAsConversation,
        ]
    );
    Ok(())
}

#[test]
fn failure_classifier_marks_unrecoverable_errors_fallbackable() {
    for kind in [
        RoleExecutionFailureKind::HarnessConsentDisabled,
        RoleExecutionFailureKind::ModelDisallowedByAllowlist,
        RoleExecutionFailureKind::ModelNotAvailableInCatalog,
        RoleExecutionFailureKind::HarnessAuthRequired,
        RoleExecutionFailureKind::HarnessUnavailable,
    ] {
        assert_eq!(
            classify_role_execution_failure(kind),
            FallbackFailureClass::UnrecoverableFallbackable
        );
    }

    for msg in [
        "Request blocked by cyber safeguard policy",
        "Blocked by cybersecurity safeguards",
        "Output blocked by content filtering policy",
        "Request flagged by our safety system",
        "This prompt violates our usage policies",
        "Refused by safety filter: disallowed content",
        "HTTP 400 Bad Request: content_policy_violation",
        "Refused due to usage policy violation",
        "Missing subscription for requested model",
        "Your plan does not include this model; upgrade your plan",
        "Failed to authenticate: OAuth session expired and could not be refreshed",
        "HTTP 401 Unauthorized: invalid API key",
        "HTTP 401 Unauthorized (req-500-abc)",
        "HTTP 402 Payment Required: minimum top-up 500 credits",
        "HTTP 403 Forbidden: credentials revoked",
        "HTTP 404: model has been retired and is no longer supported",
        "404 model_not_supported",
        "Unsupported model slug",
        "Selected model is disabled",
        "permission_denied: you do not have access to this model",
    ] {
        assert_eq!(
            classify_provider_error_message(msg),
            FallbackFailureClass::UnrecoverableFallbackable,
            "expected unrecoverable for: {msg}"
        );
    }
}

#[test]
fn failure_classifier_never_falls_back_on_transient_or_unrelated_errors() {
    for kind in [
        RoleExecutionFailureKind::VmNotWarm,
        RoleExecutionFailureKind::Cancelled,
        RoleExecutionFailureKind::ConnectionClosed,
        RoleExecutionFailureKind::EmptyOrInvalidOutput,
        RoleExecutionFailureKind::InternalInfrastructure,
    ] {
        assert_eq!(
            classify_role_execution_failure(kind),
            FallbackFailureClass::TransientNoFallback
        );
    }

    for msg in [
        "HTTP 404 Not Found",
        "upstream returned 404 for endpoint",
        "HTTP 429 Too Many Requests: rate limit exceeded",
        "rate_limit_error: please try again later",
        "HTTP 500 Internal Server Error",
        "HTTP 502 Bad Gateway",
        "HTTP 503 Service Unavailable",
        "HTTP 504 Gateway Timeout",
        "HTTP 529 Overloaded",
        "connection reset by peer (ECONNRESET)",
        "DNS lookup failed for api.example.com",
        "request timed out after waiting for response",
        "unexpected EOF on network socket",
        "conv-401 stream interrupted",
        "timed out after 403 ms",
        "entitlement lookup service glitch",
        "some unclassified provider glitch",
        "",
    ] {
        assert_eq!(
            classify_provider_error_message(msg),
            FallbackFailureClass::TransientNoFallback,
            "expected no fallback for: {msg}"
        );
    }
}
