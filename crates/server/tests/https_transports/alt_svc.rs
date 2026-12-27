// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::{SocketAddr, UdpSocket as StdUdpSocket};

use axum::http::Request;
use bytes::Bytes;
use http_body_util::Empty;
use hyper::client::conn::http2;
use hyper_util::rt::{TokioExecutor, TokioIo};

use crate::support::{ALPN_HTTP_2, SERVER_NAME, TrustingClient};
use crate::{
    HttpsServer, alt_svc_of, bind_same_port_sockets, create_data_dir, start_server, test_routes,
};

async fn alt_svc_over_http2(
    client: &TrustingClient,
    address: SocketAddr,
) -> Result<Option<String>, Box<dyn Error>> {
    let tls = client.connect_tls(address, &[ALPN_HTTP_2]).await?;
    let (mut sender, connection) =
        http2::handshake::<_, _, Empty<Bytes>>(TokioExecutor::new(), TokioIo::new(tls)).await?;
    let connection = tokio::spawn(connection);
    let response = sender
        .send_request(Request::get(format!("https://{SERVER_NAME}/api/health")).body(Empty::new())?)
        .await?;
    let alt_svc = alt_svc_of(&response).ok().map(str::to_owned);
    drop((response, sender));
    connection.await??;
    Ok(alt_svc)
}

#[tokio::test]
async fn server_without_http3_clears_remembered_alternatives() -> Result<(), Box<dyn Error>> {
    let data_dir = create_data_dir()?;
    let (tcp, udp) = bind_same_port_sockets()?;
    drop(udp);
    let server = HttpsServer::start(&data_dir, tcp, None, test_routes::router())?;
    let client = TrustingClient::for_data_dir(&data_dir.path)?;
    assert_eq!(
        alt_svc_over_http2(&client, server.address)
            .await?
            .as_deref(),
        Some("clear")
    );
    server.stop().await
}

#[tokio::test]
async fn alt_svc_follows_http3_through_a_failed_rebind() -> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    assert_eq!(
        alt_svc_over_http2(&client, server.address).await?,
        Some(server.expected_alt_svc())
    );

    let lease = server.udp_handoff.release_for_rebind().await?;
    assert_eq!(alt_svc_over_http2(&client, server.address).await?, None);

    let occupied = StdUdpSocket::bind(server.address)?;
    lease.resume();
    assert!(server.udp_handoff.release_for_rebind().await.is_err());
    assert_eq!(
        alt_svc_over_http2(&client, server.address)
            .await?
            .as_deref(),
        Some("clear")
    );
    drop(occupied);
    server.stop().await
}
