// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::num::TryFromIntError;
use std::path::{Path, PathBuf};
use std::time::SystemTimeError;

use beamshift_core::board::{TaskStatus, TaskTrack};
use beamshift_core::imported_terminal_session::UnknownTerminalSessionImportMode;
use beamshift_core::manager_session::VmIdError;
use beamshift_core::mcp_auth::McpSubjectParseError;
use beamshift_core::model_curation::UnknownModelCurationSource;
use beamshift_core::model_roles::{InvalidModelRole, ModelRoleValidationError};
use beamshift_core::namespace::{
    NamespaceId, NamespaceParseError, NamespaceSegment, NamespaceTreeError,
};
use beamshift_core::project::UnknownProjectSourceKind;
use beamshift_core::server_draft::UnknownDraftScopeKind;
use beamshift_core::task_claim::{
    ClaimConflict, ClaimIsolationModeParseError, ClaimRevocationReasonParseError,
    TaskClaimRevocation,
};
use beamshift_core::{HarnessId, InvalidHarnessId};

use crate::access_error::AccessStoreError;
use crate::board_ledger::BoardLedgerStoreError;
use crate::board_link_error::BoardLinkError;
use crate::board_transition_error::BoardTransitionError;
use crate::host_command_error::HostCommandStoreError;
use crate::ledger::LedgerError;
use crate::schedule::ScheduleStoreError;
use crate::subagent::SubagentStoreError;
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
    CreateTrackNotAllowed {
        track: TaskTrack,
    },
    TrackNotAllowed {
        id: i64,
        track: TaskTrack,
    },
    TrackChangeNotAllowed {
        id: i64,
        from: TaskTrack,
        to: TaskTrack,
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
            Self::CreateTrackNotAllowed { track } => write!(
                formatter,
                "cannot create tasks on the '{track}' track in this session"
            ),
            Self::TrackNotAllowed { id, track } => write!(
                formatter,
                "task #{id} on the '{track}' track cannot be modified by this session"
            ),
            Self::TrackChangeNotAllowed { id, from, to } => write!(
                formatter,
                "task #{id} cannot change track from '{from}' to '{to}' by this session"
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
    SubtaskStatus { id: i64, raw: String },
    TaskTrack { raw: String },
    TaskType { raw: String },
    AuthorKind { raw: String },
    TaskCreatorConversation { task_id: i64 },
    TaskCreatorConversationKind { raw: String },
    TaskEvidenceKind { raw: String },
    TaskRequestStatus { raw: String },
    TaskRelationKind { raw: String },
    DraftKind { raw: String },
    DraftSlug { raw: String },
    DraftStatus { raw: String },
    DraftTarget { id: i64 },
    BoardEventKind { raw: String },
    CommentBlockKind { raw: String },
    CommentBlockPayload { id: i64 },
    CommentAttachmentSize { raw: i64 },
    TurnCompletedFlag { raw: i64 },
    PendingForkFlag { raw: i64 },
    HistoryTruncatedFlag { raw: i64 },
    ImportedTurnCount { raw: i64 },
    TerminalSessionImportMode(UnknownTerminalSessionImportMode),
    ProjectSourceKind(UnknownProjectSourceKind),
    ProjectImplicitFlag { raw: i64 },
    DraftScopeKind(UnknownDraftScopeKind),
    DraftClearedFlag { raw: i64 },
    DraftRevision { raw: i64 },
    DraftLinkId { raw: i64 },
    HarnessId(InvalidHarnessId),
    VmId(VmIdError),
    Namespace(NamespaceParseError),
    ModelRole(InvalidModelRole),
    ModelRoleEntryKind { raw: String },
    ModelRoleEntryRow,
    ModelCurationSource(UnknownModelCurationSource),
    ModelCurationFlag { raw: i64 },
    ClaimIsolationMode(ClaimIsolationModeParseError),
    ClaimRevocationReason(ClaimRevocationReasonParseError),
    ClaimOwnerSubject(McpSubjectParseError),
}

impl fmt::Display for StoredValueError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TaskStatus { raw } => fmt_invalid_str(formatter, "task status", raw),
            Self::SubtaskStatus { id, raw } => {
                write!(formatter, "sub-task #{id} has invalid stored status: {raw}")
            }
            Self::TaskTrack { raw } => fmt_invalid_str(formatter, "task track", raw),
            Self::TaskType { raw } => fmt_invalid_str(formatter, "task type", raw),
            Self::AuthorKind { raw } => fmt_invalid_str(formatter, "author kind", raw),
            Self::TaskCreatorConversation { task_id } => {
                write!(
                    formatter,
                    "stored task #{task_id} creator conversation id and kind must both be present or absent"
                )
            }
            Self::TaskCreatorConversationKind { raw } => {
                fmt_invalid_str(formatter, "task creator conversation kind", raw)
            }
            Self::TaskEvidenceKind { raw } => fmt_invalid_str(formatter, "task evidence kind", raw),
            Self::TaskRequestStatus { raw } => {
                fmt_invalid_str(formatter, "task request status", raw)
            }
            Self::TaskRelationKind { raw } => fmt_invalid_str(formatter, "task relation kind", raw),
            Self::DraftKind { raw } => fmt_invalid_str(formatter, "draft kind", raw),
            Self::DraftSlug { raw } => fmt_invalid_str(formatter, "draft slug", raw),
            Self::DraftStatus { raw } => fmt_invalid_str(formatter, "draft status", raw),
            Self::DraftTarget { id } => {
                write!(
                    formatter,
                    "stored draft {id} must target exactly one task or milestone"
                )
            }
            Self::BoardEventKind { raw } => fmt_invalid_str(formatter, "board event kind", raw),
            Self::CommentBlockKind { raw } => fmt_invalid_str(formatter, "comment block kind", raw),
            Self::CommentBlockPayload { id } => {
                write!(
                    formatter,
                    "stored comment block {id} is missing its payload"
                )
            }
            Self::CommentAttachmentSize { raw } => {
                write!(
                    formatter,
                    "stored comment attachment size is negative: {raw}"
                )
            }
            Self::TurnCompletedFlag { raw } => {
                fmt_invalid_int(formatter, "turn completed flag", *raw)
            }
            Self::PendingForkFlag { raw } => fmt_invalid_int(formatter, "pending fork flag", *raw),
            Self::HistoryTruncatedFlag { raw } => {
                fmt_invalid_int(formatter, "history truncated flag", *raw)
            }
            Self::ImportedTurnCount { raw } => {
                fmt_invalid_int(formatter, "imported turn count", *raw)
            }
            Self::TerminalSessionImportMode(err) => write!(formatter, "stored {err}"),
            Self::ProjectSourceKind(err) => write!(formatter, "stored {err}"),
            Self::ProjectImplicitFlag { raw } => {
                fmt_invalid_int(formatter, "project is_implicit flag", *raw)
            }
            Self::DraftScopeKind(err) => write!(formatter, "stored {err}"),
            Self::DraftClearedFlag { raw } => {
                fmt_draft_stored_value(formatter, "cleared flag", *raw)
            }
            Self::DraftRevision { raw } => fmt_draft_stored_value(formatter, "revision", *raw),
            Self::DraftLinkId { raw } => fmt_draft_stored_value(formatter, "actor link id", *raw),
            Self::HarnessId(err) => write!(formatter, "stored {err}"),
            Self::VmId(err) => write!(formatter, "stored {err}"),
            Self::Namespace(err) => write!(formatter, "stored {err}"),
            Self::ModelRole(err) => write!(formatter, "stored {err}"),
            Self::ModelRoleEntryKind { raw } => {
                fmt_invalid_str(formatter, "model role entry kind", raw)
            }
            Self::ModelRoleEntryRow => {
                formatter.write_str("stored model role default row is invalid")
            }
            Self::ModelCurationSource(err) => write!(formatter, "stored {err}"),
            Self::ModelCurationFlag { raw } => {
                fmt_invalid_int(formatter, "model curation boolean flag", *raw)
            }
            Self::ClaimIsolationMode(err) => write!(formatter, "stored {err}"),
            Self::ClaimRevocationReason(err) => write!(formatter, "stored {err}"),
            Self::ClaimOwnerSubject(err) => write!(formatter, "stored {err}"),
        }
    }
}

