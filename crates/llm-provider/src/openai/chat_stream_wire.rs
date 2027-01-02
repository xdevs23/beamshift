// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::RequestUsage;
use serde::Deserialize;
use serde_json::value::RawValue;

use crate::error_classify::StringOrInt;
use crate::openrouter::pricing::parse_reported_usd_cost_raw;

#[derive(Debug, Deserialize)]
pub(crate) struct ChatStreamChunk {
    pub id: Option<String>,
    pub choices: Option<Vec<ChatStreamChoice>>,
    pub usage: Option<ChatStreamUsage>,
    pub error: Option<ChatInlineError>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChatInlineError {
    pub message: Option<String>,
    pub code: Option<StringOrInt>,
    #[serde(rename = "type")]
    pub error_type: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChatStreamChoice {
    pub delta: Option<ChatStreamDelta>,
    pub finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChatStreamDelta {
    pub content: Option<String>,
    pub refusal: Option<String>,
    pub reasoning_content: Option<String>,
    pub reasoning: Option<String>,
    pub reasoning_details: Option<Vec<ChatReasoningDetailDelta>>,
    pub tool_calls: Option<Vec<ChatDeltaToolCall>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChatReasoningDetailDelta {
    pub id: Option<String>,
    pub text: Option<String>,
    pub summary: Option<String>,
    pub data: Option<String>,
    pub signature: Option<String>,
    pub format: Option<String>,
    pub index: Option<u32>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChatDeltaToolCall {
    pub index: Option<u32>,
    pub id: Option<String>,
    pub function: Option<ChatDeltaFunction>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChatDeltaFunction {
    pub name: Option<String>,
    pub arguments: Option<String>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct ChatStreamUsage {
    pub prompt_tokens: Option<u64>,
    pub completion_tokens: Option<u64>,
    pub cache_creation_input_tokens: Option<u64>,
    pub prompt_tokens_details: Option<PromptTokensDetails>,
    pub completion_tokens_details: Option<CompletionTokensDetails>,
    pub cost: Option<Box<RawValue>>,
}

#[derive(Debug, Deserialize)]
pub(crate) struct PromptTokensDetails {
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
pub(crate) struct CompletionTokensDetails {
    pub reasoning_tokens: Option<u64>,
    pub audio_tokens: Option<u64>,
}

#[must_use]
pub(crate) fn convert_chat_usage(raw: &ChatStreamUsage) -> RequestUsage {
    let prompt_details = raw.prompt_tokens_details.as_ref();
    let completion_details = raw.completion_tokens_details.as_ref();
    RequestUsage {
        input_tokens: raw.prompt_tokens.unwrap_or(0),
        output_tokens: raw.completion_tokens.unwrap_or(0),
        reasoning_tokens: completion_details.and_then(|d| d.reasoning_tokens),
        cached_input: prompt_details.and_then(|d| d.cached),
        cache_write: raw
            .cache_creation_input_tokens
            .or_else(|| prompt_details.and_then(|d| d.cache_write)),
        audio_input: prompt_details.and_then(|d| d.audio),
        image_input: prompt_details.and_then(|d| d.image),
        cached_audio_input: prompt_details.and_then(|d| d.cached_audio),
        cached_image_input: prompt_details.and_then(|d| d.cached_image),
        audio_output: completion_details.and_then(|d| d.audio_tokens),
        reported_cost: parse_reported_usd_cost_raw(raw.cost.as_deref()),
        ..RequestUsage::default()
    }
}
