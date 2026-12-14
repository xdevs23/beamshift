// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::fs::{self, OpenOptions};
use std::io;
#[cfg(target_os = "linux")]
use std::os::fd::AsRawFd;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;

use nix::fcntl::OFlag;

#[derive(Debug)]
pub enum OpenRegularFileError {
    NotFound,
    NotRegular,
    PermissionDenied(io::Error),
    Io(io::Error),
}

impl OpenRegularFileError {
    fn from_path_io(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::NotFound | io::ErrorKind::NotADirectory => Self::NotFound,
            io::ErrorKind::PermissionDenied => Self::PermissionDenied(err),
            _ => Self::Io(err),
        }
    }

    #[cfg(target_os = "linux")]
    fn from_reopen_io(err: io::Error) -> Self {
        match err.kind() {
            io::ErrorKind::PermissionDenied => Self::PermissionDenied(err),
            _ => Self::Io(err),
        }
    }
}

impl fmt::Display for OpenRegularFileError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("file not found"),
            Self::NotRegular => formatter.write_str("path is not a regular file"),
            Self::PermissionDenied(err) => write!(formatter, "permission denied: {err}"),
            Self::Io(err) => write!(formatter, "failed to open file: {err}"),
        }
    }
}

impl std::error::Error for OpenRegularFileError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotFound | Self::NotRegular => None,
            Self::PermissionDenied(err) | Self::Io(err) => Some(err),
        }
    }
}

#[cfg(target_os = "linux")]
pub fn open_regular_file(
    path: &Path,
    nofollow: bool,
) -> Result<(fs::File, fs::Metadata), OpenRegularFileError> {
    let mut flags = OFlag::O_PATH;
    if nofollow {
        flags |= OFlag::O_NOFOLLOW;
    }
    let path_fd = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path)
        .map_err(OpenRegularFileError::from_path_io)?;
    let path_meta = path_fd.metadata().map_err(OpenRegularFileError::Io)?;
    if !path_meta.is_file() {
        return Err(OpenRegularFileError::NotRegular);
    }

    let proc_fd_path = format!("/proc/self/fd/{}", path_fd.as_raw_fd());
    let file = OpenOptions::new()
        .read(true)
        .open(proc_fd_path)
        .map_err(OpenRegularFileError::from_reopen_io)?;
    drop(path_fd);

    let meta = file.metadata().map_err(OpenRegularFileError::Io)?;
    Ok((file, meta))
}

#[cfg(not(target_os = "linux"))]
pub fn open_regular_file(
    path: &Path,
    nofollow: bool,
) -> Result<(fs::File, fs::Metadata), OpenRegularFileError> {
    let pre_meta = if nofollow {
        fs::symlink_metadata(path)
    } else {
        fs::metadata(path)
    }
    .map_err(OpenRegularFileError::from_path_io)?;
    if !pre_meta.is_file() {
        return Err(OpenRegularFileError::NotRegular);
    }

    let mut flags = OFlag::O_NONBLOCK | OFlag::O_NOCTTY;
    if nofollow {
        flags |= OFlag::O_NOFOLLOW;
    }
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags.bits())
        .open(path)
        .map_err(OpenRegularFileError::from_path_io)?;

    let meta = file.metadata().map_err(OpenRegularFileError::Io)?;
    if !meta.is_file() {
        return Err(OpenRegularFileError::NotRegular);
    }
    Ok((file, meta))
}
