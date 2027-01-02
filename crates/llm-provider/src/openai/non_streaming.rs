// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{RequestUsage, WireFormat};
use bytes::Bytes;
use http::Method;
use serde::Deserialize;

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::error_classify::classify_http_error;
use crate::http_client::HttpRequestParams;
use crate::openai::chat_render::render_chat_completions_non_streaming_json;
use crate::openai::chat_stream_wire::{
    ChatReasoningDetailDelta, ChatStreamUsage, convert_chat_usage,
};
use crate::openai::responses_render::render_responses_non_streaming_json;
use crate::openai::responses_wire::{ResponsesOutputItem, ResponsesUsage, convert_responses_usage};
use crate::openai::{
    extract_active_reasoning_origin, validate_llm_request, validate_tool_arguments,
};
use crate::provider::ProviderWire;
use crate::types::{FinishReason, LlmRequest, ReasoningDelta};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedToolCall {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    pub output_position: Option<u32>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CompletionResponse {
    pub response_id: Option<String>,
    pub model: Option<String>,
    pub text: Option<String>,
    pub refusal: Option<String>,
    pub reasoning: Vec<ReasoningDelta>,
    pub tool_calls: Vec<CompletedToolCall>,
    pub finish_reason: Option<FinishReason>,
    pub usage: Option<RequestUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionEnvelope {
    id: Option<String>,
    model: Option<String>,
    choices: Option<Vec<ChatCompletionChoice>>,
    usage: Option<ChatStreamUsage>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionChoice {
    message: Option<ChatCompletionMessage>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionMessage {
    content: Option<String>,
    refusal: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    reasoning_details: Option<Vec<ChatReasoningDetailDelta>>,
    tool_calls: Option<Vec<ChatCompletionToolCall>>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionToolCall {
    id: Option<String>,
    function: Option<ChatCompletionFunction>,
}

#[derive(Debug, Deserialize)]
struct ChatCompletionFunction {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponsesEnvelope {
    id: Option<String>,
    model: Option<String>,
    status: Option<String>,
    output: Option<Vec<ResponsesOutputEntry>>,
    usage: Option<ResponsesUsage>,
}

#[derive(Debug, Deserialize)]
struct ResponsesOutputEntry {
    #[serde(rename = "type")]
    item_type: Option<String>,
    id: Option<String>,
    call_id: Option<String>,
    name: Option<String>,
    arguments: Option<String>,
    encrypted_content: Option<String>,
    summary: Option<Vec<ResponsesSummaryTextPart>>,
    content: Option<Vec<ResponsesMessagePart>>,
}

#[derive(Debug, Deserialize)]
struct ResponsesSummaryTextPart {
    text: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ResponsesMessagePart {
    #[serde(rename = "type")]
    part_type: Option<String>,
    text: Option<String>,
    refusal: Option<String>,
}

pub fn parse_chat_completion_response(body: &[u8]) -> Result<CompletionResponse, LlmError> {
    let envelope: ChatCompletionEnvelope =
        serde_json::from_slice(body).map_err(|err| LlmError::ProtocolError {
            operation: "parse_chat_completion_response",
            detail: ProtocolErrorDetail::InvalidJson(err),
        })?;

    let mut result = CompletionResponse {
        response_id: envelope.id.filter(|id| !id.is_empty()),
        model: envelope.model.filter(|m| !m.is_empty()),
        usage: envelope.usage.as_ref().map(convert_chat_usage),
        ..CompletionResponse::default()
    };

    if let Some(choice) = envelope.choices.and_then(|mut list| list.drain(..).next()) {
        result.finish_reason = choice
            .finish_reason
            .filter(|r| !r.is_empty())
            .map(|r| FinishReason::parse_wire(&r));
        if let Some(message) = choice.message {
            apply_chat_message(message, &mut result)?;
        }
    }

    Ok(result)
}

fn apply_chat_message(
    message: ChatCompletionMessage,
    result: &mut CompletionResponse,
) -> Result<(), LlmError> {
    result.text = message.content.filter(|s| !s.is_empty());
    result.refusal = message.refusal.filter(|s| !s.is_empty());

    let mut saw_details = false;
    if let Some(details) = message.reasoning_details {
        for detail in details {
            let has_content = detail.text.as_deref().is_some_and(|s| !s.is_empty())
                || detail.summary.as_deref().is_some_and(|s| !s.is_empty())
                || detail.data.as_deref().is_some_and(|s| !s.is_empty())
                || detail.signature.as_deref().is_some_and(|s| !s.is_empty());
            if has_content {
                saw_details = true;
                result.reasoning.push(ReasoningDelta {
                    id: detail.id,
                    text: detail.text,
                    summary: detail.summary,
                    encrypted: detail.data,
                    signature: detail.signature,
                    scheme: detail.format,
                    output_position: detail.index,
                });
            }
        }
    }

    if !saw_details
        && let Some(text) = message.reasoning_content.or(message.reasoning)
        && !text.is_empty()
    {
        result.reasoning.push(ReasoningDelta {
            text: Some(text),
            ..ReasoningDelta::default()
        });
    }

    if let Some(tool_calls) = message.tool_calls {
        for (idx, call) in tool_calls.into_iter().enumerate() {
            let pos = u32::try_from(idx).ok();
            let call_id = call
                .id
                .filter(|id| !id.is_empty())
                .unwrap_or_else(|| format!("call_{idx}"));
            let name = call
                .function
                .as_ref()
                .and_then(|f| f.name.clone())
                .unwrap_or_default();
            let raw_args = call.function.and_then(|f| f.arguments).unwrap_or_default();
            let arguments = validate_tool_arguments(&call_id, &name, &raw_args)?;
            result.tool_calls.push(CompletedToolCall {
                call_id,
                name,
                arguments,
                output_position: pos,
            });
        }
    }

    Ok(())
}

pub fn parse_responses_response(body: &[u8]) -> Result<CompletionResponse, LlmError> {
    let envelope: ResponsesEnvelope =
        serde_json::from_slice(body).map_err(|err| LlmError::ProtocolError {
            operation: "parse_responses_response",
            detail: ProtocolErrorDetail::InvalidJson(err),
        })?;

    let mut result = CompletionResponse {
        response_id: envelope.id.filter(|id| !id.is_empty()),
        model: envelope.model.filter(|m| !m.is_empty()),
        usage: envelope.usage.as_ref().map(convert_responses_usage),
        ..CompletionResponse::default()
    };

    let mut text_parts = Vec::new();
    let mut refusal_parts = Vec::new();
    if let Some(output_items) = envelope.output {
        for (idx, item) in output_items.into_iter().enumerate() {
            let pos = u32::try_from(idx).ok();
            apply_responses_output_item(
                item,
                pos,
                &mut text_parts,
                &mut refusal_parts,
                &mut result,
            )?;
        }
    }

    if !text_parts.is_empty() {
        result.text = Some(text_parts.join(""));
    }
    if !refusal_parts.is_empty() {
        result.refusal = Some(refusal_parts.join(""));
    }

    result.finish_reason = Some(if !result.tool_calls.is_empty() {
        FinishReason::ToolCalls
    } else if let Some(status) = envelope.status.as_deref() {
        FinishReason::parse_wire(status)
    } else {
        FinishReason::Stop
    });

    Ok(result)
}

fn apply_responses_output_item(
    item: ResponsesOutputEntry,
    pos: Option<u32>,
    text_parts: &mut Vec<String>,
    refusal_parts: &mut Vec<String>,
    result: &mut CompletionResponse,
) -> Result<(), LlmError> {
    match item.item_type.as_deref() {
        Some("message") => {
            if let Some(parts) = item.content {
                for part in parts {
                    match part.part_type.as_deref() {
                        Some("output_text" | "text") => {
                            if let Some(text) = part.text
                                && !text.is_empty()
                            {
                                text_parts.push(text);
                            }
                        }
                        Some("refusal") => {
                            if let Some(refusal) = part.refusal.or(part.text)
                                && !refusal.is_empty()
                            {
                                refusal_parts.push(refusal);
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        Some("reasoning") => {
            let summary = item.summary.and_then(|parts| {
                let collected: Vec<String> = parts.into_iter().filter_map(|p| p.text).collect();
                if collected.is_empty() {
                    None
                } else {
                    Some(collected.join("\n"))
                }
            });
            if item.encrypted_content.is_some() || summary.is_some() {
                result.reasoning.push(ReasoningDelta {
                    id: item.id,
                    summary,
                    encrypted: item.encrypted_content,
                    output_position: pos,
                    ..ReasoningDelta::default()
                });
            }
        }
        Some("function_call") => {
            let wire_item = ResponsesOutputItem {
                item_type: item.item_type,
                id: item.id,
                call_id: item.call_id,
                name: item.name,
                arguments: item.arguments,
                encrypted_content: None,
                summary: None,
            };
            let call_id = wire_item
                .call_id
                .or(wire_item.id)
                .unwrap_or_else(|| format!("call_{}", pos.unwrap_or(0)));
            let name = wire_item.name.unwrap_or_default();
            let raw_args = wire_item.arguments.unwrap_or_default();
            let arguments = validate_tool_arguments(&call_id, &name, &raw_args)?;
            result.tool_calls.push(CompletedToolCall {
                call_id,
                name,
                arguments,
                output_position: pos,
            });
        }
        _ => {}
    }
    Ok(())
}

pub(crate) async fn execute_non_streaming_completion(
    wire: &ProviderWire,
    request: LlmRequest,
) -> Result<CompletionResponse, LlmError> {
    validate_llm_request(&request)?;
    let category = request.request_kind.health_category();
    let reasoning_origin = extract_active_reasoning_origin(&request.history);
    let in_flight_guard = wire.health().acquire_in_flight();

    let applied = wire
        .learned_refusals()
        .snapshot(&wire.config().instance_id, &request.model);
    let (endpoint, payload) = match request.wire_format {
        WireFormat::ChatCompletions => (
            "/chat/completions",
            render_chat_completions_non_streaming_json(&request, &applied)?,
        ),
        WireFormat::Responses => (
            "/responses",
            render_responses_non_streaming_json(&request, &applied)?,
        ),
        WireFormat::Decisions => {
            return Err(LlmError::UnsupportedWireFormat {
                wire_format: request.wire_format,
                request_kind: request.request_kind,
            });
        }
    };

    let mut response = match wire
        .http()
        .send(HttpRequestParams {
            method: Method::POST,
            base_url: &wire.config().base_url,
            endpoint_path: endpoint,
            api_key: wire.config().api_key.as_ref(),
            custom_headers: &wire.config().custom_headers,
            accept: "application/json",
            body: Some(Bytes::from(payload)),
            cancellation: request.cancellation.clone(),
        })
        .await
    {
        Ok(resp) => resp,
        Err(err) => {
            wire.health()
                .record_error(&wire.config().instance_id, category, &err);
            drop(in_flight_guard);
            return Err(err);
        }
    };

    if !response.status.is_success() {
        let error_body = response
            .stream
            .read_prefix_bounded(wire.http().config().max_error_body_bytes)
            .await?;
        let err = classify_http_error(
            response.status.as_u16(),
            &response.headers,
            &error_body,
            &request.model,
            &wire.config().instance_id,
            reasoning_origin.as_ref(),
            wire.config().api_key.as_ref(),
        );
        wire.health()
            .record_error(&wire.config().instance_id, category, &err);
        drop(in_flight_guard);
        return Err(err);
    }

    let body = match response
        .stream
        .read_bounded(wire.http().config().max_response_bytes)
        .await
    {
        Ok(bytes) => bytes,
        Err(err) => {
            wire.health()
                .record_error(&wire.config().instance_id, category, &err);
            drop(in_flight_guard);
            return Err(err);
        }
    };

    let parsed = match request.wire_format {
        WireFormat::ChatCompletions => parse_chat_completion_response(&body)?,
        WireFormat::Responses => parse_responses_response(&body)?,
        WireFormat::Decisions => {
            return Err(LlmError::UnsupportedWireFormat {
                wire_format: request.wire_format,
                request_kind: request.request_kind,
            });
        }
    };
    wire.health()
        .record_success(&wire.config().instance_id, category);
    drop(in_flight_guard);
    Ok(parsed)
}
