// SPDX-License-Identifier: AGPL-3.0-only

mod certificates;
mod connection;
mod runtime;

use std::error::Error;
use std::fmt;
use std::io;
use std::mem;
use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::HeaderValue;
use axum::http::header::InvalidHeaderValue;
use quinn::crypto::rustls::{NoInitialCipherSuite, QuicServerConfig};
use quinn::{Endpoint, EndpointConfig, IdleTimeout, TransportConfig, VarInt, VarIntBoundsExceeded};
use rustls::crypto::ring;
use tokio::task::{JoinError, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::control::{
    HANDOFF_DRAIN_GRACE, ListenerHandoffDecision, PausedSocket, SocketPauseMode,
    SocketPauseRequest, UdpSocketHandoffReceiver, await_handoff_decision,
};

use super::tailscale::TailscaleTlsResolver;
use certificates::CachedCertificateResolver;
use connection::serve_connection;
use runtime::EndpointRuntime;

const HTTP_3_ALPN_ID: &[u8] = b"h3";
const HTTP_3_NO_ERROR: VarInt = VarInt::from_u32(0x100);
const QUIC_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const ALT_SVC_MAX_AGE: Duration = Duration::from_hours(24);

pub struct Http3Listener {
    pub socket: StdUdpSocket,
    pub handoff_rx: UdpSocketHandoffReceiver,
}

pub(super) struct Http3Server {
    endpoint: ActiveEndpoint,
    address: SocketAddr,
    alt_svc: HeaderValue,
    config: quinn::ServerConfig,
    handoff_rx: UdpSocketHandoffReceiver,
}

enum Interruption {
    Stopped,
    PauseRequested(SocketPauseRequest<StdUdpSocket>),
}

impl Http3Server {
    pub(super) fn start(
        listener: Http3Listener,
        fallback_config: &rustls::ServerConfig,
        tailscale: TailscaleTlsResolver,
    ) -> Result<Self, Http3SetupError> {
        let config = build_quic_config(CachedCertificateResolver::new(fallback_config, tailscale))?;
        let address = listener
            .socket
            .local_addr()
            .map_err(Http3SetupError::OpenSocket)?;
        let alt_svc = HeaderValue::try_from(format!(
            "h3=\":{}\"; ma={}",
            address.port(),
            ALT_SVC_MAX_AGE.as_secs()
        ))
        .map_err(Http3SetupError::EncodeAltSvc)?;
        let endpoint = ActiveEndpoint::start(listener.socket, config.clone())
            .map_err(Http3SetupError::OpenSocket)?;
        info!(%address, "HTTP/3 listening");
        Ok(Self {
            endpoint,
            address,
            alt_svc,
            config,
            handoff_rx: listener.handoff_rx,
        })
    }

    pub(super) const fn alt_svc(&self) -> &HeaderValue {
        &self.alt_svc
    }

    pub(super) async fn serve(self, router: Router, shutdown: &CancellationToken) {
        let Self {
            mut endpoint,
            address,
            config,
            mut handoff_rx,
            ..
        } = self;
        loop {
            match endpoint
                .accept_connections(&router, shutdown, &mut handoff_rx)
                .await
            {
                Interruption::Stopped => {
                    endpoint.close().await;
                    return;
                }
                Interruption::PauseRequested(request) => {
                    let resumed = match request.mode {
                        SocketPauseMode::CloneForTransfer => {
                            pause_for_transfer(endpoint, request, shutdown).await
                        }
                        SocketPauseMode::ReleaseForRebind => {
                            release_for_rebind(endpoint, request, shutdown, address, &config).await
                        }
                    };
                    let Some(resumed) = resumed else {
                        return;
                    };
                    endpoint = resumed;
                }
            }
        }
    }
}

async fn pause_for_transfer(
    endpoint: ActiveEndpoint,
    request: SocketPauseRequest<StdUdpSocket>,
    shutdown: &CancellationToken,
) -> Option<ActiveEndpoint> {
    let cloned = endpoint.socket.try_clone().map(PausedSocket::Cloned);
    if request.reply.send(cloned).is_err() {
        warn!("HTTP/3 handoff requester dropped before receiving cloned socket");
        return Some(endpoint);
    }
    match await_handoff_decision(request.decision_rx, shutdown).await {
        Some(ListenerHandoffDecision::Resume) => Some(endpoint),
        Some(ListenerHandoffDecision::Commit) | None => {
            endpoint.close().await;
            None
        }
    }
}

async fn release_for_rebind(
    endpoint: ActiveEndpoint,
    request: SocketPauseRequest<StdUdpSocket>,
    shutdown: &CancellationToken,
    address: SocketAddr,
    config: &quinn::ServerConfig,
) -> Option<ActiveEndpoint> {
    endpoint.close().await;
    if request.reply.send(Ok(PausedSocket::Released)).is_err() {
        warn!("HTTP/3 handoff requester dropped after socket release");
    } else if await_handoff_decision(request.decision_rx, shutdown).await
        != Some(ListenerHandoffDecision::Resume)
    {
        return None;
    }
    StdUdpSocket::bind(address)
        .and_then(|socket| ActiveEndpoint::start(socket, config.clone()))
        .inspect_err(|err| {
            error!(%address, %err, "failed to rebind HTTP/3 socket after aborted handoff");
        })
        .ok()
}

struct ActiveEndpoint {
    endpoint: Endpoint,
    socket: StdUdpSocket,
    runtime: Arc<EndpointRuntime>,
    connections: JoinSet<()>,
    drain: CancellationToken,
}

impl ActiveEndpoint {
    fn start(socket: StdUdpSocket, config: quinn::ServerConfig) -> io::Result<Self> {
        let runtime = Arc::new(EndpointRuntime::default());
        let endpoint = Endpoint::new(
            EndpointConfig::default(),
            Some(config),
            socket.try_clone()?,
            Arc::<EndpointRuntime>::clone(&runtime),
        )?;
        Ok(Self {
            endpoint,
            socket,
            runtime,
            connections: JoinSet::new(),
            drain: CancellationToken::new(),
        })
    }

    async fn accept_connections(
        &mut self,
        router: &Router,
        shutdown: &CancellationToken,
        handoff_rx: &mut UdpSocketHandoffReceiver,
    ) -> Interruption {
        let mut handoff_open = true;
        loop {
            tokio::select! {
                () = shutdown.cancelled() => return Interruption::Stopped,
                request = handoff_rx.recv(), if handoff_open => match request {
                    Some(request) => return Interruption::PauseRequested(request),
                    None => handoff_open = false,
                },
                Some(finished) = self.connections.join_next() => report_connection_end(finished),
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else {
                        error!("QUIC endpoint stopped unexpectedly; HTTP/3 is unavailable");
                        return Interruption::Stopped;
                    };
                    drop(self.connections.spawn(serve_connection(
                        incoming,
                        router.clone(),
                        self.drain.clone(),
                    )));
                }
            }
        }
    }

    async fn close(mut self) {
        self.endpoint.set_server_config(None);
        self.drain.cancel();
        if timeout(HANDOFF_DRAIN_GRACE, self.join_connections())
            .await
            .is_err()
        {
            debug!(
                remaining = self.connections.len(),
                "HTTP/3 drain grace window expired"
            );
        }
        self.endpoint
            .close(HTTP_3_NO_ERROR, b"server shutting down");
        self.join_connections().await;
        if timeout(HANDOFF_DRAIN_GRACE, self.endpoint.wait_idle())
            .await
            .is_err()
        {
            debug!("QUIC connections did not finish closing in time");
        }
        self.runtime.stop().await;
    }

    async fn join_connections(&mut self) {
        while let Some(finished) = self.connections.join_next().await {
            report_connection_end(finished);
        }
    }
}

