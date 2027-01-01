// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;

#[derive(Debug)]
pub enum StageEvidenceError {
    EmptyReference,
    NotLocalPath,
    InvalidProjectDir,
    InvalidPath,
    OutsideRoot,
    Symlink,
    NotRegular,
    NotFound,
    TooLarge,
    ReadIo(io::Error),
    WriteIo(io::Error),
}

impl fmt::Display for StageEvidenceError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyReference => formatter.write_str("Evidence file reference is empty."),
            Self::NotLocalPath => formatter.write_str("Evidence reference is not a local path."),
            Self::InvalidProjectDir => {
                formatter.write_str("Invalid project directory for evidence storage.")
            }
            Self::InvalidPath => formatter.write_str("Evidence file path is invalid."),
            Self::OutsideRoot => {
                formatter.write_str("Evidence file is outside the authorized workspace.")
            }
            Self::Symlink => formatter.write_str("Evidence file cannot be a symbolic link."),
            Self::NotRegular => {
                formatter.write_str("Evidence file path must point to a regular file.")
            }
            Self::NotFound => formatter.write_str("Evidence file not found."),
            Self::TooLarge => formatter.write_str("Evidence file exceeds the 16 MiB size limit."),
            Self::ReadIo(_) => formatter.write_str("Failed to read evidence file."),
            Self::WriteIo(_) => formatter.write_str("Failed to store evidence file."),
        }
    }
}

impl Error for StageEvidenceError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadIo(err) | Self::WriteIo(err) => Some(err),
            Self::EmptyReference
            | Self::NotLocalPath
            | Self::InvalidProjectDir
            | Self::InvalidPath
            | Self::OutsideRoot
            | Self::Symlink
            | Self::NotRegular
            | Self::NotFound
            | Self::TooLarge => None,
        }
    }
}

#[derive(Debug)]
pub enum OpenEvidenceContentError {
    InvalidProjectDir,
    InvalidEvidenceId,
    NotFound,
    Symlink,
    OutsideRoot,
    NotRegular,
    InvalidMetadata,
    PermissionDenied(io::Error),
    Io(io::Error),
}

impl fmt::Display for OpenEvidenceContentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectDir => {
                formatter.write_str("Invalid project directory for evidence storage.")
            }
            Self::InvalidEvidenceId => formatter.write_str("Invalid evidence identifier."),
            Self::NotFound => formatter.write_str("Evidence file not found."),
            Self::Symlink => formatter.write_str("Evidence file cannot be a symbolic link."),
            Self::OutsideRoot => {
                formatter.write_str("Evidence file is outside the managed evidence directory.")
            }
            Self::NotRegular => formatter.write_str("Evidence path is not a regular file."),
            Self::InvalidMetadata => formatter.write_str("Evidence metadata is invalid."),
            Self::PermissionDenied(_) => formatter.write_str("Evidence file cannot be read."),
            Self::Io(_) => formatter.write_str("Failed to read evidence file."),
        }
    }
}

impl Error for OpenEvidenceContentError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PermissionDenied(err) | Self::Io(err) => Some(err),
            Self::InvalidProjectDir
            | Self::InvalidEvidenceId
            | Self::NotFound
            | Self::Symlink
            | Self::OutsideRoot
            | Self::NotRegular
            | Self::InvalidMetadata => None,
        }
    }
}
