// SPDX-License-Identifier: AGPL-3.0-only

pub mod chat_render;
pub mod chat_stream;
mod chat_stream_wire;
mod chat_wire;
pub mod models;
pub mod responses_render;
pub mod responses_stream;
mod responses_wire;

use base64::Engine as _;
use beamshift_contracts::llm::{Currency, MoneyAmount, ReasoningOrigin, ReportedCost};
use beamshift_core::ledger::ReasoningEffort;
use beamshift_ledger::projection::{ContentPart, FoldedHistory, InlineMedia, MediaReference};

use crate::error::{LlmError, RequestValidationError};
use crate::types::LlmRequest;

pub(crate) const MAX_MODEL_NAME_BYTES: usize = 256;
pub(crate) const MAX_TOOL_CALLS_PER_STREAM: usize = 256;
pub(crate) const MAX_TOOL_CALL_TOTAL_BYTES: usize = 4 * 1024 * 1024;

#[must_use]
pub(crate) const fn reasoning_effort_wire_str(effort: ReasoningEffort) -> &'static str {
    match effort {
        ReasoningEffort::None => "none",
        ReasoningEffort::Minimal => "minimal",
        ReasoningEffort::Low => "low",
        ReasoningEffort::Medium => "medium",
        ReasoningEffort::High => "high",
        ReasoningEffort::XHigh => "xhigh",
        ReasoningEffort::Maximum => "max",
    }
}

pub(crate) fn validate_llm_request(request: &LlmRequest) -> Result<(), LlmError> {
    if request.model.trim().is_empty() {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::EmptyModel,
        });
    }
    if request.model.len() > MAX_MODEL_NAME_BYTES {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::ModelTooLong {
                len: request.model.len(),
                max: MAX_MODEL_NAME_BYTES,
            },
        });
    }
    if request.model.chars().any(char::is_control) {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidModelCharacter,
        });
    }
    if !request
        .wire_format
        .supports_request_kind(request.request_kind)
    {
        return Err(LlmError::UnsupportedWireFormat {
            wire_format: request.wire_format,
            request_kind: request.request_kind,
        });
    }
    if request.history.system_prefix.is_empty() && request.history.messages.is_empty() {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::EmptyHistory,
        });
    }
    if let Some(temperature) = request.temperature
        && !temperature.is_finite()
    {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::NonFiniteTemperature,
        });
    }
    for tool in &request.tools {
        if tool.name.trim().is_empty() {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidToolName,
            });
        }
    }
    if let Some(spec) = &request.response_format
        && spec.name.trim().is_empty()
    {
        return Err(LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidStructuredOutputName,
        });
    }
    Ok(())
}

#[must_use]
pub(crate) fn extract_active_reasoning_origin(history: &FoldedHistory) -> Option<ReasoningOrigin> {
    for message in history.messages.iter().rev() {
        for part in message.parts.iter().rev() {
            if let ContentPart::ReasoningPart(reasoning) = part {
                return Some(reasoning.origin().clone());
            }
        }
    }
    None
}

pub(crate) fn validate_tool_arguments(
    call_id: &str,
    tool_name: &str,
    raw_arguments: &str,
) -> Result<String, LlmError> {
    let trimmed = raw_arguments.trim();
    if trimmed.is_empty() {
        return Err(LlmError::MalformedToolArguments {
            call_id: call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            raw_arguments: raw_arguments.to_owned(),
            reason: String::from("tool call arguments are empty"),
        });
    }
    let parsed: serde_json::Value =
        serde_json::from_str(trimmed).map_err(|err| LlmError::MalformedToolArguments {
            call_id: call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            raw_arguments: raw_arguments.to_owned(),
            reason: err.to_string(),
        })?;
    if !parsed.is_object() {
        return Err(LlmError::MalformedToolArguments {
            call_id: call_id.to_owned(),
            tool_name: tool_name.to_owned(),
            raw_arguments: raw_arguments.to_owned(),
            reason: String::from("tool call arguments must decode to a JSON object"),
        });
    }
    Ok(trimmed.to_owned())
}

#[must_use]
pub(crate) fn parse_reported_usd_cost(cost: Option<f64>) -> Option<ReportedCost> {
    let cost_usd = cost?;
    if !cost_usd.is_finite() || cost_usd < 0.0 {
        return None;
    }
    let formatted = format!("{cost_usd:.12}");
    MoneyAmount::from_decimal_str(&formatted)
        .ok()
        .map(|amount| ReportedCost {
            currency: Currency::Usd,
            amount,
        })
}

#[must_use]
pub(crate) fn encode_data_url(media: &InlineMedia) -> String {
    let encoded = base64::engine::general_purpose::STANDARD.encode(&media.data);
    format!("data:{};base64,{encoded}", media.media_type)
}

#[must_use]
pub(crate) fn audio_format_from_media_type(media_type: &str) -> String {
    let lower = media_type.to_ascii_lowercase();
    if lower.contains("wav") {
        String::from("wav")
    } else if lower.contains("mpeg") || lower.contains("mp3") {
        String::from("mp3")
    } else if lower.contains("ogg") {
        String::from("ogg")
    } else if lower.contains("flac") {
        String::from("flac")
    } else {
        lower
            .split('/')
            .nth(1)
            .unwrap_or("wav")
            .split(';')
            .next()
            .unwrap_or("wav")
            .to_owned()
    }
}

#[must_use]
pub(crate) fn format_media_reference_fallback(reference: &MediaReference) -> String {
    format!(
        "[media reference: {} ({}, {} bytes)]",
        reference.display_name, reference.media_type, reference.size_bytes
    )
}
