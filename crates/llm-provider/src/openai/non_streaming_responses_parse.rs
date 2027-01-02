// SPDX-License-Identifier: AGPL-3.0-only

use serde::Deserialize;

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::error_classify::{StringOrInt, classify_inline_error};
use crate::openai::non_streaming_parse::{
    CompletedToolCall, CompletionResponse, ResponseParseContext, ToolCallErrorRecord,
    ToolCallLimits,
};
use crate::openai::responses_wire::{
    IncompleteDetails, ResponsesErrorObject, ResponsesUsage, convert_responses_usage,
};
use crate::openai::validate_tool_arguments;
use crate::types::{FinishReason, ReasoningDelta};

#[derive(Debug, Deserialize)]
struct ResponsesEnvelope {
    id: Option<String>,
    model: Option<String>,
    status: Option<String>,
    output: Option<Vec<ResponsesOutputEntry>>,
    usage: Option<ResponsesUsage>,
    incomplete_details: Option<IncompleteDetails>,
    error: Option<ResponsesErrorObject>,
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

pub fn parse_responses_response(body: &[u8]) -> Result<CompletionResponse, LlmError> {
    parse_responses_response_with_context(body, None)
}

pub(crate) fn parse_responses_response_with_context(
    body: &[u8],
    ctx: Option<&ResponseParseContext<'_>>,
) -> Result<CompletionResponse, LlmError> {
    let envelope: ResponsesEnvelope =
        serde_json::from_slice(body).map_err(|err| LlmError::ProtocolError {
            operation: "parse_responses_response",
            detail: ProtocolErrorDetail::InvalidJson(err),
        })?;

    if envelope.error.is_some() || envelope.status.as_deref() == Some("failed") {
        let code = envelope
            .error
            .as_ref()
            .and_then(|e| e.code.clone())
            .map(StringOrInt::into_string);
        let error_type = envelope
            .error
            .as_ref()
            .and_then(|e| e.error_type.as_deref());
        let message = envelope
            .error
            .as_ref()
            .and_then(|e| e.message.as_deref())
            .unwrap_or("response failed");
        let model = ctx
            .map(|c| c.model)
            .or(envelope.model.as_deref())
            .unwrap_or("");
        return Err(classify_inline_error(
            code.as_deref(),
            error_type,
            message,
            model,
            ctx.map(|c| c.instance_id),
            ctx.and_then(|c| c.reasoning_origin),
            ctx.and_then(|c| c.api_key),
        ));
    }

    let Some(output_items) = envelope.output else {
        return Err(LlmError::ProtocolError {
            operation: "parse_responses_response",
            detail: ProtocolErrorDetail::MissingField { field: "output" },
        });
    };

    let incomplete_reason = if envelope.status.as_deref() == Some("incomplete") {
        Some(
            match envelope
                .incomplete_details
                .as_ref()
                .and_then(|details| details.reason.as_deref())
            {
                Some("max_output_tokens") => FinishReason::Length,
                Some("content_filter") => FinishReason::ContentFilter,
                Some(other) => FinishReason::parse_wire(other),
                None => FinishReason::Incomplete,
            },
        )
    } else {
        None
    };

    let mut result = CompletionResponse {
        response_id: envelope.id.filter(|id| !id.is_empty()),
        model: envelope.model.filter(|m| !m.is_empty()),
        usage: envelope.usage.as_ref().map(convert_responses_usage),
        ..CompletionResponse::default()
    };

    let mut text_parts = Vec::new();
    let mut refusal_parts = Vec::new();
    let mut limits = ToolCallLimits::new("parse_responses_response");
    for (idx, item) in output_items.into_iter().enumerate() {
        let pos = u32::try_from(idx).ok();
        apply_responses_output_item(
            item,
            pos,
            incomplete_reason.is_some(),
            &mut limits,
            &mut text_parts,
            &mut refusal_parts,
            &mut result,
        )?;
    }

    if !text_parts.is_empty() {
        result.text = Some(text_parts.join(""));
    }
    if !refusal_parts.is_empty() {
        result.refusal = Some(refusal_parts.join(""));
    }

    result.finish_reason = Some(if let Some(reason) = incomplete_reason {
        reason
    } else if !result.tool_calls.is_empty() {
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
    allow_truncated_tool_args: bool,
    limits: &mut ToolCallLimits,
    text_parts: &mut Vec<String>,
    refusal_parts: &mut Vec<String>,
    result: &mut CompletionResponse,
) -> Result<(), LlmError> {
    match item.item_type.as_deref() {
        Some("message") => apply_responses_message(item.content, text_parts, refusal_parts),
        Some("reasoning") => apply_responses_reasoning(item, pos, result),
        Some("function_call") => {
            apply_responses_function_call(item, pos, allow_truncated_tool_args, limits, result)?;
        }
        _ => {}
    }
    Ok(())
}

fn apply_responses_message(
    content: Option<Vec<ResponsesMessagePart>>,
    text_parts: &mut Vec<String>,
    refusal_parts: &mut Vec<String>,
) {
    let Some(parts) = content else {
        return;
    };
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

fn apply_responses_reasoning(
    item: ResponsesOutputEntry,
    pos: Option<u32>,
    result: &mut CompletionResponse,
) {
    let summary = item.summary.and_then(|parts| {
        let collected: Vec<String> = parts
            .into_iter()
            .filter_map(|p| p.text.filter(|t| !t.is_empty()))
            .collect();
        if collected.is_empty() {
            None
        } else {
            Some(collected.join("\n"))
        }
    });
    let reasoning_text = if summary.is_none() {
        item.content.and_then(|parts| {
            let collected: Vec<String> = parts
                .into_iter()
                .filter(|p| {
                    matches!(
                        p.part_type.as_deref(),
                        None | Some("reasoning_text" | "text" | "output_text")
                    )
                })
                .filter_map(|p| p.text.filter(|t| !t.is_empty()))
                .collect();
            if collected.is_empty() {
                None
            } else {
                Some(collected.join("\n"))
            }
        })
    } else {
        None
    };
    if item.encrypted_content.is_some() || summary.is_some() || reasoning_text.is_some() {
        result.reasoning.push(ReasoningDelta {
            id: item.id,
            text: reasoning_text,
            summary,
            encrypted: item.encrypted_content,
            output_position: pos,
            ..ReasoningDelta::default()
        });
    }
}

fn apply_responses_function_call(
    item: ResponsesOutputEntry,
    pos: Option<u32>,
    allow_truncated_tool_args: bool,
    limits: &mut ToolCallLimits,
    result: &mut CompletionResponse,
) -> Result<(), LlmError> {
    let item_id = item.id.unwrap_or_default();
    let call_id = item
        .call_id
        .filter(|id| !id.is_empty())
        .or_else(|| (!item_id.is_empty()).then(|| item_id.clone()))
        .unwrap_or_else(|| format!("call_{}", pos.unwrap_or(0)));
    let name = item.name.unwrap_or_default();
    let raw_args = item.arguments.unwrap_or_default();
    let byte_len = item_id
        .len()
        .saturating_add(call_id.len())
        .saturating_add(name.len())
        .saturating_add(raw_args.len());
    limits.charge_call(byte_len)?;
    match validate_tool_arguments(&call_id, &name, &raw_args) {
        Ok(arguments) => result.tool_calls.push(CompletedToolCall {
            call_id,
            name,
            arguments,
            output_position: pos,
        }),
        Err(err) if allow_truncated_tool_args => {
            result.tool_call_errors.push(ToolCallErrorRecord {
                call_id,
                name,
                raw_arguments: raw_args,
                reason: err.to_string(),
                output_position: pos,
            });
        }
        Err(err) => return Err(err),
    }
    Ok(())
}
