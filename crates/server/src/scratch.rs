// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::env;
use std::error::Error;
use std::fmt;
use std::fs::{self, Metadata};
use std::io;
use std::iter;
use std::os::unix::fs::MetadataExt;
use std::path::{Component, Path, PathBuf};

use beamshift_confined_fs::{resolve_existing_path, resolve_with_existing_parent};
use beamshift_contracts::ScratchSummary;
use beamshift_core::terminal::ScratchSession;
use tracing::warn;
use uuid::Uuid;

use crate::private_files::{self, PreviousAccess};

const SCRATCH_ROOT_PREFIX: &str = "beamshift-scratch";
const OWN_PROCESS_DIR: &str = "/proc/self";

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
            | Self::CreateSessionDir { source, .. } => Some(source),
            Self::RootIsSymlink { .. }
            | Self::RootNotDirectory { .. }
            | Self::RootWrongOwner { .. }
            | Self::InvalidSessionDir { .. } => None,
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
}

pub fn create_scratch_session() -> Result<ScratchSession, ScratchError> {
    let root = prepare_scratch_root()?;
    loop {
        let [
            adjective_high,
            adjective_low,
            noun_high,
            noun_low,
            suffix_high,
            suffix_low,
            ..,
        ] = *Uuid::new_v4().as_bytes();
        let pair_name = format!(
            "{}-{}",
            pick_word(NAME_ADJECTIVES, [adjective_high, adjective_low]),
            pick_word(NAME_NOUNS, [noun_high, noun_low])
        );
        if let Some(session) = try_create_session_dir(&root, &pair_name)? {
            return Ok(session);
        }
        let suffixed_name = format!("{pair_name}-{suffix_high:02x}{suffix_low:02x}");
        if let Some(session) = try_create_session_dir(&root, &suffixed_name)? {
            return Ok(session);
        }
    }
}

pub fn ensure_scratch_dir_exists(
    path: &Path,
    project_roots: &ProjectRoots,
) -> Result<ScratchSession, ScratchError> {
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
    match fs::symlink_metadata(&canonical_dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return Err(ScratchError::InvalidSessionDir { dir: canonical_dir });
            }
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            match private_files::create_new_private_dir(&canonical_dir) {
                Ok(()) => {}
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
    }
    if resolve_with_existing_parent(&canonical_dir).as_deref() != Some(canonical_dir.as_path()) {
        return Err(ScratchError::InvalidSessionDir { dir: canonical_dir });
    }
    Ok(ScratchSession {
        name: name.to_owned(),
        dir: canonical_dir,
    })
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
    Some(ScratchSummary {
        name: session.name.clone(),
        path: session.dir.to_str()?.to_owned(),
    })
}

fn sweep_scratch_entry(
    dir: &Path,
    is_active: &impl Fn(&Path) -> bool,
    project_roots: &ProjectRoots,
) {
    let is_real_dir = fs::symlink_metadata(dir).is_ok_and(|metadata| metadata.is_dir());
    if !is_real_dir || is_active(dir) || project_roots.holds_project_inside(dir) {
        return;
    }
    if let Err(err) = fs::remove_dir_all(dir) {
        warn!(path = %dir.display(), %err, "failed to remove inactive scratch session folder");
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
