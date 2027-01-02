// SPDX-License-Identifier: AGPL-3.0-only

use base64::Engine as _;
use beamshift_contracts::llm::Modality;
use beamshift_core::ledger::Role;
use beamshift_ledger::projection::{ContentPart, InlineMedia, NeutralMessage, ReasoningPart};

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::openai::chat_wire::{
    ChatCompletionsRequest, ChatContent, ChatContentPart, ChatFilePart, ChatFunctionDef,
    ChatImageUrl, ChatInputAudio, ChatJsonSchemaSpec, ChatMessage, ChatReasoningDetail,
    ChatReasoningObject, ChatResponseFormat, ChatStreamOptions, ChatTool, ChatToolCall,
    ChatToolCallFunction,
};
use crate::openai::{
    audio_format_from_media_type, encode_data_url, format_media_reference_fallback,
    reasoning_effort_wire_str, validate_llm_request,
};
use crate::refusals::AppliedRefusals;
use crate::types::{
    LlmRequest, ReasoningEncoding, ReasoningRequestConfig, StructuredOutputSpec, ToolDefinition,
};

pub fn render_chat_completions_json(
    request: &LlmRequest,
    applied: &AppliedRefusals,
) -> Result<String, LlmError> {
    let payload = build_chat_completions_request_with_stream(request, applied, true)?;
    serde_json::to_string(&payload).map_err(|err| LlmError::ProtocolError {
        operation: "serialize_chat_completions_request",
        detail: ProtocolErrorDetail::InvalidJson(err),
    })
}

pub fn render_chat_completions_non_streaming_json(
    request: &LlmRequest,
    applied: &AppliedRefusals,
) -> Result<String, LlmError> {
    let payload = build_chat_completions_request_with_stream(request, applied, false)?;
    serde_json::to_string(&payload).map_err(|err| LlmError::ProtocolError {
        operation: "serialize_chat_completions_request",
        detail: ProtocolErrorDetail::InvalidJson(err),
    })
}

pub(crate) fn build_chat_completions_request_with_stream(
    request: &LlmRequest,
    applied: &AppliedRefusals,
    stream: bool,
) -> Result<ChatCompletionsRequest, LlmError> {
    validate_llm_request(request)?;

    let echo_reasoning_details = request
        .reasoning
        .as_ref()
        .is_some_and(|cfg| cfg.echo_reasoning_details);

    let mut messages = Vec::new();
    if !request.history.system_prefix.is_empty() {
        messages.push(ChatMessage {
            role: "system",
            content: Some(ChatContent::Text(
                request.history.system_prefix.join("\n\n"),
            )),
            tool_calls: Vec::new(),
            tool_call_id: None,
            reasoning_content: None,
            reasoning_details: Vec::new(),
        });
    }

    let mut pending_tool_media: Vec<ChatContentPart> = Vec::new();
    for message in &request.history.messages {
        if message.role != Role::Tool {
            flush_tool_media(&mut pending_tool_media, &mut messages);
        }
        match message.role {
            Role::System => {
                let role = if applied.later_system_as_user() {
                    "user"
                } else {
                    "system"
                };
                if let Some(rendered) = render_text_or_multipart_message(role, message) {
                    messages.push(rendered);
                }
            }
            Role::User => {
                if let Some(rendered) = render_text_or_multipart_message("user", message) {
                    messages.push(rendered);
                }
            }
            Role::Assistant => {
                if let Some(rendered) = render_assistant_message(message, echo_reasoning_details) {
                    messages.push(rendered);
                }
            }
            Role::Tool => {
                render_tool_message(message, &mut messages, &mut pending_tool_media);
            }
        }
    }
    flush_tool_media(&mut pending_tool_media, &mut messages);

    let tools = build_tools(&request.tools)?;
    let tool_choice = (!tools.is_empty())
        .then_some(request.tool_choice)
        .flatten()
        .map(crate::types::ToolChoice::as_str);
    let response_format = match &request.response_format {
        Some(spec) => Some(build_response_format(spec)?),
        None => None,
    };

    let (reasoning_effort, reasoning) = build_chat_reasoning_fields(request.reasoning.as_ref());

    let stream_options = if !stream || applied.omit_stream_options() {
        None
    } else {
        Some(ChatStreamOptions {
            include_usage: true,
        })
    };

    let provider = request
        .provider_routing
        .as_ref()
        .filter(|prefs| !prefs.is_empty())
        .cloned();

    Ok(ChatCompletionsRequest {
        model: request.model.clone(),
        messages,
        stream,
        stream_options,
        tools,
        tool_choice,
        response_format,
        max_completion_tokens: request.max_output_tokens,
        temperature: request.temperature,
        reasoning_effort,
        reasoning,
        provider,
        user: request
            .context
            .as_ref()
            .map(|ctx| ctx.identity_tag().to_owned()),
    })
}

