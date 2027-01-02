// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{ReasoningOrigin, WireFormat};
use bytes::Bytes;
use http::Method;

use crate::error::LlmError;
use crate::error_classify::classify_http_error;
use crate::http_client::HttpRequestParams;
use crate::openai::chat_render::render_chat_completions_non_streaming_json;
use crate::openai::non_streaming_parse::{
    ResponseParseContext, parse_chat_completion_response_with_context,
};
use crate::openai::non_streaming_responses_parse::parse_responses_response_with_context;
use crate::openai::responses_render::render_responses_non_streaming_json;
use crate::openai::{extract_active_reasoning_origin, validate_llm_request};
use crate::provider::ProviderWire;
use crate::refusals::{AppliedRefusals, LearnedRefusalFlag, quirk_applies_to_request};
use crate::types::LlmRequest;

pub use crate::openai::non_streaming_parse::{
    CompletedToolCall, CompletionResponse, ToolCallErrorRecord, parse_chat_completion_response,
};
pub use crate::openai::non_streaming_responses_parse::parse_responses_response;

pub(crate) async fn execute_non_streaming_completion(
    wire: &ProviderWire,
    request: LlmRequest,
) -> Result<CompletionResponse, LlmError> {
    validate_llm_request(&request)?;
    let category = request.request_kind.health_category();
    let reasoning_origin = extract_active_reasoning_origin(&request.history);
    let in_flight_guard = wire.health().acquire_in_flight();

    let mut local_flags = AppliedRefusals::default();
    let max_attempts = LearnedRefusalFlag::ALL.len() + 1;
    let outcome = 'attempt: {
        for _ in 0..max_attempts {
            let applied = wire
                .learned_refusals()
                .snapshot(&wire.config().instance_id, &request.model)
                .union(&local_flags);
            match execute_single_completion_attempt(
                wire,
                &request,
                &applied,
                reasoning_origin.as_ref(),
            )
            .await
            {
                Ok(parsed) => break 'attempt Ok(parsed),
                Err(err) => {
                    if let Some(flag) = err.wire_quirk_flag()
                        && !applied.contains(flag)
                        && quirk_applies_to_request(flag, &request, false)
                    {
                        let newly_learned = wire.learned_refusals().learn(
                            &wire.config().instance_id,
                            &request.model,
                            flag,
                        );
                        tracing::debug!(
                            flag = %flag,
                            newly_learned,
                            "learned non-streaming wire quirk before retry"
                        );
                        local_flags = local_flags.with_flag(flag);
                        continue;
                    }
                    break 'attempt Err(err);
                }
            }
        }
        let applied = wire
            .learned_refusals()
            .snapshot(&wire.config().instance_id, &request.model)
            .union(&local_flags);
        execute_single_completion_attempt(wire, &request, &applied, reasoning_origin.as_ref()).await
    };

    match outcome {
        Ok(parsed) => {
            wire.health()
                .record_success(&wire.config().instance_id, category);
            drop(in_flight_guard);
            Ok(parsed)
        }
        Err(err) => {
            wire.health()
                .record_error(&wire.config().instance_id, category, &err);
            drop(in_flight_guard);
            Err(err)
        }
    }
}

async fn execute_single_completion_attempt(
    wire: &ProviderWire,
    request: &LlmRequest,
    applied: &AppliedRefusals,
    reasoning_origin: Option<&ReasoningOrigin>,
) -> Result<CompletionResponse, LlmError> {
    let (endpoint, payload) = match request.wire_format {
        WireFormat::ChatCompletions => (
            "/chat/completions",
            render_chat_completions_non_streaming_json(request, applied)?,
        ),
        WireFormat::Responses => (
            "/responses",
            render_responses_non_streaming_json(request, applied)?,
        ),
        WireFormat::Decisions => {
            return Err(LlmError::UnsupportedWireFormat {
                wire_format: request.wire_format,
                request_kind: request.request_kind,
            });
        }
    };

    let mut response = wire
        .http()
        .send(HttpRequestParams {
            method: Method::POST,
            base_url: &wire.config().base_url,
            endpoint_path: endpoint,
            api_key: wire.config().api_key.as_ref(),
            custom_headers: &wire.config().custom_headers,
            accept: "application/json",
            body: Some(Bytes::from(payload)),
            cancellation: request.cancellation.clone(),
        })
        .await?;

    if !response.status.is_success() {
        let error_body = response
            .stream
            .read_prefix_bounded(wire.http().config().max_error_body_bytes)
            .await?;
        return Err(classify_http_error(
            response.status.as_u16(),
            &response.headers,
            &error_body,
            &request.model,
            &wire.config().instance_id,
            reasoning_origin,
            wire.config().api_key.as_ref(),
        ));
    }

    let body = response
        .stream
        .read_bounded(wire.http().config().max_response_bytes)
        .await?;

    let ctx = ResponseParseContext {
        model: &request.model,
        instance_id: &wire.config().instance_id,
        reasoning_origin,
        api_key: wire.config().api_key.as_ref(),
    };
    match request.wire_format {
        WireFormat::ChatCompletions => {
            parse_chat_completion_response_with_context(&body, Some(&ctx))
        }
        WireFormat::Responses => parse_responses_response_with_context(&body, Some(&ctx)),
        WireFormat::Decisions => Err(LlmError::UnsupportedWireFormat {
            wire_format: request.wire_format,
            request_kind: request.request_kind,
        }),
    }
}
