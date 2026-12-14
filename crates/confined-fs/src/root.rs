// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs::{self, File, Metadata};
use std::io;
use std::os::unix::ffi::OsStrExt;
use std::path::{Component, Path, PathBuf};

use nix::fcntl::OFlag;
use nix::sys::stat::{SFlag, fstat};

use crate::confined::{
    ConfinedOpenError, WalkNofollowError, has_trailing_slash, open_confined_regular_file,
    open_guarded, proc_fd_path, walk_confined_relative_nofollow,
};
use crate::dir::ConfinedDir;

#[derive(Debug)]
pub enum ConfinedPathError {
    NotFound,
    PermissionDenied(io::Error),
    NotDirectory(PathBuf),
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
            Self::NotDirectory(path) => {
                write!(formatter, "path is not a directory: {}", path.display())
            }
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
            | Self::NotDirectory(_)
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
        let resolved = resolve_existing_path(path).map_err(map_path_io_error)?;
        let metadata = fs::metadata(&resolved).map_err(map_path_io_error)?;
        if !metadata.is_dir() {
            return Err(ConfinedPathError::NotDirectory(resolved));
        }
        Ok(Self { path: resolved })
    }

    pub fn open_nofollow(path: &Path) -> Result<Self, ConfinedPathError> {
        let trimmed = trim_trailing_slashes(path);
        let fd = open_guarded(
            trimmed,
            OFlag::O_PATH | OFlag::O_NOFOLLOW | OFlag::O_CLOEXEC,
        )
        .map_err(|errno| map_path_io_error(io::Error::from(errno)))?;
        let stat = fstat(fd.raw()).map_err(|errno| map_path_io_error(io::Error::from(errno)))?;
        let file_type = stat.st_mode & SFlag::S_IFMT.bits();
        if file_type == SFlag::S_IFLNK.bits() {
            return Err(ConfinedPathError::Symlink);
        }
        let resolved = fs::read_link(proc_fd_path(fd.raw())).map_err(map_path_io_error)?;
        if file_type != SFlag::S_IFDIR.bits() {
            return Err(ConfinedPathError::NotDirectory(resolved));
        }
        Ok(Self { path: resolved })
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn into_path_buf(self) -> PathBuf {
        self.path
    }

    pub fn resolve_dir_within(&self, relative: &Path) -> Result<PathBuf, ConfinedPathError> {
        let resolved = self.resolve_existing_relative(relative)?;
        let metadata = fs::metadata(&resolved).map_err(map_path_io_error)?;
        if !metadata.is_dir() {
            return Err(ConfinedPathError::NotDirectory(resolved));
        }
        Ok(resolved)
    }

    pub fn open_dir_handle(&self) -> Result<ConfinedDir, ConfinedPathError> {
        ConfinedDir::open_nofollow(&self.path)
    }

    pub fn open_dir_handle_nofollow(
        &self,
        relative: &Path,
    ) -> Result<ConfinedDir, ConfinedPathError> {
        let (leaf_fd, _) =
            walk_confined_relative_nofollow(&self.path, relative).map_err(map_walk_error)?;
        let dir = ConfinedDir::from_verified_path_fd(&leaf_fd)?;
        if !dir.as_path().starts_with(&self.path) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        Ok(dir)
    }

    pub fn resolve_dir_nofollow(&self, relative: &Path) -> Result<PathBuf, ConfinedPathError> {
        let (leaf_fd, stat) =
            walk_confined_relative_nofollow(&self.path, relative).map_err(map_walk_error)?;
        let resolved = fs::read_link(proc_fd_path(leaf_fd.raw())).map_err(map_path_io_error)?;
        let file_type = stat.st_mode & SFlag::S_IFMT.bits();
        if file_type != SFlag::S_IFDIR.bits() {
            return Err(ConfinedPathError::NotDirectory(resolved));
        }
        if !resolved.starts_with(&self.path) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        Ok(resolved)
    }

    pub fn resolve_regular_file(&self, relative: &Path) -> Result<PathBuf, ConfinedPathError> {
        let resolved = self.resolve_existing_relative(relative)?;
        if has_trailing_slash(relative) {
            return Err(ConfinedPathError::NotRegular);
        }
        let metadata = fs::metadata(&resolved).map_err(map_path_io_error)?;
        if !metadata.is_file() {
            return Err(ConfinedPathError::NotRegular);
        }
        Ok(resolved)
    }

    pub fn resolve_regular_file_nofollow(
        &self,
        relative: &Path,
    ) -> Result<PathBuf, ConfinedPathError> {
        let trailing_slash = has_trailing_slash(relative);
        let (leaf_fd, stat) =
            walk_confined_relative_nofollow(&self.path, relative).map_err(map_walk_error)?;
        let file_type = stat.st_mode & SFlag::S_IFMT.bits();
        if trailing_slash || file_type != SFlag::S_IFREG.bits() {
            return Err(ConfinedPathError::NotRegular);
        }
        let resolved = fs::read_link(proc_fd_path(leaf_fd.raw())).map_err(map_path_io_error)?;
        if !resolved.starts_with(&self.path) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        Ok(resolved)
    }

    pub fn open_regular_file_within(
        &self,
        relative: &Path,
    ) -> Result<(File, Metadata), ConfinedOpenError> {
        open_confined_regular_file(&self.path, relative)
    }

    pub fn resolve_existing_absolute(&self, absolute: &Path) -> Result<PathBuf, ConfinedPathError> {
        if !absolute.is_absolute() {
            return Err(ConfinedPathError::OutsideRoot);
        }
        let resolved = resolve_existing_path(absolute).map_err(map_path_io_error)?;
        if !resolved.starts_with(&self.path) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        Ok(resolved)
    }

    pub fn resolve_existing_absolute_dir(
        &self,
        absolute: &Path,
    ) -> Result<PathBuf, ConfinedPathError> {
        let resolved = self.resolve_existing_absolute(absolute)?;
        let metadata = fs::metadata(&resolved).map_err(map_path_io_error)?;
        if !metadata.is_dir() {
            return Err(ConfinedPathError::NotDirectory(resolved));
        }
        Ok(resolved)
    }

    pub fn resolve_absolute_dir_nofollow(
        &self,
        absolute: &Path,
    ) -> Result<PathBuf, ConfinedPathError> {
        if !absolute.is_absolute() {
            return Err(ConfinedPathError::OutsideRoot);
        }
        if let Some(relative) = self.relative_path_of_absolute(absolute) {
            if relative.as_os_str().is_empty() {
                return Self::open_nofollow(absolute).map(Self::into_path_buf);
            }
            return self.resolve_dir_nofollow(&relative);
        }
        Self::open_nofollow(absolute).and(Err(ConfinedPathError::OutsideRoot))
    }

    #[must_use]
    pub fn relative_path_of_absolute(&self, absolute: &Path) -> Option<PathBuf> {
        if !absolute.is_absolute() {
            return None;
        }
        if let Ok(stripped) = absolute.strip_prefix(&self.path) {
            return Some(preserve_trailing_slash(absolute, stripped));
        }
        let ancestors: Vec<&Path> = absolute.ancestors().collect();
        for ancestor in ancestors.into_iter().rev() {
            if resolve_existing_path(ancestor).ok().as_deref() == Some(self.path.as_path())
                && let Ok(stripped) = absolute.strip_prefix(ancestor)
            {
                return Some(preserve_trailing_slash(absolute, stripped));
            }
        }
        None
    }

    #[must_use]
    pub fn contains_or_overlaps(&self, other: &Path) -> bool {
        let resolved_other = resolve_deepest_existing_ancestor(other);
        self.path.starts_with(&resolved_other) || resolved_other.starts_with(&self.path)
    }

    fn resolve_existing_relative(&self, relative: &Path) -> Result<PathBuf, ConfinedPathError> {
        if !is_safe_relative(relative) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        let joined = self.path.join(relative);
        let resolved = resolve_existing_path(&joined).map_err(map_path_io_error)?;
        if !resolved.starts_with(&self.path) {
            return Err(ConfinedPathError::OutsideRoot);
        }
        Ok(resolved)
    }
}

