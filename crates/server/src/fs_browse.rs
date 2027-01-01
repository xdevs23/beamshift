// SPDX-License-Identifier: AGPL-3.0-only

use std::cmp::Ordering;
use std::env;
use std::error::Error;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};

use beamshift_confined_fs::{ConfinedPathError, ConfinedRoot, paths_equivalent_with_resolved};
use beamshift_contracts::{FsBreadcrumb, FsBrowseResponse, FsEntry, FsEntryKind, FsPlace};

use crate::git_repos;

// UI bound: cap single directory listings so gigantic store trees stay responsive in the browser.
const MAX_DIRECTORY_ENTRIES: usize = 1000;
const COMMON_WORKSPACE_DIRS: &[&str] = &["Projects", "projects", "workspace", "Code", "dev", "src"];

#[derive(Debug)]
pub enum FsBrowseError {
    EmptyPath,
    NotAbsolute { path: String },
    NotFound { path: String },
    NotDirectory { path: String },
    ManagedStorageOverlap,
    PermissionDenied { path: String },
    InvalidPath,
    InvalidName,
    AlreadyExists,
    Io { path: String, source: io::Error },
    CreateFailed { path: String, source: io::Error },
}

impl fmt::Display for FsBrowseError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EmptyPath => write!(formatter, "folder path cannot be empty"),
            Self::NotAbsolute { path } => {
                write!(formatter, "folder path must be absolute: {path}")
            }
            Self::NotFound { path } => write!(formatter, "folder does not exist: {path}"),
            Self::NotDirectory { path } => write!(formatter, "path is not a folder: {path}"),
            Self::ManagedStorageOverlap => formatter.write_str(
                "folder cannot equal, be inside, or contain Beamshift managed Git storage",
            ),
            Self::PermissionDenied { path } => {
                write!(formatter, "permission denied accessing folder: {path}")
            }
            Self::InvalidPath => {
                formatter.write_str("folder path contains invalid control characters")
            }
            Self::InvalidName => write!(formatter, "Invalid folder name"),
            Self::AlreadyExists => write!(formatter, "An item with that name already exists"),
            Self::Io { path, .. } => write!(formatter, "failed to read folder: {path}"),
            Self::CreateFailed { path, .. } => {
                write!(formatter, "failed to create folder: {path}")
            }
        }
    }
}

impl Error for FsBrowseError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } | Self::CreateFailed { source, .. } => Some(source),
            Self::EmptyPath
            | Self::NotAbsolute { .. }
            | Self::NotFound { .. }
            | Self::NotDirectory { .. }
            | Self::ManagedStorageOverlap
            | Self::PermissionDenied { .. }
            | Self::InvalidPath
            | Self::InvalidName
            | Self::AlreadyExists => None,
        }
    }
}

#[must_use]
pub fn path_has_control_chars(path: &Path) -> bool {
    path.as_os_str()
        .as_encoded_bytes()
        .iter()
        .any(|byte| matches!(byte, b'\t' | b'\n' | b'\r' | b'\0'))
}

pub fn validate_project_directory(
    raw_path: &str,
    data_dir: &Path,
    active_managed_paths: &[PathBuf],
) -> Result<String, FsBrowseError> {
    validate_project_directory_inner(raw_path, data_dir, active_managed_paths, true)
}

pub fn validate_local_project_update_directory(
    raw_path: &str,
    data_dir: &Path,
    active_managed_paths: &[PathBuf],
) -> Result<String, FsBrowseError> {
    validate_project_directory_inner(raw_path, data_dir, active_managed_paths, false)
}

