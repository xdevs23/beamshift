// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::num::TryFromIntError;
use std::path::PathBuf;
use std::time::SystemTimeError;

use beamshift_core::board::{TaskStatus, TaskTrack};
use beamshift_core::manager_catalog::{CatalogHarness, ParseCatalogHarnessError};
use beamshift_core::project::UnknownProjectSourceKind;

use crate::board_link_error::BoardLinkError;
use crate::host_command_error::HostCommandStoreError;
use crate::ledger::LedgerError;
use crate::writer::WriterError;

#[derive(Debug)]
pub struct ForeignKeyViolation {
    pub migration_version: u32,
    pub migration_name: &'static str,
    pub table: String,
    pub rowid: Option<i64>,
    pub parent: String,
    pub fkid: i64,
}

impl fmt::Display for ForeignKeyViolation {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "migration {} ({}) left foreign key violation in {} (rowid {:?}, parent {}, fk {})",
            self.migration_version,
            self.migration_name,
            self.table,
            self.rowid,
            self.parent,
            self.fkid
        )
    }
}

impl Error for ForeignKeyViolation {}

#[derive(Debug)]
pub enum TaskWriteRefusal {
    TrackNotAllowed {
        id: i64,
        track: TaskTrack,
    },
    StatusNotAllowed {
        id: i64,
        status: TaskStatus,
    },
    StatusTransitionNotAllowed {
        id: i64,
        from: TaskStatus,
        to: TaskStatus,
    },
}

impl fmt::Display for TaskWriteRefusal {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TrackNotAllowed { id, track } => write!(
                formatter,
                "task #{id} on the '{track}' track cannot be modified by this session"
            ),
            Self::StatusNotAllowed { id, status } => write!(
                formatter,
                "task #{id} cannot be modified while in status '{status}' by this session"
            ),
            Self::StatusTransitionNotAllowed { id, from, to } => write!(
                formatter,
                "task #{id} cannot be moved from '{from}' to '{to}' by this session"
            ),
        }
    }
}

impl Error for TaskWriteRefusal {}

#[derive(Debug)]
pub enum StoredValueError {
    TaskStatus { raw: String },
    TaskTrack { raw: String },
    AuthorKind { raw: String },
    TaskEvidenceKind { raw: String },
    TaskRequestStatus { raw: String },
    TaskRelationKind { raw: String },
    DraftKind { raw: String },
    DraftStatus { raw: String },
    DraftTarget { id: i64 },
    ProjectSourceKind(UnknownProjectSourceKind),
    CatalogHarness(ParseCatalogHarnessError),
}

impl fmt::Display for StoredValueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TaskStatus { raw } => {
                write!(formatter, "stored task status is invalid: {raw}")
            }
            Self::TaskTrack { raw } => {
                write!(formatter, "stored task track is invalid: {raw}")
            }
            Self::AuthorKind { raw } => {
                write!(formatter, "stored author kind is invalid: {raw}")
            }
            Self::TaskEvidenceKind { raw } => {
                write!(formatter, "stored task evidence kind is invalid: {raw}")
            }
            Self::TaskRequestStatus { raw } => {
                write!(formatter, "stored task request status is invalid: {raw}")
            }
            Self::TaskRelationKind { raw } => {
                write!(formatter, "stored task relation kind is invalid: {raw}")
            }
            Self::DraftKind { raw } => {
                write!(formatter, "stored draft kind is invalid: {raw}")
            }
            Self::DraftStatus { raw } => {
                write!(formatter, "stored draft status is invalid: {raw}")
            }
            Self::DraftTarget { id } => {
                write!(
                    formatter,
                    "stored draft {id} must target exactly one task or milestone"
                )
            }
            Self::ProjectSourceKind(err) => {
                write!(formatter, "stored {err}")
            }
            Self::CatalogHarness(err) => {
                write!(formatter, "stored {err}")
            }
        }
    }
}

impl Error for StoredValueError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ProjectSourceKind(source) => Some(source),
            Self::CatalogHarness(source) => Some(source),
            Self::TaskStatus { .. }
            | Self::TaskTrack { .. }
            | Self::AuthorKind { .. }
            | Self::TaskEvidenceKind { .. }
            | Self::TaskRequestStatus { .. }
            | Self::TaskRelationKind { .. }
            | Self::DraftKind { .. }
            | Self::DraftStatus { .. }
            | Self::DraftTarget { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum ManagedGitStoreError {
    RootPathImmutable { id: String },
    DuplicateWorktreePath { path: String },
}

impl fmt::Display for ManagedGitStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::RootPathImmutable { id } => write!(
                formatter,
                "cannot change root path of managed Git project {id}"
            ),
            Self::DuplicateWorktreePath { path } => {
                write!(formatter, "a worktree already exists at {path}")
            }
        }
    }
}

impl Error for ManagedGitStoreError {}

