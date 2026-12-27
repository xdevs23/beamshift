// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::SocketAddr;

use axum::Router;
use axum::http::header::CONTENT_LENGTH;
use axum::http::{Request, StatusCode};
use bytes::{Buf, Bytes};
use h3::error::{Code, StreamError};
use tokio::net::UdpSocket;
use tokio::task::JoinSet;

use crate::support::{Http3Stream, SERVER_NAME, TrustingClient};
use crate::test_routes::{HandlerEvent, StoredUploads, unfinished_router};
use crate::{HttpsServer, TempDataDir, bind_same_port_sockets, create_data_dir, start_server};

const MAX_UNVALIDATED_HANDSHAKES: usize = 8;

fn start_server_with(
    router: Router,
) -> Result<(TempDataDir, HttpsServer, TrustingClient), Box<dyn Error>> {
    let data_dir = create_data_dir()?;
    let (tcp, udp) = bind_same_port_sockets()?;
    let server = HttpsServer::start(&data_dir, tcp, Some(udp), router)?;
    let client = TrustingClient::for_data_dir(&data_dir.path)?;
    Ok((data_dir, server, client))
}

fn stream_reset_code(err: &StreamError) -> Option<Code> {
    match err {
        StreamError::RemoteTerminate { code, .. } => Some(*code),
        _ => None,
    }
}

async fn send_get(
    http3: &mut crate::support::Http3Client,
    path: &str,
) -> Result<Http3Stream, Box<dyn Error>> {
    let request = Request::get(format!("https://{SERVER_NAME}{path}")).body(())?;
    let mut stream = http3.send(request).await?;
    stream.finish().await?;
    Ok(stream)
}

#[tokio::test]
async fn body_that_disagrees_with_its_content_length_is_not_stored() -> Result<(), Box<dyn Error>> {
    let uploads = StoredUploads::default();
    let (_data_dir, server, client) = start_server_with(uploads.router())?;
    let mut http3 = client.connect_http3(server.address).await?;

    for (declared, sent, expected) in [
        ("10", "short", StatusCode::BAD_REQUEST),
        ("3", "too long", StatusCode::BAD_REQUEST),
        ("5", "exact", StatusCode::CREATED),
    ] {
        let request = Request::post(format!("https://{SERVER_NAME}/store"))
            .header(CONTENT_LENGTH, declared)
            .body(())?;
        let mut stream = http3.send(request).await?;
        stream
            .send_data(Bytes::from_static(sent.as_bytes()))
            .await?;
        if let Err(err) = stream.finish().await {
            assert_eq!(declared, "3", "upload was interrupted: {err}");
        }
        assert_eq!(stream.recv_response().await?.status(), expected, "{sent}");
    }
    assert_eq!(uploads.bodies(), vec![Bytes::from_static(b"exact")]);

    drop(http3);
    server.stop().await
}

#[tokio::test]
async fn malformed_and_conflicting_content_lengths_reset_the_request() -> Result<(), Box<dyn Error>>
{
    let uploads = StoredUploads::default();
    let (_data_dir, server, client) = start_server_with(uploads.router())?;
    let mut http3 = client.connect_http3(server.address).await?;

    for declared in [&["+5"][..], &["five"], &["5", "6"]] {
        let mut request = Request::post(format!("https://{SERVER_NAME}/store")).body(())?;
        for length in declared {
            assert_eq!(
                request
                    .headers_mut()
                    .append(CONTENT_LENGTH, length.parse()?),
                length != &declared[0]
            );
        }
        let mut stream = http3.send(request).await?;
        let err = stream
            .recv_response()
            .await
            .err()
            .ok_or("request with an invalid Content-Length was answered")?;
        assert_eq!(
            stream_reset_code(&err),
            Some(Code::H3_MESSAGE_ERROR),
            "{err}"
        );
    }
    assert!(uploads.bodies().is_empty());
    assert_eq!(http3.get("/api/health").await?.1, "healthy");

    drop(http3);
    server.stop().await
}

#[tokio::test]
async fn cancelled_request_drops_its_handler_and_response_body() -> Result<(), Box<dyn Error>> {
    let (router, mut events) = unfinished_router();
    let (_data_dir, server, client) = start_server_with(router)?;
    let mut http3 = client.connect_http3(server.address).await?;

    let mut unanswered = send_get(&mut http3, "/never-responds").await?;
    assert_eq!(events.recv().await, Some(HandlerEvent::Started));
    unanswered.stop_sending(Code::H3_REQUEST_CANCELLED);
    assert_eq!(events.recv().await, Some(HandlerEvent::Dropped));

    let mut unfinished = send_get(&mut http3, "/never-finishes-body").await?;
    assert_eq!(unfinished.recv_response().await?.status(), StatusCode::OK);
    assert_eq!(events.recv().await, Some(HandlerEvent::Started));
    let mut first = unfinished.recv_data().await?.ok_or("missing first chunk")?;
    assert_eq!(first.copy_to_bytes(first.remaining()), "first");
    unfinished.stop_sending(Code::H3_REQUEST_CANCELLED);
    assert_eq!(events.recv().await, Some(HandlerEvent::Dropped));
    assert_eq!(http3.get("/api/health").await?.1, "healthy");

    drop((unanswered, unfinished, http3));
    server.stop().await
}