fn validate_project_directory_inner(
    raw_path: &str,
    data_dir: &Path,
    active_managed_paths: &[PathBuf],
    allow_bare_repo_adoption: bool,
) -> Result<String, FsBrowseError> {
    if path_has_control_chars(Path::new(raw_path)) {
        return Err(FsBrowseError::InvalidPath);
    }
    let trimmed = raw_path.trim();
    if trimmed.is_empty() {
        return Err(FsBrowseError::EmptyPath);
    }
    let path = Path::new(trimmed);
    if !path.is_absolute() {
        return Err(FsBrowseError::NotAbsolute {
            path: trimmed.to_owned(),
        });
    }
    let root = resolve_dir(path)?;
    if path_has_control_chars(root.as_path()) {
        return Err(FsBrowseError::InvalidPath);
    }
    let overlaps_managed = root.contains_or_overlaps(data_dir)
        || git_repos::managed_storage_dirs(data_dir)
            .iter()
            .any(|managed_dir| root.contains_or_overlaps(managed_dir));
    if overlaps_managed {
        let adoptable_kept = if allow_bare_repo_adoption {
            is_adoptable_kept_managed_dir(root.as_path(), data_dir)
        } else {
            is_adoptable_kept_worktree_dir(root.as_path(), data_dir)
        };
        let overlaps_active = active_managed_paths
            .iter()
            .any(|active| root.contains_or_overlaps(active));
        if !adoptable_kept || overlaps_active {
            return Err(FsBrowseError::ManagedStorageOverlap);
        }
    }
    Ok(path_to_string(root.as_path()))
}

#[must_use]
pub fn is_adoptable_kept_worktree_dir(resolved: &Path, data_dir: &Path) -> bool {
    let [_, worktrees_dir] = git_repos::managed_storage_dirs(data_dir);
    let Ok(rel) = resolved.strip_prefix(&worktrees_dir) else {
        return false;
    };
    let mut comps = rel.components();
    let Some(Component::Normal(_)) = comps.next() else {
        return false;
    };
    let Some(Component::Normal(_)) = comps.next() else {
        return false;
    };
    comps.next().is_none()
}

#[must_use]
pub fn is_adoptable_kept_bare_repo_dir(resolved: &Path, data_dir: &Path) -> Option<String> {
    let [repos_dir, _] = git_repos::managed_storage_dirs(data_dir);
    let rel = resolved.strip_prefix(&repos_dir).ok()?;
    let mut comps = rel.components();
    let Component::Normal(seg) = comps.next()? else {
        return None;
    };
    if comps.next().is_some() {
        return None;
    }
    let name = seg.to_str()?;
    let project_seg = name.strip_suffix(".git")?;
    if project_seg.is_empty() || project_seg.starts_with('-') {
        return None;
    }
    git_repos::is_bare_git_repo(resolved).then(|| project_seg.to_owned())
}

#[must_use]
pub fn is_adoptable_kept_managed_dir(resolved: &Path, data_dir: &Path) -> bool {
    is_adoptable_kept_worktree_dir(resolved, data_dir)
        || is_adoptable_kept_bare_repo_dir(resolved, data_dir).is_some()
}

pub fn paths_match(left: &str, left_resolved: Option<&Path>, right: &str) -> bool {
    if left.trim().is_empty() || right.trim().is_empty() {
        return false;
    }
    paths_equivalent_with_resolved(Path::new(left), left_resolved, Path::new(right))
}

pub fn browse(
    requested: Option<&str>,
    show_hidden: bool,
) -> Result<FsBrowseResponse, FsBrowseError> {
    let home = resolve_home_dir();
    let target = match requested.map(str::trim).filter(|value| !value.is_empty()) {
        Some(raw) => resolve_requested_dir(raw, &home)?.into_path_buf(),
        None => home.clone(),
    };

    let breadcrumbs = build_breadcrumbs(&target);
    let places = discover_places(&home);
    let parent_path = target.parent().map(path_to_string);
    let (entries, truncated) = read_directory_entries(&target, show_hidden)?;

    Ok(FsBrowseResponse {
        host_name: read_host_name(),
        home_path: path_to_string(&home),
        current_path: path_to_string(&target),
        parent_path,
        breadcrumbs,
        places,
        entries,
        truncated,
    })
}

