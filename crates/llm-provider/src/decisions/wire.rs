// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::llm::NormalizedBaseUrl;
use serde::Serialize;

use crate::decisions::types::{DecisionQuestion, DecisionRequest, DecisionWireFormat};
use crate::error::{LlmError, ProtocolErrorDetail, RequestValidationError};
use crate::openrouter::routing::ProviderRoutingPreferences;
use crate::target_url::contains_encoded_path_delimiter_or_dot;

const OPENROUTER_DECISIONS_PATH: &str = "/api/alpha/decisions";

pub(crate) fn validate_endpoint_path(path: &str) -> Result<String, LlmError> {
    if path.is_empty() || !path.starts_with('/') {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidEndpointPath {
                reason: "endpoint path must start with '/'",
            },
        });
    }
    if path.starts_with("//") {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidEndpointPath {
                reason: "endpoint path must not start with '//'",
            },
        });
    }
    if path.contains('?') || path.contains('#') {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidEndpointPath {
                reason: "endpoint path must not contain query or fragment",
            },
        });
    }
    if path.chars().any(|ch| ch.is_control() || ch.is_whitespace()) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidEndpointPath {
                reason: "endpoint path contains invalid characters",
            },
        });
    }
    if contains_encoded_path_delimiter_or_dot(path) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidEndpointPath {
                reason: "endpoint path must not contain percent-encoded traversal characters",
            },
        });
    }
    for segment in path.trim_start_matches('/').split('/') {
        if segment.is_empty() || segment == "." || segment == ".." {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidEndpointPath {
                    reason: "endpoint path must not contain empty or traversal segments",
                },
            });
        }
    }
    Ok(path.to_owned())
}

fn origin_prefix(raw_base: &str) -> Option<&str> {
    let scheme_end = raw_base.find("://")?;
    let after_scheme = &raw_base[scheme_end + 3..];
    let authority_end = after_scheme.find('/').unwrap_or(after_scheme.len());
    Some(&raw_base[..scheme_end + 3 + authority_end])
}

fn base_path_portion(raw_base: &str) -> &str {
    let Some(origin) = origin_prefix(raw_base) else {
        return "";
    };
    &raw_base[origin.len()..]
}

pub fn resolve_decision_target(
    base_url: &NormalizedBaseUrl,
    wire_format: DecisionWireFormat,
    explicit_endpoint_path: Option<&str>,
) -> Result<(NormalizedBaseUrl, String), LlmError> {
    let raw_base = base_url.as_str().trim_end_matches('/');
    let endpoint_path = match explicit_endpoint_path {
        Some(path) => validate_endpoint_path(path)?,
        None => match wire_format {
            DecisionWireFormat::OpenRouterAlpha => OPENROUTER_DECISIONS_PATH.to_owned(),
            DecisionWireFormat::OpenDecision => {
                if raw_base.ends_with("/v1") {
                    String::from("/decisions")
                } else {
                    String::from("/v1/decisions")
                }
            }
        },
    };

    let endpoint_has_version_root =
        endpoint_path.starts_with("/api/") || endpoint_path.starts_with("/v1/");

    let adjusted_base = if (endpoint_has_version_root
        || wire_format == DecisionWireFormat::OpenRouterAlpha)
        && let Some(prefix) = raw_base.strip_suffix("/api/v1")
    {
        prefix
    } else if (endpoint_has_version_root || wire_format == DecisionWireFormat::OpenRouterAlpha)
        && let Some(prefix) = raw_base.strip_suffix("/v1")
    {
        prefix
    } else if endpoint_path.starts_with("/api/")
        && let Some(prefix) = raw_base.strip_suffix("/api")
    {
        prefix
    } else if endpoint_has_version_root
        && (base_path_portion(raw_base).starts_with("/api/")
            || base_path_portion(raw_base).starts_with("/v1/"))
        && let Some(origin) = origin_prefix(raw_base)
    {
        origin
    } else {
        raw_base
    };

    let target_base =
        NormalizedBaseUrl::parse(adjusted_base).map_err(|_| LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidBaseUrl {
                reason: String::from("failed to resolve decision endpoint base URL"),
            },
        })?;
    Ok((target_base, endpoint_path))
}

