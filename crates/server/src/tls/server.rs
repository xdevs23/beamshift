// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::io;
use std::net::SocketAddr;
use std::pin::pin;
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use futures_util::StreamExt;
use futures_util::stream::FuturesUnordered;
use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
use hyper_util::server::conn::auto;
use hyper_util::service::TowerToHyperService;
use rustls::ServerConfig;
use rustls::server::Acceptor;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinError;
use tokio::time::{sleep, timeout};
use tokio_rustls::LazyConfigAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::control::{
    HANDOFF_DRAIN_GRACE, TcpListenerHandoffReceiver, TcpPauseOutcome, handle_tcp_pause_request,
};

use super::alt_svc::{Http3Availability, advertise_http3};
use super::h3_server::{Http3Listener, Http3Server};
use super::protocol_deadline::ProtocolDeadline;
use super::tailscale::{ResolveOutcome, TailscaleTlsResolver, normalize_tailscale_domain};

pub(super) const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);
const HTTP2_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
const HTTP2_KEEP_ALIVE_TIMEOUT: Duration = Duration::from_secs(10);
const HTTP2_CONNECTION_RECEIVE_WINDOW: u32 = 16 * 1024 * 1024;
const HTTP2_STREAM_RECEIVE_WINDOW: u32 = 1024 * 1024;
const FIRST_REQUEST_BYTES_TIMEOUT: Duration = Duration::from_secs(15);

pub async fn serve_with_handoff(
    listener: TcpListener,
    fallback_config: Arc<ServerConfig>,
    tailscale: TailscaleTlsResolver,
    router: Router,
    shutdown: CancellationToken,
    handoff_rx: TcpListenerHandoffReceiver,
    http3: Option<Http3Listener>,
) {
    tailscale.warm_certificates();
    let (availability, availability_rx) = watch::channel(Http3Availability::Unavailable);
    let router = advertise_http3(router, availability_rx);
    let http3 = http3.and_then(|listener| {
        Http3Server::start(listener, &fallback_config, tailscale.clone(), availability)
            .inspect_err(|err| {
                warn!(
                    error = err as &dyn Error,
                    "failed to start HTTP/3; serving HTTPS over TCP only"
                );
            })
            .ok()
    });
    let http3_router = router.clone();
    let serve_http3 = async {
        if let Some(http3) = http3 {
            http3.serve(http3_router, &shutdown).await;
        }
    };
    tokio::join!(
        serve_http3,
        serve_tcp(
            listener,
            fallback_config,
            tailscale.clone(),
            router,
            shutdown.clone(),
            handoff_rx,
        )
    );
    tailscale.shutdown().await;
}

async fn serve_tcp(
    mut listener: TcpListener,
    fallback_config: Arc<ServerConfig>,
    tailscale: TailscaleTlsResolver,
    router: Router,
    shutdown: CancellationToken,
    mut handoff_rx: TcpListenerHandoffReceiver,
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
                match handle_tcp_pause_request(listener, pause_request, &shutdown, "https").await {
                    TcpPauseOutcome::Resumed(restored) => listener = restored,
                    TcpPauseOutcome::Committed => {
                        handed_off = true;
                        break;
                    }
                    TcpPauseOutcome::Stopped => break,
                }
            }
            Some(finished) = connections.next() => report_connection_task_end(finished),
            accepted = listener.accept() => match accepted {
                Ok((stream, peer)) => connections.push(tokio::spawn(serve_connection(
                    Arc::clone(&fallback_config),
                    tailscale.clone(),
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
                        () = shutdown.cancelled() => {
                            drop(listener);
                            break;
                        }
                        pause_request = handoff_rx.recv(), if handoff_open => {
                            let Some(pause_request) = pause_request else {
                                handoff_open = false;
                                continue;
                            };
                            match handle_tcp_pause_request(listener, pause_request, &shutdown, "https").await {
                                TcpPauseOutcome::Resumed(restored) => listener = restored,
                                TcpPauseOutcome::Committed => {
                                    handed_off = true;
                                    break;
                                }
                                TcpPauseOutcome::Stopped => break,
                            }
                        }
                        Some(finished) = connections.next() => report_connection_task_end(finished),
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
                report_connection_task_end(finished);
            }
        })
        .await
        .is_err()
        {
            warn!(
                remaining = connections.len(),
                "HTTPS handoff drain grace window expired"
            );
        }
    } else {
        while let Some(finished) = connections.next().await {
            report_connection_task_end(finished);
        }
    }
}

