// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::fmt;
use std::fs::{self, Metadata, OpenOptions};
use std::io::{self, Read, Write};
use std::iter;
use std::os::unix::fs::{MetadataExt, symlink};
use std::path::{Component, Path, PathBuf};

use beamshift_confined_fs::{
    OpenRegularFileError, open_regular_file, resolve_existing_path, resolve_with_existing_parent,
};
use beamshift_contracts::ScratchSummary;
use beamshift_core::terminal::ScratchSession;
use tracing::{debug, warn};
use uuid::Uuid;

use crate::private_files::{self, PreviousAccess};

const SCRATCH_ROOT_PREFIX: &str = "beamshift-scratch";
const OWN_PROCESS_DIR: &str = "/proc/self";
const MAX_SCRATCH_COPY_DEPTH: usize = 64;
const MAX_SCRATCH_COPY_ENTRIES: usize = 20_000;
const MAX_SCRATCH_COPY_BYTES: u64 = 512 * 1024 * 1024;
const COPY_CHUNK_BYTES: usize = 64 * 1024;

const NAME_ADJECTIVES: &[&str] = &[
    "amazing",
    "suspicious",
    "curious",
    "brisk",
    "sleepy",
    "cosmic",
    "quiet",
    "nimble",
    "clever",
    "gentle",
    "lucky",
    "swift",
    "bold",
    "calm",
    "cheerful",
    "dapper",
    "eager",
    "fuzzy",
    "jolly",
    "mellow",
    "plucky",
    "rusty",
    "sunny",
    "witty",
];

const NAME_NOUNS: &[&str] = &[
    "squid", "fish", "otter", "falcon", "badger", "newt", "panda", "gecko", "heron", "lynx",
    "puffin", "walrus", "beaver", "crane", "dolphin", "ferret", "koala", "lemur", "marmot",
    "octopus", "owl", "raven", "tapir", "yak",
];

#[derive(Debug)]
pub enum ScratchError {
    ReadOwnUid {
        source: io::Error,
    },
    InspectRoot {
        root: PathBuf,
        source: io::Error,
    },
    RootIsSymlink {
        root: PathBuf,
    },
    RootNotDirectory {
        root: PathBuf,
    },
    RootWrongOwner {
        root: PathBuf,
        owner_uid: u32,
        expected_uid: u32,
    },
    PrepareRoot {
        root: PathBuf,
        source: io::Error,
    },
    ResolveRoot {
        root: PathBuf,
        source: io::Error,
    },
    ListRoot {
        root: PathBuf,
        source: io::Error,
    },
    CreateSessionDir {
        dir: PathBuf,
        source: io::Error,
    },
    InvalidSessionDir {
        dir: PathBuf,
    },
    CopySessionDir {
        src: PathBuf,
        dst: PathBuf,
        source: io::Error,
    },
    CopyLimitExceeded {
        path: PathBuf,
        reason: &'static str,
    },
}

impl fmt::Display for ScratchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ReadOwnUid { .. } => formatter.write_str("failed to read the server user ID"),
            Self::InspectRoot { root, .. } => write!(
                formatter,
                "failed to inspect scratch root: {}",
                root.display()
            ),
            Self::RootIsSymlink { root } => write!(
                formatter,
                "scratch root is a symbolic link: {}",
                root.display()
            ),
            Self::RootNotDirectory { root } => write!(
                formatter,
                "scratch root is not a directory: {}",
                root.display()
            ),
            Self::RootWrongOwner {
                root,
                owner_uid,
                expected_uid,
            } => write!(
                formatter,
                "scratch root {} is owned by user {owner_uid} instead of user {expected_uid}",
                root.display()
            ),
            Self::PrepareRoot { root, .. } => write!(
                formatter,
                "failed to prepare scratch root: {}",
                root.display()
            ),
            Self::ResolveRoot { root, .. } => write!(
                formatter,
                "failed to resolve scratch root: {}",
                root.display()
            ),
            Self::ListRoot { root, .. } => {
                write!(formatter, "failed to list scratch root: {}", root.display())
            }
            Self::CreateSessionDir { dir, .. } => write!(
                formatter,
                "failed to create scratch session folder: {}",
                dir.display()
            ),
            Self::InvalidSessionDir { dir } => write!(
                formatter,
                "invalid scratch session folder: {}",
                dir.display()
            ),
            Self::CopySessionDir { src, dst, .. } => write!(
                formatter,
                "failed to copy scratch session folder from {} to {}",
                src.display(),
                dst.display()
            ),
            Self::CopyLimitExceeded { path, reason } => write!(
                formatter,
                "scratch session folder copy exceeded limit ({reason}) at {}",
                path.display()
            ),
        }
    }
}