#[derive(Debug, Serialize)]
struct OpenRouterDecisionPayload<'a> {
    model: &'a str,
    state: &'a str,
    questions: Vec<OpenRouterQuestionWire<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<&'a ProviderRoutingPreferences>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'a str>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum OpenRouterQuestionWire<'a> {
    Noul {
        id: &'a str,
        prompt: &'a str,
    },
    Choice {
        id: &'a str,
        prompt: &'a str,
        options: &'a [String],
    },
    Score {
        id: &'a str,
        prompt: &'a str,
        rubric: &'a [String],
    },
}

#[derive(Debug, Serialize)]
struct OpenDecisionPayload<'a> {
    model: &'a str,
    context: &'a str,
    decisions: Vec<OpenDecisionQuestionWire<'a>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    user: Option<&'a str>,
}

#[derive(Debug, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
enum OpenDecisionQuestionWire<'a> {
    Boolean {
        id: &'a str,
        question: &'a str,
    },
    Choice {
        id: &'a str,
        question: &'a str,
        choices: &'a [String],
    },
    Score {
        id: &'a str,
        question: &'a str,
        scale: &'a [String],
    },
}

pub(crate) fn validate_decision_provider_routing(
    wire_format: DecisionWireFormat,
    provider_routing: Option<&ProviderRoutingPreferences>,
) -> Result<(), LlmError> {
    let Some(routing) = provider_routing else {
        return Ok(());
    };
    routing.validate()?;
    if wire_format == DecisionWireFormat::OpenDecision && routing.enforces_strict_privacy() {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::UnsupportedStrictPrivacyRouting { wire_format },
        });
    }
    Ok(())
}

pub fn encode_decision_request(
    wire_format: DecisionWireFormat,
    request: &DecisionRequest,
) -> Result<String, LlmError> {
    encode_decision_request_with_routing(wire_format, request, None)
}

pub fn encode_decision_request_with_routing(
    wire_format: DecisionWireFormat,
    request: &DecisionRequest,
    provider_routing: Option<&ProviderRoutingPreferences>,
) -> Result<String, LlmError> {
    request.validate()?;
    validate_decision_provider_routing(wire_format, provider_routing)?;
    let user = request
        .request_context
        .as_ref()
        .map(crate::request_context::RequestContext::identity_tag);

    match wire_format {
        DecisionWireFormat::OpenRouterAlpha => {
            let questions = request
                .questions
                .iter()
                .map(|question| match question {
                    DecisionQuestion::Noul { id, prompt } => {
                        OpenRouterQuestionWire::Noul { id, prompt }
                    }
                    DecisionQuestion::Choice {
                        id,
                        prompt,
                        options,
                    } => OpenRouterQuestionWire::Choice {
                        id,
                        prompt,
                        options,
                    },
                    DecisionQuestion::Score { id, prompt, rubric } => {
                        OpenRouterQuestionWire::Score { id, prompt, rubric }
                    }
                })
                .collect();
            let provider = provider_routing.filter(|prefs| !prefs.is_empty());
            let payload = OpenRouterDecisionPayload {
                model: &request.model,
                state: &request.state,
                questions,
                provider,
                user,
            };
            serde_json::to_string(&payload).map_err(|err| LlmError::ProtocolError {
                operation: "serialize_openrouter_decision_request",
                detail: ProtocolErrorDetail::InvalidJson(err),
            })
        }
        DecisionWireFormat::OpenDecision => {
            let decisions = request
                .questions
                .iter()
                .map(|question| match question {
                    DecisionQuestion::Noul { id, prompt } => OpenDecisionQuestionWire::Boolean {
                        id,
                        question: prompt,
                    },
                    DecisionQuestion::Choice {
                        id,
                        prompt,
                        options,
                    } => OpenDecisionQuestionWire::Choice {
                        id,
                        question: prompt,
                        choices: options,
                    },
                    DecisionQuestion::Score { id, prompt, rubric } => {
                        OpenDecisionQuestionWire::Score {
                            id,
                            question: prompt,
                            scale: rubric,
                        }
                    }
                })
                .collect();
            let payload = OpenDecisionPayload {
                model: &request.model,
                context: &request.state,
                decisions,
                user,
            };
            serde_json::to_string(&payload).map_err(|err| LlmError::ProtocolError {
                operation: "serialize_open_decision_request",
                detail: ProtocolErrorDetail::InvalidJson(err),
            })
        }
    }
}
