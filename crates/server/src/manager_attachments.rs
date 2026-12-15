// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use axum::body::Body;
use beamshift_confined_fs::{ConfinedDir, ConfinedFileMoveError, ConfinedPathError, ConfinedRoot};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::project::ProjectId;
use tracing::warn;
use uuid::Uuid;

use crate::attachment_media::sniff_file_media_type;
use crate::attachment_name::AttachmentFileName;
use crate::local_attachments::{StreamFileError, remove_tree_logged, stream_body_to_temp_file};

const PENDING_UPLOADS_SUBDIR: &str = "manager/pending-uploads";
const TEMP_UPLOADS_DIR: &str = ".tmp";
pub const WORKSPACE_ATTACHMENTS_DIR: &str = "attachments";
const SHORT_UPLOAD_ID_HEX_CHARS: usize = 8;

#[derive(Debug, Clone, Copy)]
enum InFlightOp {
    Claimed { delete_requested: bool },
    Deleting,
}

type InFlightMap = Arc<Mutex<HashMap<(Uuid, Uuid), InFlightOp>>>;

pub struct ManagerAttachmentStore {
    root: ConfinedRoot,
    in_flight: InFlightMap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedManagerAttachment {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
}

pub struct ClaimedBatch {
    attachments: Vec<ClaimedAttachment>,
    guard: Option<ClaimGuard>,
}

struct ClaimedAttachment {
    upload_id: Uuid,
    file_name: String,
    upload_dir: ConfinedDir,
}

pub struct MaterializedBatch {
    dest_dir: Option<ConfinedDir>,
    moved: Vec<MovedAttachment>,
    guard: Option<ClaimGuard>,
    committed: bool,
}

struct MovedAttachment {
    upload_dir: ConfinedDir,
    source_name: String,
    metadata: StoredAttachment,
}

struct ClaimGuard {
    in_flight: InFlightMap,
    entries: Vec<((Uuid, Uuid), PathBuf)>,
}

impl ClaimGuard {
    fn release_on_commit(mut self) {
        if self.entries.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.entries);
        let mut guard = lock_in_flight(&self.in_flight);
        for (key, _) in entries {
            if guard.remove(&key).is_none() {
                warn!(
                    project_id = %key.0,
                    attachment_id = %key.1,
                    "committed attachment claim was already absent from in-flight map"
                );
            }
        }
    }

    fn release_on_rollback(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.entries);
        let mut dirs_to_delete = Vec::new();
        {
            let mut guard = lock_in_flight(&self.in_flight);
            for (key, upload_dir) in entries {
                if let Some(InFlightOp::Claimed {
                    delete_requested: true,
                }) = guard.remove(&key)
                {
                    dirs_to_delete.push(upload_dir);
                }
            }
        }
        for dir in dirs_to_delete {
            remove_tree_sync_logged(&dir);
        }
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.release_on_rollback();
    }
}

struct DeleteGuard {
    in_flight: InFlightMap,
    key: (Uuid, Uuid),
}

impl Drop for DeleteGuard {
    fn drop(&mut self) {
        let mut guard = lock_in_flight(&self.in_flight);
        if guard.remove(&self.key).is_none() {
            warn!(
                project_id = %self.key.0,
                attachment_id = %self.key.1,
                "delete guard entry was already absent from in-flight map"
            );
        }
    }
}

impl ClaimedBatch {
    fn empty() -> Self {
        Self {
            attachments: Vec::new(),
            guard: None,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.attachments.is_empty()
    }

    pub fn materialize_into_workspace(
        mut self,
        workspace_dir: &Path,
    ) -> Result<MaterializedBatch, ManagerAttachmentMaterializeError> {
        if self.attachments.is_empty() {
            return Ok(MaterializedBatch::empty());
        }
        let workspace_handle = ConfinedDir::ensure_private(workspace_dir).map_err(|source| {
            ManagerAttachmentMaterializeError::Confined {
                path: workspace_dir.to_path_buf(),
                source,
            }
        })?;
        let attachments_dir = workspace_handle
            .ensure_private_subdir(OsStr::new(WORKSPACE_ATTACHMENTS_DIR))
            .map_err(|source| ManagerAttachmentMaterializeError::Confined {
                path: workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR),
                source,
            })?;
        let guard = self.guard.take();
        let attachments = std::mem::take(&mut self.attachments);

        let mut moved = Vec::with_capacity(attachments.len());
        for attachment in attachments {
            match move_file_non_overwriting(
                &attachment.upload_dir,
                &attachments_dir,
                &attachment.file_name,
                attachment.upload_id,
            ) {
                Ok(final_name) => {
                    let metadata = match inspect_materialized_file(
                        &attachments_dir,
                        &final_name,
                        &attachment.file_name,
                    ) {
                        Ok(metadata) => metadata,
                        Err(source) => {
                            let dest_path = attachments_dir.as_path().join(&final_name);
                            if let Err(rollback_err) = attachments_dir.move_regular_file_replacing(
                                OsStr::new(&final_name),
                                &attachment.upload_dir,
                                OsStr::new(&attachment.file_name),
                            ) {
                                warn!(
                                    source = %dest_path.display(),
                                    target = %attachment.upload_dir.as_path().join(&attachment.file_name).display(),
                                    err = %rollback_err,
                                    "failed to roll back materialized manager attachment after inspect error"
                                );
                            }
                            MaterializedBatch {
                                dest_dir: Some(attachments_dir),
                                moved,
                                guard,
                                committed: false,
                            }
                            .rollback();
                            return Err(ManagerAttachmentMaterializeError::InspectFile {
                                path: dest_path,
                                source,
                            });
                        }
                    };
                    moved.push(MovedAttachment {
                        upload_dir: attachment.upload_dir,
                        source_name: attachment.file_name,
                        metadata,
                    });
                }
                Err((dest_name, source)) => {
                    let source_path = attachment.upload_dir.as_path().join(&attachment.file_name);
                    let dest_path = attachments_dir.as_path().join(&dest_name);
                    MaterializedBatch {
                        dest_dir: Some(attachments_dir),
                        moved,
                        guard,
                        committed: false,
                    }
                    .rollback();
                    return Err(ManagerAttachmentMaterializeError::MoveFile {
                        source_path,
                        dest_path,
                        source,
                    });
                }
            }
        }

        Ok(MaterializedBatch {
            dest_dir: Some(attachments_dir),
            moved,
            guard,
            committed: false,
        })
    }
}

