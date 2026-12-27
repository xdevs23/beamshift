// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod support;

use std::env;
use std::error::Error;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::ws::{WebSocket, WebSocketUpgrade};
use axum::http::header::{ALT_SVC, CONNECTION, DATE, SEC_WEBSOCKET_VERSION};
use axum::http::{Method, Request, Response, StatusCode, Version};
use axum::routing::{any, get, post};
use beamshift_core::change::{ChangeBus, ChangeSignal};
use beamshift_server::control::{TcpListenerHandoff, UdpSocketHandoff};
use beamshift_server::tls::{
    Http3Listener, TailscaleSocketConfig, TailscaleTlsResolver, TailscaleTlsState,
    prepare_server_config, serve_with_handoff,
};
use bytes::{Buf, Bytes};
use futures_util::{SinkExt, StreamExt};
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::{http1, http2};
use hyper::ext::Protocol;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::tungstenite::protocol::Role;
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use support::{ALPN_HTTP_1_1, ALPN_HTTP_2, Http3Client, SERVER_NAME, TrustingClient};

struct IgnoringBus;

impl ChangeBus for IgnoringBus {
    fn publish(&self, signal: ChangeSignal) {
        eprintln!("unexpected change signal: {signal:?}");
    }
}

struct TempDataDir {
    path: PathBuf,
}

impl Drop for TempDataDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.path) {
            eprintln!("cleanup failed for {}: {err}", self.path.display());
        }
    }
}

struct HttpsServer {
    address: SocketAddr,
    tcp_handoff: TcpListenerHandoff,
    udp_handoff: UdpSocketHandoff,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

impl HttpsServer {
    fn start(
        data_dir: &TempDataDir,
        tcp: StdTcpListener,
        udp: StdUdpSocket,
    ) -> Result<Self, Box<dyn Error>> {
        tcp.set_nonblocking(true)?;
        let address = tcp.local_addr()?;
        assert_eq!(udp.local_addr()?, address);
        let config = prepare_server_config(&data_dir.path, address.ip())?;
        let shutdown = CancellationToken::new();
        let tailscale = TailscaleTlsResolver::new(
            TailscaleSocketConfig {
                path: data_dir.path.join("absent-tailscaled.sock"),
                explicit: false,
            },
            Arc::new(TailscaleTlsState::new(Arc::new(IgnoringBus))),
            shutdown.clone(),
        );
        let (tcp_handoff, tcp_handoff_rx) = TcpListenerHandoff::pair();
        let (udp_handoff, udp_handoff_rx) = UdpSocketHandoff::pair();
        let task = tokio::spawn(serve_with_handoff(
            TcpListener::from_std(tcp)?,
            config,
            tailscale,
            test_router(),
            shutdown.clone(),
            tcp_handoff_rx,
            Some(Http3Listener {
                socket: udp,
                handoff_rx: udp_handoff_rx,
            }),
        ));
        Ok(Self {
            address,
            tcp_handoff,
            udp_handoff,
            shutdown,
            task,
        })
    }

    fn expected_alt_svc(&self) -> String {
        format!("h3=\":{}\"; ma=86400", self.address.port())
    }

    async fn stop(self) -> Result<(), Box<dyn Error>> {
        self.shutdown.cancel();
        self.task.await?;
        Ok(())
    }
}

fn bind_same_port_sockets() -> Result<(StdTcpListener, StdUdpSocket), Box<dyn Error>> {
    loop {
        let tcp = StdTcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))?;
        match StdUdpSocket::bind(tcp.local_addr()?) {
            Ok(udp) => return Ok((tcp, udp)),
            Err(err) if err.kind() == std::io::ErrorKind::AddrInUse => {}
            Err(err) => return Err(err.into()),
        }
    }
}