fn build_quic_config(
    certificates: CachedCertificateResolver,
) -> Result<quinn::ServerConfig, Http3SetupError> {
    let mut tls = rustls::ServerConfig::builder_with_provider(Arc::new(ring::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(Http3SetupError::ConfigureTls)?
        .with_no_client_auth()
        .with_cert_resolver(Arc::new(certificates));
    tls.alpn_protocols = vec![HTTP_3_ALPN_ID.to_vec()];
    let crypto = QuicServerConfig::try_from(tls).map_err(Http3SetupError::SelectInitialCipher)?;
    let idle_timeout =
        IdleTimeout::try_from(QUIC_IDLE_TIMEOUT).map_err(Http3SetupError::EncodeIdleTimeout)?;
    let transport = mem::take(
        TransportConfig::default()
            .keep_alive_interval(Some(QUIC_KEEP_ALIVE_INTERVAL))
            .max_idle_timeout(Some(idle_timeout)),
    );
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config.transport = Arc::new(transport);
    Ok(config)
}

fn report_connection_end(finished: Result<(), JoinError>) {
    if let Err(err) = finished {
        error!(%err, "HTTP/3 connection task ended abnormally");
    }
}

#[derive(Debug)]
pub(super) enum Http3SetupError {
    ConfigureTls(rustls::Error),
    SelectInitialCipher(NoInitialCipherSuite),
    EncodeIdleTimeout(VarIntBoundsExceeded),
    EncodeAltSvc(InvalidHeaderValue),
    OpenSocket(io::Error),
}

impl fmt::Display for Http3SetupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::ConfigureTls(_) => "failed to configure TLS for QUIC",
            Self::SelectInitialCipher(_) => "TLS provider has no QUIC initial cipher suite",
            Self::EncodeIdleTimeout(_) => "failed to encode the QUIC idle timeout",
            Self::EncodeAltSvc(_) => "failed to encode the Alt-Svc header",
            Self::OpenSocket(_) => "failed to open the QUIC endpoint socket",
        })
    }
}

impl Error for Http3SetupError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ConfigureTls(source) => Some(source),
            Self::SelectInitialCipher(source) => Some(source),
            Self::EncodeIdleTimeout(source) => Some(source),
            Self::EncodeAltSvc(source) => Some(source),
            Self::OpenSocket(source) => Some(source),
        }
    }
}
