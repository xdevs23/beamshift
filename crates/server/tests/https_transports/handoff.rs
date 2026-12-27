// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::net::UdpSocket as StdUdpSocket;
use std::time::{Duration, Instant};

use axum::http::StatusCode;
use bytes::{Buf, Bytes};
use quinn::{ConnectionError, ReadError, VarInt};

use crate::support::{ALPN_HTTP_2, SERVER_NAME};
use crate::{HttpsServer, alt_svc_of, echo_chunk, open_echo, start_server, test_routes};

const H3_REQUEST_REJECTED: VarInt = VarInt::from_u32(0x10b);

#[tokio::test]
async fn open_requests_finish_before_the_socket_is_lent_and_abort_reopens_http3()
-> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let mut existing = client.connect_http3(server.address).await?;
    let mut stream = open_echo(&mut existing).await?;
    stream.send_data(Bytes::from_static(b"before")).await?;
    assert_eq!(stream.recv_response().await?.status(), StatusCode::OK);
    let mut received = stream.recv_data().await?.ok_or("missing echo")?;
    assert_eq!(received.copy_to_bytes(received.remaining()), "before");

    let finish_open_request = async {
        echo_chunk(&mut stream, b"while the old server drains").await?;
        stream.finish().await?;
        assert!(stream.recv_data().await?.is_none());
        let reason = existing.closed_by_server().await?;
        assert!(
            matches!(
                reason,
                ConnectionError::ApplicationClosed(_) | ConnectionError::LocallyClosed
            ),
            "unexpected close reason: {reason}"
        );
        Ok::<_, Box<dyn Error>>(())
    };
    let (paused, finished) =
        tokio::join!(server.udp_handoff.pause_and_clone(), finish_open_request);
    finished?;
    let (cloned, lease) = paused?;
    assert_eq!(cloned.local_addr()?, server.address);
    drop(cloned);

    let connects_while_paused = client.connect_http3(server.address);
    let resume = async {
        tokio::task::yield_now().await;
        lease.resume();
    };
    let (fresh, ()) = tokio::join!(connects_while_paused, resume);
    let mut fresh = fresh?;
    assert_eq!(fresh.get("/api/health").await?.1, "healthy");

    drop(fresh);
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
        matches!(reason, ConnectionError::ApplicationClosed(_)),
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
async fn draining_an_idle_http3_client_is_immediate() -> Result<(), Box<dyn Error>> {
    const LONGEST_IDLE_DRAIN: Duration = Duration::from_millis(500);

    let (_data_dir, server, client) = start_server()?;
    let ignores_goaway = client.connect_quic(server.address).await?;
    drop(ignores_goaway.accept_uni().await?);
    let started = Instant::now();
    let lease = server.udp_handoff.release_for_rebind().await?;
    let released_in = started.elapsed();
    assert!(released_in < LONGEST_IDLE_DRAIN, "took {released_in:?}");
    lease.resume();

    let ignores_goaway = client.connect_quic(server.address).await?;
    drop(ignores_goaway.accept_uni().await?);
    let started = Instant::now();
    let (cloned, lease) = server.udp_handoff.pause_and_clone().await?;
    let lent_in = started.elapsed();
    assert!(lent_in < LONGEST_IDLE_DRAIN, "took {lent_in:?}");

    drop(cloned);
    lease.commit();
    server.stop().await
}

#[tokio::test]
async fn request_arriving_while_draining_is_rejected_for_retry() -> Result<(), Box<dyn Error>> {
    let (_data_dir, server, client) = start_server()?;
    let mut http3 = client.connect_http3(server.address).await?;
    let mut open_request = open_echo(&mut http3).await?;
    open_request
        .send_data(Bytes::from_static(b"held open"))
        .await?;
    assert_eq!(open_request.recv_response().await?.status(), StatusCode::OK);

    let send_until_rejected = async {
        let code = loop {
            let (mut sender, mut receiver) = http3.connection.open_bi().await?;
            sender.write_all(&encoded_get_request()).await?;
            sender.finish()?;
            match receiver.read_to_end(4096).await {
                Ok(response) => assert!(!response.is_empty(), "response ended without headers"),
                Err(quinn::ReadToEndError::Read(ReadError::Reset(code))) => break code,
                Err(err) => return Err(err.into()),
            }
        };
        open_request.finish().await?;
        Ok::<_, Box<dyn Error>>(code)
    };
    let (paused, code) = tokio::join!(server.udp_handoff.pause_and_clone(), send_until_rejected);
    assert_eq!(code?, H3_REQUEST_REJECTED);

    let (cloned, lease) = paused?;
    drop((cloned, open_request, http3));
    lease.commit();
    server.stop().await
}

fn encoded_get_request() -> Vec<u8> {
    const HEADERS_FRAME: u8 = 0x01;
    const EMPTY_DYNAMIC_TABLE: [u8; 2] = [0, 0];
    const METHOD_GET: u8 = 0xd1;
    const SCHEME_HTTPS: u8 = 0xd7;
    const PATH_ROOT: u8 = 0xc1;
    const AUTHORITY_LITERAL: u8 = 0x50;

    let mut fields = EMPTY_DYNAMIC_TABLE.to_vec();
    fields.extend([METHOD_GET, SCHEME_HTTPS, PATH_ROOT, AUTHORITY_LITERAL]);
    fields.extend(u8::try_from(SERVER_NAME.len()));
    fields.extend(SERVER_NAME.as_bytes());
    let mut frame = vec![HEADERS_FRAME];
    frame.extend(u8::try_from(fields.len()));
    frame.extend(fields);
    frame
}

#[tokio::test(flavor = "multi_thread")]
async fn replacement_serves_every_http3_client_while_the_old_server_still_runs()
-> Result<(), Box<dyn Error>> {
    let (data_dir, old, client) = start_server()?;
    let mut before = client.connect_http3(old.address).await?;
    assert_eq!(before.get("/api/health").await?.1, "healthy");

    let (udp, udp_lease) = old.udp_handoff.pause_and_clone().await?;
    let connects_before_replacement_starts = client.connect_http3(old.address);
    let start_replacement = async {
        tokio::task::yield_now().await;
        let (tcp, tcp_lease) = old.tcp_handoff.pause_and_clone().await?;
        let new = HttpsServer::start(
            &data_dir,
            tcp,
            Some(udp),
            test_routes::named_router("replacement"),
        )?;
        Ok::<_, Box<dyn Error>>((new, tcp_lease))
    };
    let (early, started) = tokio::join!(connects_before_replacement_starts, start_replacement);
    let (new, tcp_lease) = started?;
    assert_eq!(early?.get("/name").await?.1, "replacement");
    for _ in 0..100 {
        let mut http3 = client.connect_http3(new.address).await?;
        let (response, name) = http3.get("/name").await?;
        assert_eq!(name, "replacement");
        assert_eq!(alt_svc_of(&response)?, new.expected_alt_svc());
    }

    tcp_lease.commit();
    udp_lease.commit();
    old.stop().await?;
    let mut http3 = client.connect_http3(new.address).await?;
    assert_eq!(http3.get("/name").await?.1, "replacement");
    let tls = client.connect_tls(new.address, &[ALPN_HTTP_2]).await?;
    assert_eq!(tls.get_ref().1.alpn_protocol(), Some(ALPN_HTTP_2));

    drop((http3, tls, before));
    new.stop().await
}
