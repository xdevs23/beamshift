// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;
use std::time::Duration;

use beamshift_contracts::llm::ProviderInstanceId;
use beamshift_contracts::{HarnessId, ProviderActionResponse, ProviderInstanceSummaryDto};
use beamshift_core::llm::{ProviderInstanceRecord, ProviderInstanceStore, SecretString};
use beamshift_core::manager_catalog::CatalogModelWithMetadata;
use beamshift_store::SqliteStore;
use tokio::time;
use tokio_util::sync::CancellationToken;

use crate::api::ApiError;
use crate::model_execution::LlmProviderRuntime;
use crate::routes::ServerContext;

use super::catalog_ingest::{
    build_provider_summary, count_provider_models, discovered_models_to_catalog_entries,
    endpoint_caps_to_dto, sanitize_error_message,
};
use super::run_storage;
use super::validation::map_provider_store_error;

const PROVIDER_PROBE_TIMEOUT: Duration = Duration::from_secs(30);

pub(super) async fn execute_provider_probe(
    context: &ServerContext,
    id: ProviderInstanceId,
    persist_catalog: bool,
) -> Result<ProviderActionResponse, ApiError> {
    let runtime = Arc::clone(context.llm_providers());
    let Some(flight_guard) = runtime.probe_gate().try_claim_single_flight(&id) else {
        return Err(ApiError::conflict(
            "provider_probe_in_flight",
            "A probe or refresh is already in progress for this provider.",
        ));
    };

    let cancel = CancellationToken::new();
    let probe_result = time::timeout(
        PROVIDER_PROBE_TIMEOUT,
        run_provider_probe_inner(context, &runtime, id, persist_catalog, cancel.clone()),
    )
    .await;
    drop(flight_guard);

    if let Ok(result) = probe_result {
        result
    } else {
        cancel.cancel();
        Err(ApiError::gateway_timeout(
            "provider_probe_timeout",
            "Provider probe timed out.",
        ))
    }
}

fn persist_or_verify_probe_result(
    store: &SqliteStore,
    record: &ProviderInstanceRecord,
    runtime: &LlmProviderRuntime,
    entries: &[CatalogModelWithMetadata],
    persist_catalog: bool,
) -> Result<ProviderInstanceSummaryDto, ApiError> {
    if persist_catalog {
        let saved = store
            .replace_provider_catalog_if_unchanged(&record.id, record.updated_at, entries)
            .map_err(ApiError::from_store)?;
        if !saved {
            runtime.evict_instance(&record.id);
            return Err(ApiError::conflict(
                "provider_modified_during_probe",
                "Provider changed during refresh. Retry the refresh.",
            ));
        }
        tracing::debug!(
            provider_instance_id = record.id.as_str(),
            model_count = entries.len(),
            "persisted discovered provider catalog models"
        );
    } else {
        let current = store
            .get_provider_instance(&record.id)
            .map_err(map_provider_store_error)?;
        match current {
            None => {
                runtime.evict_instance(&record.id);
                return Err(ApiError::not_found(
                    "provider_not_found",
                    "Provider instance not found.",
                ));
            }
            Some(ref latest) if latest.updated_at != record.updated_at => {
                runtime.evict_instance(&record.id);
                return Err(ApiError::conflict(
                    "provider_modified_during_probe",
                    "Provider changed during connection test. Retry the test.",
                ));
            }
            Some(_) => {}
        }
    }
    let model_count = count_provider_models(store, &record.id).map_err(ApiError::from_store)?;
    Ok(build_provider_summary(record, model_count, runtime))
}

async fn run_provider_probe_inner(
    context: &ServerContext,
    runtime: &Arc<LlmProviderRuntime>,
    id: ProviderInstanceId,
    persist_catalog: bool,
    cancel: CancellationToken,
) -> Result<ProviderActionResponse, ApiError> {
    let Some(permit) = runtime.probe_gate().acquire_permit().await else {
        return Err(ApiError::unavailable(
            "provider_probe_unavailable",
            "Provider probe queue is unavailable.",
        ));
    };

    let id_load = id.clone();
    let (record, secret) = run_storage(&context.store, move |store| {
        let Some(record) = store
            .get_provider_instance(&id_load)
            .map_err(map_provider_store_error)?
        else {
            return Err(ApiError::not_found(
                "provider_not_found",
                "Provider instance not found.",
            ));
        };
        let secret = store
            .get_provider_instance_secret(&id_load)
            .map_err(map_provider_store_error)?;
        Ok((record, secret))
    })
    .await?;

    let wire = runtime.build_wire(&record, secret.clone()).map_err(|err| {
        let msg = sanitize_error_message(
            &err.to_string(),
            secret.as_ref().map(SecretString::expose_secret),
            &record.config.custom_headers,
        );
        ApiError::bad_request("provider_config_invalid", msg)
    })?;

    let (endpoint_caps, discovered_models) = runtime
        .autodiscovery()
        .discover(&wire, true, cancel)
        .await
        .map_err(|err| {
            let msg = sanitize_error_message(
                &err.to_string(),
                secret.as_ref().map(SecretString::expose_secret),
                &record.config.custom_headers,
            );
            ApiError::bad_gateway("provider_discovery_failed", msg)
        })?;
    drop(permit);

    let harness_id = HarnessId::parse(record.id.as_str())
        .map_err(|err| ApiError::bad_request("invalid_provider_id", err.to_string()))?;
    let entries = discovered_models_to_catalog_entries(&harness_id, &record, &discovered_models);
    let discovered_count = entries.len();

    let record_for_save = record.clone();
    let runtime_for_summary = Arc::clone(runtime);
    let summary = run_storage(&context.store, move |store| {
        persist_or_verify_probe_result(
            store,
            &record_for_save,
            &runtime_for_summary,
            &entries,
            persist_catalog,
        )
    })
    .await?;

    let discovered_dto = endpoint_caps_to_dto(&endpoint_caps);
    let model_word = if discovered_count == 1 {
        "model"
    } else {
        "models"
    };
    let message = if persist_catalog {
        format!(
            "Refreshed {discovered_count} {model_word} from {}",
            record.display_name
        )
    } else {
        format!(
            "Connected to {} ({discovered_count} {model_word} discovered)",
            record.display_name
        )
    };
    Ok(ProviderActionResponse {
        provider: summary,
        discovered_capabilities: discovered_dto,
        model_count: discovered_count,
        message,
    })
}