fn fmt_invalid_str(formatter: &mut fmt::Formatter<'_>, label: &str, raw: &str) -> fmt::Result {
    write!(formatter, "stored {label} is invalid: {raw}")
}

fn fmt_invalid_int(formatter: &mut fmt::Formatter<'_>, label: &str, raw: i64) -> fmt::Result {
    write!(formatter, "stored {label} is invalid: {raw}")
}

fn fmt_draft_stored_value(
    formatter: &mut fmt::Formatter<'_>,
    field: &str,
    raw: i64,
) -> fmt::Result {
    write!(formatter, "stored server draft {field} is invalid: {raw}")
}

impl Error for StoredValueError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ProjectSourceKind(source) => Some(source),
            Self::DraftScopeKind(source) => Some(source),
            Self::HarnessId(source) => Some(source),
            Self::VmId(source) => Some(source),
            Self::TerminalSessionImportMode(source) => Some(source),
            Self::Namespace(source) => Some(source),
            Self::ModelRole(source) => Some(source),
            Self::ModelCurationSource(source) => Some(source),
            Self::ClaimIsolationMode(source) => Some(source),
            Self::ClaimRevocationReason(source) => Some(source),
            Self::ClaimOwnerSubject(source) => Some(source),
            Self::TaskStatus { .. }
            | Self::SubtaskStatus { .. }
            | Self::TaskTrack { .. }
            | Self::TaskType { .. }
            | Self::AuthorKind { .. }
            | Self::TaskCreatorConversation { .. }
            | Self::TaskCreatorConversationKind { .. }
            | Self::TaskEvidenceKind { .. }
            | Self::TaskRequestStatus { .. }
            | Self::TaskRelationKind { .. }
            | Self::DraftKind { .. }
            | Self::DraftSlug { .. }
            | Self::DraftStatus { .. }
            | Self::DraftTarget { .. }
            | Self::BoardEventKind { .. }
            | Self::CommentBlockKind { .. }
            | Self::CommentBlockPayload { .. }
            | Self::CommentAttachmentSize { .. }
            | Self::TurnCompletedFlag { .. }
            | Self::PendingForkFlag { .. }
            | Self::HistoryTruncatedFlag { .. }
            | Self::ImportedTurnCount { .. }
            | Self::DraftClearedFlag { .. }
            | Self::DraftRevision { .. }
            | Self::DraftLinkId { .. }
            | Self::ModelRoleEntryKind { .. }
            | Self::ModelRoleEntryRow
            | Self::ModelCurationFlag { .. }
            | Self::ProjectImplicitFlag { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum ManagedGitStoreError {
    RootPathImmutable { id: String },
    DuplicateWorktreePath { path: String },
    PrimaryWorktreeAlreadyExists { project_id: String },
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
            Self::PrimaryWorktreeAlreadyExists { project_id } => write!(
                formatter,
                "managed Git project {project_id} already has a primary worktree"
            ),
        }
    }
}

