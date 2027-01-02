// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt::Write as _;
use std::net::SocketAddr;
use std::sync::Arc;

use axum::Router;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::routing::get;
use beamshift_contracts::llm::{DeclaredCapabilities, ProviderKind, WireFormat};
use beamshift_contracts::{
    CreateProviderInstanceRequest, ProviderActionResponse, ProviderHeaderDto,
    ProviderHeaderPatchDto, ProviderHealthStatusWire, ProviderInstanceSummaryDto,
    UpdateProviderInstanceRequest,
};
use beamshift_core::access::{AccessStore, CreateAccessLinkSpec, SEEDED_OWNER_ROLE_NAME};
use beamshift_core::llm::{ProviderInstanceId, ProviderInstanceStore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::api::tests::StopVmRouteFixture;
use crate::harness_policy::test_support::test_harness_policy;
use crate::routes::build_router;

struct HttpResp {
    status: StatusCode,
    body: String,
    headers: Vec<(String, String)>,
}

impl HttpResp {
    fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

async fn send_raw(
    addr: SocketAddr,
    method: &str,
    path: &str,
    extra_headers: &[(&str, &str)],
    body: Option<&str>,
) -> Result<HttpResp, Box<dyn Error>> {
    let mut stream = TcpStream::connect(addr).await?;
    let mut raw = format!("{method} {path} HTTP/1.1\r\nHost: 127.0.0.1\r\nConnection: close\r\n");
    for (name, value) in extra_headers {
        write!(raw, "{name}: {value}\r\n")?;
    }
    if let Some(body) = body {
        raw.push_str("Content-Type: application/json\r\n");
        write!(raw, "Content-Length: {}\r\n\r\n{body}", body.len())?;
    } else {
        raw.push_str("\r\n");
    }
    stream.write_all(raw.as_bytes()).await?;
    let mut buf = Vec::new();
    let n = stream.read_to_end(&mut buf).await?;
    let text = std::str::from_utf8(&buf[..n])?;
    let (head, body_part) = text.split_once("\r\n\r\n").ok_or("malformed HTTP")?;
    let mut lines = head.lines();
    let status_line = lines.next().ok_or("missing status line")?;
    let code: u16 = status_line
        .split_whitespace()
        .nth(1)
        .ok_or("missing status code")?
        .parse()?;
    let mut headers = Vec::new();
    for line in lines {
        if let Some((k, v)) = line.split_once(':') {
            headers.push((k.trim().to_owned(), v.trim().to_owned()));
        }
    }
    Ok(HttpResp {
        status: StatusCode::from_u16(code)?,
        body: body_part.to_owned(),
        headers,
    })
}

async fn start_test_server(
    prefix: &str,
) -> Result<
    (
        StopVmRouteFixture,
        SocketAddr,
        CancellationToken,
        JoinHandle<()>,
        String,
    ),
    Box<dyn Error>,
> {
    let harnesses = test_harness_policy()?;
    let (fixture, defer_signal) = StopVmRouteFixture::new_with_harnesses(prefix, harnesses).await?;
    drop(defer_signal);
    let shutdown = CancellationToken::new();
    let app = build_router(Arc::clone(&fixture.context));
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let addr = listener.local_addr()?;
    let stop = shutdown.clone();
    let handle = tokio::spawn(async move {
        assert!(
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { stop.cancelled().await })
                .await
                .is_ok()
        );
    });
    let owner_role = fixture
        .context
        .store
        .list_roles()?
        .into_iter()
        .find(|r| r.name == SEEDED_OWNER_ROLE_NAME)
        .ok_or("missing owner role")?;
    let (_, secret) = fixture
        .context
        .store
        .create_access_link(&CreateAccessLinkSpec {
            role_id: owner_role.id,
            label: Some(String::from("sec-test")),
            single_use: true,
            ttl_secs: Some(600),
            created_by_link_id: None,
        })?;
    let redeem = send_raw(
        addr,
        "GET",
        &format!("/auth/redeem?token={}", secret.expose_secret()),
        &[],
        None,
    )
    .await?;
    let cookie = redeem
        .header("set-cookie")
        .ok_or("missing cookie")?
        .split(';')
        .next()
        .ok_or("empty cookie")?
        .to_owned();
    Ok((fixture, addr, shutdown, handle, cookie))
}

async fn mock_single_model() -> impl IntoResponse {
    (
        StatusCode::OK,
        [("content-type", "application/json")],
        r#"{"data":[{"id":"gpt-4o","name":"GPT-4o"}]}"#,
    )
}

async fn assert_csrf_and_probe_checks(
    addr: SocketAddr,
    cookie: &str,
    create_body: &str,
    header_secret: &str,
) -> Result<(), Box<dyn Error>> {
    let cross_origin = send_raw(
        addr,
        "POST",
        "/api/settings/providers",
        &[("Cookie", cookie), ("Origin", "https://evil.example")],
        Some(create_body),
    )
    .await?;
    assert_eq!(cross_origin.status, StatusCode::FORBIDDEN);

    let cross_site = send_raw(
        addr,
        "POST",
        "/api/settings/providers",
        &[("Cookie", cookie), ("Sec-Fetch-Site", "cross-site")],
        Some(create_body),
    )
    .await?;
    assert_eq!(cross_site.status, StatusCode::FORBIDDEN);

    let created = send_raw(
        addr,
        "POST",
        "/api/settings/providers",
        &[
            ("Cookie", cookie),
            ("Origin", "http://127.0.0.1"),
            ("Sec-Fetch-Site", "same-origin"),
        ],
        Some(create_body),
    )
    .await?;
    assert_eq!(created.status, StatusCode::CREATED, "{}", created.body);
    assert!(!created.body.contains(header_secret));
    let summary: ProviderInstanceSummaryDto = serde_json::from_str(&created.body)?;
    assert_eq!(summary.health_status, ProviderHealthStatusWire::Unknown);
    assert_eq!(summary.custom_headers.len(), 1);
    assert_eq!(summary.custom_headers[0].name, "X-Tenant-Secret");
    assert_eq!(summary.custom_headers[0].value_preview, "sup...9999");

    let no_json_test = send_raw(
        addr,
        "POST",
        "/api/settings/providers/sec-provider/test",
        &[("Cookie", cookie)],
        None,
    )
    .await?;
    assert_eq!(no_json_test.status, StatusCode::UNSUPPORTED_MEDIA_TYPE);

    let tested = send_raw(
        addr,
        "POST",
        "/api/settings/providers/sec-provider/test",
        &[("Cookie", cookie)],
        Some("{}"),
    )
    .await?;
    assert_eq!(tested.status, StatusCode::OK, "{}", tested.body);
    let action: ProviderActionResponse = serde_json::from_str(&tested.body)?;
    assert_eq!(
        action.provider.health_status,
        ProviderHealthStatusWire::Healthy
    );
    assert_eq!(
        action.message,
        "Connected to Sec Provider (1 model discovered)"
    );
    Ok(())
}

async fn assert_patch_clear_and_validation(
    fixture: &StopVmRouteFixture,
    addr: SocketAddr,
    cookie: &str,
    header_secret: &str,
) -> Result<(), Box<dyn Error>> {
    let clear_patch = r#"{"default_wire_format":null,"declared_capabilities":null,"custom_headers":[{"name":"X-Tenant-Secret"}]}"#;
    let patched = send_raw(
        addr,
        "PATCH",
        "/api/settings/providers/sec-provider",
        &[("Cookie", cookie)],
        Some(clear_patch),
    )
    .await?;
    assert_eq!(patched.status, StatusCode::OK, "{}", patched.body);
    assert!(!patched.body.contains(header_secret));
    let patched_dto: ProviderInstanceSummaryDto = serde_json::from_str(&patched.body)?;
    assert_eq!(patched_dto.default_wire_format, None);
    assert_eq!(patched_dto.declared_capabilities, None);
    assert_eq!(patched_dto.custom_headers.len(), 1);
    assert_eq!(patched_dto.custom_headers[0].value_preview, "sup...9999");
    assert_eq!(patched_dto.health_status, ProviderHealthStatusWire::Unknown);

    let stored = fixture
        .context
        .store
        .get_provider_instance(&ProviderInstanceId::parse("sec-provider")?)?
        .ok_or("missing stored provider")?;
    assert_eq!(stored.config.custom_headers[0].value(), header_secret);

    let bad_openrouter = CreateProviderInstanceRequest {
        id: Some(String::from("bad-or")),
        kind: ProviderKind::OpenRouter,
        display_name: String::from("Bad OR"),
        base_url: String::from("https://openrouter.ai/api/v1"),
        enabled: true,
        api_key: None,
        default_wire_format: None,
        custom_headers: vec![ProviderHeaderDto {
            name: String::from("HTTP-Referer"),
            value: String::from("not-a-url"),
        }],
        declared_capabilities: None,
    };
    let rejected_or = send_raw(
        addr,
        "POST",
        "/api/settings/providers",
        &[("Cookie", cookie)],
        Some(&serde_json::to_string(&bad_openrouter)?),
    )
    .await?;
    assert_eq!(rejected_or.status, StatusCode::BAD_REQUEST);

    let patch_missing_val = UpdateProviderInstanceRequest {
        custom_headers: Some(vec![ProviderHeaderPatchDto {
            name: String::from("X-Brand-New"),
            value: None,
        }]),
        ..UpdateProviderInstanceRequest::default()
    };
    let rejected_patch = send_raw(
        addr,
        "PATCH",
        "/api/settings/providers/sec-provider",
        &[("Cookie", cookie)],
        Some(&serde_json::to_string(&patch_missing_val)?),
    )
    .await?;
    assert_eq!(rejected_patch.status, StatusCode::BAD_REQUEST);
    Ok(())
}

async fn assert_refresh_and_disable_hides_models(
    addr: SocketAddr,
    cookie: &str,
) -> Result<(), Box<dyn Error>> {
    let refreshed = send_raw(
        addr,
        "POST",
        "/api/settings/providers/sec-provider/refresh",
        &[("Cookie", cookie)],
        Some("{}"),
    )
    .await?;
    assert_eq!(refreshed.status, StatusCode::OK, "{}", refreshed.body);
    let refresh_action: ProviderActionResponse = serde_json::from_str(&refreshed.body)?;
    assert_eq!(
        refresh_action.message,
        "Refreshed 1 model from Sec Provider"
    );

    let before_disable = send_raw(
        addr,
        "GET",
        "/api/settings/models",
        &[("Cookie", cookie)],
        None,
    )
    .await?;
    assert_eq!(
        before_disable.status,
        StatusCode::OK,
        "{}",
        before_disable.body
    );
    assert!(before_disable.body.contains("gpt-4o"));

    let disabled = send_raw(
        addr,
        "PATCH",
        "/api/settings/providers/sec-provider",
        &[("Cookie", cookie)],
        Some(r#"{"enabled":false}"#),
    )
    .await?;
    assert_eq!(disabled.status, StatusCode::OK, "{}", disabled.body);

    let after_disable = send_raw(
        addr,
        "GET",
        "/api/settings/models",
        &[("Cookie", cookie)],
        None,
    )
    .await?;
    assert_eq!(
        after_disable.status,
        StatusCode::OK,
        "{}",
        after_disable.body
    );
    assert!(!after_disable.body.contains("gpt-4o"));
    Ok(())
}

#[tokio::test]
async fn csrf_headers_and_json_body_enforced_and_headers_are_write_only()
-> Result<(), Box<dyn Error>> {
    let listener = TcpListener::bind("127.0.0.1:0").await?;
    let mock_addr = listener.local_addr()?;
    let mock_stop = CancellationToken::new();
    let mock_stop_srv = mock_stop.clone();
    let mock_handle = tokio::spawn(async move {
        let app = Router::new().route("/v1/models", get(mock_single_model));
        assert!(
            axum::serve(listener, app)
                .with_graceful_shutdown(async move { mock_stop_srv.cancelled().await })
                .await
                .is_ok()
        );
    });

    let (fixture, addr, shutdown, handle, cookie) = start_test_server("providers-sec-csrf").await?;

    let header_secret = "super-secret-custom-header-token-9999";
    let create_req = CreateProviderInstanceRequest {
        id: Some(String::from("sec-provider")),
        kind: ProviderKind::OpenAiCompatible,
        display_name: String::from("Sec Provider"),
        base_url: format!("http://{mock_addr}/v1"),
        enabled: true,
        api_key: None,
        default_wire_format: Some(WireFormat::Responses),
        custom_headers: vec![ProviderHeaderDto {
            name: String::from("X-Tenant-Secret"),
            value: header_secret.to_owned(),
        }],
        declared_capabilities: Some(DeclaredCapabilities {
            context_window: Some(64_000),
            ..DeclaredCapabilities::default()
        }),
    };
    let create_body = serde_json::to_string(&create_req)?;

    assert_csrf_and_probe_checks(addr, &cookie, &create_body, header_secret).await?;
    assert_patch_clear_and_validation(&fixture, addr, &cookie, header_secret).await?;
    assert_refresh_and_disable_hides_models(addr, &cookie).await?;

    mock_stop.cancel();
    mock_handle.await?;
    shutdown.cancel();
    handle.await?;
    fixture.shutdown_context().await;
    Ok(())
}
