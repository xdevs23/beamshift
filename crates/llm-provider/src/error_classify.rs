// SPDX-License-Identifier: AGPL-3.0-only

use std::time::{Duration, SystemTime};

use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin};
use http::HeaderMap;
use serde::Deserialize;

use crate::error::{
    LlmError, MediaCountLimit, MediaLimitKind, ProtocolErrorDetail, TransportError,
};
use crate::refusals::classify_pre_output_quirk;

const MAX_RETRY_AFTER_SECS: u64 = 300;
const MAX_ERROR_MESSAGE_CHARS: usize = 512;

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

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum StringOrInt {
    Text(String),
    Int(i64),
}

impl StringOrInt {
    fn into_string(self) -> String {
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
pub(crate) fn parse_error_body(body: &[u8]) -> ParsedRemoteError {
    if let Ok(envelope) = serde_json::from_slice::<ErrorEnvelope>(body) {
        if let Some(error) = envelope.error {
            let message = truncate_message(error.message.as_deref().unwrap_or(""));
            let code = error.code.map(StringOrInt::into_string);
            return ParsedRemoteError {
                code,
                error_type: error.error_type,
                message,
            };
        }
        if let Some(message) = envelope.message {
            return ParsedRemoteError {
                code: envelope.code.map(StringOrInt::into_string),
                error_type: None,
                message: truncate_message(&message),
            };
        }
    }
    let text = String::from_utf8_lossy(body);
    ParsedRemoteError {
        code: None,
        error_type: None,
        message: truncate_message(text.trim()),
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
) -> LlmError {
    let parsed = parse_error_body(body);
    classify_parsed_error(
        Some(status),
        headers
            .get(http::header::RETRY_AFTER)
            .and_then(|_| parse_retry_after(headers)),
        &parsed,
        model,
        instance_id,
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
) -> LlmError {
    let parsed = ParsedRemoteError {
        code: code.map(ToOwned::to_owned),
        error_type: error_type.map(ToOwned::to_owned),
        message: truncate_message(message),
    };
    classify_parsed_error(None, None, &parsed, model, instance_id, reasoning_origin)
}

fn classify_parsed_error(
    status: Option<u16>,
    retry_after: Option<Duration>,
    parsed: &ParsedRemoteError,
    model: &str,
    instance_id: &ProviderInstanceId,
    reasoning_origin: Option<&ReasoningOrigin>,
) -> LlmError {
    let code_lower = parsed.code.as_deref().map(str::to_ascii_lowercase);
    let type_lower = parsed.error_type.as_deref().map(str::to_ascii_lowercase);
    let msg_lower = parsed.message.to_ascii_lowercase();
    let message = if parsed.message.is_empty() {
        format!("provider error (status {})", status.unwrap_or(0))
    } else {
        parsed.message.clone()
    };

    if is_quota_error(
        status,
        code_lower.as_deref(),
        type_lower.as_deref(),
        &msg_lower,
    ) {
        return LlmError::Quota {
            status: status.unwrap_or(402),
            message,
        };
    }

    if matches!(status, Some(401 | 403))
        || code_lower.as_deref() == Some("invalid_api_key")
        || type_lower.as_deref() == Some("authentication_error")
    {
        return LlmError::Auth {
            status: status.unwrap_or(401),
            message,
        };
    }

    if status == Some(429)
        || code_lower.as_deref() == Some("rate_limit_exceeded")
        || type_lower.as_deref() == Some("rate_limit_error")
    {
        return LlmError::Throttle {
            status: status.unwrap_or(429),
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
            origin: reasoning_origin.cloned(),
            message,
        };
    }

    if is_reasoning_refusal(code_lower.as_deref(), &msg_lower) {
        if let Some(origin) = reasoning_origin
            .cloned()
            .or_else(|| build_reasoning_origin(instance_id, model))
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

    if let Some(status_code) = status {
        if status_code >= 500 {
            return LlmError::Connectivity {
                operation: "upstream_http_response",
                source: TransportError::UpstreamStatus {
                    status: status_code,
                    message,
                },
            };
        }
        return LlmError::BadRequest {
            status: status_code,
            code: parsed.code.clone(),
            message,
        };
    }

    LlmError::ProtocolError {
        operation: "sse_stream",
        detail: ProtocolErrorDetail::RemoteStreamError {
            code: parsed.code.clone(),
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

fn is_quota_error(
    status: Option<u16>,
    code: Option<&str>,
    error_type: Option<&str>,
    msg: &str,
) -> bool {
    status == Some(402)
        || matches!(
            code,
            Some("insufficient_quota" | "billing_hard_limit_reached" | "quota_exceeded")
        )
        || error_type == Some("insufficient_quota")
        || msg.contains("insufficient quota")
        || msg.contains("insufficient credits")
        || msg.contains("exceeded your current quota")
        || msg.contains("billing hard limit")
}

fn is_context_overflow(code: Option<&str>, msg: &str) -> bool {
    matches!(
        code,
        Some("context_length_exceeded" | "max_tokens_exceeded" | "string_above_max_length")
    ) || msg.contains("maximum context length")
        || msg.contains("context length exceeded")
        || msg.contains("context window")
        || msg.contains("prompt is too long")
        || msg.contains("too many tokens")
}

fn detect_too_many_images(code: Option<&str>, msg: &str) -> Option<MediaCountLimit> {
    let matches_code = matches!(code, Some("too_many_images" | "image_limit_exceeded"));
    let mentions_images = msg.contains("too many images")
        || (msg.contains("image")
            && (msg.contains("at most")
                || msg.contains("maximum of")
                || msg.contains("limit of")
                || msg.contains("exceeds the maximum")));
    if !matches_code && !mentions_images {
        return None;
    }
    let kind = if msg.contains("document") || msg.contains("pdf") {
        MediaLimitKind::ImagesAndDocuments
    } else {
        MediaLimitKind::Images
    };
    Some(MediaCountLimit {
        max_items: extract_first_u32(msg),
        kind,
    })
}

fn is_reasoning_refusal(code: Option<&str>, msg: &str) -> bool {
    matches!(
        code,
        Some("invalid_reasoning" | "invalid_encrypted_content" | "reasoning_not_supported")
    ) || (msg.contains("encrypted_content")
        && (msg.contains("invalid") || msg.contains("decrypt") || msg.contains("corrupt")))
        || (msg.contains("reasoning")
            && (msg.contains("invalid signature")
                || msg.contains("cannot be decrypted")
                || msg.contains("refused")
                || msg.contains("signature mismatch")))
}

fn extract_first_u32(text: &str) -> Option<u32> {
    let mut digits = String::new();
    for ch in text.chars() {
        if ch.is_ascii_digit() {
            digits.push(ch);
        } else if !digits.is_empty() {
            if let Ok(value) = digits.parse::<u32>()
                && value > 0
            {
                return Some(value);
            }
            digits.clear();
        }
    }
    if !digits.is_empty()
        && let Ok(value) = digits.parse::<u32>()
        && value > 0
    {
        return Some(value);
    }
    None
}

fn truncate_message(raw: &str) -> String {
    let mut out = String::new();
    for (idx, ch) in raw.chars().enumerate() {
        if idx >= MAX_ERROR_MESSAGE_CHARS {
            out.push_str("...");
            break;
        }
        out.push(ch);
    }
    out
}
