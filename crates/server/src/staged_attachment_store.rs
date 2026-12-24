// SPDX-License-Identifier: AGPL-3.0-only

mod error;
mod guards;
mod materialize;
mod persistence;
#[cfg(test)]
mod tests;

use std::collections::{HashMap, HashSet};
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use beamshift_confined_fs::{ConfinedDir, ConfinedPathError, ConfinedRoot};
use beamshift_core::project::ProjectId;
use tracing::warn;
use uuid::Uuid;

use crate::attachment_name::AttachmentFileName;
use crate::local_attachments::{remove_tree_logged, stream_body_to_temp_file};

pub use error::{
    StagedAttachmentDeleteError, StagedAttachmentMaterializeError, StagedAttachmentOpenError,
    StagedAttachmentResolveError, StagedAttachmentStoreError,
};
use guards::{
    ClaimGuard, DeleteGuardAcquisition, InFlightMap, acquire_delete_guard,
    mark_project_claims_for_delete,
};
use materialize::ClaimedAttachment;
#[cfg(test)]
use materialize::format_with_suffix;
pub use materialize::{ClaimedStagedBatch, MaterializedStagedBatch};
pub(crate) use persistence::metadata_path_for;
use persistence::{
    META_DIR, clean_temp_uploads_dir, prune_expired_entries, remove_metadata_sidecar_async,
    remove_project_metadata, write_metadata_sidecar,
};

