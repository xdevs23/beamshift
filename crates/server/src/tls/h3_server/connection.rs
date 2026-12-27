// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::SystemTime;

use axum::Router;
use axum::body::Body;
use axum::http::header::{
    CONNECTION, DATE, HeaderMap, HeaderName, HeaderValue, TRANSFER_ENCODING, UPGRADE,
};
use axum::response::Response;
use bytes::{Buf, Bytes};
use futures_util::Stream;
use h3::error::{Code, StreamError};
use h3::server::{RequestResolver, RequestStream};
use http_body_util::BodyExt;
use hyper::service::Service;
use hyper_util::service::TowerToHyperService;
use quinn::Incoming;
use tokio::task::{JoinError, JoinSet};
use tokio::time::timeout;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error};

use crate::tls::server::TLS_HANDSHAKE_TIMEOUT;

const HOP_BY_HOP_HEADERS: [HeaderName; 5] = [
    CONNECTION,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
    TRANSFER_ENCODING,
    UPGRADE,
];

#[derive(Debug)]
enum RequestError {
    Stream(StreamError),
    ResponseBody(axum::Error),
}

impl fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Stream(_) => "HTTP/3 request stream failed",
            Self::ResponseBody(_) => "HTTP/3 response body failed",
        })
    }
}

impl Error for RequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Stream(source) => Some(source),
            Self::ResponseBody(source) => Some(source),
        }
    }
}

impl From<StreamError> for RequestError {
    fn from(source: StreamError) -> Self {
        Self::Stream(source)
    }
}

struct RequestBody {
    stream: RequestStream<h3_quinn::RecvStream, Bytes>,
    ended: bool,
}

impl Stream for RequestBody {
    type Item = Result<Bytes, StreamError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.ended {
            return Poll::Ready(None);
        }
        let received = match ready!(self.stream.poll_recv_data(cx)) {
            Ok(Some(mut data)) => Some(Ok(data.copy_to_bytes(data.remaining()))),
            Ok(None) => None,
            Err(err) => Some(Err(err)),
        };
        self.ended = !matches!(received, Some(Ok(_)));
        Poll::Ready(received)
    }
}

impl Drop for RequestBody {
    fn drop(&mut self) {
        if !self.ended {
            self.stream.stop_sending(Code::H3_NO_ERROR);
        }
    }
}

pub(super) async fn serve_connection(incoming: Incoming, router: Router, drain: CancellationToken) {
    let peer = incoming.remote_address();
    let handshake = tokio::select! {
        () = drain.cancelled() => return,
        completed = timeout(TLS_HANDSHAKE_TIMEOUT, incoming) => completed,
    };
    let connection = match handshake {
        Ok(Ok(connection)) => connection,
        Ok(Err(err)) => {
            debug!(%peer, %err, "QUIC handshake failed");
            return;
        }
        Err(elapsed) => {
            debug!(%peer, %elapsed, "QUIC handshake timed out");
            return;
        }
    };
    let transport = h3_quinn::Connection::new(connection.clone());
    let mut http = match h3::server::Connection::<_, Bytes>::new(transport).await {
        Ok(http) => http,
        Err(err) => {
            debug!(%peer, %err, "HTTP/3 connection setup failed");
            return;
        }
    };
    let mut requests = JoinSet::new();
    let mut draining = false;
    loop {
        tokio::select! {
            Some(finished) = requests.join_next() => report_request_end(finished),
            () = drain.cancelled(), if !draining => {
                draining = true;
                if let Err(err) = http.shutdown(1).await {
                    debug!(%peer, %err, "failed to announce HTTP/3 shutdown");
                    break;
                }
            }
            accepted = http.accept() => match accepted {
                Ok(Some(resolver)) if !draining => {
                    drop(requests.spawn(serve_request(resolver, router.clone())));
                }
                Ok(Some(rejected)) => drop(rejected),
                Ok(None) => {
                    let reason = connection.closed().await;
                    debug!(%peer, %reason, "HTTP/3 client finished the connection");
                    break;
                }
                Err(err) => {
                    debug!(%peer, %err, "HTTP/3 connection ended");
                    break;
                }
            },
        }
    }
    requests.shutdown().await;
}

async fn serve_request(resolver: RequestResolver<h3_quinn::Connection, Bytes>, router: Router) {
    if let Err(err) = exchange_request(resolver, router).await {
        debug!(
            error = &err as &dyn Error,
            "HTTP/3 request ended with an error"
        );
    }
}

async fn exchange_request(
    resolver: RequestResolver<h3_quinn::Connection, Bytes>,
    router: Router,
) -> Result<(), RequestError> {
    let (request, stream) = resolver.resolve_request().await?;
    let (mut sender, receiver) = stream.split();
    let request = request.map(|()| {
        Body::from_stream(RequestBody {
            stream: receiver,
            ended: false,
        })
    });
    let response: Response = match TowerToHyperService::new(router).call(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let (mut parts, mut body) = response.into_parts();
    prepare_response_headers(&mut parts.headers);
    sender
        .send_response(Response::from_parts(parts, ()))
        .await?;
    while let Some(frame) = body.frame().await {
        let frame = match frame {
            Ok(frame) => frame,
            Err(err) => {
                sender.stop_stream(Code::H3_INTERNAL_ERROR);
                return Err(RequestError::ResponseBody(err));
            }
        };
        match frame.into_data() {
            Ok(data) => sender.send_data(data).await?,
            Err(frame) => {
                if let Ok(trailers) = frame.into_trailers() {
                    sender.send_trailers(trailers).await?;
                }
            }
        }
    }
    sender.finish().await?;
    Ok(())
}

fn prepare_response_headers(headers: &mut HeaderMap) {
    for name in &HOP_BY_HOP_HEADERS {
        drop(headers.remove(name));
    }
    if !headers.contains_key(DATE)
        && let Ok(date) = HeaderValue::try_from(httpdate::fmt_http_date(SystemTime::now()))
    {
        drop(headers.insert(DATE, date));
    }
}

fn report_request_end(finished: Result<(), JoinError>) {
    if let Err(err) = finished {
        error!(%err, "HTTP/3 request task ended abnormally");
    }
}