impl Error for ScratchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadOwnUid { source }
            | Self::InspectRoot { source, .. }
            | Self::PrepareRoot { source, .. }
            | Self::ResolveRoot { source, .. }
            | Self::ListRoot { source, .. }
            | Self::CreateSessionDir { source, .. }
            | Self::CopySessionDir { source, .. } => Some(source),
            Self::RootIsSymlink { .. }
            | Self::RootNotDirectory { .. }
            | Self::RootWrongOwner { .. }
            | Self::InvalidSessionDir { .. }
            | Self::CopyLimitExceeded { .. } => None,
        }
    }
}

pub struct ProjectRoots(HashSet<PathBuf>);

impl ProjectRoots {
    pub fn from_root_paths<'path>(root_paths: impl IntoIterator<Item = &'path str>) -> Self {
        Self(
            root_paths
                .into_iter()
                .flat_map(|root_path| {
                    let spelled = PathBuf::from(root_path);
                    let resolved = resolve_existing_path(&spelled).ok();
                    iter::once(spelled).chain(resolved)
                })
                .collect(),
        )
    }

    fn holds_project_inside(&self, dir: &Path) -> bool {
        self.0.iter().any(|root| root.starts_with(dir))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ScratchRemoval {
    Removed,
    Missing,
    KeptProjectFolder,
    KeptForeignFolder,
    KeptNonEmptyFolder,
}

pub fn dir_has_entries(path: &Path) -> io::Result<bool> {
    let meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    if meta.file_type().is_symlink() || !meta.is_dir() {
        return Ok(true);
    }
    let mut entries = fs::read_dir(path)?;
    match entries.next() {
        None => Ok(false),
        Some(Ok(_)) => Ok(true),
        Some(Err(err)) => Err(err),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EnsuredScratchDir {
    pub session: ScratchSession,
    pub recreated: bool,
}

pub fn create_scratch_session_with_check(
    is_taken: impl Fn(&Path) -> bool,
) -> Result<ScratchSession, ScratchError> {
    let root = prepare_scratch_root()?;
    loop {
        let [
            adjective_high,
            adjective_low,
            noun_high,
            noun_low,
            suffix_0,
            suffix_1,
            suffix_2,
            suffix_3,
            ..,
        ] = *Uuid::new_v4().as_bytes();
        let name = format!(
            "{}-{}-{suffix_0:02x}{suffix_1:02x}{suffix_2:02x}{suffix_3:02x}",
            pick_word(NAME_ADJECTIVES, [adjective_high, adjective_low]),
            pick_word(NAME_NOUNS, [noun_high, noun_low])
        );
        let candidate = root.join(&name);
        if is_taken(&candidate) {
            continue;
        }
        if let Some(session) = try_create_session_dir(&root, &name)? {
            return Ok(session);
        }
    }
}

pub fn ensure_scratch_dir_exists(
    path: &Path,
    project_roots: &ProjectRoots,
) -> Result<EnsuredScratchDir, ScratchError> {
    let root = prepare_scratch_root()?;
    let Some(parent) = path.parent() else {
        return Err(ScratchError::InvalidSessionDir {
            dir: path.to_path_buf(),
        });
    };
    let parent_matches = parent == root
        || resolve_existing_path(parent).is_ok_and(|resolved_parent| resolved_parent == root);
    if !parent_matches {
        return Err(ScratchError::InvalidSessionDir {
            dir: path.to_path_buf(),
        });
    }
    let Some(Component::Normal(file_name)) = path.components().next_back() else {
        return Err(ScratchError::InvalidSessionDir {
            dir: path.to_path_buf(),
        });
    };
    let Some(name) = file_name.to_str() else {
        return Err(ScratchError::InvalidSessionDir {
            dir: path.to_path_buf(),
        });
    };
    if name.is_empty() || name.contains('/') || name.contains('\\') || name.contains('\0') {
        return Err(ScratchError::InvalidSessionDir {
            dir: path.to_path_buf(),
        });
    }
    let canonical_dir = root.join(name);
    if project_roots.holds_project_inside(&canonical_dir) {
        return Err(ScratchError::InvalidSessionDir { dir: canonical_dir });
    }
    let recreated = match fs::symlink_metadata(&canonical_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(ScratchError::InvalidSessionDir { dir: canonical_dir });
            }
            false
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match private_files::create_new_private_dir(&canonical_dir) {
                Ok(()) => true,
                Err(create_err) if create_err.kind() == io::ErrorKind::AlreadyExists => {
                    let meta = fs::symlink_metadata(&canonical_dir).map_err(|source| {
                        ScratchError::CreateSessionDir {
                            dir: canonical_dir.clone(),
                            source,
                        }
                    })?;
                    if meta.file_type().is_symlink() || !meta.is_dir() {
                        return Err(ScratchError::InvalidSessionDir { dir: canonical_dir });
                    }
                    false
                }
                Err(source) => {
                    return Err(ScratchError::CreateSessionDir {
                        dir: canonical_dir,
                        source,
                    });
                }
            }
        }
        Err(source) => {
            return Err(ScratchError::CreateSessionDir {
                dir: canonical_dir,
                source,
            });
        }
    };
    if resolve_with_existing_parent(&canonical_dir).as_deref() != Some(canonical_dir.as_path()) {
        return Err(ScratchError::InvalidSessionDir { dir: canonical_dir });
    }
    Ok(EnsuredScratchDir {
        session: ScratchSession {
            name: name.to_owned(),
            dir: canonical_dir,
        },
        recreated,
    })
}

pub fn copy_scratch_dir_contents(
    src_dir: &Path,
    dst_dir: &Path,
    project_roots: &ProjectRoots,
) -> Result<(), ScratchError> {
    match fs::symlink_metadata(src_dir) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(ScratchError::CopySessionDir {
                src: src_dir.to_path_buf(),
                dst: dst_dir.to_path_buf(),
                source,
            });
        }
        Ok(meta) if meta.file_type().is_symlink() || !meta.is_dir() => {
            return Err(ScratchError::InvalidSessionDir {
                dir: src_dir.to_path_buf(),
            });
        }
        Ok(_) => {}
    }
    let Some(src_session) = identify_scratch_dir(src_dir, project_roots) else {
        return Err(ScratchError::InvalidSessionDir {
            dir: src_dir.to_path_buf(),
        });
    };
    let Some(dst_session) = identify_scratch_dir(dst_dir, project_roots) else {
        return Err(ScratchError::InvalidSessionDir {
            dir: dst_dir.to_path_buf(),
        });
    };
    if src_session.dir == dst_session.dir {
        return Ok(());
    }
    let mut state = CopyBudgetState {
        entries: 0,
        bytes: 0,
    };
    copy_dir_recursive(
        &src_session.dir,
        &src_session.dir,
        &dst_session.dir,
        0,
        &mut state,
    )
}

