// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};

use axum::body::Body;
use beamshift_confined_fs::resolve_existing_path;
use beamshift_core::terminal::TabId;
use futures_util::StreamExt;
use tokio::fs::{self, File, OpenOptions};
use tokio::io::AsyncWriteExt;
use tracing::warn;

use crate::attachment_name::AttachmentFileName;

pub(crate) const PRIVATE_DIR_MODE: u32 = 0o700;
const PRIVATE_FILE_MODE: u32 = 0o600;

pub(crate) struct StreamedTempFile {
    pub guard: PartialFileGuard,
    pub size_bytes: u64,
}

pub(crate) enum StreamFileError {
    CreateFile { path: PathBuf, source: io::Error },
    ReceiveBody { source: axum::Error },
    WriteFile { path: PathBuf, source: io::Error },
    MoveIntoPlace { path: PathBuf, source: io::Error },
}

pub struct LocalAttachmentStore {
    root: PathBuf,
}

#[derive(Debug)]
pub enum LocalAttachmentError {
    CreateDirectory { path: PathBuf, source: io::Error },
    ResolveDirectory { path: PathBuf, source: io::Error },
    CreateFile { path: PathBuf, source: io::Error },
    ReceiveBody { source: axum::Error },
    WriteFile { path: PathBuf, source: io::Error },
    MoveIntoPlace { path: PathBuf, source: io::Error },
}

impl fmt::Display for LocalAttachmentError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CreateDirectory { path, .. } => write!(
                formatter,
                "failed to create upload directory {}",
                path.display()
            ),
            Self::ResolveDirectory { path, .. } => write!(
                formatter,
                "failed to resolve the absolute path of upload directory {}",
                path.display()
            ),
            Self::CreateFile { path, .. } => {
                write!(formatter, "failed to create upload file {}", path.display())
            }
            Self::ReceiveBody { .. } => formatter.write_str("upload body ended with an error"),
            Self::WriteFile { path, .. } => {
                write!(formatter, "failed to write upload file {}", path.display())
            }
            Self::MoveIntoPlace { path, .. } => write!(
                formatter,
                "failed to move finished upload to {}",
                path.display()
            ),
        }
    }
}

impl Error for LocalAttachmentError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CreateDirectory { source, .. }
            | Self::ResolveDirectory { source, .. }
            | Self::CreateFile { source, .. }
            | Self::WriteFile { source, .. }
            | Self::MoveIntoPlace { source, .. } => Some(source),
            Self::ReceiveBody { source } => Some(source),
        }
    }
}

impl LocalAttachmentError {
    fn from_stream(err: StreamFileError) -> Self {
        match err {
            StreamFileError::CreateFile { path, source } => Self::CreateFile { path, source },
            StreamFileError::ReceiveBody { source } => Self::ReceiveBody { source },
            StreamFileError::WriteFile { path, source } => Self::WriteFile { path, source },
            StreamFileError::MoveIntoPlace { path, source } => Self::MoveIntoPlace { path, source },
        }
    }
}

