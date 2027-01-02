// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::Modality;
use beamshift_core::ledger::Role;
use beamshift_ledger::projection::{ContentPart, InlineMedia, NeutralMessage, ReasoningPart};
use serde::Serialize;

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::openai::{
    encode_data_url, format_media_reference_fallback, reasoning_effort_wire_str,
    validate_llm_request,
};
use crate::openrouter::routing::ProviderRoutingPreferences;
use crate::refusals::AppliedRefusals;
use crate::types::{LlmRequest, StructuredOutputSpec, ToolDefinition};

const INCLUDE_REASONING_ENCRYPTED_CONTENT: &str = "reasoning.encrypted_content";

#[derive(Debug, Serialize)]
pub(crate) struct ResponsesRequest {
    model: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    instructions: Option<String>,
    input: Vec<ResponsesInputItem>,
    store: bool,
    stream: bool,
    include: Vec<&'static str>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    tools: Vec<ResponsesTool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    tool_choice: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    text: Option<ResponsesTextConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    max_output_tokens: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    reasoning: Option<ResponsesReasoningConfig>,
    #[serde(skip_serializing_if = "Option::is_none")]
    provider: Option<ProviderRoutingPreferences>,
    #[serde(skip_serializing_if = "Option::is_none")]
    safety_identifier: Option<String>,
}

#[derive(Debug, Serialize)]
struct ResponsesReasoningConfig {
    #[serde(skip_serializing_if = "Option::is_none")]
    effort: Option<&'static str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    summary: Option<&'static str>,
}

#[derive(Debug, Serialize)]
struct ResponsesTool {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    parameters: Box<serde_json::value::RawValue>,
    strict: bool,
}

#[derive(Debug, Serialize)]
struct ResponsesTextConfig {
    format: ResponsesTextFormat,
}

