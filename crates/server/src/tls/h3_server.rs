// SPDX-License-Identifier: AGPL-3.0-only

mod certificates;
mod connection;
mod request;
mod runtime;
mod transport;

use std::error::Error;
use std::fmt;
use std::io;
use std::mem;
use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::Arc;
use std::time::Duration;

use axum::Router;
use axum::http::header::InvalidHeaderValue;
use quinn::crypto::rustls::{NoInitialCipherSuite, QuicServerConfig};
use quinn::{
    Endpoint, EndpointConfig, IdleTimeout, Incoming, TransportConfig, VarInt, VarIntBoundsExceeded,
};
use rustls::crypto::ring;
use tokio::sync::{Semaphore, watch};
use tokio::task::{JoinError, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, info, warn};

use crate::control::{
    HANDOFF_DRAIN_GRACE, ListenerHandoffDecision, PausedSocket, SocketPauseMode,
    SocketPauseRequest, UdpSocketHandoffReceiver, await_handoff_decision,
};

use super::alt_svc::Http3Availability;
use super::tailscale::TailscaleTlsResolver;
use certificates::CachedCertificateResolver;
use connection::serve_connection;
use runtime::EndpointRuntime;

const HTTP_3_ALPN_ID: &[u8] = b"h3";
const HTTP_3_NO_ERROR: VarInt = VarInt::from_u32(0x100);
const QUIC_KEEP_ALIVE_INTERVAL: Duration = Duration::from_secs(15);
const QUIC_IDLE_TIMEOUT: Duration = Duration::from_secs(60);
const CONNECTION_RECEIVE_WINDOW: VarInt = VarInt::from_u32(16 * 1024 * 1024);
const STREAM_RECEIVE_WINDOW: VarInt = VarInt::from_u32(2 * 1024 * 1024);
const MAX_UNVALIDATED_HANDSHAKES: usize = 8;

pub struct Http3Listener {
    pub socket: StdUdpSocket,
    pub handoff_rx: UdpSocketHandoffReceiver,
}

pub(super) struct Http3Server {
    endpoint: ActiveEndpoint,
    address: SocketAddr,
    serving: Http3Availability,
    availability: watch::Sender<Http3Availability>,
    config: quinn::ServerConfig,
    handoff_rx: UdpSocketHandoffReceiver,
}

enum Interruption {
    ShutdownRequested,
    EndpointFailed,
    PauseRequested(SocketPauseRequest<StdUdpSocket>),
}

impl Http3Server {
    pub(super) fn start(
        listener: Http3Listener,
        fallback_config: &rustls::ServerConfig,
        tailscale: TailscaleTlsResolver,
        availability: watch::Sender<Http3Availability>,
    ) -> Result<Self, Http3SetupError> {
        let config = build_quic_config(CachedCertificateResolver::new(fallback_config, tailscale))?;
        let address = listener
            .socket
            .local_addr()
            .map_err(Http3SetupError::OpenSocket)?;
        let serving =
            Http3Availability::serving_on(address.port()).map_err(Http3SetupError::EncodeAltSvc)?;
        let endpoint = ActiveEndpoint::start(listener.socket, config.clone())
            .map_err(Http3SetupError::OpenSocket)?;
        info!(%address, "HTTP/3 listening");
        drop(availability.send_replace(serving.clone()));
        Ok(Self {
            endpoint,
            address,
            serving,
            availability,
            config,
            handoff_rx: listener.handoff_rx,
        })
    }

