// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::io::Read as _;
use std::net::SocketAddr;

use axum::body::{Body, Bytes, to_bytes};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router, middleware};
use flate2::read::GzDecoder;
use futures_util::stream;
use hyper::client::conn::http1;
use hyper_util::rt::TokioIo;
use serde::{Deserialize, Serialize};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use super::{
    AcceptedEncodings, COMPRESSIBLE_MEDIA_TYPES, VARY_ACCEPT_ENCODING, compress_response,
    is_compressible_content_type,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ChatLedgerEntry {
    id: String,
    role: String,
    markdown: String,
    tool_name: String,
    status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct ChatLedgerPayload {
    conversation_id: String,
    entries: Vec<ChatLedgerEntry>,
}

fn sample_large_ledger() -> ChatLedgerPayload {
    let entries = (0..250_usize)
        .map(|index| ChatLedgerEntry {
            id: format!("entry-{index:04}"),
            role: if index % 2 == 0 {
                "assistant".to_owned()
            } else {
                "user".to_owned()
            },
            markdown: format!(
                "Turn {index}: inspected workspace crates, verified Axum router middleware, and confirmed HTTP response headers for conversation synchronization."
            ),
            tool_name: "read_file".to_owned(),
            status: "completed".to_owned(),
        })
        .collect();
    ChatLedgerPayload {
        conversation_id: "conv-ledger-compression-test".to_owned(),
        entries,
    }
}

struct TestServer {
    addr: SocketAddr,
    shutdown: Option<oneshot::Sender<()>>,
    task: tokio::task::JoinHandle<()>,
}

impl TestServer {
    async fn start(router: Router) -> Result<Self, Box<dyn Error>> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let (tx, rx) = oneshot::channel();
        let task = tokio::spawn(async move {
            let result = axum::serve(listener, router)
                .with_graceful_shutdown(async move {
                    if rx.await.is_err() {
                        tracing::trace!("test server shutdown channel dropped");
                    }
                })
                .await;
            assert!(result.is_ok());
        });
        Ok(Self {
            addr,
            shutdown: Some(tx),
            task,
        })
    }

    async fn send(
        &self,
        method: Method,
        path: &str,
        accept_encoding: Option<&str>,
    ) -> Result<(StatusCode, HeaderMap, Bytes), Box<dyn Error>> {
        let stream = TcpStream::connect(self.addr).await?;
        let (mut sender, conn) = http1::handshake(TokioIo::new(stream)).await?;
        let conn_task = tokio::spawn(async move {
            if let Err(error) = conn.await {
                tracing::trace!(%error, "test HTTP client connection closed");
            }
        });
        let mut builder = Request::builder()
            .method(method)
            .uri(path)
            .header(header::HOST, "127.0.0.1");
        if let Some(encoding) = accept_encoding {
            builder = builder.header(header::ACCEPT_ENCODING, encoding);
        }
        let request = builder.body(Body::empty())?;
        let response = sender.send_request(request).await?;
        let status = response.status();
        let headers = response.headers().clone();
        let body = to_bytes(Body::new(response.into_body()), usize::MAX).await?;
        drop(sender);
        conn_task.await?;
        Ok((status, headers, body))
    }

    async fn stop(mut self) -> Result<(), Box<dyn Error>> {
        if let Some(tx) = self.shutdown.take()
            && tx.send(()).is_err()
        {
            tracing::trace!("test server already stopped");
        }
        self.task.await?;
        Ok(())
    }
}

fn gunzip(bytes: &[u8]) -> Result<Vec<u8>, Box<dyn Error>> {
    let mut decoder = GzDecoder::new(bytes);
    let mut out = Vec::new();
    let bytes_read = decoder.read_to_end(&mut out)?;
    assert_eq!(bytes_read, out.len());
    Ok(out)
}

async fn handler_large_json() -> Json<ChatLedgerPayload> {
    Json(sample_large_ledger())
}

async fn handler_tiny_json() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/json"),
        )],
        "{}",
    )
}

async fn handler_etag_strong() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json; charset=utf-8"),
            ),
            (header::ETAG, HeaderValue::from_static("\"abc123\"")),
            (header::VARY, HeaderValue::from_static("Origin")),
        ],
        serde_json::to_string(&sample_large_ledger()).unwrap_or_default(),
    )
}