struct CopyBudgetState {
    entries: usize,
    bytes: u64,
}

fn copy_dir_recursive(
    src_root: &Path,
    src_current: &Path,
    dst_current: &Path,
    depth: usize,
    state: &mut CopyBudgetState,
) -> Result<(), ScratchError> {
    if depth > MAX_SCRATCH_COPY_DEPTH {
        return Err(ScratchError::CopyLimitExceeded {
            path: src_current.to_path_buf(),
            reason: "maximum directory depth exceeded",
        });
    }
    let read_dir = fs::read_dir(src_current).map_err(|source| ScratchError::CopySessionDir {
        src: src_current.to_path_buf(),
        dst: dst_current.to_path_buf(),
        source,
    })?;
    for entry_result in read_dir {
        let entry = entry_result.map_err(|source| ScratchError::CopySessionDir {
            src: src_current.to_path_buf(),
            dst: dst_current.to_path_buf(),
            source,
        })?;
        state.entries = state.entries.saturating_add(1);
        if state.entries > MAX_SCRATCH_COPY_ENTRIES {
            return Err(ScratchError::CopyLimitExceeded {
                path: entry.path(),
                reason: "maximum entry count exceeded",
            });
        }
        let file_name = entry.file_name();
        let src_path = src_current.join(&file_name);
        let dst_path = dst_current.join(&file_name);
        let meta =
            fs::symlink_metadata(&src_path).map_err(|source| ScratchError::CopySessionDir {
                src: src_path.clone(),
                dst: dst_path.clone(),
                source,
            })?;
        let file_type = meta.file_type();
        if file_type.is_symlink() {
            copy_confined_symlink(src_root, &src_path, &dst_path)?;
        } else if file_type.is_dir() {
            fs::create_dir(&dst_path).map_err(|source| ScratchError::CopySessionDir {
                src: src_path.clone(),
                dst: dst_path.clone(),
                source,
            })?;
            if let Err(err) = fs::set_permissions(&dst_path, meta.permissions()) {
                warn!(path = %dst_path.display(), %err, "failed to preserve copied scratch directory permissions");
            }
            copy_dir_recursive(src_root, &src_path, &dst_path, depth + 1, state)?;
        } else if file_type.is_file() {
            copy_confined_file(&src_path, &dst_path, &meta, state)?;
        } else {
            warn!(
                path = %src_path.display(),
                "skipping special filesystem entry while copying scratch session folder"
            );
        }
    }
    Ok(())
}

