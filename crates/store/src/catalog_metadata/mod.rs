// SPDX-License-Identifier: AGPL-3.0-only

mod read;

use std::collections::HashMap;

use beamshift_core::HarnessId;
use beamshift_core::llm::{CatalogModelMetadata, ModelPricing, MoneyAmount};
use beamshift_core::manager_catalog::{
    CatalogModel, CatalogModelMetadataRecord, CatalogModelMetadataStore, CatalogModelWithMetadata,
    CatalogWriteGate,
};
use rusqlite::{Transaction, params};

use crate::ledger::LedgerError;
use crate::{SqliteStore, StoreError, unix_millis_now};
use read::{query_all_catalog_metadata, query_catalog_metadata};

impl CatalogModelMetadataStore for SqliteStore {
    type Error = StoreError;

    fn get_catalog_model_metadata(
        &self,
        harness: &HarnessId,
        model_id: &str,
    ) -> Result<Option<CatalogModelMetadata>, Self::Error> {
        let harness = harness.clone();
        let model_id = model_id.to_owned();
        self.transact(move |tx| query_catalog_metadata(tx, &harness, &model_id))
    }

    fn list_catalog_model_metadata(&self) -> Result<Vec<CatalogModelMetadataRecord>, Self::Error> {
        self.transact(query_all_catalog_metadata)
    }

    fn upsert_catalog_model_metadata(
        &self,
        record: &CatalogModelMetadataRecord,
    ) -> Result<(), Self::Error> {
        let record = record.clone();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            upsert_catalog_metadata_tx(tx, &record.harness, &record.model_id, &record.metadata, now)
        })
    }

    fn list_catalog_models_with_metadata(
        &self,
    ) -> Result<Vec<CatalogModelWithMetadata>, Self::Error> {
        self.transact(|tx| {
            let models = crate::manager_catalog::query_catalog_models(tx)?;
            let mut metadata_map: HashMap<(HarnessId, String), CatalogModelMetadata> =
                query_all_catalog_metadata(tx)?
                    .into_iter()
                    .map(|record| ((record.harness, record.model_id), record.metadata))
                    .collect();
            Ok(models
                .into_iter()
                .map(|model| {
                    let metadata = metadata_map.remove(&(model.harness.clone(), model.id.clone()));
                    model.with_metadata(metadata)
                })
                .collect())
        })
    }

    fn replace_harness_models_with_metadata_if_allowed(
        &self,
        harness: &HarnessId,
        gate: CatalogWriteGate,
        models: &[CatalogModelWithMetadata],
    ) -> Result<bool, Self::Error> {
        let harness = harness.clone();
        let entries = models.to_vec();
        let now = unix_millis_now()?;
        self.transact(move |tx| {
            if gate == CatalogWriteGate::RequireStoredConsent
                && !crate::harness_consent::is_stored_harness_allowed_tx(tx, &harness)?
            {
                return Ok(false);
            }
            let base_models: Vec<CatalogModel> =
                entries.iter().map(|entry| entry.model.clone()).collect();
            crate::manager_catalog::replace_harness_models_tx(tx, &harness, &base_models, now)?;
            for entry in &entries {
                if let Some(metadata) = &entry.metadata {
                    upsert_catalog_metadata_tx(tx, &harness, entry.model.id.trim(), metadata, now)?;
                }
            }
            Ok(true)
        })
    }
}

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

fn opt_money_i64(
    column: &'static str,
    value: Option<MoneyAmount>,
) -> Result<Option<i64>, StoreError> {
    value
        .map(|amount| {
            let picos = amount.as_picos();
            if picos < 0 {
                return Err(LedgerError::InvalidStoredValue {
                    column,
                    raw: picos.to_string(),
                }
                .into());
            }
            i64::try_from(picos).map_err(|_| {
                LedgerError::InvalidStoredValue {
                    column,
                    raw: picos.to_string(),
                }
                .into()
            })
        })
        .transpose()
}

