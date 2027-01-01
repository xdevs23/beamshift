// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::ledger::{
    BlockPayload, ContextCompactionBlock, ModelCapabilityBlock, ReasoningRefusalBlock,
};
use beamshift_core::llm::{CapabilitySource, CapabilitySources};
use rusqlite::{Connection, params};

use crate::StoreError;
use crate::ledger::LedgerError;
use crate::ledger::rows::execute;
use crate::ledger::spelling::{StoredSpelling, encode_compaction_cause};

fn opt_u64_i64(column: &'static str, value: Option<u64>) -> Result<Option<i64>, StoreError> {
    value
        .map(|raw| {
            i64::try_from(raw).map_err(|_| {
                LedgerError::InvalidStoredValue {
                    column,
                    raw: raw.to_string(),
                }
                .into()
            })
        })
        .transpose()
}

pub(super) fn insert_llm_block(
    conn: &Connection,
    id: i64,
    payload: &BlockPayload,
) -> Result<usize, StoreError> {
    match payload {
        BlockPayload::ModelCapability(block) => insert_model_capability(conn, id, block),
        BlockPayload::ReasoningRefusal(block) => insert_reasoning_refusal(conn, id, block),
        BlockPayload::ContextCompaction(block) => insert_context_compaction(conn, id, block),
        _ => Ok(0),
    }
}

const INSERT_MODEL_CAPABILITY_SQL: &str = "INSERT INTO block_model_capability (
        block_id, provider_instance_id, model_id, wire_format,
        supports_tool_calls, supports_structured_output, supports_reasoning,
        supports_native_pdf, supports_prompt_caching, priced,
        context_window, max_output_tokens, max_images_per_request,
        max_images_and_documents_per_request, max_image_bytes, max_pdf_bytes,
        max_pdf_pages, max_request_media_bytes, max_message_text_value,
        max_message_text_unit,
        learned_disable_tool_calls, learned_disable_structured_output,
        learned_disable_reasoning, learned_disable_native_pdf,
        learned_disable_prompt_caching, learned_context_window,
        learned_max_output_tokens, learned_max_images_per_request,
        learned_max_images_and_documents_per_request, learned_max_image_bytes,
        learned_max_pdf_bytes, learned_max_pdf_pages,
        learned_max_request_media_bytes, learned_max_message_text_value,
        learned_max_message_text_unit
    ) VALUES (
        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10,
        ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20,
        ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30,
        ?31, ?32, ?33, ?34, ?35
    );";

