// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::{get, options};
use beamshift_contracts::llm::{Modality, ProviderInstanceId, ProviderKind, RequestKind};
use beamshift_contracts::{
    CreateProviderInstanceRequest, HarnessId, ManagerCatalogResponse, ProviderActionResponse,
    ProviderInstanceSummaryDto, ProvidersSettingsResponse, ReasoningEffortLevel,
    RoleModelEntryWire, UpdateModelRoleDefaultRequest, UpdateProviderInstanceRequest,
};
use beamshift_core::access::{AccessStore, CreateAccessLinkSpec, RoleId, SEEDED_OWNER_ROLE_NAME};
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

struct ProvidersTestServer {
    fixture: StopVmRouteFixture,
    addr: SocketAddr,
    shutdown: CancellationToken,
    server_task: JoinHandle<()>,
}

impl ProvidersTestServer {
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
        let (_, secret) = self
            .fixture
            .context
            .store
            .create_access_link(&CreateAccessLinkSpec {
                role_id,
                label: Some(String::from("providers-test")),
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
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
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

async fn mock_openrouter_models() -> impl IntoResponse {
    let payload = r#"{"data":[
        {"id":"anthropic/claude-sonnet-4","name":"Claude Sonnet 4","context_length":200000,"architecture":{"input_modalities":["text","image","file"],"output_modalities":["text"]},"pricing":{"prompt":"0.000003","completion":"0.000015"},"supported_parameters":["tools","structured_outputs","reasoning","reasoning_effort"],"reasoning":{"supported_efforts":["low","medium","high"],"default_effort":"medium"},"top_provider":{"context_length":200000,"max_completion_tokens":64000}},
        {"id":"typesafe/jev-1","name":"Typesafe Jev 1","context_length":32768,"architecture":{"input_modalities":["text"],"output_modalities":["text"]},"pricing":{"prompt":"0.0000002","completion":"0.0000002"}},
        {"id":"openai/text-embedding-3-large","name":"Text Embedding 3 Large","context_length":8192,"architecture":{"input_modalities":["text"],"output_modalities":["embeddings"]}},
        {"id":"openai/tts-1","name":"OpenAI TTS 1","context_length":4096,"architecture":{"input_modalities":["text"],"output_modalities":["audio"]}}
    ]}"#;
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        payload,
    )
}

async fn mock_options_post() -> impl IntoResponse {
    (StatusCode::NO_CONTENT, [("allow", "POST, OPTIONS")], "")
}

async fn start_mock_openrouter()
-> Result<(SocketAddr, CancellationToken, JoinHandle<()>), Box<dyn Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let app = Router::new()
        .route("/api/v1/models", get(mock_openrouter_models))
        .route("/api/v1/responses", options(mock_options_post))
        .route("/api/alpha/decisions", options(mock_options_post));
    let stop = CancellationToken::new();
    let stop_srv = stop.clone();
    let handle = tokio::spawn(async move {
        let result = axum::serve(listener, app)
            .with_graceful_shutdown(async move { stop_srv.cancelled().await })
            .await;
        assert!(result.is_ok());
    });
    Ok((addr, stop, handle))
}

async fn owner_session_cookie(server: &ProvidersTestServer) -> Result<String, Box<dyn Error>> {
    let roles = server.fixture.context.store.list_roles()?;
    let owner = roles
        .into_iter()
        .find(|r| r.name == SEEDED_OWNER_ROLE_NAME)
        .ok_or("missing Owner role")?;
    server.redeem_role_cookie(owner.id).await
}

fn openrouter_create_json(
    id: &str,
    name: &str,
    base_url: &str,
    api_key: &str,
) -> Result<String, Box<dyn Error>> {
    Ok(serde_json::to_string(&CreateProviderInstanceRequest {
        id: Some(id.to_owned()),
        kind: ProviderKind::OpenRouter,
        display_name: name.to_owned(),
        base_url: base_url.to_owned(),
        enabled: true,
        api_key: Some(api_key.to_owned()),
        default_wire_format: None,
        custom_headers: Vec::new(),
        declared_capabilities: None,
    })?)
}

