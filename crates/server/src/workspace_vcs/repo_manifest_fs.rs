// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::time::SystemTime;

const MAX_MANIFEST_BYTES: usize = 4 * 1024 * 1024;
const MAX_SYMLINK_HOPS: usize = 8;

#[derive(Debug)]
pub(crate) enum RepoManifestError {
    MissingManifest {
        path: PathBuf,
    },
    OutsideRepoRoot {
        path: PathBuf,
    },
    SymlinkLoop {
        path: PathBuf,
    },
    IncludeDepthExceeded {
        include: String,
    },
    IncludeCycle {
        path: PathBuf,
    },
    TooManyManifestFiles,
    FileTooLarge {
        path: PathBuf,
    },
    UnsafeProjectPath {
        raw: String,
    },
    ReadIo {
        path: PathBuf,
        source: io::Error,
    },
    XmlParse {
        path: PathBuf,
        source: roxmltree::Error,
    },
}

impl fmt::Display for RepoManifestError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingManifest { path } => {
                write!(formatter, "Missing .repo manifest file {}", path.display())
            }
            Self::OutsideRepoRoot { path } => {
                write!(
                    formatter,
                    "Manifest path escapes .repo root: {}",
                    path.display()
                )
            }
            Self::SymlinkLoop { path } => {
                write!(
                    formatter,
                    "Manifest symlink loop detected at {}",
                    path.display()
                )
            }
            Self::IncludeDepthExceeded { include } => {
                write!(formatter, "Manifest include depth exceeded at '{include}'.")
            }
            Self::IncludeCycle { path } => {
                write!(
                    formatter,
                    "Circular manifest include detected at {}",
                    path.display()
                )
            }
            Self::TooManyManifestFiles => {
                formatter.write_str("Manifest include count exceeded safety limit.")
            }
            Self::FileTooLarge { path } => {
                write!(
                    formatter,
                    "Manifest XML exceeds maximum size: {}",
                    path.display()
                )
            }
            Self::UnsafeProjectPath { raw } => {
                write!(formatter, "Unsafe project path in .repo manifest: '{raw}'")
            }
            Self::ReadIo { path, source } => {
                write!(
                    formatter,
                    "Failed to read manifest {}: {source}",
                    path.display()
                )
            }
            Self::XmlParse { path, source } => {
                write!(
                    formatter,
                    "Failed to parse manifest XML {}: {source}",
                    path.display()
                )
            }
        }
    }
}

impl Error for RepoManifestError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ReadIo { source, .. } => Some(source),
            Self::XmlParse { source, .. } => Some(source),
            Self::MissingManifest { .. }
            | Self::OutsideRepoRoot { .. }
            | Self::SymlinkLoop { .. }
            | Self::IncludeDepthExceeded { .. }
            | Self::IncludeCycle { .. }
            | Self::TooManyManifestFiles
            | Self::FileTooLarge { .. }
            | Self::UnsafeProjectPath { .. } => None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct FileStatStamp {
    pub(crate) mtime: Option<SystemTime>,
    pub(crate) len: u64,
}

pub(super) fn resolve_include_target(
    allowed_roots: &[PathBuf],
    manifests_root: &Path,
    current_dir: &Path,
    include_name: &str,
) -> Result<PathBuf, RepoManifestError> {
    let rel = normalize_manifest_include_path(include_name)?;
    let manifests_boundary = resolve_confined_manifests_dir(allowed_roots, manifests_root)?;
    let current_in_allowed = fs::canonicalize(current_dir)
        .ok()
        .filter(|canon| is_within_any_root(canon, allowed_roots));

    if let Some(canon_current) = current_in_allowed.as_deref() {
        let candidate_in_current = canon_current.join(&rel);
        if fs::symlink_metadata(&candidate_in_current).is_ok() {
            let current_roots: Vec<PathBuf> = match manifests_boundary.as_ref() {
                Some(boundary) if canon_current.starts_with(boundary) => vec![boundary.clone()],
                _ => allowed_roots.to_vec(),
            };
            return resolve_confined_manifest_file(&current_roots, &candidate_in_current);
        }
    }

    if let Some(boundary) = manifests_boundary {
        let candidate_in_manifests = boundary.join(&rel);
        return resolve_confined_manifest_file(&[boundary], &candidate_in_manifests);
    }

    let candidate = manifests_root.join(&rel);
    resolve_confined_manifest_file(allowed_roots, &candidate)
}

fn resolve_confined_manifests_dir(
    allowed_roots: &[PathBuf],
    manifests_root: &Path,
) -> Result<Option<PathBuf>, RepoManifestError> {
    match fs::symlink_metadata(manifests_root) {
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(source) => Err(RepoManifestError::ReadIo {
            path: manifests_root.to_path_buf(),
            source,
        }),
        Ok(_) => {
            let canonical =
                fs::canonicalize(manifests_root).map_err(|source| RepoManifestError::ReadIo {
                    path: manifests_root.to_path_buf(),
                    source,
                })?;
            if !is_within_any_root(&canonical, allowed_roots) {
                return Err(RepoManifestError::OutsideRepoRoot { path: canonical });
            }
            if !canonical.is_dir() {
                return Err(RepoManifestError::MissingManifest { path: canonical });
            }
            Ok(Some(canonical))
        }
    }
}

pub(super) fn is_within_any_root(path: &Path, allowed_roots: &[PathBuf]) -> bool {
    allowed_roots.iter().any(|root| path.starts_with(root))
}

