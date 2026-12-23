// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use axum::Json;
use axum::Router;
use axum::extract::{Request, State};
use axum::http::HeaderValue;
use axum::http::header::CACHE_CONTROL;
use axum::middleware::{self, Next};
use axum::response::Response;
use axum::routing::get;
use beamshift_contracts::{
    HarnessId, SetTitleGenerationSettingsRequest, TitleGenerationSettingsResponse,
    TitleGenerationTargetDto, normalize_custom_model_slug,
};
use beamshift_core::access::Permission;
use beamshift_core::title_settings::{TitleGenerationOverride, TitleGenerationSettingsStore};
use beamshift_store::SqliteStore;
use tokio::task;

use crate::api::ApiError;
use crate::auth::AuthenticatedSession;
use crate::harness_policy::HarnessPolicy;
use crate::http_ranges::set_header;
use crate::manager_catalog::load_catalog_curation_data;
use crate::routes::ServerContext;

pub fn routes() -> Router<Arc<ServerContext>> {
    Router::new()
        .route(
            "/api/settings/title-generation",
            get(get_title_generation_settings).put(set_title_generation_settings),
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

pub async fn get_title_generation_settings(
    State(context): State<Arc<ServerContext>>,
) -> Result<Json<TitleGenerationSettingsResponse>, ApiError> {
    let stored = run_storage(&context.store, |store| {
        store
            .get_title_generation_override()
            .map_err(ApiError::from_store)
    })
    .await?;
    Ok(Json(response_from_override(stored)))
}

pub async fn set_title_generation_settings(
    session: AuthenticatedSession,
    State(context): State<Arc<ServerContext>>,
    Json(payload): Json<SetTitleGenerationSettingsRequest>,
) -> Result<Json<TitleGenerationSettingsResponse>, ApiError> {
    session.require_untargeted(Permission::HostHarnessesManage)?;
    let harnesses = Arc::clone(&context.harnesses);
    let updated = run_storage(&context.store, move |store| {
        let next = match payload.target {
            Some(target) => Some(validate_override(store, &harnesses, target)?),
            None => None,
        };
        store
            .set_title_generation_override(next.as_ref())
            .map_err(ApiError::from_store)?;
        store
            .get_title_generation_override()
            .map_err(ApiError::from_store)
    })
    .await?;
    Ok(Json(response_from_override(updated)))
}

fn response_from_override(
    value: Option<TitleGenerationOverride>,
) -> TitleGenerationSettingsResponse {
    TitleGenerationSettingsResponse {
        target: value.map(|entry| TitleGenerationTargetDto {
            harness: entry.harness,
            model: entry.model,
        }),
    }
}

fn validate_override(
    store: &SqliteStore,
    harnesses: &HarnessPolicy,
    target: TitleGenerationTargetDto,
) -> Result<TitleGenerationOverride, ApiError> {
    if !harnesses.is_registered(&target.harness) {
        return Err(ApiError::bad_request("unknown_harness", "Unknown harness."));
    }
    let allowed = harnesses
        .is_harness_allowed(store, &target.harness)
        .map_err(ApiError::from_store)?;
    if !allowed {
        return Err(ApiError::forbidden(
            "harness_consent_required",
            format!(
                "{} requires consent before selecting",
                harnesses.display_name(&target.harness)
            ),
        ));
    }
    let model = validate_and_normalize_model(store, &target.harness, &target.model)?;
    Ok(TitleGenerationOverride {
        harness: target.harness,
        model,
    })
}

fn validate_and_normalize_model(
    store: &SqliteStore,
    harness: &HarnessId,
    raw_model: &str,
) -> Result<String, ApiError> {
    let data = load_catalog_curation_data(store).map_err(ApiError::from_store)?;
    if let Some(found) = data
        .effective
        .iter()
        .find(|model| model.harness == *harness && model.id == raw_model)
    {
        return Ok(found.id.clone());
    }
    let Some(slug) = normalize_custom_model_slug(raw_model) else {
        return Err(ApiError::bad_request(
            "invalid_model",
            "Invalid model identifier.",
        ));
    };
    if let Some(found) = data
        .effective
        .iter()
        .find(|model| model.harness == *harness && model.id == slug)
    {
        return Ok(found.id.clone());
    }
    if data.curation.is_explicitly_disabled(harness, slug)
        || (data.curation.enforce_allowlist && !data.curation.is_explicitly_enabled(harness, slug))
    {
        return Err(ApiError::bad_request(
            "model_not_allowed",
            "Selected model is disabled or not allowed by global model settings.",
        ));
    }
    Ok(slug.to_owned())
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
        ApiErrorResponse, HarnessId, MAX_CUSTOM_MODEL_SLUG_LEN, SetTitleGenerationSettingsRequest,
        TitleGenerationSettingsResponse, TitleGenerationTargetDto,
    };
    use beamshift_core::access::{
        AccessStore, AppendPermissionEventSpec, CreateAccessLinkSpec, LedgerEventType, Permission,
        PermissionScope, RoleId, SEEDED_OWNER_ROLE_NAME,
    };
    use beamshift_core::harness_consent::HarnessConsentStore;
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

    struct TitleSettingsTestServer {
        fixture: StopVmRouteFixture,
        addr: SocketAddr,
        shutdown: CancellationToken,
        server_task: JoinHandle<()>,
    }

    impl TitleSettingsTestServer {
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
            let (link, secret) =
                self.fixture
                    .context
                    .store
                    .create_access_link(&CreateAccessLinkSpec {
                        role_id,
                        label: Some(String::from("title-settings-test")),
                        single_use: true,
                        ttl_secs: Some(600),
                        created_by_link_id: None,
                    })?;
            assert_eq!(link.role_id, role_id);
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
        server: &TitleSettingsTestServer,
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

    #[tokio::test]
    async fn title_settings_api_enforces_auth_rbac_and_validation() -> Result<(), Box<dyn Error>> {
        let server = TitleSettingsTestServer::start("bs-title-rbac").await?;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        let unknown = HarnessId::parse("bogus")?;
        let (owner_cookie, viewer_cookie, _) = setup_roles(&server).await?;

        let unauth = http_request(
            server.addr,
            "GET",
            "/api/settings/title-generation",
            None,
            None,
        )
        .await?;
        assert_eq!(unauth.status, StatusCode::UNAUTHORIZED);

        let viewer_put_payload = serde_json::to_string(&SetTitleGenerationSettingsRequest {
            target: Some(TitleGenerationTargetDto {
                harness: pi.clone(),
                model: String::from("pi-fast"),
            }),
        })?;
        let viewer_put = http_request(
            server.addr,
            "PUT",
            "/api/settings/title-generation",
            Some(&viewer_cookie),
            Some(&viewer_put_payload),
        )
        .await?;
        assert_eq!(viewer_put.status, StatusCode::FORBIDDEN);
        assert_eq!(viewer_put.header("cache-control"), Some("no-store"));

        let unknown_payload = serde_json::to_string(&SetTitleGenerationSettingsRequest {
            target: Some(TitleGenerationTargetDto {
                harness: unknown,
                model: String::from("some-model"),
            }),
        })?;
        let unknown_resp = http_request(
            server.addr,
            "PUT",
            "/api/settings/title-generation",
            Some(&owner_cookie),
            Some(&unknown_payload),
        )
        .await?;
        assert_eq!(unknown_resp.status, StatusCode::BAD_REQUEST);
        assert_eq!(unknown_resp.header("cache-control"), Some("no-store"));
        assert_eq!(
            serde_json::from_str::<ApiErrorResponse>(&unknown_resp.body)?.code,
            "unknown_harness"
        );

        let unconsented_payload = serde_json::to_string(&SetTitleGenerationSettingsRequest {
            target: Some(TitleGenerationTargetDto {
                harness: cc,
                model: String::from("claude-haiku-4-5"),
            }),
        })?;
        let unconsented_resp = http_request(
            server.addr,
            "PUT",
            "/api/settings/title-generation",
            Some(&owner_cookie),
            Some(&unconsented_payload),
        )
        .await?;
        assert_eq!(unconsented_resp.status, StatusCode::FORBIDDEN);
        assert_eq!(
            serde_json::from_str::<ApiErrorResponse>(&unconsented_resp.body)?.code,
            "harness_consent_required"
        );

        let invalid_models = [
            String::from("  --bad-flag  "),
            "a".repeat(MAX_CUSTOM_MODEL_SLUG_LEN + 1),
            String::from("pi-fast\n"),
            String::from("pi-\x07fast"),
        ];
        for bad_model in invalid_models {
            let invalid_resp = put_title_settings(
                server.addr,
                &owner_cookie,
                Some(TitleGenerationTargetDto {
                    harness: pi.clone(),
                    model: bad_model,
                }),
            )
            .await?;
            assert_eq!(invalid_resp.status, StatusCode::BAD_REQUEST);
            assert_eq!(
                serde_json::from_str::<ApiErrorResponse>(&invalid_resp.body)?.code,
                "invalid_model"
            );
        }

        server.finish().await
    }

    async fn put_title_settings(
        addr: SocketAddr,
        cookie: &str,
        target: Option<TitleGenerationTargetDto>,
    ) -> Result<TestHttpResponse, Box<dyn Error>> {
        let payload = serde_json::to_string(&SetTitleGenerationSettingsRequest { target })?;
        http_request(
            addr,
            "PUT",
            "/api/settings/title-generation",
            Some(cookie),
            Some(&payload),
        )
        .await
    }

    async fn get_title_settings(
        addr: SocketAddr,
        cookie: &str,
    ) -> Result<TestHttpResponse, Box<dyn Error>> {
        http_request(
            addr,
            "GET",
            "/api/settings/title-generation",
            Some(cookie),
            None,
        )
        .await
    }

    #[tokio::test]
    async fn title_settings_api_persists_catalog_custom_and_clear_round_trip()
    -> Result<(), Box<dyn Error>> {
        let server = TitleSettingsTestServer::start("bs-title-rt").await?;
        let store = &server.fixture.context.store;
        let pi = HarnessId::parse("pi")?;
        let cc = HarnessId::parse("cc")?;
        assert!(store.replace_harness_models_if_allowed(
            &pi,
            CatalogWriteGate::Unconditional,
            &[CatalogModel {
                harness: pi.clone(),
                id: String::from("pi-fast"),
                name: String::from("Pi Fast"),
                provider: None,
                context: None,
                default_effort: ReasoningEffort::Low,
                supported_efforts: vec![ReasoningEffort::None, ReasoningEffort::Low],
            }],
        )?);
        let (owner_cookie, viewer_cookie, manager_cookie) = setup_roles(&server).await?;

        let initial = get_title_settings(server.addr, &viewer_cookie).await?;
        assert_eq!(initial.status, StatusCode::OK);
        assert_eq!(initial.header("cache-control"), Some("no-store"));
        assert_eq!(
            serde_json::from_str::<TitleGenerationSettingsResponse>(&initial.body)?.target,
            None
        );

        let pi_target = TitleGenerationTargetDto {
            harness: pi.clone(),
            model: String::from("pi-fast"),
        };
        let manager_put =
            put_title_settings(server.addr, &manager_cookie, Some(pi_target.clone())).await?;
        assert_eq!(manager_put.status, StatusCode::OK);
        assert_eq!(manager_put.header("cache-control"), Some("no-store"));
        assert_eq!(
            serde_json::from_str::<TitleGenerationSettingsResponse>(&manager_put.body)?.target,
            Some(pi_target.clone())
        );

        let padded_catalog_put = put_title_settings(
            server.addr,
            &manager_cookie,
            Some(TitleGenerationTargetDto {
                harness: pi,
                model: String::from("  pi-fast  "),
            }),
        )
        .await?;
        assert_eq!(padded_catalog_put.status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<TitleGenerationSettingsResponse>(&padded_catalog_put.body)?
                .target,
            Some(pi_target)
        );

        assert!(store.set_stored_harness_consent(&cc, true)?);
        let custom_resp = put_title_settings(
            server.addr,
            &owner_cookie,
            Some(TitleGenerationTargetDto {
                harness: cc.clone(),
                model: String::from("  anthropic/claude-haiku-custom  "),
            }),
        )
        .await?;
        assert_eq!(custom_resp.status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<TitleGenerationSettingsResponse>(&custom_resp.body)?.target,
            Some(TitleGenerationTargetDto {
                harness: cc,
                model: String::from("anthropic/claude-haiku-custom"),
            })
        );

        let clear_resp = put_title_settings(server.addr, &manager_cookie, None).await?;
        assert_eq!(clear_resp.status, StatusCode::OK);
        assert_eq!(clear_resp.header("cache-control"), Some("no-store"));
        assert_eq!(
            serde_json::from_str::<TitleGenerationSettingsResponse>(&clear_resp.body)?.target,
            None
        );

        let final_get = get_title_settings(server.addr, &viewer_cookie).await?;
        assert_eq!(final_get.status, StatusCode::OK);
        assert_eq!(
            serde_json::from_str::<TitleGenerationSettingsResponse>(&final_get.body)?.target,
            None
        );

        server.finish().await
    }
}