#[derive(Debug)]
pub enum CatalogStoreError {
    BlankModelId {
        harness: CatalogHarness,
    },
    BlankModelName {
        harness: CatalogHarness,
        model_id: String,
    },
    DuplicateModelId {
        harness: CatalogHarness,
        model_id: String,
    },
    HarnessMismatch {
        expected: CatalogHarness,
        actual: CatalogHarness,
        model_id: String,
    },
    EmptySupportedEfforts {
        harness: CatalogHarness,
        model_id: String,
    },
}

impl fmt::Display for CatalogStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlankModelId { harness } => {
                write!(
                    formatter,
                    "catalog model for harness {harness} has a blank id"
                )
            }
            Self::BlankModelName { harness, model_id } => {
                write!(
                    formatter,
                    "catalog model {harness}:{model_id} has a blank name"
                )
            }
            Self::DuplicateModelId { harness, model_id } => {
                write!(formatter, "duplicate catalog model id {harness}:{model_id}")
            }
            Self::HarnessMismatch {
                expected,
                actual,
                model_id,
            } => {
                write!(
                    formatter,
                    "catalog model {model_id} belongs to harness {actual}, expected {expected}"
                )
            }
            Self::EmptySupportedEfforts { harness, model_id } => {
                write!(
                    formatter,
                    "catalog model {harness}:{model_id} has no supported reasoning efforts"
                )
            }
        }
    }
}

impl Error for CatalogStoreError {}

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
    ForeignKeyViolation(ForeignKeyViolation),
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
    InvalidCount {
        operation: &'static str,
        raw: i64,
        source: TryFromIntError,
    },
    DuplicateRootPath {
        root_path: String,
    },
    ManagedGit(ManagedGitStoreError),
    ProjectNotFound {
        id: String,
    },
    MilestoneNotFound {
        id: i64,
    },
    TaskNotFound {
        id: i64,
    },
    TaskWriteRefused(TaskWriteRefusal),
    DraftNotFound {
        id: i64,
    },
    ParentCommentNotFound {
        id: i64,
    },
    TaskRequestNotFound {
        id: i64,
    },
    TaskRequestAlreadyResolved {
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
    InvalidStoredValue(StoredValueError),
    BoardLink(BoardLinkError),
    HostCommand(HostCommandStoreError),
    RandomSource {
        code: u32,
    },
    Writer(WriterError),
    Ledger(LedgerError),
    Catalog(CatalogStoreError),
    HarnessCannotBeDisabled {
        harness: CatalogHarness,
    },
}

impl StoreError {
    fn fmt_storage_error(&self, formatter: &mut fmt::Formatter<'_>) -> Option<fmt::Result> {
        let result = match self {
            Self::CreateDirectory { path, .. } => write!(
                formatter,
                "failed to create data directory {}",
                path.display()
            ),
            Self::OpenDatabase { path, .. } => write!(
                formatter,
                "failed to open SQLite database {}",
                path.display()
            ),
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
            Self::UnexpectedRowCount {
                operation,
                expected,
                actual,
            } => write!(
                formatter,
                "SQLite {operation} affected {actual} rows, expected {expected}"
            ),
            Self::BeginTransaction { .. } => {
                formatter.write_str("failed to start SQLite transaction")
            }
            Self::CommitTransaction { .. } => {
                formatter.write_str("failed to commit SQLite transaction")
            }
            Self::Migration { version, name, .. } => {
                write!(formatter, "failed to apply migration {version} ({name})")
            }
            Self::ForeignKeyViolation(violation) => fmt::Display::fmt(violation, formatter),
            Self::Query { operation, .. } => {
                write!(formatter, "failed to execute SQLite query for {operation}")
            }
            Self::Clock { .. } => formatter.write_str("system clock is before Unix epoch"),
            Self::InvalidSchemaVersion { raw } => {
                write!(formatter, "stored schema version {raw} is out of u32 range")
            }
            Self::InvalidTimestamp { raw } => {
                write!(formatter, "timestamp {raw} ms exceeds SQLite integer range")
            }
            Self::InvalidCount { operation, raw, .. } => {
                write!(formatter, "SQLite {operation} returned invalid count {raw}")
            }
            Self::RandomSource { code } => {
                write!(formatter, "OS random number generator failed (code {code})")
            }
            Self::Writer(_) => formatter.write_str("SQLite writer failed"),
            Self::Ledger(_) => formatter.write_str("ledger operation failed"),
            _ => return None,
        };
        Some(result)
    }
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if let Some(result) = self.fmt_storage_error(formatter) {
            return result;
        }
        match self {
            Self::DuplicateRootPath { root_path } => {
                write!(formatter, "a project already exists for {root_path}")
            }
            Self::ManagedGit(err) => err.fmt(formatter),
            Self::ProjectNotFound { id } => write!(formatter, "project {id} not found"),
            Self::MilestoneNotFound { id } => write!(formatter, "milestone M{id} not found"),
            Self::TaskNotFound { id } => write!(formatter, "task #{id} not found"),
            Self::TaskWriteRefused(refusal) => refusal.fmt(formatter),
            Self::DraftNotFound { id } => write!(formatter, "draft {id} not found"),
            Self::ParentCommentNotFound { id } => {
                write!(formatter, "parent comment {id} not found on this task")
            }
            Self::TaskRequestNotFound { id } => write!(formatter, "task request {id} not found"),
            Self::TaskRequestAlreadyResolved { id } => {
                write!(formatter, "task request {id} is already resolved")
            }
            Self::ParentTaskNotFound { id } => {
                write!(formatter, "parent task #{id} not found in this project")
            }
            Self::CannotNestSelf { id } => {
                fmt_nesting_refusal(NestingRefusal::SelfParent(*id), formatter)
            }
            Self::CannotNestUnderSubtask { parent_id } => {
                fmt_nesting_refusal(NestingRefusal::UnderSubtask(*parent_id), formatter)
            }
            Self::CannotNestTaskWithChildren { id } => {
                fmt_nesting_refusal(NestingRefusal::HasChildren(*id), formatter)
            }
            Self::InvalidStoredValue(err) => err.fmt(formatter),
            Self::BoardLink(refusal) => refusal.fmt(formatter),
            Self::HostCommand(refusal) => refusal.fmt(formatter),
            Self::Catalog(err) => err.fmt(formatter),
            Self::HarnessCannotBeDisabled { harness } => {
                write!(formatter, "harness {harness} cannot be disabled")
            }
            Self::CreateDirectory { .. }
            | Self::OpenDatabase { .. }
            | Self::ConfigurePragma { .. }
            | Self::VerifyPragma { .. }
            | Self::UnexpectedRowCount { .. }
            | Self::BeginTransaction { .. }
            | Self::CommitTransaction { .. }
            | Self::Migration { .. }
            | Self::ForeignKeyViolation(_)
            | Self::Query { .. }
            | Self::Clock { .. }
            | Self::InvalidSchemaVersion { .. }
            | Self::InvalidTimestamp { .. }
            | Self::InvalidCount { .. }
            | Self::RandomSource { .. }
            | Self::Writer(_)
            | Self::Ledger(_) => Ok(()),
        }
    }
}

