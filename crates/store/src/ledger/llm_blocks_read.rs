// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap};
use std::str::FromStr;

use beamshift_core::ledger::{BlockPayload, ConversationId, ModelCapabilityBlock};
use beamshift_core::llm::{
    CapabilityFeature, CapabilitySource, CapabilitySources, LearnedCapabilityLimits,
    MessageTextLimit, Modality, ModelCapabilities, ModelSpecialization, ProviderInstanceId,
    RequestKind, TextUnit, WireFormat,
};
use rusqlite::{Connection, Row, params};

use crate::StoreError;
use crate::ledger::LedgerError;
use crate::ledger::rows::query_rows;

type StoredContent = (i64, BlockPayload);
type KeyValueMap = HashMap<i64, Vec<(String, String)>>;

fn opt_i64_u64(column: &'static str, value: Option<i64>) -> Result<Option<u64>, StoreError> {
    value
        .map(|raw| {
            u64::try_from(raw).map_err(|_| {
                LedgerError::InvalidStoredValue {
                    column,
                    raw: raw.to_string(),
                }
                .into()
            })
        })
        .transpose()
}

fn opt_i64_u32(column: &'static str, value: Option<i64>) -> Result<Option<u32>, StoreError> {
    value
        .map(|raw| {
            u32::try_from(raw).map_err(|_| {
                LedgerError::InvalidStoredValue {
                    column,
                    raw: raw.to_string(),
                }
                .into()
            })
        })
        .transpose()
}

fn decode_text_limit(
    column: &'static str,
    val: Option<i64>,
    unit_raw: Option<String>,
) -> Result<Option<MessageTextLimit>, StoreError> {
    match (val, unit_raw) {
        (Some(raw_val), Some(raw_unit)) => {
            let value = opt_i64_u64(column, Some(raw_val))?.unwrap_or(0);
            let unit =
                TextUnit::from_str(&raw_unit).map_err(|_| LedgerError::InvalidStoredValue {
                    column,
                    raw: raw_unit,
                })?;
            Ok(Some(MessageTextLimit { value, unit }))
        }
        (None, None) => Ok(None),
        _ => Err(LedgerError::InvalidStoredValue {
            column,
            raw: String::from("mismatched text limit value/unit"),
        }
        .into()),
    }
}

fn read_feature_set(
    row: &Row<'_>,
    start_col: usize,
) -> rusqlite::Result<BTreeSet<CapabilityFeature>> {
    let mut set = BTreeSet::new();
    let pairs = [
        (start_col, CapabilityFeature::ToolCalls),
        (start_col + 1, CapabilityFeature::StructuredOutput),
        (start_col + 2, CapabilityFeature::Reasoning),
        (start_col + 3, CapabilityFeature::NativePdf),
        (start_col + 4, CapabilityFeature::PromptCaching),
    ];
    for (col, feature) in pairs {
        if row.get::<_, bool>(col)? {
            let _inserted: bool = set.insert(feature);
        }
    }
    Ok(set)
}

struct RawCapabilityRow {
    block_id: i64,
    provider_instance_id: Option<String>,
    model_id: String,
    wire_format: String,
    features: BTreeSet<CapabilityFeature>,
    priced: bool,
    context_window: Option<i64>,
    max_output_tokens: Option<i64>,
    max_images_per_request: Option<i64>,
    max_images_and_documents_per_request: Option<i64>,
    max_image_bytes: Option<i64>,
    max_pdf_bytes: Option<i64>,
    max_pdf_pages: Option<i64>,
    max_request_media_bytes: Option<i64>,
    max_message_text_value: Option<i64>,
    max_message_text_unit: Option<String>,
    learned_disabled_features: BTreeSet<CapabilityFeature>,
    learned_context_window: Option<i64>,
    learned_max_output_tokens: Option<i64>,
    learned_max_images_per_request: Option<i64>,
    learned_max_images_and_documents_per_request: Option<i64>,
    learned_max_image_bytes: Option<i64>,
    learned_max_pdf_bytes: Option<i64>,
    learned_max_pdf_pages: Option<i64>,
    learned_max_request_media_bytes: Option<i64>,
    learned_max_message_text_value: Option<i64>,
    learned_max_message_text_unit: Option<String>,
}

