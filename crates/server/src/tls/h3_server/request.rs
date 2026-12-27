// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::future::poll_fn;
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::{Duration, SystemTime};

use axum::Router;
use axum::body::Body;
use axum::http::header::{
    CONNECTION, CONTENT_LENGTH, DATE, HeaderMap, HeaderName, HeaderValue, TRANSFER_ENCODING,
    UPGRADE,
};
use axum::http::{HeaderMap as TrailerMap, Request};
use axum::response::Response;
use bytes::{Buf, Bytes};
use futures_util::Stream;
use h3::error::{Code, StreamError};
use h3::quic::{RecvStream, SendStream};
use h3::server::{RequestResolver, RequestStream};
use http_body_util::BodyExt;
use hyper::service::Service;
use hyper_util::service::TowerToHyperService;
use quinn::{StoppedError, VarInt};
use tokio::time::error::Elapsed;
use tokio::time::timeout;
use tracing::debug;

use super::transport::{
    ClientConnection, ClientStream, RequestReceiver, ResponseSender, ResponseStop,
};

const REQUEST_HEADERS_TIMEOUT: Duration = Duration::from_secs(10);
const HOP_BY_HOP_HEADERS: [HeaderName; 5] = [
    CONNECTION,
    HeaderName::from_static("keep-alive"),
    HeaderName::from_static("proxy-connection"),
    TRANSFER_ENCODING,
    UPGRADE,
];

pub(super) type PendingRequest = RequestResolver<ClientConnection, Bytes>;

pub(super) fn reset_request(request: &mut PendingRequest, code: Code) {
    RecvStream::stop_sending(&mut request.frame_stream.stream, code.value());
    SendStream::<Bytes>::reset(&mut request.frame_stream, code.value());
}

pub(super) async fn serve_request(
    request: PendingRequest,
    mut response_stop: ResponseStop,
    router: Router,
) {
    let outcome = tokio::select! {
        biased;
        outcome = exchange_request(request, router) => outcome,
        stopped = &mut response_stop => Err(match stopped {
            Ok(code) => RequestError::StoppedByClient(code),
            Err(err) => RequestError::ConnectionLost(err),
        }),
    };
    let delivered = match outcome {
        Ok(()) => response_stop.await.map_err(RequestError::ConnectionLost),
        Err(err) => Err(err),
    };
    match delivered {
        Ok(None) => {}
        Ok(Some(code)) => debug!(%code, "HTTP/3 client stopped reading a finished response"),
        Err(err) => debug!(
            error = &err as &dyn Error,
            "HTTP/3 request ended with an error"
        ),
    }
}

async fn exchange_request(request: PendingRequest, router: Router) -> Result<(), RequestError> {
    let (request, stream) = read_request_headers(request).await?;
    let (sender, mut receiver) = stream.split();
    let mut response_stream = ResponseStream {
        stream: sender,
        open: true,
    };
    let declared_length = match declared_content_length(request.headers()) {
        Ok(declared_length) => declared_length,
        Err(err) => {
            receiver.stop_sending(Code::H3_MESSAGE_ERROR);
            response_stream.abort(Code::H3_MESSAGE_ERROR);
            return Err(RequestError::ContentLength(err));
        }
    };
    let request = request.map(|()| {
        Body::from_stream(RequestBody {
            stream: receiver,
            undelivered: declared_length,
            ended: false,
        })
    });
    let response: Response = match TowerToHyperService::new(router).call(request).await {
        Ok(response) => response,
        Err(never) => match never {},
    };
    let (mut parts, mut body) = response.into_parts();
    prepare_response_headers(&mut parts.headers);
    response_stream
        .stream
        .send_response(Response::from_parts(parts, ()))
        .await?;
    while let Some(frame) = body.frame().await {
        match frame.map_err(RequestError::ResponseBody)?.into_data() {
            Ok(data) => response_stream.stream.send_data(data).await?,
            Err(frame) => {
                if let Ok(trailers) = frame.into_trailers() {
                    response_stream.send_trailers(trailers).await?;
                }
            }
        }
    }
    response_stream.finish().await?;
    Ok(())
}

async fn read_request_headers(
    mut request: PendingRequest,
) -> Result<(Request<()>, RequestStream<ClientStream, Bytes>), RequestError> {
    let first_frame = match timeout(
        REQUEST_HEADERS_TIMEOUT,
        poll_fn(|cx| request.frame_stream.poll_next(cx)),
    )
    .await
    {
        Ok(first_frame) => first_frame,
        Err(elapsed) => {
            reset_request(&mut request, Code::H3_REQUEST_INCOMPLETE);
            return Err(RequestError::HeadersTimedOut(elapsed));
        }
    };
    Ok(request.accept_with_frame(first_frame)?.resolve().await?)
}

struct ResponseStream {
    stream: RequestStream<ResponseSender, Bytes>,
    open: bool,
}

impl ResponseStream {
    async fn send_trailers(&mut self, trailers: TrailerMap) -> Result<(), StreamError> {
        self.stream.send_trailers(trailers).await
    }

    async fn finish(&mut self) -> Result<(), StreamError> {
        self.stream.finish().await?;
        self.open = false;
        Ok(())
    }

    fn abort(&mut self, code: Code) {
        self.stream.stop_stream(code);
        self.open = false;
    }
}

