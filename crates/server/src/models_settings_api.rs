// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::HeaderValue;
use axum::http::header::CACHE_CONTROL;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::{get, put};
use beamshift_contracts::{
    CuratedModelEntryDto, DeleteCustomModelRequest, HarnessId, ModelEntrySourceWire,
    ModelsSettingsHarnessDto, ModelsSettingsResponse, ReasoningEffortLevel,
    UpdateDiscoveredModelRequest, UpdateModelsPolicyRequest, UpsertCustomModelRequest,
    normalize_custom_model_slug,
};
use beamshift_core::access::Permission;
use beamshift_core::ledger::ReasoningEffort;
use beamshift_core::manager_catalog::{CatalogModel, ManagerCatalogStore};
use beamshift_core::model_curation::{
    CustomModelEntrySpec, DiscoveredModelOverrideSpec, ModelCurationConfig, ModelCurationEntry,
    ModelCurationSource, ModelCurationStore,
};
use beamshift_store::SqliteStore;
use tokio::task;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::harness_policy::HarnessPolicy;
use crate::http_ranges::set_header;
use crate::manager_catalog::{effort_to_wire, wire_to_effort};
use crate::routes::ServerContext;

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route("/api/settings/models", get(get_models_settings))
        .route("/api/settings/models/policy", put(set_models_policy))
        .route(
            "/api/settings/models/discovered",
            put(update_discovered_model),
        )
        .route(
            "/api/settings/models/custom",
            put(upsert_custom_model).delete(delete_custom_model),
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

pub async fn get_models_settings(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<ModelsSettingsResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let harnesses = Arc::clone(&context.harnesses);
    let snapshot = run_storage(&context.store, move |store| {
        build_snapshot(store, &harnesses)
    })
    .await?;
    Ok(Json(snapshot))
}

pub async fn set_models_policy(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<UpdateModelsPolicyRequest>,
) -> Result<Json<ModelsSettingsResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let harnesses = Arc::clone(&context.harnesses);
    let snapshot = run_storage(&context.store, move |store| {
        let curation = store
            .set_model_curation_enforce_allowlist(payload.enforce_allowlist)
            .map_err(ApiError::from_store)?;
        build_snapshot_with_curation(store, &harnesses, &curation)
    })
    .await?;
    Ok(Json(snapshot))
}

pub async fn update_discovered_model(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<UpdateDiscoveredModelRequest>,
) -> Result<Json<ModelsSettingsResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let harnesses = Arc::clone(&context.harnesses);
    let snapshot = run_storage(&context.store, move |store| {
        if !harnesses.is_registered(&payload.harness) {
            return Err(ApiError::bad_request("unknown_harness", "Unknown harness."));
        }
        let model_id = payload.model_id.trim();
        if model_id.is_empty() {
            return Err(ApiError::bad_request(
                "invalid_model",
                "Invalid model identifier.",
            ));
        }
        let discovered = store.list_catalog_models().map_err(ApiError::from_store)?;
        if !discovered
            .iter()
            .any(|model| model.harness == payload.harness && model.id == model_id)
        {
            return Err(ApiError::not_found(
                "unknown_model",
                "Discovered model not found.",
            ));
        }
        let display_name = payload
            .display_name
            .as_deref()
            .map(str::trim)
            .filter(|value| !value.is_empty())
            .map(str::to_owned);
        let curation = store
            .upsert_discovered_model_override(&DiscoveredModelOverrideSpec {
                harness: payload.harness,
                model_id: model_id.to_owned(),
                enabled: payload.enabled,
                display_name,
            })
            .map_err(ApiError::from_store)?;
        build_snapshot_with_curation(store, &harnesses, &curation)
    })
    .await?;
    Ok(Json(snapshot))
}

