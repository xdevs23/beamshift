// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;
use std::time::Duration;

use beamshift_core::llm::{NormalizedBaseUrl, ProviderHeader, SecretString};
use bytes::Bytes;
use http::header::{
    ACCEPT, AUTHORIZATION, CONNECTION, CONTENT_TYPE, HOST, HeaderName, HeaderValue, USER_AGENT,
};
use http::{HeaderMap, Method, Request, StatusCode};
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use rustls::pki_types::ServerName;
use rustls::{ClientConfig, RootCertStore};
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio_rustls::TlsConnector;
use tokio_util::sync::CancellationToken;

use crate::error::{LlmError, RequestValidationError, TimeoutStage, TransportError};
use crate::target_url::{TargetEndpoint, TargetScheme, parse_target_endpoint};

const FORBIDDEN_CUSTOM_HEADERS: &[&str] = &[
    "host",
    "content-length",
    "transfer-encoding",
    "connection",
    "te",
    "trailer",
    "upgrade",
    "keep-alive",
    "proxy-connection",
    "accept",
    "content-type",
    "user-agent",
    "authorization",
    "proxy-authorization",
    "x-api-key",
    "api-key",
    "cookie",
    "set-cookie",
];

const DEFAULT_CONNECT_TIMEOUT_SECS: u64 = 15;
const DEFAULT_IDLE_TIMEOUT_SECS: u64 = 120;
const DEFAULT_MAX_RESPONSE_BYTES: usize = 16 * 1024 * 1024;
const DEFAULT_MAX_ERROR_BODY_BYTES: usize = 256 * 1024;
const DEFAULT_MAX_SSE_EVENT_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpTransportConfig {
    pub connect_timeout: Duration,
    pub idle_timeout: Duration,
    pub max_response_bytes: usize,
    pub max_error_body_bytes: usize,
    pub max_sse_event_bytes: usize,
}

impl Default for HttpTransportConfig {
    fn default() -> Self {
        Self {
            connect_timeout: Duration::from_secs(DEFAULT_CONNECT_TIMEOUT_SECS),
            idle_timeout: Duration::from_secs(DEFAULT_IDLE_TIMEOUT_SECS),
            max_response_bytes: DEFAULT_MAX_RESPONSE_BYTES,
            max_error_body_bytes: DEFAULT_MAX_ERROR_BODY_BYTES,
            max_sse_event_bytes: DEFAULT_MAX_SSE_EVENT_BYTES,
        }
    }
}

struct AbortOnDrop {
    handle: JoinHandle<()>,
}

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.handle.abort();
    }
}

pub(crate) struct HttpResponseStream {
    body: Incoming,
    conn_guard: Option<AbortOnDrop>,
    idle_timeout: Duration,
    cancellation: CancellationToken,
}

impl HttpResponseStream {
    pub(crate) async fn next_chunk(&mut self) -> Option<Result<Bytes, LlmError>> {
        loop {
            if self.cancellation.is_cancelled() {
                drop(self.conn_guard.take());
                return Some(Err(LlmError::Cancelled));
            }
            let frame_result = tokio::select! {
                biased;
                () = self.cancellation.cancelled() => {
                    drop(self.conn_guard.take());
                    return Some(Err(LlmError::Cancelled));
                }
                timed = tokio::time::timeout(self.idle_timeout, self.body.frame()) => {
                    if let Ok(frame) = timed {
                        frame
                    } else {
                        drop(self.conn_guard.take());
                        return Some(Err(LlmError::Timeout {
                            stage: TimeoutStage::StreamIdle,
                        }));
                    }
                }
            };

            match frame_result {
                Some(Ok(frame)) => {
                    if let Ok(data) = frame.into_data()
                        && !data.is_empty()
                    {
                        return Some(Ok(data));
                    }
                }
                Some(Err(err)) => {
                    drop(self.conn_guard.take());
                    return Some(Err(LlmError::Connectivity {
                        operation: "read_response_frame",
                        source: TransportError::Hyper(err),
                    }));
                }
                None => {
                    drop(self.conn_guard.take());
                    return None;
                }
            }
        }
    }

    pub(crate) async fn read_bounded(&mut self, max_bytes: usize) -> Result<Vec<u8>, LlmError> {
        let mut collected = Vec::new();
        while let Some(chunk) = self.next_chunk().await {
            let bytes = chunk?;
            let next_len = collected.len().saturating_add(bytes.len());
            if next_len > max_bytes {
                drop(self.conn_guard.take());
                return Err(LlmError::ResponseTooLarge {
                    limit_bytes: max_bytes,
                });
            }
            collected.extend_from_slice(&bytes);
        }
        Ok(collected)
    }