async fn assert_openrouter_catalog_queries(
    server: &ProvidersTestServer,
    cookie: &str,
) -> Result<(), Box<dyn Error>> {
    let chat_resp = http_request(
        server.addr,
        "GET",
        "/api/manager/catalog?request_kind=chat&output_modality=text",
        Some(cookie),
        None,
    )
    .await?;
    assert_eq!(chat_resp.status, StatusCode::OK);
    let chat_cat: ManagerCatalogResponse = serde_json::from_str(&chat_resp.body)?;
    assert!(
        chat_cat
            .harnesses
            .iter()
            .any(|h| h.id.as_str() == "openrouter" && h.is_native_provider)
    );
    let chat_ids: Vec<&str> = chat_cat.models.iter().map(|m| m.id.as_str()).collect();
    assert!(chat_ids.contains(&"anthropic/claude-sonnet-4"));
    assert!(!chat_ids.contains(&"typesafe/jev-1"));
    assert!(!chat_ids.contains(&"openai/text-embedding-3-large"));
    assert!(!chat_ids.contains(&"openai/tts-1"));

    let sonnet = chat_cat
        .models
        .iter()
        .find(|m| m.id == "anthropic/claude-sonnet-4")
        .ok_or("missing sonnet model")?;
    let caps = sonnet.capabilities.as_ref().ok_or("missing capabilities")?;
    assert!(caps.supports_vision() && caps.supports_pdf());
    assert!(caps.supports_tool_calls() && caps.supports_reasoning());
    assert!(caps.input_modalities.contains(&Modality::Image));
    assert!(caps.input_modalities.contains(&Modality::Document));
    assert!(caps.request_kinds.contains(&RequestKind::Chat));
    assert!(sonnet.pricing.is_some());

    let decision_resp = http_request(
        server.addr,
        "GET",
        "/api/manager/catalog?request_kind=decision",
        Some(cookie),
        None,
    )
    .await?;
    assert_eq!(decision_resp.status, StatusCode::OK);
    let dec_cat: ManagerCatalogResponse = serde_json::from_str(&decision_resp.body)?;
    let dec_ids: Vec<&str> = dec_cat.models.iter().map(|m| m.id.as_str()).collect();
    assert_eq!(dec_ids, vec!["typesafe/jev-1"]);
    Ok(())
}