const TEMP_UPLOADS_DIR: &str = ".tmp";
pub const DEFAULT_STAGED_ATTACHMENT_TTL: Duration = Duration::from_hours(24);
pub const STAGED_ATTACHMENT_CLEANUP_INTERVAL: Duration = Duration::from_hours(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedAttachmentOwner<'a> {
    Project(&'a ProjectId),
    Scratch,
}

impl<'a> StagedAttachmentOwner<'a> {
    #[must_use]
    pub fn from_project_id(project_id: Option<&'a ProjectId>) -> Self {
        match project_id {
            Some(pid) => Self::Project(pid),
            None => Self::Scratch,
        }
    }

    pub(crate) fn bucket_uuid(self) -> Option<Uuid> {
        match self {
            Self::Project(project_id) => Uuid::parse_str(project_id.as_str()).ok(),
            Self::Scratch => Some(Uuid::nil()),
        }
    }
}

pub struct StagedAttachmentStore {
    root: ConfinedRoot,
    in_flight: InFlightMap,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StagedAttachment {
    pub id: String,
    pub name: String,
    pub size_bytes: u64,
}

pub struct OpenedPendingAttachment {
    pub upload_dir: ConfinedDir,
    pub file_name: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PendingDeleteOutcome {
    Deleted,
    DeferredToClaim,
    AlreadyDeleting,
    NotFound,
}

impl StagedAttachmentStore {
    pub fn open(pending_path: PathBuf) -> Result<Self, StagedAttachmentOpenError> {
        let dir = ConfinedDir::ensure_private(&pending_path).map_err(|source| {
            StagedAttachmentOpenError::PrepareDirectory {
                path: pending_path.clone(),
                source,
            }
        })?;
        drop(
            dir.ensure_private_subdir(OsStr::new(TEMP_UPLOADS_DIR))
                .map_err(|source| StagedAttachmentOpenError::PrepareDirectory {
                    path: pending_path.join(TEMP_UPLOADS_DIR),
                    source,
                })?,
        );
        drop(
            dir.ensure_private_subdir(OsStr::new(META_DIR))
                .map_err(|source| StagedAttachmentOpenError::PrepareDirectory {
                    path: pending_path.join(META_DIR),
                    source,
                })?,
        );
        let root = ConfinedRoot::open_nofollow(dir.as_path()).map_err(|source| {
            StagedAttachmentOpenError::OpenRoot {
                path: pending_path,
                source,
            }
        })?;
        Ok(Self {
            root,
            in_flight: Arc::new(Mutex::new(HashMap::new())),
        })
    }

    #[must_use]
    pub const fn pending_root(&self) -> &ConfinedRoot {
        &self.root
    }

    pub async fn reconcile_startup(&self, max_age: Duration) {
        self.reconcile_startup_at(SystemTime::now(), max_age).await;
    }

    pub async fn reconcile_startup_at(&self, now: SystemTime, max_age: Duration) {
        clean_temp_uploads_dir(self.root.as_path()).await;
        self.prune_expired_at(now, max_age).await;
    }

    pub async fn prune_expired(&self, max_age: Duration) {
        self.prune_expired_at(SystemTime::now(), max_age).await;
    }

    pub async fn prune_expired_at(&self, now: SystemTime, max_age: Duration) {
        prune_expired_entries(&self.root, &self.in_flight, now, max_age).await;
    }

    pub(crate) fn write_staged_metadata(
        &self,
        project_uuid: Uuid,
        upload_uuid: Uuid,
        name: &str,
        size_bytes: u64,
    ) -> Result<(), StagedAttachmentStoreError> {
        write_metadata_sidecar(
            &self.root,
            project_uuid,
            upload_uuid,
            name,
            size_bytes,
            SystemTime::now(),
        )
    }

    pub async fn store(
        &self,
        project_id: &ProjectId,
        name: &AttachmentFileName,
        body: Body,
    ) -> Result<StagedAttachment, StagedAttachmentStoreError> {
        self.store_for_owner(StagedAttachmentOwner::Project(project_id), name, body)
            .await
    }

    pub async fn store_for_owner(
        &self,
        owner: StagedAttachmentOwner<'_>,
        name: &AttachmentFileName,
        body: Body,
    ) -> Result<StagedAttachment, StagedAttachmentStoreError> {
        let project_uuid = owner
            .bucket_uuid()
            .ok_or(StagedAttachmentStoreError::InvalidProjectId)?;
        let upload_uuid = Uuid::new_v4();
        let temp_dir = self
            .root
            .open_dir_handle()
            .and_then(|root_dir| root_dir.ensure_private_subdir(OsStr::new(TEMP_UPLOADS_DIR)))
            .map_err(StagedAttachmentStoreError::Confined)?;
        let temp_path = temp_dir.as_path().join(format!("{upload_uuid}.part"));
        drop(temp_dir);

        let streamed = stream_body_to_temp_file(temp_path, body)
            .await
            .map_err(StagedAttachmentStoreError::from_stream)?;

        let upload_dir = self
            .root
            .open_dir_handle()
            .and_then(|root_dir| {
                let project_dir =
                    root_dir.ensure_private_subdir(OsStr::new(&project_uuid.to_string()))?;
                project_dir.ensure_private_subdir(OsStr::new(&upload_uuid.to_string()))
            })
            .map_err(StagedAttachmentStoreError::Confined)?;
        let final_path = upload_dir.as_path().join(name.as_str());
        if let Err(err) = streamed.guard.move_into_place(&final_path).await {
            let upload_dir_path = upload_dir.as_path().to_path_buf();
            drop(upload_dir);
            remove_tree_logged(&upload_dir_path).await;
            if let Some(parent) = upload_dir_path.parent() {
                remove_dir_if_empty(parent);
            }
            return Err(StagedAttachmentStoreError::from_stream(err));
        }
        if let Err(err) = self.write_staged_metadata(
            project_uuid,
            upload_uuid,
            name.as_str(),
            streamed.size_bytes,
        ) {
            let upload_dir_path = upload_dir.as_path().to_path_buf();
            drop(upload_dir);
            remove_tree_logged(&upload_dir_path).await;
            if let Some(parent) = upload_dir_path.parent() {
                remove_dir_if_empty(parent);
            }
            return Err(err);
        }

        Ok(StagedAttachment {
            id: upload_uuid.to_string(),
            name: name.as_str().to_owned(),
            size_bytes: streamed.size_bytes,
        })
    }

    pub async fn delete_pending(
        &self,
        project_id: &ProjectId,
        attachment_id: &str,
    ) -> Result<PendingDeleteOutcome, StagedAttachmentDeleteError> {
        self.delete_pending_for_owner(StagedAttachmentOwner::Project(project_id), attachment_id)
            .await
    }

    pub async fn delete_pending_for_owner(
        &self,
        owner: StagedAttachmentOwner<'_>,
        attachment_id: &str,
    ) -> Result<PendingDeleteOutcome, StagedAttachmentDeleteError> {
        let project_uuid = owner
            .bucket_uuid()
            .ok_or(StagedAttachmentDeleteError::InvalidProjectId)?;
        let upload_uuid = Uuid::parse_str(attachment_id)
            .map_err(|_| StagedAttachmentDeleteError::InvalidAttachmentId)?;
        let delete_guard = match acquire_delete_guard(&self.in_flight, (project_uuid, upload_uuid))
        {
            DeleteGuardAcquisition::Acquired(guard) => guard,
            DeleteGuardAcquisition::DeferredToClaim => {
                return Ok(PendingDeleteOutcome::DeferredToClaim);
            }
            DeleteGuardAcquisition::AlreadyDeleting => {
                return Ok(PendingDeleteOutcome::AlreadyDeleting);
            }
        };
        let rel_dir = PathBuf::from(project_uuid.to_string()).join(upload_uuid.to_string());
        let upload_dir = match self.root.resolve_dir_nofollow(&rel_dir) {
            Ok(dir) => dir,
            Err(ConfinedPathError::NotFound) => return Ok(PendingDeleteOutcome::NotFound),
            Err(err) => return Err(StagedAttachmentDeleteError::Confined(err)),
        };
        remove_tree_logged(&upload_dir).await;
        if let Some(parent) = upload_dir.parent() {
            remove_dir_if_empty(parent);
        }
        remove_metadata_sidecar_async(self.root.as_path(), project_uuid, upload_uuid).await;
        drop(delete_guard);
        Ok(PendingDeleteOutcome::Deleted)
    }

    pub async fn delete_project_pending(&self, project_id: &ProjectId) {
        let Ok(project_uuid) = Uuid::parse_str(project_id.as_str()) else {
            return;
        };
        let active_uploads = mark_project_claims_for_delete(&self.in_flight, project_uuid);
        let rel_dir = PathBuf::from(project_uuid.to_string());
        let project_dir = match self.root.resolve_dir_nofollow(&rel_dir) {
            Ok(dir) => dir,
            Err(ConfinedPathError::NotFound) => return,
            Err(err) => {
                warn!(
                    project_id = project_id.as_str(),
                    %err,
                    "failed to resolve pending uploads directory for deleted project"
                );
                return;
            }
        };
        if active_uploads.is_empty() {
            remove_tree_logged(&project_dir).await;
        } else {
            remove_inactive_pending_entries(&project_dir, &active_uploads).await;
            remove_dir_if_empty(&project_dir);
        }
        remove_project_metadata(&self.root, project_uuid, &active_uploads).await;
    }

    #[cfg(test)]
    pub fn open_pending(
        &self,
        project_id: &ProjectId,
        attachment_id: &str,
    ) -> Result<OpenedPendingAttachment, StagedAttachmentResolveError> {
        self.open_pending_for_owner(StagedAttachmentOwner::Project(project_id), attachment_id)
    }

    pub fn open_pending_for_owner(
        &self,
        owner: StagedAttachmentOwner<'_>,
        attachment_id: &str,
    ) -> Result<OpenedPendingAttachment, StagedAttachmentResolveError> {
        let project_uuid = owner
            .bucket_uuid()
            .ok_or(StagedAttachmentResolveError::InvalidProjectId)?;
        let upload_uuid = Uuid::parse_str(attachment_id).map_err(|_| {
            StagedAttachmentResolveError::InvalidAttachmentId {
                id: attachment_id.to_owned(),
            }
        })?;
        let rel_dir = PathBuf::from(project_uuid.to_string()).join(upload_uuid.to_string());
        let upload_dir = match self.root.open_dir_handle_nofollow(&rel_dir) {
            Ok(dir) => dir,
            Err(ConfinedPathError::NotFound) => {
                return Err(StagedAttachmentResolveError::AttachmentNotFound {
                    id: attachment_id.to_owned(),
                });
            }
            Err(source) => {
                return Err(StagedAttachmentResolveError::Confined {
                    id: attachment_id.to_owned(),
                    source,
                });
            }
        };
        let file_name = find_staged_file_name(&upload_dir, attachment_id)?;
        Ok(OpenedPendingAttachment {
            upload_dir,
            file_name,
        })
    }

    #[must_use]
    pub fn inspect_pending(
        &self,
        project_id: &ProjectId,
        attachment_id: &str,
    ) -> Option<StagedAttachment> {
        self.inspect_pending_for_owner(StagedAttachmentOwner::Project(project_id), attachment_id)
    }

    #[must_use]
    pub fn inspect_pending_for_owner(
        &self,
        owner: StagedAttachmentOwner<'_>,
        attachment_id: &str,
    ) -> Option<StagedAttachment> {
        let opened = self.open_pending_for_owner(owner, attachment_id).ok()?;
        let file = opened
            .upload_dir
            .open_regular_file_nofollow(OsStr::new(&opened.file_name))
            .ok()?;
        let size_bytes = file?.metadata().ok()?.len();
        Some(StagedAttachment {
            id: attachment_id.to_owned(),
            name: opened.file_name,
            size_bytes,
        })
    }

    pub fn claim_batch(
        &self,
        project_id: &ProjectId,
        attachment_ids: &[String],
    ) -> Result<ClaimedStagedBatch, StagedAttachmentResolveError> {
        self.claim_batch_for_owner(StagedAttachmentOwner::Project(project_id), attachment_ids)
    }

    pub fn claim_batch_for_owner(
        &self,
        owner: StagedAttachmentOwner<'_>,
        attachment_ids: &[String],
    ) -> Result<ClaimedStagedBatch, StagedAttachmentResolveError> {
        if attachment_ids.is_empty() {
            return Ok(ClaimedStagedBatch::empty());
        }
        let project_uuid = owner
            .bucket_uuid()
            .ok_or(StagedAttachmentResolveError::InvalidProjectId)?;
        let project_segment = project_uuid.to_string();
        let mut seen = HashSet::with_capacity(attachment_ids.len());
        let mut parsed = Vec::with_capacity(attachment_ids.len());

        for raw_id in attachment_ids {
            let upload_uuid = Uuid::parse_str(raw_id).map_err(|_| {
                StagedAttachmentResolveError::InvalidAttachmentId { id: raw_id.clone() }
            })?;
            if !seen.insert(upload_uuid) {
                return Err(StagedAttachmentResolveError::DuplicateAttachmentId {
                    id: raw_id.clone(),
                });
            }
            parsed.push((raw_id, upload_uuid));
        }

        let guard = ClaimGuard::acquire(
            &self.in_flight,
            self.root.as_path(),
            project_uuid,
            &project_segment,
            &parsed,
        )?;
        let mut claimed = Vec::with_capacity(parsed.len());

        for (raw_id, upload_uuid) in parsed {
            let rel_dir = PathBuf::from(&project_segment).join(upload_uuid.to_string());
            let upload_dir = match self.root.open_dir_handle_nofollow(&rel_dir) {
                Ok(dir) => dir,
                Err(ConfinedPathError::NotFound) => {
                    return Err(StagedAttachmentResolveError::AttachmentNotFound {
                        id: raw_id.clone(),
                    });
                }
                Err(source) => {
                    return Err(StagedAttachmentResolveError::Confined {
                        id: raw_id.clone(),
                        source,
                    });
                }
            };
            let file_name = find_staged_file_name(&upload_dir, raw_id)?;
            match upload_dir.verify_regular_file_nofollow(OsStr::new(&file_name)) {
                Ok(()) => {}
                Err(ConfinedPathError::NotFound) => {
                    return Err(StagedAttachmentResolveError::AttachmentNotFound {
                        id: raw_id.clone(),
                    });
                }
                Err(source) => {
                    return Err(StagedAttachmentResolveError::Confined {
                        id: raw_id.clone(),
                        source,
                    });
                }
            }
            claimed.push(ClaimedAttachment {
                upload_id: upload_uuid,
                file_name,
                upload_dir,
                meta_path: metadata_path_for(self.root.as_path(), project_uuid, upload_uuid),
            });
        }

        Ok(ClaimedStagedBatch {
            project_uuid: Some(project_uuid),
            attachments: claimed,
            guard: Some(guard),
        })
    }
}

async fn remove_inactive_pending_entries(project_dir: &Path, active_uploads: &HashSet<Uuid>) {
    let mut entries = match tokio::fs::read_dir(project_dir).await {
        Ok(entries) => entries,
        Err(err) => {
            warn!(
                path = %project_dir.display(),
                %err,
                "failed to list pending uploads for deleted project"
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
                    "failed to read pending uploads for deleted project"
                );
                break;
            }
        }
    }
}

fn find_staged_file_name(
    upload_dir: &ConfinedDir,
    raw_id: &str,
) -> Result<String, StagedAttachmentResolveError> {
    let entries =
        upload_dir
            .list_entry_names()
            .map_err(|source| StagedAttachmentResolveError::Io {
                path: upload_dir.as_path().to_path_buf(),
                source,
            })?;
    let mut found: Option<String> = None;
    for raw_name in entries {
        let Some(name) = raw_name.to_str().map(str::to_owned) else {
            return Err(StagedAttachmentResolveError::UnexpectedDirectoryState {
                id: raw_id.to_owned(),
                path: upload_dir.as_path().to_path_buf(),
            });
        };
        if found.replace(name).is_some() {
            return Err(StagedAttachmentResolveError::UnexpectedDirectoryState {
                id: raw_id.to_owned(),
                path: upload_dir.as_path().to_path_buf(),
            });
        }
    }
    found.ok_or_else(|| StagedAttachmentResolveError::AttachmentNotFound {
        id: raw_id.to_owned(),
    })
}

pub(crate) fn remove_tree_sync_logged(path: &Path) {
    if let Err(err) = fs::remove_dir_all(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove staged attachment directory"
        );
    }
}

pub(crate) fn remove_file_sync_logged(path: &Path) {
    if let Err(err) = fs::remove_file(path)
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove staged attachment metadata file"
        );
    }
}

pub(crate) fn remove_dir_if_empty(path: &Path) {
    if let Err(err) = fs::remove_dir(path)
        && !matches!(
            err.kind(),
            io::ErrorKind::NotFound | io::ErrorKind::DirectoryNotEmpty
        )
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to prune empty attachment directory"
        );
    }
}