fn insert_model_capability(
    conn: &Connection,
    id: i64,
    block: &ModelCapabilityBlock,
) -> Result<usize, StoreError> {
    let caps = &block.capabilities;
    let learned = &block.learned_limits;
    let inserted = execute(
        conn,
        "insert block_model_capability",
        INSERT_MODEL_CAPABILITY_SQL,
        params![
            id,
            block
                .provider_instance_id
                .as_ref()
                .map(beamshift_core::llm::ProviderInstanceId::as_str),
            &block.model_id,
            block.wire_format.as_str(),
            caps.supports_tool_calls(),
            caps.supports_structured_output(),
            caps.supports_reasoning(),
            caps.supports_native_pdf(),
            caps.supports_prompt_caching(),
            caps.priced,
            opt_u64_i64("block_model_capability.context_window", caps.context_window)?,
            opt_u64_i64(
                "block_model_capability.max_output_tokens",
                caps.max_output_tokens
            )?,
            caps.max_images_per_request.map(i64::from),
            caps.max_images_and_documents_per_request.map(i64::from),
            opt_u64_i64(
                "block_model_capability.max_image_bytes",
                caps.max_image_bytes
            )?,
            opt_u64_i64("block_model_capability.max_pdf_bytes", caps.max_pdf_bytes)?,
            caps.max_pdf_pages.map(i64::from),
            opt_u64_i64(
                "block_model_capability.max_request_media_bytes",
                caps.max_request_media_bytes
            )?,
            opt_u64_i64(
                "block_model_capability.max_message_text_value",
                caps.max_message_text.map(|limit| limit.value)
            )?,
            caps.max_message_text.map(|limit| limit.unit.as_str()),
            learned
                .disabled_features
                .contains(&beamshift_core::llm::CapabilityFeature::ToolCalls),
            learned
                .disabled_features
                .contains(&beamshift_core::llm::CapabilityFeature::StructuredOutput),
            learned
                .disabled_features
                .contains(&beamshift_core::llm::CapabilityFeature::Reasoning),
            learned
                .disabled_features
                .contains(&beamshift_core::llm::CapabilityFeature::NativePdf),
            learned
                .disabled_features
                .contains(&beamshift_core::llm::CapabilityFeature::PromptCaching),
            opt_u64_i64(
                "block_model_capability.learned_context_window",
                learned.context_window
            )?,
            opt_u64_i64(
                "block_model_capability.learned_max_output_tokens",
                learned.max_output_tokens
            )?,
            learned.max_images_per_request.map(i64::from),
            learned.max_images_and_documents_per_request.map(i64::from),
            opt_u64_i64(
                "block_model_capability.learned_max_image_bytes",
                learned.max_image_bytes
            )?,
            opt_u64_i64(
                "block_model_capability.learned_max_pdf_bytes",
                learned.max_pdf_bytes
            )?,
            learned.max_pdf_pages.map(i64::from),
            opt_u64_i64(
                "block_model_capability.learned_max_request_media_bytes",
                learned.max_request_media_bytes
            )?,
            opt_u64_i64(
                "block_model_capability.learned_max_message_text_value",
                learned.max_message_text.map(|limit| limit.value)
            )?,
            learned.max_message_text.map(|limit| limit.unit.as_str()),
        ],
    )?;

    insert_capability_sets(conn, id, block)?;
    insert_capability_sources(conn, id, &block.sources)?;
    Ok(inserted)
}

fn insert_set_item(
    conn: &Connection,
    block_id: i64,
    set_kind: &str,
    value: &str,
) -> Result<(), StoreError> {
    let inserted = execute(
        conn,
        "insert block_model_capability_sets",
        "INSERT INTO block_model_capability_sets (block_id, set_kind, value)
         VALUES (?1, ?2, ?3);",
        params![block_id, set_kind, value],
    )?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert block_model_capability_sets",
            expected: 1,
            actual: inserted,
        });
    }
    Ok(())
}

fn insert_capability_sets(
    conn: &Connection,
    id: i64,
    block: &ModelCapabilityBlock,
) -> Result<(), StoreError> {
    for modality in &block.capabilities.input_modalities {
        insert_set_item(conn, id, "input_modality", modality.as_str())?;
    }
    for modality in &block.capabilities.output_modalities {
        insert_set_item(conn, id, "output_modality", modality.as_str())?;
    }
    for modality in &block.learned_limits.excluded_input_modalities {
        insert_set_item(conn, id, "excluded_input_modality", modality.as_str())?;
    }
    for modality in &block.learned_limits.excluded_output_modalities {
        insert_set_item(conn, id, "excluded_output_modality", modality.as_str())?;
    }
    for kind in &block.capabilities.request_kinds {
        insert_set_item(conn, id, "request_kind", kind.as_str())?;
    }
    for format in &block.capabilities.supported_wire_formats {
        insert_set_item(conn, id, "wire_format", format.as_str())?;
    }
    for spec in &block.capabilities.specializations {
        insert_set_item(conn, id, "specialization", spec.as_str())?;
    }
    Ok(())
}

fn insert_source_row(
    conn: &Connection,
    block_id: i64,
    field_name: &str,
    source: CapabilitySource,
) -> Result<(), StoreError> {
    let inserted = execute(
        conn,
        "insert block_model_capability_sources",
        "INSERT INTO block_model_capability_sources (block_id, field_name, source)
         VALUES (?1, ?2, ?3);",
        params![block_id, field_name, source.as_str()],
    )?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "insert block_model_capability_sources",
            expected: 1,
            actual: inserted,
        });
    }
    Ok(())
}

