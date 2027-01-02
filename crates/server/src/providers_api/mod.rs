// SPDX-License-Identifier: AGPL-3.0-only

mod catalog_ingest;
mod csrf;
mod probe;
#[cfg(test)]
mod security_tests;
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
    CreateProviderInstanceRequest, HarnessId, NullablePatch, ProviderActionResponse,
    ProviderHeaderPatchDto, ProviderInstanceSummaryDto, ProvidersSettingsResponse,
    UpdateProviderInstanceRequest,
};
use beamshift_core::access::Permission;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::llm::{
    NewProviderInstance, NormalizedBaseUrl, ProviderInstanceConfig, ProviderInstanceStore,
    SecretString,
};
use beamshift_store::{ProviderInstanceAtomicUpdate, ProviderSecretAction, SqliteStore};
use tokio::task;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::http_ranges::set_header;
use crate::model_execution::{LlmProviderRuntime, ProviderRegistry};
use crate::routes::ServerContext;

use catalog_ingest::{build_provider_summary, count_provider_models, list_provider_summaries};
use csrf::{EmptyProviderActionBody, enforce_same_origin_mutations};
use probe::execute_provider_probe;
pub(crate) use validation::map_provider_store_error;
use validation::{
    enforce_provider_count_limit, parse_base_url, parse_header_patches, parse_headers,
    parse_optional_secret, require_non_empty_display_name, resolve_new_provider_id,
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
        .layer(middleware::from_fn(enforce_same_origin_mutations))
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
    let base_url = parse_base_url(&payload.base_url)?;
    let custom_headers = parse_headers(&payload.custom_headers, payload.kind)?;
    let api_key = parse_optional_secret(payload.api_key)?;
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
        enforce_provider_count_limit(store)?;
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

struct ParsedProviderUpdate {
    display_name: Option<String>,
    base_url: Option<NormalizedBaseUrl>,
    header_patches: Option<Vec<ProviderHeaderPatchDto>>,
    new_api_key: Option<SecretString>,
    clear_api_key: bool,
    enabled: Option<bool>,
    default_wire_format: NullablePatch<beamshift_contracts::llm::WireFormat>,
    declared_capabilities: NullablePatch<beamshift_contracts::llm::DeclaredCapabilities>,
}

struct UpdateOutcome {
    summary: ProviderInstanceSummaryDto,
    cancel_active_turns: bool,
}

fn apply_provider_update_in_store(
    store: &SqliteStore,
    id: &ProviderInstanceId,
    update: ParsedProviderUpdate,
    runtime: &LlmProviderRuntime,
    providers: &ProviderRegistry,
) -> Result<UpdateOutcome, ApiError> {
    let Some(existing) = store
        .get_provider_instance(id)
        .map_err(map_provider_store_error)?
    else {
        return Err(ApiError::not_found(
            "provider_not_found",
            "Provider instance not found.",
        ));
    };

    let mut next_config = existing.config.clone();
    if let Some(url) = update.base_url {
        next_config.base_url = url;
    }
    if let Some(ref patches) = update.header_patches {
        next_config.custom_headers =
            parse_header_patches(&existing.config.custom_headers, patches, existing.kind)?;
    }
    match update.default_wire_format {
        NullablePatch::Unchanged => {}
        NullablePatch::Clear => next_config.default_wire_format = None,
        NullablePatch::Set(wire) => next_config.default_wire_format = Some(wire),
    }
    match update.declared_capabilities {
        NullablePatch::Unchanged => {}
        NullablePatch::Clear => next_config.declared_capabilities = None,
        NullablePatch::Set(declared) => next_config.declared_capabilities = Some(declared),
    }

    let next_enabled = update.enabled.unwrap_or(existing.enabled);
    let secret_action = if update.clear_api_key {
        ProviderSecretAction::Clear
    } else if let Some(secret) = update.new_api_key {
        ProviderSecretAction::Replace(secret)
    } else {
        ProviderSecretAction::Keep
    };

    let secret_changed = matches!(secret_action, ProviderSecretAction::Replace(_))
        || (matches!(secret_action, ProviderSecretAction::Clear) && existing.has_api_key);
    let endpoint_or_headers_changed = next_config.base_url != existing.config.base_url
        || next_config.custom_headers != existing.config.custom_headers;
    let config_changed = next_config != existing.config || secret_changed;
    let disabled_now = existing.enabled && !next_enabled;
    let cancel_active_turns = disabled_now || secret_changed || endpoint_or_headers_changed;
    let should_evict_runtime = config_changed || update.enabled == Some(false);

    let atomic = ProviderInstanceAtomicUpdate {
        id: existing.id.clone(),
        display_name: update.display_name.unwrap_or(existing.display_name),
        enabled: next_enabled,
        config: next_config,
        secret_action,
    };
    let Some(record) = store
        .update_provider_instance_atomic(&atomic)
        .map_err(map_provider_store_error)?
    else {
        return Err(ApiError::not_found(
            "provider_not_found",
            "Provider instance not found.",
        ));
    };

    let removed = providers.unregister_backend(&existing.id);
    tracing::debug!(
        provider_instance_id = existing.id.as_str(),
        removed,
        "invalidated cached provider backend after update"
    );
    if should_evict_runtime {
        runtime.evict_instance(&existing.id);
    }
    let model_count = count_provider_models(store, &existing.id).map_err(ApiError::from_store)?;
    Ok(UpdateOutcome {
        summary: build_provider_summary(&record, model_count, runtime),
        cancel_active_turns,
    })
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
            .map(parse_base_url)
            .transpose()?,
        header_patches: payload.custom_headers,
        new_api_key: if payload.clear_api_key {
            None
        } else {
            parse_optional_secret(payload.api_key)?
        },
        clear_api_key: payload.clear_api_key,
        enabled: payload.enabled,
        default_wire_format: payload.default_wire_format,
        declared_capabilities: payload.declared_capabilities,
    };
    let runtime = Arc::clone(context.llm_providers());
    let providers = Arc::clone(context.provider_registry());
    let id_for_store = id.clone();

    let outcome = run_storage(&context.store, move |store| {
        apply_provider_update_in_store(store, &id_for_store, update, &runtime, &providers)
    })
    .await?;

    if outcome.cancel_active_turns
        && let Ok(harness_id) = HarnessId::parse(id.as_str())
    {
        context
            .manager_runner
            .cancel_turns_for_harness(&harness_id)
            .await;
    }

    notify_catalog_changed(&context);
    Ok(Json(outcome.summary))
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
            .delete_provider_instance_atomic(&id_clone)
            .map_err(map_provider_store_error)?;
        if !deleted {
            return Ok(false);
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

    if let Ok(harness_id) = HarnessId::parse(id.as_str()) {
        context
            .manager_runner
            .cancel_turns_for_harness(&harness_id)
            .await;
    }

    notify_catalog_changed(&context);
    Ok(StatusCode::NO_CONTENT)
}

pub async fn test_provider(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Path(raw_id): Path<String>,
    Json(body): Json<EmptyProviderActionBody>,
) -> Result<Json<ProviderActionResponse>, ApiError> {
    let EmptyProviderActionBody {} = body;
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
    Json(body): Json<EmptyProviderActionBody>,
) -> Result<Json<ProviderActionResponse>, ApiError> {
    let EmptyProviderActionBody {} = body;
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let id = ProviderInstanceId::parse(&raw_id)
        .map_err(|err| ApiError::bad_request("invalid_provider_id", err.to_string()))?;
    let response = execute_provider_probe(&context, id, true).await?;
    notify_catalog_changed(&context);
    Ok(Json(response))
}

fn notify_catalog_changed(context: &ServerContext) {
    context.bus.push(ChangeSignal::scoped(
        ChangeTopic::Catalog,
        ChangeScope::Catalog,
    ));
}

pub(super) async fn run_storage<T, F>(store: &Arc<SqliteStore>, work: F) -> Result<T, ApiError>
where
    T: Send + 'static,
    F: FnOnce(&SqliteStore) -> Result<T, ApiError> + Send + 'static,
{
    let store = Arc::clone(store);
    task::spawn_blocking(move || work(&store))
        .await
        .map_err(|_| ApiError::internal("storage task failed"))?
}