pub async fn upsert_custom_model(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<UpsertCustomModelRequest>,
) -> Result<Json<ModelsSettingsResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let harnesses = Arc::clone(&context.harnesses);
    let snapshot = run_storage(&context.store, move |store| {
        let spec = validate_custom_model_request(&harnesses, payload)?;
        let curation = store
            .upsert_custom_model_entry(&spec)
            .map_err(ApiError::from_store)?;
        build_snapshot_with_curation(store, &harnesses, &curation)
    })
    .await?;
    Ok(Json(snapshot))
}

pub async fn delete_custom_model(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<DeleteCustomModelRequest>,
) -> Result<Json<ModelsSettingsResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let harnesses = Arc::clone(&context.harnesses);
    let snapshot = run_storage(&context.store, move |store| {
        if !harnesses.is_registered(&payload.harness) {
            return Err(ApiError::bad_request("unknown_harness", "Unknown harness."));
        }
        let model_id = payload.model_id.trim();
        if model_id.is_empty() {
            return Err(ApiError::bad_request(
                "invalid_model",
                "Invalid model identifier.",
            ));
        }
        let deleted = store
            .delete_custom_model_entry(&payload.harness, model_id)
            .map_err(ApiError::from_store)?;
        if !deleted {
            return Err(ApiError::not_found(
                "custom_model_not_found",
                "Custom model entry not found.",
            ));
        }
        build_snapshot(store, &harnesses)
    })
    .await?;
    Ok(Json(snapshot))
}

fn validate_custom_model_request(
    harnesses: &HarnessPolicy,
    payload: UpsertCustomModelRequest,
) -> Result<CustomModelEntrySpec, ApiError> {
    if !harnesses.is_registered(&payload.harness) {
        return Err(ApiError::bad_request("unknown_harness", "Unknown harness."));
    }
    let Some(slug) = normalize_custom_model_slug(&payload.model_id) else {
        return Err(ApiError::bad_request(
            "invalid_model",
            "Invalid model identifier.",
        ));
    };
    let default_effort = wire_to_effort(payload.default_effort)
        .map_err(|err| ApiError::bad_request(err.api_code(), err.user_message()))?;
    if payload.supported_efforts.is_empty() {
        return Err(ApiError::bad_request(
            "invalid_efforts",
            "Select at least one supported reasoning effort.",
        ));
    }
    let mut seen = HashSet::new();
    let mut supported_efforts = Vec::with_capacity(payload.supported_efforts.len());
    for raw in payload.supported_efforts {
        let effort = wire_to_effort(raw)
            .map_err(|err| ApiError::bad_request(err.api_code(), err.user_message()))?;
        if seen.insert(effort) {
            supported_efforts.push(effort);
        }
    }
    if !supported_efforts.contains(&default_effort) {
        return Err(ApiError::bad_request(
            "unsupported_reasoning_effort",
            "Default reasoning effort must be one of the supported efforts.",
        ));
    }
    Ok(CustomModelEntrySpec {
        harness: payload.harness,
        model_id: slug.to_owned(),
        enabled: payload.enabled,
        display_name: trim_optional(payload.display_name.as_deref()),
        provider: trim_optional(payload.provider.as_deref()),
        context: trim_optional(payload.context.as_deref()),
        default_effort,
        supported_efforts,
    })
}

fn trim_optional(value: Option<&str>) -> Option<String> {
    value
        .map(str::trim)
        .filter(|trimmed| !trimmed.is_empty())
        .map(str::to_owned)
}

fn build_snapshot(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
) -> Result<ModelsSettingsResponse, ApiError> {
    let curation = store
        .get_model_curation_config()
        .map_err(ApiError::from_store)?;
    build_snapshot_with_curation(store, harnesses, &curation)
}