fn normalize_manifest_include_path(raw: &str) -> Result<PathBuf, RepoManifestError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(RepoManifestError::OutsideRepoRoot {
            path: PathBuf::from(raw),
        });
    }
    let mut out = PathBuf::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(seg) => out.push(seg),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RepoManifestError::OutsideRepoRoot {
                    path: PathBuf::from(raw),
                });
            }
        }
    }
    if out.as_os_str().is_empty() {
        return Err(RepoManifestError::OutsideRepoRoot {
            path: PathBuf::from(raw),
        });
    }
    Ok(out)
}

pub(crate) fn normalize_repo_rel_path(raw: &str) -> Result<String, RepoManifestError> {
    let trimmed = raw.trim();
    if trimmed.is_empty()
        || trimmed.starts_with('/')
        || trimmed.contains('\\')
        || trimmed.chars().any(char::is_control)
    {
        return Err(RepoManifestError::UnsafeProjectPath {
            raw: raw.to_owned(),
        });
    }
    let mut segments = Vec::new();
    for component in Path::new(trimmed).components() {
        match component {
            Component::Normal(seg) => {
                let Some(text) = seg.to_str() else {
                    return Err(RepoManifestError::UnsafeProjectPath {
                        raw: raw.to_owned(),
                    });
                };
                if text.is_empty() || text == "." || text == ".." {
                    return Err(RepoManifestError::UnsafeProjectPath {
                        raw: raw.to_owned(),
                    });
                }
                segments.push(text);
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(RepoManifestError::UnsafeProjectPath {
                    raw: raw.to_owned(),
                });
            }
        }
    }
    if segments.is_empty() || matches!(segments[0], ".git" | ".repo") {
        return Err(RepoManifestError::UnsafeProjectPath {
            raw: raw.to_owned(),
        });
    }
    Ok(segments.join("/"))
}

pub(super) fn resolve_confined_manifest_file(
    allowed_roots: &[PathBuf],
    candidate: &Path,
) -> Result<PathBuf, RepoManifestError> {
    if allowed_roots.is_empty() {
        return Err(RepoManifestError::OutsideRepoRoot {
            path: candidate.to_path_buf(),
        });
    }
    let fallback_parent = &allowed_roots[0];
    let mut current = candidate.to_path_buf();
    for _ in 0..=MAX_SYMLINK_HOPS {
        let meta = fs::symlink_metadata(&current).map_err(|source| {
            if source.kind() == io::ErrorKind::NotFound {
                RepoManifestError::MissingManifest {
                    path: current.clone(),
                }
            } else {
                RepoManifestError::ReadIo {
                    path: current.clone(),
                    source,
                }
            }
        })?;
        if meta.file_type().is_symlink() {
            let link_target =
                fs::read_link(&current).map_err(|source| RepoManifestError::ReadIo {
                    path: current.clone(),
                    source,
                })?;
            let next = if link_target.is_absolute() {
                link_target
            } else {
                current
                    .parent()
                    .unwrap_or(fallback_parent)
                    .join(link_target)
            };
            current = next;
            continue;
        }
        let canonical_file =
            fs::canonicalize(&current).map_err(|source| RepoManifestError::ReadIo {
                path: current.clone(),
                source,
            })?;
        if !is_within_any_root(&canonical_file, allowed_roots) {
            return Err(RepoManifestError::OutsideRepoRoot {
                path: canonical_file,
            });
        }
        if !meta.file_type().is_file() {
            return Err(RepoManifestError::MissingManifest {
                path: canonical_file,
            });
        }
        return Ok(canonical_file);
    }
    Err(RepoManifestError::SymlinkLoop {
        path: candidate.to_path_buf(),
    })
}

pub(super) fn read_bounded_regular_file(path: &Path) -> Result<String, RepoManifestError> {
    let meta = fs::symlink_metadata(path).map_err(|source| RepoManifestError::ReadIo {
        path: path.to_path_buf(),
        source,
    })?;
    if !meta.file_type().is_file() {
        return Err(RepoManifestError::MissingManifest {
            path: path.to_path_buf(),
        });
    }
    if meta.len() > u64::try_from(MAX_MANIFEST_BYTES).unwrap_or(u64::MAX) {
        return Err(RepoManifestError::FileTooLarge {
            path: path.to_path_buf(),
        });
    }
    let file = File::open(path).map_err(|source| RepoManifestError::ReadIo {
        path: path.to_path_buf(),
        source,
    })?;
    let mut bytes = Vec::new();
    let max_read = u64::try_from(MAX_MANIFEST_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
    let read_len = file
        .take(max_read)
        .read_to_end(&mut bytes)
        .map_err(|source| RepoManifestError::ReadIo {
            path: path.to_path_buf(),
            source,
        })?;
    if read_len > MAX_MANIFEST_BYTES {
        return Err(RepoManifestError::FileTooLarge {
            path: path.to_path_buf(),
        });
    }
    String::from_utf8(bytes).map_err(|err| RepoManifestError::ReadIo {
        path: path.to_path_buf(),
        source: io::Error::new(io::ErrorKind::InvalidData, err),
    })
}

pub(super) fn is_xml_filename(name: &str) -> bool {
    Path::new(name)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case("xml"))
}

pub(super) fn stat_stamp_nofollow(path: &Path) -> Option<FileStatStamp> {
    let meta = fs::symlink_metadata(path).ok()?;
    Some(FileStatStamp {
        mtime: meta.modified().ok(),
        len: meta.len(),
    })
}
