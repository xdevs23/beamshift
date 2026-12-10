// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::SystemTimeError;

use crate::board_link_error::BoardLinkError;
use crate::host_command_error::HostCommandStoreError;
use crate::ledger::LedgerError;
use crate::writer::WriterError;

#[derive(Debug)]
pub enum StoreError {
    CreateDirectory {
        path: PathBuf,
        source: io::Error,
    },
    OpenDatabase {
        path: PathBuf,
        source: rusqlite::Error,
    },
    ConfigurePragma {
        pragma: &'static str,
        source: rusqlite::Error,
    },
    VerifyPragma {
        pragma: &'static str,
        expected: &'static str,
        actual: String,
    },
    UnexpectedRowCount {
        operation: &'static str,
        expected: usize,
        actual: usize,
    },
    BeginTransaction {
        source: rusqlite::Error,
    },
    CommitTransaction {
        source: rusqlite::Error,
    },
    Migration {
        version: u32,
        name: &'static str,
        source: rusqlite::Error,
    },
    Query {
        operation: &'static str,
        source: rusqlite::Error,
    },
    Clock {
        source: SystemTimeError,
    },
    InvalidSchemaVersion {
        raw: i64,
    },
    InvalidTimestamp {
        raw: u128,
    },
    DuplicateRootPath {
        root_path: String,
    },
    ProjectNotFound {
        id: String,
    },
    MilestoneNotFound {
        id: i64,
    },
    TaskNotFound {
        id: i64,
    },
    DraftNotFound {
        id: i64,
    },
    ParentTaskNotFound {
        id: i64,
    },
    CannotNestSelf {
        id: i64,
    },
    CannotNestUnderSubtask {
        parent_id: i64,
    },
    CannotNestTaskWithChildren {
        id: i64,
    },
    InvalidStoredTaskStatus {
        raw: String,
    },
    InvalidStoredTaskRelationKind {
        raw: String,
    },
    InvalidStoredDraftKind {
        raw: String,
    },
    InvalidStoredDraftStatus {
        raw: String,
    },
    InvalidStoredDraftTarget {
        id: i64,
    },
    BoardLink(BoardLinkError),
    HostCommand(HostCommandStoreError),
    RandomSource {
        code: u32,
    },
    Writer(WriterError),
    Ledger(LedgerError),
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateDirectory { path, .. } => {
                write!(
                    formatter,
                    "failed to create data directory {}",
                    path.display()
                )
            }
            Self::OpenDatabase { path, .. } => {
                write!(
                    formatter,
                    "failed to open SQLite database {}",
                    path.display()
                )
            }
            Self::ConfigurePragma { pragma, .. } => {
                write!(formatter, "failed to configure SQLite pragma {pragma}")
            }
            Self::VerifyPragma {
                pragma,
                expected,
                actual,
            } => write!(
                formatter,
                "SQLite pragma {pragma} returned {actual}, expected {expected}"
            ),
            Self::UnexpectedRowCount { .. } => self.fmt_unexpected_row_count(formatter),
            Self::BeginTransaction { .. } => {
                write!(formatter, "failed to start SQLite transaction")
            }
            Self::CommitTransaction { .. } => {
                write!(formatter, "failed to commit SQLite transaction")
            }
            Self::Migration { version, name, .. } => {
                write!(formatter, "failed to apply migration {version} ({name})")
            }
            Self::Query { operation, .. } => {
                write!(formatter, "failed to execute SQLite query for {operation}")
            }
            Self::Clock { .. } => write!(formatter, "system clock is before Unix epoch"),
            Self::InvalidSchemaVersion { raw } => {
                write!(formatter, "stored schema version {raw} is out of u32 range")
            }
            Self::InvalidTimestamp { raw } => {
                write!(formatter, "timestamp {raw} ms exceeds SQLite integer range")
            }
            Self::DuplicateRootPath { root_path } => {
                write!(formatter, "a project already exists for {root_path}")
            }
            Self::ProjectNotFound { id } => write!(formatter, "project {id} not found"),
            Self::MilestoneNotFound { id } => write!(formatter, "milestone M{id} not found"),
            Self::TaskNotFound { id } => write!(formatter, "task #{id} not found"),
            Self::DraftNotFound { id } => write!(formatter, "draft {id} not found"),
            Self::ParentTaskNotFound { id } => {
                write!(formatter, "parent task #{id} not found in this project")
            }
            Self::CannotNestSelf { id } => {
                write!(formatter, "task #{id} cannot be nested under itself")
            }
            Self::CannotNestUnderSubtask { parent_id } => {
                write!(
                    formatter,
                    "cannot nest under sub-task #{parent_id}; nesting is one level deep"
                )
            }
            Self::CannotNestTaskWithChildren { id } => {
                write!(
                    formatter,
                    "task #{id} already has sub-tasks and cannot be nested"
                )
            }
            Self::InvalidStoredTaskStatus { raw } => {
                write!(formatter, "stored task status is invalid: {raw}")
            }
            Self::InvalidStoredTaskRelationKind { raw } => {
                write!(formatter, "stored task relation kind is invalid: {raw}")
            }
            Self::InvalidStoredDraftKind { raw } => {
                write!(formatter, "stored draft kind is invalid: {raw}")
            }
            Self::InvalidStoredDraftStatus { raw } => {
                write!(formatter, "stored draft status is invalid: {raw}")
            }
            Self::InvalidStoredDraftTarget { id } => {
                write!(
                    formatter,
                    "stored draft {id} must target exactly one task or milestone"
                )
            }
            Self::BoardLink(refusal) => refusal.fmt(formatter),
            Self::HostCommand(refusal) => refusal.fmt(formatter),
            Self::RandomSource { code } => {
                write!(formatter, "OS random number generator failed (code {code})")
            }
            Self::Writer(_) => write!(formatter, "SQLite writer failed"),
            Self::Ledger(_) => write!(formatter, "ledger operation failed"),
        }
    }
}