#[must_use]
pub fn find_deepest_containing_root(
    roots: &[ConfinedRoot],
    target: &Path,
) -> Option<(usize, PathBuf)> {
    let mut best: Option<(usize, usize, PathBuf)> = None;
    for (idx, root) in roots.iter().enumerate() {
        let Ok(rel) = target.strip_prefix(root.as_path()) else {
            continue;
        };
        let depth = root.as_path().components().count();
        if best
            .as_ref()
            .is_none_or(|(best_depth, _, _)| depth > *best_depth)
        {
            best = Some((depth, idx, rel.to_path_buf()));
        }
    }
    best.map(|(_, idx, rel)| (idx, rel))
}

pub fn resolve_existing_path(path: &Path) -> Result<PathBuf, io::Error> {
    fs::canonicalize(path)
}

#[must_use]
pub fn resolve_or_keep(path: PathBuf) -> PathBuf {
    resolve_existing_path(&path).unwrap_or(path)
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
    let parent = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())?;
    let resolved_parent = resolve_existing_path(parent).ok()?;
    Some(resolved_parent.join(file_name))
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

fn is_safe_relative(path: &Path) -> bool {
    let mut has_normal = false;
    for component in path.components() {
        match component {
            Component::Normal(_) => has_normal = true,
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    has_normal
}

fn preserve_trailing_slash(original: &Path, stripped: &Path) -> PathBuf {
    let mut rel = stripped.as_os_str().to_os_string();
    if has_trailing_slash(original) && !rel.is_empty() && !has_trailing_slash(stripped) {
        rel.push("/");
    }
    PathBuf::from(rel)
}

fn resolve_deepest_existing_ancestor(path: &Path) -> PathBuf {
    if let Ok(resolved) = resolve_existing_path(path) {
        return resolved;
    }
    let mut cursor = path;
    let mut tail: Vec<&OsStr> = Vec::new();
    while let Some(file_name) = cursor.file_name() {
        tail.push(file_name);
        let Some(parent) = cursor.parent() else {
            break;
        };
        if parent.as_os_str().is_empty() {
            break;
        }
        if let Ok(mut resolved_parent) = resolve_existing_path(parent) {
            for segment in tail.into_iter().rev() {
                resolved_parent.push(segment);
            }
            return resolved_parent;
        }
        cursor = parent;
    }
    path.to_path_buf()
}

pub(crate) fn trim_trailing_slashes(path: &Path) -> &Path {
    let bytes = path.as_os_str().as_bytes();
    let mut end = bytes.len();
    while end > 1 && bytes[end - 1] == b'/' {
        end -= 1;
    }
    Path::new(OsStr::from_bytes(&bytes[..end]))
}

fn map_walk_error(err: WalkNofollowError) -> ConfinedPathError {
    match err {
        WalkNofollowError::InvalidRelative => ConfinedPathError::OutsideRoot,
        WalkNofollowError::NotFound => ConfinedPathError::NotFound,
        WalkNofollowError::PermissionDenied(io_err) => ConfinedPathError::PermissionDenied(io_err),
        WalkNofollowError::Symlink => ConfinedPathError::Symlink,
        WalkNofollowError::IntermediateNotDirectory(io_err) | WalkNofollowError::Io(io_err) => {
            ConfinedPathError::Io(io_err)
        }
    }
}

pub(crate) fn map_path_io_error(err: io::Error) -> ConfinedPathError {
    match err.kind() {
        io::ErrorKind::NotFound => ConfinedPathError::NotFound,
        io::ErrorKind::PermissionDenied => ConfinedPathError::PermissionDenied(err),
        _ => ConfinedPathError::Io(err),
    }
}
