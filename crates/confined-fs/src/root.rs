// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};

use crate::confined::{ConfinedOpenError, open_confined_regular_file};

#[derive(Debug)]
pub enum ConfinedPathError {
    NotFound,
    PermissionDenied(io::Error),
    NotDirectory,
    NotRegular,
    OutsideRoot,
    Symlink,
    Io(io::Error),
}

impl fmt::Display for ConfinedPathError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotFound => formatter.write_str("path not found"),
            Self::PermissionDenied(err) => write!(formatter, "permission denied: {err}"),
            Self::NotDirectory => formatter.write_str("path is not a directory"),
            Self::NotRegular => formatter.write_str("path is not a regular file"),
            Self::OutsideRoot => formatter.write_str("path resolves outside the confined root"),
            Self::Symlink => formatter.write_str("path is a symbolic link"),
            Self::Io(err) => err.fmt(formatter),
        }
    }
}

impl Error for ConfinedPathError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PermissionDenied(err) | Self::Io(err) => Some(err),
            Self::NotFound
            | Self::NotDirectory
            | Self::NotRegular
            | Self::OutsideRoot
            | Self::Symlink => None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ConfinedRoot {
    path: PathBuf,
}

impl ConfinedRoot {
    pub fn open(path: &Path) -> Result<Self, ConfinedPathError> {
        let path = resolve_existing_dir(path)?;
        Ok(Self { path })
    }

    pub fn open_nofollow(path: &Path) -> Result<Self, ConfinedPathError> {
        let trimmed = trim_trailing_slashes(path);
        let link_meta = fs::symlink_metadata(trimmed).map_err(map_path_io_error)?;
        if link_meta.file_type().is_symlink() {
            return Err(ConfinedPathError::Symlink);
        }
        if !link_meta.is_dir() {
            return Err(ConfinedPathError::NotDirectory);
        }
        Self::open(trimmed)
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.path
    }

    pub fn resolve_existing_within(&self, candidate: &Path) -> Result<PathBuf, ConfinedPathError> {
        let joined = self.path.join(candidate);
        let resolved = resolve_existing_path(&joined).map_err(map_path_io_error)?;
        if !resolved.starts_with(&self.path) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        Ok(resolved)
    }

    pub fn contains_path(&self, candidate: &Path) -> Result<bool, ConfinedPathError> {
        match self.resolve_existing_within(candidate) {
            Ok(_) => Ok(true),
            Err(ConfinedPathError::OutsideRoot) => Ok(false),
            Err(err) => Err(err),
        }
    }

    pub fn resolve_dir_within(&self, candidate: &Path) -> Result<PathBuf, ConfinedPathError> {
        let resolved = self.resolve_existing_within(candidate)?;
        let metadata = fs::metadata(&resolved).map_err(map_path_io_error)?;
        if !metadata.is_dir() {
            return Err(ConfinedPathError::NotDirectory);
        }
        Ok(resolved)
    }

    pub fn resolve_dir_nofollow(&self, candidate: &Path) -> Result<PathBuf, ConfinedPathError> {
        let joined = self.path.join(candidate);
        let trimmed = trim_trailing_slashes(&joined);
        let link_meta = fs::symlink_metadata(trimmed).map_err(map_path_io_error)?;
        if link_meta.file_type().is_symlink() {
            return Err(ConfinedPathError::Symlink);
        }
        if !link_meta.is_dir() {
            return Err(ConfinedPathError::NotDirectory);
        }
        self.resolve_dir_within(trimmed)
    }

    pub fn resolve_regular_file(&self, candidate: &Path) -> Result<PathBuf, ConfinedPathError> {
        let resolved = self.resolve_existing_within(candidate)?;
        let metadata = fs::metadata(&resolved).map_err(map_path_io_error)?;
        if !metadata.is_file() {
            return Err(ConfinedPathError::NotRegular);
        }
        Ok(resolved)
    }

