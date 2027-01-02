// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::fs::{File, Metadata};
use std::path::{Component, Path, PathBuf};

use beamshift_confined_fs::{ConfinedDir, ConfinedPathError, ConfinedRoot};

use super::StageEvidenceError;
use super::paths::{ParsedReferencePath, sanitize_evidence_filename};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EvidenceRoot {
    base: PathBuf,
    confined_subdir: PathBuf,
    mount_path: Option<PathBuf>,
}

impl EvidenceRoot {
    #[must_use]
    pub fn new(base: PathBuf) -> Self {
        Self {
            base,
            confined_subdir: PathBuf::new(),
            mount_path: None,
        }
    }

    #[must_use]
    pub fn confined_to(self, subdir: impl Into<PathBuf>) -> Self {
        Self {
            confined_subdir: subdir.into(),
            ..self
        }
    }

    #[must_use]
    pub fn mounted_at(self, mount_path: impl Into<PathBuf>) -> Self {
        Self {
            mount_path: Some(mount_path.into()),
            ..self
        }
    }
}

pub(super) struct OpenedEvidenceSource {
    pub(super) file: File,
    pub(super) metadata: Metadata,
    pub(super) filename: String,
}

struct PinnedEvidenceRoot<'a> {
    spec: &'a EvidenceRoot,
    resolved_base: PathBuf,
    dir: ConfinedDir,
}

impl<'a> PinnedEvidenceRoot<'a> {
    fn open(spec: &'a EvidenceRoot) -> Result<Self, ConfinedPathError> {
        let base_dir = ConfinedDir::open_nofollow(&spec.base)?;
        let resolved_base = base_dir.as_path().to_path_buf();
        let dir = descend_nofollow(base_dir, &spec.confined_subdir)?;
        Ok(Self {
            spec,
            resolved_base,
            dir,
        })
    }

    fn relative_path_of(&self, reference: &ParsedReferencePath) -> Option<PathBuf> {
        let absolute = match reference {
            ParsedReferencePath::Relative(relative) => return Some(relative.clone()),
            ParsedReferencePath::Absolute(absolute) => absolute,
        };
        if let Some(mount_path) = &self.spec.mount_path
            && let Ok(relative) = absolute.strip_prefix(mount_path)
        {
            return Some(relative.to_path_buf());
        }
        let base_relative = ConfinedRoot::open_nofollow(&self.resolved_base)
            .ok()?
            .relative_path_of_absolute(absolute)?;
        base_relative
            .strip_prefix(&self.spec.confined_subdir)
            .ok()
            .map(Path::to_path_buf)
    }

    fn open_regular_file(
        self,
        relative: &Path,
    ) -> Result<Option<(File, Metadata)>, StageEvidenceError> {
        let Some(name) = relative.file_name() else {
            return Err(StageEvidenceError::NotRegular);
        };
        let parents = relative.parent().unwrap_or(Path::new(""));
        let opened = descend_nofollow(self.dir, parents).and_then(|parent| {
            parent.verify_regular_file_nofollow(name)?;
            parent
                .open_regular_file_nofollow(name)
                .map_err(ConfinedPathError::Io)
        });
        match opened {
            Ok(Some(file)) => {
                let metadata = file.metadata().map_err(StageEvidenceError::ReadIo)?;
                Ok(Some((file, metadata)))
            }
            Ok(None) | Err(ConfinedPathError::NotFound) => Ok(None),
            Err(err) => Err(map_source_path_error(err)),
        }
    }
}

pub(super) fn open_evidence_source(
    reference: &ParsedReferencePath,
    roots: &[EvidenceRoot],
) -> Result<OpenedEvidenceSource, StageEvidenceError> {
    match open_exact_reference(reference, roots) {
        Err(StageEvidenceError::NotFound) => match reference.without_location_suffix() {
            Some(base_reference) => open_evidence_source(&base_reference, roots),
            None => Err(StageEvidenceError::NotFound),
        },
        outcome => outcome,
    }
}

fn open_exact_reference(
    reference: &ParsedReferencePath,
    roots: &[EvidenceRoot],
) -> Result<OpenedEvidenceSource, StageEvidenceError> {
    let mut inside_any_root = matches!(reference, ParsedReferencePath::Relative(_));
    for spec in roots {
        let root = match PinnedEvidenceRoot::open(spec) {
            Ok(root) => root,
            Err(ConfinedPathError::NotFound) => continue,
            Err(err) => return Err(map_source_path_error(err)),
        };
        let Some(relative) = root.relative_path_of(reference) else {
            continue;
        };
        inside_any_root = true;
        if let Some((file, metadata)) = root.open_regular_file(&relative)? {
            return Ok(OpenedEvidenceSource {
                file,
                metadata,
                filename: sanitize_evidence_filename(&relative),
            });
        }
    }
    Err(if inside_any_root {
        StageEvidenceError::NotFound
    } else {
        StageEvidenceError::OutsideRoot
    })
}

fn descend_nofollow(start: ConfinedDir, relative: &Path) -> Result<ConfinedDir, ConfinedPathError> {
    relative
        .components()
        .filter(|component| !matches!(component, Component::CurDir))
        .try_fold(start, |dir, component| {
            let name: &OsStr = match component {
                Component::Normal(name) => name,
                _ => return Err(ConfinedPathError::OutsideRoot),
            };
            dir.open_subdir_nofollow(name)
        })
}

fn map_source_path_error(err: ConfinedPathError) -> StageEvidenceError {
    match err {
        ConfinedPathError::NotFound => StageEvidenceError::NotFound,
        ConfinedPathError::Symlink => StageEvidenceError::Symlink,
        ConfinedPathError::OutsideRoot => StageEvidenceError::InvalidPath,
        ConfinedPathError::NotRegular | ConfinedPathError::NotDirectory(_) => {
            StageEvidenceError::NotRegular
        }
        ConfinedPathError::PermissionDenied(err) | ConfinedPathError::Io(err) => {
            StageEvidenceError::ReadIo(err)
        }
    }
}
