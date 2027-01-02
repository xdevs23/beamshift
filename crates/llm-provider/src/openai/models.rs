// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;

use beamshift_contracts::llm::{
    CapabilitySource, CatalogModelMetadata, Modality, ModelCapabilities, RequestKind, WireFormat,
};
use serde::Deserialize;

use crate::error::{LlmError, ProtocolErrorDetail};
use crate::types::{DiscoveredModel, ModelMetadataEnricher, RawModelEntry};

#[derive(Debug, Deserialize)]
struct ModelsListEnvelope {
    data: Vec<Box<serde_json::value::RawValue>>,
}

#[derive(Debug, Deserialize)]
struct BasicModelFields {
    id: String,
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    owned_by: Option<String>,
    #[serde(default)]
    created: Option<i64>,
}

pub fn parse_models_response(
    body: &[u8],
    enricher: &dyn ModelMetadataEnricher,
    default_wire_format: Option<WireFormat>,
) -> Result<Vec<DiscoveredModel>, LlmError> {
    let envelope: ModelsListEnvelope =
        serde_json::from_slice(body).map_err(|err| LlmError::ProtocolError {
            operation: "parse_models_response",
            detail: ProtocolErrorDetail::InvalidJson(err),
        })?;

    let mut discovered = Vec::with_capacity(envelope.data.len());
    for raw_item in envelope.data {
        let raw_json = raw_item.get().to_owned();
        let basic: BasicModelFields =
            serde_json::from_str(&raw_json).map_err(|err| LlmError::ProtocolError {
                operation: "parse_model_entry",
                detail: ProtocolErrorDetail::InvalidJson(err),
            })?;
        if basic.id.trim().is_empty() {
            continue;
        }
        let raw_entry = RawModelEntry::new(
            basic.id.clone(),
            basic.owned_by.clone(),
            basic.created,
            raw_json,
        );
        let mut model = DiscoveredModel {
            id: basic.id,
            display_name: basic.name,
            owned_by: basic.owned_by,
            created: basic.created,
            metadata: baseline_openai_metadata(default_wire_format),
            reasoning: None,
        };
        enricher.enrich(&raw_entry, &mut model);
        discovered.push(model);
    }

    discovered.sort_by(|left, right| left.id.cmp(&right.id));
    Ok(discovered)
}

fn baseline_openai_metadata(default_wire_format: Option<WireFormat>) -> CatalogModelMetadata {
    let input_modalities = BTreeSet::from([Modality::Text]);
    let output_modalities = BTreeSet::from([Modality::Text]);
    let request_kinds = BTreeSet::from([RequestKind::Chat]);
    let mut supported_wire_formats = BTreeSet::from([WireFormat::ChatCompletions]);
    if let Some(wire) = default_wire_format {
        supported_wire_formats.extend([wire]);
    }
    CatalogModelMetadata {
        capability_source: CapabilitySource::Inferred,
        capabilities: ModelCapabilities {
            input_modalities,
            output_modalities,
            request_kinds,
            supported_wire_formats,
            ..ModelCapabilities::default()
        },
        pricing: None,
    }
}