fn map_raw_capability_row(row: &Row<'_>) -> rusqlite::Result<RawCapabilityRow> {
    Ok(RawCapabilityRow {
        block_id: row.get(0)?,
        provider_instance_id: row.get(1)?,
        model_id: row.get(2)?,
        wire_format: row.get(3)?,
        features: read_feature_set(row, 4)?,
        priced: row.get(9)?,
        context_window: row.get(10)?,
        max_output_tokens: row.get(11)?,
        max_images_per_request: row.get(12)?,
        max_images_and_documents_per_request: row.get(13)?,
        max_image_bytes: row.get(14)?,
        max_pdf_bytes: row.get(15)?,
        max_pdf_pages: row.get(16)?,
        max_request_media_bytes: row.get(17)?,
        max_message_text_value: row.get(18)?,
        max_message_text_unit: row.get(19)?,
        learned_disabled_features: read_feature_set(row, 20)?,
        learned_context_window: row.get(25)?,
        learned_max_output_tokens: row.get(26)?,
        learned_max_images_per_request: row.get(27)?,
        learned_max_images_and_documents_per_request: row.get(28)?,
        learned_max_image_bytes: row.get(29)?,
        learned_max_pdf_bytes: row.get(30)?,
        learned_max_pdf_pages: row.get(31)?,
        learned_max_request_media_bytes: row.get(32)?,
        learned_max_message_text_value: row.get(33)?,
        learned_max_message_text_unit: row.get(34)?,
    })
}

fn apply_source_field(
    sources: &mut CapabilitySources,
    field: &str,
    src: CapabilitySource,
) -> Result<(), StoreError> {
    match field {
        "input_modalities" => sources.input_modalities = src,
        "output_modalities" => sources.output_modalities = src,
        "request_kinds" => sources.request_kinds = src,
        "supported_wire_formats" => sources.supported_wire_formats = src,
        "supports_tool_calls" => sources.supports_tool_calls = src,
        "supports_structured_output" => sources.supports_structured_output = src,
        "supports_reasoning" => sources.supports_reasoning = src,
        "supports_native_pdf" => sources.supports_native_pdf = src,
        "supports_prompt_caching" => sources.supports_prompt_caching = src,
        "priced" => sources.priced = src,
        "specializations" => sources.specializations = src,
        "context_window" => sources.context_window = Some(src),
        "max_output_tokens" => sources.max_output_tokens = Some(src),
        "max_images_per_request" => sources.max_images_per_request = Some(src),
        "max_images_and_documents_per_request" => {
            sources.max_images_and_documents_per_request = Some(src);
        }
        "max_image_bytes" => sources.max_image_bytes = Some(src),
        "max_pdf_bytes" => sources.max_pdf_bytes = Some(src),
        "max_pdf_pages" => sources.max_pdf_pages = Some(src),
        "max_request_media_bytes" => sources.max_request_media_bytes = Some(src),
        "max_message_text" => sources.max_message_text = Some(src),
        other => {
            return Err(LedgerError::InvalidStoredValue {
                column: "block_model_capability_sources.field_name",
                raw: other.to_owned(),
            }
            .into());
        }
    }
    Ok(())
}

fn apply_set_entry(
    caps: &mut ModelCapabilities,
    learned: &mut LearnedCapabilityLimits,
    set_kind: &str,
    value: &str,
) -> Result<(), StoreError> {
    match set_kind {
        "input_modality" => {
            let m = Modality::from_str(value).map_err(|_| LedgerError::InvalidStoredValue {
                column: "block_model_capability_sets.value",
                raw: value.to_owned(),
            })?;
            let _inserted: bool = caps.input_modalities.insert(m);
        }
        "output_modality" => {
            let m = Modality::from_str(value).map_err(|_| LedgerError::InvalidStoredValue {
                column: "block_model_capability_sets.value",
                raw: value.to_owned(),
            })?;
            let _inserted: bool = caps.output_modalities.insert(m);
        }
        "excluded_input_modality" => {
            let m = Modality::from_str(value).map_err(|_| LedgerError::InvalidStoredValue {
                column: "block_model_capability_sets.value",
                raw: value.to_owned(),
            })?;
            let _inserted: bool = learned.excluded_input_modalities.insert(m);
        }
        "excluded_output_modality" => {
            let m = Modality::from_str(value).map_err(|_| LedgerError::InvalidStoredValue {
                column: "block_model_capability_sets.value",
                raw: value.to_owned(),
            })?;
            let _inserted: bool = learned.excluded_output_modalities.insert(m);
        }
        "request_kind" => {
            let k = RequestKind::from_str(value).map_err(|_| LedgerError::InvalidStoredValue {
                column: "block_model_capability_sets.value",
                raw: value.to_owned(),
            })?;
            let _inserted: bool = caps.request_kinds.insert(k);
        }
        "wire_format" => {
            let f = WireFormat::from_str(value).map_err(|_| LedgerError::InvalidStoredValue {
                column: "block_model_capability_sets.value",
                raw: value.to_owned(),
            })?;
            let _inserted: bool = caps.supported_wire_formats.insert(f);
        }
        "specialization" => {
            let s = ModelSpecialization::from_str(value).map_err(|_| {
                LedgerError::InvalidStoredValue {
                    column: "block_model_capability_sets.value",
                    raw: value.to_owned(),
                }
            })?;
            let _inserted: bool = caps.specializations.insert(s);
        }
        other => {
            return Err(LedgerError::InvalidStoredValue {
                column: "block_model_capability_sets.set_kind",
                raw: other.to_owned(),
            }
            .into());
        }
    }
    Ok(())
}

