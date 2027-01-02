// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};
use beamshift_ledger::projection::MediaReference;
use tracing::debug;

use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;

use super::media::{
    FallbackInput, MAX_TEXT_FALLBACK_BYTES, MediaReferenceStat, MediaResolveError,
    MediaResolvedAttachment, MediaTransportResolver, default_media_fallback,
};

pub struct WorkspaceMediaTransportResolver {
    workspace_dir: Option<PathBuf>,
}

impl WorkspaceMediaTransportResolver {
    #[must_use]
    pub const fn new(workspace_dir: Option<PathBuf>) -> Self {
        Self { workspace_dir }
    }

    fn open_attachment_file(
        &self,
        storage_name: &str,
    ) -> Result<(File, PathBuf, MediaReferenceStat), MediaResolveError> {
        let Some(workspace_dir) = self.workspace_dir.as_deref() else {
            return Err(MediaResolveError::MissingWorkspace);
        };
        if !is_valid_storage_name(storage_name) {
            return Err(MediaResolveError::InvalidName {
                name: storage_name.to_owned(),
            });
        }
        let attachments_path = workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR);
        let dir = open_attachments_dir(workspace_dir, &attachments_path)?;
        let file_path = attachments_path.join(storage_name);
        let Some(file) = dir
            .open_regular_file_nofollow(OsStr::new(storage_name))
            .map_err(|source| MediaResolveError::Io {
                path: file_path.clone(),
                source,
            })?
        else {
            return Err(MediaResolveError::Confined {
                path: file_path,
                source: ConfinedPathError::NotFound,
            });
        };
        let meta = file.metadata().map_err(|source| MediaResolveError::Io {
            path: file_path.clone(),
            source,
        })?;
        let modified_ns = meta
            .modified()
            .ok()
            .and_then(|ts| ts.duration_since(UNIX_EPOCH).ok())
            .and_then(|dur| i128::try_from(dur.as_nanos()).ok());
        let stat = MediaReferenceStat {
            size_bytes: meta.len(),
            modified_ns,
        };
        Ok((file, file_path, stat))
    }

    fn open_attachment_bytes_bounded(
        &self,
        storage_name: &str,
        max_bytes: u64,
    ) -> Result<MediaResolvedAttachment, MediaResolveError> {
        let (file, file_path, stat) = self.open_attachment_file(storage_name)?;
        if stat.size_bytes > max_bytes {
            return Err(MediaResolveError::TooLarge {
                path: file_path,
                actual_bytes: stat.size_bytes,
                max_bytes,
                stat,
            });
        }
        let read_cap = max_bytes.saturating_add(1);
        let initial_cap = usize::try_from(stat.size_bytes.min(max_bytes)).unwrap_or(0);
        let mut bytes = Vec::with_capacity(initial_cap);
        let read_bytes = file
            .take(read_cap)
            .read_to_end(&mut bytes)
            .map_err(|source| MediaResolveError::Io {
                path: file_path.clone(),
                source,
            })?;
        let actual_len = u64::try_from(read_bytes).unwrap_or(u64::MAX);
        if actual_len > max_bytes {
            return Err(MediaResolveError::TooLarge {
                path: file_path,
                actual_bytes: actual_len,
                max_bytes,
                stat: MediaReferenceStat {
                    size_bytes: actual_len,
                    modified_ns: stat.modified_ns,
                },
            });
        }
        debug!(read_bytes, "loaded bounded workspace attachment bytes");
        Ok(MediaResolvedAttachment {
            bytes,
            stat: MediaReferenceStat {
                size_bytes: actual_len,
                modified_ns: stat.modified_ns,
            },
        })
    }

    fn open_text_fallback_prefix(
        &self,
        storage_name: &str,
    ) -> Result<(Vec<u8>, MediaReferenceStat), MediaResolveError> {
        let (file, file_path, stat) = self.open_attachment_file(storage_name)?;
        let cap = u64::try_from(MAX_TEXT_FALLBACK_BYTES.saturating_add(1)).unwrap_or(u64::MAX);
        let mut bytes = Vec::with_capacity(MAX_TEXT_FALLBACK_BYTES.saturating_add(1));
        let read_bytes =
            file.take(cap)
                .read_to_end(&mut bytes)
                .map_err(|source| MediaResolveError::Io {
                    path: file_path,
                    source,
                })?;
        debug!(read_bytes, "loaded bounded workspace text fallback prefix");
        Ok((bytes, stat))
    }
}

fn is_valid_storage_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.contains('\0')
}

fn open_attachments_dir(
    workspace_dir: &Path,
    attachments_path: &Path,
) -> Result<ConfinedDir, MediaResolveError> {
    let root = ConfinedDir::open_nofollow(workspace_dir).map_err(|source| {
        MediaResolveError::Confined {
            path: workspace_dir.to_path_buf(),
            source,
        }
    })?;
    root.open_subdir_nofollow(OsStr::new(WORKSPACE_ATTACHMENTS_DIR))
        .map_err(|source| MediaResolveError::Confined {
            path: attachments_path.to_path_buf(),
            source,
        })
}

impl MediaTransportResolver for WorkspaceMediaTransportResolver {
    fn stat_reference(
        &self,
        reference: &MediaReference,
    ) -> Result<MediaReferenceStat, MediaResolveError> {
        let (_, _, stat) = self.open_attachment_file(&reference.storage_name)?;
        Ok(stat)
    }

    fn resolve_reference(
        &self,
        reference: &MediaReference,
        max_bytes: u64,
    ) -> Result<MediaResolvedAttachment, MediaResolveError> {
        self.open_attachment_bytes_bounded(&reference.storage_name, max_bytes)
    }

    fn build_fallback(&self, input: &FallbackInput<'_>) -> String {
        if input.inline_bytes.is_none()
            && input
                .media_type
                .trim()
                .to_ascii_lowercase()
                .starts_with("text/")
            && let Ok((bytes, stat)) = self.open_text_fallback_prefix(input.object_key)
        {
            let with_bytes = FallbackInput {
                size_bytes: stat.size_bytes,
                inline_bytes: Some(&bytes),
                ..*input
            };
            return default_media_fallback(&with_bytes);
        }
        default_media_fallback(input)
    }
}
