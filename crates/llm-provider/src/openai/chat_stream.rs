// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_contracts::llm::{
    Currency, MoneyAmount, ProviderInstanceId, ReasoningOrigin, ReportedCost, RequestUsage,
};
use serde::Deserialize;

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::error_classify::classify_stream_error;
use crate::openai::validate_tool_arguments;
use crate::sse::SseFrame;
use crate::types::{FinishReason, ReasoningDelta, StreamEvent};

#[derive(Debug, Deserialize)]
struct ChatStreamChunk {
    id: Option<String>,
    choices: Option<Vec<ChatStreamChoice>>,
    usage: Option<ChatStreamUsage>,
    error: Option<ChatInlineError>,
}

#[derive(Debug, Deserialize)]
struct ChatInlineError {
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
            Self::Int(val) => val.to_string(),
        }
    }
}

#[derive(Debug, Deserialize)]
struct ChatStreamChoice {
    delta: Option<ChatStreamDelta>,
    finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatStreamDelta {
    content: Option<String>,
    reasoning_content: Option<String>,
    reasoning: Option<String>,
    reasoning_details: Option<Vec<ChatReasoningDetailDelta>>,
    tool_calls: Option<Vec<ChatDeltaToolCall>>,
}

#[derive(Debug, Deserialize)]
struct ChatReasoningDetailDelta {
    id: Option<String>,
    text: Option<String>,
    summary: Option<String>,
    data: Option<String>,
    signature: Option<String>,
    format: Option<String>,
    index: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct ChatDeltaToolCall {
    index: Option<u32>,
    id: Option<String>,
    function: Option<ChatDeltaFunction>,
}

#[derive(Debug, Deserialize)]
struct ChatDeltaFunction {
    name: Option<String>,
    arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
struct ChatStreamUsage {
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    prompt_tokens_details: Option<PromptTokensDetails>,
    completion_tokens_details: Option<CompletionTokensDetails>,
    cost: Option<f64>,
}

#[derive(Debug, Deserialize)]
struct PromptTokensDetails {
    cached_tokens: Option<u64>,
    audio_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct CompletionTokensDetails {
    reasoning_tokens: Option<u64>,
    audio_tokens: Option<u64>,
}

#[derive(Debug, Default)]
struct PendingToolCall {
    id: String,
    name: String,
    arguments: String,
}

#[derive(Debug)]
pub(crate) struct StreamStepOutcome {
    pub events: Vec<StreamEvent>,
    pub terminal_error: Option<LlmError>,
}

impl StreamStepOutcome {
    const fn empty() -> Self {
        Self {
            events: Vec::new(),
            terminal_error: None,
        }
    }
}

#[derive(Debug)]
pub(crate) struct ChatStreamParser {
    instance_id: ProviderInstanceId,
    model: String,
    reasoning_origin: Option<ReasoningOrigin>,
    response_id: Option<String>,
    pending_finish: Option<FinishReason>,
    last_usage: Option<RequestUsage>,
    tool_calls: BTreeMap<u32, PendingToolCall>,
    next_fallback_index: u32,
    saw_any_chunk: bool,
    emitted_finish: bool,
}

impl ChatStreamParser {
    #[must_use]
    pub(crate) const fn new(
        instance_id: ProviderInstanceId,
        model: String,
        reasoning_origin: Option<ReasoningOrigin>,
    ) -> Self {
        Self {
            instance_id,
            model,
            reasoning_origin,
            response_id: None,
            pending_finish: None,
            last_usage: None,
            tool_calls: BTreeMap::new(),
            next_fallback_index: 0,
            saw_any_chunk: false,
            emitted_finish: false,
        }
    }

    pub(crate) fn on_frame(&mut self, frame: SseFrame) -> Result<StreamStepOutcome, LlmError> {
        match frame {
            SseFrame::Done => Ok(self.flush_terminal(true)),
            SseFrame::Event { data, .. } => self.parse_chunk(&data),
        }
    }

    pub(crate) fn finish(&mut self) -> StreamStepOutcome {
        if self.emitted_finish {
            return StreamStepOutcome::empty();
        }
        self.flush_terminal(false)
    }

    fn parse_chunk(&mut self, data: &str) -> Result<StreamStepOutcome, LlmError> {
        let chunk: ChatStreamChunk =
            serde_json::from_str(data).map_err(|err| LlmError::ProtocolError {
                operation: "parse_chat_completions_chunk",
                detail: ProtocolErrorDetail::InvalidJson(err),
            })?;

        if let Some(inline_err) = chunk.error {
            let code = inline_err.code.map(StringOrInt::into_string);
            let message = inline_err
                .message
                .unwrap_or_else(|| String::from("stream error"));
            return Err(classify_stream_error(
                code.as_deref(),
                inline_err.error_type.as_deref(),
                &message,
                &self.model,
                &self.instance_id,
                self.reasoning_origin.as_ref(),
            ));
        }

        self.saw_any_chunk = true;
        if let Some(id) = chunk.id
            && !id.is_empty()
        {
            self.response_id = Some(id);
        }

        let mut outcome = StreamStepOutcome::empty();

        if let Some(choices) = chunk.choices {
            for choice in choices {
                if let Some(delta) = choice.delta {
                    self.apply_delta(delta, &mut outcome.events);
                }
                if let Some(reason) = choice.finish_reason
                    && !reason.is_empty()
                {
                    self.pending_finish = Some(FinishReason::parse_wire(&reason));
                }
            }
        }

        if let Some(usage) = chunk.usage {
            let parsed = convert_chat_usage(&usage);
            self.last_usage = Some(parsed.clone());
            outcome.events.push(StreamEvent::Usage(parsed));
        }

        Ok(outcome)
    }