impl LocalAttachmentStore {
    pub fn open(root: PathBuf) -> Result<Self, LocalAttachmentError> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(PRIVATE_DIR_MODE)
            .create(&root)
            .map_err(|source| LocalAttachmentError::CreateDirectory {
                path: root.clone(),
                source,
            })?;
        let root = resolve_existing_path(&root)
            .map_err(|source| LocalAttachmentError::ResolveDirectory { path: root, source })?;
        Ok(Self { root })
    }

    pub async fn store(
        &self,
        tab_id: &TabId,
        name: &AttachmentFileName,
        body: Body,
    ) -> Result<PathBuf, LocalAttachmentError> {
        let tab_dir = self.tab_dir(tab_id);
        ensure_private_dir_async(&tab_dir).await?;
        let temp_path = tab_dir.join(format!(".{name}.part"));
        let streamed = stream_body_to_temp_file(temp_path, body)
            .await
            .map_err(LocalAttachmentError::from_stream)?;
        let final_path = tab_dir.join(name.as_str());
        streamed
            .guard
            .move_into_place(&final_path)
            .await
            .map_err(LocalAttachmentError::from_stream)?;
        Ok(final_path)
    }

    pub async fn discard(&self, tab_id: &TabId, name: &AttachmentFileName) {
        let stored = self.tab_dir(tab_id).join(name.as_str());
        if let Err(err) = fs::remove_file(&stored).await
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!(path = %stored.display(), %err, "failed to remove discarded upload");
        }
    }

    pub async fn release_tab(&self, tab_id: &TabId) {
        remove_tree_logged(&self.tab_dir(tab_id)).await;
    }

    pub async fn retain_tabs(&self, is_kept: impl Fn(&TabId) -> bool) {
        let mut entries = match fs::read_dir(&self.root).await {
            Ok(entries) => entries,
            Err(err) => {
                warn!(path = %self.root.display(), %err, "failed to list uploaded attachments");
                return;
            }
        };
        loop {
            match entries.next_entry().await {
                Ok(Some(entry)) => {
                    let owned_by_live_tab = entry
                        .file_name()
                        .to_str()
                        .is_some_and(|name| is_kept(&TabId::new(name)));
                    if !owned_by_live_tab {
                        remove_tree_logged(&entry.path()).await;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    warn!(path = %self.root.display(), %err, "failed to list uploaded attachments");
                    break;
                }
            }
        }
    }

    fn tab_dir(&self, tab_id: &TabId) -> PathBuf {
        self.root.join(tab_id.as_str())
    }
}

struct PartialUpload {
    file: File,
    guard: PartialFileGuard,
}

impl PartialUpload {
    async fn create(path: PathBuf) -> Result<Self, StreamFileError> {
        let file = OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(PRIVATE_FILE_MODE)
            .open(&path)
            .await
            .map_err(|source| StreamFileError::CreateFile {
                path: path.clone(),
                source,
            })?;
        Ok(Self {
            file,
            guard: PartialFileGuard { path, moved: false },
        })
    }
}

pub(crate) struct PartialFileGuard {
    path: PathBuf,
    moved: bool,
}

impl PartialFileGuard {
    pub(crate) async fn move_into_place(
        mut self,
        final_path: &Path,
    ) -> Result<(), StreamFileError> {
        fs::rename(&self.path, final_path).await.map_err(|source| {
            StreamFileError::MoveIntoPlace {
                path: final_path.to_path_buf(),
                source,
            }
        })?;
        self.moved = true;
        Ok(())
    }
}

impl Drop for PartialFileGuard {
    fn drop(&mut self) {
        if self.moved {
            return;
        }
        if let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            warn!(path = %self.path.display(), %err, "failed to remove unfinished upload");
        }
    }
}

async fn ensure_private_dir_async(dir: &Path) -> Result<(), LocalAttachmentError> {
    fs::DirBuilder::new()
        .recursive(true)
        .mode(PRIVATE_DIR_MODE)
        .create(dir)
        .await
        .map_err(|source| LocalAttachmentError::CreateDirectory {
            path: dir.to_path_buf(),
            source,
        })
}

pub(crate) async fn stream_body_to_temp_file(
    temp_path: PathBuf,
    body: Body,
) -> Result<StreamedTempFile, StreamFileError> {
    let PartialUpload { mut file, guard } = PartialUpload::create(temp_path).await?;
    let mut size_bytes = 0_u64;
    let mut chunks = body.into_data_stream();
    while let Some(chunk) = chunks.next().await {
        let bytes = chunk.map_err(|source| StreamFileError::ReceiveBody { source })?;
        file.write_all(&bytes)
            .await
            .map_err(|source| StreamFileError::WriteFile {
                path: guard.path.clone(),
                source,
            })?;
        let chunk_len = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
        size_bytes = size_bytes.saturating_add(chunk_len);
    }
    file.flush()
        .await
        .map_err(|source| StreamFileError::WriteFile {
            path: guard.path.clone(),
            source,
        })?;
    drop(file);
    Ok(StreamedTempFile { guard, size_bytes })
}

pub(crate) async fn remove_tree_logged(path: &Path) {
    if let Err(err) = fs::remove_dir_all(path).await
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(path = %path.display(), %err, "failed to remove uploaded attachments");
    }
}