async fn handler_etag_weak() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::ETAG, HeaderValue::from_static("W/\"already-weak\"")),
            (
                header::VARY,
                HeaderValue::from_static("Origin, Accept-Encoding"),
            ),
        ],
        serde_json::to_string(&sample_large_ledger()).unwrap_or_default(),
    )
}

async fn handler_precompressed() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (header::CONTENT_ENCODING, HeaderValue::from_static("br")),
        ],
        vec![0x1b_u8; 512],
    )
}

async fn handler_sse() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        )],
        "data: hello\n\n".repeat(40),
    )
}

async fn handler_image() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(header::CONTENT_TYPE, HeaderValue::from_static("image/png"))],
        vec![0x89_u8; 1024],
    )
}

async fn handler_no_transform() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            ),
            (
                header::CACHE_CONTROL,
                HeaderValue::from_static("private, no-transform"),
            ),
        ],
        serde_json::to_string(&sample_large_ledger()).unwrap_or_default(),
    )
}

async fn handler_content_range() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("text/plain; charset=utf-8"),
            ),
            (
                header::CONTENT_RANGE,
                HeaderValue::from_static("bytes 0-99/1000"),
            ),
        ],
        "a".repeat(100),
    )
}

async fn handler_no_content() -> StatusCode {
    StatusCode::NO_CONTENT
}

async fn handler_error_json() -> impl IntoResponse {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("application/problem+json"),
        )],
        "{\"detail\":\"failure\"}".repeat(20),
    )
}

async fn handler_empty_text() -> impl IntoResponse {
    (
        StatusCode::OK,
        [(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/plain; charset=utf-8"),
        )],
        "",
    )
}

async fn handler_vary_star() -> impl IntoResponse {
    (
        StatusCode::OK,
        [
            (
                header::CONTENT_TYPE,
                HeaderValue::from_static("Application/JSON; Charset=UTF-8"),
            ),
            (header::VARY, HeaderValue::from_static("*")),
        ],
        serde_json::to_string(&sample_large_ledger()).unwrap_or_default(),
    )
}

async fn handler_stream() -> Response {
    let chunks: Vec<Result<Bytes, std::convert::Infallible>> = vec![
        Ok(Bytes::from(
            "{\"chunk\":1,\"padding\":\"aaaaaaaaaaaaaaa\"}\n",
        )),
        Ok(Bytes::from(
            "{\"chunk\":2,\"padding\":\"bbbbbbbbbbbbbbb\"}\n",
        )),
    ];
    let body = Body::from_stream(stream::iter(chunks));
    let mut response = Response::new(body);
    assert!(
        response
            .headers_mut()
            .insert(
                header::CONTENT_TYPE,
                HeaderValue::from_static("application/json"),
            )
            .is_none()
    );
    response.into_response()
}

fn test_router() -> Router {
    Router::new()
        .route("/api/large-json", get(handler_large_json))
        .route("/api/tiny-json", get(handler_tiny_json))
        .route("/api/etag-strong", get(handler_etag_strong))
        .route("/api/etag-weak", get(handler_etag_weak))
        .route("/api/precompressed", get(handler_precompressed))
        .route("/api/sse", get(handler_sse))
        .route("/api/image", get(handler_image))
        .route("/api/no-transform", get(handler_no_transform))
        .route("/api/content-range", get(handler_content_range))
        .route("/api/no-content", get(handler_no_content))
        .route("/api/error-json", get(handler_error_json))
        .route("/api/empty-text", get(handler_empty_text))
        .route("/api/vary-star", get(handler_vary_star))
        .route("/api/stream", get(handler_stream))
        .layer(middleware::from_fn(compress_response))
}

#[test]
fn accept_encoding_parsing_handles_x_gzip_wildcard_and_q_zero() {
    let mut headers = HeaderMap::new();
    assert!(!AcceptedEncodings::parse(&headers).accepts_gzip());

    assert!(
        headers
            .insert(header::ACCEPT_ENCODING, HeaderValue::from_static("x-gzip"))
            .is_none()
    );
    assert!(AcceptedEncodings::parse(&headers).accepts_gzip());

    assert!(
        headers
            .insert(
                header::ACCEPT_ENCODING,
                HeaderValue::from_static("gzip;q=0, *"),
            )
            .is_some()
    );
    assert!(!AcceptedEncodings::parse(&headers).accepts_gzip());

    assert!(
        headers
            .insert(header::ACCEPT_ENCODING, HeaderValue::from_static("*;q=0.5"))
            .is_some()
    );
    assert!(AcceptedEncodings::parse(&headers).accepts_gzip());

    assert!(
        headers
            .insert(
                header::ACCEPT_ENCODING,
                HeaderValue::from_static("br, gzip;q=0.001"),
            )
            .is_some()
    );
    assert!(AcceptedEncodings::parse(&headers).accepts_gzip());
}

