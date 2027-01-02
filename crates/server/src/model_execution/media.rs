// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;

use beamshift_actor::lock_unpoison;
use beamshift_confined_fs::ConfinedPathError;
use beamshift_contracts::llm::Modality;
use beamshift_core::ledger::ConversationId;
use beamshift_ledger::projection::MediaReference;
use sha2::{Digest, Sha256};
use tracing::debug;

pub use super::media_fs::WorkspaceMediaTransportResolver;

pub const MEDIA_FALLBACK_HANDLER_VERSION: u32 = 1;
pub const MAX_INLINE_MEDIA_BYTES: u64 = 20 * 1024 * 1024;
pub const MAX_TEXT_FALLBACK_BYTES: usize = 16 * 1024;
const DEFAULT_FALLBACK_CACHE_ENTRIES: usize = 256;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct MediaReferenceStat {
    pub size_bytes: u64,
    pub modified_ns: Option<i128>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaResolvedAttachment {
    pub bytes: Vec<u8>,
    pub stat: MediaReferenceStat,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct MediaObjectKey {
    pub conversation_id: ConversationId,
    pub object_key: String,
    pub file_size: u64,
    pub file_mtime_ns: Option<i128>,
    pub demotion_reason: MediaDemotionReason,
    pub handler_version: u32,
}

impl MediaObjectKey {
    #[must_use]
    pub fn for_reference(
        conversation_id: ConversationId,
        storage_name: &str,
        stat: MediaReferenceStat,
        demotion_reason: MediaDemotionReason,
    ) -> Self {
        Self {
            conversation_id,
            object_key: storage_name.to_owned(),
            file_size: stat.size_bytes,
            file_mtime_ns: stat.modified_ns,
            demotion_reason,
            handler_version: MEDIA_FALLBACK_HANDLER_VERSION,
        }
    }

    #[must_use]
    pub fn for_inline(
        conversation_id: ConversationId,
        media_type: &str,
        bytes: &[u8],
        demotion_reason: MediaDemotionReason,
    ) -> Self {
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
            conversation_id,
            object_key: hex,
            file_size: u64::try_from(bytes.len()).unwrap_or(u64::MAX),
            file_mtime_ns: None,
            demotion_reason,
            handler_version: MEDIA_FALLBACK_HANDLER_VERSION,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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

    #[must_use]
    pub const fn is_cacheable(self) -> bool {
        !matches!(self, Self::UnreadableReference)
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
    TooLarge {
        path: PathBuf,
        actual_bytes: u64,
        max_bytes: u64,
        stat: MediaReferenceStat,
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
            Self::TooLarge {
                path,
                actual_bytes,
                max_bytes,
                ..
            } => write!(
                formatter,
                "media {} ({actual_bytes} bytes) exceeds limit of {max_bytes} bytes",
                path.display()
            ),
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
            Self::InvalidName { .. } | Self::TooLarge { .. } | Self::MissingWorkspace => None,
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
        if !key.demotion_reason.is_cacheable() {
            return;
        }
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

    pub fn forget_conversation(&self, conversation_id: ConversationId) {
        let mut guard = lock_unpoison(&self.inner);
        let before = guard.entries.len();
        guard
            .entries
            .retain(|key, _| key.conversation_id != conversation_id);
        let removed = before.saturating_sub(guard.entries.len());
        if removed > 0 {
            guard
                .order
                .retain(|key| key.conversation_id != conversation_id);
            debug!(
                conversation_id = conversation_id.as_i64(),
                removed, "evicted media fallback cache entries for forgotten conversation"
            );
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
    fn stat_reference(
        &self,
        reference: &MediaReference,
    ) -> Result<MediaReferenceStat, MediaResolveError> {
        Ok(MediaReferenceStat {
            size_bytes: reference.size_bytes,
            modified_ns: None,
        })
    }

    fn resolve_reference(
        &self,
        reference: &MediaReference,
        max_bytes: u64,
    ) -> Result<MediaResolvedAttachment, MediaResolveError>;

    fn build_fallback(&self, input: &FallbackInput<'_>) -> String {
        default_media_fallback(input)
    }
}

fn prefix_utf8_on_char_boundary(bytes: &[u8], max_bytes: usize) -> Option<(&str, bool)> {
    let over_limit = bytes.len() > max_bytes;
    let slice = &bytes[..bytes.len().min(max_bytes)];
    match std::str::from_utf8(slice) {
        Ok(text) => Some((text, over_limit)),
        Err(err) => {
            if err.error_len().is_none() {
                let valid = std::str::from_utf8(&slice[..err.valid_up_to()]).ok()?;
                Some((valid, true))
            } else {
                None
            }
        }
    }
}

#[must_use]
pub fn default_media_fallback(input: &FallbackInput<'_>) -> String {
    if input
        .media_type
        .trim()
        .to_ascii_lowercase()
        .starts_with("text/")
        && let Some(bytes) = input.inline_bytes
        && let Some((text, prefix_truncated)) =
            prefix_utf8_on_char_boundary(bytes, MAX_TEXT_FALLBACK_BYTES)
    {
        let valid_len = u64::try_from(text.len()).unwrap_or(u64::MAX);
        let truncated = if prefix_truncated || input.size_bytes > valid_len {
            " [truncated]"
        } else {
            ""
        };
        return format!(
            "[Attachment text fallback: {} ({}, {} bytes){truncated}]\n{text}",
            input.display_name, input.media_type, input.size_bytes
        );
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
