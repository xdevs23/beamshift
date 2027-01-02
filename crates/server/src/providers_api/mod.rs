// SPDX-License-Identifier: AGPL-3.0-only

mod catalog_ingest;
#[cfg(test)]
mod tests;
mod validation;

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Path, Request, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderValue, StatusCode};
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, patch, post};
use beamshift_contracts::llm::ProviderInstanceId;
use beamshift_contracts::{
    CreateProviderInstanceRequest, HarnessId, ProviderActionResponse, ProviderInstanceSummaryDto,
    ProvidersSettingsResponse, UpdateProviderInstanceRequest,
};
use beamshift_core::access::Permission;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::llm::{
    NewProviderInstance, NormalizedBaseUrl, ProviderInstanceConfig, ProviderInstanceStore,
    SecretString,
};
use beamshift_core::manager_catalog::{CatalogModelMetadataStore, CatalogWriteGate};
use beamshift_store::SqliteStore;
use tokio::task;
use tokio_util::sync::CancellationToken;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::http_ranges::set_header;
use crate::model_execution::{LlmProviderRuntime, ProviderRegistry};
use crate::routes::ServerContext;

use catalog_ingest::{
    build_provider_summary, count_provider_models, discovered_models_to_catalog_entries,
    endpoint_caps_to_dto, list_provider_summaries, sanitize_error_message,
};
use validation::{
    map_config_error, map_provider_store_error, parse_headers, parse_optional_secret,
    require_non_empty_display_name, resolve_new_provider_id,
};

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            "/api/settings/providers",
            get(list_providers).post(create_provider),
        )
        .route(
            "/api/settings/providers/{id}",
            patch(update_provider).delete(delete_provider),
        )
        .route("/api/settings/providers/{id}/test", post(test_provider))
        .route(
            "/api/settings/providers/{id}/refresh",
            post(refresh_provider),
        )
        .layer(middleware::from_fn(attach_no_store_header))
}

async fn attach_no_store_header(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    set_header(
        response.headers_mut(),
        CACHE_CONTROL,
        HeaderValue::from_static("no-store"),
    );
    response
}

pub async fn list_providers(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<ProvidersSettingsResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let runtime = Arc::clone(context.llm_providers());
    let providers = run_storage(&context.store, move |store| {
        list_provider_summaries(store, &runtime)
    })
    .await?;
    Ok(Json(ProvidersSettingsResponse { providers }))
}

pub async fn create_provider(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<CreateProviderInstanceRequest>,
) -> Result<(StatusCode, Json<ProviderInstanceSummaryDto>), ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let display_name = require_non_empty_display_name(&payload.display_name)?;
    let base_url =
        NormalizedBaseUrl::parse(&payload.base_url).map_err(|err| map_config_error(&err))?;
    let custom_headers = parse_headers(&payload.custom_headers)?;
    let api_key = parse_optional_secret(payload.api_key);
    let explicit_id = payload
        .id
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ProviderInstanceId::parse)
        .transpose()
        .map_err(|err| ApiError::bad_request("invalid_provider_id", err.to_string()))?;

    let harnesses = Arc::clone(&context.harnesses);
    let runtime = Arc::clone(context.llm_providers());
    let kind = payload.kind;
    let enabled = payload.enabled;
    let default_wire_format = payload.default_wire_format;
    let declared_capabilities = payload.declared_capabilities;

    let created = run_storage(&context.store, move |store| {
        let id = resolve_new_provider_id(store, &harnesses, explicit_id, &display_name, kind)?;
        let new_instance = NewProviderInstance {
            id,
            kind,
            display_name,
            enabled,
            config: ProviderInstanceConfig {
                base_url,
                custom_headers,
                default_wire_format,
                declared_capabilities,
            },
            api_key,
        };
        let record = store
            .upsert_provider_instance(&new_instance)
            .map_err(map_provider_store_error)?;
        Ok(build_provider_summary(&record, 0, &runtime))
    })
    .await?;

    notify_catalog_changed(&context);
    Ok((StatusCode::CREATED, Json(created)))
}

enum PatchField<T> {
    Unchanged,
    Replace(Option<T>),
}

impl<T> From<Option<Option<T>>> for PatchField<T> {
    fn from(value: Option<Option<T>>) -> Self {
        match value {
            None => Self::Unchanged,
            Some(inner) => Self::Replace(inner),
        }
    }
}

