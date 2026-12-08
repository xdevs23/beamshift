// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::TermServerMessage;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};

use super::DaemonClientError;
use crate::frame::{FrameReader, FrameWriter};
use crate::protocol::{INPUT_CHUNK_BYTES, TabStreamInbound, TabStreamOutbound};

pub struct TabSubscription {
    pub snapshot: TermServerMessage,
    pub reader: TabStreamReader,
    pub writer: TabStreamWriter,
}

pub struct TabStreamReader {
    frames: FrameReader<OwnedReadHalf>,
}

pub struct TabStreamWriter {
    frames: FrameWriter<OwnedWriteHalf>,
}

impl TabStreamReader {
    pub(super) const fn new(frames: FrameReader<OwnedReadHalf>) -> Self {
        Self { frames }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the terminal stream breaks.
    pub async fn next(&mut self) -> Result<Option<TabStreamOutbound>, DaemonClientError> {
        self.frames
            .read()
            .await
            .map_err(DaemonClientError::exchange)
    }
}

impl TabStreamWriter {
    pub(super) const fn new(frames: FrameWriter<OwnedWriteHalf>) -> Self {
        Self { frames }
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the terminal stream breaks.
    pub async fn send_input(&mut self, bytes: &[u8]) -> Result<(), DaemonClientError> {
        for chunk in bytes.chunks(INPUT_CHUNK_BYTES) {
            self.send(&TabStreamInbound::Input {
                bytes: chunk.to_vec(),
            })
            .await?;
        }
        Ok(())
    }

    /// # Errors
    /// Returns [`DaemonClientError`] if the terminal stream breaks.
    pub async fn send(&mut self, message: &TabStreamInbound) -> Result<(), DaemonClientError> {
        self.frames
            .write(message)
            .await
            .map_err(DaemonClientError::exchange)
    }
}
