// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;

use beamshift_core::board_ledger::{BoardEntityKind, BoardLedgerFoldError};
use beamshift_core::project::ProjectId;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BoardLedgerStoreError {
    EmptyFacts,
    InvalidRowId {
        raw: i64,
    },
    EntityIdOverflow {
        kind: BoardEntityKind,
    },
    EntityProjectConflict {
        kind: BoardEntityKind,
        entity_id: i64,
        existing: ProjectId,
        incoming: ProjectId,
    },
    FactIndexOverflow {
        raw: usize,
    },
    InvalidCommentBlockPosition {
        raw: i64,
    },
    UnknownFactKind {
        raw: String,
    },
    UnknownEntityKind {
        raw: String,
    },
    InvalidStoredFlag {
        field: &'static str,
        raw: i64,
    },
    MissingFactPayload {
        entry_row_id: i64,
        fact_index: i64,
        fact_kind: String,
    },
    DuplicateFactPayload {
        entry_row_id: i64,
        fact_index: i64,
    },
    FactEntityMismatch {
        entry_row_id: i64,
        fact_index: i64,
        expected_kind: BoardEntityKind,
        expected_id: i64,
        actual_kind: BoardEntityKind,
        actual_id: i64,
    },
    MissingCommentBlockPayload {
        entry_row_id: i64,
        fact_index: i64,
    },
    InvalidStoredEntry(BoardLedgerFoldError),
}

impl fmt::Display for BoardLedgerStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyFacts => formatter.write_str("board ledger entry contains no facts"),
            Self::InvalidRowId { raw } => {
                write!(formatter, "stored board ledger row_id is invalid: {raw}")
            }
            Self::EntityIdOverflow { kind } => {
                write!(formatter, "board entity id overflowed for {kind}")
            }
            Self::EntityProjectConflict {
                kind,
                entity_id,
                existing,
                incoming,
            } => write!(
                formatter,
                "{kind} #{entity_id} belongs to project {existing}, cannot append in project {incoming}"
            ),
            Self::FactIndexOverflow { raw } => {
                write!(
                    formatter,
                    "board ledger fact index {raw} exceeds SQLite integer range"
                )
            }
            Self::InvalidCommentBlockPosition { raw } => {
                write!(formatter, "stored comment block position is invalid: {raw}")
            }
            Self::UnknownFactKind { raw } => {
                write!(formatter, "stored board ledger fact kind is unknown: {raw}")
            }
            Self::UnknownEntityKind { raw } => {
                write!(
                    formatter,
                    "stored board ledger entity kind is unknown: {raw}"
                )
            }
            Self::InvalidStoredFlag { field, raw } => {
                write!(
                    formatter,
                    "stored board ledger flag {field} is invalid: {raw}"
                )
            }
            Self::MissingFactPayload {
                entry_row_id,
                fact_index,
                fact_kind,
            } => write!(
                formatter,
                "board ledger entry {entry_row_id} fact {fact_index} ({fact_kind}) is missing its payload"
            ),
            Self::DuplicateFactPayload {
                entry_row_id,
                fact_index,
            } => write!(
                formatter,
                "board ledger entry {entry_row_id} fact {fact_index} has duplicate payload rows"
            ),
            Self::FactEntityMismatch {
                entry_row_id,
                fact_index,
                expected_kind,
                expected_id,
                actual_kind,
                actual_id,
            } => write!(
                formatter,
                "board ledger entry {entry_row_id} fact {fact_index} expected {expected_kind} #{expected_id}, got {actual_kind} #{actual_id}"
            ),
            Self::MissingCommentBlockPayload {
                entry_row_id,
                fact_index,
            } => write!(
                formatter,
                "board ledger entry {entry_row_id} comment block fact {fact_index} is missing its payload"
            ),
            Self::InvalidStoredEntry(err) => err.fmt(formatter),
        }
    }
}

impl Error for BoardLedgerStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidStoredEntry(err) => Some(err),
            Self::EmptyFacts
            | Self::InvalidRowId { .. }
            | Self::EntityIdOverflow { .. }
            | Self::EntityProjectConflict { .. }
            | Self::FactIndexOverflow { .. }
            | Self::InvalidCommentBlockPosition { .. }
            | Self::UnknownFactKind { .. }
            | Self::UnknownEntityKind { .. }
            | Self::InvalidStoredFlag { .. }
            | Self::MissingFactPayload { .. }
            | Self::DuplicateFactPayload { .. }
            | Self::FactEntityMismatch { .. }
            | Self::MissingCommentBlockPayload { .. } => None,
        }
    }
}
