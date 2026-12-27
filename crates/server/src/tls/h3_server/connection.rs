// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use axum::Router;
use bytes::Bytes;
use h3::error::{Code, ConnectionError as HttpConnectionError};
use quinn::{ConnectionError, Incoming};
use tokio::sync::OwnedSemaphorePermit;
use tokio::task::{JoinError, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use super::request::{reset_request, serve_request};
use super::transport::ClientConnection;
use crate::tls::server::TLS_HANDSHAKE_TIMEOUT;

const MAX_DECODED_HEADER_BYTES: u64 = 64 * 1024;

type HttpConnection = h3::server::Connection<ClientConnection, Bytes>;

pub(super) async fn serve_connection(
    incoming: Incoming,
    handshake_permit: Option<OwnedSemaphorePermit>,
    router: Router,
    drain: CancellationToken,
) {
    let peer = incoming.remote_address();
    let established = tokio::select! {
        () = drain.cancelled() => return,
        established = timeout(TLS_HANDSHAKE_TIMEOUT, establish_connection(incoming)) => established,
    };
    drop(handshake_permit);
    let (connection, mut http) = match established {
        Ok(Ok(established)) => established,
        Ok(Err(err)) => {
            debug!(%peer, error = &err as &dyn Error, "HTTP/3 connection setup failed");
            return;
        }
        Err(elapsed) => {
            debug!(%peer, %elapsed, "HTTP/3 connection setup timed out");
            return;
        }
    };
    let mut requests = JoinSet::new();
    let mut draining = false;
    let mut client_finished = false;
    while !(draining && requests.is_empty()) {
        tokio::select! {
            Some(finished) = requests.join_next() => report_request_end(finished),
            () = drain.cancelled(), if !draining => {
                draining = true;
                if let Err(err) = http.shutdown(1).await {
                    debug!(%peer, %err, "failed to announce HTTP/3 shutdown");
                    break;
                }
            }
            reason = connection.closed(), if client_finished => {
                debug!(%peer, %reason, "HTTP/3 client finished the connection");
                break;
            }
            accepted = http.accept(), if !client_finished => match accepted {
                Ok(Some(mut request)) => match http.inner.conn.take_last_accepted_stop() {
                    Some(response_stop) if !draining => {
                        drop(requests.spawn(serve_request(
                            request,
                            response_stop,
                            router.clone(),
                        )));
                    }
                    Some(_) | None => reset_request(&mut request, Code::H3_REQUEST_REJECTED),
                },
                Ok(None) => client_finished = true,
                Err(err) => {
                    debug!(%peer, %err, "HTTP/3 connection ended");
                    break;
                }
            },
        }
    }
    requests.shutdown().await;
}

async fn establish_connection(
    incoming: Incoming,
) -> Result<(quinn::Connection, HttpConnection), EstablishError> {
    let connection = incoming.await.map_err(EstablishError::Handshake)?;
    let http = h3::server::builder()
        .max_field_section_size(MAX_DECODED_HEADER_BYTES)
        .build(ClientConnection::new(connection.clone()))
        .await
        .map_err(EstablishError::OpenHttpStreams)?;
    Ok((connection, http))
}

#[derive(Debug)]
enum EstablishError {
    Handshake(ConnectionError),
    OpenHttpStreams(HttpConnectionError),
}

impl fmt::Display for EstablishError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Handshake(_) => "QUIC handshake failed",
            Self::OpenHttpStreams(_) => "failed to open the HTTP/3 control streams",
        })
    }
}

impl Error for EstablishError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Handshake(source) => Some(source),
            Self::OpenHttpStreams(source) => Some(source),
        }
    }
}

fn report_request_end(finished: Result<(), JoinError>) {
    if let Err(err) = finished {
        error!(%err, "HTTP/3 request task ended abnormally");
    }
}