fn build_snapshot_with_curation(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    curation: &ModelCurationConfig,
) -> Result<ModelsSettingsResponse, ApiError> {
    let allowed = harnesses
        .allowed_harnesses(store)
        .map_err(ApiError::from_store)?;
    let discovered = store.list_catalog_models().map_err(ApiError::from_store)?;

    let harness_dtos = harnesses
        .manager_harness_dtos(&allowed, &[])
        .into_iter()
        .map(|entry| ModelsSettingsHarnessDto {
            id: entry.id,
            display_name: entry.display_name,
            short_label: entry.short_label,
            allowed: entry.allowed,
        })
        .collect();

    let models = assemble_settings_models(harnesses, &discovered, curation);
    Ok(ModelsSettingsResponse {
        enforce_allowlist: curation.enforce_allowlist,
        harnesses: harness_dtos,
        models,
    })
}

fn assemble_settings_models(
    harnesses: &HarnessPolicy,
    discovered: &[CatalogModel],
    config: &ModelCurationConfig,
) -> Vec<CuratedModelEntryDto> {
    let entries_by_key: HashMap<(&HarnessId, &str), &ModelCurationEntry> = config
        .entries
        .iter()
        .map(|entry| ((&entry.harness, entry.model_id.as_str()), entry))
        .collect();
    let mut seen: HashSet<(&HarnessId, &str)> = HashSet::with_capacity(discovered.len());
    let mut out = Vec::with_capacity(discovered.len() + config.entries.len());

    let mut sorted_discovered: Vec<&CatalogModel> = discovered.iter().collect();
    sorted_discovered.sort_by_key(|model| harnesses.sort_index(&model.harness));

    for model in sorted_discovered {
        let key = (&model.harness, model.id.as_str());
        if !seen.insert(key) {
            continue;
        }
        let entry = entries_by_key.get(&key).copied();
        let dto = match entry {
            Some(item) if item.source == ModelCurationSource::Custom => {
                custom_entry_dto(item, Some(model))
            }
            Some(item) => CuratedModelEntryDto {
                harness: model.harness.clone(),
                id: model.id.clone(),
                name: item
                    .display_name
                    .clone()
                    .unwrap_or_else(|| model.name.clone()),
                discovered_name: Some(model.name.clone()),
                display_name_override: item.display_name.clone(),
                provider: model.provider.clone(),
                context: model.context.clone(),
                default_effort: effort_to_wire(model.default_effort),
                supported_efforts: model
                    .supported_efforts
                    .iter()
                    .copied()
                    .map(effort_to_wire)
                    .collect(),
                source: ModelEntrySourceWire::Discovered,
                enabled: item.enabled,
                has_override: true,
            },
            None => CuratedModelEntryDto {
                harness: model.harness.clone(),
                id: model.id.clone(),
                name: model.name.clone(),
                discovered_name: Some(model.name.clone()),
                display_name_override: None,
                provider: model.provider.clone(),
                context: model.context.clone(),
                default_effort: effort_to_wire(model.default_effort),
                supported_efforts: model
                    .supported_efforts
                    .iter()
                    .copied()
                    .map(effort_to_wire)
                    .collect(),
                source: ModelEntrySourceWire::Discovered,
                enabled: !config.enforce_allowlist,
                has_override: false,
            },
        };
        out.push(dto);
    }

    let mut custom_only: Vec<&ModelCurationEntry> = config
        .entries
        .iter()
        .filter(|entry| {
            entry.source == ModelCurationSource::Custom
                && !seen.contains(&(&entry.harness, entry.model_id.as_str()))
        })
        .collect();
    custom_only.sort_by_key(|entry| {
        (
            harnesses.sort_index(&entry.harness),
            entry.model_id.as_str(),
        )
    });

    for entry in custom_only {
        out.push(custom_entry_dto(entry, None));
    }

    out
}