#[test]
fn compressible_content_types_match_case_insensitively_with_parameters()
-> Result<(), Box<dyn Error>> {
    for media_type in COMPRESSIBLE_MEDIA_TYPES {
        let mut headers = HeaderMap::new();
        let value =
            HeaderValue::from_str(&format!("{}; charset=utf-8", media_type.to_uppercase()))?;
        assert!(headers.insert(header::CONTENT_TYPE, value).is_none());
        assert!(is_compressible_content_type(&headers), "{media_type}");
    }

    for rejected in [
        "image/png",
        "font/woff2",
        "application/octet-stream",
        "text/event-stream",
        "application/wasm",
    ] {
        let mut headers = HeaderMap::new();
        assert!(
            headers
                .insert(header::CONTENT_TYPE, HeaderValue::from_static(rejected))
                .is_none()
        );
        assert!(!is_compressible_content_type(&headers), "{rejected}");
    }

    assert!(!is_compressible_content_type(&HeaderMap::new()));
    Ok(())
}

#[tokio::test]
async fn large_json_response_compresses_and_round_trips() -> Result<(), Box<dyn Error>> {
    let server = TestServer::start(test_router()).await?;
    let expected = sample_large_ledger();
    let expected_raw = serde_json::to_vec(&expected)?;

    let (status, headers, wire_body) = server
        .send(Method::GET, "/api/large-json", Some("gzip, deflate, br"))
        .await?;

    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip"))
    );
    assert_eq!(
        headers.get(header::VARY),
        Some(&HeaderValue::from_static(VARY_ACCEPT_ENCODING))
    );
    assert_eq!(
        headers.get(header::CONTENT_LENGTH),
        Some(&HeaderValue::from(wire_body.len()))
    );
    assert!(
        wire_body.len() * 10 < expected_raw.len(),
        "expected >90% reduction on repetitive ledger JSON, got {} bytes from {} raw bytes",
        wire_body.len(),
        expected_raw.len()
    );

    let decoded = gunzip(&wire_body)?;
    assert_eq!(decoded, expected_raw);
    let round_tripped: ChatLedgerPayload = serde_json::from_slice(&decoded)?;
    assert_eq!(round_tripped, expected);

    server.stop().await
}

#[tokio::test]
async fn rejected_or_missing_accept_encoding_returns_uncompressed_with_vary()
-> Result<(), Box<dyn Error>> {
    let server = TestServer::start(test_router()).await?;
    let expected_raw = serde_json::to_vec(&sample_large_ledger())?;

    for accept_encoding in [None, Some("gzip;q=0"), Some("gzip;q=0, *"), Some("br")] {
        let (status, headers, body) = server
            .send(Method::GET, "/api/large-json", accept_encoding)
            .await?;
        assert_eq!(status, StatusCode::OK);
        assert!(headers.get(header::CONTENT_ENCODING).is_none());
        assert_eq!(
            headers.get(header::VARY),
            Some(&HeaderValue::from_static(VARY_ACCEPT_ENCODING))
        );
        assert_eq!(body.as_ref(), expected_raw.as_slice());
    }

    server.stop().await
}