impl MaterializedBatch {
    fn empty() -> Self {
        Self {
            dest_dir: None,
            moved: Vec::new(),
            guard: None,
            committed: true,
        }
    }

    #[must_use]
    pub fn attachments(&self) -> Vec<StoredAttachment> {
        self.moved
            .iter()
            .map(|entry| entry.metadata.clone())
            .collect()
    }

    pub fn commit(mut self) {
        self.committed = true;
        drop(self.dest_dir.take());
        for entry in self.moved.drain(..) {
            let upload_dir = entry.upload_dir.as_path().to_path_buf();
            drop(entry.upload_dir);
            remove_tree_sync_logged(&upload_dir);
        }
        if let Some(guard) = self.guard.take() {
            guard.release_on_commit();
        }
    }

    pub fn rollback(mut self) {
        self.rollback_inner();
    }

    fn rollback_inner(&mut self) {
        if self.committed {
            return;
        }
        self.committed = true;
        if let Some(dest_dir) = self.dest_dir.take() {
            for entry in self.moved.drain(..).rev() {
                if let Err(err) = dest_dir.move_regular_file_replacing(
                    OsStr::new(&entry.metadata.storage_name),
                    &entry.upload_dir,
                    OsStr::new(&entry.source_name),
                ) {
                    warn!(
                        source = %dest_dir.as_path().join(&entry.metadata.storage_name).display(),
                        target = %entry.upload_dir.as_path().join(&entry.source_name).display(),
                        %err,
                        "failed to roll back materialized manager attachment"
                    );
                }
            }
        }
        if let Some(mut guard) = self.guard.take() {
            guard.release_on_rollback();
        }
    }
}

impl Drop for MaterializedBatch {
    fn drop(&mut self) {
        self.rollback_inner();
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentOpenError {
    PrepareDirectory {
        path: PathBuf,
        source: ConfinedPathError,
    },
    OpenRoot {
        path: PathBuf,
        source: ConfinedPathError,
    },
}

impl fmt::Display for ManagerAttachmentOpenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrepareDirectory { path, .. } => write!(
                formatter,
                "failed to prepare manager attachment directory {}",
                path.display()
            ),
            Self::OpenRoot { path, .. } => write!(
                formatter,
                "failed to open confined manager attachment root {}",
                path.display()
            ),
        }
    }
}

impl Error for ManagerAttachmentOpenError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PrepareDirectory { source, .. } | Self::OpenRoot { source, .. } => Some(source),
        }
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentStoreError {
    InvalidProjectId,
    Confined(ConfinedPathError),
    CreateFile { path: PathBuf, source: io::Error },
    ReceiveBody { source: axum::Error },
    WriteFile { path: PathBuf, source: io::Error },
    MoveIntoPlace { path: PathBuf, source: io::Error },
}

impl ManagerAttachmentStoreError {
    fn from_stream(err: StreamFileError) -> Self {
        match err {
            StreamFileError::CreateFile { path, source } => Self::CreateFile { path, source },
            StreamFileError::ReceiveBody { source } => Self::ReceiveBody { source },
            StreamFileError::WriteFile { path, source } => Self::WriteFile { path, source },
            StreamFileError::MoveIntoPlace { path, source } => Self::MoveIntoPlace { path, source },
        }
    }
}

impl fmt::Display for ManagerAttachmentStoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::Confined(err) => write!(formatter, "confined attachment path error: {err}"),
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

impl Error for ManagerAttachmentStoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidProjectId => None,
            Self::Confined(err) => Some(err),
            Self::CreateFile { source, .. }
            | Self::WriteFile { source, .. }
            | Self::MoveIntoPlace { source, .. } => Some(source),
            Self::ReceiveBody { source } => Some(source),
        }
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentDeleteError {
    InvalidProjectId,
    InvalidAttachmentId,
    Confined(ConfinedPathError),
}

impl fmt::Display for ManagerAttachmentDeleteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::InvalidAttachmentId => formatter.write_str("invalid attachment identifier"),
            Self::Confined(err) => write!(formatter, "confined attachment path error: {err}"),
        }
    }
}

impl Error for ManagerAttachmentDeleteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidProjectId | Self::InvalidAttachmentId => None,
            Self::Confined(err) => Some(err),
        }
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentResolveError {
    InvalidProjectId,
    InvalidAttachmentId {
        id: String,
    },
    DuplicateAttachmentId {
        id: String,
    },
    AttachmentNotFound {
        id: String,
    },
    UnexpectedDirectoryState {
        id: String,
        path: PathBuf,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
    Confined {
        id: String,
        source: ConfinedPathError,
    },
}

impl fmt::Display for ManagerAttachmentResolveError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::InvalidAttachmentId { id } => {
                write!(formatter, "invalid attachment identifier {id}")
            }
            Self::DuplicateAttachmentId { id } => {
                write!(formatter, "duplicate attachment identifier {id}")
            }
            Self::AttachmentNotFound { id } => write!(formatter, "attachment {id} not found"),
            Self::UnexpectedDirectoryState { id, path } => write!(
                formatter,
                "unexpected staging directory state for attachment {id} at {}",
                path.display()
            ),
            Self::Io { path, .. } => {
                write!(
                    formatter,
                    "failed to read attachment directory {}",
                    path.display()
                )
            }
            Self::Confined { id, .. } => {
                write!(formatter, "attachment {id} failed confinement check")
            }
        }
    }
}

