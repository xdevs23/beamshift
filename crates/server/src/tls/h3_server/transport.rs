// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll, ready};

use bytes::{Buf, Bytes, BytesMut};
use futures_util::{Stream, StreamExt, stream};
use h3::error::Code;
use h3::quic::{
    BidiStream, Connection, ConnectionErrorIncoming, OpenStreams, RecvStream, SendStream,
    StreamErrorIncoming, StreamId, WriteBuf,
};
use quinn::{ConnectionError, ReadError, StoppedError, VarInt, WriteError};
use tokio::io::ReadBuf;

const READ_BUFFER_BYTES: usize = 16 * 1024;

pub(super) type ResponseStop =
    Pin<Box<dyn Future<Output = Result<Option<VarInt>, StoppedError>> + Send + Sync>>;

type AcceptedStream = Result<(quinn::SendStream, quinn::RecvStream), ConnectionError>;

pub(super) struct ClientConnection {
    quic: quinn::Connection,
    http: h3_quinn::Connection,
    accepted: Pin<Box<dyn Stream<Item = AcceptedStream> + Send + Sync>>,
    last_accepted_stop: Option<ResponseStop>,
}

impl ClientConnection {
    pub(super) fn new(quic: quinn::Connection) -> Self {
        Self {
            http: h3_quinn::Connection::new(quic.clone()),
            accepted: Box::pin(stream::unfold(quic.clone(), |quic| async {
                Some((quic.accept_bi().await, quic))
            })),
            quic,
            last_accepted_stop: None,
        }
    }

    pub(super) fn take_last_accepted_stop(&mut self) -> Option<ResponseStop> {
        self.last_accepted_stop.take()
    }
}

impl Connection<Bytes> for ClientConnection {
    type RecvStream = h3_quinn::RecvStream;
    type OpenStreams = Self;

    fn poll_accept_recv(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::RecvStream, ConnectionErrorIncoming>> {
        Connection::<Bytes>::poll_accept_recv(&mut self.http, cx)
    }

    fn poll_accept_bidi(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, ConnectionErrorIncoming>> {
        let Some(accepted) = ready!(self.accepted.poll_next_unpin(cx)) else {
            return Poll::Ready(Err(ConnectionErrorIncoming::InternalError(String::from(
                "QUIC stream acceptor ended",
            ))));
        };
        let (sender, receiver) = accepted.map_err(convert_connection_error)?;
        let stream_id = StreamId::try_from(u64::from(sender.id())).map_err(|err| {
            ConnectionErrorIncoming::InternalError(format!("invalid request stream ID: {err}"))
        })?;
        self.last_accepted_stop = Some(Box::pin(sender.stopped()));
        Poll::Ready(Ok(ClientStream {
            response: ResponseSender {
                stream: sender,
                stream_id,
                pending_write: None,
            },
            request: RequestReceiver {
                stream: receiver,
                stream_id,
                buffer: BytesMut::new(),
            },
        }))
    }

    fn opener(&self) -> Self::OpenStreams {
        Self::new(self.quic.clone())
    }
}

impl OpenStreams<Bytes> for ClientConnection {
    type BidiStream = ClientStream;
    type SendStream = h3_quinn::SendStream<Bytes>;

    fn poll_open_bidi(
        &mut self,
        _cx: &mut Context<'_>,
    ) -> Poll<Result<Self::BidiStream, StreamErrorIncoming>> {
        Poll::Ready(Err(StreamErrorIncoming::Unknown(Box::new(
            ServerCannotOpenRequests,
        ))))
    }

    fn poll_open_send(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Self::SendStream, StreamErrorIncoming>> {
        self.http.poll_open_send(cx)
    }

    fn close(&mut self, code: Code, reason: &[u8]) {
        OpenStreams::<Bytes>::close(&mut self.http, code, reason);
    }
}

#[derive(Debug)]
struct ServerCannotOpenRequests;

impl fmt::Display for ServerCannotOpenRequests {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("HTTP/3 servers cannot open request streams")
    }
}

impl std::error::Error for ServerCannotOpenRequests {}

pub(super) struct ClientStream {
    response: ResponseSender,
    request: RequestReceiver,
}

impl BidiStream<Bytes> for ClientStream {
    type SendStream = ResponseSender;
    type RecvStream = RequestReceiver;

    fn split(self) -> (Self::SendStream, Self::RecvStream) {
        (self.response, self.request)
    }
}

impl SendStream<Bytes> for ClientStream {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.response.poll_ready(cx)
    }

    fn send_data<T: Into<WriteBuf<Bytes>>>(&mut self, data: T) -> Result<(), StreamErrorIncoming> {
        self.response.send_data(data)
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        self.response.poll_finish(cx)
    }

    fn reset(&mut self, reset_code: u64) {
        self.response.reset(reset_code);
    }

    fn send_id(&self) -> StreamId {
        self.response.send_id()
    }
}

impl RecvStream for ClientStream {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        self.request.poll_data(cx)
    }

