// SPDX-License-Identifier: AGPL-3.0-only

use std::time::{Duration, SystemTime};

use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin};
use beamshift_core::llm::SecretString;
use http::HeaderMap;
use serde::Deserialize;

use crate::error::{LlmError, ProtocolErrorDetail, TransportError};
use crate::error_patterns::{
    detect_too_many_images, is_context_overflow, is_quota_error, is_reasoning_refusal,
    is_server_outage_code,
};
use crate::refusals::classify_pre_output_quirk;
use crate::sanitize::{MAX_ERROR_CODE_CHARS, MAX_ERROR_MESSAGE_CHARS, sanitize_and_bound};

const MAX_RETRY_AFTER_SECS: u64 = 300;

#[derive(Debug, Deserialize)]
struct ErrorEnvelope {
    error: Option<ErrorObject>,
    message: Option<String>,
    code: Option<StringOrInt>,
}

#[derive(Debug, Deserialize)]
struct ErrorObject {
    message: Option<String>,
    code: Option<StringOrInt>,
    #[serde(rename = "type")]
    error_type: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged)]
pub(crate) enum StringOrInt {
    Text(String),
    Int(i64),
}

impl StringOrInt {
    #[must_use]
    pub(crate) fn into_string(self) -> String {
        match self {
            Self::Text(text) => text,
            Self::Int(num) => num.to_string(),
        }
    }
}

#[derive(Debug, Clone)]
pub(crate) struct ParsedRemoteError {
    pub code: Option<String>,
    pub error_type: Option<String>,
    pub message: String,
}

#[must_use]
pub(crate) fn parse_error_body(body: &[u8], api_key: Option<&SecretString>) -> ParsedRemoteError {
    let secret = api_key.map(SecretString::expose_secret);
    if let Ok(envelope) = serde_json::from_slice::<ErrorEnvelope>(body) {
        if let Some(error) = envelope.error {
            let message = sanitize_and_bound(
                error.message.as_deref().unwrap_or(""),
                secret,
                MAX_ERROR_MESSAGE_CHARS,
            );
            let code = error
                .code
                .map(|raw| sanitize_and_bound(&raw.into_string(), secret, MAX_ERROR_CODE_CHARS));
            let error_type = error
                .error_type
                .map(|raw| sanitize_and_bound(&raw, secret, MAX_ERROR_CODE_CHARS));
            return ParsedRemoteError {
                code,
                error_type,
                message,
            };
        }
        if let Some(message) = envelope.message {
            return ParsedRemoteError {
                code: envelope.code.map(|raw| {
                    sanitize_and_bound(&raw.into_string(), secret, MAX_ERROR_CODE_CHARS)
                }),
                error_type: None,
                message: sanitize_and_bound(&message, secret, MAX_ERROR_MESSAGE_CHARS),
            };
        }
    }
    let text = String::from_utf8_lossy(body);
    ParsedRemoteError {
        code: None,
        error_type: None,
        message: sanitize_and_bound(text.trim(), secret, MAX_ERROR_MESSAGE_CHARS),
    }
}

#[must_use]
pub fn parse_retry_after(headers: &HeaderMap) -> Option<Duration> {
    let raw = headers
        .get(http::header::RETRY_AFTER)?
        .to_str()
        .ok()?
        .trim();
    if raw.is_empty() {
        return None;
    }
    if let Ok(seconds) = raw.parse::<u64>() {
        return Some(Duration::from_secs(seconds.min(MAX_RETRY_AFTER_SECS)));
    }
    let target = httpdate::parse_http_date(raw).ok()?;
    let now = SystemTime::now();
    let delta = target.duration_since(now).unwrap_or(Duration::ZERO);
    Some(delta.min(Duration::from_secs(MAX_RETRY_AFTER_SECS)))
}

#[must_use]
pub(crate) fn classify_http_error(
    status: u16,
    headers: &HeaderMap,
    body: &[u8],
    model: &str,
    instance_id: &ProviderInstanceId,
    reasoning_origin: Option<&ReasoningOrigin>,
    api_key: Option<&SecretString>,
) -> LlmError {
    let parsed = parse_error_body(body, api_key);
    classify_parsed_error(
        Some(status),
        headers
            .get(http::header::RETRY_AFTER)
            .and_then(|_| parse_retry_after(headers)),
        &parsed,
        model,
        Some(instance_id),
        reasoning_origin,
    )
}

#[must_use]
pub(crate) fn classify_stream_error(
    code: Option<&str>,
    error_type: Option<&str>,
    message: &str,
    model: &str,
    instance_id: &ProviderInstanceId,
    reasoning_origin: Option<&ReasoningOrigin>,
    api_key: Option<&SecretString>,
) -> LlmError {
    classify_inline_error(
        code,
        error_type,
        message,
        model,
        Some(instance_id),
        reasoning_origin,
        api_key,
    )
}

#[must_use]
pub(crate) fn classify_inline_error(
    code: Option<&str>,
    error_type: Option<&str>,
    message: &str,
    model: &str,
    instance_id: Option<&ProviderInstanceId>,
    reasoning_origin: Option<&ReasoningOrigin>,
    api_key: Option<&SecretString>,
) -> LlmError {
    let secret = api_key.map(SecretString::expose_secret);
    let parsed = ParsedRemoteError {
        code: code.map(|raw| sanitize_and_bound(raw, secret, MAX_ERROR_CODE_CHARS)),
        error_type: error_type.map(|raw| sanitize_and_bound(raw, secret, MAX_ERROR_CODE_CHARS)),
        message: sanitize_and_bound(message, secret, MAX_ERROR_MESSAGE_CHARS),
    };
    classify_parsed_error(None, None, &parsed, model, instance_id, reasoning_origin)
}

