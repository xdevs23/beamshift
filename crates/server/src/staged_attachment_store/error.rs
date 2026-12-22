// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;

use beamshift_confined_fs::{ConfinedFileMoveError, ConfinedPathError};

use crate::local_attachments::StreamFileError;

#[derive(Debug)]
pub enum StagedAttachmentOpenError {
    PrepareDirectory {
        path: PathBuf,
        source: ConfinedPathError,
    },
    OpenRoot {
        path: PathBuf,
        source: ConfinedPathError,
    },
}

impl fmt::Display for StagedAttachmentOpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrepareDirectory { path, .. } => write!(
                formatter,
                "failed to prepare attachment directory {}",
                path.display()
            ),
            Self::OpenRoot { path, .. } => write!(
                formatter,
                "failed to open confined attachment root {}",
                path.display()
            ),
        }
    }
}

impl Error for StagedAttachmentOpenError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PrepareDirectory { source, .. } | Self::OpenRoot { source, .. } => Some(source),
        }
    }
}

#[derive(Debug)]
pub enum StagedAttachmentStoreError {
    InvalidProjectId,
    Confined(ConfinedPathError),
    CreateFile { path: PathBuf, source: io::Error },
    ReceiveBody { source: axum::Error },
    WriteFile { path: PathBuf, source: io::Error },
    SerializeMetadata { source: serde_json::Error },
    MoveIntoPlace { path: PathBuf, source: io::Error },
}

impl StagedAttachmentStoreError {
    pub(super) fn from_stream(err: StreamFileError) -> Self {
        match err {
            StreamFileError::CreateFile { path, source } => Self::CreateFile { path, source },
            StreamFileError::ReceiveBody { source } => Self::ReceiveBody { source },
            StreamFileError::WriteFile { path, source } => Self::WriteFile { path, source },
            StreamFileError::MoveIntoPlace { path, source } => Self::MoveIntoPlace { path, source },
        }
    }
}

impl fmt::Display for StagedAttachmentStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::Confined(err) => write!(formatter, "confined attachment path error: {err}"),
            Self::CreateFile { path, .. } => {
                write!(formatter, "failed to create upload file {}", path.display())
            }
            Self::ReceiveBody { .. } => formatter.write_str("upload body ended with an error"),
            Self::WriteFile { path, .. } => {
                write!(formatter, "failed to write upload file {}", path.display())
            }
            Self::SerializeMetadata { .. } => {
                formatter.write_str("failed to serialize staged attachment metadata")
            }
            Self::MoveIntoPlace { path, .. } => write!(
                formatter,
                "failed to move finished upload to {}",
                path.display()
            ),
        }
    }
}

impl Error for StagedAttachmentStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidProjectId => None,
            Self::Confined(err) => Some(err),
            Self::CreateFile { source, .. }
            | Self::WriteFile { source, .. }
            | Self::MoveIntoPlace { source, .. } => Some(source),
            Self::ReceiveBody { source } => Some(source),
            Self::SerializeMetadata { source } => Some(source),
        }
    }
}

#[derive(Debug)]
pub enum StagedAttachmentDeleteError {
    InvalidProjectId,
    InvalidAttachmentId,
    Confined(ConfinedPathError),
}

impl fmt::Display for StagedAttachmentDeleteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::InvalidAttachmentId => formatter.write_str("invalid attachment identifier"),
            Self::Confined(err) => write!(formatter, "confined attachment path error: {err}"),
        }
    }
}

impl Error for StagedAttachmentDeleteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidProjectId | Self::InvalidAttachmentId => None,
            Self::Confined(err) => Some(err),
        }
    }
}

#[derive(Debug)]
pub enum StagedAttachmentResolveError {
    InvalidProjectId,
    InvalidAttachmentId {
        id: String,
    },
    DuplicateAttachmentId {
        id: String,
    },
    AttachmentNotFound {
        id: String,
    },
    UnexpectedDirectoryState {
        id: String,
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Confined {
        id: String,
        source: ConfinedPathError,
    },
}

impl fmt::Display for StagedAttachmentResolveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::InvalidAttachmentId { id } => {
                write!(formatter, "invalid attachment identifier {id}")
            }
            Self::DuplicateAttachmentId { id } => {
                write!(formatter, "duplicate attachment identifier {id}")
            }
            Self::AttachmentNotFound { id } => write!(formatter, "attachment {id} not found"),
            Self::UnexpectedDirectoryState { id, path } => write!(
                formatter,
                "unexpected staging directory state for attachment {id} at {}",
                path.display()
            ),
            Self::Io { path, .. } => write!(
                formatter,
                "failed to read attachment directory {}",
                path.display()
            ),
            Self::Confined { id, .. } => {
                write!(formatter, "attachment {id} failed confinement check")
            }
        }
    }
}

impl Error for StagedAttachmentResolveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Confined { source, .. } => Some(source),
            Self::InvalidProjectId
            | Self::InvalidAttachmentId { .. }
            | Self::DuplicateAttachmentId { .. }
            | Self::AttachmentNotFound { .. }
            | Self::UnexpectedDirectoryState { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum StagedAttachmentMaterializeError {
    Confined {
        path: PathBuf,
        source: ConfinedPathError,
    },
    MoveFile {
        source_path: PathBuf,
        dest_path: PathBuf,
        source: ConfinedFileMoveError,
    },
    InspectFile {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for StagedAttachmentMaterializeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Confined { path, .. } => write!(
                formatter,
                "attachment directory {} failed confinement check",
                path.display()
            ),
            Self::MoveFile {
                source_path,
                dest_path,
                ..
            } => write!(
                formatter,
                "failed to materialize attachment from {} to {}",
                source_path.display(),
                dest_path.display()
            ),
            Self::InspectFile { path, .. } => write!(
                formatter,
                "failed to inspect materialized attachment {}",
                path.display()
            ),
        }
    }
}

impl Error for StagedAttachmentMaterializeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Confined { source, .. } => Some(source),
            Self::MoveFile { source, .. } => Some(source),
            Self::InspectFile { source, .. } => Some(source),
        }
    }
}
