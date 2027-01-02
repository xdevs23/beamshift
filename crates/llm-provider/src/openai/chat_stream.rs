// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin, RequestUsage};
use beamshift_core::llm::SecretString;

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::error_classify::{StringOrInt, classify_stream_error};
use crate::openai::chat_stream_wire::{
    ChatDeltaToolCall, ChatReasoningDetailDelta, ChatStreamChunk, ChatStreamDelta,
    convert_chat_usage,
};
use crate::openai::{
    MAX_TOOL_CALL_TOTAL_BYTES, MAX_TOOL_CALLS_PER_STREAM, validate_tool_arguments,
};
use crate::sse::SseFrame;
use crate::types::{FinishReason, ReasoningDelta, StreamEvent};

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
    api_key: Option<SecretString>,
    response_id: Option<String>,
    pending_finish: Option<FinishReason>,
    last_usage: Option<RequestUsage>,
    tool_calls: BTreeMap<u32, PendingToolCall>,
    total_tool_call_bytes: usize,
    last_tool_call_index: Option<u32>,
    next_fallback_index: u32,
    saw_payload_chunk: bool,
    emitted_finish: bool,
}

impl ChatStreamParser {
    #[must_use]
    pub(crate) const fn new(
        instance_id: ProviderInstanceId,
        model: String,
        reasoning_origin: Option<ReasoningOrigin>,
        api_key: Option<SecretString>,
    ) -> Self {
        Self {
            instance_id,
            model,
            reasoning_origin,
            api_key,
            response_id: None,
            pending_finish: None,
            last_usage: None,
            tool_calls: BTreeMap::new(),
            total_tool_call_bytes: 0,
            last_tool_call_index: None,
            next_fallback_index: 0,
            saw_payload_chunk: false,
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
                self.api_key.as_ref(),
            ));
        }

        if let Some(id) = chunk.id
            && !id.is_empty()
        {
            self.response_id = Some(id);
        }

        let mut outcome = StreamStepOutcome::empty();

        if let Some(choices) = chunk.choices {
            for choice in choices {
                if let Some(delta) = choice.delta {
                    self.apply_delta(delta, &mut outcome.events)?;
                }
                if let Some(reason) = choice.finish_reason
                    && !reason.is_empty()
                {
                    self.pending_finish = Some(FinishReason::parse_wire(&reason));
                }
            }
        }

        if let Some(usage) = chunk.usage {
            self.saw_payload_chunk = true;
            let parsed = convert_chat_usage(&usage);
            self.last_usage = Some(parsed.clone());
            outcome.events.push(StreamEvent::Usage(parsed));
        }

        Ok(outcome)
    }

    fn apply_delta(
        &mut self,
        delta: ChatStreamDelta,
        events: &mut Vec<StreamEvent>,
    ) -> Result<(), LlmError> {
        if let Some(content) = delta.content
            && !content.is_empty()
        {
            self.saw_payload_chunk = true;
            events.push(StreamEvent::TextDelta(content));
        }
        if let Some(refusal) = delta.refusal
            && !refusal.is_empty()
        {
            self.saw_payload_chunk = true;
            events.push(StreamEvent::RefusalDelta(refusal));
        }

        let emitted_details = self.apply_reasoning_details(delta.reasoning_details, events);
        if !emitted_details
            && let Some(reasoning_text) = delta.reasoning_content.or(delta.reasoning)
            && !reasoning_text.is_empty()
        {
            self.saw_payload_chunk = true;
            events.push(StreamEvent::ReasoningDelta(ReasoningDelta {
                text: Some(reasoning_text),
                ..ReasoningDelta::default()
            }));
        }

        if let Some(tool_calls) = delta.tool_calls {
            for call in tool_calls {
                self.saw_payload_chunk = true;
                self.apply_tool_call_delta(call)?;
            }
        }
        Ok(())
    }

    fn apply_reasoning_details(
        &mut self,
        details: Option<Vec<ChatReasoningDetailDelta>>,
        events: &mut Vec<StreamEvent>,
    ) -> bool {
        let Some(details) = details else {
            return false;
        };
        let mut emitted_any = false;
        for detail in details {
            let has_content = detail.text.as_deref().is_some_and(|s| !s.is_empty())
                || detail.summary.as_deref().is_some_and(|s| !s.is_empty())
                || detail.data.as_deref().is_some_and(|s| !s.is_empty())
                || detail.signature.as_deref().is_some_and(|s| !s.is_empty());
            if has_content {
                emitted_any = true;
                self.saw_payload_chunk = true;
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
        emitted_any
    }

    fn resolve_tool_call_index(&mut self, call: &ChatDeltaToolCall) -> u32 {
        if let Some(explicit) = call.index {
            return explicit;
        }
        if let Some(id) = call.id.as_deref()
            && !id.is_empty()
        {
            if let Some((&existing_index, _)) =
                self.tool_calls.iter().find(|(_, entry)| entry.id == id)
            {
                return existing_index;
            }
            return self.allocate_next_unused_index();
        }
        if let Some(last_index) = self.last_tool_call_index
            && self.tool_calls.contains_key(&last_index)
        {
            return last_index;
        }
        self.allocate_next_unused_index()
    }

    fn allocate_next_unused_index(&mut self) -> u32 {
        while self.tool_calls.contains_key(&self.next_fallback_index) {
            self.next_fallback_index = self.next_fallback_index.saturating_add(1);
        }
        let assigned = self.next_fallback_index;
        self.next_fallback_index = self.next_fallback_index.saturating_add(1);
        assigned
    }

    fn add_tool_call_bytes(&mut self, additional: usize) -> Result<(), LlmError> {
        let next = self.total_tool_call_bytes.saturating_add(additional);
        if next > MAX_TOOL_CALL_TOTAL_BYTES {
            return Err(LlmError::ProtocolError {
                operation: "accumulate_chat_tool_calls",
                detail: ProtocolErrorDetail::ToolCallBufferOverflow {
                    limit_bytes: MAX_TOOL_CALL_TOTAL_BYTES,
                },
            });
        }
        self.total_tool_call_bytes = next;
        Ok(())
    }

    fn apply_tool_call_delta(&mut self, call: ChatDeltaToolCall) -> Result<(), LlmError> {
        let index = self.resolve_tool_call_index(&call);
        if !self.tool_calls.contains_key(&index)
            && self.tool_calls.len() >= MAX_TOOL_CALLS_PER_STREAM
        {
            return Err(LlmError::ProtocolError {
                operation: "accumulate_chat_tool_calls",
                detail: ProtocolErrorDetail::TooManyToolCalls {
                    limit: MAX_TOOL_CALLS_PER_STREAM,
                },
            });
        }
        self.last_tool_call_index = Some(index);

        let mut added_bytes = 0_usize;
        if let Some(ref id) = call.id
            && !id.is_empty()
        {
            added_bytes = added_bytes.saturating_add(id.len());
        }
        if let Some(ref function) = call.function {
            if let Some(ref name) = function.name {
                added_bytes = added_bytes.saturating_add(name.len());
            }
            if let Some(ref arguments) = function.arguments {
                added_bytes = added_bytes.saturating_add(arguments.len());
            }
        }
        self.add_tool_call_bytes(added_bytes)?;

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
        Ok(())
    }

    fn flush_terminal(&mut self, saw_done: bool) -> StreamStepOutcome {
        if self.emitted_finish {
            return StreamStepOutcome::empty();
        }
        let has_valid_termination =
            self.pending_finish.is_some() || (saw_done && self.saw_payload_chunk);
        if !has_valid_termination {
            self.emitted_finish = true;
            return StreamStepOutcome {
                events: Vec::new(),
                terminal_error: Some(LlmError::ProtocolError {
                    operation: "chat_completions_eof",
                    detail: ProtocolErrorDetail::UnexpectedEof,
                }),
            };
        }

        let mut outcome = StreamStepOutcome::empty();
        let mut first_tool_error: Option<LlmError> = None;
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
                    if first_tool_error.is_none() {
                        first_tool_error = Some(err);
                    }
                }
            }
        }

        let reason = self.pending_finish.take().unwrap_or(FinishReason::Stop);
        self.emitted_finish = true;

        if reason == FinishReason::Length {
            outcome.events.push(StreamEvent::Finish {
                reason,
                response_id: self.response_id.clone(),
                usage: self.last_usage.clone(),
            });
            return outcome;
        }

        if let Some(err) = first_tool_error {
            outcome.terminal_error = Some(err);
            return outcome;
        }

        outcome.events.push(StreamEvent::Finish {
            reason,
            response_id: self.response_id.clone(),
            usage: self.last_usage.clone(),
        });
        outcome
    }
}