fn copy_confined_symlink(
    src_root: &Path,
    src_path: &Path,
    dst_path: &Path,
) -> Result<(), ScratchError> {
    let target = fs::read_link(src_path).map_err(|source| ScratchError::CopySessionDir {
        src: src_path.to_path_buf(),
        dst: dst_path.to_path_buf(),
        source,
    })?;
    if !symlink_stays_inside_root(src_root, src_path, &target) {
        warn!(
            path = %src_path.display(),
            target = %target.display(),
            "skipping symlink escaping scratch session folder during fork copy"
        );
        return Ok(());
    }
    symlink(&target, dst_path).map_err(|source| ScratchError::CopySessionDir {
        src: src_path.to_path_buf(),
        dst: dst_path.to_path_buf(),
        source,
    })
}

fn symlink_stays_inside_root(src_root: &Path, link_path: &Path, target: &Path) -> bool {
    if target.is_absolute() {
        return false;
    }
    let Some(link_parent) = link_path.parent() else {
        return false;
    };
    let Ok(rel_parent) = link_parent.strip_prefix(src_root) else {
        return false;
    };
    let mut normalized = Vec::new();
    for component in rel_parent.components().chain(target.components()) {
        match component {
            Component::CurDir => {}
            Component::Normal(seg) => normalized.push(seg),
            Component::ParentDir => {
                if normalized.pop().is_none() {
                    return false;
                }
            }
            Component::RootDir | Component::Prefix(_) => return false,
        }
    }
    let candidate = link_parent.join(target);
    match resolve_with_existing_parent(&candidate) {
        Some(resolved) => resolved.starts_with(src_root),
        None => false,
    }
}

fn copy_confined_file(
    src_path: &Path,
    dst_path: &Path,
    meta: &Metadata,
    state: &mut CopyBudgetState,
) -> Result<(), ScratchError> {
    let (mut src_file, _) = open_regular_file(src_path, false).map_err(|err| {
        let io_err = match err {
            OpenRegularFileError::NotFound => io::Error::from(io::ErrorKind::NotFound),
            OpenRegularFileError::NotRegular => {
                io::Error::new(io::ErrorKind::InvalidInput, "not a regular file")
            }
            OpenRegularFileError::PermissionDenied(err) | OpenRegularFileError::Io(err) => err,
        };
        ScratchError::CopySessionDir {
            src: src_path.to_path_buf(),
            dst: dst_path.to_path_buf(),
            source: io_err,
        }
    })?;
    let mut dst_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(dst_path)
        .map_err(|source| ScratchError::CopySessionDir {
            src: src_path.to_path_buf(),
            dst: dst_path.to_path_buf(),
            source,
        })?;
    let mut buffer = vec![0_u8; COPY_CHUNK_BYTES];
    loop {
        let read = src_file
            .read(&mut buffer)
            .map_err(|source| ScratchError::CopySessionDir {
                src: src_path.to_path_buf(),
                dst: dst_path.to_path_buf(),
                source,
            })?;
        if read == 0 {
            break;
        }
        state.bytes = state.bytes.saturating_add(read as u64);
        if state.bytes > MAX_SCRATCH_COPY_BYTES {
            return Err(ScratchError::CopyLimitExceeded {
                path: src_path.to_path_buf(),
                reason: "maximum total bytes exceeded",
            });
        }
        dst_file
            .write_all(&buffer[..read])
            .map_err(|source| ScratchError::CopySessionDir {
                src: src_path.to_path_buf(),
                dst: dst_path.to_path_buf(),
                source,
            })?;
    }
    if let Err(err) = fs::set_permissions(dst_path, meta.permissions()) {
        warn!(path = %dst_path.display(), %err, "failed to preserve copied scratch file permissions");
    }
    Ok(())
}