const UPSERT_CATALOG_METADATA_SQL: &str = "INSERT INTO catalog_model_metadata (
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
        long_context_cache_write_picos, updated_at
    ) VALUES (
        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9,
        ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19,
        ?20, ?21, ?22, ?23, ?24, ?25, ?26, ?27, ?28, ?29, ?30, ?31,
        ?32, ?33, ?34, ?35, ?36, ?37
    )
    ON CONFLICT(harness, model_id) DO UPDATE SET
        capability_source = excluded.capability_source,
        supports_tool_calls = excluded.supports_tool_calls,
        supports_structured_output = excluded.supports_structured_output,
        supports_reasoning = excluded.supports_reasoning,
        supports_native_pdf = excluded.supports_native_pdf,
        supports_prompt_caching = excluded.supports_prompt_caching,
        priced = excluded.priced,
        context_window = excluded.context_window,
        max_output_tokens = excluded.max_output_tokens,
        max_images_per_request = excluded.max_images_per_request,
        max_images_and_documents_per_request = excluded.max_images_and_documents_per_request,
        max_image_bytes = excluded.max_image_bytes,
        max_pdf_bytes = excluded.max_pdf_bytes,
        max_pdf_pages = excluded.max_pdf_pages,
        max_request_media_bytes = excluded.max_request_media_bytes,
        max_message_text_value = excluded.max_message_text_value,
        max_message_text_unit = excluded.max_message_text_unit,
        pricing_currency = excluded.pricing_currency,
        price_version = excluded.price_version,
        price_input_picos = excluded.price_input_picos,
        price_output_picos = excluded.price_output_picos,
        price_cached_input_picos = excluded.price_cached_input_picos,
        price_cache_write_picos = excluded.price_cache_write_picos,
        price_audio_input_picos = excluded.price_audio_input_picos,
        price_image_input_picos = excluded.price_image_input_picos,
        price_cached_audio_input_picos = excluded.price_cached_audio_input_picos,
        price_cached_image_input_picos = excluded.price_cached_image_input_picos,
        price_audio_output_picos = excluded.price_audio_output_picos,
        price_per_request_picos = excluded.price_per_request_picos,
        long_context_boundary = excluded.long_context_boundary,
        long_context_input_picos = excluded.long_context_input_picos,
        long_context_output_picos = excluded.long_context_output_picos,
        long_context_cached_input_picos = excluded.long_context_cached_input_picos,
        long_context_cache_write_picos = excluded.long_context_cache_write_picos,
        updated_at = excluded.updated_at;";

struct EncodedPricingParams<'a> {
    currency: Option<&'static str>,
    price_version: Option<&'a str>,
    input: Option<i64>,
    output: Option<i64>,
    cached_input: Option<i64>,
    cache_write: Option<i64>,
    audio_input: Option<i64>,
    image_input: Option<i64>,
    cached_audio_input: Option<i64>,
    cached_image_input: Option<i64>,
    audio_output: Option<i64>,
    per_request: Option<i64>,
    long_boundary: Option<i64>,
    long_input: Option<i64>,
    long_output: Option<i64>,
    long_cached_input: Option<i64>,
    long_cache_write: Option<i64>,
}

fn encode_pricing_params(
    pricing: Option<&ModelPricing>,
) -> Result<EncodedPricingParams<'_>, StoreError> {
    let long_ctx = pricing.and_then(|p| p.long_context);
    Ok(EncodedPricingParams {
        currency: pricing.map(|p| p.currency.as_str()),
        price_version: pricing.map(|p| p.price_version.as_str()),
        input: opt_money_i64("price_input_picos", pricing.and_then(|p| p.input_per_token))?,
        output: opt_money_i64(
            "price_output_picos",
            pricing.and_then(|p| p.output_per_token),
        )?,
        cached_input: opt_money_i64(
            "price_cached_input_picos",
            pricing.and_then(|p| p.cached_input_per_token),
        )?,
        cache_write: opt_money_i64(
            "price_cache_write_picos",
            pricing.and_then(|p| p.cache_write_per_token),
        )?,
        audio_input: opt_money_i64(
            "price_audio_input_picos",
            pricing.and_then(|p| p.audio_input_per_token),
        )?,
        image_input: opt_money_i64(
            "price_image_input_picos",
            pricing.and_then(|p| p.image_input_per_token),
        )?,
        cached_audio_input: opt_money_i64(
            "price_cached_audio_input_picos",
            pricing.and_then(|p| p.cached_audio_input_per_token),
        )?,
        cached_image_input: opt_money_i64(
            "price_cached_image_input_picos",
            pricing.and_then(|p| p.cached_image_input_per_token),
        )?,
        audio_output: opt_money_i64(
            "price_audio_output_picos",
            pricing.and_then(|p| p.audio_output_per_token),
        )?,
        per_request: opt_money_i64(
            "price_per_request_picos",
            pricing.and_then(|p| p.per_request),
        )?,
        long_boundary: opt_u64_i64(
            "long_context_boundary",
            long_ctx.map(|lc| lc.boundary_tokens),
        )?,
        long_input: opt_money_i64(
            "long_context_input_picos",
            long_ctx.and_then(|lc| lc.input_per_token),
        )?,
        long_output: opt_money_i64(
            "long_context_output_picos",
            long_ctx.and_then(|lc| lc.output_per_token),
        )?,
        long_cached_input: opt_money_i64(
            "long_context_cached_input_picos",
            long_ctx.and_then(|lc| lc.cached_input_per_token),
        )?,
        long_cache_write: opt_money_i64(
            "long_context_cache_write_picos",
            long_ctx.and_then(|lc| lc.cache_write_per_token),
        )?,
    })
}