impl Drop for ResponseStream {
    fn drop(&mut self) {
        if self.open {
            self.stream.stop_stream(Code::H3_INTERNAL_ERROR);
        }
    }
}

struct RequestBody {
    stream: RequestStream<RequestReceiver, Bytes>,
    undelivered: Option<u64>,
    ended: bool,
}

impl RequestBody {
    fn count_received(&mut self, data: Bytes) -> Result<Bytes, RequestBodyError> {
        if let Some(undelivered) = &mut self.undelivered {
            let received = u64::try_from(data.len()).unwrap_or(u64::MAX);
            *undelivered = undelivered
                .checked_sub(received)
                .ok_or(RequestBodyError::LongerThanDeclared)?;
        }
        Ok(data)
    }

    fn check_complete(&self) -> Result<(), RequestBodyError> {
        match self.undelivered {
            None | Some(0) => Ok(()),
            Some(missing) => Err(RequestBodyError::ShorterThanDeclared { missing }),
        }
    }
}

impl Stream for RequestBody {
    type Item = Result<Bytes, RequestBodyError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        if self.ended {
            return Poll::Ready(None);
        }
        let received = match ready!(self.stream.poll_recv_data(cx)) {
            Ok(Some(mut data)) => Ok(Some(data.copy_to_bytes(data.remaining()))),
            Ok(None) => Ok(None),
            Err(err) => Err(RequestBodyError::Stream(err)),
        };
        let item = match received {
            Ok(Some(data)) => Some(self.count_received(data)),
            Ok(None) => self.check_complete().err().map(Err),
            Err(err) => Some(Err(err)),
        };
        if matches!(item, Some(Err(RequestBodyError::LongerThanDeclared))) {
            self.stream.stop_sending(Code::H3_MESSAGE_ERROR);
        }
        self.ended = !matches!(item, Some(Ok(_)));
        Poll::Ready(item)
    }
}

impl Drop for RequestBody {
    fn drop(&mut self) {
        if !self.ended {
            self.stream.stop_sending(Code::H3_NO_ERROR);
        }
    }
}

fn declared_content_length(headers: &HeaderMap) -> Result<Option<u64>, ContentLengthError> {
    let mut declared = None;
    for value in headers.get_all(CONTENT_LENGTH) {
        let length = value
            .to_str()
            .ok()
            .filter(|digits| digits.bytes().all(|byte| byte.is_ascii_digit()))
            .and_then(|digits| digits.parse::<u64>().ok())
            .ok_or(ContentLengthError::Malformed)?;
        if declared
            .replace(length)
            .is_some_and(|prior| prior != length)
        {
            return Err(ContentLengthError::Conflicting);
        }
    }
    Ok(declared)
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

#[derive(Debug)]
enum RequestError {
    HeadersTimedOut(Elapsed),
    ContentLength(ContentLengthError),
    Stream(StreamError),
    ResponseBody(axum::Error),
    StoppedByClient(Option<VarInt>),
    ConnectionLost(StoppedError),
}

impl fmt::Display for RequestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::HeadersTimedOut(_) => {
                formatter.write_str("HTTP/3 client did not send the request headers in time")
            }
            Self::ContentLength(_) => formatter.write_str("HTTP/3 request was malformed"),
            Self::Stream(_) => formatter.write_str("HTTP/3 request stream failed"),
            Self::ResponseBody(_) => formatter.write_str("HTTP/3 response body failed"),
            Self::StoppedByClient(Some(code)) => {
                write!(
                    formatter,
                    "HTTP/3 client cancelled the request with code {code}"
                )
            }
            Self::StoppedByClient(None) => {
                formatter.write_str("HTTP/3 response stream closed before the response finished")
            }
            Self::ConnectionLost(_) => {
                formatter.write_str("HTTP/3 connection was lost during a request")
            }
        }
    }
}

impl Error for RequestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::HeadersTimedOut(source) => Some(source),
            Self::ContentLength(source) => Some(source),
            Self::Stream(source) => Some(source),
            Self::ResponseBody(source) => Some(source),
            Self::ConnectionLost(source) => Some(source),
            Self::StoppedByClient(_) => None,
        }
    }
}

impl From<StreamError> for RequestError {
    fn from(source: StreamError) -> Self {
        Self::Stream(source)
    }
}

#[derive(Debug, PartialEq, Eq)]
enum ContentLengthError {
    Malformed,
    Conflicting,
}

impl fmt::Display for ContentLengthError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Malformed => "Content-Length is not a decimal byte count",
            Self::Conflicting => "Content-Length was sent with different values",
        })
    }
}

impl Error for ContentLengthError {}

#[derive(Debug)]
enum RequestBodyError {
    Stream(StreamError),
    LongerThanDeclared,
    ShorterThanDeclared { missing: u64 },
}

impl fmt::Display for RequestBodyError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Stream(_) => formatter.write_str("HTTP/3 request body stream failed"),
            Self::LongerThanDeclared => {
                formatter.write_str("request body is longer than its Content-Length")
            }
            Self::ShorterThanDeclared { missing } => write!(
                formatter,
                "request body ended {missing} bytes before its Content-Length"
            ),
        }
    }
}

impl Error for RequestBodyError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Stream(source) => Some(source),
            Self::LongerThanDeclared | Self::ShorterThanDeclared { .. } => None,
        }
    }
}