fn start_server() -> Result<(TempDataDir, HttpsServer, TrustingClient), Box<dyn Error>> {
    let path = env::temp_dir().join(format!("bs-https-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&path)?;
    let data_dir = TempDataDir { path };
    let (tcp, udp) = bind_same_port_sockets()?;
    let server = HttpsServer::start(&data_dir, tcp, udp)?;
    let client = TrustingClient::for_data_dir(&data_dir.path)?;
    Ok((data_dir, server, client))
}

fn test_router() -> Router {
    Router::new()
        .route("/api/health", get(|| async { "healthy" }))
        .route("/echo", post(|body: Body| async { body }))
        .route(
            "/connection-header",
            get(|| async { ([(CONNECTION, "keep-alive")], "stripped") }),
        )
        .route(
            "/reject-upload",
            post(|| async { (StatusCode::PAYLOAD_TOO_LARGE, "too large") }),
        )
        .route(
            "/echo-socket",
            any(|upgrade: WebSocketUpgrade| async { upgrade.on_upgrade(echo_socket) }),
        )
}

async fn echo_socket(mut socket: WebSocket) {
    while let Some(Ok(message)) = socket.recv().await {
        if socket.send(message).await.is_err() {
            break;
        }
    }
}

fn alt_svc_of<B>(response: &Response<B>) -> Result<&str, Box<dyn Error>> {
    Ok(response
        .headers()
        .get(ALT_SVC)
        .ok_or("missing Alt-Svc header")?
        .to_str()?)
}

async fn echo_chunk(
    stream: &mut support::Http3Stream,
    chunk: &'static [u8],
) -> Result<(), Box<dyn Error>> {
    stream.send_data(Bytes::from_static(chunk)).await?;
    let mut echoed = Vec::new();
    while echoed.len() < chunk.len() {
        let mut received = stream
            .recv_data()
            .await?
            .ok_or("echo ended before the chunk returned")?;
        echoed.extend_from_slice(&received.copy_to_bytes(received.remaining()));
    }
    assert_eq!(echoed, chunk);
    Ok(())
}

async fn open_echo(client: &mut Http3Client) -> Result<support::Http3Stream, Box<dyn Error>> {
    let request = Request::post(format!("https://{SERVER_NAME}/echo")).body(())?;
    client.send(request).await
}

#[tokio::test]
async fn http3_serves_requests_and_streams_bodies_both_ways() -> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let mut http3 = client.connect_http3(server.address).await?;

    let (response, body) = http3.get("/api/health").await?;
    assert_eq!(body, "healthy");
    assert_eq!(alt_svc_of(&response)?, server.expected_alt_svc());
    assert!(response.headers().contains_key(DATE));

    let (response, body) = http3.get("/connection-header").await?;
    assert_eq!(body, "stripped");
    assert!(!response.headers().contains_key(CONNECTION));

    let mut stream = open_echo(&mut http3).await?;
    stream.send_data(Bytes::from_static(b"first")).await?;
    let response = stream.recv_response().await?;
    assert_eq!(response.status(), StatusCode::OK);
    let mut received = stream.recv_data().await?.ok_or("missing first echo")?;
    assert_eq!(received.copy_to_bytes(received.remaining()), "first");
    echo_chunk(&mut stream, b"second, sent after the first came back").await?;
    stream.finish().await?;
    assert!(stream.recv_data().await?.is_none());

    drop(http3);
    server.stop().await
}

#[tokio::test]
async fn http3_early_response_reaches_client_with_unfinished_upload() -> Result<(), Box<dyn Error>>
{
    let (_data_dir, server, client) = start_server()?;
    let mut http3 = client.connect_http3(server.address).await?;
    let request = Request::post(format!("https://{SERVER_NAME}/reject-upload")).body(())?;
    let mut stream = http3.send(request).await?;

    let response = stream.recv_response().await?;
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);
    let mut body = stream.recv_data().await?.ok_or("missing response body")?;
    assert_eq!(body.copy_to_bytes(body.remaining()), "too large");

    let stopped = loop {
        if let Err(err) = stream.send_data(Bytes::from_static(b"more upload")).await {
            break err;
        }
        tokio::task::yield_now().await;
    };
    assert!(
        stopped.is_h3_no_error(),
        "upload was stopped with an error: {stopped}"
    );

    drop((stream, http3));
    server.stop().await
}

#[tokio::test]
async fn tls_clients_negotiate_http2_and_learn_about_http3() -> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let tls = client
        .connect_tls(server.address, &[ALPN_HTTP_2, ALPN_HTTP_1_1])
        .await?;
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN_HTTP_2));
    let (mut sender, connection) =
        http2::handshake::<_, _, Empty<Bytes>>(TokioExecutor::new(), TokioIo::new(tls)).await?;
    let connection = tokio::spawn(connection);

    let response = sender
        .send_request(Request::get(format!("https://{SERVER_NAME}/api/health")).body(Empty::new())?)
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), Version::HTTP_2);
    assert_eq!(alt_svc_of(&response)?, server.expected_alt_svc());
    assert_eq!(response.into_body().collect().await?.to_bytes(), "healthy");

    drop(sender);
    connection.await??;
    server.stop().await
}

#[tokio::test]
async fn websockets_run_over_http2_extended_connect() -> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let tls = client.connect_tls(server.address, &[ALPN_HTTP_2]).await?;
    let (mut sender, connection) =
        http2::handshake::<_, _, Empty<Bytes>>(TokioExecutor::new(), TokioIo::new(tls)).await?;
    let connection = tokio::spawn(connection);
    let settled = sender
        .send_request(Request::get(format!("https://{SERVER_NAME}/api/health")).body(Empty::new())?)
        .await?;
    assert_eq!(settled.status(), StatusCode::OK);

    let response = sender
        .send_request(
            Request::builder()
                .method(Method::CONNECT)
                .uri(format!("https://{SERVER_NAME}/echo-socket"))
                .header(SEC_WEBSOCKET_VERSION, "13")
                .extension(Protocol::from_static("websocket"))
                .body(Empty::new())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let upgraded = hyper::upgrade::on(response).await?;
    let mut socket =
        WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Client, None).await;
    socket.send(Message::text("over http/2")).await?;
    let echoed = socket.next().await.ok_or("socket closed before echo")??;
    assert_eq!(echoed, Message::text("over http/2"));
    socket.close(None).await?;

    drop((socket, sender));
    connection.await??;
    server.stop().await
}