#[derive(Debug, Serialize)]
struct ResponsesTextFormat {
    #[serde(rename = "type")]
    kind: &'static str,
    name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
    schema: Box<serde_json::value::RawValue>,
    strict: bool,
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesInputItem {
    Message {
        role: &'static str,
        content: Vec<ResponsesContentPart>,
    },
    FunctionCall {
        call_id: String,
        name: String,
        arguments: String,
    },
    FunctionCallOutput {
        call_id: String,
        output: ResponsesToolOutput,
    },
    Reasoning {
        #[serde(skip_serializing_if = "Option::is_none")]
        id: Option<String>,
        summary: Vec<ResponsesSummaryText>,
        #[serde(skip_serializing_if = "Option::is_none")]
        encrypted_content: Option<String>,
    },
}

#[derive(Debug, Serialize)]
struct ResponsesSummaryText {
    #[serde(rename = "type")]
    kind: &'static str,
    text: String,
}

#[derive(Debug, Serialize)]
#[serde(untagged)]
enum ResponsesToolOutput {
    Text(String),
    Parts(Vec<ResponsesContentPart>),
}

#[derive(Debug, Serialize)]
#[serde(tag = "type", rename_all = "snake_case")]
enum ResponsesContentPart {
    InputText {
        text: String,
    },
    OutputText {
        text: String,
    },
    InputImage {
        image_url: String,
    },
    InputFile {
        #[serde(skip_serializing_if = "Option::is_none")]
        filename: Option<String>,
        file_data: String,
    },
}

pub fn render_responses_json(
    request: &LlmRequest,
    applied: &AppliedRefusals,
) -> Result<String, LlmError> {
    let payload = build_responses_request_with_stream(request, applied, true)?;
    serde_json::to_string(&payload).map_err(|err| LlmError::ProtocolError {
        operation: "serialize_responses_request",
        detail: ProtocolErrorDetail::InvalidJson(err),
    })
}

pub fn render_responses_non_streaming_json(
    request: &LlmRequest,
    applied: &AppliedRefusals,
) -> Result<String, LlmError> {
    let payload = build_responses_request_with_stream(request, applied, false)?;
    serde_json::to_string(&payload).map_err(|err| LlmError::ProtocolError {
        operation: "serialize_responses_request",
        detail: ProtocolErrorDetail::InvalidJson(err),
    })
}

pub(crate) fn build_responses_request_with_stream(
    request: &LlmRequest,
    applied: &AppliedRefusals,
    stream: bool,
) -> Result<ResponsesRequest, LlmError> {
    validate_llm_request(request)?;

    let instructions = if request.history.system_prefix.is_empty() {
        None
    } else {
        Some(request.history.system_prefix.join("\n\n"))
    };

    let mut input = Vec::new();
    let mut pending_tool_media: Vec<ResponsesContentPart> = Vec::new();

    for message in &request.history.messages {
        if message.role != Role::Tool {
            flush_tool_media(&mut pending_tool_media, &mut input);
        }
        match message.role {
            Role::System => {
                let role = if applied.later_system_as_user() {
                    "user"
                } else {
                    "system"
                };
                append_input_message(role, message, &mut input);
            }
            Role::User => {
                append_input_message("user", message, &mut input);
            }
            Role::Assistant => {
                append_assistant_items(message, &mut input);
            }
            Role::Tool => {
                append_tool_items(
                    message,
                    applied.tool_media_as_user(),
                    &mut input,
                    &mut pending_tool_media,
                );
            }
        }
    }
    flush_tool_media(&mut pending_tool_media, &mut input);

    let tools = build_tools(&request.tools)?;
    let tool_choice = (!tools.is_empty())
        .then_some(request.tool_choice)
        .flatten()
        .map(crate::types::ToolChoice::as_str);
    let text = match &request.response_format {
        Some(spec) => Some(build_text_config(spec)?),
        None => None,
    };

    let reasoning = request.reasoning.as_ref().and_then(|cfg| {
        if cfg.enabled == Some(false) {
            return None;
        }
        cfg.effort.map(|effort| ResponsesReasoningConfig {
            effort: Some(reasoning_effort_wire_str(effort)),
            summary: Some("auto"),
        })
    });

    let provider = request
        .provider_routing
        .as_ref()
        .filter(|prefs| !prefs.is_empty())
        .cloned();

    Ok(ResponsesRequest {
        model: request.model.clone(),
        instructions,
        input,
        store: false,
        stream,
        include: vec![INCLUDE_REASONING_ENCRYPTED_CONTENT],
        tools,
        tool_choice,
        text,
        max_output_tokens: request.max_output_tokens,
        temperature: request.temperature,
        reasoning,
        provider,
        safety_identifier: request
            .context
            .as_ref()
            .map(|ctx| ctx.identity_tag().to_owned()),
    })
}

fn flush_tool_media(
    pending_tool_media: &mut Vec<ResponsesContentPart>,
    input: &mut Vec<ResponsesInputItem>,
) {
    if pending_tool_media.is_empty() {
        return;
    }
    let content = std::mem::take(pending_tool_media);
    input.push(ResponsesInputItem::Message {
        role: "user",
        content,
    });
}

fn append_input_message(
    role: &'static str,
    message: &NeutralMessage,
    input: &mut Vec<ResponsesInputItem>,
) {
    let mut parts = Vec::new();
    for part in &message.parts {
        match part {
            ContentPart::Text(text) => {
                parts.push(ResponsesContentPart::InputText { text: text.clone() });
            }
            ContentPart::InlineMedia(media) => {
                parts.push(inline_media_to_responses_part(media));
            }
            ContentPart::MediaReference(reference) => {
                parts.push(ResponsesContentPart::InputText {
                    text: format_media_reference_fallback(reference),
                });
            }
            ContentPart::ToolUse { .. }
            | ContentPart::ToolResult { .. }
            | ContentPart::ReasoningPart(_) => {}
        }
    }
    if !parts.is_empty() {
        input.push(ResponsesInputItem::Message {
            role,
            content: parts,
        });
    }
}

fn append_assistant_items(message: &NeutralMessage, input: &mut Vec<ResponsesInputItem>) {
    let mut text_parts: Vec<ResponsesContentPart> = Vec::new();
    let flush_text = |text_parts: &mut Vec<ResponsesContentPart>,
                      input: &mut Vec<ResponsesInputItem>| {
        if !text_parts.is_empty() {
            input.push(ResponsesInputItem::Message {
                role: "assistant",
                content: std::mem::take(text_parts),
            });
        }
    };

    for part in &message.parts {
        match part {
            ContentPart::Text(text) => {
                text_parts.push(ResponsesContentPart::OutputText { text: text.clone() });
            }
            ContentPart::ReasoningPart(reasoning) => {
                flush_text(&mut text_parts, input);
                if let Some(item) = reasoning_part_to_item(reasoning) {
                    input.push(item);
                }
            }
            ContentPart::ToolUse {
                call_id,
                name,
                input: arguments,
            } => {
                flush_text(&mut text_parts, input);
                input.push(ResponsesInputItem::FunctionCall {
                    call_id: call_id.clone(),
                    name: name.clone(),
                    arguments: arguments.clone(),
                });
            }
            ContentPart::ToolResult { .. }
            | ContentPart::MediaReference(_)
            | ContentPart::InlineMedia(_) => {}
        }
    }
    flush_text(&mut text_parts, input);
}

fn append_tool_items(
    message: &NeutralMessage,
    tool_media_as_user: bool,
    input: &mut Vec<ResponsesInputItem>,
    pending_tool_media: &mut Vec<ResponsesContentPart>,
) {
    let mut tool_results: Vec<(&str, &str)> = Vec::new();
    let mut media_parts: Vec<ResponsesContentPart> = Vec::new();

    for part in &message.parts {
        match part {
            ContentPart::ToolResult {
                call_id, content, ..
            } => {
                tool_results.push((call_id.as_str(), content.as_str()));
            }
            ContentPart::InlineMedia(media) => {
                media_parts.push(inline_media_to_responses_part(media));
            }
            ContentPart::MediaReference(reference) => {
                media_parts.push(ResponsesContentPart::InputText {
                    text: format_media_reference_fallback(reference),
                });
            }
            ContentPart::Text(_) | ContentPart::ToolUse { .. } | ContentPart::ReasoningPart(_) => {}
        }
    }

    if tool_media_as_user {
        for (call_id, content) in tool_results {
            input.push(ResponsesInputItem::FunctionCallOutput {
                call_id: call_id.to_owned(),
                output: ResponsesToolOutput::Text(content.to_owned()),
            });
        }
        pending_tool_media.extend(media_parts);
        return;
    }

    if tool_results.len() == 1 && !media_parts.is_empty() {
        let (call_id, content) = tool_results[0];
        let mut combined = Vec::with_capacity(media_parts.len() + 1);
        if !content.is_empty() {
            combined.push(ResponsesContentPart::InputText {
                text: content.to_owned(),
            });
        }
        combined.extend(media_parts);
        input.push(ResponsesInputItem::FunctionCallOutput {
            call_id: call_id.to_owned(),
            output: ResponsesToolOutput::Parts(combined),
        });
        return;
    }

    for (call_id, content) in tool_results {
        input.push(ResponsesInputItem::FunctionCallOutput {
            call_id: call_id.to_owned(),
            output: ResponsesToolOutput::Text(content.to_owned()),
        });
    }
    pending_tool_media.extend(media_parts);
}

fn inline_media_to_responses_part(media: &InlineMedia) -> ResponsesContentPart {
    match media.modality {
        Modality::Image => ResponsesContentPart::InputImage {
            image_url: encode_data_url(media),
        },
        Modality::Document
        | Modality::Audio
        | Modality::Video
        | Modality::Text
        | Modality::Vector => ResponsesContentPart::InputFile {
            filename: media.display_name.clone(),
            file_data: encode_data_url(media),
        },
    }
}

fn reasoning_part_to_item(part: &ReasoningPart) -> Option<ResponsesInputItem> {
    let mut summary = Vec::new();
    if let Some(summary_text) = part.summary() {
        summary.push(ResponsesSummaryText {
            kind: "summary_text",
            text: summary_text.to_owned(),
        });
    }
    let encrypted_content = part.encrypted().map(ToOwned::to_owned);
    if summary.is_empty() && encrypted_content.is_none() {
        return None;
    }
    Some(ResponsesInputItem::Reasoning {
        id: part.id().map(ToOwned::to_owned),
        summary,
        encrypted_content,
    })
}

fn build_tools(tools: &[ToolDefinition]) -> Result<Vec<ResponsesTool>, LlmError> {
    let mut rendered = Vec::with_capacity(tools.len());
    for tool in tools {
        let parameters = tool
            .parameters
            .to_raw_value()
            .map_err(|err| LlmError::ProtocolError {
                operation: "serialize_responses_tool_schema",
                detail: ProtocolErrorDetail::InvalidJson(err),
            })?;
        rendered.push(ResponsesTool {
            kind: "function",
            name: tool.name.clone(),
            description: tool.description.clone(),
            parameters,
            strict: tool.strict,
        });
    }
    Ok(rendered)
}

fn build_text_config(spec: &StructuredOutputSpec) -> Result<ResponsesTextConfig, LlmError> {
    let schema = spec
        .schema
        .to_raw_value()
        .map_err(|err| LlmError::ProtocolError {
            operation: "serialize_responses_text_schema",
            detail: ProtocolErrorDetail::InvalidJson(err),
        })?;
    Ok(ResponsesTextConfig {
        format: ResponsesTextFormat {
            kind: "json_schema",
            name: spec.name.clone(),
            description: spec.description.clone(),
            schema,
            strict: spec.strict,
        },
    })
}