fn query_kv_rows(
    connection: &Connection,
    operation: &'static str,
    sql: &str,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<KeyValueMap, StoreError> {
    let rows = query_rows(
        connection,
        operation,
        sql,
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        |row| {
            Ok((
                row.get::<_, i64>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
            ))
        },
    )?;
    let mut grouped: KeyValueMap = HashMap::new();
    for (block_id, key, val) in rows {
        grouped.entry(block_id).or_default().push((key, val));
    }
    Ok(grouped)
}

fn build_effective_capabilities(raw: &RawCapabilityRow) -> Result<ModelCapabilities, StoreError> {
    Ok(ModelCapabilities {
        features: raw.features.clone(),
        priced: raw.priced,
        context_window: opt_i64_u64("context_window", raw.context_window)?,
        max_output_tokens: opt_i64_u64("max_output_tokens", raw.max_output_tokens)?,
        max_images_per_request: opt_i64_u32("max_images_per_request", raw.max_images_per_request)?,
        max_images_and_documents_per_request: opt_i64_u32(
            "max_images_and_documents_per_request",
            raw.max_images_and_documents_per_request,
        )?,
        max_image_bytes: opt_i64_u64("max_image_bytes", raw.max_image_bytes)?,
        max_pdf_bytes: opt_i64_u64("max_pdf_bytes", raw.max_pdf_bytes)?,
        max_pdf_pages: opt_i64_u32("max_pdf_pages", raw.max_pdf_pages)?,
        max_request_media_bytes: opt_i64_u64(
            "max_request_media_bytes",
            raw.max_request_media_bytes,
        )?,
        max_message_text: decode_text_limit(
            "block_model_capability.max_message_text",
            raw.max_message_text_value,
            raw.max_message_text_unit.clone(),
        )?,
        ..ModelCapabilities::default()
    })
}

fn build_learned_limits(raw: &RawCapabilityRow) -> Result<LearnedCapabilityLimits, StoreError> {
    Ok(LearnedCapabilityLimits {
        disabled_features: raw.learned_disabled_features.clone(),
        context_window: opt_i64_u64("learned_context_window", raw.learned_context_window)?,
        max_output_tokens: opt_i64_u64("learned_max_output_tokens", raw.learned_max_output_tokens)?,
        max_images_per_request: opt_i64_u32(
            "learned_max_images_per_request",
            raw.learned_max_images_per_request,
        )?,
        max_images_and_documents_per_request: opt_i64_u32(
            "learned_max_images_and_documents_per_request",
            raw.learned_max_images_and_documents_per_request,
        )?,
        max_image_bytes: opt_i64_u64("learned_max_image_bytes", raw.learned_max_image_bytes)?,
        max_pdf_bytes: opt_i64_u64("learned_max_pdf_bytes", raw.learned_max_pdf_bytes)?,
        max_pdf_pages: opt_i64_u32("learned_max_pdf_pages", raw.learned_max_pdf_pages)?,
        max_request_media_bytes: opt_i64_u64(
            "learned_max_request_media_bytes",
            raw.learned_max_request_media_bytes,
        )?,
        max_message_text: decode_text_limit(
            "block_model_capability.learned_max_message_text",
            raw.learned_max_message_text_value,
            raw.learned_max_message_text_unit.clone(),
        )?,
        ..LearnedCapabilityLimits::default()
    })
}

fn hydrate_capability_row(
    raw: RawCapabilityRow,
    sets: Option<Vec<(String, String)>>,
    source_rows: Option<Vec<(String, String)>>,
) -> Result<StoredContent, StoreError> {
    let block_id = raw.block_id;
    let provider_instance_id = raw
        .provider_instance_id
        .as_deref()
        .map(|val| {
            ProviderInstanceId::parse(val).map_err(|_| LedgerError::InvalidStoredValue {
                column: "block_model_capability.provider_instance_id",
                raw: val.to_owned(),
            })
        })
        .transpose()?;
    let wire_format =
        WireFormat::from_str(&raw.wire_format).map_err(|_| LedgerError::InvalidStoredValue {
            column: "block_model_capability.wire_format",
            raw: raw.wire_format.clone(),
        })?;
    let mut capabilities = build_effective_capabilities(&raw)?;
    let mut learned_limits = build_learned_limits(&raw)?;
    if let Some(entries) = sets {
        for (set_kind, value) in entries {
            apply_set_entry(&mut capabilities, &mut learned_limits, &set_kind, &value)?;
        }
    }
    let mut sources = CapabilitySources::uniform(CapabilitySource::Inferred);
    if let Some(entries) = source_rows {
        for (field, raw_source) in entries {
            let parsed = CapabilitySource::from_str(&raw_source).map_err(|_| {
                LedgerError::InvalidStoredValue {
                    column: "block_model_capability_sources.source",
                    raw: raw_source,
                }
            })?;
            apply_source_field(&mut sources, &field, parsed)?;
        }
    }
    Ok((
        block_id,
        BlockPayload::ModelCapability(Box::new(ModelCapabilityBlock {
            provider_instance_id,
            model_id: raw.model_id,
            wire_format,
            capabilities,
            learned_limits,
            sources,
        })),
    ))
}

pub(super) fn read_model_capabilities(
    connection: &Connection,
    conversation_id: ConversationId,
    min_block_id: i64,
    max_block_id: i64,
) -> Result<Vec<StoredContent>, StoreError> {
    let mut sets_by_block = query_kv_rows(
        connection,
        "read model capability sets",
        "SELECT s.block_id, s.set_kind, s.value
         FROM block_model_capability_sets AS s
         JOIN conversation_blocks AS cb ON cb.block_id = s.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        conversation_id,
        min_block_id,
        max_block_id,
    )?;
    let mut sources_by_block = query_kv_rows(
        connection,
        "read model capability sources",
        "SELECT s.block_id, s.field_name, s.source
         FROM block_model_capability_sources AS s
         JOIN conversation_blocks AS cb ON cb.block_id = s.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        conversation_id,
        min_block_id,
        max_block_id,
    )?;

    let rows = query_rows(
        connection,
        "read model capability blocks",
        "SELECT c.block_id, c.provider_instance_id, c.model_id, c.wire_format,
                c.supports_tool_calls, c.supports_structured_output, c.supports_reasoning,
                c.supports_native_pdf, c.supports_prompt_caching, c.priced,
                c.context_window, c.max_output_tokens, c.max_images_per_request,
                c.max_images_and_documents_per_request, c.max_image_bytes, c.max_pdf_bytes,
                c.max_pdf_pages, c.max_request_media_bytes, c.max_message_text_value,
                c.max_message_text_unit,
                c.learned_disable_tool_calls, c.learned_disable_structured_output,
                c.learned_disable_reasoning, c.learned_disable_native_pdf,
                c.learned_disable_prompt_caching, c.learned_context_window,
                c.learned_max_output_tokens, c.learned_max_images_per_request,
                c.learned_max_images_and_documents_per_request, c.learned_max_image_bytes,
                c.learned_max_pdf_bytes, c.learned_max_pdf_pages,
                c.learned_max_request_media_bytes, c.learned_max_message_text_value,
                c.learned_max_message_text_unit
         FROM block_model_capability AS c
         JOIN conversation_blocks AS cb ON cb.block_id = c.block_id
         WHERE cb.conversation_id = ?1 AND cb.block_id >= ?2 AND cb.block_id <= ?3;",
        params![conversation_id.as_i64(), min_block_id, max_block_id],
        map_raw_capability_row,
    )?;

    rows.into_iter()
        .map(|raw| {
            let block_id = raw.block_id;
            hydrate_capability_row(
                raw,
                sets_by_block.remove(&block_id),
                sources_by_block.remove(&block_id),
            )
        })
        .collect()
}