struct ParsedProviderUpdate {
    display_name: Option<String>,
    base_url: Option<NormalizedBaseUrl>,
    headers: Option<Vec<beamshift_core::llm::ProviderHeader>>,
    new_api_key: Option<beamshift_core::llm::SecretString>,
    clear_api_key: bool,
    enabled: Option<bool>,
    default_wire_format: PatchField<beamshift_contracts::llm::WireFormat>,
    declared_capabilities: PatchField<beamshift_contracts::llm::DeclaredCapabilities>,
}

fn apply_provider_update_in_store(
    store: &beamshift_store::SqliteStore,
    id: &ProviderInstanceId,
    update: ParsedProviderUpdate,
    runtime: &LlmProviderRuntime,
    providers: &ProviderRegistry,
) -> Result<ProviderInstanceSummaryDto, ApiError> {
    let Some(existing) = store
        .get_provider_instance(id)
        .map_err(map_provider_store_error)?
    else {
        return Err(ApiError::not_found(
            "provider_not_found",
            "Provider instance not found.",
        ));
    };
    let mut config = existing.config;
    let config_changed = update.base_url.is_some()
        || update.headers.is_some()
        || matches!(update.default_wire_format, PatchField::Replace(_))
        || matches!(update.declared_capabilities, PatchField::Replace(_))
        || update.new_api_key.is_some()
        || update.clear_api_key;
    if let Some(url) = update.base_url {
        config.base_url = url;
    }
    if let Some(headers) = update.headers {
        config.custom_headers = headers;
    }
    if let PatchField::Replace(wire) = update.default_wire_format {
        config.default_wire_format = wire;
    }
    if let PatchField::Replace(declared) = update.declared_capabilities {
        config.declared_capabilities = declared;
    }
    let next = NewProviderInstance {
        id: existing.id.clone(),
        kind: existing.kind,
        display_name: update.display_name.unwrap_or(existing.display_name),
        enabled: update.enabled.unwrap_or(existing.enabled),
        config,
        api_key: update.new_api_key,
    };
    let mut record = store
        .upsert_provider_instance(&next)
        .map_err(map_provider_store_error)?;
    if update.clear_api_key
        && store
            .set_provider_instance_secret(&existing.id, None)
            .map_err(map_provider_store_error)?
        && let Some(reloaded) = store
            .get_provider_instance(&existing.id)
            .map_err(map_provider_store_error)?
    {
        record = reloaded;
    }
    let removed = providers.unregister_backend(&existing.id);
    tracing::debug!(
        provider_instance_id = existing.id.as_str(),
        removed,
        "invalidated cached provider backend after update"
    );
    if config_changed {
        runtime.evict_instance(&existing.id);
    }
    let model_count = count_provider_models(store, &existing.id).map_err(ApiError::from_store)?;
    Ok(build_provider_summary(&record, model_count, runtime))
}

pub async fn update_provider(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_id): Path<String>,
    Json(payload): Json<UpdateProviderInstanceRequest>,
) -> Result<Json<ProviderInstanceSummaryDto>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let id = ProviderInstanceId::parse(&raw_id)
        .map_err(|err| ApiError::bad_request("invalid_provider_id", err.to_string()))?;
    let update = ParsedProviderUpdate {
        display_name: payload
            .display_name
            .as_deref()
            .map(require_non_empty_display_name)
            .transpose()?,
        base_url: payload
            .base_url
            .as_deref()
            .map(NormalizedBaseUrl::parse)
            .transpose()
            .map_err(|err| map_config_error(&err))?,
        headers: payload
            .custom_headers
            .as_deref()
            .map(parse_headers)
            .transpose()?,
        new_api_key: if payload.clear_api_key {
            None
        } else {
            parse_optional_secret(payload.api_key)
        },
        clear_api_key: payload.clear_api_key,
        enabled: payload.enabled,
        default_wire_format: PatchField::from(payload.default_wire_format),
        declared_capabilities: PatchField::from(payload.declared_capabilities),
    };
    let runtime = Arc::clone(context.llm_providers());
    let providers = Arc::clone(context.provider_registry());

    let summary = run_storage(&context.store, move |store| {
        apply_provider_update_in_store(store, &id, update, &runtime, &providers)
    })
    .await?;

    notify_catalog_changed(&context);
    Ok(Json(summary))
}

