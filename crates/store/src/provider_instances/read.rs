// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::str::FromStr;

use beamshift_core::llm::{
    DeclaredCapabilities, MessageTextLimit, Modality, ModelSpecialization, NormalizedBaseUrl,
    ProviderHeader, ProviderInstanceConfig, ProviderInstanceId, ProviderInstanceRecord,
    ProviderKind, RequestKind, TextUnit, WireFormat,
};
use rusqlite::{OptionalExtension, Transaction, params};

use crate::StoreError;
use crate::provider_instance_error::ProviderInstanceStoreError;

struct RawInstanceRow {
    id: String,
    kind: String,
    display_name: String,
    enabled: bool,
    base_url: String,
    default_wire_format: Option<String>,
    created_at: i64,
    updated_at: i64,
    api_key_preview: Option<String>,
}

fn opt_i64_to_u64(
    column: &'static str,
    value: Option<i64>,
) -> Result<Option<u64>, ProviderInstanceStoreError> {
    value
        .map(|raw| {
            u64::try_from(raw).map_err(|_| ProviderInstanceStoreError::IntegerOverflow { column })
        })
        .transpose()
}

fn opt_i64_to_u32(
    column: &'static str,
    value: Option<i64>,
) -> Result<Option<u32>, ProviderInstanceStoreError> {
    value
        .map(|raw| {
            u32::try_from(raw).map_err(|_| ProviderInstanceStoreError::IntegerOverflow { column })
        })
        .transpose()
}

pub(super) fn query_provider_instances(
    tx: &Transaction<'_>,
) -> Result<Vec<ProviderInstanceRecord>, ProviderInstanceStoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT id, kind, display_name, enabled, base_url,
                    default_wire_format, created_at, updated_at, api_key_preview
             FROM provider_instances
             ORDER BY id ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list provider instances",
            source,
        })?;
    let rows = stmt
        .query_map([], map_raw_instance_row)
        .map_err(|source| StoreError::Query {
            operation: "list provider instances",
            source,
        })?;
    let mut raw_rows = Vec::new();
    for row in rows {
        raw_rows.push(row.map_err(|source| StoreError::Query {
            operation: "read provider instance row",
            source,
        })?);
    }
    raw_rows
        .into_iter()
        .map(|raw| hydrate_provider_instance(tx, raw))
        .collect()
}

pub(super) fn query_provider_instance(
    tx: &Transaction<'_>,
    id: &ProviderInstanceId,
) -> Result<Option<ProviderInstanceRecord>, ProviderInstanceStoreError> {
    let raw = tx
        .query_row(
            "SELECT id, kind, display_name, enabled, base_url,
                    default_wire_format, created_at, updated_at, api_key_preview
             FROM provider_instances
             WHERE id = ?1;",
            params![id.as_str()],
            map_raw_instance_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get provider instance",
            source,
        })?;
    raw.map(|row| hydrate_provider_instance(tx, row))
        .transpose()
}

fn map_raw_instance_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawInstanceRow> {
    Ok(RawInstanceRow {
        id: row.get(0)?,
        kind: row.get(1)?,
        display_name: row.get(2)?,
        enabled: row.get(3)?,
        base_url: row.get(4)?,
        default_wire_format: row.get(5)?,
        created_at: row.get(6)?,
        updated_at: row.get(7)?,
        api_key_preview: row.get(8)?,
    })
}

fn hydrate_provider_instance(
    tx: &Transaction<'_>,
    raw: RawInstanceRow,
) -> Result<ProviderInstanceRecord, ProviderInstanceStoreError> {
    let id = ProviderInstanceId::parse(&raw.id)?;
    let kind = ProviderKind::from_str(&raw.kind).map_err(|_| {
        ProviderInstanceStoreError::InvalidStoredValue {
            column: "provider_instances.kind",
            raw: raw.kind.clone(),
        }
    })?;
    let base_url = NormalizedBaseUrl::parse(&raw.base_url)?;
    let default_wire_format = raw
        .default_wire_format
        .as_deref()
        .map(|value| {
            WireFormat::from_str(value).map_err(|_| {
                ProviderInstanceStoreError::InvalidStoredValue {
                    column: "provider_instances.default_wire_format",
                    raw: value.to_owned(),
                }
            })
        })
        .transpose()?;
    let custom_headers = query_provider_headers(tx, id.as_str())?;
    let declared_capabilities = query_declared_capabilities(tx, id.as_str())?;
    let has_api_key = raw.api_key_preview.is_some();

    Ok(ProviderInstanceRecord {
        id,
        kind,
        display_name: raw.display_name,
        enabled: raw.enabled,
        config: ProviderInstanceConfig {
            base_url,
            custom_headers,
            default_wire_format,
            declared_capabilities,
        },
        has_api_key,
        api_key_preview: raw.api_key_preview,
        created_at: raw.created_at,
        updated_at: raw.updated_at,
    })
}