impl Error for ManagedGitStoreError {}

#[derive(Debug)]
pub enum CatalogStoreError {
    BlankModelId {
        harness: HarnessId,
    },
    BlankModelName {
        harness: HarnessId,
        model_id: String,
    },
    DuplicateModelId {
        harness: HarnessId,
        model_id: String,
    },
    HarnessMismatch {
        expected: HarnessId,
        actual: HarnessId,
        model_id: String,
    },
    EmptySupportedEfforts {
        harness: HarnessId,
        model_id: String,
    },
    DefaultEffortNotSupported {
        harness: HarnessId,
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
            Self::DefaultEffortNotSupported { harness, model_id } => {
                write!(
                    formatter,
                    "catalog model {harness}:{model_id} default reasoning effort is not in supported efforts"
                )
            }
        }
    }
}

impl Error for CatalogStoreError {}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NamespaceConflictError {
    pub id: NamespaceId,
    pub existing_parent_id: Option<NamespaceId>,
    pub existing_name: NamespaceSegment,
    pub declared_parent_id: Option<NamespaceId>,
    pub declared_name: NamespaceSegment,
}

struct ParentIdDisplay(Option<NamespaceId>);

impl fmt::Display for ParentIdDisplay {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(id) => write!(formatter, "parent {id}"),
            None => formatter.write_str("root"),
        }
    }
}

