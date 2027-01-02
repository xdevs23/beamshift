// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeMap, BTreeSet, HashSet};

use beamshift_contracts::llm::RequestUsage;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::error_classify::StringOrInt;
use crate::openai::{
    MAX_TOOL_CALL_TOTAL_BYTES, MAX_TOOL_CALLS_PER_STREAM, validate_tool_arguments,
};
use crate::openrouter::pricing::parse_reported_usd_cost_raw;
use crate::types::StreamEvent;

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesEventEnvelope {
    #[serde(rename = "type")]
    pub event_type: Option<String>,
    pub delta: Option<String>,
    pub refusal: Option<String>,
    pub arguments: Option<String>,
    pub item_id: Option<String>,
    pub output_index: Option<u32>,
    pub item: Option<ResponsesOutputItem>,
    pub response: Option<ResponsesResponseObject>,
    pub error: Option<ResponsesErrorObject>,
    pub code: Option<StringOrInt>,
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
    pub code: Option<StringOrInt>,
    #[serde(rename = "type")]
    pub error_type: Option<String>,
    pub message: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesUsage {
    pub input_tokens: Option<u64>,
    pub output_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub input_tokens_details: Option<ResponsesInputDetails>,
    pub output_tokens_details: Option<ResponsesOutputDetails>,
    pub cost: Option<Box<RawValue>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesInputDetails {
    #[serde(rename = "cached_tokens")]
    pub cached: Option<u64>,
    #[serde(rename = "cache_write_tokens")]
    pub cache_write: Option<u64>,
    #[serde(rename = "audio_tokens")]
    pub audio: Option<u64>,
    #[serde(rename = "image_tokens")]
    pub image: Option<u64>,
    #[serde(rename = "cached_audio_tokens")]
    pub cached_audio: Option<u64>,
    #[serde(rename = "cached_image_tokens")]
    pub cached_image: Option<u64>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ResponsesOutputDetails {
    pub reasoning_tokens: Option<u64>,
    pub audio_tokens: Option<u64>,
}

#[must_use]
pub(crate) fn convert_responses_usage(raw: &ResponsesUsage) -> RequestUsage {
    let input_details = raw.input_tokens_details.as_ref();
    let output_details = raw.output_tokens_details.as_ref();
    RequestUsage {
        input_tokens: raw.input_tokens.unwrap_or(0),
        output_tokens: raw.output_tokens.unwrap_or(0),
        reasoning_tokens: output_details.and_then(|d| d.reasoning_tokens),
        cached_input: input_details.and_then(|d| d.cached),
        cache_write: raw
            .cache_creation_input_tokens
            .or_else(|| input_details.and_then(|d| d.cache_write)),
        audio_input: input_details.and_then(|d| d.audio),
        image_input: input_details.and_then(|d| d.image),
        cached_audio_input: input_details.and_then(|d| d.cached_audio),
        cached_image_input: input_details.and_then(|d| d.cached_image),
        audio_output: output_details.and_then(|d| d.audio_tokens),
        reported_cost: parse_reported_usd_cost_raw(raw.cost.as_deref()),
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
}

#[derive(Debug, Default)]
pub(crate) struct FunctionCallAccumulator {
    calls: BTreeMap<u32, PendingFunctionCall>,
    finalized_indices: BTreeSet<u32>,
    finalized_item_ids: HashSet<String>,
    total_calls_seen: usize,
    total_bytes: usize,
    next_fallback_index: u32,
    emitted_any: bool,
}

impl FunctionCallAccumulator {
    #[must_use]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub(crate) const fn emitted_any(&self) -> bool {
        self.emitted_any
    }

    fn is_finalized(&self, output_index: Option<u32>, item_id: Option<&str>) -> bool {
        if let Some(index) = output_index
            && self.finalized_indices.contains(&index)
        {
            return true;
        }
        if let Some(id) = item_id
            && !id.is_empty()
            && self.finalized_item_ids.contains(id)
        {
            return true;
        }
        false
    }

    fn record_finalized(&mut self, output_index: u32, item_id: &str) {
        self.finalized_indices.extend([output_index]);
        if !item_id.is_empty() {
            self.finalized_item_ids.extend([item_id.to_owned()]);
        }
    }

    fn charge_new_call(&mut self) -> Result<(), LlmError> {
        let next = self.total_calls_seen.saturating_add(1);
        if next > MAX_TOOL_CALLS_PER_STREAM {
            return Err(LlmError::ProtocolError {
                operation: "accumulate_responses_tool_calls",
                detail: ProtocolErrorDetail::TooManyToolCalls {
                    limit: MAX_TOOL_CALLS_PER_STREAM,
                },
            });
        }
        self.total_calls_seen = next;
        Ok(())
    }

    fn charge_bytes(&mut self, additional: usize) -> Result<(), LlmError> {
        let next = self.total_bytes.saturating_add(additional);
        if next > MAX_TOOL_CALL_TOTAL_BYTES {
            return Err(LlmError::ProtocolError {
                operation: "accumulate_responses_tool_calls",
                detail: ProtocolErrorDetail::ToolCallBufferOverflow {
                    limit_bytes: MAX_TOOL_CALL_TOTAL_BYTES,
                },
            });
        }
        self.total_bytes = next;
        Ok(())
    }

    fn allocate_fallback_index(&mut self) -> u32 {
        while self.calls.contains_key(&self.next_fallback_index)
            || self.finalized_indices.contains(&self.next_fallback_index)
        {
            self.next_fallback_index = self.next_fallback_index.saturating_add(1);
        }
        let assigned = self.next_fallback_index;
        self.next_fallback_index = self.next_fallback_index.saturating_add(1);
        assigned
    }

    pub(crate) fn register(
        &mut self,
        output_index: Option<u32>,
        item: ResponsesOutputItem,
    ) -> Result<(), LlmError> {
        let index = output_index.unwrap_or_else(|| self.allocate_fallback_index());
        if !self.calls.contains_key(&index) {
            self.charge_new_call()?;
        }
        let item_id = item.id.unwrap_or_default();
        let call_id = item.call_id.unwrap_or_else(|| item_id.clone());
        let name = item.name.unwrap_or_default();
        let arguments = item.arguments.unwrap_or_default();
        let byte_cost = item_id
            .len()
            .saturating_add(call_id.len())
            .saturating_add(name.len())
            .saturating_add(arguments.len());
        self.charge_bytes(byte_cost)?;
        drop(self.calls.insert(
            index,
            PendingFunctionCall {
                item_id,
                call_id,
                name,
                arguments,
                output_index: index,
            },
        ));
        Ok(())
    }

    fn find_key(&self, output_index: Option<u32>, item_id: Option<&str>) -> Option<u32> {
        if let Some(index) = output_index
            && self.calls.contains_key(&index)
        {
            return Some(index);
        }
        if let Some(target_id) = item_id
            && !target_id.is_empty()
        {
            return self
                .calls
                .iter()
                .find(|(_, entry)| entry.item_id == target_id)
                .map(|(&index, _)| index);
        }
        None
    }

    pub(crate) fn append_delta(
        &mut self,
        output_index: Option<u32>,
        item_id: Option<&str>,
        delta: &str,
    ) -> Result<(), LlmError> {
        let Some(key) = self.find_key(output_index, item_id) else {
            return Ok(());
        };
        self.charge_bytes(delta.len())?;
        if let Some(call) = self.calls.get_mut(&key) {
            call.arguments.push_str(delta);
        }
        Ok(())
    }

    pub(crate) fn finalize_by_id(
        &mut self,
        output_index: Option<u32>,
        item_id: Option<&str>,
        final_arguments: Option<&str>,
        events: &mut Vec<StreamEvent>,
    ) -> Result<Option<LlmError>, LlmError> {
        if self.is_finalized(output_index, item_id) {
            return Ok(None);
        }
        let Some(key) = self.find_key(output_index, item_id) else {
            return Ok(None);
        };
        let Some(mut call) = self.calls.remove(&key) else {
            return Ok(None);
        };
        if let Some(raw) = final_arguments
            && call.arguments.is_empty()
        {
            self.charge_bytes(raw.len())?;
            raw.clone_into(&mut call.arguments);
        }
        self.record_finalized(call.output_index, &call.item_id);
        Ok(self.emit_validated(
            call.call_id,
            call.name,
            call.arguments,
            call.output_index,
            events,
        ))
    }

    pub(crate) fn finalize_item(
        &mut self,
        output_index: Option<u32>,
        item: ResponsesOutputItem,
        events: &mut Vec<StreamEvent>,
    ) -> Result<Option<LlmError>, LlmError> {
        if self.is_finalized(output_index, item.id.as_deref()) {
            return Ok(None);
        }
        if let Some(key) = self.find_key(output_index, item.id.as_deref())
            && let Some(mut existing) = self.calls.remove(&key)
        {
            if let Some(raw) = item.arguments
                && existing.arguments.is_empty()
            {
                self.charge_bytes(raw.len())?;
                existing.arguments = raw;
            }
            self.record_finalized(existing.output_index, &existing.item_id);
            return Ok(self.emit_validated(
                existing.call_id,
                existing.name,
                existing.arguments,
                existing.output_index,
                events,
            ));
        }

        self.charge_new_call()?;
        let position = output_index.unwrap_or_else(|| self.allocate_fallback_index());
        let item_id = item.id.unwrap_or_default();
        let call_id = item.call_id.unwrap_or_else(|| item_id.clone());
        let name = item.name.unwrap_or_default();
        let raw_args = item.arguments.unwrap_or_default();
        let byte_cost = item_id
            .len()
            .saturating_add(call_id.len())
            .saturating_add(name.len())
            .saturating_add(raw_args.len());
        self.charge_bytes(byte_cost)?;
        self.record_finalized(position, &item_id);
        Ok(self.emit_validated(call_id, name, raw_args, position, events))
    }

    pub(crate) fn flush_remaining(&mut self, events: &mut Vec<StreamEvent>) -> Option<LlmError> {
        let pending = std::mem::take(&mut self.calls);
        let mut first_error = None;
        for (_, call) in pending {
            self.record_finalized(call.output_index, &call.item_id);
            if let Some(err) = self.emit_validated(
                call.call_id,
                call.name,
                call.arguments,
                call.output_index,
                events,
            ) && first_error.is_none()
            {
                first_error = Some(err);
            }
        }
        first_error
    }

    pub(crate) fn flush_incomplete(&mut self, events: &mut Vec<StreamEvent>) {
        let pending = std::mem::take(&mut self.calls);
        for (_, call) in pending {
            self.record_finalized(call.output_index, &call.item_id);
            events.push(StreamEvent::ToolCallError {
                call_id: call.call_id,
                name: call.name,
                raw_arguments: call.arguments,
                reason: String::from("tool call arguments truncated before completion"),
            });
        }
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
