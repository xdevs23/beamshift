// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod alt_svc;
mod handoff;
mod http3_requests;
#[path = "../support/mod.rs"]
mod support;
mod test_routes;

use std::env;
use std::error::Error;
use std::fs;
use std::net::{Ipv4Addr, SocketAddr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::path::PathBuf;
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::http::header::{ALT_SVC, CONNECTION, DATE, SEC_WEBSOCKET_VERSION};
use axum::http::{Method, Request, Response, StatusCode, Version};
use beamshift_core::change::{ChangeBus, ChangeSignal};
use beamshift_server::control::{TcpListenerHandoff, UdpSocketHandoff};
use beamshift_server::tls::{
    Http3Listener, TailscaleSocketConfig, TailscaleTlsResolver, TailscaleTlsState,
    prepare_server_config, serve_with_handoff,
};
use bytes::{Buf, Bytes};
use futures_util::{SinkExt, StreamExt, stream};
use http_body_util::{BodyExt, Empty};
use hyper::client::conn::{http1, http2};
use hyper::ext::Protocol;
use hyper_util::rt::{TokioExecutor, TokioIo};
use tokio::net::TcpListener;
use tokio::sync::oneshot;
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
        udp: Option<StdUdpSocket>,
        router: Router,
    ) -> Result<Self, Box<dyn Error>> {
        tcp.set_nonblocking(true)?;
        let address = tcp.local_addr()?;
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
            router,
            shutdown.clone(),
            tcp_handoff_rx,
            udp.map(|socket| Http3Listener {
                socket,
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

fn create_data_dir() -> Result<TempDataDir, Box<dyn Error>> {
    let path = env::temp_dir().join(format!("bs-https-{}", Uuid::new_v4().simple()));
    fs::create_dir_all(&path)?;
    Ok(TempDataDir { path })
}

fn start_server() -> Result<(TempDataDir, HttpsServer, TrustingClient), Box<dyn Error>> {
    let data_dir = create_data_dir()?;
    let (tcp, udp) = bind_same_port_sockets()?;
    let server = HttpsServer::start(&data_dir, tcp, Some(udp), test_routes::router())?;
    let client = TrustingClient::for_data_dir(&data_dir.path)?;
    Ok((data_dir, server, client))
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
async fn stalled_http2_upload_leaves_websockets_on_the_connection_working()
-> Result<(), Box<dyn Error>> {
    const STREAM_WINDOW: usize = 1024 * 1024;
    const CHUNK: Bytes = Bytes::from_static(&[7; 16 * 1024]);

    let (_data_dir, server, client) = start_server()?;
    let tls = client.connect_tls(server.address, &[ALPN_HTTP_2]).await?;
    let (mut sender, connection) =
        http2::handshake::<_, _, Body>(TokioExecutor::new(), TokioIo::new(tls)).await?;
    let connection = tokio::spawn(connection);
    let settled = sender
        .send_request(
            Request::get(format!("https://{SERVER_NAME}/api/health")).body(Body::empty())?,
        )
        .await?;
    assert_eq!(settled.status(), StatusCode::OK);

    let (window_filled_tx, window_filled) = oneshot::channel();
    let mut window_filled_tx = Some(window_filled_tx);
    let mut uploaded = 0;
    let endless_upload = Body::from_stream(stream::repeat_with(move || {
        uploaded += CHUNK.len();
        if uploaded > STREAM_WINDOW
            && let Some(filled) = window_filled_tx.take()
        {
            assert!(filled.send(()).is_ok());
        }
        Ok::<_, std::io::Error>(CHUNK)
    }));
    let stalled = tokio::spawn(sender.send_request(
        Request::post(format!("https://{SERVER_NAME}/never-reads-body")).body(endless_upload)?,
    ));
    window_filled.await?;

    let response = sender
        .send_request(
            Request::builder()
                .method(Method::CONNECT)
                .uri(format!("https://{SERVER_NAME}/echo-socket"))
                .header(SEC_WEBSOCKET_VERSION, "13")
                .extension(Protocol::from_static("websocket"))
                .body(Body::empty())?,
        )
        .await?;
    assert_eq!(response.status(), StatusCode::OK);
    let upgraded = hyper::upgrade::on(response).await?;
    let mut socket =
        WebSocketStream::from_raw_socket(TokioIo::new(upgraded), Role::Client, None).await;
    socket.send(Message::text("still responsive")).await?;
    let echoed = socket.next().await.ok_or("socket closed before echo")??;
    assert_eq!(echoed, Message::text("still responsive"));

    stalled.abort();
    drop((socket, sender));
    connection.abort();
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