    pub(super) async fn serve(self, router: Router, shutdown: &CancellationToken) {
        let Self {
            mut endpoint,
            address,
            serving,
            availability,
            config,
            mut handoff_rx,
        } = self;
        loop {
            let interruption = endpoint
                .accept_connections(&router, shutdown, &mut handoff_rx)
                .await;
            let request = match interruption {
                Interruption::ShutdownRequested => {
                    drop(availability.send_replace(Http3Availability::Suspended));
                    drop(endpoint.close().await);
                    return;
                }
                Interruption::EndpointFailed => {
                    drop(availability.send_replace(Http3Availability::Unavailable));
                    drop(endpoint.close().await);
                    return;
                }
                Interruption::PauseRequested(request) => request,
            };
            drop(availability.send_replace(Http3Availability::Suspended));
            let socket = endpoint.close().await;
            let reopened = match request.mode {
                SocketPauseMode::CloneForTransfer => {
                    lend_for_transfer(socket, request, shutdown).await
                }
                SocketPauseMode::ReleaseForRebind => {
                    drop(socket);
                    release_for_rebind(request, shutdown, address).await
                }
            };
            let restarted = match reopened {
                Ok(Some(socket)) => ActiveEndpoint::start(socket, config.clone()),
                Ok(None) => return,
                Err(err) => Err(err),
            };
            match restarted {
                Ok(restarted) => endpoint = restarted,
                Err(err) => {
                    error!(%address, %err, "failed to reopen HTTP/3 after aborted handoff");
                    drop(availability.send_replace(Http3Availability::Unavailable));
                    return;
                }
            }
            drop(availability.send_replace(serving.clone()));
        }
    }
}

async fn lend_for_transfer(
    socket: StdUdpSocket,
    request: SocketPauseRequest<StdUdpSocket>,
    shutdown: &CancellationToken,
) -> io::Result<Option<StdUdpSocket>> {
    let cloned = socket.try_clone().map(PausedSocket::Cloned);
    if request.reply.send(cloned).is_err() {
        warn!("HTTP/3 handoff requester dropped before receiving cloned socket");
        return Ok(Some(socket));
    }
    let decision = await_handoff_decision(request.decision_rx, shutdown).await;
    Ok((decision == Some(ListenerHandoffDecision::Resume)).then_some(socket))
}

async fn release_for_rebind(
    request: SocketPauseRequest<StdUdpSocket>,
    shutdown: &CancellationToken,
    address: SocketAddr,
) -> io::Result<Option<StdUdpSocket>> {
    if request.reply.send(Ok(PausedSocket::Released)).is_err() {
        warn!("HTTP/3 handoff requester dropped after socket release");
    } else if await_handoff_decision(request.decision_rx, shutdown).await
        != Some(ListenerHandoffDecision::Resume)
    {
        return Ok(None);
    }
    StdUdpSocket::bind(address).map(Some)
}

struct ActiveEndpoint {
    endpoint: Endpoint,
    socket: StdUdpSocket,
    runtime: Arc<EndpointRuntime>,
    connections: JoinSet<()>,
    unvalidated_handshakes: Arc<Semaphore>,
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
            unvalidated_handshakes: Arc::new(Semaphore::new(MAX_UNVALIDATED_HANDSHAKES)),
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
                () = shutdown.cancelled() => return Interruption::ShutdownRequested,
                request = handoff_rx.recv(), if handoff_open => match request {
                    Some(request) => return Interruption::PauseRequested(request),
                    None => handoff_open = false,
                },
                Some(finished) = self.connections.join_next() => report_connection_end(finished),
                incoming = self.endpoint.accept() => {
                    let Some(incoming) = incoming else {
                        error!("QUIC endpoint stopped unexpectedly; HTTP/3 is unavailable");
                        return Interruption::EndpointFailed;
                    };
                    self.admit(incoming, router);
                }
            }
        }
    }

    fn admit(&mut self, incoming: Incoming, router: &Router) {
        let handshake_permit = if incoming.remote_address_validated() {
            None
        } else if let Ok(permit) = Arc::clone(&self.unvalidated_handshakes).try_acquire_owned() {
            Some(permit)
        } else {
            let peer = incoming.remote_address();
            match incoming.retry() {
                Ok(()) => debug!(%peer, "asked QUIC client to prove its address"),
                Err(err) => {
                    debug!(%peer, %err, "refusing QUIC client that cannot prove its address");
                    err.into_incoming().refuse();
                }
            }
            return;
        };
        drop(self.connections.spawn(serve_connection(
            incoming,
            handshake_permit,
            router.clone(),
            self.drain.clone(),
        )));
    }

    async fn close(mut self) -> StdUdpSocket {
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
        self.socket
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
            .max_idle_timeout(Some(idle_timeout))
            .receive_window(CONNECTION_RECEIVE_WINDOW)
            .stream_receive_window(STREAM_RECEIVE_WINDOW),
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
