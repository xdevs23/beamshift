// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_contracts::llm::RequestUsage;
use serde::Deserialize;

use crate::error::LlmError;
use crate::openai::validate_tool_arguments;
use crate::types::StreamEvent;

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesEventEnvelope {
    #[serde(rename = "type")]
    pub event_type: Option<String>,
    pub delta: Option<String>,
    pub arguments: Option<String>,
    pub item_id: Option<String>,
    pub output_index: Option<u32>,
    pub item: Option<ResponsesOutputItem>,
    pub response: Option<ResponsesResponseObject>,
    pub error: Option<ResponsesErrorObject>,
    pub code: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesOutputItem {
    #[serde(rename = "type")]
    pub item_type: Option<String>,
    pub id: Option<String>,
    pub call_id: Option<String>,
    pub name: Option<String>,
    pub arguments: Option<String>,
    pub encrypted_content: Option<String>,
    pub summary: Option<Vec<ResponsesSummaryItem>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesSummaryItem {
    pub text: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesResponseObject {
    pub id: Option<String>,
    pub usage: Option<ResponsesUsage>,
    pub incomplete_details: Option<IncompleteDetails>,
    pub error: Option<ResponsesErrorObject>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct IncompleteDetails {
    pub reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesErrorObject {
    pub code: Option<String>,
    #[serde(rename = "type")]
    pub error_type: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub input_tokens_details: Option<ResponsesInputDetails>,
    pub output_tokens_details: Option<ResponsesOutputDetails>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesInputDetails {
    pub cached_tokens: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesOutputDetails {
    pub reasoning_tokens: Option<u64>,
}

#[must_use]
pub(crate) fn convert_responses_usage(raw: &ResponsesUsage) -> RequestUsage {
    RequestUsage {
        input_tokens: raw.input_tokens.unwrap_or(0),
        output_tokens: raw.output_tokens.unwrap_or(0),
        reasoning_tokens: raw
            .output_tokens_details
            .as_ref()
            .and_then(|d| d.reasoning_tokens),
        cached_input: raw
            .input_tokens_details
            .as_ref()
            .and_then(|d| d.cached_tokens),
        ..RequestUsage::default()
    }
}

#[derive(Debug)]
struct PendingFunctionCall {
    item_id: String,
    call_id: String,
    name: String,
    arguments: String,
    output_index: u32,
    emitted: bool,
}

#[derive(Debug, Default)]
pub(crate) struct FunctionCallAccumulator {
    calls: BTreeMap<u32, PendingFunctionCall>,
    emitted_any: bool,
}

impl FunctionCallAccumulator {
    #[must_use]
    pub(crate) const fn new() -> Self {
        Self {
            calls: BTreeMap::new(),
            emitted_any: false,
        }
    }

    #[must_use]
    pub(crate) const fn emitted_any(&self) -> bool {
        self.emitted_any
    }

    pub(crate) fn register(&mut self, output_index: Option<u32>, item: ResponsesOutputItem) {
        let index =
            output_index.unwrap_or_else(|| u32::try_from(self.calls.len()).unwrap_or(u32::MAX));
        let item_id = item.id.unwrap_or_default();
        let call_id = item.call_id.unwrap_or_else(|| item_id.clone());
        let name = item.name.unwrap_or_default();
        let arguments = item.arguments.unwrap_or_default();
        drop(self.calls.insert(
            index,
            PendingFunctionCall {
                item_id,
                call_id,
                name,
                arguments,
                output_index: index,
                emitted: false,
            },
        ));
    }

    fn find_mut(
        &mut self,
        output_index: Option<u32>,
        item_id: Option<&str>,
    ) -> Option<&mut PendingFunctionCall> {
        if let Some(index) = output_index
            && self.calls.contains_key(&index)
        {
            return self.calls.get_mut(&index);
        }
        if let Some(target_id) = item_id {
            return self
                .calls
                .values_mut()
                .find(|entry| entry.item_id == target_id);
        }
        None
    }

    pub(crate) fn append_delta(
        &mut self,
        output_index: Option<u32>,
        item_id: Option<&str>,
        delta: &str,
    ) {
        if let Some(call) = self.find_mut(output_index, item_id) {
            call.arguments.push_str(delta);
        }
    }

    pub(crate) fn finalize_by_id(
        &mut self,
        output_index: Option<u32>,
        item_id: Option<&str>,
        final_arguments: Option<&str>,
        events: &mut Vec<StreamEvent>,
    ) -> Option<LlmError> {
        let call = self.find_mut(output_index, item_id)?;
        if call.emitted {
            return None;
        }
        if let Some(raw) = final_arguments
            && call.arguments.is_empty()
        {
            raw.clone_into(&mut call.arguments);
        }
        let call_id = call.call_id.clone();
        let name = call.name.clone();
        let raw_args = call.arguments.clone();
        let position = call.output_index;
        call.emitted = true;
        self.emit_validated(call_id, name, raw_args, position, events)
    }

    pub(crate) fn finalize_item(
        &mut self,
        output_index: Option<u32>,
        item: ResponsesOutputItem,
        events: &mut Vec<StreamEvent>,
    ) -> Option<LlmError> {
        if let Some(existing) = self.find_mut(output_index, item.id.as_deref()) {
            if existing.emitted {
                return None;
            }
            if let Some(raw) = item.arguments
                && existing.arguments.is_empty()
            {
                existing.arguments = raw;
            }
            let call_id = existing.call_id.clone();
            let name = existing.name.clone();
            let raw_args = existing.arguments.clone();
            let position = existing.output_index;
            existing.emitted = true;
            return self.emit_validated(call_id, name, raw_args, position, events);
        }
        let position = output_index.unwrap_or(0);
        let call_id = item.call_id.or(item.id).unwrap_or_default();
        let name = item.name.unwrap_or_default();
        let raw_args = item.arguments.unwrap_or_default();
        self.emit_validated(call_id, name, raw_args, position, events)
    }

    pub(crate) fn flush_remaining(&mut self, events: &mut Vec<StreamEvent>) -> Option<LlmError> {
        let pending: Vec<(String, String, String, u32)> = self
            .calls
            .values_mut()
            .filter(|call| !call.emitted)
            .map(|call| {
                call.emitted = true;
                (
                    call.call_id.clone(),
                    call.name.clone(),
                    call.arguments.clone(),
                    call.output_index,
                )
            })
            .collect();
        for (call_id, name, raw_args, position) in pending {
            if let Some(err) = self.emit_validated(call_id, name, raw_args, position, events) {
                return Some(err);
            }
        }
        None
    }

    fn emit_validated(
        &mut self,
        call_id: String,
        name: String,
        raw_arguments: String,
        output_position: u32,
        events: &mut Vec<StreamEvent>,
    ) -> Option<LlmError> {
        match validate_tool_arguments(&call_id, &name, &raw_arguments) {
            Ok(arguments) => {
                self.emitted_any = true;
                events.push(StreamEvent::ToolCall {
                    call_id,
                    name,
                    arguments,
                    output_position: Some(output_position),
                });
                None
            }
            Err(err) => {
                let reason = err.to_string();
                events.push(StreamEvent::ToolCallError {
                    call_id,
                    name,
                    raw_arguments,
                    reason,
                });
                Some(err)
            }
        }
    }
}