    pub fn resolve_regular_file_nofollow(
        &self,
        candidate: &Path,
    ) -> Result<PathBuf, ConfinedPathError> {
        let joined = self.path.join(candidate);
        let trimmed = trim_trailing_slashes(&joined);
        let link_meta = fs::symlink_metadata(trimmed).map_err(map_path_io_error)?;
        if link_meta.file_type().is_symlink() {
            return Err(ConfinedPathError::Symlink);
        }
        let resolved = self.resolve_existing_within(trimmed)?;
        let metadata = fs::metadata(&resolved).map_err(map_path_io_error)?;
        if !metadata.is_file() {
            return Err(ConfinedPathError::NotRegular);
        }
        Ok(resolved)
    }

    pub fn open_regular_file_within(&self, relative: &Path) -> Result<File, ConfinedOpenError> {
        open_confined_regular_file(&self.path, relative)
    }

    #[must_use]
    pub fn contains_or_overlaps(&self, other: &Path) -> bool {
        let resolved_other = resolve_existing_path(other)
            .ok()
            .or_else(|| resolve_with_existing_parent(other))
            .unwrap_or_else(|| other.to_path_buf());
        self.path.starts_with(&resolved_other) || resolved_other.starts_with(&self.path)
    }
}

pub fn resolve_existing_path(path: &Path) -> Result<PathBuf, io::Error> {
    fs::canonicalize(path)
}

#[must_use]
pub fn resolve_or_keep(path: PathBuf) -> PathBuf {
    resolve_existing_path(&path).unwrap_or(path)
}

pub fn resolve_existing_dir(path: &Path) -> Result<PathBuf, ConfinedPathError> {
    let resolved = resolve_existing_path(path).map_err(map_path_io_error)?;
    let metadata = fs::metadata(&resolved).map_err(map_path_io_error)?;
    if !metadata.is_dir() {
        return Err(ConfinedPathError::NotDirectory);
    }
    Ok(resolved)
}

pub fn resolve_existing_regular_file(path: &Path) -> Result<PathBuf, ConfinedPathError> {
    let resolved = resolve_existing_path(path).map_err(map_path_io_error)?;
    let metadata = fs::metadata(&resolved).map_err(map_path_io_error)?;
    if !metadata.is_file() {
        return Err(ConfinedPathError::NotRegular);
    }
    Ok(resolved)
}

#[must_use]
pub fn resolve_with_existing_parent(path: &Path) -> Option<PathBuf> {
    let file_name = path.file_name()?;
    let parent = path.parent()?;
    let resolved_parent = if parent.as_os_str().is_empty() {
        resolve_existing_path(Path::new(".")).ok()?
    } else {
        resolve_existing_path(parent).ok()?
    };
    Some(resolved_parent.join(file_name))
}

#[must_use]
pub fn paths_equivalent(left: &Path, right: &Path) -> bool {
    if left.as_os_str().is_empty() || right.as_os_str().is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let Ok(left_resolved) = resolve_existing_path(left) else {
        return false;
    };
    paths_equivalent_with_resolved(left, Some(&left_resolved), right)
}

#[must_use]
pub fn paths_equivalent_with_resolved(
    left: &Path,
    left_resolved: Option<&Path>,
    right: &Path,
) -> bool {
    if left.as_os_str().is_empty() || right.as_os_str().is_empty() {
        return false;
    }
    if left == right {
        return true;
    }
    let Some(left_canon) = left_resolved else {
        return false;
    };
    resolve_existing_path(right).is_ok_and(|right_canon| left_canon == right_canon.as_path())
}

fn trim_trailing_slashes(path: &Path) -> &Path {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    Path::new(OsStr::from_bytes(&bytes[..end]))
}

fn map_path_io_error(err: io::Error) -> ConfinedPathError {
    match err.kind() {
        io::ErrorKind::NotFound => ConfinedPathError::NotFound,
        io::ErrorKind::PermissionDenied => ConfinedPathError::PermissionDenied(err),
        io::ErrorKind::NotADirectory => ConfinedPathError::NotDirectory,
        _ => ConfinedPathError::Io(err),
    }
}
