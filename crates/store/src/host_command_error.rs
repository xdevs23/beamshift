// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::host_command::HostCommandId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostCommandStoreError {
    DuplicateId { id: HostCommandId },
    PendingIsNotADecision,
    InvalidStoredId { raw: String },
    InvalidStoredStatus { raw: String },
    InvalidStoredPromptKind { raw: String },
}

impl fmt::Display for HostCommandStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::DuplicateId { id } => {
                write!(formatter, "host command request {id} already exists")
            }
            Self::PendingIsNotADecision => {
                formatter.write_str("a host command request cannot be decided as pending")
            }
            Self::InvalidStoredId { raw } => {
                write!(formatter, "stored host command id is invalid: {raw:?}")
            }
            Self::InvalidStoredStatus { raw } => {
                write!(formatter, "stored host command status is invalid: {raw}")
            }
            Self::InvalidStoredPromptKind { raw } => {
                write!(formatter, "stored host prompt kind is invalid: {raw}")
            }
        }
    }
}

impl Error for HostCommandStoreError {}
