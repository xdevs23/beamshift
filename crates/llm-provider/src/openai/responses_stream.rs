// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashSet};

use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin, RequestUsage};
use beamshift_core::llm::SecretString;

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::error_classify::{StringOrInt, classify_stream_error};
use crate::openai::chat_stream::StreamStepOutcome;
use crate::openai::responses_wire::{
    FunctionCallAccumulator, ResponsesEventEnvelope, ResponsesOutputItem, convert_responses_usage,
};
use crate::sse::SseFrame;
use crate::types::{FinishReason, ReasoningDelta, StreamEvent};

const MAX_TRACKED_STREAM_ITEMS: usize = 1024;

#[derive(Debug)]
pub(crate) struct ResponsesStreamParser {
    instance_id: ProviderInstanceId,
    model: String,
    reasoning_origin: Option<ReasoningOrigin>,
    api_key: Option<SecretString>,
    response_id: Option<String>,
    function_calls: FunctionCallAccumulator,
    pending_tool_error: Option<LlmError>,
    streamed_reasoning_summary_ids: HashSet<String>,
    streamed_reasoning_summary_indices: BTreeSet<u32>,
    streamed_refusal_ids: HashSet<String>,
    streamed_refusal_indices: BTreeSet<u32>,
    emitted_finish: bool,
    last_usage: Option<RequestUsage>,
}