pub fn create_directory(parent_raw: &str, name_raw: &str) -> Result<String, FsBrowseError> {
    let parent_trimmed = parent_raw.trim();
    if parent_trimmed.is_empty() {
        return Err(FsBrowseError::EmptyPath);
    }
    let parent = resolve_requested_dir(parent_trimmed, &resolve_home_dir())?;
    let name = validate_directory_name(name_raw)?;
    let target = parent.as_path().join(name);
    if target.parent() != Some(parent.as_path()) || target.file_name().is_none() {
        return Err(FsBrowseError::InvalidName);
    }
    fs::create_dir(&target)
        .map_err(|source| map_create_error(parent.as_path(), &target, source))?;
    let created = parent
        .resolve_dir_within(Path::new(name))
        .map_err(|err| map_confined_error(&target, err))?;
    Ok(path_to_string(&created))
}

fn validate_directory_name(raw: &str) -> Result<&str, FsBrowseError> {
    let trimmed = raw.trim();
    let malformed = trimmed.is_empty()
        || trimmed == "."
        || trimmed == ".."
        || trimmed
            .chars()
            .any(|character| matches!(character, '/' | '\\') || character.is_control());
    if malformed {
        return Err(FsBrowseError::InvalidName);
    }
    Ok(trimmed)
}

fn resolve_requested_dir(raw: &str, home: &Path) -> Result<ConfinedRoot, FsBrowseError> {
    let expanded = expand_tilde(raw, home);
    if !expanded.is_absolute() {
        return Err(FsBrowseError::NotAbsolute {
            path: raw.to_owned(),
        });
    }
    resolve_dir(&expanded)
}

fn expand_tilde(raw: &str, home: &Path) -> PathBuf {
    if raw == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    PathBuf::from(raw)
}

fn resolve_dir(path: &Path) -> Result<ConfinedRoot, FsBrowseError> {
    ConfinedRoot::open(path).map_err(|err| map_confined_error(path, err))
}

fn map_confined_error(path: &Path, err: ConfinedPathError) -> FsBrowseError {
    let display = path_to_string(path);
    match err {
        ConfinedPathError::NotFound => FsBrowseError::NotFound { path: display },
        ConfinedPathError::PermissionDenied(_) => FsBrowseError::PermissionDenied { path: display },
        ConfinedPathError::NotDirectory(resolved) => FsBrowseError::NotDirectory {
            path: path_to_string(&resolved),
        },
        ConfinedPathError::Io(source) => map_io_error(path, source),
        ConfinedPathError::OutsideRoot
        | ConfinedPathError::Symlink
        | ConfinedPathError::NotRegular => FsBrowseError::Io {
            path: display,
            source: io::Error::other(err),
        },
    }
}

fn resolve_home_dir() -> PathBuf {
    if let Some(raw) = env::var_os("HOME").filter(|value| !value.is_empty())
        && let Ok(root) = ConfinedRoot::open(Path::new(&raw))
    {
        return root.into_path_buf();
    }
    PathBuf::from("/")
}

fn read_host_name() -> String {
    if let Ok(raw) = fs::read_to_string("/etc/hostname") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    if let Ok(raw) = env::var("HOSTNAME") {
        let trimmed = raw.trim();
        if !trimmed.is_empty() {
            return trimmed.to_owned();
        }
    }
    String::from("server")
}

fn discover_places(home: &Path) -> Vec<FsPlace> {
    let mut places = Vec::new();
    let home_str = path_to_string(home);
    if home_str != "/" {
        places.push(FsPlace {
            label: String::from("Home"),
            path: home_str,
        });
    }

    for candidate in COMMON_WORKSPACE_DIRS {
        let dir = home.join(candidate);
        if let Ok(root) = ConfinedRoot::open(&dir) {
            let resolved_str = path_to_string(root.as_path());
            if !places.iter().any(|existing| existing.path == resolved_str) {
                places.push(FsPlace {
                    label: (*candidate).to_owned(),
                    path: resolved_str,
                });
            }
        }
    }

    places.push(FsPlace {
        label: String::from("Root (/)"),
        path: String::from("/"),
    });
    places
}