pub(crate) fn upsert_catalog_metadata_tx(
    tx: &Transaction<'_>,
    harness: &HarnessId,
    model_id: &str,
    metadata: &CatalogModelMetadata,
    now: i64,
) -> Result<(), StoreError> {
    let harness_str = harness.as_str();
    let caps = &metadata.capabilities;
    let price = encode_pricing_params(metadata.pricing.as_ref())?;

    let affected = tx
        .execute(
            UPSERT_CATALOG_METADATA_SQL,
            params![
                harness_str,
                model_id,
                metadata.capability_source.as_str(),
                caps.supports_tool_calls(),
                caps.supports_structured_output(),
                caps.supports_reasoning(),
                caps.supports_native_pdf(),
                caps.supports_prompt_caching(),
                caps.priced,
                opt_u64_i64("catalog_model_metadata.context_window", caps.context_window)?,
                opt_u64_i64(
                    "catalog_model_metadata.max_output_tokens",
                    caps.max_output_tokens
                )?,
                caps.max_images_per_request.map(i64::from),
                caps.max_images_and_documents_per_request.map(i64::from),
                opt_u64_i64(
                    "catalog_model_metadata.max_image_bytes",
                    caps.max_image_bytes
                )?,
                opt_u64_i64("catalog_model_metadata.max_pdf_bytes", caps.max_pdf_bytes)?,
                caps.max_pdf_pages.map(i64::from),
                opt_u64_i64(
                    "catalog_model_metadata.max_request_media_bytes",
                    caps.max_request_media_bytes
                )?,
                opt_u64_i64(
                    "catalog_model_metadata.max_message_text_value",
                    caps.max_message_text.map(|limit| limit.value)
                )?,
                caps.max_message_text.map(|limit| limit.unit.as_str()),
                price.currency,
                price.price_version,
                price.input,
                price.output,
                price.cached_input,
                price.cache_write,
                price.audio_input,
                price.image_input,
                price.cached_audio_input,
                price.cached_image_input,
                price.audio_output,
                price.per_request,
                price.long_boundary,
                price.long_input,
                price.long_output,
                price.long_cached_input,
                price.long_cache_write,
                now,
            ],
        )
        .map_err(|source| StoreError::Query {
            operation: "upsert catalog model metadata",
            source,
        })?;
    if affected != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation: "upsert catalog model metadata",
            expected: 1,
            actual: affected,
        });
    }

    replace_catalog_metadata_sets_tx(tx, harness_str, model_id, metadata)
}

fn insert_catalog_set_row(
    tx: &Transaction<'_>,
    operation: &'static str,
    sql: &str,
    harness: &str,
    model_id: &str,
    value: &str,
) -> Result<(), StoreError> {
    let inserted = tx
        .execute(sql, params![harness, model_id, value])
        .map_err(|source| StoreError::Query { operation, source })?;
    if inserted != 1 {
        return Err(StoreError::UnexpectedRowCount {
            operation,
            expected: 1,
            actual: inserted,
        });
    }
    Ok(())
}

fn replace_catalog_metadata_sets_tx(
    tx: &Transaction<'_>,
    harness: &str,
    model_id: &str,
    metadata: &CatalogModelMetadata,
) -> Result<(), StoreError> {
    let mut cleared: usize = 0;
    for sql in [
        "DELETE FROM catalog_model_modalities WHERE harness = ?1 AND model_id = ?2;",
        "DELETE FROM catalog_model_request_kinds WHERE harness = ?1 AND model_id = ?2;",
        "DELETE FROM catalog_model_wire_formats WHERE harness = ?1 AND model_id = ?2;",
        "DELETE FROM catalog_model_specializations WHERE harness = ?1 AND model_id = ?2;",
    ] {
        cleared += tx
            .execute(sql, params![harness, model_id])
            .map_err(|source| StoreError::Query {
                operation: "clear catalog metadata sets",
                source,
            })?;
    }
    tracing::debug!(harness, model_id, cleared, "cleared catalog metadata sets");

    let caps = &metadata.capabilities;
    for modality in &caps.input_modalities {
        insert_catalog_set_row(
            tx,
            "insert catalog input modality",
            "INSERT INTO catalog_model_modalities (harness, model_id, direction, modality)
             VALUES (?1, ?2, 'input', ?3);",
            harness,
            model_id,
            modality.as_str(),
        )?;
    }
    for modality in &caps.output_modalities {
        insert_catalog_set_row(
            tx,
            "insert catalog output modality",
            "INSERT INTO catalog_model_modalities (harness, model_id, direction, modality)
             VALUES (?1, ?2, 'output', ?3);",
            harness,
            model_id,
            modality.as_str(),
        )?;
    }
    for kind in &caps.request_kinds {
        insert_catalog_set_row(
            tx,
            "insert catalog request kind",
            "INSERT INTO catalog_model_request_kinds (harness, model_id, request_kind)
             VALUES (?1, ?2, ?3);",
            harness,
            model_id,
            kind.as_str(),
        )?;
    }
    for format in &caps.supported_wire_formats {
        insert_catalog_set_row(
            tx,
            "insert catalog wire format",
            "INSERT INTO catalog_model_wire_formats (harness, model_id, wire_format)
             VALUES (?1, ?2, ?3);",
            harness,
            model_id,
            format.as_str(),
        )?;
    }
    for spec in &caps.specializations {
        insert_catalog_set_row(
            tx,
            "insert catalog specialization",
            "INSERT INTO catalog_model_specializations (harness, model_id, specialization)
             VALUES (?1, ?2, ?3);",
            harness,
            model_id,
            spec.as_str(),
        )?;
    }
    Ok(())
}