pub async fn delete_provider(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_id): Path<String>,
) -> Result<StatusCode, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let id = ProviderInstanceId::parse(&raw_id)
        .map_err(|err| ApiError::bad_request("invalid_provider_id", err.to_string()))?;

    let id_clone = id.clone();
    let runtime = Arc::clone(context.llm_providers());
    let providers = Arc::clone(context.provider_registry());

    let deleted = run_storage(&context.store, move |store| {
        let deleted = store
            .delete_provider_instance(&id_clone)
            .map_err(map_provider_store_error)?;
        if !deleted {
            return Ok(false);
        }
        if let Ok(harness_id) = HarnessId::parse(id_clone.as_str()) {
            let cleared = store
                .replace_harness_models_with_metadata_if_allowed(
                    &harness_id,
                    CatalogWriteGate::Unconditional,
                    &[],
                )
                .map_err(ApiError::from_store)?;
            tracing::debug!(
                provider_instance_id = id_clone.as_str(),
                cleared,
                "cleared catalog models for deleted provider"
            );
        }
        let removed = providers.unregister_backend(&id_clone);
        tracing::debug!(
            provider_instance_id = id_clone.as_str(),
            removed,
            "unregistered deleted provider backend"
        );
        runtime.evict_instance(&id_clone);
        Ok(true)
    })
    .await?;

    if !deleted {
        return Err(ApiError::not_found(
            "provider_not_found",
            "Provider instance not found.",
        ));
    }

    notify_catalog_changed(&context);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn test_provider(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_id): Path<String>,
) -> Result<Json<ProviderActionResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let id = ProviderInstanceId::parse(&raw_id)
        .map_err(|err| ApiError::bad_request("invalid_provider_id", err.to_string()))?;
    let response = execute_provider_probe(&context, id, false).await?;
    Ok(Json(response))
}

pub async fn refresh_provider(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_id): Path<String>,
) -> Result<Json<ProviderActionResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let id = ProviderInstanceId::parse(&raw_id)
        .map_err(|err| ApiError::bad_request("invalid_provider_id", err.to_string()))?;
    let response = execute_provider_probe(&context, id, true).await?;
    notify_catalog_changed(&context);
    Ok(Json(response))
}

async fn execute_provider_probe(
    context: &ServerContext,
    id: ProviderInstanceId,
    persist_catalog: bool,
) -> Result<ProviderActionResponse, ApiError> {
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

    let runtime = Arc::clone(context.llm_providers());
    let wire = runtime.build_wire(&record, secret.clone()).map_err(|err| {
        let msg = sanitize_error_message(
            &err.to_string(),
            secret.as_ref().map(SecretString::expose_secret),
        );
        ApiError::bad_request("provider_config_invalid", msg)
    })?;

    let (endpoint_caps, discovered_models) = runtime
        .autodiscovery()
        .discover(&wire, true, CancellationToken::new())
        .await
        .map_err(|err| {
            let msg = sanitize_error_message(
                &err.to_string(),
                secret.as_ref().map(SecretString::expose_secret),
            );
            ApiError::bad_gateway("provider_discovery_failed", msg)
        })?;

    let discovered_count = discovered_models.len();
    let harness_id = HarnessId::parse(record.id.as_str())
        .map_err(|err| ApiError::bad_request("invalid_provider_id", err.to_string()))?;

    let record_for_save = record.clone();
    let runtime_for_summary = Arc::clone(&runtime);
    let summary = run_storage(&context.store, move |store| {
        if persist_catalog {
            let entries = discovered_models_to_catalog_entries(
                &harness_id,
                &record_for_save,
                &discovered_models,
            );
            let saved = store
                .replace_harness_models_with_metadata_if_allowed(
                    &harness_id,
                    CatalogWriteGate::Unconditional,
                    &entries,
                )
                .map_err(ApiError::from_store)?;
            tracing::debug!(
                provider_instance_id = record_for_save.id.as_str(),
                saved,
                model_count = entries.len(),
                "persisted discovered provider catalog models"
            );
        }
        let model_count =
            count_provider_models(store, &record_for_save.id).map_err(ApiError::from_store)?;
        Ok(build_provider_summary(
            &record_for_save,
            model_count,
            &runtime_for_summary,
        ))
    })
    .await?;

    let discovered_dto = endpoint_caps_to_dto(&endpoint_caps);
    let message = if persist_catalog {
        format!(
            "Refreshed {discovered_count} models from {}",
            record.display_name
        )
    } else {
        format!(
            "Connected to {} ({discovered_count} models discovered)",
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

fn notify_catalog_changed(context: &ServerContext) {
    context.bus.push(ChangeSignal::scoped(
        ChangeTopic::Catalog,
        ChangeScope::Catalog,
    ));
}

async fn run_storage<T, F>(store: &Arc<SqliteStore>, work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&SqliteStore) -> Result<T, ApiError> + Send + 'static,
{
    let store = Arc::clone(store);
    task::spawn_blocking(move || work(&store))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
}
