// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::sync::Mutex as StdMutex;

use beamshift_actor::lock_unpoison;
use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};
use beamshift_contracts::llm::Modality;
use beamshift_ledger::projection::MediaReference;
use sha2::{Digest, Sha256};
use tracing::debug;

use crate::manager_attachments::WORKSPACE_ATTACHMENTS_DIR;

pub const MEDIA_FALLBACK_HANDLER_VERSION: u32 = 1;
const DEFAULT_FALLBACK_CACHE_ENTRIES: usize = 256;
const MAX_TEXT_FALLBACK_BYTES: usize = 16 * 1024;

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MediaObjectKey {
    pub object_key: String,
    pub handler_version: u32,
}

impl MediaObjectKey {
    #[must_use]
    pub fn for_reference(storage_name: &str) -> Self {
        Self {
            object_key: storage_name.to_owned(),
            handler_version: MEDIA_FALLBACK_HANDLER_VERSION,
        }
    }

    #[must_use]
    pub fn for_inline(media_type: &str, bytes: &[u8]) -> Self {
        let mut hasher = Sha256::new();
        hasher.update(media_type.as_bytes());
        hasher.update([0]);
        hasher.update(bytes);
        let digest = hasher.finalize();
        let mut hex = String::with_capacity(7 + digest.len() * 2);
        hex.push_str("sha256:");
        for byte in digest {
            use std::fmt::Write;
            if write!(&mut hex, "{byte:02x}").is_err() {
                debug!("failed to format media digest hex byte");
            }
        }
        Self {
            object_key: hex,
            handler_version: MEDIA_FALLBACK_HANDLER_VERSION,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaDemotionReason {
    UnsupportedModality,
    UnsupportedNativePdf,
    ExceedsImageCountLimit,
    ExceedsCombinedMediaLimit,
    ExceedsItemByteLimit,
    ExceedsRequestByteBudget,
    UnreadableReference,
}

impl MediaDemotionReason {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnsupportedModality => "modality not supported by active model",
            Self::UnsupportedNativePdf => "native PDF input not supported by active model",
            Self::ExceedsImageCountLimit => "older media demoted to fit model image limit",
            Self::ExceedsCombinedMediaLimit => {
                "older media demoted to fit model image/document limit"
            }
            Self::ExceedsItemByteLimit => "media exceeds per-item byte limit",
            Self::ExceedsRequestByteBudget => "media exceeds total request media byte budget",
            Self::UnreadableReference => "attachment payload could not be read",
        }
    }
}

#[derive(Debug)]
pub enum MediaResolveError {
    InvalidName {
        name: String,
    },
    Confined {
        path: PathBuf,
        source: ConfinedPathError,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
    MissingWorkspace,
}

impl fmt::Display for MediaResolveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidName { name } => {
                write!(formatter, "invalid attachment storage name: {name}")
            }
            Self::Confined { path, source } => {
                write!(
                    formatter,
                    "confined path error for {}: {source}",
                    path.display()
                )
            }
            Self::Io { path, source } => {
                write!(
                    formatter,
                    "failed to read media {}: {source}",
                    path.display()
                )
            }
            Self::MissingWorkspace => formatter.write_str("conversation workspace is unavailable"),
        }
    }
}

impl Error for MediaResolveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Confined { source, .. } => Some(source),
            Self::Io { source, .. } => Some(source),
            Self::InvalidName { .. } | Self::MissingWorkspace => None,
        }
    }
}

struct FallbackCacheInner {
    max_entries: usize,
    entries: HashMap<MediaObjectKey, String>,
    order: VecDeque<MediaObjectKey>,
}

pub struct MediaFallbackCache {
    inner: StdMutex<FallbackCacheInner>,
}

impl Default for MediaFallbackCache {
    fn default() -> Self {
        Self::new(DEFAULT_FALLBACK_CACHE_ENTRIES)
    }
}