fn insert_capability_sources(
    conn: &Connection,
    id: i64,
    sources: &CapabilitySources,
) -> Result<(), StoreError> {
    let required = [
        ("input_modalities", sources.input_modalities),
        ("output_modalities", sources.output_modalities),
        ("request_kinds", sources.request_kinds),
        ("supported_wire_formats", sources.supported_wire_formats),
        ("supports_tool_calls", sources.supports_tool_calls),
        (
            "supports_structured_output",
            sources.supports_structured_output,
        ),
        ("supports_reasoning", sources.supports_reasoning),
        ("supports_native_pdf", sources.supports_native_pdf),
        ("supports_prompt_caching", sources.supports_prompt_caching),
        ("priced", sources.priced),
        ("specializations", sources.specializations),
    ];
    for (field, src) in required {
        insert_source_row(conn, id, field, src)?;
    }
    let optional = [
        ("context_window", sources.context_window),
        ("max_output_tokens", sources.max_output_tokens),
        ("max_images_per_request", sources.max_images_per_request),
        (
            "max_images_and_documents_per_request",
            sources.max_images_and_documents_per_request,
        ),
        ("max_image_bytes", sources.max_image_bytes),
        ("max_pdf_bytes", sources.max_pdf_bytes),
        ("max_pdf_pages", sources.max_pdf_pages),
        ("max_request_media_bytes", sources.max_request_media_bytes),
        ("max_message_text", sources.max_message_text),
    ];
    for (field, maybe_src) in optional {
        if let Some(src) = maybe_src {
            insert_source_row(conn, id, field, src)?;
        }
    }
    Ok(())
}

fn insert_reasoning_refusal(
    conn: &Connection,
    id: i64,
    block: &ReasoningRefusalBlock,
) -> Result<usize, StoreError> {
    execute(
        conn,
        "insert block_reasoning_refusal",
        "INSERT INTO block_reasoning_refusal (block_id, origin_provider, origin_model, reason)
         VALUES (?1, ?2, ?3, ?4);",
        params![
            id,
            block.origin.provider(),
            block.origin.model(),
            block.reason.as_deref(),
        ],
    )
}

fn insert_context_compaction(
    conn: &Connection,
    id: i64,
    block: &ContextCompactionBlock,
) -> Result<usize, StoreError> {
    let trigger_kind = encode_compaction_cause(&block.trigger);
    let goal = block
        .structured_state
        .as_ref()
        .and_then(|state| state.goal.as_deref());
    let inserted = execute(
        conn,
        "insert block_context_compaction",
        "INSERT INTO block_context_compaction
            (block_id, cut_block_id, summary, trigger_kind, outcome, goal)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6);",
        params![
            id,
            block.cut_block_id.as_i64(),
            &block.summary,
            trigger_kind.as_deref(),
            block.outcome.spelling(),
            goal,
        ],
    )?;

    if let Some(state) = &block.structured_state {
        insert_compaction_items(conn, id, "completed_step", &state.completed_steps)?;
        insert_compaction_items(conn, id, "open_question", &state.open_questions)?;
        insert_compaction_items(conn, id, "key_file", &state.key_files)?;
    }

    Ok(inserted)
}

fn insert_compaction_items(
    conn: &Connection,
    block_id: i64,
    section: &str,
    items: &[String],
) -> Result<(), StoreError> {
    for (order, value) in items.iter().enumerate() {
        let item_order = i64::try_from(order).map_err(|_| LedgerError::InvalidStoredValue {
            column: "block_context_compaction_items.item_order",
            raw: order.to_string(),
        })?;
        let inserted = execute(
            conn,
            "insert block_context_compaction_items",
            "INSERT INTO block_context_compaction_items (block_id, section, item_order, value)
             VALUES (?1, ?2, ?3, ?4);",
            params![block_id, section, item_order, value],
        )?;
        if inserted != 1 {
            return Err(StoreError::UnexpectedRowCount {
                operation: "insert block_context_compaction_items",
                expected: 1,
                actual: inserted,
            });
        }
    }
    Ok(())
}
