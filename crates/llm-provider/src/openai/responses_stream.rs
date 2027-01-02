// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{ProviderInstanceId, ReasoningOrigin, RequestUsage};

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::error_classify::classify_stream_error;
use crate::openai::chat_stream::StreamStepOutcome;
use crate::openai::responses_wire::{
    FunctionCallAccumulator, ResponsesEventEnvelope, ResponsesOutputItem, convert_responses_usage,
};
use crate::sse::SseFrame;
use crate::types::{FinishReason, ReasoningDelta, StreamEvent};

#[derive(Debug)]
pub(crate) struct ResponsesStreamParser {
    instance_id: ProviderInstanceId,
    model: String,
    reasoning_origin: Option<ReasoningOrigin>,
    response_id: Option<String>,
    function_calls: FunctionCallAccumulator,
    emitted_finish: bool,
    saw_any_event: bool,
    last_usage: Option<RequestUsage>,
}

impl ResponsesStreamParser {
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
            function_calls: FunctionCallAccumulator::new(),
            emitted_finish: false,
            saw_any_event: false,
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
        if !self.saw_any_event {
            return StreamStepOutcome {
                events: Vec::new(),
                terminal_error: Some(LlmError::ProtocolError {
                    operation: "responses_stream_eof",
                    detail: ProtocolErrorDetail::UnexpectedEof,
                }),
            };
        }
        let mut events = Vec::new();
        if let Some(err) = self.function_calls.flush_remaining(&mut events) {
            self.emitted_finish = true;
            return StreamStepOutcome {
                events,
                terminal_error: Some(err),
            };
        }
        self.emitted_finish = true;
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

        self.saw_any_event = true;
        if let Some(ref response) = envelope.response
            && let Some(ref id) = response.id
            && !id.is_empty()
        {
            self.response_id = Some(id.clone());
        }

        let mut events = Vec::new();

        match kind {
            "response.failed" => return Err(self.extract_failed_error(envelope)),
            "error" => return Err(self.extract_inline_error(envelope)),
            "response.output_text.delta"
            | "response.reasoning_summary_text.delta"
            | "response.reasoning_text.delta" => {
                Self::apply_text_or_reasoning_delta(kind, envelope, &mut events);
            }
            "response.output_item.added" => {
                if let Some(item) = envelope.item
                    && item.item_type.as_deref() == Some("function_call")
                {
                    self.function_calls.register(envelope.output_index, item);
                }
            }
            "response.function_call_arguments.delta" => {
                if let Some(delta) = envelope.delta {
                    self.function_calls.append_delta(
                        envelope.output_index,
                        envelope.item_id.as_deref(),
                        &delta,
                    );
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(err) = self.function_calls.finalize_by_id(
                    envelope.output_index,
                    envelope.item_id.as_deref(),
                    envelope.arguments.as_deref(),
                    &mut events,
                ) {
                    self.emitted_finish = true;
                    return Ok(StreamStepOutcome {
                        events,
                        terminal_error: Some(err),
                    });
                }
            }
            "response.output_item.done" => {
                if let Some(item) = envelope.item
                    && let Some(err) =
                        self.handle_output_item_done(envelope.output_index, item, &mut events)
                {
                    self.emitted_finish = true;
                    return Ok(StreamStepOutcome {
                        events,
                        terminal_error: Some(err),
                    });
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

    fn apply_text_or_reasoning_delta(
        kind: &str,
        envelope: ResponsesEventEnvelope,
        events: &mut Vec<StreamEvent>,
    ) {
        let Some(delta) = envelope.delta else {
            return;
        };
        if delta.is_empty() {
            return;
        }
        match kind {
            "response.output_text.delta" => events.push(StreamEvent::TextDelta(delta)),
            "response.reasoning_summary_text.delta" => {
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

    fn extract_failed_error(&self, envelope: ResponsesEventEnvelope) -> LlmError {
        let err_obj = envelope
            .response
            .and_then(|resp| resp.error)
            .or(envelope.error);
        self.translate_error(
            err_obj.as_ref().and_then(|e| e.code.as_deref()),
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
            .and_then(|e| e.code.as_deref())
            .or(envelope.code.as_deref());
        let err_type = err_obj.as_ref().and_then(|e| e.error_type.as_deref());
        let msg = err_obj
            .as_ref()
            .and_then(|e| e.message.as_deref())
            .or(envelope.message.as_deref())
            .unwrap_or("responses stream error");
        self.translate_error(code, err_type, msg)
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
        if let Some(err) = self.function_calls.flush_remaining(&mut events) {
            self.emitted_finish = true;
            return StreamStepOutcome {
                events,
                terminal_error: Some(err),
            };
        }
        self.emitted_finish = true;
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
        )
    }

    fn handle_output_item_done(
        &mut self,
        output_index: Option<u32>,
        item: ResponsesOutputItem,
        events: &mut Vec<StreamEvent>,
    ) -> Option<LlmError> {
        match item.item_type.as_deref() {
            Some("reasoning") => {
                let summary_joined = item.summary.and_then(|parts| {
                    let collected: Vec<String> = parts.into_iter().filter_map(|p| p.text).collect();
                    if collected.is_empty() {
                        None
                    } else {
                        Some(collected.join("\n"))
                    }
                });
                if item.encrypted_content.is_some() || summary_joined.is_some() {
                    events.push(StreamEvent::ReasoningDelta(ReasoningDelta {
                        id: item.id,
                        summary: summary_joined,
                        encrypted: item.encrypted_content,
                        output_position: output_index,
                        ..ReasoningDelta::default()
                    }));
                }
                None
            }
            Some("function_call") => self
                .function_calls
                .finalize_item(output_index, item, events),
            _ => None,
        }
    }
}