async fn assert_providers_rbac_forbidden(
    server: &ProvidersTestServer,
    viewer_cookie: &str,
    create_body: &str,
) -> Result<(), Box<dyn Error>> {
    for (method, path, body) in [
        ("GET", "/api/settings/providers", None),
        ("POST", "/api/settings/providers", Some(create_body)),
        (
            "PATCH",
            "/api/settings/providers/or-prod",
            Some(r#"{"enabled":false}"#),
        ),
        ("DELETE", "/api/settings/providers/or-prod", None),
        ("POST", "/api/settings/providers/or-prod/test", Some("{}")),
        (
            "POST",
            "/api/settings/providers/or-prod/refresh",
            Some("{}"),
        ),
    ] {
        let denied = http_request(server.addr, method, path, Some(viewer_cookie), body).await?;
        assert_eq!(denied.status, StatusCode::FORBIDDEN, "{method} {path}");
        assert_eq!(denied.header("cache-control"), Some("no-store"));
    }
    Ok(())
}

#[tokio::test]
async fn providers_crud_redacts_secrets_and_enforces_rbac() -> Result<(), Box<dyn Error>> {
    let server = ProvidersTestServer::start("providers-crud-rbac").await?;
    let viewer_role = server.fixture.context.store.create_role("Viewer")?;
    let owner_cookie = owner_session_cookie(&server).await?;
    let viewer_cookie = server.redeem_role_cookie(viewer_role.id).await?;

    let raw_secret = "sk-or-v1-super-secret-value-9876";
    let create_body = openrouter_create_json(
        "or-prod",
        "OpenRouter Prod",
        "https://openrouter.ai/api/v1",
        raw_secret,
    )?;
    assert_providers_rbac_forbidden(&server, &viewer_cookie, &create_body).await?;

    let created = http_request(
        server.addr,
        "POST",
        "/api/settings/providers",
        Some(&owner_cookie),
        Some(&create_body),
    )
    .await?;
    assert_eq!(created.status, StatusCode::CREATED);
    assert!(!created.body.contains(raw_secret));
    let summary: ProviderInstanceSummaryDto = serde_json::from_str(&created.body)?;
    assert_eq!(summary.id.as_str(), "or-prod");
    assert!(summary.has_api_key && summary.api_key_preview.as_deref() == Some("sk-...9876"));

    let listed = http_request(
        server.addr,
        "GET",
        "/api/settings/providers",
        Some(&owner_cookie),
        None,
    )
    .await?;
    assert_eq!(listed.status, StatusCode::OK);
    assert!(!listed.body.contains(raw_secret));
    let list_dto: ProvidersSettingsResponse = serde_json::from_str(&listed.body)?;
    assert_eq!(list_dto.providers.len(), 1);
    assert_eq!(
        list_dto.providers[0].api_key_preview.as_deref(),
        Some("sk-...9876")
    );

    let patch_keep = serde_json::to_string(&UpdateProviderInstanceRequest {
        display_name: Some(String::from("OpenRouter Renamed")),
        ..UpdateProviderInstanceRequest::default()
    })?;
    let patched = http_request(
        server.addr,
        "PATCH",
        "/api/settings/providers/or-prod",
        Some(&owner_cookie),
        Some(&patch_keep),
    )
    .await?;
    assert_eq!(patched.status, StatusCode::OK);
    assert!(!patched.body.contains(raw_secret));
    let patched_dto: ProviderInstanceSummaryDto = serde_json::from_str(&patched.body)?;
    assert_eq!(patched_dto.display_name, "OpenRouter Renamed");
    assert!(
        patched_dto.has_api_key && patched_dto.api_key_preview.as_deref() == Some("sk-...9876")
    );

    let patch_clear = serde_json::to_string(&UpdateProviderInstanceRequest {
        clear_api_key: true,
        ..UpdateProviderInstanceRequest::default()
    })?;
    let cleared = http_request(
        server.addr,
        "PATCH",
        "/api/settings/providers/or-prod",
        Some(&owner_cookie),
        Some(&patch_clear),
    )
    .await?;
    assert_eq!(cleared.status, StatusCode::OK);
    let cleared_dto: ProviderInstanceSummaryDto = serde_json::from_str(&cleared.body)?;
    assert!(!cleared_dto.has_api_key && cleared_dto.api_key_preview.is_none());

    let deleted = http_request(
        server.addr,
        "DELETE",
        "/api/settings/providers/or-prod",
        Some(&owner_cookie),
        None,
    )
    .await?;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    server.finish().await
}

#[tokio::test]
async fn openrouter_refresh_persists_modalities_pricing_and_filters_generation_needs()
-> Result<(), Box<dyn Error>> {
    let (mock_addr, mock_stop, mock_handle) = start_mock_openrouter().await?;
    let server = ProvidersTestServer::start("providers-openrouter-refresh").await?;
    let owner_cookie = owner_session_cookie(&server).await?;

    let raw_secret = "sk-or-v1-live-loopback-secret-4321";
    let create_body = openrouter_create_json(
        "openrouter",
        "OpenRouter",
        &format!("http://{mock_addr}/api/v1"),
        raw_secret,
    )?;
    let created = http_request(
        server.addr,
        "POST",
        "/api/settings/providers",
        Some(&owner_cookie),
        Some(&create_body),
    )
    .await?;
    assert_eq!(created.status, StatusCode::CREATED);
    assert!(!created.body.contains(raw_secret));

    let refreshed = http_request(
        server.addr,
        "POST",
        "/api/settings/providers/openrouter/refresh",
        Some(&owner_cookie),
        Some("{}"),
    )
    .await?;
    assert_eq!(refreshed.status, StatusCode::OK, "{}", refreshed.body);
    assert!(!refreshed.body.contains(raw_secret));
    let action: ProviderActionResponse = serde_json::from_str(&refreshed.body)?;
    assert_eq!(action.model_count, 4);
    assert!(action.discovered_capabilities.has_responses());
    assert!(action.discovered_capabilities.has_decisions());
    assert!(action.discovered_capabilities.has_cost());
    assert!(action.discovered_capabilities.has_reasoning_details());

    assert_openrouter_catalog_queries(&server, &owner_cookie).await?;

    let or_harness = HarnessId::parse("openrouter")?;
    let bad_role_body = serde_json::to_string(&UpdateModelRoleDefaultRequest {
        entries: vec![RoleModelEntryWire::Specific {
            harness: or_harness.clone(),
            model_id: String::from("typesafe/jev-1"),
            reasoning_effort: ReasoningEffortLevel::None,
        }],
    })?;
    let rejected = http_request(
        server.addr,
        "PUT",
        "/api/settings/models/roles/implementer",
        Some(&owner_cookie),
        Some(&bad_role_body),
    )
    .await?;
    assert_eq!(rejected.status, StatusCode::BAD_REQUEST);
    assert!(rejected.body.contains("incompatible_model_capabilities"));

    let good_role_body = serde_json::to_string(&UpdateModelRoleDefaultRequest {
        entries: vec![RoleModelEntryWire::Specific {
            harness: or_harness,
            model_id: String::from("anthropic/claude-sonnet-4"),
            reasoning_effort: ReasoningEffortLevel::High,
        }],
    })?;
    let accepted = http_request(
        server.addr,
        "PUT",
        "/api/settings/models/roles/implementer",
        Some(&owner_cookie),
        Some(&good_role_body),
    )
    .await?;
    assert_eq!(accepted.status, StatusCode::OK, "{}", accepted.body);

    let deleted = http_request(
        server.addr,
        "DELETE",
        "/api/settings/providers/openrouter",
        Some(&owner_cookie),
        None,
    )
    .await?;
    assert_eq!(deleted.status, StatusCode::NO_CONTENT);
    let or_id = ProviderInstanceId::parse("openrouter")?;
    assert!(
        server
            .fixture
            .context
            .llm_providers()
            .autodiscovery()
            .cached(&or_id)
            .is_none()
    );

    mock_stop.cancel();
    mock_handle.await?;
    server.finish().await
}