impl fmt::Display for NamespaceConflictError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            formatter,
            "namespace {} conflicts with stored definition ({}, '{}'): declared ({}, '{}')",
            self.id,
            ParentIdDisplay(self.existing_parent_id),
            self.existing_name,
            ParentIdDisplay(self.declared_parent_id),
            self.declared_name,
        )
    }
}

impl Error for NamespaceConflictError {}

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
    BlankTurnId {
        operation: &'static str,
    },
    ModelRoleValidation(ModelRoleValidationError),
    InvalidDraftScope,
    InvalidDraftTargetId,
    BlankDraftAttachmentId,
    DraftAttachmentIdTooLarge,
    DraftBodyTooLarge,
    DraftTitleTooLarge,
    TooManyDraftAttachments,
    TooManyDraftQuotes,
    InvalidDraftQuote,
    InvalidExpectedRevision,
    DraftPositionOverflow {
        raw: usize,
    },
    TurnEventSeqOverflow {
        operation: &'static str,
        raw: u64,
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
    TaskClaimConflict(ClaimConflict),
    TaskClaimRevoked(Box<TaskClaimRevocation>),
    TaskClaimNotOwned {
        task_id: i64,
        owner_label: String,
    },
    DraftNotFound {
        id: i64,
    },
    DraftSuperseded {
        id: i64,
        superseded_by: Option<i64>,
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
    CommentBlockPositionOverflow {
        raw: usize,
    },
    CommentAttachmentSizeOverflow {
        raw: u64,
    },
    BoardLink(BoardLinkError),
    BoardTransition(BoardTransitionError),
    BoardLedger(BoardLedgerStoreError),
    HostCommand(HostCommandStoreError),
    RandomSource {
        code: u32,
    },
    Writer(WriterError),
    Ledger(LedgerError),
    Catalog(CatalogStoreError),
    Schedule(ScheduleStoreError),
    Subagent(SubagentStoreError),
    Namespace(NamespaceTreeError),
    NamespaceConflict(NamespaceConflictError),
    CorruptNamespaceTree(NamespaceTreeError),
    Access(AccessStoreError),
}

impl fmt::Display for StoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateDirectory { path, .. } => fmt_path_err(f, "create data directory", path),
            Self::OpenDatabase { path, .. } => fmt_path_err(f, "open SQLite database", path),
            Self::ConfigurePragma { .. }
            | Self::VerifyPragma { .. }
            | Self::UnexpectedRowCount { .. }
            | Self::Migration { .. }
            | Self::Query { .. }
            | Self::InvalidSchemaVersion { .. }
            | Self::InvalidTimestamp { .. }
            | Self::InvalidCount { .. }
            | Self::BlankTurnId { .. }
            | Self::TurnEventSeqOverflow { .. }
            | Self::RandomSource { .. } => fmt_sqlite_store_error(self, f),
            Self::BeginTransaction { .. } => f.write_str("failed to start SQLite transaction"),
            Self::CommitTransaction { .. } => f.write_str("failed to commit SQLite transaction"),
            Self::ForeignKeyViolation(err) => err.fmt(f),
            Self::Clock { .. } => f.write_str("system clock is before Unix epoch"),
            Self::ModelRoleValidation(err) => err.fmt(f),
            Self::InvalidDraftScope
            | Self::InvalidDraftTargetId
            | Self::BlankDraftAttachmentId
            | Self::DraftAttachmentIdTooLarge
            | Self::DraftBodyTooLarge
            | Self::DraftTitleTooLarge
            | Self::TooManyDraftAttachments
            | Self::TooManyDraftQuotes
            | Self::InvalidDraftQuote
            | Self::InvalidExpectedRevision
            | Self::DraftPositionOverflow { .. } => fmt_draft_store_error(self, f),
            Self::Writer(_) => f.write_str("SQLite writer failed"),
            Self::Ledger(_) => f.write_str("ledger operation failed"),
            Self::DuplicateRootPath { root_path } => {
                write!(f, "a project already exists for {root_path}")
            }
            Self::ManagedGit(err) => err.fmt(f),
            Self::ProjectNotFound { id } => write!(f, "project {id} not found"),
            Self::MilestoneNotFound { id } => write!(f, "milestone M{id} not found"),
            Self::TaskNotFound { id } => write!(f, "task #{id} not found"),
            Self::TaskWriteRefused(err) => err.fmt(f),
            Self::TaskClaimConflict(err) => err.fmt(f),
            Self::TaskClaimRevoked(rev) => match &rev.new_owner_label {
                Some(new_owner) => write!(
                    f,
                    "STOP: Your claim on task #{} was revoked ({} by {new_owner}). Stop working on this task unless you re-claim it.",
                    rev.task_id,
                    rev.reason.describe()
                ),
                None => write!(
                    f,
                    "STOP: Your claim on task #{} was revoked ({}). Stop working on this task unless you re-claim it.",
                    rev.task_id,
                    rev.reason.describe()
                ),
            },
            Self::TaskClaimNotOwned {
                task_id,
                owner_label,
            } => write!(
                f,
                "task #{task_id} is currently claimed by {owner_label}, not by this session"
            ),
            Self::DraftNotFound { id } => write!(f, "draft {id} not found"),
            Self::DraftSuperseded { id, superseded_by } => {
                fmt_draft_superseded(f, *id, *superseded_by)
            }
            Self::ParentCommentNotFound { id } => {
                write!(f, "parent comment {id} not found on this task")
            }
            Self::TaskRequestNotFound { id } => write!(f, "task request {id} not found"),
            Self::TaskRequestAlreadyResolved { id } => {
                write!(f, "task request {id} is already resolved")
            }
            Self::ParentTaskNotFound { id } => {
                write!(f, "parent task #{id} not found in this project")
            }
            Self::CannotNestSelf { id } => fmt_nesting_refusal(NestingRefusal::SelfParent(*id), f),
            Self::CannotNestUnderSubtask { parent_id } => {
                fmt_nesting_refusal(NestingRefusal::UnderSubtask(*parent_id), f)
            }
            Self::CannotNestTaskWithChildren { id } => {
                fmt_nesting_refusal(NestingRefusal::HasChildren(*id), f)
            }
            Self::InvalidStoredValue(err) => err.fmt(f),
            Self::CommentBlockPositionOverflow { raw } => fmt_comment_pos_overflow(f, *raw),
            Self::CommentAttachmentSizeOverflow { raw } => fmt_comment_size_overflow(f, *raw),
            Self::BoardLink(err) => err.fmt(f),
            Self::BoardTransition(err) => err.fmt(f),
            Self::BoardLedger(err) => err.fmt(f),
            Self::HostCommand(err) => err.fmt(f),
            Self::Catalog(err) => err.fmt(f),
            Self::Schedule(err) => err.fmt(f),
            Self::Subagent(err) => err.fmt(f),
            Self::Namespace(err) => err.fmt(f),
            Self::NamespaceConflict(err) => err.fmt(f),
            Self::CorruptNamespaceTree(err) => fmt_corrupt_namespace(f, err),
            Self::Access(err) => err.fmt(f),
        }
    }
}