impl MediaFallbackCache {
    #[must_use]
    pub fn new(max_entries: usize) -> Self {
        Self {
            inner: StdMutex::new(FallbackCacheInner {
                max_entries,
                entries: HashMap::new(),
                order: VecDeque::new(),
            }),
        }
    }

    #[must_use]
    pub fn get(&self, key: &MediaObjectKey) -> Option<String> {
        lock_unpoison(&self.inner).entries.get(key).cloned()
    }

    pub fn insert(&self, key: MediaObjectKey, value: String) {
        let mut guard = lock_unpoison(&self.inner);
        if guard.max_entries == 0 {
            return;
        }
        if let Some(slot) = guard.entries.get_mut(&key) {
            *slot = value;
            return;
        }
        while guard.entries.len() >= guard.max_entries {
            let Some(evicted) = guard.order.pop_front() else {
                break;
            };
            if guard.entries.remove(&evicted).is_none() {
                debug!("evicted media fallback key was already absent");
            }
        }
        guard.order.push_back(key.clone());
        if guard.entries.insert(key, value).is_some() {
            debug!("replaced media fallback cache entry");
        }
    }
}

pub struct FallbackInput<'a> {
    pub object_key: &'a str,
    pub display_name: &'a str,
    pub media_type: &'a str,
    pub size_bytes: u64,
    pub modality: Modality,
    pub reason: MediaDemotionReason,
    pub inline_bytes: Option<&'a [u8]>,
}

pub trait MediaTransportResolver: Send + Sync {
    fn resolve_reference(&self, reference: &MediaReference) -> Result<Vec<u8>, MediaResolveError>;

    fn build_fallback(&self, input: &FallbackInput<'_>) -> String {
        default_media_fallback(input)
    }
}

#[must_use]
pub fn default_media_fallback(input: &FallbackInput<'_>) -> String {
    if input.media_type.starts_with("text/")
        && let Some(bytes) = input.inline_bytes
    {
        let slice = &bytes[..bytes.len().min(MAX_TEXT_FALLBACK_BYTES)];
        if let Ok(text) = std::str::from_utf8(slice) {
            let truncated = if bytes.len() > MAX_TEXT_FALLBACK_BYTES {
                " [truncated]"
            } else {
                ""
            };
            return format!(
                "[Attachment text fallback: {} ({}, {} bytes){truncated}]\n{text}",
                input.display_name, input.media_type, input.size_bytes
            );
        }
    }
    format!(
        "[Demoted {} attachment: {} ({}, {} bytes) — {}]",
        input.modality,
        input.display_name,
        input.media_type,
        input.size_bytes,
        input.reason.as_str()
    )
}

pub struct WorkspaceMediaTransportResolver {
    workspace_dir: Option<PathBuf>,
}

impl WorkspaceMediaTransportResolver {
    #[must_use]
    pub const fn new(workspace_dir: Option<PathBuf>) -> Self {
        Self { workspace_dir }
    }

    fn open_attachment_bytes(&self, storage_name: &str) -> Result<Vec<u8>, MediaResolveError> {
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
        let Some(mut file) = dir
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
        let mut bytes = Vec::new();
        let read_bytes = file
            .read_to_end(&mut bytes)
            .map_err(|source| MediaResolveError::Io {
                path: file_path,
                source,
            })?;
        debug!(read_bytes, "loaded workspace attachment bytes");
        Ok(bytes)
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
    fn resolve_reference(&self, reference: &MediaReference) -> Result<Vec<u8>, MediaResolveError> {
        self.open_attachment_bytes(&reference.storage_name)
    }

    fn build_fallback(&self, input: &FallbackInput<'_>) -> String {
        if input.inline_bytes.is_none()
            && input.media_type.starts_with("text/")
            && let Ok(bytes) = self.open_attachment_bytes(input.object_key)
        {
            let with_bytes = FallbackInput {
                inline_bytes: Some(&bytes),
                ..*input
            };
            return default_media_fallback(&with_bytes);
        }
        default_media_fallback(input)
    }
}