fn query_provider_headers(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Vec<ProviderHeader>, ProviderInstanceStoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT header_name, header_value
             FROM provider_instance_headers
             WHERE provider_instance_id = ?1
             ORDER BY sort_order ASC;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list provider headers",
            source,
        })?;
    let rows = stmt
        .query_map(params![id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|source| StoreError::Query {
            operation: "list provider headers",
            source,
        })?;
    let mut headers = Vec::new();
    for row in rows {
        let (name, value) = row.map_err(|source| StoreError::Query {
            operation: "read provider header row",
            source,
        })?;
        headers.push(ProviderHeader::try_new(name, value)?);
    }
    Ok(headers)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum DeclaredSetKind {
    InputModalities,
    OutputModalities,
    RequestKinds,
    SupportedWireFormats,
    Specializations,
}

struct RawDeclaredRow {
    supports_tool_calls: Option<bool>,
    supports_structured_output: Option<bool>,
    supports_reasoning: Option<bool>,
    supports_native_pdf: Option<bool>,
    supports_prompt_caching: Option<bool>,
    priced: Option<bool>,
    context_window: Option<i64>,
    max_output_tokens: Option<i64>,
    max_images_per_request: Option<i64>,
    max_images_and_documents_per_request: Option<i64>,
    max_image_bytes: Option<i64>,
    max_pdf_bytes: Option<i64>,
    max_pdf_pages: Option<i64>,
    max_request_media_bytes: Option<i64>,
    text_val: Option<i64>,
    text_unit_raw: Option<String>,
    present_sets: BTreeSet<DeclaredSetKind>,
}

fn map_raw_declared_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawDeclaredRow> {
    let mut present_sets = BTreeSet::new();
    for (col, kind) in [
        (16, DeclaredSetKind::InputModalities),
        (17, DeclaredSetKind::OutputModalities),
        (18, DeclaredSetKind::RequestKinds),
        (19, DeclaredSetKind::SupportedWireFormats),
        (20, DeclaredSetKind::Specializations),
    ] {
        if row.get::<_, bool>(col)? {
            present_sets.extend([kind]);
        }
    }
    Ok(RawDeclaredRow {
        supports_tool_calls: row.get(0)?,
        supports_structured_output: row.get(1)?,
        supports_reasoning: row.get(2)?,
        supports_native_pdf: row.get(3)?,
        supports_prompt_caching: row.get(4)?,
        priced: row.get(5)?,
        context_window: row.get(6)?,
        max_output_tokens: row.get(7)?,
        max_images_per_request: row.get(8)?,
        max_images_and_documents_per_request: row.get(9)?,
        max_image_bytes: row.get(10)?,
        max_pdf_bytes: row.get(11)?,
        max_pdf_pages: row.get(12)?,
        max_request_media_bytes: row.get(13)?,
        text_val: row.get(14)?,
        text_unit_raw: row.get(15)?,
        present_sets,
    })
}

struct DeclaredSets {
    input_modalities: BTreeSet<Modality>,
    output_modalities: BTreeSet<Modality>,
    request_kinds: BTreeSet<RequestKind>,
    supported_wire_formats: BTreeSet<WireFormat>,
    specializations: BTreeSet<ModelSpecialization>,
}

fn query_declared_sets(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<DeclaredSets, ProviderInstanceStoreError> {
    let mut stmt = tx
        .prepare(
            "SELECT set_kind, value
             FROM provider_instance_declared_sets
             WHERE provider_instance_id = ?1;",
        )
        .map_err(|source| StoreError::Query {
            operation: "prepare list provider declared sets",
            source,
        })?;
    let rows = stmt
        .query_map(params![id], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })
        .map_err(|source| StoreError::Query {
            operation: "list provider declared sets",
            source,
        })?;
    let mut sets = DeclaredSets {
        input_modalities: BTreeSet::new(),
        output_modalities: BTreeSet::new(),
        request_kinds: BTreeSet::new(),
        supported_wire_formats: BTreeSet::new(),
        specializations: BTreeSet::new(),
    };
    for row in rows {
        let (set_kind, value) = row.map_err(|source| StoreError::Query {
            operation: "read provider declared set row",
            source,
        })?;
        match set_kind.as_str() {
            "input_modality" => {
                let parsed = Modality::from_str(&value).map_err(|_| {
                    ProviderInstanceStoreError::InvalidStoredValue {
                        column: "provider_instance_declared_sets.value",
                        raw: value,
                    }
                })?;
                sets.input_modalities.extend([parsed]);
            }
            "output_modality" => {
                let parsed = Modality::from_str(&value).map_err(|_| {
                    ProviderInstanceStoreError::InvalidStoredValue {
                        column: "provider_instance_declared_sets.value",
                        raw: value,
                    }
                })?;
                sets.output_modalities.extend([parsed]);
            }
            "request_kind" => {
                let parsed = RequestKind::from_str(&value).map_err(|_| {
                    ProviderInstanceStoreError::InvalidStoredValue {
                        column: "provider_instance_declared_sets.value",
                        raw: value,
                    }
                })?;
                sets.request_kinds.extend([parsed]);
            }
            "wire_format" => {
                let parsed = WireFormat::from_str(&value).map_err(|_| {
                    ProviderInstanceStoreError::InvalidStoredValue {
                        column: "provider_instance_declared_sets.value",
                        raw: value,
                    }
                })?;
                sets.supported_wire_formats.extend([parsed]);
            }
            "specialization" => {
                let parsed = ModelSpecialization::from_str(&value).map_err(|_| {
                    ProviderInstanceStoreError::InvalidStoredValue {
                        column: "provider_instance_declared_sets.value",
                        raw: value,
                    }
                })?;
                sets.specializations.extend([parsed]);
            }
            other => {
                return Err(ProviderInstanceStoreError::InvalidStoredValue {
                    column: "provider_instance_declared_sets.set_kind",
                    raw: other.to_owned(),
                });
            }
        }
    }
    Ok(sets)
}

fn query_declared_capabilities(
    tx: &Transaction<'_>,
    id: &str,
) -> Result<Option<DeclaredCapabilities>, ProviderInstanceStoreError> {
    let row = tx
        .query_row(
            "SELECT supports_tool_calls, supports_structured_output, supports_reasoning,
                    supports_native_pdf, supports_prompt_caching, priced,
                    context_window, max_output_tokens, max_images_per_request,
                    max_images_and_documents_per_request, max_image_bytes, max_pdf_bytes,
                    max_pdf_pages, max_request_media_bytes, max_message_text_value,
                    max_message_text_unit,
                    has_input_modalities, has_output_modalities, has_request_kinds,
                    has_supported_wire_formats, has_specializations
             FROM provider_instance_declared_capabilities
             WHERE provider_instance_id = ?1;",
            params![id],
            map_raw_declared_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "read provider declared capabilities",
            source,
        })?;

    let Some(raw) = row else {
        return Ok(None);
    };

    let sets = query_declared_sets(tx, id)?;
    let max_message_text = match (raw.text_val, raw.text_unit_raw) {
        (Some(raw_val), Some(raw_unit)) => {
            let value = opt_i64_to_u64("max_message_text_value", Some(raw_val))?.unwrap_or(0);
            let unit = TextUnit::from_str(&raw_unit).map_err(|_| {
                ProviderInstanceStoreError::InvalidStoredValue {
                    column: "provider_instance_declared_capabilities.max_message_text_unit",
                    raw: raw_unit,
                }
            })?;
            Some(MessageTextLimit { value, unit })
        }
        (None, None) => None,
        _ => {
            return Err(ProviderInstanceStoreError::InvalidStoredValue {
                column: "provider_instance_declared_capabilities.max_message_text",
                raw: String::from("mismatched value/unit"),
            });
        }
    };

    Ok(Some(DeclaredCapabilities {
        input_modalities: raw
            .present_sets
            .contains(&DeclaredSetKind::InputModalities)
            .then_some(sets.input_modalities),
        output_modalities: raw
            .present_sets
            .contains(&DeclaredSetKind::OutputModalities)
            .then_some(sets.output_modalities),
        request_kinds: raw
            .present_sets
            .contains(&DeclaredSetKind::RequestKinds)
            .then_some(sets.request_kinds),
        supported_wire_formats: raw
            .present_sets
            .contains(&DeclaredSetKind::SupportedWireFormats)
            .then_some(sets.supported_wire_formats),
        supports_tool_calls: raw.supports_tool_calls,
        supports_structured_output: raw.supports_structured_output,
        supports_reasoning: raw.supports_reasoning,
        supports_native_pdf: raw.supports_native_pdf,
        supports_prompt_caching: raw.supports_prompt_caching,
        priced: raw.priced,
        specializations: raw
            .present_sets
            .contains(&DeclaredSetKind::Specializations)
            .then_some(sets.specializations),
        context_window: opt_i64_to_u64("context_window", raw.context_window)?,
        max_output_tokens: opt_i64_to_u64("max_output_tokens", raw.max_output_tokens)?,
        max_images_per_request: opt_i64_to_u32(
            "max_images_per_request",
            raw.max_images_per_request,
        )?,
        max_images_and_documents_per_request: opt_i64_to_u32(
            "max_images_and_documents_per_request",
            raw.max_images_and_documents_per_request,
        )?,
        max_image_bytes: opt_i64_to_u64("max_image_bytes", raw.max_image_bytes)?,
        max_pdf_bytes: opt_i64_to_u64("max_pdf_bytes", raw.max_pdf_bytes)?,
        max_pdf_pages: opt_i64_to_u32("max_pdf_pages", raw.max_pdf_pages)?,
        max_request_media_bytes: opt_i64_to_u64(
            "max_request_media_bytes",
            raw.max_request_media_bytes,
        )?,
        max_message_text,
    }))
}
