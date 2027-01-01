// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::str::FromStr;

use beamshift_core::HarnessId;
use beamshift_core::llm::{
    CapabilityFeature, CapabilitySource, CatalogModelMetadata, Currency, LongContextPricing,
    MessageTextLimit, Modality, ModelCapabilities, ModelPricing, ModelSpecialization, MoneyAmount,
    RequestKind, TextUnit, WireFormat,
};
use beamshift_core::manager_catalog::CatalogModelMetadataRecord;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use crate::StoreError;
use crate::error::StoredValueError;
use crate::ledger::LedgerError;

const SELECT_METADATA_COLUMNS: &str = "SELECT
    harness, model_id, capability_source,
    supports_tool_calls, supports_structured_output, supports_reasoning,
    supports_native_pdf, supports_prompt_caching, priced,
    context_window, max_output_tokens, max_images_per_request,
    max_images_and_documents_per_request, max_image_bytes, max_pdf_bytes,
    max_pdf_pages, max_request_media_bytes, max_message_text_value,
    max_message_text_unit,
    pricing_currency, price_version, price_input_picos, price_output_picos,
    price_cached_input_picos, price_cache_write_picos, price_audio_input_picos,
    price_image_input_picos, price_cached_audio_input_picos,
    price_cached_image_input_picos, price_audio_output_picos,
    price_per_request_picos, long_context_boundary, long_context_input_picos,
    long_context_output_picos, long_context_cached_input_picos,
    long_context_cache_write_picos
FROM catalog_model_metadata";

struct RawMetadataRow {
    harness: String,
    model_id: String,
    capability_source: String,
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
    pricing_currency: Option<String>,
    price_version: Option<String>,
    price_input_picos: Option<i64>,
    price_output_picos: Option<i64>,
    price_cached_input_picos: Option<i64>,
    price_cache_write_picos: Option<i64>,
    price_audio_input_picos: Option<i64>,
    price_image_input_picos: Option<i64>,
    price_cached_audio_input_picos: Option<i64>,
    price_cached_image_input_picos: Option<i64>,
    price_audio_output_picos: Option<i64>,
    price_per_request_picos: Option<i64>,
    long_context_boundary: Option<i64>,
    long_context_input_picos: Option<i64>,
    long_context_output_picos: Option<i64>,
    long_context_cached_input_picos: Option<i64>,
    long_context_cache_write_picos: Option<i64>,
}

fn read_features(row: &Row<'_>, start_col: usize) -> rusqlite::Result<BTreeSet<CapabilityFeature>> {
    let mut features = BTreeSet::new();
    let pairs = [
        (start_col, CapabilityFeature::ToolCalls),
        (start_col + 1, CapabilityFeature::StructuredOutput),
        (start_col + 2, CapabilityFeature::Reasoning),
        (start_col + 3, CapabilityFeature::NativePdf),
        (start_col + 4, CapabilityFeature::PromptCaching),
    ];
    for (col, feature) in pairs {
        if row.get::<_, bool>(col)? {
            let _inserted: bool = features.insert(feature);
        }
    }
    Ok(features)
}

fn map_raw_metadata_row(row: &Row<'_>) -> rusqlite::Result<RawMetadataRow> {
    Ok(RawMetadataRow {
        harness: row.get(0)?,
        model_id: row.get(1)?,
        capability_source: row.get(2)?,
        features: read_features(row, 3)?,
        priced: row.get(8)?,
        context_window: row.get(9)?,
        max_output_tokens: row.get(10)?,
        max_images_per_request: row.get(11)?,
        max_images_and_documents_per_request: row.get(12)?,
        max_image_bytes: row.get(13)?,
        max_pdf_bytes: row.get(14)?,
        max_pdf_pages: row.get(15)?,
        max_request_media_bytes: row.get(16)?,
        max_message_text_value: row.get(17)?,
        max_message_text_unit: row.get(18)?,
        pricing_currency: row.get(19)?,
        price_version: row.get(20)?,
        price_input_picos: row.get(21)?,
        price_output_picos: row.get(22)?,
        price_cached_input_picos: row.get(23)?,
        price_cache_write_picos: row.get(24)?,
        price_audio_input_picos: row.get(25)?,
        price_image_input_picos: row.get(26)?,
        price_cached_audio_input_picos: row.get(27)?,
        price_cached_image_input_picos: row.get(28)?,
        price_audio_output_picos: row.get(29)?,
        price_per_request_picos: row.get(30)?,
        long_context_boundary: row.get(31)?,
        long_context_input_picos: row.get(32)?,
        long_context_output_picos: row.get(33)?,
        long_context_cached_input_picos: row.get(34)?,
        long_context_cache_write_picos: row.get(35)?,
    })
}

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