    pub(crate) async fn read_prefix_bounded(
        &mut self,
        max_bytes: usize,
    ) -> Result<Vec<u8>, LlmError> {
        if self.cancellation.is_cancelled() {
            drop(self.conn_guard.take());
            return Err(LlmError::Cancelled);
        }
        if max_bytes == 0 {
            drop(self.conn_guard.take());
            return Ok(Vec::new());
        }
        let mut collected = Vec::new();
        while let Some(chunk) = self.next_chunk().await {
            match chunk {
                Ok(bytes) => {
                    let remaining = max_bytes.saturating_sub(collected.len());
                    if bytes.len() >= remaining {
                        collected.extend_from_slice(&bytes[..remaining]);
                        drop(self.conn_guard.take());
                        return Ok(collected);
                    }
                    collected.extend_from_slice(&bytes);
                }
                Err(LlmError::Cancelled) => {
                    drop(self.conn_guard.take());
                    return Err(LlmError::Cancelled);
                }
                Err(read_err) => {
                    tracing::debug!(error = %read_err, "error response body read failed");
                    drop(self.conn_guard.take());
                    return Ok(collected);
                }
            }
        }
        Ok(collected)
    }
}

pub(crate) struct RawHttpResponse {
    pub status: StatusCode,
    pub headers: HeaderMap,
    pub stream: HttpResponseStream,
}

pub(crate) struct HttpRequestParams<'a> {
    pub method: Method,
    pub base_url: &'a NormalizedBaseUrl,
    pub endpoint_path: &'a str,
    pub api_key: Option<&'a SecretString>,
    pub custom_headers: &'a [ProviderHeader],
    pub accept: &'a str,
    pub body: Option<Bytes>,
    pub cancellation: CancellationToken,
}

#[derive(Debug, Clone)]
pub(crate) struct HttpClient {
    tls_config: Arc<ClientConfig>,
    config: HttpTransportConfig,
}

impl HttpClient {
    pub(crate) fn new(config: HttpTransportConfig) -> Result<Self, LlmError> {
        let mut roots = RootCertStore::empty();
        roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
        let tls_config =
            ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                .with_safe_default_protocol_versions()
                .map_err(|source| LlmError::Connectivity {
                    operation: "init_tls_config",
                    source: TransportError::TlsConfig(source),
                })?
                .with_root_certificates(roots)
                .with_no_client_auth();
        Ok(Self {
            tls_config: Arc::new(tls_config),
            config,
        })
    }

    #[must_use]
    pub(crate) const fn config(&self) -> &HttpTransportConfig {
        &self.config
    }

    pub(crate) async fn send(
        &self,
        params: HttpRequestParams<'_>,
    ) -> Result<RawHttpResponse, LlmError> {
        let HttpRequestParams {
            method,
            base_url,
            endpoint_path,
            api_key,
            custom_headers,
            accept,
            body,
            cancellation,
        } = params;
        if cancellation.is_cancelled() {
            return Err(LlmError::Cancelled);
        }
        let target = parse_target_endpoint(base_url, endpoint_path)?;
        let request = build_http_request(method, &target, api_key, custom_headers, accept, body)?;

        let tcp = connect_tcp(
            &target.host,
            target.port,
            self.config.connect_timeout,
            &cancellation,
        )
        .await?;

        let (response, conn_guard) = match target.scheme {
            TargetScheme::Https => {
                let server_name = ServerName::try_from(target.host.clone()).map_err(|_| {
                    LlmError::Connectivity {
                        operation: "tls_server_name",
                        source: TransportError::InvalidServerName {
                            host: target.host.clone(),
                        },
                    }
                })?;
                let connector = TlsConnector::from(Arc::clone(&self.tls_config));
                let tls_stream = run_with_cancel_timeout(
                    &cancellation,
                    self.config.connect_timeout,
                    TimeoutStage::TlsHandshake,
                    connector.connect(server_name, tcp),
                )
                .await?
                .map_err(|source| LlmError::Connectivity {
                    operation: "tls_handshake",
                    source: TransportError::Io(source),
                })?;
                send_over_http1(tls_stream, request, self.config.idle_timeout, &cancellation)
                    .await?
            }
            TargetScheme::Http => {
                send_over_http1(tcp, request, self.config.idle_timeout, &cancellation).await?
            }
        };

        let (parts, incoming) = response.into_parts();
        Ok(RawHttpResponse {
            status: parts.status,
            headers: parts.headers,
            stream: HttpResponseStream {
                body: incoming,
                conn_guard: Some(conn_guard),
                idle_timeout: self.config.idle_timeout,
                cancellation,
            },
        })
    }
}