#[tokio::test]
async fn panics_reset_the_response_instead_of_ending_it() -> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let mut http3 = client.connect_http3(server.address).await?;

    let mut unanswered = send_get(&mut http3, "/panic-in-handler").await?;
    let err = unanswered
        .recv_response()
        .await
        .err()
        .ok_or("panicking handler sent a response")?;
    assert_eq!(
        stream_reset_code(&err),
        Some(Code::H3_INTERNAL_ERROR),
        "{err}"
    );

    let mut truncated = send_get(&mut http3, "/panic-in-body").await?;
    let err = match truncated.recv_response().await {
        Ok(response) => {
            assert_eq!(response.status(), StatusCode::OK);
            loop {
                match truncated.recv_data().await {
                    Ok(Some(_)) => {}
                    Ok(None) => return Err("panicking body looked complete".into()),
                    Err(err) => break err,
                }
            }
        }
        Err(err) => err,
    };
    assert_eq!(
        stream_reset_code(&err),
        Some(Code::H3_INTERNAL_ERROR),
        "{err}"
    );
    assert_eq!(http3.get("/api/health").await?.1, "healthy");

    drop((unanswered, truncated, http3));
    server.stop().await
}

#[tokio::test]
async fn decoded_header_limit_is_advertised_to_clients() -> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let mut http3 = client.connect_http3(server.address).await?;
    assert_eq!(http3.get("/api/health").await?.1, "healthy");
    let request = Request::get(format!("https://{SERVER_NAME}/api/health"))
        .header("x-large", "x".repeat(64 * 1024))
        .body(())?;
    let err = http3
        .send(request)
        .await
        .err()
        .ok_or("oversized headers were sent")?;
    assert!(matches!(
        err.downcast_ref::<StreamError>(),
        Some(StreamError::HeaderTooBig {
            max_size: 65_536,
            ..
        })
    ));
    drop(http3);
    server.stop().await
}

async fn first_answer_to_unfinished_handshake(
    client: TrustingClient,
    server: SocketAddr,
    held_handshakes: &mut JoinSet<()>,
) -> Result<u8, Box<dyn Error>> {
    let relay = UdpSocket::bind("127.0.0.1:0").await?;
    let relay_address = relay.local_addr()?;
    drop(held_handshakes.spawn(async move {
        if let Err(err) = client.connect_http3(relay_address).await {
            eprintln!("relayed handshake ended: {err}");
        }
    }));
    let mut datagram = vec![0; 2048];
    let (length, _) = relay.recv_from(&mut datagram).await?;
    let upstream = UdpSocket::bind("127.0.0.1:0").await?;
    upstream.connect(server).await?;
    assert_eq!(upstream.send(&datagram[..length]).await?, length);
    assert!(upstream.recv(&mut datagram).await? > 0);
    Ok(datagram[0])
}

const fn is_retry_packet(first_byte: u8) -> bool {
    const LONG_HEADER_AND_TYPE_BITS: u8 = 0b1011_0000;
    first_byte & LONG_HEADER_AND_TYPE_BITS == LONG_HEADER_AND_TYPE_BITS
}

#[tokio::test]
async fn clients_must_prove_their_address_while_many_handshakes_are_unfinished()
-> Result<(), Box<dyn Error>> {
    let (data_dir, server, client) = start_server()?;
    let mut held_handshakes = JoinSet::new();
    for attempt in 0..=MAX_UNVALIDATED_HANDSHAKES {
        let first_byte = first_answer_to_unfinished_handshake(
            TrustingClient::for_data_dir(&data_dir.path)?,
            server.address,
            &mut held_handshakes,
        )
        .await?;
        assert_eq!(
            is_retry_packet(first_byte),
            attempt == MAX_UNVALIDATED_HANDSHAKES,
            "attempt {attempt} was answered with {first_byte:#x}"
        );
    }
    let mut http3 = client.connect_http3(server.address).await?;
    assert_eq!(http3.get("/api/health").await?.1, "healthy");

    drop(http3);
    held_handshakes.shutdown().await;
    server.stop().await
}
