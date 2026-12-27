// SPDX-License-Identifier: AGPL-3.0-only

use std::future::Future;
use std::io::{self, IoSlice};
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Sleep, sleep};

// HTTP/2 client connection preface: https://www.rfc-editor.org/rfc/rfc9113#section-3.4
// (checked 2026-12-27).
const HTTP2_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";

pub(super) struct ProtocolDeadline<S> {
    stream: S,
    detection: Option<ProtocolDetection>,
}

struct ProtocolDetection {
    unmatched_preface: &'static [u8],
    deadline: Pin<Box<Sleep>>,
}

impl<S> ProtocolDeadline<S> {
    pub(super) fn new(stream: S, limit: Duration) -> Self {
        Self {
            stream,
            detection: Some(ProtocolDetection {
                unmatched_preface: HTTP2_PREFACE,
                deadline: Box::pin(sleep(limit)),
            }),
        }
    }
}

impl ProtocolDetection {
    fn advance(self, received: &[u8]) -> Option<Self> {
        self.unmatched_preface
            .strip_prefix(received)
            .filter(|remaining| !remaining.is_empty() && !received.is_empty())
            .map(|unmatched_preface| Self {
                unmatched_preface,
                deadline: self.deadline,
            })
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for ProtocolDeadline<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let already_filled = buf.filled().len();
        match Pin::new(&mut self.stream).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                self.detection = self
                    .detection
                    .take()
                    .and_then(|detection| detection.advance(&buf.filled()[already_filled..]));
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(err)) => Poll::Ready(Err(err)),
            Poll::Pending => match &mut self.detection {
                Some(detection) => detection.deadline.as_mut().poll(cx).map(|()| {
                    Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "client sent no HTTP request after the TLS handshake",
                    ))
                }),
                None => Poll::Pending,
            },
        }
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for ProtocolDeadline<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }
}

#[cfg(test)]
mod tests {
    use std::io;
    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt, duplex};
    use tokio::time::sleep;

    use super::{HTTP2_PREFACE, ProtocolDeadline};

    async fn read_late_byte_after(sent: &[u8]) -> io::Result<usize> {
        let (mut client, server) = duplex(1024);
        let mut server = ProtocolDeadline::new(server, Duration::ZERO);
        client.write_all(sent).await?;
        let mut received = vec![0; sent.len()];
        assert_eq!(server.read_exact(&mut received).await?, sent.len());
        let late_client = async {
            sleep(Duration::from_millis(20)).await;
            client.write_all(b"x").await
        };
        let mut late = [0];
        let (sent_late, read_late) = tokio::join!(late_client, server.read_exact(&mut late));
        sent_late?;
        read_late
    }

    #[tokio::test]
    async fn silent_or_undecided_clients_time_out() {
        for undecided in [&b""[..], b"PRI", &HTTP2_PREFACE[..HTTP2_PREFACE.len() - 1]] {
            assert_eq!(
                read_late_byte_after(undecided)
                    .await
                    .map_err(|err| err.kind()),
                Err(io::ErrorKind::TimedOut)
            );
        }
    }

    #[tokio::test]
    async fn clients_with_a_known_protocol_are_not_limited() -> io::Result<()> {
        for decided in [&b"G"[..], b"PRX", HTTP2_PREFACE] {
            assert_eq!(read_late_byte_after(decided).await?, 1);
        }
        Ok(())
    }
}