    fn apply_delta(&mut self, delta: ChatStreamDelta, events: &mut Vec<StreamEvent>) {
        if let Some(content) = delta.content
            && !content.is_empty()
        {
            events.push(StreamEvent::TextDelta(content));
        }
        if let Some(reasoning_text) = delta.reasoning_content.or(delta.reasoning)
            && !reasoning_text.is_empty()
        {
            events.push(StreamEvent::ReasoningDelta(ReasoningDelta {
                text: Some(reasoning_text),
                ..ReasoningDelta::default()
            }));
        }
        if let Some(details) = delta.reasoning_details {
            for detail in details {
                if detail.text.is_some()
                    || detail.summary.is_some()
                    || detail.data.is_some()
                    || detail.signature.is_some()
                {
                    events.push(StreamEvent::ReasoningDelta(ReasoningDelta {
                        id: detail.id,
                        text: detail.text,
                        summary: detail.summary,
                        encrypted: detail.data,
                        signature: detail.signature,
                        scheme: detail.format,
                        output_position: detail.index,
                    }));
                }
            }
        }
        if let Some(tool_calls) = delta.tool_calls {
            for call in tool_calls {
                let index = call.index.unwrap_or_else(|| {
                    let assigned = self.next_fallback_index;
                    self.next_fallback_index = self.next_fallback_index.saturating_add(1);
                    assigned
                });
                let entry = self.tool_calls.entry(index).or_default();
                if let Some(id) = call.id
                    && !id.is_empty()
                {
                    entry.id = id;
                }
                if let Some(function) = call.function {
                    if let Some(name) = function.name {
                        entry.name.push_str(&name);
                    }
                    if let Some(arguments) = function.arguments {
                        entry.arguments.push_str(&arguments);
                    }
                }
            }
        }
    }

    fn flush_terminal(&mut self, saw_done: bool) -> StreamStepOutcome {
        if self.emitted_finish {
            return StreamStepOutcome::empty();
        }
        if !self.saw_any_chunk && !saw_done {
            return StreamStepOutcome {
                events: Vec::new(),
                terminal_error: Some(LlmError::ProtocolError {
                    operation: "chat_completions_eof",
                    detail: ProtocolErrorDetail::UnexpectedEof,
                }),
            };
        }

        let mut outcome = StreamStepOutcome::empty();
        let pending = std::mem::take(&mut self.tool_calls);
        for (index, call) in pending {
            let call_id = if call.id.is_empty() {
                format!("call_{index}")
            } else {
                call.id
            };
            match validate_tool_arguments(&call_id, &call.name, &call.arguments) {
                Ok(arguments) => {
                    outcome.events.push(StreamEvent::ToolCall {
                        call_id,
                        name: call.name,
                        arguments,
                        output_position: Some(index),
                    });
                }
                Err(err) => {
                    let reason = err.to_string();
                    outcome.events.push(StreamEvent::ToolCallError {
                        call_id,
                        name: call.name,
                        raw_arguments: call.arguments,
                        reason,
                    });
                    if outcome.terminal_error.is_none() {
                        outcome.terminal_error = Some(err);
                    }
                }
            }
        }

        if outcome.terminal_error.is_some() {
            self.emitted_finish = true;
            return outcome;
        }

        let reason = self.pending_finish.take().unwrap_or(FinishReason::Stop);
        self.emitted_finish = true;
        outcome.events.push(StreamEvent::Finish {
            reason,
            response_id: self.response_id.clone(),
            usage: self.last_usage.clone(),
        });
        outcome
    }
}

fn convert_chat_usage(raw: &ChatStreamUsage) -> RequestUsage {
    let reported_cost = raw.cost.and_then(|cost_usd| {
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
    });
    RequestUsage {
        input_tokens: raw.prompt_tokens.unwrap_or(0),
        output_tokens: raw.completion_tokens.unwrap_or(0),
        reasoning_tokens: raw
            .completion_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens),
        cached_input: raw
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens),
        audio_input: raw
            .prompt_tokens_details
            .as_ref()
            .and_then(|d| d.audio_tokens),
        audio_output: raw
            .completion_tokens_details
            .as_ref()
            .and_then(|d| d.audio_tokens),
        reported_cost,
        ..RequestUsage::default()
    }
}