fn fmt_sqlite_store_error(err: &StoreError, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match err {
        StoreError::ConfigurePragma { pragma, .. } => {
            write!(f, "failed to configure SQLite pragma {pragma}")
        }
        StoreError::VerifyPragma {
            pragma,
            expected,
            actual,
        } => fmt_verify_pragma(f, pragma, expected, actual),
        StoreError::UnexpectedRowCount {
            operation,
            expected,
            actual,
        } => fmt_row_count(f, operation, *expected, *actual),
        StoreError::Migration { version, name, .. } => {
            write!(f, "failed to apply migration {version} ({name})")
        }
        StoreError::Query { operation, .. } => {
            write!(f, "failed to execute SQLite query for {operation}")
        }
        StoreError::InvalidSchemaVersion { raw } => {
            write!(f, "stored schema version {raw} is out of u32 range")
        }
        StoreError::InvalidTimestamp { raw } => {
            write!(f, "timestamp {raw} ms exceeds SQLite integer range")
        }
        StoreError::InvalidCount { operation, raw, .. } => {
            write!(f, "SQLite {operation} returned invalid count {raw}")
        }
        StoreError::BlankTurnId { operation } => {
            write!(f, "SQLite {operation} received a blank turn id")
        }
        StoreError::TurnEventSeqOverflow { operation, raw, .. } => {
            fmt_turn_seq_overflow(f, operation, *raw)
        }
        StoreError::RandomSource { code } => {
            write!(f, "OS random number generator failed (code {code})")
        }
        _ => Ok(()),
    }
}