pub fn identify_scratch_dir(path: &Path, project_roots: &ProjectRoots) -> Option<ScratchSession> {
    let root = open_existing_scratch_root().ok()??;
    if !fs::symlink_metadata(path).ok()?.is_dir() {
        return None;
    }
    let Component::Normal(file_name) = path.components().next_back()? else {
        return None;
    };
    let name = file_name.to_str()?;
    let resolved = resolve_with_existing_parent(path)?;
    let dir = root.join(name);
    (resolved == dir && !project_roots.holds_project_inside(&dir)).then(|| ScratchSession {
        name: name.to_owned(),
        dir,
    })
}

pub fn remove_empty_scratch_dir(
    path: &Path,
    project_roots: &ProjectRoots,
) -> io::Result<ScratchRemoval> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ScratchRemoval::Missing),
        Err(err) => return Err(err),
        Ok(_) => {}
    }
    if project_roots.holds_project_inside(path) {
        return Ok(ScratchRemoval::KeptProjectFolder);
    }
    let Some(session) = identify_scratch_dir(path, project_roots) else {
        return Ok(ScratchRemoval::KeptForeignFolder);
    };
    if dir_has_entries(&session.dir)? {
        return Ok(ScratchRemoval::KeptNonEmptyFolder);
    }
    match fs::remove_dir(&session.dir) {
        Ok(()) => Ok(ScratchRemoval::Removed),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(ScratchRemoval::Missing),
        Err(err) if err.kind() == io::ErrorKind::DirectoryNotEmpty => {
            Ok(ScratchRemoval::KeptNonEmptyFolder)
        }
        Err(err) => Err(err),
    }
}

pub fn remove_scratch_dir(path: &Path, project_roots: &ProjectRoots) -> io::Result<ScratchRemoval> {
    match fs::symlink_metadata(path) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(ScratchRemoval::Missing),
        Err(err) => return Err(err),
        Ok(_) => {}
    }
    if project_roots.holds_project_inside(path) {
        return Ok(ScratchRemoval::KeptProjectFolder);
    }
    let Some(session) = identify_scratch_dir(path, project_roots) else {
        return Ok(ScratchRemoval::KeptForeignFolder);
    };
    fs::remove_dir_all(&session.dir)?;
    Ok(ScratchRemoval::Removed)
}

pub fn sweep_inactive_scratch_dirs(
    is_active: impl Fn(&Path) -> bool,
    project_roots: &ProjectRoots,
) -> Result<(), ScratchError> {
    let Some(root) = open_existing_scratch_root()? else {
        return Ok(());
    };
    let entries = fs::read_dir(&root).map_err(|source| ScratchError::ListRoot {
        root: root.clone(),
        source,
    })?;
    for entry in entries {
        match entry {
            Ok(entry) => sweep_scratch_entry(&entry.path(), &is_active, project_roots),
            Err(err) => warn!(root = %root.display(), %err, "failed to read scratch root entry"),
        }
    }
    Ok(())
}

pub fn summarize_scratch_session(session: &ScratchSession) -> Option<ScratchSummary> {
    let has_files = dir_has_entries(&session.dir).unwrap_or(true);
    Some(ScratchSummary {
        name: session.name.clone(),
        path: session.dir.to_str()?.to_owned(),
        has_files,
    })
}

fn sweep_scratch_entry(
    dir: &Path,
    is_active: &impl Fn(&Path) -> bool,
    project_roots: &ProjectRoots,
) {
    let is_real_dir = fs::symlink_metadata(dir)
        .is_ok_and(|metadata| !metadata.file_type().is_symlink() && metadata.is_dir());
    if !is_real_dir || is_active(dir) || project_roots.holds_project_inside(dir) {
        return;
    }
    match remove_empty_scratch_dir(dir, project_roots) {
        Ok(ScratchRemoval::KeptNonEmptyFolder) => debug!(
            path = %dir.display(),
            "kept non-empty inactive scratch session folder on disk"
        ),
        Ok(
            ScratchRemoval::Removed
            | ScratchRemoval::Missing
            | ScratchRemoval::KeptProjectFolder
            | ScratchRemoval::KeptForeignFolder,
        ) => {}
        Err(err) => {
            warn!(path = %dir.display(), %err, "failed to remove inactive empty scratch session folder");
        }
    }
}