fn build_http_request(
    method: Method,
    target: &TargetEndpoint,
    api_key: Option<&SecretString>,
    custom_headers: &[ProviderHeader],
    accept: &str,
    body: Option<Bytes>,
) -> Result<Request<Full<Bytes>>, LlmError> {
    let mut builder = Request::builder()
        .method(method)
        .uri(&target.path_and_query)
        .header(HOST, &target.host_header)
        .header(USER_AGENT, "Beamshift")
        .header(ACCEPT, accept)
        .header(CONNECTION, "close");

    if body.is_some() {
        builder = builder.header(CONTENT_TYPE, "application/json");
    }

    if let Some(secret) = api_key
        && !secret.is_empty()
    {
        let mut auth_value = HeaderValue::from_str(&format!("Bearer {}", secret.expose_secret()))
            .map_err(|_| LlmError::InvalidRequest {
            reason: RequestValidationError::InvalidCustomHeader {
                name: String::from("authorization"),
            },
        })?;
        auth_value.set_sensitive(true);
        builder = builder.header(AUTHORIZATION, auth_value);
    }

    for custom in custom_headers {
        if FORBIDDEN_CUSTOM_HEADERS
            .iter()
            .any(|forbidden| custom.name().eq_ignore_ascii_case(forbidden))
        {
            return Err(LlmError::InvalidRequest {
                reason: RequestValidationError::ForbiddenCustomHeader {
                    name: custom.name().to_owned(),
                },
            });
        }
        let name = HeaderName::from_bytes(custom.name().as_bytes()).map_err(|_| {
            LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidCustomHeader {
                    name: custom.name().to_owned(),
                },
            }
        })?;
        let mut value =
            HeaderValue::from_str(custom.value()).map_err(|_| LlmError::InvalidRequest {
                reason: RequestValidationError::InvalidCustomHeader {
                    name: custom.name().to_owned(),
                },
            })?;
        value.set_sensitive(true);
        builder = builder.header(name, value);
    }

    let payload = body.unwrap_or_default();
    builder
        .body(Full::new(payload))
        .map_err(|source| LlmError::Connectivity {
            operation: "build_http_request",
            source: TransportError::Http(source),
        })
}

async fn connect_tcp(
    host: &str,
    port: u16,
    timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<TcpStream, LlmError> {
    let stream = run_with_cancel_timeout(
        cancellation,
        timeout,
        TimeoutStage::Connect,
        TcpStream::connect((host, port)),
    )
    .await?
    .map_err(|source| LlmError::Connectivity {
        operation: "tcp_connect",
        source: TransportError::Io(source),
    })?;
    Ok(stream)
}

async fn send_over_http1<IO>(
    io: IO,
    request: Request<Full<Bytes>>,
    idle_timeout: Duration,
    cancellation: &CancellationToken,
) -> Result<(http::Response<Incoming>, AbortOnDrop), LlmError>
where
    IO: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin + Send + 'static,
{
    let (mut sender, conn) = run_with_cancel_timeout(
        cancellation,
        idle_timeout,
        TimeoutStage::Connect,
        http1::handshake(TokioIo::new(io)),
    )
    .await?
    .map_err(|source| LlmError::Connectivity {
        operation: "http1_handshake",
        source: TransportError::Hyper(source),
    })?;

    let conn_guard = AbortOnDrop {
        handle: tokio::spawn(async move {
            if let Err(err) = conn.await {
                tracing::debug!(error = %err, "llm provider http1 connection closed with error");
            }
        }),
    };

    let response = run_with_cancel_timeout(
        cancellation,
        idle_timeout,
        TimeoutStage::ResponseHeaders,
        sender.send_request(request),
    )
    .await?
    .map_err(|source| LlmError::Connectivity {
        operation: "http1_send_request",
        source: TransportError::Hyper(source),
    })?;

    Ok((response, conn_guard))
}

async fn run_with_cancel_timeout<F, T>(
    cancellation: &CancellationToken,
    timeout: Duration,
    stage: TimeoutStage,
    future: F,
) -> Result<T, LlmError>
where
    F: std::future::Future<Output = T>,
{
    tokio::select! {
        biased;
        () = cancellation.cancelled() => Err(LlmError::Cancelled),
        timed = tokio::time::timeout(timeout, future) => {
            timed.map_err(|_| LlmError::Timeout { stage })
        }
    }
}
