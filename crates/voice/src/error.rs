// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task::JoinError;

#[derive(Debug)]
pub enum ModelStoreError {
    CreateModelsDir {
        path: PathBuf,
        source: io::Error,
    },
    RemoveStalePath {
        path: PathBuf,
        source: io::Error,
    },
    Request(Box<ureq::Error>),
    ReadBody(io::Error),
    WriteArchive {
        path: PathBuf,
        source: io::Error,
    },
    SizeMismatch {
        expected: u64,
        actual: u64,
    },
    DigestMismatch {
        expected: &'static str,
        actual: String,
    },
    ReadArchive {
        path: PathBuf,
        source: io::Error,
    },
    UnsafeArchiveEntry {
        entry: PathBuf,
        reason: UnsafeEntryReason,
    },
    DuplicateArchiveEntry {
        file_name: &'static str,
    },
    WriteModelFile {
        path: PathBuf,
        source: io::Error,
    },
    MissingModelFile {
        path: PathBuf,
    },
    InspectModelFile {
        path: PathBuf,
        source: io::Error,
    },
    EmptyModelFile {
        path: PathBuf,
    },
    WriteChecksums {
        path: PathBuf,
        source: io::Error,
    },
    MissingChecksums {
        path: PathBuf,
    },
    ReadChecksums {
        path: PathBuf,
        source: io::Error,
    },
    MalformedChecksums {
        path: PathBuf,
    },
    ReadModelFile {
        path: PathBuf,
        source: io::Error,
    },
    ChecksumMismatch {
        path: PathBuf,
    },
    InstallModelDir {
        path: PathBuf,
        source: io::Error,
    },
    RemoveModelDir {
        path: PathBuf,
        source: io::Error,
    },
    Cancelled,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UnsafeEntryReason {
    Link,
    EscapesArchiveRoot,
    NotRegularFile,
}

impl fmt::Display for UnsafeEntryReason {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Link => "links are not allowed",
            Self::EscapesArchiveRoot => "path leaves the archive root",
            Self::NotRegularFile => "model file is not a regular file",
        })
    }
}

impl fmt::Display for ModelStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateModelsDir { path, .. } => {
                write!(
                    formatter,
                    "failed to create model directory {}",
                    path.display()
                )
            }
            Self::RemoveStalePath { path, .. } => {
                write!(formatter, "failed to remove leftover {}", path.display())
            }
            Self::Request(_) => formatter.write_str("speech model download request failed"),
            Self::ReadBody(_) => formatter.write_str("speech model download was interrupted"),
            Self::WriteArchive { path, .. } => {
                write!(formatter, "failed to write download to {}", path.display())
            }
            Self::SizeMismatch { expected, actual } => write!(
                formatter,
                "speech model download has {actual} bytes instead of {expected}"
            ),
            Self::DigestMismatch { expected, actual } => write!(
                formatter,
                "speech model download has SHA-256 {actual} instead of {expected}"
            ),
            Self::ReadArchive { path, .. } => {
                write!(formatter, "failed to read model archive {}", path.display())
            }
            Self::UnsafeArchiveEntry { entry, reason } => write!(
                formatter,
                "model archive entry {} rejected: {reason}",
                entry.display()
            ),
            Self::DuplicateArchiveEntry { file_name } => {
                write!(
                    formatter,
                    "model archive contains {file_name} more than once"
                )
            }
            Self::WriteModelFile { path, .. } => {
                write!(formatter, "failed to write model file {}", path.display())
            }
            Self::MissingModelFile { path } => {
                write!(formatter, "model file {} is missing", path.display())
            }
            Self::InspectModelFile { path, .. } => {
                write!(formatter, "failed to inspect model file {}", path.display())
            }
            Self::EmptyModelFile { path } => {
                write!(formatter, "model file {} is empty", path.display())
            }
            Self::WriteChecksums { path, .. } => {
                write!(
                    formatter,
                    "failed to write model checksums {}",
                    path.display()
                )
            }
            Self::MissingChecksums { path } => {
                write!(formatter, "model checksums {} are missing", path.display())
            }
            Self::ReadChecksums { path, .. } => {
                write!(
                    formatter,
                    "failed to read model checksums {}",
                    path.display()
                )
            }
            Self::MalformedChecksums { path } => write!(
                formatter,
                "model checksums {} do not list every model file",
                path.display()
            ),
            Self::ReadModelFile { path, .. } => {
                write!(formatter, "failed to read model file {}", path.display())
            }
            Self::ChecksumMismatch { path } => write!(
                formatter,
                "model file {} does not match its recorded SHA-256",
                path.display()
            ),
            Self::InstallModelDir { path, .. } => {
                write!(formatter, "failed to install model into {}", path.display())
            }
            Self::RemoveModelDir { path, .. } => {
                write!(
                    formatter,
                    "failed to remove model directory {}",
                    path.display()
                )
            }
            Self::Cancelled => formatter.write_str("speech model download was cancelled"),
        }
    }
}