#[tokio::test]
async fn http1_only_clients_are_still_served() -> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let tls = client.connect_tls(server.address, &[ALPN_HTTP_1_1]).await?;
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN_HTTP_1_1));
    let (mut sender, connection) = http1::handshake::<_, Empty<Bytes>>(TokioIo::new(tls)).await?;
    let connection = tokio::spawn(connection);

    let response = sender
        .send_request(
            Request::get("/api/health")
                .header("host", SERVER_NAME)
                .body(Empty::new())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    assert_eq!(response.version(), Version::HTTP_11);
    assert_eq!(alt_svc_of(&response)?, server.expected_alt_svc());
    assert_eq!(response.into_body().collect().await?.to_bytes(), "healthy");

    drop(sender);
    connection.await??;
    server.stop().await
}

#[tokio::test]
async fn aborted_transfer_keeps_open_and_new_http3_connections_working()
-> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let mut existing = client.connect_http3(server.address).await?;
    let mut stream = open_echo(&mut existing).await?;
    stream.send_data(Bytes::from_static(b"before")).await?;
    assert_eq!(stream.recv_response().await?.status(), StatusCode::OK);
    let mut received = stream.recv_data().await?.ok_or("missing echo")?;
    assert_eq!(received.copy_to_bytes(received.remaining()), "before");

    let (cloned, lease) = server.udp_handoff.pause_and_clone().await?;
    assert_eq!(cloned.local_addr()?, server.address);
    echo_chunk(&mut stream, b"while paused").await?;
    drop(cloned);
    lease.resume();

    echo_chunk(&mut stream, b"after resume").await?;
    stream.finish().await?;
    let mut fresh = client.connect_http3(server.address).await?;
    assert_eq!(fresh.get("/api/health").await?.1, "healthy");

    drop((stream, existing, fresh));
    server.stop().await
}

#[tokio::test]
async fn released_port_is_free_and_aborting_the_rebind_restores_http3() -> Result<(), Box<dyn Error>>
{
    let (_data_dir, server, client) = start_server()?;
    let mut before = client.connect_http3(server.address).await?;
    assert_eq!(before.get("/api/health").await?.1, "healthy");
    let connection = before.connection.clone();
    let closing_client = tokio::spawn(async move {
        let reason = connection.closed().await;
        drop(before);
        reason
    });

    let lease = server.udp_handoff.release_for_rebind().await?;
    let reason = closing_client.await?;
    assert!(
        matches!(reason, quinn::ConnectionError::ApplicationClosed(_)),
        "unexpected close reason: {reason}"
    );
    let taken = StdUdpSocket::bind(server.address)?;
    drop(taken);
    lease.resume();

    let mut after = client.connect_http3(server.address).await?;
    assert_eq!(after.get("/api/health").await?.1, "healthy");
    drop(after);
    server.stop().await
}

#[tokio::test]
async fn committed_transfer_finishes_open_requests_before_closing() -> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let mut http3 = client.connect_http3(server.address).await?;
    let mut stream = open_echo(&mut http3).await?;
    stream.send_data(Bytes::from_static(b"before")).await?;
    assert_eq!(stream.recv_response().await?.status(), StatusCode::OK);
    let mut received = stream.recv_data().await?.ok_or("missing echo")?;
    assert_eq!(received.copy_to_bytes(received.remaining()), "before");

    let (cloned, lease) = server.udp_handoff.pause_and_clone().await?;
    lease.commit();
    echo_chunk(&mut stream, b"after commit").await?;
    stream.finish().await?;
    assert!(stream.recv_data().await?.is_none());

    drop(stream);
    let reason = http3.closed_by_server().await?;
    assert!(
        matches!(reason, quinn::ConnectionError::ApplicationClosed(_))
            || matches!(reason, quinn::ConnectionError::LocallyClosed),
        "unexpected close reason: {reason}"
    );
    drop(cloned);
    server.stop().await
}

#[tokio::test]
async fn transferred_sockets_serve_from_the_replacement_server() -> Result<(), Box<dyn Error>> {
    let (data_dir, old, client) = start_server()?;
    let (tcp, tcp_lease) = old.tcp_handoff.pause_and_clone().await?;
    let (udp, udp_lease) = old.udp_handoff.pause_and_clone().await?;
    let new = HttpsServer::start(&data_dir, tcp, udp)?;
    tcp_lease.commit();
    udp_lease.commit();
    old.stop().await?;

    let mut http3 = client.connect_http3(new.address).await?;
    let (response, body) = http3.get("/api/health").await?;
    assert_eq!(body, "healthy");
    assert_eq!(alt_svc_of(&response)?, new.expected_alt_svc());
    let tls = client.connect_tls(new.address, &[ALPN_HTTP_2]).await?;
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN_HTTP_2));

    drop((http3, tls));
    new.stop().await
}