fn opt_i64_money(
    column: &'static str,
    value: Option<i64>,
) -> Result<Option<MoneyAmount>, StoreError> {
    value
        .map(|raw| {
            if raw < 0 {
                return Err(LedgerError::InvalidStoredValue {
                    column,
                    raw: raw.to_string(),
                }
                .into());
            }
            Ok(MoneyAmount::from_picos(i128::from(raw)))
        })
        .transpose()
}

pub(super) fn query_catalog_metadata(
    tx: &Transaction<'_>,
    harness: &HarnessId,
    model_id: &str,
) -> Result<Option<CatalogModelMetadata>, StoreError> {
    let sql = format!("{SELECT_METADATA_COLUMNS} WHERE harness = ?1 AND model_id = ?2;");
    let raw = tx
        .query_row(
            &sql,
            params![harness.as_str(), model_id],
            map_raw_metadata_row,
        )
        .optional()
        .map_err(|source| StoreError::Query {
            operation: "get catalog model metadata",
            source,
        })?;
    raw.map(|row| hydrate_metadata_row(tx, row).map(|record| record.metadata))
        .transpose()
}

pub(super) fn query_all_catalog_metadata(
    tx: &Transaction<'_>,
) -> Result<Vec<CatalogModelMetadataRecord>, StoreError> {
    let sql = format!("{SELECT_METADATA_COLUMNS} ORDER BY harness ASC, model_id ASC;");
    let mut stmt = tx.prepare(&sql).map_err(|source| StoreError::Query {
        operation: "prepare list catalog model metadata",
        source,
    })?;
    let rows = stmt
        .query_map([], map_raw_metadata_row)
        .map_err(|source| StoreError::Query {
            operation: "list catalog model metadata",
            source,
        })?;
    let mut raw_rows = Vec::new();
    for row in rows {
        raw_rows.push(row.map_err(|source| StoreError::Query {
            operation: "read catalog model metadata row",
            source,
        })?);
    }
    raw_rows
        .into_iter()
        .map(|raw| hydrate_metadata_row(tx, raw))
        .collect()
}

fn query_parsed_set<T: Ord + FromStr>(
    tx: &Transaction<'_>,
    sql: &str,
    column: &'static str,
    harness: &str,
    model_id: &str,
) -> Result<BTreeSet<T>, StoreError> {
    let mut stmt = tx.prepare(sql).map_err(|source| StoreError::Query {
        operation: "prepare catalog metadata set query",
        source,
    })?;
    let rows = stmt
        .query_map(params![harness, model_id], |row| row.get::<_, String>(0))
        .map_err(|source| StoreError::Query {
            operation: "query catalog metadata set",
            source,
        })?;
    let mut out = BTreeSet::new();
    for row in rows {
        let raw = row.map_err(|source| StoreError::Query {
            operation: "read catalog metadata set value",
            source,
        })?;
        let parsed =
            T::from_str(&raw).map_err(|_| LedgerError::InvalidStoredValue { column, raw })?;
        let _inserted: bool = out.insert(parsed);
    }
    Ok(out)
}

fn decode_pricing(raw: &RawMetadataRow) -> Result<Option<ModelPricing>, StoreError> {
    match (&raw.pricing_currency, &raw.price_version) {
        (Some(raw_currency), Some(price_version)) => {
            let currency =
                Currency::from_str(raw_currency).map_err(|_| LedgerError::InvalidStoredValue {
                    column: "catalog_model_metadata.pricing_currency",
                    raw: raw_currency.clone(),
                })?;
            let long_context = raw
                .long_context_boundary
                .map(|boundary| -> Result<LongContextPricing, StoreError> {
                    Ok(LongContextPricing {
                        boundary_tokens: opt_i64_u64("long_context_boundary", Some(boundary))?
                            .unwrap_or(0),
                        input_per_token: opt_i64_money(
                            "long_context_input_picos",
                            raw.long_context_input_picos,
                        )?,
                        output_per_token: opt_i64_money(
                            "long_context_output_picos",
                            raw.long_context_output_picos,
                        )?,
                        cached_input_per_token: opt_i64_money(
                            "long_context_cached_input_picos",
                            raw.long_context_cached_input_picos,
                        )?,
                        cache_write_per_token: opt_i64_money(
                            "long_context_cache_write_picos",
                            raw.long_context_cache_write_picos,
                        )?,
                    })
                })
                .transpose()?;
            Ok(Some(ModelPricing {
                currency,
                price_version: price_version.clone(),
                input_per_token: opt_i64_money("price_input_picos", raw.price_input_picos)?,
                output_per_token: opt_i64_money("price_output_picos", raw.price_output_picos)?,
                cached_input_per_token: opt_i64_money(
                    "price_cached_input_picos",
                    raw.price_cached_input_picos,
                )?,
                cache_write_per_token: opt_i64_money(
                    "price_cache_write_picos",
                    raw.price_cache_write_picos,
                )?,
                audio_input_per_token: opt_i64_money(
                    "price_audio_input_picos",
                    raw.price_audio_input_picos,
                )?,
                image_input_per_token: opt_i64_money(
                    "price_image_input_picos",
                    raw.price_image_input_picos,
                )?,
                cached_audio_input_per_token: opt_i64_money(
                    "price_cached_audio_input_picos",
                    raw.price_cached_audio_input_picos,
                )?,
                cached_image_input_per_token: opt_i64_money(
                    "price_cached_image_input_picos",
                    raw.price_cached_image_input_picos,
                )?,
                audio_output_per_token: opt_i64_money(
                    "price_audio_output_picos",
                    raw.price_audio_output_picos,
                )?,
                per_request: opt_i64_money("price_per_request_picos", raw.price_per_request_picos)?,
                long_context,
            }))
        }
        (None, None) => Ok(None),
        _ => Err(LedgerError::InvalidStoredValue {
            column: "catalog_model_metadata.pricing",
            raw: String::from("mismatched currency/version"),
        }
        .into()),
    }
}