fn custom_entry_dto(
    entry: &ModelCurationEntry,
    discovered: Option<&CatalogModel>,
) -> CuratedModelEntryDto {
    let supported_core = if !entry.supported_efforts.is_empty() {
        entry.supported_efforts.clone()
    } else if let Some(model) = discovered {
        model.supported_efforts.clone()
    } else {
        ReasoningEffort::ALL.to_vec()
    };
    let default_core = entry
        .default_effort
        .filter(|effort| supported_core.contains(effort))
        .or_else(|| {
            discovered
                .map(|model| model.default_effort)
                .filter(|effort| supported_core.contains(effort))
        })
        .or_else(|| {
            supported_core
                .contains(&ReasoningEffort::Medium)
                .then_some(ReasoningEffort::Medium)
        })
        .or_else(|| supported_core.first().copied())
        .unwrap_or(ReasoningEffort::Medium);

    let name = entry
        .display_name
        .clone()
        .or_else(|| discovered.map(|model| model.name.clone()))
        .unwrap_or_else(|| entry.model_id.clone());
    let provider = entry
        .provider
        .clone()
        .or_else(|| discovered.and_then(|model| model.provider.clone()));
    let context = entry
        .context
        .clone()
        .or_else(|| discovered.and_then(|model| model.context.clone()));

    CuratedModelEntryDto {
        harness: entry.harness.clone(),
        id: entry.model_id.clone(),
        name,
        discovered_name: discovered.map(|model| model.name.clone()),
        display_name_override: entry.display_name.clone(),
        provider,
        context,
        default_effort: effort_to_wire(default_core),
        supported_efforts: supported_core
            .into_iter()
            .map(effort_to_wire)
            .collect::<Vec<ReasoningEffortLevel>>(),
        source: ModelEntrySourceWire::Custom,
        enabled: entry.enabled,
        has_override: true,
    }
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

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::fmt::Write as _;
    use std::net::SocketAddr;
    use std::sync::Arc;

    use axum::http::StatusCode;
    use beamshift_contracts::{
        ApiErrorResponse, DeleteCustomModelRequest, HarnessId, ManagerCatalogResponse,
        ModelEntrySourceWire, ModelsSettingsResponse, ReasoningEffortLevel,
        SetTitleGenerationSettingsRequest, TitleGenerationTargetDto, UpdateDiscoveredModelRequest,
        UpdateModelsPolicyRequest, UpsertCustomModelRequest,
    };
    use beamshift_core::access::{
        AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec, LedgerEventType, Permission,
        PermissionScope, RoleId, SEEDED_OWNER_ROLE_NAME,
    };
    use beamshift_core::ledger::ReasoningEffort;
    use beamshift_core::manager_catalog::{CatalogModel, CatalogWriteGate, ManagerCatalogStore};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};
    use tokio::task::JoinHandle;
    use tokio_util::sync::CancellationToken;

    use crate::api::tests::StopVmRouteFixture;
    use crate::harness_policy::test_support::test_harness_policy;
    use crate::routes::build_router;

    struct TestHttpResponse {
        status: StatusCode,
        headers: Vec<(String, String)>,
        body: String,
    }

    impl TestHttpResponse {
        fn header(&self, name: &str) -> Option<&str> {
            self.headers
                .iter()
                .find(|(key, _)| key.eq_ignore_ascii_case(name))
                .map(|(_, value)| value.as_str())
        }
    }

    struct ModelsSettingsTestServer {
        fixture: StopVmRouteFixture,
        addr: SocketAddr,
        shutdown: CancellationToken,
        server_task: JoinHandle<()>,
    }

    impl ModelsSettingsTestServer {
        async fn start(prefix: &str) -> Result<Self, Box<dyn Error>> {
            let harnesses = test_harness_policy()?;
            let (fixture, defer_signal) =
                StopVmRouteFixture::new_with_harnesses(prefix, harnesses).await?;
            drop(defer_signal);
            let shutdown = CancellationToken::new();
            let app = build_router(Arc::clone(&fixture.context));
            let listener = TcpListener::bind("127.0.0.1:0").await?;
            let addr = listener.local_addr()?;
            let app_shutdown = shutdown.clone();
            let server_task = tokio::spawn(async move {
                let result = axum::serve(listener, app)
                    .with_graceful_shutdown(async move { app_shutdown.cancelled().await })
                    .await;
                assert!(result.is_ok());
            });
            Ok(Self {
                fixture,
                addr,
                shutdown,
                server_task,
            })
        }

        async fn redeem_role_cookie(&self, role_id: RoleId) -> Result<String, Box<dyn Error>> {
            let (_, secret) =
                self.fixture
                    .context
                    .store
                    .create_access_link(&CreateAccessLinkSpec {
                        role_id,
                        label: Some(String::from("models-settings-test")),
                        single_use: true,
                        ttl_secs: Some(600),
                        created_by_link_id: None,
                    })?;
            let path = format!("/auth/redeem?token={}", secret.expose_secret());
            let response = http_request(self.addr, "GET", &path, None, None).await?;
            assert_eq!(response.status, StatusCode::SEE_OTHER);
            let set_cookie = response
                .header("set-cookie")
                .ok_or("missing Set-Cookie header")?;
            let pair = set_cookie
                .split(';')
                .next()
                .ok_or("empty Set-Cookie header")?;
            Ok(pair.to_owned())
        }

        async fn finish(self) -> Result<(), Box<dyn Error>> {
            self.shutdown.cancel();
            self.server_task.await?;
            self.fixture.shutdown_context().await;
            Ok(())
        }
    }

    async fn http_request(
        addr: SocketAddr,
        method: &str,
        path: &str,
        cookie: Option<&str>,
        body: Option<&str>,
    ) -> Result<TestHttpResponse, Box<dyn Error>> {
        let mut stream = TcpStream::connect(addr).await?;
        let mut raw =
            format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
        if let Some(cookie) = cookie {
            write!(raw, "Cookie: {cookie}\r\n")?;
        }
        if let Some(body) = body {
            raw.push_str("Content-Type: application/json\r\n");
            write!(raw, "Content-Length: {}\r\n\r\n{body}", body.len())?;
        } else {
            raw.push_str("\r\n");
        }
        stream.write_all(raw.as_bytes()).await?;
        let mut response_bytes = Vec::new();
        let read_bytes = stream.read_to_end(&mut response_bytes).await?;
        let text = std::str::from_utf8(&response_bytes[..read_bytes])?;
        let (head, body_part) = text
            .split_once("\r\n\r\n")
            .ok_or("malformed HTTP response")?;
        let mut lines = head.lines();
        let status_line = lines.next().ok_or("missing HTTP status line")?;
        let code: u16 = status_line
            .split_whitespace()
            .nth(1)
            .ok_or("missing HTTP status code")?
            .parse()?;
        let mut headers = Vec::new();
        for line in lines {
            if let Some((name, value)) = line.split_once(':') {
                headers.push((name.trim().to_owned(), value.trim().to_owned()));
            }
        }
        Ok(TestHttpResponse {
            status: StatusCode::from_u16(code)?,
            headers,
            body: body_part.to_owned(),
        })
    }

    async fn setup_roles(
        server: &ModelsSettingsTestServer,
    ) -> Result<(String, String, String), Box<dyn Error>> {
        let store = &server.fixture.context.store;
        let owner_role = store
            .list_roles()?
            .into_iter()
            .find(|role| role.name == SEEDED_OWNER_ROLE_NAME)
            .ok_or("missing Owner role")?;
        let viewer_role = store.create_role("Viewer")?;
        let manager_role = store.create_role("Harness Manager")?;
        let grant_entry = store.append_permission_event(&AppendPermissionEventSpec {
            role_id: manager_role.id,
            scope: PermissionScope::Global,
            permission: Permission::HostHarnessesManage,
            event_type: LedgerEventType::Granted,
            actor_link_id: None,
        })?;
        assert_eq!(grant_entry.role_id, manager_role.id);
        Ok((
            server.redeem_role_cookie(owner_role.id).await?,
            server.redeem_role_cookie(viewer_role.id).await?,
            server.redeem_role_cookie(manager_role.id).await?,
        ))
    }

    async fn assert_viewer_denied(
        addr: SocketAddr,
        viewer_cookie: &str,
        pi: &HarnessId,
    ) -> Result<(), Box<dyn Error>> {
        for (method, path, body) in [
            ("GET", "/api/settings/models", None),
            (
                "PUT",
                "/api/settings/models/policy",
                Some(serde_json::to_string(&UpdateModelsPolicyRequest {
                    enforce_allowlist: true,
                })?),
            ),
            (
                "PUT",
                "/api/settings/models/discovered",
                Some(serde_json::to_string(&UpdateDiscoveredModelRequest {
                    harness: pi.clone(),
                    model_id: String::from("pi-fast"),
                    enabled: false,
                    display_name: None,
                })?),
            ),
            (
                "PUT",
                "/api/settings/models/custom",
                Some(serde_json::to_string(&UpsertCustomModelRequest {
                    harness: pi.clone(),
                    model_id: String::from("openai/gpt-5"),
                    enabled: true,
                    display_name: None,
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::Medium,
                    supported_efforts: vec![ReasoningEffortLevel::Medium],
                })?),
            ),
            (
                "DELETE",
                "/api/settings/models/custom",
                Some(serde_json::to_string(&DeleteCustomModelRequest {
                    harness: pi.clone(),
                    model_id: String::from("openai/gpt-5"),
                })?),
            ),
        ] {
            let denied =
                http_request(addr, method, path, Some(viewer_cookie), body.as_deref()).await?;
            assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {path}");
            assert_eq!(denied.header("cache-control"), Some("no-store"));
        }
        Ok(())
    }

    async fn assert_custom_validation_errors(
        addr: SocketAddr,
        owner_cookie: &str,
        pi: &HarnessId,
        unknown: &HarnessId,
    ) -> Result<(), Box<dyn Error>> {
        let cases = [
            (
                UpsertCustomModelRequest {
                    harness: unknown.clone(),
                    model_id: String::from("openai/gpt-5"),
                    enabled: true,
                    display_name: None,
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::Medium,
                    supported_efforts: vec![ReasoningEffortLevel::Medium],
                },
                "unknown_harness",
            ),
            (
                UpsertCustomModelRequest {
                    harness: pi.clone(),
                    model_id: String::from(" --flag "),
                    enabled: true,
                    display_name: None,
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::Medium,
                    supported_efforts: vec![ReasoningEffortLevel::Medium],
                },
                "invalid_model",
            ),
            (
                UpsertCustomModelRequest {
                    harness: pi.clone(),
                    model_id: String::from("openai/gpt-5"),
                    enabled: true,
                    display_name: None,
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::Medium,
                    supported_efforts: Vec::new(),
                },
                "invalid_efforts",
            ),
            (
                UpsertCustomModelRequest {
                    harness: pi.clone(),
                    model_id: String::from("openai/gpt-5"),
                    enabled: true,
                    display_name: None,
                    provider: None,
                    context: None,
                    default_effort: ReasoningEffortLevel::High,
                    supported_efforts: vec![ReasoningEffortLevel::Low],
                },
                "unsupported_reasoning_effort",
            ),
        ];
        for (req, expected_code) in cases {
            let body = serde_json::to_string(&req)?;
            let resp = http_request(
                addr,
                "PUT",
                "/api/settings/models/custom",
                Some(owner_cookie),
                Some(&body),
            )
            .await?;
            assert_eq!(resp.status, StatusCode::BAD_REQUEST);
            assert_eq!(
                serde_json::from_str::<ApiErrorResponse>(&resp.body)?.code,
                expected_code
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn models_settings_api_enforces_auth_rbac_and_validation() -> Result<(), Box<dyn Error>> {
        let server = ModelsSettingsTestServer::start("bs-models-rbac").await?;
        let pi = HarnessId::parse("pi")?;
        let unknown = HarnessId::parse("bogus")?;
        let (owner_cookie, viewer_cookie, manager_cookie) = setup_roles(&server).await?;

        let unauth = http_request(server.addr, "GET", "/api/settings/models", None, None).await?;
        assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);
        assert_viewer_denied(server.addr, &viewer_cookie, &pi).await?;

        let manager_get = http_request(
            server.addr,
            "GET",
            "/api/settings/models",
            Some(&manager_cookie),
            None,
        )
        .await?;
        assert_eq!(manager_get.status, StatusCode::OK);
        assert_eq!(manager_get.header("cache-control"), Some("no-store"));

        assert_custom_validation_errors(server.addr, &owner_cookie, &pi, &unknown).await?;

        let missing_discovered = http_request(
            server.addr,
            "PUT",
            "/api/settings/models/discovered",
            Some(&owner_cookie),
            Some(&serde_json::to_string(&UpdateDiscoveredModelRequest {
                harness: pi.clone(),
                model_id: String::from("not-discovered"),
                enabled: false,
                display_name: None,
            })?),
        )
        .await?;
        assert_eq!(missing_discovered.status, StatusCode::NOT_FOUND);

        let missing_delete = http_request(
            server.addr,
            "DELETE",
            "/api/settings/models/custom",
            Some(&owner_cookie),
            Some(&serde_json::to_string(&DeleteCustomModelRequest {
                harness: pi,
                model_id: String::from("not-custom"),
            })?),
        )
        .await?;
        assert_eq!(missing_delete.status, StatusCode::NOT_FOUND);

        server.finish().await
    }

    fn seed_pi_discovered_models(
        store: &beamshift_store::SqliteStore,
        pi: &HarnessId,
    ) -> Result<(), Box<dyn Error>> {
        assert!(store.replace_harness_models_if_allowed(
            pi,
            CatalogWriteGate::Unconditional,
            &[
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-fast"),
                    name: String::from("Pi Fast"),
                    provider: Some(String::from("pi-cloud")),
                    context: Some(String::from("128K")),
                    default_effort: ReasoningEffort::Low,
                    supported_efforts: vec![ReasoningEffort::None, ReasoningEffort::Low],
                },
                CatalogModel {
                    harness: pi.clone(),
                    id: String::from("pi-deep"),
                    name: String::from("Pi Deep"),
                    provider: Some(String::from("pi-cloud")),
                    context: Some(String::from("1M")),
                    default_effort: ReasoningEffort::High,
                    supported_efforts: vec![ReasoningEffort::Medium, ReasoningEffort::High],
                },
            ],
        )?);
        Ok(())
    }

    async fn send_json_ok<T: serde::Serialize>(
        addr: SocketAddr,
        method: &str,
        path: &str,
        cookie: &str,
        payload: &T,
    ) -> Result<TestHttpResponse, Box<dyn Error>> {
        let body = serde_json::to_string(payload)?;
        let resp = http_request(addr, method, path, Some(cookie), Some(&body)).await?;
        assert_eq!(resp.status, StatusCode::OK, "{method} {path}");
        Ok(resp)
    }

    async fn assert_title_generation_rejects_disallowed(
        addr: SocketAddr,
        manager_cookie: &str,
        pi: &HarnessId,
    ) -> Result<(), Box<dyn Error>> {
        for (enable_allowlist, target_model) in
            [(false, "pi-deep"), (true, "arbitrary/unlisted-model")]
        {
            if enable_allowlist {
                drop(
                    send_json_ok(
                        addr,
                        "PUT",
                        "/api/settings/models/policy",
                        manager_cookie,
                        &UpdateModelsPolicyRequest {
                            enforce_allowlist: true,
                        },
                    )
                    .await?,
                );
            }
            let title_resp = http_request(
                addr,
                "PUT",
                "/api/settings/title-generation",
                Some(manager_cookie),
                Some(&serde_json::to_string(
                    &SetTitleGenerationSettingsRequest {
                        target: Some(TitleGenerationTargetDto {
                            harness: pi.clone(),
                            model: target_model.to_owned(),
                        }),
                    },
                )?),
            )
            .await?;
            assert_eq!(title_resp.status, StatusCode::BAD_REQUEST);
            assert_eq!(
                serde_json::from_str::<ApiErrorResponse>(&title_resp.body)?.code,
                "model_not_allowed"
            );
        }
        Ok(())
    }

    #[tokio::test]
    async fn models_settings_api_filters_catalog_and_enforces_allowlist_across_endpoints()
    -> Result<(), Box<dyn Error>> {
        let server = ModelsSettingsTestServer::start("bs-models-flow").await?;
        let pi = HarnessId::parse("pi")?;
        seed_pi_discovered_models(&server.fixture.context.store, &pi)?;
        let (_, _, manager_cookie) = setup_roles(&server).await?;

        drop(
            send_json_ok(
                server.addr,
                "PUT",
                "/api/settings/models/discovered",
                &manager_cookie,
                &UpdateDiscoveredModelRequest {
                    harness: pi.clone(),
                    model_id: String::from("pi-deep"),
                    enabled: false,
                    display_name: None,
                },
            )
            .await?,
        );
        drop(
            send_json_ok(
                server.addr,
                "PUT",
                "/api/settings/models/discovered",
                &manager_cookie,
                &UpdateDiscoveredModelRequest {
                    harness: pi.clone(),
                    model_id: String::from("pi-fast"),
                    enabled: true,
                    display_name: Some(String::from("Pi Turbo")),
                },
            )
            .await?,
        );
        let custom_resp = send_json_ok(
            server.addr,
            "PUT",
            "/api/settings/models/custom",
            &manager_cookie,
            &UpsertCustomModelRequest {
                harness: pi.clone(),
                model_id: String::from("openrouter/deepseek/r2"),
                enabled: true,
                display_name: Some(String::from("DeepSeek R2")),
                provider: Some(String::from("openrouter")),
                context: Some(String::from("1M")),
                default_effort: ReasoningEffortLevel::High,
                supported_efforts: vec![ReasoningEffortLevel::Medium, ReasoningEffortLevel::High],
            },
        )
        .await?;
        let snapshot: ModelsSettingsResponse = serde_json::from_str(&custom_resp.body)?;
        assert_eq!(snapshot.models.len(), 3);
        assert!(snapshot.models.iter().any(|m| {
            m.id == "openrouter/deepseek/r2"
                && m.source == ModelEntrySourceWire::Custom
                && m.enabled
        }));

        let catalog_resp = http_request(
            server.addr,
            "GET",
            "/api/manager/catalog",
            Some(&manager_cookie),
            None,
        )
        .await?;
        assert_eq!(catalog_resp.status, StatusCode::OK);
        let catalog: ManagerCatalogResponse = serde_json::from_str(&catalog_resp.body)?;
        let ids: Vec<&str> = catalog.models.iter().map(|m| m.id.as_str()).collect();
        assert_eq!(ids, vec!["pi-fast", "openrouter/deepseek/r2"]);
        assert_eq!(catalog.models[0].name, "Pi Turbo");
        assert_eq!(catalog.models[1].name, "DeepSeek R2");

        assert_title_generation_rejects_disallowed(server.addr, &manager_cookie, &pi).await?;

        let delete_resp = send_json_ok(
            server.addr,
            "DELETE",
            "/api/settings/models/custom",
            &manager_cookie,
            &DeleteCustomModelRequest {
                harness: pi,
                model_id: String::from("openrouter/deepseek/r2"),
            },
        )
        .await?;
        let after_delete: ModelsSettingsResponse = serde_json::from_str(&delete_resp.body)?;
        assert_eq!(after_delete.models.len(), 2);

        server.finish().await
    }
}
