// SPDX-License-Identifier: AGPL-3.0-only

use std::io;
use std::net::{SocketAddr, TcpListener as StdTcpListener};
use std::pin::pin;
use std::time::Duration;

use axum::Router;
use beamshift_server::control::{
    HANDOFF_DRAIN_GRACE, TcpListenerHandoffReceiver, TcpPauseOutcome, handle_tcp_pause_request,
};
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use hyper::server::conn::http1;
use hyper_util::rt::{TokioIo, TokioTimer};
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinError;
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::error::ServerError;

const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

pub async fn bind_tcp_listener(
    address: SocketAddr,
) -> Result<(TcpListener, SocketAddr), ServerError> {
    let bind_error = |source| ServerError::Bind { address, source };
    let listener = TcpListener::bind(address).await.map_err(bind_error)?;
    let local_addr = listener.local_addr().map_err(bind_error)?;
    Ok((listener, local_addr))
}

pub fn adopt_tcp_listener(
    std_listener: StdTcpListener,
    fallback_addr: SocketAddr,
) -> Result<(TcpListener, SocketAddr), ServerError> {
    let bind_error = |source| ServerError::Bind {
        address: fallback_addr,
        source,
    };
    std_listener.set_nonblocking(true).map_err(bind_error)?;
    let local_addr = std_listener.local_addr().map_err(bind_error)?;
    let listener = TcpListener::from_std(std_listener).map_err(bind_error)?;
    Ok((listener, local_addr))
}

pub async fn serve_http_with_handoff(
    mut listener: TcpListener,
    router: Router,
    shutdown: CancellationToken,
    mut handoff_rx: TcpListenerHandoffReceiver,
    label: &'static str,
) {
    let mut connections = FuturesUnordered::new();
    let mut handed_off = false;
    let mut handoff_open = true;
    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                drop(listener);
                break;
            }
            pause_request = handoff_rx.recv(), if handoff_open => {
                let Some(pause_request) = pause_request else {
                    handoff_open = false;
                    continue;
                };
                match handle_tcp_pause_request(listener, pause_request, &shutdown, label).await {
                    TcpPauseOutcome::Resumed(restored) => listener = restored,
                    TcpPauseOutcome::Committed => {
                        handed_off = true;
                        break;
                    }
                    TcpPauseOutcome::Stopped => break,
                }
            }
            Some(finished) = connections.next() => report_connection_end(finished, label),
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => {
                    connections.push(tokio::spawn(serve_http_connection(
                        stream,
                        peer,
                        router.clone(),
                        shutdown.clone(),
                        label,
                    )));
                }
                Err(err) if is_connection_error(&err) => {
                    debug!(server = label, %err, "TCP connection closed before it was accepted");
                }
                Err(err) => {
                    warn!(server = label, %err, "failed to accept TCP connection, retrying");
                    tokio::select! {
                        () = shutdown.cancelled() => {
                            drop(listener);
                            break;
                        }
                        pause_request = handoff_rx.recv(), if handoff_open => {
                            let Some(pause_request) = pause_request else {
                                handoff_open = false;
                                continue;
                            };
                            match handle_tcp_pause_request(listener, pause_request, &shutdown, label).await {
                                TcpPauseOutcome::Resumed(restored) => listener = restored,
                                TcpPauseOutcome::Committed => {
                                    handed_off = true;
                                    break;
                                }
                                TcpPauseOutcome::Stopped => break,
                            }
                        }
                        Some(finished) = connections.next() => report_connection_end(finished, label),
                        () = sleep(ACCEPT_RETRY_DELAY) => {}
                    }
                }
            },
        }
    }

    if handed_off {
        shutdown.cancelled().await;
        if timeout(HANDOFF_DRAIN_GRACE, async {
            while let Some(finished) = connections.next().await {
                report_connection_end(finished, label);
            }
        })
        .await
        .is_err()
        {
            warn!(
                server = label,
                remaining = connections.len(),
                "HTTP handoff drain grace window expired"
            );
        }
    } else {
        while let Some(finished) = connections.next().await {
            report_connection_end(finished, label);
        }
    }
}

async fn serve_http_connection(
    stream: TcpStream,
    peer: SocketAddr,
    router: Router,
    shutdown: CancellationToken,
    label: &'static str,
) {
    let mut connection = pin!(
        http1::Builder::new()
            .timer(TokioTimer::new())
            .serve_connection(TokioIo::new(stream), TowerToHyperService::new(router))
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
        debug!(server = label, %peer, %err, "HTTP connection ended with an error");
    }
}

fn report_connection_end(finished: Result<(), JoinError>, label: &'static str) {
    if let Err(err) = finished {
        error!(server = label, %err, "HTTP connection task ended abnormally");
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
