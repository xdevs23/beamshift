// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io::{self, Write};

use serde::Serialize;
use serde::de::DeserializeOwned;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

const LENGTH_PREFIX_BYTES: usize = size_of::<u32>();
const READ_CHUNK_BYTES: usize = 4096;
pub const MAX_CONTROL_FRAME_BYTES: usize = 256 * 1024;

#[derive(Debug)]
pub enum ControlFrameError {
    Read(io::Error),
    Write(io::Error),
    Encode(serde_json::Error),
    Decode(serde_json::Error),
    TooLarge { bytes: u64 },
    Truncated { buffered_bytes: usize },
}

impl fmt::Display for ControlFrameError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Read(_) => formatter.write_str("failed to read a control frame"),
            Self::Write(_) => formatter.write_str("failed to write a control frame"),
            Self::Encode(_) => formatter.write_str("failed to encode a control frame"),
            Self::Decode(_) => formatter.write_str("failed to decode a control frame"),
            Self::TooLarge { bytes } => write!(
                formatter,
                "control frame of {bytes} bytes exceeds the limit of {MAX_CONTROL_FRAME_BYTES} bytes"
            ),
            Self::Truncated { buffered_bytes } => write!(
                formatter,
                "connection closed in the middle of a control frame after {buffered_bytes} bytes"
            ),
        }
    }
}

impl Error for ControlFrameError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Read(source) | Self::Write(source) => Some(source),
            Self::Encode(source) | Self::Decode(source) => Some(source),
            Self::TooLarge { .. } | Self::Truncated { .. } => None,
        }
    }
}

pub struct ControlFrameReader<R> {
    source: R,
}

impl<R: AsyncRead + Unpin> ControlFrameReader<R> {
    pub const fn new(source: R) -> Self {
        Self { source }
    }

    pub async fn read<T: DeserializeOwned>(&mut self) -> Result<Option<T>, ControlFrameError> {
        match self.read_frame().await? {
            Some(payload) => serde_json::from_slice(&payload)
                .map(Some)
                .map_err(ControlFrameError::Decode),
            None => Ok(None),
        }
    }

    pub async fn read_frame(&mut self) -> Result<Option<Vec<u8>>, ControlFrameError> {
        let mut header = [0_u8; LENGTH_PREFIX_BYTES];
        let mut header_read = 0;
        while header_read < LENGTH_PREFIX_BYTES {
            let received = self
                .source
                .read(&mut header[header_read..])
                .await
                .map_err(ControlFrameError::Read)?;
            if received == 0 {
                return if header_read == 0 {
                    Ok(None)
                } else {
                    Err(ControlFrameError::Truncated {
                        buffered_bytes: header_read,
                    })
                };
            }
            header_read += received;
        }

        let announced_bytes = u32::from_be_bytes(header);
        let payload_len = usize::try_from(announced_bytes)
            .ok()
            .filter(|len| *len <= MAX_CONTROL_FRAME_BYTES)
            .ok_or(ControlFrameError::TooLarge {
                bytes: u64::from(announced_bytes),
            })?;

        let mut payload = Vec::new();
        let mut chunk = [0_u8; READ_CHUNK_BYTES];
        while payload.len() < payload_len {
            let remaining = payload_len - payload.len();
            let to_read = remaining.min(chunk.len());
            let received = self
                .source
                .read(&mut chunk[..to_read])
                .await
                .map_err(ControlFrameError::Read)?;
            if received == 0 {
                return Err(ControlFrameError::Truncated {
                    buffered_bytes: LENGTH_PREFIX_BYTES + payload.len(),
                });
            }
            payload.extend_from_slice(&chunk[..received]);
        }
        Ok(Some(payload))
    }
}

pub struct ControlFrameWriter<W> {
    sink: W,
}

impl<W: AsyncWrite + Unpin> ControlFrameWriter<W> {
    pub const fn new(sink: W) -> Self {
        Self { sink }
    }

    pub async fn write<T: Serialize>(&mut self, message: &T) -> Result<(), ControlFrameError> {
        let frame = BoundedControlFrame::encode(message)?;
        self.sink
            .write_all(&frame)
            .await
            .map_err(ControlFrameError::Write)?;
        self.sink.flush().await.map_err(ControlFrameError::Write)
    }
}

struct BoundedControlFrame {
    frame: Vec<u8>,
    refused_payload_bytes: Option<usize>,
}

impl BoundedControlFrame {
    fn encode<T: Serialize>(message: &T) -> Result<Vec<u8>, ControlFrameError> {
        let mut bounded = Self {
            frame: vec![0; LENGTH_PREFIX_BYTES],
            refused_payload_bytes: None,
        };
        if let Err(source) = serde_json::to_writer(&mut bounded, message) {
            return Err(match bounded.refused_payload_bytes {
                Some(payload_bytes) => too_large(payload_bytes),
                None => ControlFrameError::Encode(source),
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

impl Write for BoundedControlFrame {
    fn write(&mut self, chunk: &[u8]) -> io::Result<usize> {
        let payload_bytes = self.payload_bytes().saturating_add(chunk.len());
        if payload_bytes > MAX_CONTROL_FRAME_BYTES {
            self.refused_payload_bytes = Some(payload_bytes);
            return Err(io::Error::from(io::ErrorKind::FileTooLarge));
        }
        let frame_bytes = LENGTH_PREFIX_BYTES + payload_bytes;
        if frame_bytes > self.frame.capacity() {
            let grown_capacity = self
                .frame
                .capacity()
                .saturating_mul(2)
                .clamp(frame_bytes, LENGTH_PREFIX_BYTES + MAX_CONTROL_FRAME_BYTES);
            self.frame.reserve_exact(grown_capacity - self.frame.len());
        }
        self.frame.extend_from_slice(chunk);
        Ok(chunk.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

fn encode_length(payload_bytes: usize) -> Result<u32, ControlFrameError> {
    u32::try_from(payload_bytes)
        .ok()
        .filter(|_| payload_bytes <= MAX_CONTROL_FRAME_BYTES)
        .ok_or_else(|| too_large(payload_bytes))
}

fn too_large(payload_bytes: usize) -> ControlFrameError {
    ControlFrameError::TooLarge {
        bytes: u64::try_from(payload_bytes).unwrap_or(u64::MAX),
    }
}