fn read_own_uid() -> Result<u32, ScratchError> {
    fs::metadata(OWN_PROCESS_DIR)
        .map(|metadata| metadata.uid())
        .map_err(|source| ScratchError::ReadOwnUid { source })
}

fn scratch_root_path(uid: u32) -> PathBuf {
    env::temp_dir().join(format!("{SCRATCH_ROOT_PREFIX}-{uid}"))
}

fn open_existing_scratch_root() -> Result<Option<PathBuf>, ScratchError> {
    let uid = read_own_uid()?;
    let root = scratch_root_path(uid);
    if inspect_scratch_root(&root, uid)?.is_none() {
        return Ok(None);
    }
    resolve_scratch_root(root).map(Some)
}

fn prepare_scratch_root() -> Result<PathBuf, ScratchError> {
    let uid = read_own_uid()?;
    let root = scratch_root_path(uid);
    match private_files::create_new_private_dir(&root) {
        Ok(()) => {}
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
        Err(source) => return Err(ScratchError::PrepareRoot { root, source }),
    }
    let Some(metadata) = inspect_scratch_root(&root, uid)? else {
        return Err(ScratchError::PrepareRoot {
            root,
            source: io::ErrorKind::NotFound.into(),
        });
    };
    match private_files::restrict_dir_to_owner(&root, &metadata) {
        Ok(PreviousAccess::OwnerOnly) => {}
        Ok(PreviousAccess::Shared { mode }) => warn!(
            path = %root.display(),
            previous_mode = format_args!("{mode:o}"),
            "other accounts had access to the scratch root, which is now restricted to its owner"
        ),
        Err(source) => return Err(ScratchError::PrepareRoot { root, source }),
    }
    resolve_scratch_root(root)
}

fn inspect_scratch_root(root: &Path, uid: u32) -> Result<Option<Metadata>, ScratchError> {
    let metadata = match fs::symlink_metadata(root) {
        Ok(metadata) => metadata,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(source) => {
            return Err(ScratchError::InspectRoot {
                root: root.to_path_buf(),
                source,
            });
        }
    };
    if metadata.file_type().is_symlink() {
        return Err(ScratchError::RootIsSymlink {
            root: root.to_path_buf(),
        });
    }
    if !metadata.is_dir() {
        return Err(ScratchError::RootNotDirectory {
            root: root.to_path_buf(),
        });
    }
    if metadata.uid() != uid {
        return Err(ScratchError::RootWrongOwner {
            root: root.to_path_buf(),
            owner_uid: metadata.uid(),
            expected_uid: uid,
        });
    }
    Ok(Some(metadata))
}

fn resolve_scratch_root(root: PathBuf) -> Result<PathBuf, ScratchError> {
    resolve_existing_path(&root).map_err(|source| ScratchError::ResolveRoot { root, source })
}

fn try_create_session_dir(root: &Path, name: &str) -> Result<Option<ScratchSession>, ScratchError> {
    let dir = root.join(name);
    match private_files::create_new_private_dir(&dir) {
        Ok(()) => Ok(Some(ScratchSession {
            name: name.to_owned(),
            dir,
        })),
        Err(err) if err.kind() == io::ErrorKind::AlreadyExists => Ok(None),
        Err(source) => Err(ScratchError::CreateSessionDir { dir, source }),
    }
}

