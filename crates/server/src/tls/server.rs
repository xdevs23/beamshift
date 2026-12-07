// SPDX-License-Identifier: AGPL-3.0-only

use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinError;
use tokio::time::{sleep, timeout};
use tokio_rustls::TlsAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

// Product choice: a client that has not finished the handshake by then is dropped so it cannot
// hold a connection slot open.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
// Product choice: when `accept` fails for a reason no open connection of this server can clear
// (such as another process exhausting file descriptors), retry after this pause instead of
// spinning on the error.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

/// Serves `router` over HTTPS on `listener` until `shutdown` is cancelled, then waits for open
/// connections to finish.
///
/// Each connection runs its handshake and HTTP/1.1 exchange in its own task, so a slow client
/// never holds up `accept`.
pub async fn serve(
    listener: TcpListener,
    config: Arc<ServerConfig>,
    router: Router,
    shutdown: CancellationToken,
) {
    let acceptor = TlsAcceptor::from(config);
    let mut connections = FuturesUnordered::new();
    loop {
        tokio::select! {
            () = shutdown.cancelled() => break,
            Some(finished) = connections.next() => report_connection_task_end(finished),
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => connections.push(tokio::spawn(serve_connection(
                    acceptor.clone(),
                    stream,
                    peer,
                    router.clone(),
                    shutdown.clone(),
                ))),
                Err(err) if is_connection_error(&err) => {
                    debug!(%err, "TCP connection closed before it was accepted");
                }
                Err(err) => {
                    warn!(%err, "failed to accept TCP connection, retrying");
                    tokio::select! {
                        () = shutdown.cancelled() => break,
                        Some(finished) = connections.next() => report_connection_task_end(finished),
                        () = sleep(ACCEPT_RETRY_DELAY) => {}
                    }
                }
            },
        }
    }
    drop(listener);
    while let Some(finished) = connections.next().await {
        report_connection_task_end(finished);
    }
}

async fn serve_connection(
    acceptor: TlsAcceptor,
    stream: TcpStream,
    peer: SocketAddr,
    router: Router,
    shutdown: CancellationToken,
) {
    let handshake = tokio::select! {
        () = shutdown.cancelled() => return,
        handshake = timeout(TLS_HANDSHAKE_TIMEOUT, acceptor.accept(stream)) => handshake,
    };
    let tls_stream = match handshake {
        Ok(Ok(tls_stream)) => tls_stream,
        Ok(Err(err)) => {
            debug!(%peer, %err, "TLS handshake failed");
            return;
        }
        Err(elapsed) => {
            debug!(%peer, %elapsed, "TLS handshake timed out");
            return;
        }
    };

    let mut connection = pin!(
        http1::Builder::new()
            .timer(TokioTimer::new())
            .serve_connection(TokioIo::new(tls_stream), TowerToHyperService::new(router))
            .with_upgrades()
    );
    let served = tokio::select! {
        served = connection.as_mut() => served,
        () = shutdown.cancelled() => {
            connection.as_mut().graceful_shutdown();
            connection.await
        }
    };
    if let Err(err) = served {
        debug!(%peer, %err, "HTTPS connection ended with an error");
    }
}

fn report_connection_task_end(finished: Result<(), JoinError>) {
    if let Err(err) = finished {
        error!(%err, "HTTPS connection task ended abnormally");
    }
}

fn is_connection_error(err: &io::Error) -> bool {
    matches!(
        err.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::ConnectionAborted
            | io::ErrorKind::ConnectionReset
            | io::ErrorKind::BrokenPipe
            | io::ErrorKind::WouldBlock
    )
}