fn build_chat_reasoning_fields(
    config: Option<&ReasoningRequestConfig>,
) -> (Option<&'static str>, Option<ChatReasoningObject>) {
    let Some(cfg) = config else {
        return (None, None);
    };
    match cfg.encoding {
        ReasoningEncoding::EffortField => {
            if cfg.enabled == Some(false) {
                (None, None)
            } else {
                (cfg.effort.map(reasoning_effort_wire_str), None)
            }
        }
        ReasoningEncoding::EnabledField => {
            let enabled = cfg.enabled.unwrap_or(true);
            (
                None,
                Some(ChatReasoningObject {
                    enabled,
                    effort: if enabled {
                        cfg.effort.map(reasoning_effort_wire_str)
                    } else {
                        None
                    },
                }),
            )
        }
    }
}

fn flush_tool_media(
    pending_tool_media: &mut Vec<ChatContentPart>,
    messages: &mut Vec<ChatMessage>,
) {
    if pending_tool_media.is_empty() {
        return;
    }
    let parts = std::mem::take(pending_tool_media);
    messages.push(ChatMessage {
        role: "user",
        content: Some(ChatContent::Parts(parts)),
        tool_calls: Vec::new(),
        tool_call_id: None,
        reasoning_content: None,
        reasoning_details: Vec::new(),
    });
}

fn render_text_or_multipart_message(
    role: &'static str,
    message: &NeutralMessage,
) -> Option<ChatMessage> {
    let mut parts: Vec<ChatContentPart> = Vec::new();
    let mut all_text = true;
    for part in &message.parts {
        match part {
            ContentPart::Text(text) => {
                parts.push(ChatContentPart::Text { text: text.clone() });
            }
            ContentPart::InlineMedia(media) => {
                all_text = false;
                parts.push(inline_media_to_chat_part(media));
            }
            ContentPart::MediaReference(reference) => {
                parts.push(ChatContentPart::Text {
                    text: format_media_reference_fallback(reference),
                });
            }
            ContentPart::ToolUse { .. }
            | ContentPart::ToolResult { .. }
            | ContentPart::ReasoningPart(_) => {}
        }
    }
    if parts.is_empty() {
        return None;
    }
    let content = if all_text {
        let joined: String = parts
            .into_iter()
            .filter_map(|part| match part {
                ChatContentPart::Text { text } => Some(text),
                ChatContentPart::ImageUrl { .. }
                | ChatContentPart::InputAudio { .. }
                | ChatContentPart::File { .. } => None,
            })
            .collect::<Vec<String>>()
            .join("\n");
        ChatContent::Text(joined)
    } else {
        ChatContent::Parts(parts)
    };
    Some(ChatMessage {
        role,
        content: Some(content),
        tool_calls: Vec::new(),
        tool_call_id: None,
        reasoning_content: None,
        reasoning_details: Vec::new(),
    })
}

fn render_assistant_message(
    message: &NeutralMessage,
    echo_reasoning_details: bool,
) -> Option<ChatMessage> {
    let mut text_segments: Vec<String> = Vec::new();
    let mut tool_calls: Vec<ChatToolCall> = Vec::new();
    let mut unsealed_reasoning: Vec<String> = Vec::new();
    let mut reasoning_details: Vec<ChatReasoningDetail> = Vec::new();

    for part in &message.parts {
        match part {
            ContentPart::Text(text) => text_segments.push(text.clone()),
            ContentPart::ToolUse {
                call_id,
                name,
                input,
            } => {
                tool_calls.push(ChatToolCall {
                    id: call_id.clone(),
                    kind: "function",
                    function: ChatToolCallFunction {
                        name: name.clone(),
                        arguments: input.clone(),
                    },
                });
            }
            ContentPart::ReasoningPart(reasoning) => {
                if reasoning.encrypted().is_none()
                    && reasoning.signature().is_none()
                    && let Some(text) = reasoning.text()
                {
                    unsealed_reasoning.push(text.to_owned());
                }
                if echo_reasoning_details && let Some(detail) = reasoning_part_to_detail(reasoning)
                {
                    reasoning_details.push(detail);
                }
            }
            ContentPart::ToolResult { .. }
            | ContentPart::MediaReference(_)
            | ContentPart::InlineMedia(_) => {}
        }
    }

    let content = if text_segments.is_empty() {
        None
    } else {
        Some(ChatContent::Text(text_segments.join("")))
    };
    let reasoning_content = if unsealed_reasoning.is_empty() {
        None
    } else {
        Some(unsealed_reasoning.join("\n"))
    };

    if content.is_none()
        && tool_calls.is_empty()
        && reasoning_content.is_none()
        && reasoning_details.is_empty()
    {
        return None;
    }

    Some(ChatMessage {
        role: "assistant",
        content,
        tool_calls,
        tool_call_id: None,
        reasoning_content,
        reasoning_details,
    })
}