impl Error for ModelStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Request(source) => Some(source.as_ref()),
            Self::ReadBody(source)
            | Self::CreateModelsDir { source, .. }
            | Self::RemoveStalePath { source, .. }
            | Self::WriteArchive { source, .. }
            | Self::ReadArchive { source, .. }
            | Self::WriteModelFile { source, .. }
            | Self::InspectModelFile { source, .. }
            | Self::WriteChecksums { source, .. }
            | Self::ReadChecksums { source, .. }
            | Self::ReadModelFile { source, .. }
            | Self::InstallModelDir { source, .. }
            | Self::RemoveModelDir { source, .. } => Some(source),
            Self::SizeMismatch { .. }
            | Self::DigestMismatch { .. }
            | Self::UnsafeArchiveEntry { .. }
            | Self::DuplicateArchiveEntry { .. }
            | Self::MissingModelFile { .. }
            | Self::EmptyModelFile { .. }
            | Self::MissingChecksums { .. }
            | Self::MalformedChecksums { .. }
            | Self::ChecksumMismatch { .. }
            | Self::Cancelled => None,
        }
    }
}

#[derive(Debug)]
pub enum VoiceError {
    ModelInstall(Arc<ModelStoreError>),
    DownloadInterrupted(watch::error::RecvError),
    ModelPathNotUtf8 {
        path: PathBuf,
    },
    LoadTask(JoinError),
    /// The recognizer refused the model and the files no longer match their checksums. They were
    /// removed, so the next try downloads them again.
    ModelCorrupt(ModelStoreError),
    RemoveCorruptModel(ModelStoreError),
    /// The recognizer refused the model although every file matches its checksum, so the files
    /// stay installed.
    RecognizerInitFailed,
    VerifyModel(ModelStoreError),
    SessionEnded,
    SessionTask(JoinError),
}

impl fmt::Display for VoiceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ModelInstall(_) => formatter.write_str("speech model setup failed"),
            Self::DownloadInterrupted(_) => {
                formatter.write_str("speech model download stopped unexpectedly")
            }
            Self::ModelPathNotUtf8 { path } => write!(
                formatter,
                "speech model path {} is not valid UTF-8",
                path.display()
            ),
            Self::LoadTask(_) => formatter.write_str("speech model loading stopped unexpectedly"),
            Self::ModelCorrupt(_) => formatter.write_str(
                "speech model files were corrupted and have been removed; they download again on the next try",
            ),
            Self::RemoveCorruptModel(_) => {
                formatter.write_str("corrupted speech model files could not be removed")
            }
            Self::RecognizerInitFailed => formatter.write_str(
                "speech recognizer failed to start although the model files are intact",
            ),
            Self::VerifyModel(_) => formatter.write_str(
                "speech model files could not be checked after the recognizer refused them",
            ),
            Self::SessionEnded => formatter.write_str("dictation session already ended"),
            Self::SessionTask(_) => formatter.write_str("dictation session stopped unexpectedly"),
        }
    }
}

impl Error for VoiceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ModelInstall(source) => Some(source.as_ref()),
            Self::DownloadInterrupted(source) => Some(source),
            Self::LoadTask(source) | Self::SessionTask(source) => Some(source),
            Self::ModelCorrupt(source)
            | Self::RemoveCorruptModel(source)
            | Self::VerifyModel(source) => Some(source),
            Self::ModelPathNotUtf8 { .. } | Self::RecognizerInitFailed | Self::SessionEnded => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AudioRejected {
    QueueFull,
    SessionEnded,
}

impl fmt::Display for AudioRejected {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::QueueFull => "dictation audio queue is full",
            Self::SessionEnded => "dictation session already ended",
        })
    }
}

impl Error for AudioRejected {}