impl Error for ManagerAttachmentResolveError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Io { source, .. } => Some(source),
            Self::Confined { source, .. } => Some(source),
            Self::InvalidProjectId
            | Self::InvalidAttachmentId { .. }
            | Self::DuplicateAttachmentId { .. }
            | Self::AttachmentNotFound { .. }
            | Self::UnexpectedDirectoryState { .. } => None,
        }
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentMaterializeError {
    Confined {
        path: PathBuf,
        source: ConfinedPathError,
    },
    MoveFile {
        source_path: PathBuf,
        dest_path: PathBuf,
        source: ConfinedFileMoveError,
    },
    InspectFile {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for ManagerAttachmentMaterializeError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Confined { path, .. } => write!(
                formatter,
                "manager attachment directory {} failed confinement check",
                path.display()
            ),
            Self::MoveFile {
                source_path,
                dest_path,
                ..
            } => write!(
                formatter,
                "failed to materialize attachment from {} to {}",
                source_path.display(),
                dest_path.display()
            ),
            Self::InspectFile { path, .. } => write!(
                formatter,
                "failed to inspect materialized attachment {}",
                path.display()
            ),
        }
    }
}

impl Error for ManagerAttachmentMaterializeError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Confined { source, .. } => Some(source),
            Self::MoveFile { source, .. } => Some(source),
            Self::InspectFile { source, .. } => Some(source),
        }
    }
}

#[derive(Debug)]
pub enum ManagerAttachmentRestageError {
    InvalidProjectId,
    NotFound,
    Confined {
        path: PathBuf,
        source: ConfinedPathError,
    },
    Io {
        path: PathBuf,
        source: io::Error,
    },
}

impl fmt::Display for ManagerAttachmentRestageError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InvalidProjectId => formatter.write_str("invalid project identifier"),
            Self::NotFound => formatter.write_str("workspace attachment not found"),
            Self::Confined { path, .. } => write!(
                formatter,
                "failed confinement check for {} during attachment restage",
                path.display()
            ),
            Self::Io { path, .. } => write!(
                formatter,
                "failed to restage workspace attachment {}",
                path.display()
            ),
        }
    }
}

impl Error for ManagerAttachmentRestageError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::InvalidProjectId | Self::NotFound => None,
            Self::Confined { source, .. } => Some(source),
            Self::Io { source, .. } => Some(source),
        }
    }
}

impl ManagerAttachmentStore {
    pub fn open_under_data_dir(data_dir: &Path) -> Result<Self, ManagerAttachmentOpenError> {
        Self::open(data_dir.join(PENDING_UPLOADS_SUBDIR))
    }