fn fmt_draft_store_error(err: &StoreError, f: &mut fmt::Formatter<'_>) -> fmt::Result {
    match err {
        StoreError::InvalidDraftScope => {
            f.write_str("server draft scope does not match project ownership")
        }
        StoreError::InvalidDraftTargetId => f.write_str("server draft target id is invalid"),
        StoreError::BlankDraftAttachmentId => {
            f.write_str("server draft attachment id cannot be blank")
        }
        StoreError::DraftAttachmentIdTooLarge => {
            f.write_str("server draft attachment id exceeds maximum allowed size")
        }
        StoreError::DraftBodyTooLarge => {
            f.write_str("server draft body exceeds maximum allowed size")
        }
        StoreError::DraftTitleTooLarge => {
            f.write_str("server draft title exceeds maximum allowed size")
        }
        StoreError::TooManyDraftAttachments => {
            f.write_str("server draft exceeds maximum attachment count")
        }
        StoreError::TooManyDraftQuotes => f.write_str("server draft exceeds maximum quote count"),
        StoreError::InvalidDraftQuote => f.write_str("server draft quote is invalid or too large"),
        StoreError::InvalidExpectedRevision => {
            f.write_str("server draft expected revision must be non-negative")
        }
        StoreError::DraftPositionOverflow { raw } => {
            write!(f, "server draft item position {raw} exceeds SQLite range")
        }
        _ => Ok(()),
    }
}

fn fmt_draft_superseded(
    f: &mut fmt::Formatter<'_>,
    id: i64,
    superseded_by: Option<i64>,
) -> fmt::Result {
    match superseded_by {
        Some(newer_id) => write!(
            f,
            "draft {id} has been superseded by draft {newer_id} and cannot be decided"
        ),
        None => write!(f, "draft {id} has been superseded and cannot be decided"),
    }
}

fn fmt_corrupt_namespace(f: &mut fmt::Formatter<'_>, err: &NamespaceTreeError) -> fmt::Result {
    write!(f, "stored namespace tree is corrupt: {err}")
}

fn fmt_turn_seq_overflow(f: &mut fmt::Formatter<'_>, operation: &str, raw: u64) -> fmt::Result {
    write!(
        f,
        "SQLite {operation} turn event seq {raw} exceeds SQLite integer range"
    )
}

fn fmt_comment_pos_overflow(f: &mut fmt::Formatter<'_>, raw: usize) -> fmt::Result {
    write!(
        f,
        "comment block position {raw} exceeds SQLite integer range"
    )
}

fn fmt_comment_size_overflow(f: &mut fmt::Formatter<'_>, raw: u64) -> fmt::Result {
    write!(
        f,
        "comment attachment size {raw} bytes exceeds SQLite integer range"
    )
}