    fn stop_sending(&mut self, error_code: u64) {
        self.request.stop_sending(error_code);
    }

    fn recv_id(&self) -> StreamId {
        self.request.recv_id()
    }
}

pub(super) struct ResponseSender {
    stream: quinn::SendStream,
    stream_id: StreamId,
    pending_write: Option<WriteBuf<Bytes>>,
}

impl SendStream<Bytes> for ResponseSender {
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        if let Some(data) = &mut self.pending_write {
            while data.has_remaining() {
                let written = ready!(Pin::new(&mut self.stream).poll_write(cx, data.chunk()))
                    .map_err(convert_write_error)?;
                data.advance(written);
            }
        }
        self.pending_write = None;
        Poll::Ready(Ok(()))
    }

    fn send_data<T: Into<WriteBuf<Bytes>>>(&mut self, data: T) -> Result<(), StreamErrorIncoming> {
        if self.pending_write.is_some() {
            return Err(StreamErrorIncoming::ConnectionErrorIncoming {
                connection_error: ConnectionErrorIncoming::InternalError(String::from(
                    "response data was queued before the previous write completed",
                )),
            });
        }
        self.pending_write = Some(data.into());
        Ok(())
    }

    fn poll_finish(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), StreamErrorIncoming>> {
        ready!(self.poll_ready(cx))?;
        Poll::Ready(
            self.stream
                .finish()
                .map_err(|err| StreamErrorIncoming::Unknown(Box::new(err))),
        )
    }

    fn reset(&mut self, reset_code: u64) {
        let code = VarInt::from_u64(reset_code).unwrap_or(VarInt::MAX);
        if let Err(err) = self.stream.reset(code) {
            tracing::trace!(stream_id = %self.stream_id, %err, "response stream was already closed");
        }
    }

    fn send_id(&self) -> StreamId {
        self.stream_id
    }
}

pub(super) struct RequestReceiver {
    stream: quinn::RecvStream,
    stream_id: StreamId,
    buffer: BytesMut,
}

impl RecvStream for RequestReceiver {
    type Buf = Bytes;

    fn poll_data(
        &mut self,
        cx: &mut Context<'_>,
    ) -> Poll<Result<Option<Self::Buf>, StreamErrorIncoming>> {
        if self.buffer.is_empty() {
            self.buffer.resize(READ_BUFFER_BYTES, 0);
        }
        let mut unread = ReadBuf::new(&mut self.buffer);
        ready!(self.stream.poll_read_buf(cx, &mut unread)).map_err(convert_read_error)?;
        let received = unread.filled().len();
        if received == 0 {
            return Poll::Ready(Ok(None));
        }
        Poll::Ready(Ok(Some(self.buffer.split_to(received).freeze())))
    }

    fn stop_sending(&mut self, error_code: u64) {
        let code = VarInt::from_u64(error_code).unwrap_or(VarInt::MAX);
        if let Err(err) = self.stream.stop(code) {
            tracing::trace!(stream_id = %self.stream_id, %err, "request stream was already closed");
        }
    }

    fn recv_id(&self) -> StreamId {
        self.stream_id
    }
}

fn convert_connection_error(error: ConnectionError) -> ConnectionErrorIncoming {
    match error {
        ConnectionError::ApplicationClosed(close) => ConnectionErrorIncoming::ApplicationClose {
            error_code: close.error_code.into(),
        },
        ConnectionError::ConnectionClosed(close) => ConnectionErrorIncoming::ConnectionClosed {
            error_code: close.error_code.into(),
        },
        ConnectionError::TimedOut => ConnectionErrorIncoming::Timeout,
        other => ConnectionErrorIncoming::Undefined(Arc::new(other)),
    }
}

fn convert_read_error(error: ReadError) -> StreamErrorIncoming {
    match error {
        ReadError::Reset(code) => StreamErrorIncoming::StreamTerminated {
            error_code: code.into_inner(),
        },
        ReadError::ConnectionLost(lost) => StreamErrorIncoming::ConnectionErrorIncoming {
            connection_error: convert_connection_error(lost),
        },
        other => StreamErrorIncoming::Unknown(Box::new(other)),
    }
}

fn convert_write_error(error: WriteError) -> StreamErrorIncoming {
    match error {
        WriteError::Stopped(code) => StreamErrorIncoming::StreamTerminated {
            error_code: code.into_inner(),
        },
        WriteError::ConnectionLost(lost) => StreamErrorIncoming::ConnectionErrorIncoming {
            connection_error: convert_connection_error(lost),
        },
        other => StreamErrorIncoming::Unknown(Box::new(other)),
    }
}
