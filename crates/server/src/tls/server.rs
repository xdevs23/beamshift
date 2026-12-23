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
use rustls::server::Acceptor;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinError;
use tokio::time::{sleep, timeout};
use tokio_rustls::LazyConfigAcceptor;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::control::{HANDOFF_DRAIN_GRACE, TcpListenerHandoffReceiver};

use super::tailscale::{ResolveOutcome, TailscaleTlsResolver, normalize_tailscale_domain};

// Product choice: cap reading ClientHello and completing the TLS handshake after config
// selection so an idle client cannot hold a connection open; first-time Tailscale certificate
// provisioning runs under its own timeout during config selection.
const TLS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
// Product choice: when `accept` fails for a reason no open connection of this server can clear
// (such as another process exhausting file descriptors), retry after this pause instead of
// spinning on the error.
const ACCEPT_RETRY_DELAY: Duration = Duration::from_millis(100);

pub async fn serve(
    listener: TcpListener,
    fallback_config: Arc<ServerConfig>,
    tailscale: TailscaleTlsResolver,
    router: Router,
    shutdown: CancellationToken,
) {
    serve_with_handoff(listener, fallback_config, tailscale, router, shutdown, None).await;
}

pub async fn serve_with_handoff(
    listener: TcpListener,
    fallback_config: Arc<ServerConfig>,
    tailscale: TailscaleTlsResolver,
    router: Router,
    shutdown: CancellationToken,
    mut handoff_rx: Option<TcpListenerHandoffReceiver>,
) {
    let mut connections = FuturesUnordered::new();
    let mut handed_off = false;
    loop {
        tokio::select! {
            () = shutdown.cancelled() => {
                drop(listener);
                break;
            }
            Some(reply_tx) = async {
                match handoff_rx.as_mut() {
                    Some(rx) => rx.recv().await,
                    None => std::future::pending().await,
                }
            } => {
                let extracted = listener.into_std();
                if reply_tx.send(extracted).is_err() {
                    warn!("HTTPS listener handoff requester dropped before receiving listener");
                }
                handed_off = true;
                break;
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
                        Some(reply_tx) = async {
                            match handoff_rx.as_mut() {
                                Some(rx) => rx.recv().await,
                                None => std::future::pending().await,
                            }
                        } => {
                            let extracted = listener.into_std();
                            if reply_tx.send(extracted).is_err() {
                                warn!("HTTPS listener handoff requester dropped before receiving listener");
                            }
                            handed_off = true;
                            break;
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
    tailscale.shutdown().await;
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