#[tokio::test]
async fn ineligible_responses_pass_through_untouched() -> Result<(), Box<dyn Error>> {
    let server = TestServer::start(test_router()).await?;

    let (status, headers, body) = server
        .send(Method::GET, "/api/precompressed", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("br"))
    );
    assert!(headers.get(header::VARY).is_none());
    assert_eq!(body.as_ref(), vec![0x1b_u8; 512].as_slice());

    let (status, headers, body) = server.send(Method::GET, "/api/sse", Some("gzip")).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert!(headers.get(header::VARY).is_none());
    assert_eq!(body.as_ref(), "data: hello\n\n".repeat(40).as_bytes());

    let (status, headers, body) = server.send(Method::GET, "/api/image", Some("gzip")).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert!(headers.get(header::VARY).is_none());
    assert_eq!(body.as_ref(), vec![0x89_u8; 1024].as_slice());

    let (status, headers, _) = server
        .send(Method::GET, "/api/no-transform", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert!(headers.get(header::VARY).is_none());

    let (status, headers, body) = server
        .send(Method::GET, "/api/content-range", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert!(headers.get(header::VARY).is_none());
    assert_eq!(body.as_ref(), "a".repeat(100).as_bytes());

    let (status, headers, body) = server
        .send(Method::HEAD, "/api/large-json", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert!(headers.get(header::VARY).is_none());
    assert!(body.is_empty());

    let (status, headers, body) = server
        .send(Method::GET, "/api/no-content", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert!(headers.get(header::VARY).is_none());
    assert!(body.is_empty());

    let (status, headers, body) = server
        .send(Method::GET, "/api/error-json", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert!(headers.get(header::VARY).is_none());
    assert_eq!(
        body.as_ref(),
        "{\"detail\":\"failure\"}".repeat(20).as_bytes()
    );

    let (status, headers, body) = server
        .send(Method::GET, "/api/stream", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert!(headers.get(header::VARY).is_none());
    assert_eq!(
        body.as_ref(),
        b"{\"chunk\":1,\"padding\":\"aaaaaaaaaaaaaaa\"}\n{\"chunk\":2,\"padding\":\"bbbbbbbbbbbbbbb\"}\n"
    );

    server.stop().await
}

#[tokio::test]
async fn tiny_json_body_falls_back_to_uncompressed_with_vary() -> Result<(), Box<dyn Error>> {
    let server = TestServer::start(test_router()).await?;

    let (status, headers, body) = server
        .send(Method::GET, "/api/tiny-json", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(
        headers.get(header::VARY),
        Some(&HeaderValue::from_static(VARY_ACCEPT_ENCODING))
    );
    assert_eq!(body.as_ref(), b"{}");

    let (status, headers, body) = server
        .send(Method::GET, "/api/empty-text", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(
        headers.get(header::VARY),
        Some(&HeaderValue::from_static(VARY_ACCEPT_ENCODING))
    );
    assert!(body.is_empty());

    server.stop().await
}

#[tokio::test]
async fn etag_weakening_and_vary_merging_follow_rfc9110() -> Result<(), Box<dyn Error>> {
    let server = TestServer::start(test_router()).await?;

    let (status, headers, wire_body) = server
        .send(Method::GET, "/api/etag-strong", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip"))
    );
    assert_eq!(
        headers.get(header::ETAG),
        Some(&HeaderValue::from_static("W/\"abc123\""))
    );
    assert_eq!(
        headers.get(header::VARY),
        Some(&HeaderValue::from_static("Origin, Accept-Encoding"))
    );
    assert_eq!(headers.get_all(header::VARY).iter().count(), 1);
    assert_ne!(gunzip(&wire_body)?, [] as [u8; 0]);

    let (status, headers, _) = server.send(Method::GET, "/api/etag-strong", None).await?;
    assert_eq!(status, StatusCode::OK);
    assert!(headers.get(header::CONTENT_ENCODING).is_none());
    assert_eq!(
        headers.get(header::ETAG),
        Some(&HeaderValue::from_static("\"abc123\""))
    );
    assert_eq!(
        headers.get(header::VARY),
        Some(&HeaderValue::from_static("Origin, Accept-Encoding"))
    );

    let (status, headers, wire_body) = server
        .send(Method::GET, "/api/etag-weak", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip"))
    );
    assert_eq!(
        headers.get(header::ETAG),
        Some(&HeaderValue::from_static("W/\"already-weak\""))
    );
    assert_eq!(
        headers.get(header::VARY),
        Some(&HeaderValue::from_static("Origin, Accept-Encoding"))
    );
    assert_eq!(headers.get_all(header::VARY).iter().count(), 1);
    assert_ne!(gunzip(&wire_body)?, [] as [u8; 0]);

    let (status, headers, wire_body) = server
        .send(Method::GET, "/api/vary-star", Some("gzip"))
        .await?;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get(header::CONTENT_ENCODING),
        Some(&HeaderValue::from_static("gzip"))
    );
    assert_eq!(
        headers.get(header::VARY),
        Some(&HeaderValue::from_static("*"))
    );
    assert_eq!(headers.get_all(header::VARY).iter().count(), 1);
    assert_ne!(gunzip(&wire_body)?, [] as [u8; 0]);

    server.stop().await
}