fn fmt_path_err(f: &mut fmt::Formatter<'_>, action: &str, path: &Path) -> fmt::Result {
    write!(f, "failed to {action} {}", path.display())
}

fn fmt_verify_pragma(
    f: &mut fmt::Formatter<'_>,
    pragma: &str,
    expected: &str,
    actual: &str,
) -> fmt::Result {
    write!(
        f,
        "SQLite pragma {pragma} returned {actual}, expected {expected}"
    )
}

fn fmt_row_count(
    f: &mut fmt::Formatter<'_>,
    operation: &str,
    expected: usize,
    actual: usize,
) -> fmt::Result {
    write!(
        f,
        "SQLite {operation} affected {actual} rows, expected {expected}"
    )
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
            Self::InvalidCount { source, .. } | Self::TurnEventSeqOverflow { source, .. } => {
                Some(source)
            }
            Self::Writer(source) => Some(source),
            Self::Ledger(source) => Some(source),
            Self::Catalog(source) => Some(source),
            Self::Schedule(source) => Some(source),
            Self::Subagent(source) => Some(source),
            Self::Namespace(source) | Self::CorruptNamespaceTree(source) => Some(source),
            Self::NamespaceConflict(source) => Some(source),
            Self::Access(source) => Some(source),
            Self::ForeignKeyViolation(source) => Some(source),
            Self::TaskWriteRefused(source) => Some(source),
            Self::TaskClaimConflict(source) => Some(source),
            Self::InvalidStoredValue(source) => Some(source),
            Self::ModelRoleValidation(source) => Some(source),
            Self::BoardLink(refusal) => refusal.source(),
            Self::BoardTransition(source) => Some(source),
            Self::BoardLedger(source) => Some(source),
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
            | Self::TaskClaimRevoked(_)
            | Self::TaskClaimNotOwned { .. }
            | Self::DraftNotFound { .. }
            | Self::DraftSuperseded { .. }
            | Self::ParentCommentNotFound { .. }
            | Self::TaskRequestNotFound { .. }
            | Self::TaskRequestAlreadyResolved { .. }
            | Self::ParentTaskNotFound { .. }
            | Self::CannotNestSelf { .. }
            | Self::CannotNestUnderSubtask { .. }
            | Self::CannotNestTaskWithChildren { .. }
            | Self::RandomSource { .. }
            | Self::CommentBlockPositionOverflow { .. }
            | Self::CommentAttachmentSizeOverflow { .. }
            | Self::BlankTurnId { .. }
            | Self::InvalidDraftScope
            | Self::InvalidDraftTargetId
            | Self::BlankDraftAttachmentId
            | Self::DraftAttachmentIdTooLarge
            | Self::DraftBodyTooLarge
            | Self::DraftTitleTooLarge
            | Self::TooManyDraftAttachments
            | Self::TooManyDraftQuotes
            | Self::InvalidDraftQuote
            | Self::InvalidExpectedRevision
            | Self::DraftPositionOverflow { .. } => None,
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

impl From<BoardTransitionError> for StoreError {
    fn from(error: BoardTransitionError) -> Self {
        Self::BoardTransition(error)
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

impl From<ScheduleStoreError> for StoreError {
    fn from(error: ScheduleStoreError) -> Self {
        Self::Schedule(error)
    }
}

impl From<SubagentStoreError> for StoreError {
    fn from(error: SubagentStoreError) -> Self {
        Self::Subagent(error)
    }
}

impl From<NamespaceConflictError> for StoreError {
    fn from(error: NamespaceConflictError) -> Self {
        Self::NamespaceConflict(error)
    }
}

impl From<AccessStoreError> for StoreError {
    fn from(error: AccessStoreError) -> Self {
        Self::Access(error)
    }
}

impl From<ModelRoleValidationError> for StoreError {
    fn from(error: ModelRoleValidationError) -> Self {
        Self::ModelRoleValidation(error)
    }
}

impl From<BoardLedgerStoreError> for StoreError {
    fn from(error: BoardLedgerStoreError) -> Self {
        Self::BoardLedger(error)
    }
}
