// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::llm::{
    CapabilityFeature, CapabilitySource, CatalogModelMetadata, Modality, ModelCapabilities,
    ModelPricing, ProviderInstanceId, ProviderKind, ReasoningOrigin, RequestKind, RequestUsage,
    WireFormat,
};
use beamshift_core::ledger::Role;
use beamshift_core::llm::{
    NewProviderInstance, NormalizedBaseUrl, ProviderInstanceConfig, ProviderInstanceStore,
};
use beamshift_ledger::projection::{ContentPart, ReasoningPart, ReasoningPartInput};
use beamshift_store::SqliteStore;
use serde::{Deserialize, Serialize};

use crate::model_execution::types::{
    NativeFinishReason, NativeStreamEvent, NativeToolCall, NativeTurnError, NativeTurnRequest,
};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct WirePart {
    pub(super) kind: String,
    pub(super) text: Option<String>,
    pub(super) call_id: Option<String>,
    pub(super) name: Option<String>,
    pub(super) input: Option<String>,
    pub(super) is_error: Option<bool>,
    pub(super) media_type: Option<String>,
    pub(super) modality: Option<String>,
    pub(super) reasoning_origin_provider: Option<String>,
    pub(super) reasoning_origin_model: Option<String>,
    pub(super) reasoning_encrypted: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct WireMessage {
    pub(super) role: String,
    pub(super) parts: Vec<WirePart>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct RecordedHttpRequest {
    pub(super) provider_instance_id: String,
    pub(super) model_id: String,
    pub(super) wire_format: String,
    pub(super) request_kind: String,
    pub(super) system_prefix: Vec<String>,
    pub(super) messages: Vec<WireMessage>,
    pub(super) tool_names: Vec<String>,
    pub(super) tool_choice: Option<String>,
    pub(super) structured_output_name: Option<String>,
}

impl RecordedHttpRequest {
    pub(super) fn image_count(&self) -> usize {
        self.messages
            .iter()
            .flat_map(|msg| msg.parts.iter())
            .filter(|part| part.kind == "inline_media" && part.modality.as_deref() == Some("image"))
            .count()
    }

    pub(super) fn reasoning_parts(&self) -> Vec<&WirePart> {
        self.messages
            .iter()
            .flat_map(|msg| msg.parts.iter())
            .filter(|part| part.kind == "reasoning")
            .collect()
    }

    pub(super) fn tool_result_call_ids(&self) -> Vec<String> {
        self.messages
            .iter()
            .flat_map(|msg| msg.parts.iter())
            .filter(|part| part.kind == "tool_result")
            .filter_map(|part| part.call_id.clone())
            .collect()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum MockWireEvent {
    ResponseStarted {
        response_id: Option<String>,
    },
    Thinking {
        stream_id: String,
        provider: String,
        model: String,
        text: String,
        encrypted: Option<String>,
        output_position: Option<u32>,
    },
    Text {
        stream_id: String,
        content: String,
        output_position: Option<u32>,
    },
    ToolCall {
        stream_id: String,
        call_id: String,
        name: String,
        input: String,
        output_position: Option<u32>,
    },
    Usage {
        input_tokens: u64,
        output_tokens: u64,
    },
    DetailedUsage {
        input_tokens: u64,
        output_tokens: u64,
        history_characters: Option<u64>,
        price_version: Option<String>,
        reported_cost_currency: Option<String>,
        reported_cost_picos: Option<i64>,
    },
    Finish {
        response_id: Option<String>,
    },
    StreamError {
        error: MockWireError,
    },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(super) enum MockWireError {
    ReasoningRefused {
        provider: String,
        model: String,
        message: String,
    },
    TooManyImages {
        limit: Option<u32>,
        message: String,
    },
    ContextOverflow {
        message: String,
    },
    Auth {
        message: String,
    },
    ClientError {
        status_code: u16,
        message: String,
    },
}

pub(super) fn encode_request(req: &NativeTurnRequest) -> RecordedHttpRequest {
    let messages = req
        .messages
        .iter()
        .map(|msg| WireMessage {
            role: match msg.role {
                Role::System => String::from("system"),
                Role::User => String::from("user"),
                Role::Assistant => String::from("assistant"),
                Role::Tool => String::from("tool"),
            },
            parts: msg.parts.iter().map(encode_part).collect(),
        })
        .collect();
    RecordedHttpRequest {
        provider_instance_id: req.provider_instance_id.as_str().to_owned(),
        model_id: req.model_id.clone(),
        wire_format: req.wire_format.as_str().to_owned(),
        request_kind: req.request_kind.as_str().to_owned(),
        system_prefix: req.system_prefix.clone(),
        messages,
        tool_names: req.tools.iter().map(|t| t.name.clone()).collect(),
        tool_choice: req.tool_choice.map(|c| c.as_str().to_owned()),
        structured_output_name: req.structured_output.as_ref().map(|s| s.name.clone()),
    }
}

fn encode_part(part: &ContentPart) -> WirePart {
    let mut base = WirePart {
        kind: String::new(),
        text: None,
        call_id: None,
        name: None,
        input: None,
        is_error: None,
        media_type: None,
        modality: None,
        reasoning_origin_provider: None,
        reasoning_origin_model: None,
        reasoning_encrypted: None,
    };
    match part {
        ContentPart::Text(text) => {
            base.kind = String::from("text");
            base.text = Some(text.clone());
        }
        ContentPart::ToolUse {
            call_id,
            name,
            input,
        } => {
            base.kind = String::from("tool_use");
            base.call_id = Some(call_id.clone());
            base.name = Some(name.clone());
            base.input = Some(input.clone());
        }
        ContentPart::ToolResult {
            call_id,
            content,
            is_error,
        } => {
            base.kind = String::from("tool_result");
            base.call_id = Some(call_id.clone());
            base.text = Some(content.clone());
            base.is_error = Some(*is_error);
        }
        ContentPart::MediaReference(reference) => {
            base.kind = String::from("media_reference");
            base.text = Some(reference.storage_name.clone());
            base.name = Some(reference.display_name.clone());
            base.media_type = Some(reference.media_type.clone());
            base.modality = Some(reference.modality.as_str().to_owned());
        }
        ContentPart::InlineMedia(inline) => {
            base.kind = String::from("inline_media");
            base.name.clone_from(&inline.display_name);
            base.media_type = Some(inline.media_type.clone());
            base.modality = Some(inline.modality.as_str().to_owned());
        }
        ContentPart::ReasoningPart(part) => {
            base.kind = String::from("reasoning");
            base.text = part.text().map(str::to_owned);
            base.reasoning_origin_provider = Some(part.origin().provider().to_owned());
            base.reasoning_origin_model = Some(part.origin().model().to_owned());
            base.reasoning_encrypted = part.encrypted().map(str::to_owned);
        }
    }
    base
}

pub(super) fn decode_wire_error(err: MockWireError) -> NativeTurnError {
    match err {
        MockWireError::ReasoningRefused {
            provider,
            model,
            message,
        } => match ReasoningOrigin::try_new(provider, model) {
            Ok(origin) => NativeTurnError::ReasoningRefused { origin, message },
            Err(origin_err) => NativeTurnError::ClientError {
                status_code: Some(400),
                message: format!("{message} ({origin_err})"),
            },
        },
        MockWireError::TooManyImages { limit, message } => NativeTurnError::TooManyImages {
            limit,
            origin: None,
            message,
        },
        MockWireError::ContextOverflow { message } => NativeTurnError::ContextOverflow { message },
        MockWireError::Auth { message } => NativeTurnError::Auth { message },
        MockWireError::ClientError {
            status_code,
            message,
        } => NativeTurnError::ClientError {
            status_code: Some(status_code),
            message,
        },
    }
}

fn decode_thinking_event(
    stream_id: String,
    provider: String,
    model: String,
    text: String,
    encrypted: Option<String>,
    output_position: Option<u32>,
) -> Result<Vec<NativeStreamEvent>, NativeTurnError> {
    let origin =
        ReasoningOrigin::try_new(provider, model).map_err(|e| NativeTurnError::ClientError {
            status_code: None,
            message: e.to_string(),
        })?;
    let part = ReasoningPart::try_new(ReasoningPartInput {
        origin: origin.clone(),
        id: None,
        text: (!text.is_empty()).then_some(text.clone()),
        summary: None,
        encrypted,
        signature: None,
        scheme: None,
        output_position,
    })
    .map_err(|e| NativeTurnError::ClientError {
        status_code: None,
        message: e.to_string(),
    })?;
    Ok(vec![
        NativeStreamEvent::ThinkingStart {
            stream_id: stream_id.clone(),
            origin,
            output_position,
        },
        NativeStreamEvent::ThinkingDelta {
            stream_id: stream_id.clone(),
            delta: text,
        },
        NativeStreamEvent::ThinkingEnd { stream_id, part },
    ])
}

fn decode_detailed_usage(
    input_tokens: u64,
    output_tokens: u64,
    history_characters: Option<u64>,
    price_version: Option<String>,
    reported_cost_currency: Option<String>,
    reported_cost_picos: Option<i64>,
) -> Result<Vec<NativeStreamEvent>, NativeTurnError> {
    let reported_cost = match (reported_cost_currency, reported_cost_picos) {
        (Some(raw_currency), Some(picos)) => {
            let currency = raw_currency
                .parse()
                .map_err(|err| NativeTurnError::ClientError {
                    status_code: None,
                    message: format!("invalid mock currency: {err}"),
                })?;
            Some(beamshift_contracts::llm::ReportedCost {
                currency,
                amount: beamshift_contracts::llm::MoneyAmount::from_picos(i128::from(picos)),
            })
        }
        _ => None,
    };
    Ok(vec![NativeStreamEvent::Usage(RequestUsage {
        input_tokens,
        output_tokens,
        history_characters,
        price_version,
        reported_cost,
        ..RequestUsage::default()
    })])
}

pub(super) fn decode_wire_event(
    event: MockWireEvent,
) -> Result<Vec<NativeStreamEvent>, NativeTurnError> {
    match event {
        MockWireEvent::ResponseStarted { response_id } => {
            Ok(vec![NativeStreamEvent::ResponseStarted { response_id }])
        }
        MockWireEvent::Thinking {
            stream_id,
            provider,
            model,
            text,
            encrypted,
            output_position,
        } => decode_thinking_event(stream_id, provider, model, text, encrypted, output_position),
        MockWireEvent::Text {
            stream_id,
            content,
            output_position,
        } => Ok(vec![
            NativeStreamEvent::TextStart {
                stream_id: stream_id.clone(),
                output_position,
            },
            NativeStreamEvent::TextDelta {
                stream_id: stream_id.clone(),
                delta: content.clone(),
            },
            NativeStreamEvent::TextEnd {
                stream_id,
                content,
                output_position,
            },
        ]),
        MockWireEvent::ToolCall {
            stream_id,
            call_id,
            name,
            input,
            output_position,
        } => Ok(vec![
            NativeStreamEvent::ToolCallStart {
                stream_id: stream_id.clone(),
                call_id: call_id.clone(),
                name: name.clone(),
                output_position,
            },
            NativeStreamEvent::ToolCallDelta {
                stream_id: stream_id.clone(),
                call_id: call_id.clone(),
                delta: input.clone(),
            },
            NativeStreamEvent::ToolCallEnd {
                stream_id,
                call: NativeToolCall {
                    call_id,
                    name,
                    input,
                    output_position,
                },
            },
        ]),
        MockWireEvent::Usage {
            input_tokens,
            output_tokens,
        } => Ok(vec![NativeStreamEvent::Usage(RequestUsage {
            input_tokens,
            output_tokens,
            ..RequestUsage::default()
        })]),
        MockWireEvent::DetailedUsage {
            input_tokens,
            output_tokens,
            history_characters,
            price_version,
            reported_cost_currency,
            reported_cost_picos,
        } => decode_detailed_usage(
            input_tokens,
            output_tokens,
            history_characters,
            price_version,
            reported_cost_currency,
            reported_cost_picos,
        ),
        MockWireEvent::Finish { response_id } => Ok(vec![NativeStreamEvent::Finish {
            response_id,
            finish_reason: NativeFinishReason::Stop,
        }]),
        MockWireEvent::StreamError { error } => Err(decode_wire_error(error)),
    }
}

pub(super) fn seed_provider_instance(
    store: &SqliteStore,
    id: &ProviderInstanceId,
    kind: ProviderKind,
    enabled: bool,
) -> Result<(), Box<dyn std::error::Error>> {
    let base_url = NormalizedBaseUrl::parse("http://127.0.0.1:18080/v1")?;
    let record = store.upsert_provider_instance(&NewProviderInstance {
        id: id.clone(),
        kind,
        display_name: id.as_str().to_owned(),
        enabled,
        config: ProviderInstanceConfig {
            base_url,
            custom_headers: Vec::new(),
            default_wire_format: None,
            declared_capabilities: None,
        },
        api_key: None,
    })?;
    assert_eq!(record.id, *id);
    Ok(())
}

pub(super) fn image_capabilities_metadata(pricing: Option<ModelPricing>) -> CatalogModelMetadata {
    let mut caps = ModelCapabilities::default();
    caps.input_modalities
        .extend([Modality::Text, Modality::Image]);
    caps.output_modalities.extend([Modality::Text]);
    caps.request_kinds.extend([RequestKind::Chat]);
    caps.supported_wire_formats
        .extend([WireFormat::ChatCompletions, WireFormat::Responses]);
    caps.set_feature(CapabilityFeature::ToolCalls, true);
    caps.set_feature(CapabilityFeature::Reasoning, true);
    caps.priced = pricing.is_some();
    CatalogModelMetadata {
        capability_source: CapabilitySource::Fetched,
        capabilities: caps,
        pricing,
    }
}