impl ResponsesStreamParser {
    #[must_use]
    pub(crate) fn new(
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
            function_calls: FunctionCallAccumulator::new(),
            pending_tool_error: None,
            streamed_reasoning_summary_ids: HashSet::new(),
            streamed_reasoning_summary_indices: BTreeSet::new(),
            streamed_refusal_ids: HashSet::new(),
            streamed_refusal_indices: BTreeSet::new(),
            emitted_finish: false,
            last_usage: None,
        }
    }

    pub(crate) fn on_frame(&mut self, frame: SseFrame) -> Result<StreamStepOutcome, LlmError> {
        match frame {
            SseFrame::Done => Ok(self.finish()),
            SseFrame::Event {
                event_type: sse_event_type,
                data,
                ..
            } => self.parse_event(sse_event_type.as_deref(), &data),
        }
    }

    pub(crate) fn finish(&mut self) -> StreamStepOutcome {
        if self.emitted_finish {
            return StreamStepOutcome {
                events: Vec::new(),
                terminal_error: None,
            };
        }
        self.emitted_finish = true;
        StreamStepOutcome {
            events: Vec::new(),
            terminal_error: Some(LlmError::ProtocolError {
                operation: "responses_stream_eof",
                detail: ProtocolErrorDetail::UnexpectedEof,
            }),
        }
    }

    fn record_tool_error(&mut self, maybe_err: Option<LlmError>) {
        if let Some(err) = maybe_err
            && self.pending_tool_error.is_none()
        {
            self.pending_tool_error = Some(err);
        }
    }

    fn parse_event(
        &mut self,
        sse_event_type: Option<&str>,
        data: &str,
    ) -> Result<StreamStepOutcome, LlmError> {
        let mut envelope: ResponsesEventEnvelope =
            serde_json::from_str(data).map_err(|err| LlmError::ProtocolError {
                operation: "parse_responses_event",
                detail: ProtocolErrorDetail::InvalidJson(err),
            })?;

        let event_type_owned = envelope.event_type.take();
        let kind = event_type_owned.as_deref().or(sse_event_type).unwrap_or("");

        if let Some(ref response) = envelope.response
            && let Some(ref id) = response.id
            && !id.is_empty()
        {
            self.response_id = Some(id.clone());
        }

        let mut events = Vec::new();

        match kind {
            "response.failed" => {
                self.emitted_finish = true;
                return Err(self.extract_failed_error(envelope));
            }
            "error" => {
                self.emitted_finish = true;
                return Err(self.extract_inline_error(envelope));
            }
            "response.output_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta"
            | "response.refusal.delta"
            | "response.refusal.done" => {
                self.apply_text_reasoning_or_refusal(kind, envelope, &mut events);
            }
            "response.output_item.added" => {
                if let Some(item) = envelope.item
                    && item.item_type.as_deref() == Some("function_call")
                {
                    self.function_calls.register(envelope.output_index, item)?;
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = envelope.delta {
                    self.function_calls.append_delta(
                        envelope.output_index,
                        envelope.item_id.as_deref(),
                        &delta,
                    )?;
                }
            }
            "response.function_call_arguments.done" => {
                let err = self.function_calls.finalize_by_id(
                    envelope.output_index,
                    envelope.item_id.as_deref(),
                    envelope.arguments.as_deref(),
                    &mut events,
                )?;
                self.record_tool_error(err);
            }
            "response.output_item.done" => {
                if let Some(item) = envelope.item {
                    let err =
                        self.handle_output_item_done(envelope.output_index, item, &mut events)?;
                    self.record_tool_error(err);
                }
            }
            "response.completed" => return Ok(self.handle_completed(&envelope, events)),
            "response.incomplete" => return Ok(self.handle_incomplete(&envelope, events)),
            _ => {}
        }

        Ok(StreamStepOutcome {
            events,
            terminal_error: None,
        })
    }

    fn apply_text_reasoning_or_refusal(
        &mut self,
        kind: &str,
        envelope: ResponsesEventEnvelope,
        events: &mut Vec<StreamEvent>,
    ) {
        if kind == "response.refusal.done" {
            let already_streamed =
                self.was_refusal_streamed(envelope.item_id.as_deref(), envelope.output_index);
            if !already_streamed
                && let Some(refusal) = envelope.refusal
                && !refusal.is_empty()
            {
                events.push(StreamEvent::RefusalDelta(refusal));
            }
            return;
        }

        let Some(delta) = envelope.delta else {
            return;
        };
        if delta.is_empty() {
            return;
        }
        match kind {
            "response.output_text.delta" => events.push(StreamEvent::TextDelta(delta)),
            "response.refusal.delta" => {
                self.mark_refusal_streamed(envelope.item_id.as_deref(), envelope.output_index);
                events.push(StreamEvent::RefusalDelta(delta));
            }
            "response.reasoning_summary_text.delta" => {
                self.mark_reasoning_summary_streamed(
                    envelope.item_id.as_deref(),
                    envelope.output_index,
                );
                events.push(StreamEvent::ReasoningDelta(ReasoningDelta {
                    id: envelope.item_id,
                    summary: Some(delta),
                    output_position: envelope.output_index,
                    ..ReasoningDelta::default()
                }));
            }
            "response.reasoning_text.delta" => {
                events.push(StreamEvent::ReasoningDelta(ReasoningDelta {
                    id: envelope.item_id,
                    text: Some(delta),
                    output_position: envelope.output_index,
                    ..ReasoningDelta::default()
                }));
            }
            _ => {}
        }
    }

    fn mark_reasoning_summary_streamed(
        &mut self,
        item_id: Option<&str>,
        output_index: Option<u32>,
    ) {
        if let Some(id) = item_id
            && !id.is_empty()
            && self.streamed_reasoning_summary_ids.len() < MAX_TRACKED_STREAM_ITEMS
        {
            self.streamed_reasoning_summary_ids.extend([id.to_owned()]);
        }
        if let Some(idx) = output_index
            && self.streamed_reasoning_summary_indices.len() < MAX_TRACKED_STREAM_ITEMS
        {
            self.streamed_reasoning_summary_indices.extend([idx]);
        }
    }

    fn was_reasoning_summary_streamed(
        &self,
        item_id: Option<&str>,
        output_index: Option<u32>,
    ) -> bool {
        if let Some(id) = item_id
            && !id.is_empty()
            && self.streamed_reasoning_summary_ids.contains(id)
        {
            return true;
        }
        if let Some(idx) = output_index
            && self.streamed_reasoning_summary_indices.contains(&idx)
        {
            return true;
        }
        false
    }

    fn mark_refusal_streamed(&mut self, item_id: Option<&str>, output_index: Option<u32>) {
        if let Some(id) = item_id
            && !id.is_empty()
            && self.streamed_refusal_ids.len() < MAX_TRACKED_STREAM_ITEMS
        {
            self.streamed_refusal_ids.extend([id.to_owned()]);
        }
        if let Some(idx) = output_index
            && self.streamed_refusal_indices.len() < MAX_TRACKED_STREAM_ITEMS
        {
            self.streamed_refusal_indices.extend([idx]);
        }
    }

    fn was_refusal_streamed(&self, item_id: Option<&str>, output_index: Option<u32>) -> bool {
        if let Some(id) = item_id
            && !id.is_empty()
            && self.streamed_refusal_ids.contains(id)
        {
            return true;
        }
        if let Some(idx) = output_index
            && self.streamed_refusal_indices.contains(&idx)
        {
            return true;
        }
        false
    }

    fn extract_failed_error(&self, envelope: ResponsesEventEnvelope) -> LlmError {
        let err_obj = envelope
            .response
            .and_then(|resp| resp.error)
            .or(envelope.error);
        let code = err_obj
            .as_ref()
            .and_then(|e| e.code.clone())
            .map(StringOrInt::into_string);
        self.translate_error(
            code.as_deref(),
            err_obj.as_ref().and_then(|e| e.error_type.as_deref()),
            err_obj
                .as_ref()
                .and_then(|e| e.message.as_deref())
                .unwrap_or("response failed"),
        )
    }

    fn extract_inline_error(&self, envelope: ResponsesEventEnvelope) -> LlmError {
        let err_obj = envelope.error;
        let code = err_obj
            .as_ref()
            .and_then(|e| e.code.clone())
            .or(envelope.code)
            .map(StringOrInt::into_string);
        let err_type = err_obj.as_ref().and_then(|e| e.error_type.as_deref());
        let msg = err_obj
            .as_ref()
            .and_then(|e| e.message.as_deref())
            .or(envelope.message.as_deref())
            .unwrap_or("responses stream error");
        self.translate_error(code.as_deref(), err_type, msg)
    }

    fn handle_completed(
        &mut self,
        envelope: &ResponsesEventEnvelope,
        mut events: Vec<StreamEvent>,
    ) -> StreamStepOutcome {
        let usage = envelope
            .response
            .as_ref()
            .and_then(|resp| resp.usage.as_ref())
            .map(convert_responses_usage);
        if let Some(ref parsed_usage) = usage {
            self.last_usage = Some(parsed_usage.clone());
            events.push(StreamEvent::Usage(parsed_usage.clone()));
        }
        let remaining_err = self.function_calls.flush_remaining(&mut events);
        self.record_tool_error(remaining_err);
        self.emitted_finish = true;
        if let Some(err) = self.pending_tool_error.take() {
            return StreamStepOutcome {
                events,
                terminal_error: Some(err),
            };
        }
        let reason = if self.function_calls.emitted_any() {
            FinishReason::ToolCalls
        } else {
            FinishReason::Stop
        };
        events.push(StreamEvent::Finish {
            reason,
            response_id: self.response_id.clone(),
            usage: self.last_usage.clone(),
        });
        StreamStepOutcome {
            events,
            terminal_error: None,
        }
    }

    fn handle_incomplete(
        &mut self,
        envelope: &ResponsesEventEnvelope,
        mut events: Vec<StreamEvent>,
    ) -> StreamStepOutcome {
        let usage = envelope
            .response
            .as_ref()
            .and_then(|resp| resp.usage.as_ref())
            .map(convert_responses_usage);
        if let Some(ref parsed_usage) = usage {
            self.last_usage = Some(parsed_usage.clone());
            events.push(StreamEvent::Usage(parsed_usage.clone()));
        }
        self.function_calls.flush_incomplete(&mut events);
        let reason_raw = envelope
            .response
            .as_ref()
            .and_then(|resp| resp.incomplete_details.as_ref())
            .and_then(|details| details.reason.as_deref());
        let reason = match reason_raw {
            Some("max_output_tokens") => FinishReason::Length,
            Some("content_filter") => FinishReason::ContentFilter,
            Some(other) => FinishReason::parse_wire(other),
            None => FinishReason::Incomplete,
        };
        self.emitted_finish = true;
        if reason == FinishReason::Length {
            drop(self.pending_tool_error.take());
            events.push(StreamEvent::Finish {
                reason,
                response_id: self.response_id.clone(),
                usage: self.last_usage.clone(),
            });
            return StreamStepOutcome {
                events,
                terminal_error: None,
            };
        }
        if let Some(err) = self.pending_tool_error.take() {
            return StreamStepOutcome {
                events,
                terminal_error: Some(err),
            };
        }
        events.push(StreamEvent::Finish {
            reason,
            response_id: self.response_id.clone(),
            usage: self.last_usage.clone(),
        });
        StreamStepOutcome {
            events,
            terminal_error: None,
        }
    }

    fn translate_error(
        &self,
        code: Option<&str>,
        error_type: Option<&str>,
        message: &str,
    ) -> LlmError {
        classify_stream_error(
            code,
            error_type,
            message,
            &self.model,
            &self.instance_id,
            self.reasoning_origin.as_ref(),
            self.api_key.as_ref(),
        )
    }

    fn handle_output_item_done(
        &mut self,
        output_index: Option<u32>,
        item: ResponsesOutputItem,
        events: &mut Vec<StreamEvent>,
    ) -> Result<Option<LlmError>, LlmError> {
        match item.item_type.as_deref() {
            Some("reasoning") => {
                let already_streamed =
                    self.was_reasoning_summary_streamed(item.id.as_deref(), output_index);
                let summary_joined = if already_streamed {
                    None
                } else {
                    item.summary.and_then(|parts| {
                        let collected: Vec<String> =
                            parts.into_iter().filter_map(|p| p.text).collect();
                        if collected.is_empty() {
                            None
                        } else {
                            Some(collected.join("\n"))
                        }
                    })
                };
                if item.encrypted_content.is_some() || summary_joined.is_some() {
                    events.push(StreamEvent::ReasoningDelta(ReasoningDelta {
                        id: item.id,
                        summary: summary_joined,
                        encrypted: item.encrypted_content,
                        output_position: output_index,
                        ..ReasoningDelta::default()
                    }));
                }
                Ok(None)
            }
            Some("function_call") => self
                .function_calls
                .finalize_item(output_index, item, events),
            _ => Ok(None),
        }
    }
}