#[derive(Clone, Copy)]
enum NestingRefusal {
    SelfParent(i64),
    UnderSubtask(i64),
    HasChildren(i64),
}

fn fmt_nesting_refusal(refusal: NestingRefusal, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
    match refusal {
        NestingRefusal::SelfParent(id) => {
            write!(formatter, "task #{id} cannot be nested under itself")
        }
        NestingRefusal::UnderSubtask(parent_id) => write!(
            formatter,
            "cannot nest under sub-task #{parent_id}; nesting is one level deep"
        ),
        NestingRefusal::HasChildren(id) => write!(
            formatter,
            "task #{id} already has sub-tasks and cannot be nested"
        ),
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
            Self::InvalidCount { source, .. } => Some(source),
            Self::Writer(source) => Some(source),
            Self::Ledger(source) => Some(source),
            Self::Catalog(source) => Some(source),
            Self::ForeignKeyViolation(source) => Some(source),
            Self::TaskWriteRefused(source) => Some(source),
            Self::InvalidStoredValue(source) => Some(source),
            Self::BoardLink(refusal) => refusal.source(),
            Self::HostCommand(refusal) => refusal.source(),
            Self::ManagedGit(source) => Some(source),
            Self::VerifyPragma { .. }
            | Self::UnexpectedRowCount { .. }
            | Self::InvalidSchemaVersion { .. }
            | Self::InvalidTimestamp { .. }
            | Self::DuplicateRootPath { .. }
            | Self::ProjectNotFound { .. }
            | Self::MilestoneNotFound { .. }
            | Self::TaskNotFound { .. }
            | Self::DraftNotFound { .. }
            | Self::ParentCommentNotFound { .. }
            | Self::TaskRequestNotFound { .. }
            | Self::TaskRequestAlreadyResolved { .. }
            | Self::ParentTaskNotFound { .. }
            | Self::CannotNestSelf { .. }
            | Self::CannotNestUnderSubtask { .. }
            | Self::CannotNestTaskWithChildren { .. }
            | Self::RandomSource { .. }
            | Self::HarnessCannotBeDisabled { .. } => None,
        }
    }
}

impl From<TaskWriteRefusal> for StoreError {
    fn from(error: TaskWriteRefusal) -> Self {
        Self::TaskWriteRefused(error)
    }
}

impl From<StoredValueError> for StoreError {
    fn from(error: StoredValueError) -> Self {
        Self::InvalidStoredValue(error)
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

impl From<ManagedGitStoreError> for StoreError {
    fn from(error: ManagedGitStoreError) -> Self {
        Self::ManagedGit(error)
    }
}

impl From<WriterError> for StoreError {
    fn from(error: WriterError) -> Self {
        Self::Writer(error)
    }
}

impl From<CatalogStoreError> for StoreError {
    fn from(error: CatalogStoreError) -> Self {
        Self::Catalog(error)
    }
}
