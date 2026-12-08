// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io::{self, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio_util::bytes::{Buf, Bytes, BytesMut};

const LENGTH_PREFIX_BYTES: usize = size_of::<u32>();
pub const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;

#[derive(Debug)]
pub enum FrameError {
    Read(io::Error),
    Write(io::Error),
    Encode(serde_json::Error),
    Decode(serde_json::Error),
    TooLarge { bytes: u64 },
    Truncated { buffered_bytes: usize },
}

impl fmt::Display for FrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(_) => formatter.write_str("failed to read a daemon frame"),
            Self::Write(_) => formatter.write_str("failed to write a daemon frame"),
            Self::Encode(_) => formatter.write_str("failed to encode a daemon frame"),
            Self::Decode(_) => formatter.write_str("failed to decode a daemon frame"),
            Self::TooLarge { bytes } => write!(
                formatter,
                "daemon frame of {bytes} bytes exceeds the limit of {MAX_FRAME_BYTES} bytes"
            ),
            Self::Truncated { buffered_bytes } => write!(
                formatter,
                "connection closed in the middle of a daemon frame after {buffered_bytes} bytes"
            ),
        }
    }
}

impl Error for FrameError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(source) | Self::Write(source) => Some(source),
            Self::Encode(source) | Self::Decode(source) => Some(source),
            Self::TooLarge { .. } | Self::Truncated { .. } => None,
        }
    }
}

pub struct FrameReader<R> {
    source: R,
    buffered: BytesMut,
}

impl<R: AsyncRead + Unpin> FrameReader<R> {
    pub fn new(source: R) -> Self {
        Self {
            source,
            buffered: BytesMut::new(),
        }
    }

    /// # Errors
    /// Returns [`FrameError`] if reading fails, the connection ends inside a frame, the frame exceeds [`MAX_FRAME_BYTES`] or the payload does not decode.
    pub async fn read<T: DeserializeOwned>(&mut self) -> Result<Option<T>, FrameError> {
        match self.read_frame().await? {
            Some(payload) => serde_json::from_slice(&payload)
                .map(Some)
                .map_err(FrameError::Decode),
            None => Ok(None),
        }
    }

    /// # Errors
    /// Returns [`FrameError`] if reading fails, the connection ends inside a frame, the frame exceeds [`MAX_FRAME_BYTES`] or the payload does not decode.
    pub async fn read_frame(&mut self) -> Result<Option<Bytes>, FrameError> {
        loop {
            if let Some(payload) = self.take_buffered_frame()? {
                return Ok(Some(payload));
            }
            let received = self
                .source
                .read_buf(&mut self.buffered)
                .await
                .map_err(FrameError::Read)?;
            if received == 0 {
                return if self.buffered.is_empty() {
                    Ok(None)
                } else {
                    Err(FrameError::Truncated {
                        buffered_bytes: self.buffered.len(),
                    })
                };
            }
        }
    }

    fn take_buffered_frame(&mut self) -> Result<Option<Bytes>, FrameError> {
        let Some((prefix, _)) = self.buffered.split_first_chunk::<LENGTH_PREFIX_BYTES>() else {
            return Ok(None);
        };
        let announced_bytes = u32::from_be_bytes(*prefix);
        let frame_bytes = usize::try_from(announced_bytes)
            .ok()
            .filter(|payload_bytes| *payload_bytes <= MAX_FRAME_BYTES)
            .and_then(|payload_bytes| LENGTH_PREFIX_BYTES.checked_add(payload_bytes))
            .ok_or(FrameError::TooLarge {
                bytes: u64::from(announced_bytes),
            })?;
        if self.buffered.len() < frame_bytes {
            return Ok(None);
        }
        let mut frame = self.buffered.split_to(frame_bytes);
        frame.advance(LENGTH_PREFIX_BYTES);
        Ok(Some(frame.freeze()))
    }
}

pub struct FrameWriter<W> {
    sink: W,
}

impl<W: AsyncWrite + Unpin> FrameWriter<W> {
    pub const fn new(sink: W) -> Self {
        Self { sink }
    }

    /// # Errors
    /// Returns [`FrameError`] if the message does not encode, exceeds [`MAX_FRAME_BYTES`] or writing fails.
    pub async fn write<T: Serialize>(&mut self, message: &T) -> Result<(), FrameError> {
        let frame = BoundedFrame::encode(message)?;
        self.sink
            .write_all(&frame)
            .await
            .map_err(FrameError::Write)?;
        self.sink.flush().await.map_err(FrameError::Write)
    }
}

struct BoundedFrame {
    frame: Vec<u8>,
    refused_payload_bytes: Option<usize>,
}

impl BoundedFrame {
    fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, FrameError> {
        let mut bounded = Self {
            frame: vec![0; LENGTH_PREFIX_BYTES],
            refused_payload_bytes: None,
        };
        if let Err(source) = serde_json::to_writer(&mut bounded, message) {
            return Err(match bounded.refused_payload_bytes {
                Some(payload_bytes) => too_large(payload_bytes),
                None => FrameError::Encode(source),
            });
        }
        let length = encode_length(bounded.payload_bytes())?;
        bounded.frame[..LENGTH_PREFIX_BYTES].copy_from_slice(&length.to_be_bytes());
        Ok(bounded.frame)
    }

    fn payload_bytes(&self) -> usize {
        self.frame.len() - LENGTH_PREFIX_BYTES
    }
}

impl Write for BoundedFrame {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        let payload_bytes = self.payload_bytes().saturating_add(chunk.len());
        if payload_bytes > MAX_FRAME_BYTES {
            self.refused_payload_bytes = Some(payload_bytes);
            return Err(io::Error::from(io::ErrorKind::FileTooLarge));
        }
        let frame_bytes = LENGTH_PREFIX_BYTES + payload_bytes;
        if frame_bytes > self.frame.capacity() {
            let grown_capacity = self
                .frame
                .capacity()
                .saturating_mul(2)
                .clamp(frame_bytes, LENGTH_PREFIX_BYTES + MAX_FRAME_BYTES);
            self.frame.reserve_exact(grown_capacity - self.frame.len());
        }
        self.frame.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_length(payload_bytes: usize) -> Result<u32, FrameError> {
    u32::try_from(payload_bytes)
        .ok()
        .filter(|_| payload_bytes <= MAX_FRAME_BYTES)
        .ok_or_else(|| too_large(payload_bytes))
}

fn too_large(payload_bytes: usize) -> FrameError {
    FrameError::TooLarge {
        bytes: u64::try_from(payload_bytes).unwrap_or(u64::MAX),
    }
}
