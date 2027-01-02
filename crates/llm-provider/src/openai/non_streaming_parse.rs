// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin, RequestUsage};
use beamshift_core::llm::SecretString;
use serde::Deserialize;

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::error_classify::{StringOrInt, classify_inline_error};
use crate::openai::chat_stream_wire::{
    ChatInlineError, ChatReasoningDetailDelta, ChatStreamUsage, convert_chat_usage,
};
use crate::openai::{
    MAX_TOOL_CALL_TOTAL_BYTES, MAX_TOOL_CALLS_PER_STREAM, validate_tool_arguments,
};
use crate::types::{FinishReason, ReasoningDelta};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompletedToolCall {
    pub call_id: String,
    pub name: String,
    pub arguments: String,
    pub output_position: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolCallErrorRecord {
    pub call_id: String,
    pub name: String,
    pub raw_arguments: String,
    pub reason: String,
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
    pub tool_call_errors: Vec<ToolCallErrorRecord>,
    pub finish_reason: Option<FinishReason>,
    pub usage: Option<RequestUsage>,
}

pub(crate) struct ResponseParseContext<'a> {
    pub model: &'a str,
    pub instance_id: &'a ProviderInstanceId,
    pub reasoning_origin: Option<&'a ReasoningOrigin>,
    pub api_key: Option<&'a SecretString>,
}

pub(crate) struct ToolCallLimits {
    count: usize,
    total_bytes: usize,
    operation: &'static str,
}

impl ToolCallLimits {
    pub(crate) const fn new(operation: &'static str) -> Self {
        Self {
            count: 0,
            total_bytes: 0,
            operation,
        }
    }

    pub(crate) fn charge_call(&mut self, byte_len: usize) -> Result<(), LlmError> {
        let next_count = self.count.saturating_add(1);
        if next_count > MAX_TOOL_CALLS_PER_STREAM {
            return Err(LlmError::ProtocolError {
                operation: self.operation,
                detail: ProtocolErrorDetail::TooManyToolCalls {
                    limit: MAX_TOOL_CALLS_PER_STREAM,
                },
            });
        }
        let next_bytes = self.total_bytes.saturating_add(byte_len);
        if next_bytes > MAX_TOOL_CALL_TOTAL_BYTES {
            return Err(LlmError::ProtocolError {
                operation: self.operation,
                detail: ProtocolErrorDetail::ToolCallBufferOverflow {
                    limit_bytes: MAX_TOOL_CALL_TOTAL_BYTES,
                },
            });
        }
        self.count = next_count;
        self.total_bytes = next_bytes;
        Ok(())
    }
}

#[derive(Debug, Deserialize)]
struct ChatCompletionEnvelope {
    id: Option<String>,
    model: Option<String>,
    choices: Option<Vec<ChatCompletionChoice>>,
    usage: Option<ChatStreamUsage>,
    error: Option<ChatInlineError>,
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

pub fn parse_chat_completion_response(body: &[u8]) -> Result<CompletionResponse, LlmError> {
    parse_chat_completion_response_with_context(body, None)
}

pub(crate) fn parse_chat_completion_response_with_context(
    body: &[u8],
    ctx: Option<&ResponseParseContext<'_>>,
) -> Result<CompletionResponse, LlmError> {
    let envelope: ChatCompletionEnvelope =
        serde_json::from_slice(body).map_err(|err| LlmError::ProtocolError {
            operation: "parse_chat_completion_response",
            detail: ProtocolErrorDetail::InvalidJson(err),
        })?;

    if let Some(inline_err) = envelope.error {
        let code = inline_err.code.map(StringOrInt::into_string);
        let message = inline_err
            .message
            .unwrap_or_else(|| String::from("completion error"));
        let model = ctx
            .map(|c| c.model)
            .or(envelope.model.as_deref())
            .unwrap_or("");
        return Err(classify_inline_error(
            code.as_deref(),
            inline_err.error_type.as_deref(),
            &message,
            model,
            ctx.map(|c| c.instance_id),
            ctx.and_then(|c| c.reasoning_origin),
            ctx.and_then(|c| c.api_key),
        ));
    }

    let Some(choice) = envelope.choices.and_then(|mut list| list.drain(..).next()) else {
        return Err(LlmError::ProtocolError {
            operation: "parse_chat_completion_response",
            detail: ProtocolErrorDetail::MissingField { field: "choices" },
        });
    };
    let Some(message) = choice.message else {
        return Err(LlmError::ProtocolError {
            operation: "parse_chat_completion_response",
            detail: ProtocolErrorDetail::MissingField { field: "message" },
        });
    };

    let mut result = CompletionResponse {
        response_id: envelope.id.filter(|id| !id.is_empty()),
        model: envelope.model.filter(|m| !m.is_empty()),
        usage: envelope.usage.as_ref().map(convert_chat_usage),
        finish_reason: choice
            .finish_reason
            .filter(|r| !r.is_empty())
            .map(|r| FinishReason::parse_wire(&r)),
        ..CompletionResponse::default()
    };

    apply_chat_message(message, &mut result)?;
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

    let allow_truncated_tool_args = result.finish_reason == Some(FinishReason::Length);
    let mut limits = ToolCallLimits::new("parse_chat_completion_response");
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
            let byte_len = call_id
                .len()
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
        }
    }

    Ok(())
}