fn decode_text_limit(
    val: Option<i64>,
    unit_raw: Option<&str>,
) -> Result<Option<MessageTextLimit>, StoreError> {
    match (val, unit_raw) {
        (Some(raw_val), Some(raw_unit)) => {
            let value = opt_i64_u64("max_message_text_value", Some(raw_val))?.unwrap_or(0);
            let unit =
                TextUnit::from_str(raw_unit).map_err(|_| LedgerError::InvalidStoredValue {
                    column: "catalog_model_metadata.max_message_text_unit",
                    raw: raw_unit.to_owned(),
                })?;
            Ok(Some(MessageTextLimit { value, unit }))
        }
        (None, None) => Ok(None),
        _ => Err(LedgerError::InvalidStoredValue {
            column: "catalog_model_metadata.max_message_text",
            raw: String::from("mismatched value/unit"),
        }
        .into()),
    }
}

fn hydrate_metadata_row(
    tx: &Transaction<'_>,
    raw: RawMetadataRow,
) -> Result<CatalogModelMetadataRecord, StoreError> {
    let harness: HarnessId = raw.harness.parse().map_err(StoredValueError::HarnessId)?;
    let capability_source = CapabilitySource::from_str(&raw.capability_source).map_err(|_| {
        LedgerError::InvalidStoredValue {
            column: "catalog_model_metadata.capability_source",
            raw: raw.capability_source.clone(),
        }
    })?;
    let h = harness.as_str();
    let m = raw.model_id.as_str();
    let input_modalities = query_parsed_set::<Modality>(
        tx,
        "SELECT modality FROM catalog_model_modalities WHERE harness = ?1 AND model_id = ?2 AND direction = 'input';",
        "catalog_model_modalities.modality",
        h,
        m,
    )?;
    let output_modalities = query_parsed_set::<Modality>(
        tx,
        "SELECT modality FROM catalog_model_modalities WHERE harness = ?1 AND model_id = ?2 AND direction = 'output';",
        "catalog_model_modalities.modality",
        h,
        m,
    )?;
    let request_kinds = query_parsed_set::<RequestKind>(
        tx,
        "SELECT request_kind FROM catalog_model_request_kinds WHERE harness = ?1 AND model_id = ?2;",
        "catalog_model_request_kinds.request_kind",
        h,
        m,
    )?;
    let supported_wire_formats = query_parsed_set::<WireFormat>(
        tx,
        "SELECT wire_format FROM catalog_model_wire_formats WHERE harness = ?1 AND model_id = ?2;",
        "catalog_model_wire_formats.wire_format",
        h,
        m,
    )?;
    let specializations = query_parsed_set::<ModelSpecialization>(
        tx,
        "SELECT specialization FROM catalog_model_specializations WHERE harness = ?1 AND model_id = ?2;",
        "catalog_model_specializations.specialization",
        h,
        m,
    )?;
    let max_message_text = decode_text_limit(
        raw.max_message_text_value,
        raw.max_message_text_unit.as_deref(),
    )?;
    let pricing = decode_pricing(&raw)?;

    Ok(CatalogModelMetadataRecord {
        harness,
        model_id: raw.model_id,
        metadata: CatalogModelMetadata {
            capability_source,
            capabilities: ModelCapabilities {
                input_modalities,
                output_modalities,
                request_kinds,
                supported_wire_formats,
                features: raw.features,
                priced: raw.priced,
                specializations,
                context_window: opt_i64_u64("context_window", raw.context_window)?,
                max_output_tokens: opt_i64_u64("max_output_tokens", raw.max_output_tokens)?,
                max_images_per_request: opt_i64_u32(
                    "max_images_per_request",
                    raw.max_images_per_request,
                )?,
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
                max_message_text,
            },
            pricing,
        },
    })
}