fn effective_inline_status(status: Option<u16>, code: Option<&str>) -> Option<u16> {
    status.or_else(|| {
        code.and_then(|raw| raw.trim().parse::<u16>().ok())
            .filter(|val| matches!(val, 401 | 402 | 403 | 429 | 500..=599))
    })
}

fn classify_parsed_error(
    status: Option<u16>,
    retry_after: Option<Duration>,
    parsed: &ParsedRemoteError,
    model: &str,
    instance_id: Option<&ProviderInstanceId>,
    reasoning_origin: Option<&ReasoningOrigin>,
) -> LlmError {
    let effective_status = effective_inline_status(status, parsed.code.as_deref());
    let code_lower = parsed.code.as_deref().map(str::to_ascii_lowercase);
    let type_lower = parsed.error_type.as_deref().map(str::to_ascii_lowercase);
    let msg_lower = parsed.message.to_ascii_lowercase();
    let message = if parsed.message.is_empty() {
        format!("provider error (status {})", effective_status.unwrap_or(0))
    } else {
        parsed.message.clone()
    };

    if is_quota_error(
        effective_status,
        code_lower.as_deref(),
        type_lower.as_deref(),
        &msg_lower,
    ) {
        return LlmError::Quota {
            status: effective_status.unwrap_or(402),
            message,
        };
    }

    if matches!(effective_status, Some(401 | 403))
        || code_lower.as_deref() == Some("invalid_api_key")
        || type_lower.as_deref() == Some("authentication_error")
    {
        return LlmError::Auth {
            status: effective_status.unwrap_or(401),
            message,
        };
    }

    if effective_status == Some(429)
        || code_lower.as_deref() == Some("rate_limit_exceeded")
        || type_lower.as_deref() == Some("rate_limit_error")
    {
        return LlmError::Throttle {
            status: effective_status.unwrap_or(429),
            retry_after,
            message,
        };
    }

    if let Some(flag) = classify_pre_output_quirk(status, parsed.code.as_deref(), &message) {
        return LlmError::WireQuirk { flag, message };
    }

    if is_context_overflow(code_lower.as_deref(), &msg_lower) {
        return LlmError::ContextOverflow { status, message };
    }

    if let Some(limit) = detect_too_many_images(code_lower.as_deref(), &msg_lower) {
        return LlmError::TooManyImages {
            limit,
            origin: instance_id.and_then(|id| ReasoningOrigin::try_new(id.as_str(), model).ok()),
            message,
        };
    }

    if is_reasoning_refusal(code_lower.as_deref(), &msg_lower) {
        if let Some(origin) = reasoning_origin
            .cloned()
            .or_else(|| instance_id.and_then(|id| build_reasoning_origin(id, model)))
        {
            return LlmError::ReasoningRefused { origin, message };
        }
        return LlmError::BadRequest {
            status: status.unwrap_or(400),
            code: parsed.code.clone(),
            message,
        };
    }

    if status == Some(404)
        || code_lower.as_deref() == Some("model_not_found")
        || (msg_lower.contains("model") && msg_lower.contains("does not exist"))
    {
        return LlmError::ModelNotFound {
            status: status.unwrap_or(404),
            model: model.to_owned(),
            message,
        };
    }

    classify_fallback_error(
        status,
        effective_status,
        parsed.code.as_deref(),
        code_lower.as_deref(),
        type_lower.as_deref(),
        message,
    )
}

fn classify_fallback_error(
    status: Option<u16>,
    effective_status: Option<u16>,
    raw_code: Option<&str>,
    code_lower: Option<&str>,
    type_lower: Option<&str>,
    message: String,
) -> LlmError {
    if is_server_outage_code(code_lower, type_lower) {
        let default_code = if code_lower == Some("service_unavailable")
            || type_lower == Some("service_unavailable")
        {
            503
        } else {
            500
        };
        return LlmError::Connectivity {
            operation: if status.is_some() {
                "upstream_http_response"
            } else {
                "upstream_stream_error"
            },
            source: TransportError::UpstreamStatus {
                status: effective_status.unwrap_or(default_code),
                message,
            },
        };
    }

    if let Some(status_code) = effective_status {
        if status_code >= 500 {
            return LlmError::Connectivity {
                operation: if status.is_some() {
                    "upstream_http_response"
                } else {
                    "upstream_stream_error"
                },
                source: TransportError::UpstreamStatus {
                    status: status_code,
                    message,
                },
            };
        }
        return LlmError::BadRequest {
            status: status_code,
            code: raw_code.map(ToOwned::to_owned),
            message,
        };
    }

    LlmError::ProtocolError {
        operation: "sse_stream",
        detail: ProtocolErrorDetail::RemoteStreamError {
            code: raw_code.map(ToOwned::to_owned),
            message,
        },
    }
}

fn build_reasoning_origin(
    instance_id: &ProviderInstanceId,
    model: &str,
) -> Option<ReasoningOrigin> {
    let model_name = if model.trim().is_empty() {
        "unknown"
    } else {
        model
    };
    ReasoningOrigin::try_new(instance_id.as_str(), model_name).ok()
}