fn pick_word(words: &[&'static str], seed: [u8; 2]) -> &'static str {
    words[usize::from(u16::from_be_bytes(seed)) % words.len()]
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::os::unix::fs::symlink;
    use std::path::PathBuf;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use uuid::Uuid;

    use super::{
        ProjectRoots, ScratchError, ScratchRemoval, copy_scratch_dir_contents,
        create_scratch_session_with_check, dir_has_entries, ensure_scratch_dir_exists,
        identify_scratch_dir, prepare_scratch_root, remove_empty_scratch_dir, remove_scratch_dir,
        sweep_inactive_scratch_dirs,
    };

    struct CleanupDir(PathBuf);

    impl Drop for CleanupDir {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.0)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("failed to remove test dir {}: {err}", self.0.display());
            }
        }
    }

    struct CleanupFile(PathBuf);

    impl Drop for CleanupFile {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_file(&self.0)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("failed to remove test file {}: {err}", self.0.display());
            }
        }
    }

    #[test]
    fn create_scratch_session_includes_hex_suffix_and_skips_taken_paths() -> Result<(), ScratchError>
    {
        let skipped = AtomicUsize::new(0);
        let session =
            create_scratch_session_with_check(|_| skipped.fetch_add(1, Ordering::SeqCst) < 2)?;
        let _guard = CleanupDir(session.dir.clone());
        assert_eq!(skipped.load(Ordering::SeqCst), 3);

        let parts: Vec<&str> = session.name.split('-').collect();
        assert_eq!(
            parts.len(),
            3,
            "expected adj-noun-8hex, got {}",
            session.name
        );
        assert_eq!(parts[2].len(), 8);
        assert!(parts[2].bytes().all(|b| b.is_ascii_hexdigit()));

        let empty_roots = ProjectRoots(HashSet::new());
        assert_eq!(
            identify_scratch_dir(&session.dir, &empty_roots),
            Some(session)
        );

        let root = prepare_scratch_root()?;
        let legacy_dir = root.join(format!("calm-otter-{}", Uuid::new_v4().simple()));
        fs::create_dir(&legacy_dir).map_err(|source| ScratchError::CreateSessionDir {
            dir: legacy_dir.clone(),
            source,
        })?;
        let _legacy_guard = CleanupDir(legacy_dir.clone());
        assert!(identify_scratch_dir(&legacy_dir, &empty_roots).is_some());
        Ok(())
    }

    #[test]
    fn ensure_scratch_dir_exists_validates_confinement_and_reports_recreation()
    -> Result<(), Box<dyn std::error::Error>> {
        let root = prepare_scratch_root()?;
        let empty_roots = ProjectRoots(HashSet::new());

        let traversal = root.join("sub").join("..").join("..").join("escape");
        assert!(matches!(
            ensure_scratch_dir_exists(&traversal, &empty_roots),
            Err(ScratchError::InvalidSessionDir { .. })
        ));

        let wrong_parent = std::env::temp_dir().join(format!("not-scratch-{}", Uuid::new_v4()));
        assert!(matches!(
            ensure_scratch_dir_exists(&wrong_parent, &empty_roots),
            Err(ScratchError::InvalidSessionDir { .. })
        ));

        let outside_dir =
            std::env::temp_dir().join(format!("scratch-sym-target-{}", Uuid::new_v4()));
        fs::create_dir_all(&outside_dir)?;
        let _outside_guard = CleanupDir(outside_dir.clone());
        let symlink_path = root.join(format!("sym-{}", Uuid::new_v4()));
        symlink(&outside_dir, &symlink_path)?;
        let _sym_guard = CleanupFile(symlink_path.clone());
        assert!(matches!(
            ensure_scratch_dir_exists(&symlink_path, &empty_roots),
            Err(ScratchError::InvalidSessionDir { .. })
        ));

        let regular_file = root.join(format!("file-{}", Uuid::new_v4()));
        fs::write(&regular_file, "not a dir")?;
        let _file_guard = CleanupFile(regular_file.clone());
        assert!(matches!(
            ensure_scratch_dir_exists(&regular_file, &empty_roots),
            Err(ScratchError::InvalidSessionDir { .. })
        ));

        let target_dir = root.join(format!("recreate-test-{}", Uuid::new_v4()));
        let _target_guard = CleanupDir(target_dir.clone());
        let nested_project = target_dir.join("repo");
        let nested_project_str = nested_project.to_str().ok_or("non-utf8 path")?;
        let roots_with_nested = ProjectRoots::from_root_paths([nested_project_str]);
        assert!(matches!(
            ensure_scratch_dir_exists(&target_dir, &roots_with_nested),
            Err(ScratchError::InvalidSessionDir { .. })
        ));

        let first = ensure_scratch_dir_exists(&target_dir, &empty_roots)?;
        assert!(first.recreated);
        assert!(target_dir.is_dir());

        let second = ensure_scratch_dir_exists(&target_dir, &empty_roots)?;
        assert!(!second.recreated);
        assert_eq!(second.session.dir, first.session.dir);
        Ok(())
    }

    #[test]
    fn copy_scratch_dir_contents_copies_tree_and_skips_escaping_symlinks()
    -> Result<(), Box<dyn std::error::Error>> {
        let empty_roots = ProjectRoots(HashSet::new());
        let src = create_scratch_session_with_check(|_| false)?;
        let dst = create_scratch_session_with_check(|_| false)?;
        let _src_guard = CleanupDir(src.dir.clone());
        let _dst_guard = CleanupDir(dst.dir.clone());

        let outside = std::env::temp_dir().join(format!("scratch-outside-{}", Uuid::new_v4()));
        fs::create_dir_all(&outside)?;
        let _outside_guard = CleanupDir(outside.clone());
        let secret_file = outside.join("secret.txt");
        fs::write(&secret_file, "top-secret")?;

        fs::create_dir_all(src.dir.join("nested/sub"))?;
        fs::write(src.dir.join("hello.txt"), "hello world")?;
        fs::write(src.dir.join("nested/sub/data.json"), "{\"ok\":true}")?;
        symlink("hello.txt", src.dir.join("local-link.txt"))?;
        symlink(&secret_file, src.dir.join("abs-escape.txt"))?;
        symlink("../outside-escape.txt", src.dir.join("rel-escape.txt"))?;

        copy_scratch_dir_contents(&src.dir, &dst.dir, &empty_roots)?;

        assert_eq!(
            fs::read_to_string(dst.dir.join("hello.txt"))?,
            "hello world"
        );
        assert_eq!(
            fs::read_to_string(dst.dir.join("nested/sub/data.json"))?,
            "{\"ok\":true}"
        );
        assert!(
            fs::symlink_metadata(dst.dir.join("local-link.txt"))?
                .file_type()
                .is_symlink()
        );
        assert_eq!(
            fs::read_to_string(dst.dir.join("local-link.txt"))?,
            "hello world"
        );
        assert!(fs::symlink_metadata(dst.dir.join("abs-escape.txt")).is_err());
        assert!(fs::symlink_metadata(dst.dir.join("rel-escape.txt")).is_err());
        Ok(())
    }

    #[test]
    fn empty_cleanup_keeps_non_empty_scratch_dirs_and_removes_empty_ones()
    -> Result<(), Box<dyn std::error::Error>> {
        let empty_roots = ProjectRoots(HashSet::new());
        let empty_dir = create_scratch_session_with_check(|_| false)?;
        let _empty_guard = CleanupDir(empty_dir.dir.clone());
        let populated_dir = create_scratch_session_with_check(|_| false)?;
        let _populated_guard = CleanupDir(populated_dir.dir.clone());
        fs::write(populated_dir.dir.join("notes.txt"), "keep me")?;

        assert!(!dir_has_entries(&empty_dir.dir)?);
        assert!(dir_has_entries(&populated_dir.dir)?);

        assert_eq!(
            remove_empty_scratch_dir(&populated_dir.dir, &empty_roots)?,
            ScratchRemoval::KeptNonEmptyFolder
        );
        assert!(populated_dir.dir.join("notes.txt").is_file());

        assert_eq!(
            remove_empty_scratch_dir(&empty_dir.dir, &empty_roots)?,
            ScratchRemoval::Removed
        );
        assert!(!empty_dir.dir.exists());

        let sweep_empty = create_scratch_session_with_check(|_| false)?;
        let _sweep_empty_guard = CleanupDir(sweep_empty.dir.clone());
        let sweep_non_empty = create_scratch_session_with_check(|_| false)?;
        let _sweep_non_empty_guard = CleanupDir(sweep_non_empty.dir.clone());
        fs::write(sweep_non_empty.dir.join("work.rs"), "fn main() {}")?;

        let keep_other = |candidate: &std::path::Path| {
            candidate != sweep_empty.dir && candidate != sweep_non_empty.dir
        };
        sweep_inactive_scratch_dirs(keep_other, &empty_roots)?;

        assert!(!sweep_empty.dir.exists());
        assert!(sweep_non_empty.dir.join("work.rs").is_file());

        assert_eq!(
            remove_scratch_dir(&populated_dir.dir, &empty_roots)?,
            ScratchRemoval::Removed
        );
        assert!(!populated_dir.dir.exists());
        Ok(())
    }
}
