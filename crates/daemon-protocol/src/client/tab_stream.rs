// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::TermServerMessage;
use tokio::net::unix::{OwnedReadHalf, OwnedWriteHalf};
use tracing::debug;

use super::DaemonClientError;
use crate::frame::{FrameReader, FrameWriter};
use crate::protocol::{INPUT_CHUNK_BYTES, TabStreamInbound, TabStreamOutbound};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TabStreamMessage {
    Term(TermServerMessage),
    ClipboardCopy { text: String },
}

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

    pub async fn next(&mut self) -> Result<Option<TabStreamMessage>, DaemonClientError> {
        loop {
            match self
                .frames
                .read::<TabStreamOutbound>()
                .await
                .map_err(DaemonClientError::exchange)?
            {
                Some(TabStreamOutbound::Term(message)) => {
                    return Ok(Some(TabStreamMessage::Term(message)));
                }
                Some(TabStreamOutbound::ClipboardCopy { text }) => {
                    return Ok(Some(TabStreamMessage::ClipboardCopy { text }));
                }
                Some(TabStreamOutbound::Unknown) => {
                    debug!("ignoring unknown tab stream message from terminal daemon");
                }
                None => return Ok(None),
            }
        }
    }
}

impl TabStreamWriter {
    pub(super) const fn new(frames: FrameWriter<OwnedWriteHalf>) -> Self {
        Self { frames }
    }

    pub async fn send_input(&mut self, bytes: &[u8]) -> Result<(), DaemonClientError> {
        for chunk in bytes.chunks(INPUT_CHUNK_BYTES) {
            self.send(&TabStreamInbound::Input {
                bytes: chunk.to_vec(),
            })
            .await?;
        }
        Ok(())
    }

    pub async fn send(&mut self, message: &TabStreamInbound) -> Result<(), DaemonClientError> {
        self.frames
            .write(message)
            .await
            .map_err(DaemonClientError::exchange)
    }
}