fn build_breadcrumbs(target: &Path) -> Vec<FsBreadcrumb> {
    let mut crumbs = Vec::new();
    let mut accumulated = PathBuf::new();

    for component in target.components() {
        match component {
            Component::RootDir => {
                accumulated.push("/");
                crumbs.push(FsBreadcrumb {
                    label: String::from("/"),
                    path: String::from("/"),
                });
            }
            Component::Normal(segment) => {
                accumulated.push(segment);
                crumbs.push(FsBreadcrumb {
                    label: segment.to_string_lossy().into_owned(),
                    path: path_to_string(&accumulated),
                });
            }
            Component::Prefix(prefix) => {
                accumulated.push(prefix.as_os_str());
                crumbs.push(FsBreadcrumb {
                    label: prefix.as_os_str().to_string_lossy().into_owned(),
                    path: path_to_string(&accumulated),
                });
            }
            Component::CurDir | Component::ParentDir => {}
        }
    }

    if crumbs.is_empty() {
        crumbs.push(FsBreadcrumb {
            label: String::from("/"),
            path: String::from("/"),
        });
    }
    crumbs
}

fn read_directory_entries(
    dir: &Path,
    show_hidden: bool,
) -> Result<(Vec<FsEntry>, bool), FsBrowseError> {
    let dir_iter = fs::read_dir(dir).map_err(|source| map_io_error(dir, source))?;
    let mut entries = Vec::new();

    for entry_result in dir_iter {
        let Ok(entry) = entry_result else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let hidden = name.starts_with('.');
        if hidden && !show_hidden {
            continue;
        }

        let path = entry.path();
        let kind = match fs::metadata(&path) {
            Ok(meta) if meta.is_dir() => FsEntryKind::Directory,
            Ok(_) => FsEntryKind::File,
            Err(_) => match entry.file_type() {
                Ok(file_type) if file_type.is_dir() => FsEntryKind::Directory,
                Ok(_) => FsEntryKind::File,
                Err(_) => continue,
            },
        };

        let is_git_repo = kind == FsEntryKind::Directory && path.join(".git").exists();
        entries.push(FsEntry {
            name,
            path: path_to_string(&path),
            kind,
            hidden,
            is_git_repo,
        });
    }

    entries.sort_by(compare_entries);
    let truncated = entries.len() > MAX_DIRECTORY_ENTRIES;
    if truncated {
        entries.truncate(MAX_DIRECTORY_ENTRIES);
    }
    Ok((entries, truncated))
}

fn compare_entries(left: &FsEntry, right: &FsEntry) -> Ordering {
    let left_rank = u8::from(left.kind != FsEntryKind::Directory);
    let right_rank = u8::from(right.kind != FsEntryKind::Directory);
    left_rank
        .cmp(&right_rank)
        .then_with(|| left.name.to_lowercase().cmp(&right.name.to_lowercase()))
        .then_with(|| left.name.cmp(&right.name))
}

fn map_io_error(path: &Path, source: io::Error) -> FsBrowseError {
    let display = path_to_string(path);
    match source.kind() {
        io::ErrorKind::NotFound => FsBrowseError::NotFound { path: display },
        io::ErrorKind::PermissionDenied => FsBrowseError::PermissionDenied { path: display },
        io::ErrorKind::NotADirectory => FsBrowseError::NotDirectory { path: display },
        io::ErrorKind::AlreadyExists => FsBrowseError::AlreadyExists,
        _ => FsBrowseError::Io {
            path: display,
            source,
        },
    }
}

fn map_create_error(parent: &Path, target: &Path, source: io::Error) -> FsBrowseError {
    match source.kind() {
        io::ErrorKind::InvalidFilename => FsBrowseError::InvalidName,
        io::ErrorKind::ReadOnlyFilesystem => FsBrowseError::PermissionDenied {
            path: path_to_string(parent),
        },
        _ => match map_io_error(parent, source) {
            FsBrowseError::Io { source, .. } => FsBrowseError::CreateFailed {
                path: path_to_string(target),
                source,
            },
            mapped => mapped,
        },
    }
}

fn path_to_string(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}
