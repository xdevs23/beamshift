// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::ledger::ConversationKind;

use crate::ledger::StoredSpelling;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImportedTerminalSessionError {
    UnsupportedConversationKind {
        kind: ConversationKind,
    },
    AlreadyResumedInOtherKind {
        existing_kind: ConversationKind,
        requested_kind: ConversationKind,
    },
}

impl fmt::Display for ImportedTerminalSessionError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnsupportedConversationKind { kind } => write!(
                formatter,
                "cannot import a terminal session into conversation kind '{}'",
                kind.spelling()
            ),
            Self::AlreadyResumedInOtherKind {
                existing_kind,
                requested_kind,
            } => write!(
                formatter,
                "terminal session is already resumed in a '{}' conversation and cannot be resumed in '{}'",
                existing_kind.spelling(),
                requested_kind.spelling()
            ),
        }
    }
}

impl Error for ImportedTerminalSessionError {}