    pub fn open(root: PathBuf) -> Result<Self, ManagerAttachmentOpenError> {
        let dir = ConfinedDir::ensure_private(&root).map_err(|source| {
            ManagerAttachmentOpenError::PrepareDirectory {
                path: root.clone(),
                source,
            }
        })?;
        drop(
            dir.ensure_private_subdir(OsStr::new(TEMP_UPLOADS_DIR))
                .map_err(|source| ManagerAttachmentOpenError::PrepareDirectory {
                    path: root.join(TEMP_UPLOADS_DIR),
                    source,
                })?,
        );
        let confined = ConfinedRoot::open_nofollow(dir.as_path())
            .map_err(|source| ManagerAttachmentOpenError::OpenRoot { path: root, source })?;
        Ok(Self {
            root: confined,
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    pub async fn clear_all(&self) {
        let mut entries = match tokio::fs::read_dir(self.root.as_path()).await {
            Ok(entries) => entries,
            Err(err) => {
                warn!(
                    path = %self.root.as_path().display(),
                    %err,
                    "failed to list pending manager uploads during startup cleanup"
                );
                return;
            }
        };
        loop {
            match entries.next_entry().await {
                Ok(Some(entry)) => {
                    let path = entry.path();
                    match entry.file_type().await {
                        Ok(file_type) if file_type.is_dir() => remove_tree_logged(&path).await,
                        Ok(_) => {
                            if let Err(err) = tokio::fs::remove_file(&path).await
                                && err.kind() != io::ErrorKind::NotFound
                            {
                                warn!(
                                    path = %path.display(),
                                    %err,
                                    "failed to remove stale pending manager upload entry"
                                );
                            }
                        }
                        Err(err) => {
                            warn!(
                                path = %path.display(),
                                %err,
                                "failed to inspect pending manager upload entry"
                            );
                        }
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    warn!(
                        path = %self.root.as_path().display(),
                        %err,
                        "failed to read pending manager uploads directory"
                    );
                    break;
                }
            }
        }
    }

    pub async fn store(
        &self,
        project_id: &ProjectId,
        name: &AttachmentFileName,
        body: Body,
    ) -> Result<StagedManagerAttachment, ManagerAttachmentStoreError> {
        let project_uuid = Uuid::parse_str(project_id.as_str())
            .map_err(|_| ManagerAttachmentStoreError::InvalidProjectId)?;
        let upload_uuid = Uuid::new_v4();
        let temp_dir = self
            .root
            .open_dir_handle()
            .and_then(|root_dir| root_dir.ensure_private_subdir(OsStr::new(TEMP_UPLOADS_DIR)))
            .map_err(ManagerAttachmentStoreError::Confined)?;
        let temp_path = temp_dir.as_path().join(format!("{upload_uuid}.part"));
        drop(temp_dir);

        let streamed = stream_body_to_temp_file(temp_path, body)
            .await
            .map_err(ManagerAttachmentStoreError::from_stream)?;

        let upload_dir = self
            .root
            .open_dir_handle()
            .and_then(|root_dir| {
                let project_dir =
                    root_dir.ensure_private_subdir(OsStr::new(&project_uuid.to_string()))?;
                project_dir.ensure_private_subdir(OsStr::new(&upload_uuid.to_string()))
            })
            .map_err(ManagerAttachmentStoreError::Confined)?;
        let final_path = upload_dir.as_path().join(name.as_str());
        if let Err(err) = streamed.guard.move_into_place(&final_path).await {
            let upload_dir_path = upload_dir.as_path().to_path_buf();
            drop(upload_dir);
            remove_tree_logged(&upload_dir_path).await;
            return Err(ManagerAttachmentStoreError::from_stream(err));
        }

        Ok(StagedManagerAttachment {
            id: upload_uuid.to_string(),
            name: name.as_str().to_owned(),
            size_bytes: streamed.size_bytes,
        })
    }

    pub async fn delete(
        &self,
        project_id: &ProjectId,
        attachment_id: &str,
    ) -> Result<(), ManagerAttachmentDeleteError> {
        let project_uuid = Uuid::parse_str(project_id.as_str())
            .map_err(|_| ManagerAttachmentDeleteError::InvalidProjectId)?;
        let upload_uuid = Uuid::parse_str(attachment_id)
            .map_err(|_| ManagerAttachmentDeleteError::InvalidAttachmentId)?;
        let Some(delete_guard) = self.acquire_delete_guard((project_uuid, upload_uuid)) else {
            return Ok(());
        };
        let rel_dir = PathBuf::from(project_uuid.to_string()).join(upload_uuid.to_string());
        let upload_dir = match self.root.resolve_dir_nofollow(&rel_dir) {
            Ok(dir) => dir,
            Err(ConfinedPathError::NotFound) => return Ok(()),
            Err(err) => return Err(ManagerAttachmentDeleteError::Confined(err)),
        };
        remove_tree_logged(&upload_dir).await;
        drop(delete_guard);
        Ok(())
    }

    pub async fn delete_project(&self, project_id: &ProjectId) {
        let Ok(project_uuid) = Uuid::parse_str(project_id.as_str()) else {
            return;
        };
        let active_uploads: HashSet<Uuid> = {
            let mut guard = lock_in_flight(&self.in_flight);
            let mut active = Vec::new();
            for (&(pid, uid), op) in guard.iter_mut() {
                if pid == project_uuid {
                    active.push(uid);
                    if let InFlightOp::Claimed { delete_requested } = op {
                        *delete_requested = true;
                    }
                }
            }
            active.into_iter().collect()
        };
        let rel_dir = PathBuf::from(project_uuid.to_string());
        let project_dir = match self.root.resolve_dir_nofollow(&rel_dir) {
            Ok(dir) => dir,
            Err(ConfinedPathError::NotFound) => return,
            Err(err) => {
                warn!(
                    project_id = %project_id.as_str(),
                    %err,
                    "failed to resolve pending manager uploads directory for deleted project"
                );
                return;
            }
        };
        if active_uploads.is_empty() {
            remove_tree_logged(&project_dir).await;
            return;
        }
        let mut entries = match tokio::fs::read_dir(&project_dir).await {
            Ok(entries) => entries,
            Err(err) => {
                warn!(
                    path = %project_dir.display(),
                    %err,
                    "failed to list pending manager uploads for deleted project"
                );
                return;
            }
        };
        loop {
            match entries.next_entry().await {
                Ok(Some(entry)) => {
                    let is_active = entry
                        .file_name()
                        .to_str()
                        .and_then(|name| Uuid::parse_str(name).ok())
                        .is_some_and(|uid| active_uploads.contains(&uid));
                    if !is_active {
                        remove_tree_logged(&entry.path()).await;
                    }
                }
                Ok(None) => break,
                Err(err) => {
                    warn!(
                        path = %project_dir.display(),
                        %err,
                        "failed to read pending manager uploads for deleted project"
                    );
                    break;
                }
            }
        }
    }

    pub fn claim_batch(
        &self,
        project_id: &ProjectId,
        attachment_ids: &[String],
    ) -> Result<ClaimedBatch, ManagerAttachmentResolveError> {
        if attachment_ids.is_empty() {
            return Ok(ClaimedBatch::empty());
        }
        let project_uuid = Uuid::parse_str(project_id.as_str())
            .map_err(|_| ManagerAttachmentResolveError::InvalidProjectId)?;
        let project_segment = project_uuid.to_string();
        let mut seen = HashSet::with_capacity(attachment_ids.len());
        let mut parsed = Vec::with_capacity(attachment_ids.len());

        for raw_id in attachment_ids {
            let upload_uuid = Uuid::parse_str(raw_id).map_err(|_| {
                ManagerAttachmentResolveError::InvalidAttachmentId { id: raw_id.clone() }
            })?;
            if !seen.insert(upload_uuid) {
                return Err(ManagerAttachmentResolveError::DuplicateAttachmentId {
                    id: raw_id.clone(),
                });
            }
            parsed.push((raw_id, upload_uuid));
        }

        let guard = self.acquire_claim_guard(project_uuid, &project_segment, &parsed)?;
        let mut claimed = Vec::with_capacity(parsed.len());

        for (raw_id, upload_uuid) in parsed {
            let rel_dir = PathBuf::from(&project_segment).join(upload_uuid.to_string());
            let upload_dir = match self.root.open_dir_handle_nofollow(&rel_dir) {
                Ok(dir) => dir,
                Err(ConfinedPathError::NotFound) => {
                    return Err(ManagerAttachmentResolveError::AttachmentNotFound {
                        id: raw_id.clone(),
                    });
                }
                Err(source) => {
                    return Err(ManagerAttachmentResolveError::Confined {
                        id: raw_id.clone(),
                        source,
                    });
                }
            };
            let file_name = find_staged_file_name(&upload_dir, raw_id)?;
            match upload_dir.verify_regular_file_nofollow(OsStr::new(&file_name)) {
                Ok(()) => {}
                Err(ConfinedPathError::NotFound) => {
                    return Err(ManagerAttachmentResolveError::AttachmentNotFound {
                        id: raw_id.clone(),
                    });
                }
                Err(source) => {
                    return Err(ManagerAttachmentResolveError::Confined {
                        id: raw_id.clone(),
                        source,
                    });
                }
            }
            claimed.push(ClaimedAttachment {
                upload_id: upload_uuid,
                file_name,
                upload_dir,
            });
        }

        Ok(ClaimedBatch {
            attachments: claimed,
            guard: Some(guard),
        })
    }

    pub fn restage_from_workspace(
        &self,
        project_id: &ProjectId,
        workspace_dir: &Path,
        attachment: &StoredAttachment,
    ) -> Result<StagedManagerAttachment, ManagerAttachmentRestageError> {
        let project_uuid = Uuid::parse_str(project_id.as_str())
            .map_err(|_| ManagerAttachmentRestageError::InvalidProjectId)?;
        let workspace =
            ConfinedDir::open_nofollow(workspace_dir).map_err(|source| match source {
                ConfinedPathError::NotFound => ManagerAttachmentRestageError::NotFound,
                other => ManagerAttachmentRestageError::Confined {
                    path: workspace_dir.to_path_buf(),
                    source: other,
                },
            })?;
        let attachments_dir = workspace
            .open_subdir_nofollow(OsStr::new(WORKSPACE_ATTACHMENTS_DIR))
            .map_err(|source| match source {
                ConfinedPathError::NotFound => ManagerAttachmentRestageError::NotFound,
                other => ManagerAttachmentRestageError::Confined {
                    path: workspace_dir.join(WORKSPACE_ATTACHMENTS_DIR),
                    source: other,
                },
            })?;
        let source_path = attachments_dir.as_path().join(&attachment.storage_name);
        let mut source_file = attachments_dir
            .open_regular_file_nofollow(OsStr::new(&attachment.storage_name))
            .map_err(|source| ManagerAttachmentRestageError::Io {
                path: source_path.clone(),
                source,
            })?
            .ok_or(ManagerAttachmentRestageError::NotFound)?;

        let upload_uuid = Uuid::new_v4();
        let upload_dir = self
            .root
            .open_dir_handle()
            .and_then(|root_dir| {
                let project_dir =
                    root_dir.ensure_private_subdir(OsStr::new(&project_uuid.to_string()))?;
                project_dir.ensure_private_subdir(OsStr::new(&upload_uuid.to_string()))
            })
            .map_err(|source| ManagerAttachmentRestageError::Confined {
                path: self.root.as_path().to_path_buf(),
                source,
            })?;
        let safe_name = AttachmentFileName::sanitized_from_client_name(&attachment.display_name);
        let size_bytes = match upload_dir
            .write_new_private_file(OsStr::new(safe_name.as_str()), &mut source_file)
        {
            Ok(bytes) => bytes,
            Err(source) => {
                let upload_dir_path = upload_dir.as_path().to_path_buf();
                drop(upload_dir);
                remove_tree_sync_logged(&upload_dir_path);
                return Err(ManagerAttachmentRestageError::Io {
                    path: upload_dir_path.join(safe_name.as_str()),
                    source,
                });
            }
        };

        Ok(StagedManagerAttachment {
            id: upload_uuid.to_string(),
            name: safe_name.as_str().to_owned(),
            size_bytes,
        })
    }

    fn acquire_claim_guard(
        &self,
        project_uuid: Uuid,
        project_segment: &str,
        parsed: &[(&String, Uuid)],
    ) -> Result<ClaimGuard, ManagerAttachmentResolveError> {
        let mut guard = lock_in_flight(&self.in_flight);
        for &(raw_id, upload_uuid) in parsed {
            if guard.contains_key(&(project_uuid, upload_uuid)) {
                return Err(ManagerAttachmentResolveError::AttachmentNotFound {
                    id: raw_id.clone(),
                });
            }
        }
        let mut entries = Vec::with_capacity(parsed.len());
        for &(_, upload_uuid) in parsed {
            let key = (project_uuid, upload_uuid);
            if guard
                .insert(
                    key,
                    InFlightOp::Claimed {
                        delete_requested: false,
                    },
                )
                .is_some()
            {
                warn!(
                    project_id = %key.0,
                    attachment_id = %key.1,
                    "replaced unexpected existing in-flight attachment entry"
                );
            }
            let upload_dir = self
                .root
                .as_path()
                .join(project_segment)
                .join(upload_uuid.to_string());
            entries.push((key, upload_dir));
        }
        Ok(ClaimGuard {
            in_flight: Arc::clone(&self.in_flight),
            entries,
        })
    }

    fn acquire_delete_guard(&self, key: (Uuid, Uuid)) -> Option<DeleteGuard> {
        let mut guard = lock_in_flight(&self.in_flight);
        match guard.get_mut(&key) {
            Some(InFlightOp::Claimed { delete_requested }) => {
                *delete_requested = true;
                None
            }
            Some(InFlightOp::Deleting) => None,
            None => {
                if guard.insert(key, InFlightOp::Deleting).is_some() {
                    warn!(
                        project_id = %key.0,
                        attachment_id = %key.1,
                        "replaced unexpected existing in-flight attachment delete entry"
                    );
                }
                Some(DeleteGuard {
                    in_flight: Arc::clone(&self.in_flight),
                    key,
                })
            }
        }
    }
}

fn inspect_materialized_file(
    attachments_dir: &ConfinedDir,
    storage_name: &str,
    display_name: &str,
) -> io::Result<StoredAttachment> {
    let mut file = attachments_dir
        .open_regular_file_nofollow(OsStr::new(storage_name))?
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "materialized file missing"))?;
    let size_bytes = file.metadata()?.len();
    let media_type = sniff_file_media_type(&mut file, display_name)?;
    Ok(StoredAttachment {
        storage_name: storage_name.to_owned(),
        display_name: display_name.to_owned(),
        media_type: media_type.to_owned(),
        size_bytes,
    })
}

fn lock_in_flight(map: &InFlightMap) -> MutexGuard<'_, HashMap<(Uuid, Uuid), InFlightOp>> {
    map.lock().unwrap_or_else(PoisonError::into_inner)
}

fn find_staged_file_name(
    upload_dir: &ConfinedDir,
    raw_id: &str,
) -> Result<String, ManagerAttachmentResolveError> {
    let entries =
        upload_dir
            .list_entry_names()
            .map_err(|source| ManagerAttachmentResolveError::Io {
                path: upload_dir.as_path().to_path_buf(),
                source,
            })?;
    let mut found: Option<String> = None;
    for raw_name in entries {
        let Some(name) = raw_name.to_str().map(str::to_owned) else {
            return Err(ManagerAttachmentResolveError::UnexpectedDirectoryState {
                id: raw_id.to_owned(),
                path: upload_dir.as_path().to_path_buf(),
            });
        };
        if found.replace(name).is_some() {
            return Err(ManagerAttachmentResolveError::UnexpectedDirectoryState {
                id: raw_id.to_owned(),
                path: upload_dir.as_path().to_path_buf(),
            });
        }
    }
    found.ok_or_else(|| ManagerAttachmentResolveError::AttachmentNotFound {
        id: raw_id.to_owned(),
    })
}

fn collision_candidates(original: &str, upload_id: Uuid) -> [String; 3] {
    let full_hex = upload_id.simple().to_string();
    let short_hex = &full_hex[..SHORT_UPLOAD_ID_HEX_CHARS];
    [
        original.to_owned(),
        format_with_suffix(original, short_hex),
        format_with_suffix(original, &full_hex),
    ]
}

fn format_with_suffix(original: &str, suffix: &str) -> String {
    match split_stem_and_extension(original) {
        Some((stem, ext)) => format!("{stem}-{suffix}{ext}"),
        None => format!("{original}-{suffix}"),
    }
}

fn split_stem_and_extension(name: &str) -> Option<(&str, &str)> {
    let dot = name.rfind('.')?;
    if dot == 0 || dot + 1 >= name.len() {
        return None;
    }
    let stem = &name[..dot];
    if stem.len() > 4 && stem[stem.len() - 4..].eq_ignore_ascii_case(".tar") {
        let tar_dot = stem.len() - 4;
        return Some((&name[..tar_dot], &name[tar_dot..]));
    }
    Some((stem, &name[dot..]))
}

fn move_file_non_overwriting(
    src_dir: &ConfinedDir,
    dst_dir: &ConfinedDir,
    original_name: &str,
    upload_id: Uuid,
) -> Result<String, (String, ConfinedFileMoveError)> {
    let candidates = collision_candidates(original_name, upload_id);
    for candidate in candidates {
        match src_dir.move_regular_file_non_overwriting(
            OsStr::new(original_name),
            dst_dir,
            OsStr::new(&candidate),
        ) {
            Ok(()) => return Ok(candidate),
            Err(ConfinedFileMoveError::AlreadyExists) => {}
            Err(err) => return Err((candidate, err)),
        }
    }
    Err((
        format_with_suffix(original_name, &upload_id.simple().to_string()),
        ConfinedFileMoveError::AlreadyExists,
    ))
}

fn remove_tree_sync_logged(path: &Path) {
    if let Err(err) = fs::remove_dir_all(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove staged manager attachment directory"
        );
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use axum::body::Body;
    use beamshift_confined_fs::ConfinedPathError;
    use beamshift_core::project::ProjectId;
    use uuid::Uuid;

    use crate::attachment_name::AttachmentFileName;

    use super::{
        ManagerAttachmentDeleteError, ManagerAttachmentMaterializeError,
        ManagerAttachmentResolveError, ManagerAttachmentStore, ManagerAttachmentStoreError,
        format_with_suffix,
    };

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "beamshift-manager-attachments-{label}-{}",
                Uuid::new_v4()
            ));
            fs::create_dir_all(&path)?;
            Ok(Self { path })
        }
    }

    impl Drop for TempDirGuard {
        fn drop(&mut self) {
            if let Err(err) = fs::remove_dir_all(&self.path)
                && err.kind() != std::io::ErrorKind::NotFound
            {
                eprintln!("cleanup failed for {}: {err}", self.path.display());
            }
        }
    }

    #[tokio::test]
    async fn store_claim_materialize_and_disambiguate_collisions_deterministically()
    -> Result<(), String> {
        let root = TempDirGuard::new("roundtrip").map_err(|err| err.to_string())?;
        let pending_root = root.path.join("pending");
        let workspace_dir = root.path.join("workspace");
        let store = ManagerAttachmentStore::open(pending_root).map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());

        let name_a = AttachmentFileName::sanitized_from_client_name("design spec (final).png");
        assert_eq!(name_a.as_str(), "design_spec_final_.png");

        let first = store
            .store(&project_id, &name_a, Body::from("first-image-bytes"))
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(first.name, "design_spec_final_.png");
        assert_eq!(first.size_bytes, 17);

        let second = store
            .store(&project_id, &name_a, Body::from("second-image-bytes"))
            .await
            .map_err(|err| err.to_string())?;
        let second_uuid = Uuid::parse_str(&second.id).map_err(|err| err.to_string())?;
        let second_short = &second_uuid.simple().to_string()[..8];
        let expected_second_name = format!("design_spec_final_-{second_short}.png");

        let claimed = store
            .claim_batch(&project_id, &[first.id.clone(), second.id.clone()])
            .map_err(|err| err.to_string())?;
        let batch = claimed
            .materialize_into_workspace(&workspace_dir)
            .map_err(|err| err.to_string())?;
        let batch_names: Vec<String> = batch
            .attachments()
            .into_iter()
            .map(|entry| entry.storage_name)
            .collect();
        assert_eq!(
            batch_names,
            vec![
                String::from("design_spec_final_.png"),
                expected_second_name.clone(),
            ]
        );
        assert_eq!(
            batch.attachments()[1].display_name,
            "design_spec_final_.png"
        );
        assert_eq!(batch.attachments()[0].size_bytes, 17);
        assert_eq!(
            batch.attachments()[0].media_type,
            "application/octet-stream"
        );
        batch.commit();

        let disk_first = fs::read_to_string(
            workspace_dir
                .join("attachments")
                .join("design_spec_final_.png"),
        )
        .map_err(|err| err.to_string())?;
        let disk_second = fs::read_to_string(
            workspace_dir
                .join("attachments")
                .join(&expected_second_name),
        )
        .map_err(|err| err.to_string())?;
        assert_eq!(disk_first, "first-image-bytes");
        assert_eq!(disk_second, "second-image-bytes");

        let archive_name = AttachmentFileName::sanitized_from_client_name("archive.tar.gz");
        let arch_a = store
            .store(&project_id, &archive_name, Body::from("a"))
            .await
            .map_err(|err| err.to_string())?;
        let arch_b = store
            .store(&project_id, &archive_name, Body::from("b"))
            .await
            .map_err(|err| err.to_string())?;
        let arch_b_uuid = Uuid::parse_str(&arch_b.id).map_err(|err| err.to_string())?;
        let arch_b_short = &arch_b_uuid.simple().to_string()[..8];
        let arch_claimed = store
            .claim_batch(&project_id, &[arch_a.id, arch_b.id])
            .map_err(|err| err.to_string())?;
        let arch_batch = arch_claimed
            .materialize_into_workspace(&workspace_dir)
            .map_err(|err| err.to_string())?;
        let arch_names: Vec<String> = arch_batch
            .attachments()
            .into_iter()
            .map(|entry| entry.storage_name)
            .collect();
        assert_eq!(
            arch_names,
            vec![
                String::from("archive.tar.gz"),
                format!("archive-{arch_b_short}.tar.gz"),
            ]
        );
        arch_batch.commit();
        Ok(())
    }

    #[tokio::test]
    async fn rejects_traversal_invalid_uuids_duplicates_and_multi_file_dirs() -> Result<(), String>
    {
        let root = TempDirGuard::new("validation").map_err(|err| err.to_string())?;
        let pending_root = root.path.join("pending");
        let store =
            ManagerAttachmentStore::open(pending_root.clone()).map_err(|err| err.to_string())?;
        let good_project = ProjectId::new(Uuid::new_v4().to_string());
        let bad_project = ProjectId::new("../escape");
        let name = AttachmentFileName::sanitized_from_client_name("notes.txt");

        let bad_store = store.store(&bad_project, &name, Body::from("x")).await;
        assert!(matches!(
            bad_store,
            Err(ManagerAttachmentStoreError::InvalidProjectId)
        ));

        let bad_delete = store.delete(&good_project, "../escape").await;
        assert!(matches!(
            bad_delete,
            Err(ManagerAttachmentDeleteError::InvalidAttachmentId)
        ));

        let bad_delete_project = store
            .delete(&bad_project, &Uuid::new_v4().to_string())
            .await;
        assert!(matches!(
            bad_delete_project,
            Err(ManagerAttachmentDeleteError::InvalidProjectId)
        ));

        let staged = store
            .store(&good_project, &name, Body::from("hello"))
            .await
            .map_err(|err| err.to_string())?;

        let dup = store.claim_batch(&good_project, &[staged.id.clone(), staged.id.clone()]);
        assert!(matches!(
            dup,
            Err(ManagerAttachmentResolveError::DuplicateAttachmentId { .. })
        ));

        let missing = store.claim_batch(&good_project, &[Uuid::new_v4().to_string()]);
        assert!(matches!(
            missing,
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));

        let other_project = ProjectId::new(Uuid::new_v4().to_string());
        let cross_project = store.claim_batch(&other_project, std::slice::from_ref(&staged.id));
        assert!(matches!(
            cross_project,
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));

        let upload_dir = pending_root.join(good_project.as_str()).join(&staged.id);
        fs::write(upload_dir.join("unexpected.txt"), b"extra").map_err(|err| err.to_string())?;
        let corrupt = store.claim_batch(&good_project, &[staged.id]);
        assert!(matches!(
            corrupt,
            Err(ManagerAttachmentResolveError::UnexpectedDirectoryState { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn supports_dot_part_user_filename_end_to_end() -> Result<(), String> {
        let root = TempDirGuard::new("dot-part").map_err(|err| err.to_string())?;
        let store = ManagerAttachmentStore::open(root.path.join("pending"))
            .map_err(|err| err.to_string())?;
        let workspace_dir = root.path.join("workspace");
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name(".notes.part");
        assert_eq!(name.as_str(), ".notes.part");

        let staged = store
            .store(&project_id, &name, Body::from("part-file-body"))
            .await
            .map_err(|err| err.to_string())?;
        let claimed = store
            .claim_batch(&project_id, &[staged.id])
            .map_err(|err| err.to_string())?;
        let batch = claimed
            .materialize_into_workspace(&workspace_dir)
            .map_err(|err| err.to_string())?;
        assert_eq!(
            batch
                .attachments()
                .into_iter()
                .map(|entry| entry.storage_name)
                .collect::<Vec<_>>(),
            vec![String::from(".notes.part")]
        );
        batch.commit();

        let disk = fs::read_to_string(workspace_dir.join("attachments").join(".notes.part"))
            .map_err(|err| err.to_string())?;
        assert_eq!(disk, "part-file-body");
        Ok(())
    }

    #[tokio::test]
    async fn symlinked_attachments_dir_rejected_without_chmod_or_escape() -> Result<(), String> {
        let root = TempDirGuard::new("symlink-attachments").map_err(|err| err.to_string())?;
        let outside = root.path.join("outside");
        fs::create_dir_all(&outside).map_err(|err| err.to_string())?;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        let workspace_dir = root.path.join("workspace");
        fs::create_dir_all(&workspace_dir).map_err(|err| err.to_string())?;
        symlink(&outside, workspace_dir.join("attachments")).map_err(|err| err.to_string())?;

        let store = ManagerAttachmentStore::open(root.path.join("pending"))
            .map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("secret.txt");
        let staged = store
            .store(&project_id, &name, Body::from("payload"))
            .await
            .map_err(|err| err.to_string())?;

        let claimed = store
            .claim_batch(&project_id, std::slice::from_ref(&staged.id))
            .map_err(|err| err.to_string())?;
        let err = claimed.materialize_into_workspace(&workspace_dir);
        assert!(matches!(
            err,
            Err(ManagerAttachmentMaterializeError::Confined {
                source: ConfinedPathError::Symlink,
                ..
            })
        ));

        let outside_mode = fs::metadata(&outside)
            .map_err(|err| err.to_string())?
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(outside_mode, 0o755);
        assert!(!outside.join("secret.txt").exists());
        assert!(store.claim_batch(&project_id, &[staged.id]).is_ok());
        Ok(())
    }

    #[tokio::test]
    async fn serializes_concurrent_claims_and_racing_delete() -> Result<(), String> {
        let root = TempDirGuard::new("race").map_err(|err| err.to_string())?;
        let store = ManagerAttachmentStore::open(root.path.join("pending"))
            .map_err(|err| err.to_string())?;
        let workspace_dir = root.path.join("workspace");
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("race.txt");
        let staged = store
            .store(&project_id, &name, Body::from("content"))
            .await
            .map_err(|err| err.to_string())?;

        let first_claim = store
            .claim_batch(&project_id, std::slice::from_ref(&staged.id))
            .map_err(|err| err.to_string())?;
        let second_claim = store.claim_batch(&project_id, std::slice::from_ref(&staged.id));
        assert!(matches!(
            second_claim,
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));

        store
            .delete(&project_id, &staged.id)
            .await
            .map_err(|err| err.to_string())?;

        let batch = first_claim
            .materialize_into_workspace(&workspace_dir)
            .map_err(|err| err.to_string())?;
        batch.rollback();

        assert!(!workspace_dir.join("attachments").join("race.txt").exists());
        assert!(matches!(
            store.claim_batch(&project_id, &[staged.id]),
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn delete_project_and_clear_all_clean_pending_uploads() -> Result<(), String> {
        let root = TempDirGuard::new("cleanup").map_err(|err| err.to_string())?;
        let pending_root = root.path.join("pending");
        let store =
            ManagerAttachmentStore::open(pending_root.clone()).map_err(|err| err.to_string())?;
        let project_a = ProjectId::new(Uuid::new_v4().to_string());
        let project_b = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("report.pdf");

        let staged_a = store
            .store(&project_a, &name, Body::from("pdf-a"))
            .await
            .map_err(|err| err.to_string())?;
        let staged_b = store
            .store(&project_b, &name, Body::from("pdf-b"))
            .await
            .map_err(|err| err.to_string())?;

        store.delete_project(&project_a).await;
        assert!(!pending_root.join(project_a.as_str()).exists());
        assert!(matches!(
            store.claim_batch(&project_a, &[staged_a.id]),
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));
        assert!(
            store
                .claim_batch(&project_b, std::slice::from_ref(&staged_b.id))
                .is_ok()
        );

        store.clear_all().await;
        assert!(matches!(
            store.claim_batch(&project_b, &[staged_b.id]),
            Err(ManagerAttachmentResolveError::AttachmentNotFound { .. })
        ));
        Ok(())
    }

    #[tokio::test]
    async fn rollback_restores_staged_file_on_failure() -> Result<(), String> {
        let root = TempDirGuard::new("rollback").map_err(|err| err.to_string())?;
        let workspace_dir = root.path.join("workspace");
        let store = ManagerAttachmentStore::open(root.path.join("pending"))
            .map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("diagram.png");
        let staged = store
            .store(&project_id, &name, Body::from("pngdata"))
            .await
            .map_err(|err| err.to_string())?;
        let claimed = store
            .claim_batch(&project_id, std::slice::from_ref(&staged.id))
            .map_err(|err| err.to_string())?;
        let batch = claimed
            .materialize_into_workspace(&workspace_dir)
            .map_err(|err| err.to_string())?;
        batch.rollback();

        assert!(
            !workspace_dir
                .join("attachments")
                .join("diagram.png")
                .exists()
        );
        let reclaimed = store.claim_batch(&project_id, &[staged.id]);
        assert!(reclaimed.is_ok());
        Ok(())
    }

    #[test]
    fn formats_suffixes_for_simple_and_compound_extensions() {
        assert_eq!(
            format_with_suffix("shot.png", "abcd1234"),
            "shot-abcd1234.png"
        );
        assert_eq!(
            format_with_suffix("archive.tar.gz", "abcd1234"),
            "archive-abcd1234.tar.gz"
        );
        assert_eq!(
            format_with_suffix("backup.TAR.BZ2", "abcd1234"),
            "backup-abcd1234.TAR.BZ2"
        );
        assert_eq!(
            format_with_suffix(".notes.part", "abcd1234"),
            ".notes-abcd1234.part"
        );
        assert_eq!(format_with_suffix(".env", "abcd1234"), ".env-abcd1234");
        assert_eq!(format_with_suffix("README", "abcd1234"), "README-abcd1234");
    }

    #[test]
    fn restage_from_workspace_copies_regular_file_and_rejects_symlinks_and_missing()
    -> Result<(), String> {
        use beamshift_core::attachment::StoredAttachment;

        use super::ManagerAttachmentRestageError;

        let root = TempDirGuard::new("restage").map_err(|err| err.to_string())?;
        let pending_root = root.path.join("pending");
        let workspace_dir = root.path.join("workspace");
        let ws_att_dir = workspace_dir.join("attachments");
        fs::create_dir_all(&ws_att_dir).map_err(|err| err.to_string())?;
        fs::write(
            ws_att_dir.join("shot-1234.png"),
            b"\x89PNG\r\n\x1a\npayload",
        )
        .map_err(|err| err.to_string())?;
        symlink(
            ws_att_dir.join("shot-1234.png"),
            ws_att_dir.join("link.png"),
        )
        .map_err(|err| err.to_string())?;

        let store = ManagerAttachmentStore::open(pending_root).map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());

        let stored = StoredAttachment {
            storage_name: String::from("shot-1234.png"),
            display_name: String::from("shot.png"),
            media_type: String::from("image/png"),
            size_bytes: 15,
        };
        let restaged = store
            .restage_from_workspace(&project_id, &workspace_dir, &stored)
            .map_err(|err| err.to_string())?;
        assert_eq!(restaged.name, "shot.png");
        assert_eq!(restaged.size_bytes, 15);

        let claimed = store
            .claim_batch(&project_id, std::slice::from_ref(&restaged.id))
            .map_err(|err| err.to_string())?;
        let next_workspace = root.path.join("next-workspace");
        let batch = claimed
            .materialize_into_workspace(&next_workspace)
            .map_err(|err| err.to_string())?;
        assert_eq!(batch.attachments().len(), 1);
        assert_eq!(batch.attachments()[0].display_name, "shot.png");
        assert_eq!(batch.attachments()[0].media_type, "image/png");
        batch.commit();

        let symlink_att = StoredAttachment {
            storage_name: String::from("link.png"),
            display_name: String::from("link.png"),
            media_type: String::from("image/png"),
            size_bytes: 15,
        };
        assert!(matches!(
            store.restage_from_workspace(&project_id, &workspace_dir, &symlink_att),
            Err(ManagerAttachmentRestageError::NotFound)
        ));

        let missing_att = StoredAttachment {
            storage_name: String::from("missing.png"),
            display_name: String::from("missing.png"),
            media_type: String::from("image/png"),
            size_bytes: 15,
        };
        assert!(matches!(
            store.restage_from_workspace(&project_id, &workspace_dir, &missing_att),
            Err(ManagerAttachmentRestageError::NotFound)
        ));
        Ok(())
    }
}