fn render_tool_message(
    message: &NeutralMessage,
    messages: &mut Vec<ChatMessage>,
    pending_tool_media: &mut Vec<ChatContentPart>,
) {
    let mut emitted_tool_result = false;
    let mut extra_text: Vec<String> = Vec::new();
    for part in &message.parts {
        match part {
            ContentPart::ToolResult {
                call_id, content, ..
            } => {
                emitted_tool_result = true;
                messages.push(ChatMessage {
                    role: "tool",
                    content: Some(ChatContent::Text(content.clone())),
                    tool_calls: Vec::new(),
                    tool_call_id: Some(call_id.clone()),
                    reasoning_content: None,
                    reasoning_details: Vec::new(),
                });
            }
            ContentPart::InlineMedia(media) => {
                pending_tool_media.push(inline_media_to_chat_part(media));
            }
            ContentPart::MediaReference(reference) => {
                pending_tool_media.push(ChatContentPart::Text {
                    text: format_media_reference_fallback(reference),
                });
            }
            ContentPart::Text(text) => extra_text.push(text.clone()),
            ContentPart::ToolUse { .. } | ContentPart::ReasoningPart(_) => {}
        }
    }
    if !emitted_tool_result && !extra_text.is_empty() {
        pending_tool_media.push(ChatContentPart::Text {
            text: extra_text.join("\n"),
        });
    }
}

fn inline_media_to_chat_part(media: &InlineMedia) -> ChatContentPart {
    match media.modality {
        Modality::Image => ChatContentPart::ImageUrl {
            image_url: ChatImageUrl {
                url: encode_data_url(media),
            },
        },
        Modality::Audio => ChatContentPart::InputAudio {
            input_audio: ChatInputAudio {
                data: base64::engine::general_purpose::STANDARD.encode(&media.data),
                format: audio_format_from_media_type(&media.media_type),
            },
        },
        Modality::Document | Modality::Video | Modality::Text | Modality::Vector => {
            ChatContentPart::File {
                file: ChatFilePart {
                    filename: media.display_name.clone(),
                    file_data: encode_data_url(media),
                },
            }
        }
    }
}

fn reasoning_part_to_detail(part: &ReasoningPart) -> Option<ChatReasoningDetail> {
    if let Some(encrypted) = part.encrypted() {
        return Some(ChatReasoningDetail {
            kind: "reasoning.encrypted",
            id: part.id().map(ToOwned::to_owned),
            text: None,
            summary: part.summary().map(ToOwned::to_owned),
            data: Some(encrypted.to_owned()),
            signature: part.signature().map(ToOwned::to_owned),
            format: part.scheme().map(ToOwned::to_owned),
        });
    }
    if let Some(text) = part.text() {
        return Some(ChatReasoningDetail {
            kind: "reasoning.text",
            id: part.id().map(ToOwned::to_owned),
            text: Some(text.to_owned()),
            summary: part.summary().map(ToOwned::to_owned),
            data: None,
            signature: part.signature().map(ToOwned::to_owned),
            format: part.scheme().map(ToOwned::to_owned),
        });
    }
    if let Some(summary) = part.summary() {
        return Some(ChatReasoningDetail {
            kind: "reasoning.summary",
            id: part.id().map(ToOwned::to_owned),
            text: None,
            summary: Some(summary.to_owned()),
            data: None,
            signature: part.signature().map(ToOwned::to_owned),
            format: part.scheme().map(ToOwned::to_owned),
        });
    }
    None
}

fn build_tools(tools: &[ToolDefinition]) -> Result<Vec<ChatTool>, LlmError> {
    let mut rendered = Vec::with_capacity(tools.len());
    for tool in tools {
        let parameters = tool
            .parameters
            .to_raw_value()
            .map_err(|err| LlmError::ProtocolError {
                operation: "serialize_tool_schema",
                detail: ProtocolErrorDetail::InvalidJson(err),
            })?;
        rendered.push(ChatTool {
            kind: "function",
            function: ChatFunctionDef {
                name: tool.name.clone(),
                description: tool.description.clone(),
                parameters,
                strict: tool.strict,
            },
        });
    }
    Ok(rendered)
}

fn build_response_format(spec: &StructuredOutputSpec) -> Result<ChatResponseFormat, LlmError> {
    let schema = spec
        .schema
        .to_raw_value()
        .map_err(|err| LlmError::ProtocolError {
            operation: "serialize_response_format_schema",
            detail: ProtocolErrorDetail::InvalidJson(err),
        })?;
    Ok(ChatResponseFormat {
        kind: "json_schema",
        json_schema: ChatJsonSchemaSpec {
            name: spec.name.clone(),
            description: spec.description.clone(),
            schema,
            strict: spec.strict,
        },
    })
}