impl StoreError {
    fn fmt_unexpected_row_count(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Self::UnexpectedRowCount {
            operation,
            expected,
            actual,
        } = self
        {
            write!(
                formatter,
                "SQLite {operation} affected {actual} rows, expected {expected}"
            )
        } else {
            Ok(())
        }
    }
}

impl Error for StoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateDirectory { source, .. } => Some(source),
            Self::OpenDatabase { source, .. }
            | Self::ConfigurePragma { source, .. }
            | Self::BeginTransaction { source }
            | Self::CommitTransaction { source }
            | Self::Migration { source, .. }
            | Self::Query { source, .. } => Some(source),
            Self::Clock { source } => Some(source),
            Self::Writer(source) => Some(source),
            Self::Ledger(source) => Some(source),
            Self::BoardLink(refusal) => refusal.source(),
            Self::HostCommand(refusal) => refusal.source(),
            Self::VerifyPragma { .. }
            | Self::UnexpectedRowCount { .. }
            | Self::InvalidSchemaVersion { .. }
            | Self::InvalidTimestamp { .. }
            | Self::DuplicateRootPath { .. }
            | Self::ProjectNotFound { .. }
            | Self::MilestoneNotFound { .. }
            | Self::TaskNotFound { .. }
            | Self::DraftNotFound { .. }
            | Self::ParentTaskNotFound { .. }
            | Self::CannotNestSelf { .. }
            | Self::CannotNestUnderSubtask { .. }
            | Self::CannotNestTaskWithChildren { .. }
            | Self::InvalidStoredTaskStatus { .. }
            | Self::InvalidStoredTaskRelationKind { .. }
            | Self::InvalidStoredDraftKind { .. }
            | Self::InvalidStoredDraftStatus { .. }
            | Self::InvalidStoredDraftTarget { .. }
            | Self::RandomSource { .. } => None,
        }
    }
}

impl From<LedgerError> for StoreError {
    fn from(error: LedgerError) -> Self {
        Self::Ledger(error)
    }
}

impl From<BoardLinkError> for StoreError {
    fn from(error: BoardLinkError) -> Self {
        Self::BoardLink(error)
    }
}

impl From<HostCommandStoreError> for StoreError {
    fn from(error: HostCommandStoreError) -> Self {
        Self::HostCommand(error)
    }
}

impl From<WriterError> for StoreError {
    fn from(error: WriterError) -> Self {
        Self::Writer(error)
    }
}