async fn serve_connection(
    fallback_config: Arc<ServerConfig>,
    tailscale: TailscaleTlsResolver,
    stream: TcpStream,
    peer: SocketAddr,
    router: Router,
    shutdown: CancellationToken,
) {
    let lazy = LazyConfigAcceptor::new(Acceptor::default(), stream);
    let client_hello = tokio::select! {
        () = shutdown.cancelled() => return,
        accepted = timeout(TLS_HANDSHAKE_TIMEOUT, lazy) => accepted,
    };
    let start_handshake = match client_hello {
        Ok(Ok(start_handshake)) => start_handshake,
        Ok(Err(err)) => {
            debug!(%peer, %err, "TLS ClientHello failed");
            return;
        }
        Err(elapsed) => {
            debug!(%peer, %elapsed, "TLS ClientHello timed out");
            return;
        }
    };

    let Some(selected_config) = select_server_config(
        start_handshake.client_hello().server_name(),
        &fallback_config,
        &tailscale,
        peer,
        &shutdown,
    )
    .await
    else {
        return;
    };

    let handshake = tokio::select! {
        () = shutdown.cancelled() => return,
        completed = timeout(TLS_HANDSHAKE_TIMEOUT, start_handshake.into_stream(selected_config)) => completed,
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
        auto::Builder::new(TokioExecutor::new())
            .http2()
            .timer(TokioTimer::new())
            .keep_alive_interval(Some(HTTP2_KEEP_ALIVE_INTERVAL))
            .keep_alive_timeout(HTTP2_KEEP_ALIVE_TIMEOUT)
            .initial_connection_window_size(HTTP2_CONNECTION_RECEIVE_WINDOW)
            .initial_stream_window_size(HTTP2_STREAM_RECEIVE_WINDOW)
            .enable_connect_protocol()
            .http1()
            .timer(TokioTimer::new())
            .serve_connection_with_upgrades(
                TokioIo::new(ProtocolDeadline::new(
                    tls_stream,
                    FIRST_REQUEST_BYTES_TIMEOUT
                )),
                TowerToHyperService::new(router)
            )
            .into_owned()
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

async fn select_server_config(
    sni: Option<&str>,
    fallback_config: &Arc<ServerConfig>,
    tailscale: &TailscaleTlsResolver,
    peer: SocketAddr,
    shutdown: &CancellationToken,
) -> Option<Arc<ServerConfig>> {
    let Some(domain) = sni.and_then(normalize_tailscale_domain) else {
        return Some(Arc::clone(fallback_config));
    };

    let resolved = tokio::select! {
        () = shutdown.cancelled() => return None,
        outcome = tailscale.resolve_for_domain(&domain) => outcome,
    };
    match resolved {
        ResolveOutcome::Cert(config) => Some(config),
        ResolveOutcome::FallbackSilent => {
            debug!(
                %peer,
                %domain,
                "falling back to self-signed TLS certificate for Tailscale SNI"
            );
            Some(Arc::clone(fallback_config))
        }
        ResolveOutcome::FallbackWithIssue {
            issue,
            issue_changed,
        } => {
            if issue_changed {
                warn!(
                    %peer,
                    %domain,
                    kind = ?issue.kind(),
                    "falling back to self-signed TLS certificate for Tailscale domain"
                );
            } else {
                debug!(
                    %peer,
                    %domain,
                    kind = ?issue.kind(),
                    "falling back to self-signed TLS certificate for Tailscale domain"
                );
            }
            Some(Arc::clone(fallback_config))
        }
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
