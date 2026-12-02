// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::time::SystemTimeError;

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
    GoalNotFound {
        id: i64,
    },
    GoalNotOpen {
        number: u32,
    },
    DependencyNotFound {
        id: i64,
    },
    DependencyNotOpen {
        number: u32,
    },
    DependencyCycle {
        goal_number: u32,
        dep_number: u32,
    },
    DependencyNotDone {
        goal_number: u32,
        dep_number: u32,
    },
    TextChangedElsewhere {
        number: u32,
        current_text: String,
    },
    NotMarkedDone {
        number: u32,
    },
    TodoNotAttached {
        number: u32,
        entry_number: String,
    },
    InvalidStoredGoalNumber {
        raw: i64,
    },
    InvalidStoredPriority {
        raw: i64,
    },
    IdeaNotFound {
        id: i64,
    },
    InvalidStoredIdeaLink {
        raw: String,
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
            Self::GoalNotFound { id } => write!(formatter, "goal {id} not found"),
            Self::GoalNotOpen { number } => write!(formatter, "goal G{number} is already cleared"),
            Self::DependencyNotFound { id } => {
                write!(formatter, "dependency goal {id} not found in this project")
            }
            Self::DependencyNotOpen { number } => {
                write!(formatter, "cannot depend on cleared goal G{number}")
            }
            Self::DependencyCycle {
                goal_number,
                dep_number,
            } => write!(
                formatter,
                "G{goal_number} cannot depend on G{dep_number} because that forms a cycle"
            ),
            Self::DependencyNotDone {
                goal_number,
                dep_number,
            } => write!(
                formatter,
                "G{goal_number} cannot be marked done while G{dep_number} is still open and unmarked"
            ),
            Self::TextChangedElsewhere { number, .. } => {
                write!(
                    formatter,
                    "G{number} was edited elsewhere — reload to see the latest text"
                )
            }
            Self::NotMarkedDone { number } => {
                write!(formatter, "G{number} is not currently marked done")
            }
            Self::TodoNotAttached {
                number,
                entry_number,
            } => write!(formatter, "{entry_number} is not attached to G{number}"),
            Self::InvalidStoredGoalNumber { raw } => {
                write!(formatter, "stored goal number {raw} is out of valid range")
            }
            Self::InvalidStoredPriority { raw } => {
                write!(formatter, "stored priority {raw} is out of 0..=9 range")
            }
            Self::IdeaNotFound { id } => write!(formatter, "idea {id} not found"),
            Self::InvalidStoredIdeaLink { raw } => {
                write!(formatter, "stored idea link kind is invalid: {raw}")
            }
            Self::Writer(_) => write!(formatter, "SQLite writer failed"),
            Self::Ledger(_) => write!(formatter, "ledger operation failed"),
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
            Self::VerifyPragma { .. }
            | Self::InvalidSchemaVersion { .. }
            | Self::InvalidTimestamp { .. }
            | Self::DuplicateRootPath { .. }
            | Self::ProjectNotFound { .. }
            | Self::GoalNotFound { .. }
            | Self::GoalNotOpen { .. }
            | Self::DependencyNotFound { .. }
            | Self::DependencyNotOpen { .. }
            | Self::DependencyCycle { .. }
            | Self::DependencyNotDone { .. }
            | Self::TextChangedElsewhere { .. }
            | Self::NotMarkedDone { .. }
            | Self::TodoNotAttached { .. }
            | Self::InvalidStoredGoalNumber { .. }
            | Self::InvalidStoredPriority { .. }
            | Self::IdeaNotFound { .. }
            | Self::InvalidStoredIdeaLink { .. } => None,
        }
    }
}

impl From<LedgerError> for StoreError {
    fn from(error: LedgerError) -> Self {
        Self::Ledger(error)
    }
}

impl From<WriterError> for StoreError {
    fn from(error: WriterError) -> Self {
        Self::Writer(error)
    }
}
