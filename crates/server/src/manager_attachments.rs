// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::ffi::OsStr;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use beamshift_confined_fs::{ConfinedDir, ConfinedPathError};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::ledger::ConversationKind;
use beamshift_core::project::ProjectId;
use uuid::Uuid;

use crate::attachment_name::AttachmentFileName;
use crate::staged_attachment_store::{
    ClaimedStagedBatch, MaterializedStagedBatch, OpenedPendingAttachment, PendingDeleteOutcome,
    StagedAttachment, StagedAttachmentDeleteError, StagedAttachmentMaterializeError,
    StagedAttachmentOpenError, StagedAttachmentOwner, StagedAttachmentResolveError,
    StagedAttachmentStore, StagedAttachmentStoreError, remove_dir_if_empty,
    remove_tree_sync_logged,
};

const PENDING_UPLOADS_SUBDIR: &str = "manager/pending-uploads";
const MANAGER_SURFACE_SUBDIR: &str = "manager";
const SESSIONS_SURFACE_SUBDIR: &str = "sessions";
const SCRATCH_SURFACE_SUBDIR: &str = "scratch";
pub const WORKSPACE_ATTACHMENTS_DIR: &str = "attachments";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StagedAttachmentSurface {
    Manager,
    Sessions,
    Scratch,
}

impl StagedAttachmentSurface {
    #[must_use]
    pub const fn for_conversation_kind(kind: ConversationKind) -> Self {
        match kind {
            ConversationKind::Coding => Self::Sessions,
            ConversationKind::Scratch => Self::Scratch,
            ConversationKind::Manager | ConversationKind::Subagent => Self::Manager,
        }
    }
}

pub type StagedManagerAttachment = StagedAttachment;
pub type ManagerAttachmentOpenError = StagedAttachmentOpenError;
pub type ManagerAttachmentStoreError = StagedAttachmentStoreError;
pub type ManagerAttachmentDeleteError = StagedAttachmentDeleteError;
pub type ManagerAttachmentResolveError = StagedAttachmentResolveError;
pub type ManagerAttachmentMaterializeError = StagedAttachmentMaterializeError;

pub struct ManagerAttachmentStore {
    manager: StagedAttachmentStore,
    sessions: StagedAttachmentStore,
    scratch: StagedAttachmentStore,
}

pub struct ClaimedBatch {
    batch: ClaimedStagedBatch,
}

pub struct MaterializedBatch {
    batch: MaterializedStagedBatch,
}

impl ClaimedBatch {
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.batch.is_empty()
    }

    pub fn materialize_into_workspace(
        self,
        workspace_dir: &Path,
    ) -> Result<MaterializedBatch, ManagerAttachmentMaterializeError> {
        let workspace_path = workspace_dir.to_path_buf();
        let batch = self.batch.materialize_into(
            move || {
                let workspace_handle =
                    ConfinedDir::ensure_private(&workspace_path).map_err(|source| {
                        StagedAttachmentMaterializeError::Confined {
                            path: workspace_path.clone(),
                            source,
                        }
                    })?;
                workspace_handle
                    .ensure_private_subdir(OsStr::new(WORKSPACE_ATTACHMENTS_DIR))
                    .map_err(|source| StagedAttachmentMaterializeError::Confined {
                        path: workspace_path.join(WORKSPACE_ATTACHMENTS_DIR),
                        source,
                    })
            },
            false,
        )?;
        Ok(MaterializedBatch { batch })
    }
}

impl MaterializedBatch {
    #[must_use]
    pub fn attachments(&self) -> Vec<StoredAttachment> {
        self.batch
            .entries()
            .iter()
            .map(|entry| entry.metadata().clone())
            .collect()
    }

    pub fn commit(self) {
        self.batch.commit();
    }

    pub fn rollback(self) {
        self.batch.rollback();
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
        Self::open(&data_dir.join(PENDING_UPLOADS_SUBDIR))
    }

    pub fn open(root: &Path) -> Result<Self, ManagerAttachmentOpenError> {
        Ok(Self {
            manager: StagedAttachmentStore::open(root.join(MANAGER_SURFACE_SUBDIR))?,
            sessions: StagedAttachmentStore::open(root.join(SESSIONS_SURFACE_SUBDIR))?,
            scratch: StagedAttachmentStore::open(root.join(SCRATCH_SURFACE_SUBDIR))?,
        })
    }

    const fn surface_store(&self, surface: StagedAttachmentSurface) -> &StagedAttachmentStore {
        match surface {
            StagedAttachmentSurface::Manager => &self.manager,
            StagedAttachmentSurface::Sessions => &self.sessions,
            StagedAttachmentSurface::Scratch => &self.scratch,
        }
    }

    pub async fn reconcile_startup(&self, max_age: Duration) {
        self.manager.reconcile_startup(max_age).await;
        self.sessions.reconcile_startup(max_age).await;
        self.scratch.reconcile_startup(max_age).await;
    }

    pub async fn prune_expired(&self, max_age: Duration) {
        self.manager.prune_expired(max_age).await;
        self.sessions.prune_expired(max_age).await;
        self.scratch.prune_expired(max_age).await;
    }

    #[cfg(test)]
    pub async fn store(
        &self,
        surface: StagedAttachmentSurface,
        project_id: &ProjectId,
        name: &AttachmentFileName,
        body: Body,
    ) -> Result<StagedManagerAttachment, ManagerAttachmentStoreError> {
        self.store_for_owner(
            surface,
            StagedAttachmentOwner::Project(project_id),
            name,
            body,
        )
        .await
    }

    pub async fn store_for_owner(
        &self,
        surface: StagedAttachmentSurface,
        owner: StagedAttachmentOwner<'_>,
        name: &AttachmentFileName,
        body: Body,
    ) -> Result<StagedManagerAttachment, ManagerAttachmentStoreError> {
        self.surface_store(surface)
            .store_for_owner(owner, name, body)
            .await
    }

    #[cfg(test)]
    pub async fn delete(
        &self,
        surface: StagedAttachmentSurface,
        project_id: &ProjectId,
        attachment_id: &str,
    ) -> Result<(), ManagerAttachmentDeleteError> {
        self.delete_for_owner(
            surface,
            StagedAttachmentOwner::Project(project_id),
            attachment_id,
        )
        .await
    }

    pub async fn delete_for_owner(
        &self,
        surface: StagedAttachmentSurface,
        owner: StagedAttachmentOwner<'_>,
        attachment_id: &str,
    ) -> Result<(), ManagerAttachmentDeleteError> {
        match self
            .surface_store(surface)
            .delete_pending_for_owner(owner, attachment_id)
            .await?
        {
            PendingDeleteOutcome::Deleted
            | PendingDeleteOutcome::DeferredToClaim
            | PendingDeleteOutcome::AlreadyDeleting
            | PendingDeleteOutcome::NotFound => Ok(()),
        }
    }

    pub async fn delete_project(&self, project_id: &ProjectId) {
        self.manager.delete_project_pending(project_id).await;
        self.sessions.delete_project_pending(project_id).await;
    }

    #[cfg(test)]
    pub fn open_pending(
        &self,
        surface: StagedAttachmentSurface,
        project_id: &ProjectId,
        attachment_id: &str,
    ) -> Result<OpenedPendingAttachment, ManagerAttachmentResolveError> {
        self.open_pending_for_owner(
            surface,
            StagedAttachmentOwner::Project(project_id),
            attachment_id,
        )
    }

    pub fn open_pending_for_owner(
        &self,
        surface: StagedAttachmentSurface,
        owner: StagedAttachmentOwner<'_>,
        attachment_id: &str,
    ) -> Result<OpenedPendingAttachment, ManagerAttachmentResolveError> {
        self.surface_store(surface)
            .open_pending_for_owner(owner, attachment_id)
    }

    #[must_use]
    pub fn inspect_pending(
        &self,
        surface: StagedAttachmentSurface,
        project_id: &ProjectId,
        attachment_id: &str,
    ) -> Option<StagedManagerAttachment> {
        self.inspect_pending_for_owner(
            surface,
            StagedAttachmentOwner::Project(project_id),
            attachment_id,
        )
    }

    #[must_use]
    pub fn inspect_pending_for_owner(
        &self,
        surface: StagedAttachmentSurface,
        owner: StagedAttachmentOwner<'_>,
        attachment_id: &str,
    ) -> Option<StagedManagerAttachment> {
        self.surface_store(surface)
            .inspect_pending_for_owner(owner, attachment_id)
    }

    #[cfg(test)]
    pub fn claim_batch(
        &self,
        surface: StagedAttachmentSurface,
        project_id: &ProjectId,
        attachment_ids: &[String],
    ) -> Result<ClaimedBatch, ManagerAttachmentResolveError> {
        self.claim_batch_for_owner(
            surface,
            StagedAttachmentOwner::Project(project_id),
            attachment_ids,
        )
    }

    pub fn claim_batch_for_owner(
        &self,
        surface: StagedAttachmentSurface,
        owner: StagedAttachmentOwner<'_>,
        attachment_ids: &[String],
    ) -> Result<ClaimedBatch, ManagerAttachmentResolveError> {
        Ok(ClaimedBatch {
            batch: self
                .surface_store(surface)
                .claim_batch_for_owner(owner, attachment_ids)?,
        })
    }

    #[cfg(test)]
    pub fn restage_from_workspace(
        &self,
        surface: StagedAttachmentSurface,
        project_id: &ProjectId,
        workspace_dir: &Path,
        attachment: &StoredAttachment,
    ) -> Result<StagedManagerAttachment, ManagerAttachmentRestageError> {
        self.restage_from_workspace_for_owner(
            surface,
            StagedAttachmentOwner::Project(project_id),
            workspace_dir,
            attachment,
        )
    }

    pub fn restage_from_workspace_for_owner(
        &self,
        surface: StagedAttachmentSurface,
        owner: StagedAttachmentOwner<'_>,
        workspace_dir: &Path,
        attachment: &StoredAttachment,
    ) -> Result<StagedManagerAttachment, ManagerAttachmentRestageError> {
        let project_uuid = owner
            .bucket_uuid()
            .ok_or(ManagerAttachmentRestageError::InvalidProjectId)?;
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
        let surface_store = self.surface_store(surface);
        let pending_root = surface_store.pending_root();
        let upload_dir = pending_root
            .open_dir_handle()
            .and_then(|root_dir| {
                let project_dir =
                    root_dir.ensure_private_subdir(OsStr::new(&project_uuid.to_string()))?;
                project_dir.ensure_private_subdir(OsStr::new(&upload_uuid.to_string()))
            })
            .map_err(|source| ManagerAttachmentRestageError::Confined {
                path: pending_root.as_path().to_path_buf(),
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
                if let Some(parent) = upload_dir_path.parent() {
                    remove_dir_if_empty(parent);
                }
                return Err(ManagerAttachmentRestageError::Io {
                    path: upload_dir_path.join(safe_name.as_str()),
                    source,
                });
            }
        };
        if let Err(err) = surface_store.write_staged_metadata(
            project_uuid,
            upload_uuid,
            safe_name.as_str(),
            size_bytes,
        ) {
            let upload_dir_path = upload_dir.as_path().to_path_buf();
            drop(upload_dir);
            remove_tree_sync_logged(&upload_dir_path);
            if let Some(parent) = upload_dir_path.parent() {
                remove_dir_if_empty(parent);
            }
            return Err(match err {
                StagedAttachmentStoreError::Confined(source) => {
                    ManagerAttachmentRestageError::Confined {
                        path: upload_dir_path,
                        source,
                    }
                }
                StagedAttachmentStoreError::WriteFile { path, source } => {
                    ManagerAttachmentRestageError::Io { path, source }
                }
                other => ManagerAttachmentRestageError::Io {
                    path: upload_dir_path,
                    source: io::Error::other(other),
                },
            });
        }

        Ok(StagedManagerAttachment {
            id: upload_uuid.to_string(),
            name: safe_name.as_str().to_owned(),
            size_bytes,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::{PermissionsExt, symlink};
    use std::path::PathBuf;

    use axum::body::Body;
    use beamshift_confined_fs::ConfinedPathError;
    use beamshift_core::attachment::StoredAttachment;
    use beamshift_core::project::ProjectId;
    use uuid::Uuid;

    use crate::attachment_name::AttachmentFileName;

    use super::{
        ManagerAttachmentMaterializeError, ManagerAttachmentRestageError, ManagerAttachmentStore,
        StagedAttachmentSurface,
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
    async fn symlinked_attachments_dir_rejected_without_chmod_or_escape() -> Result<(), String> {
        let root = TempDirGuard::new("symlink-attachments").map_err(|err| err.to_string())?;
        let outside = root.path.join("outside");
        fs::create_dir_all(&outside).map_err(|err| err.to_string())?;
        fs::set_permissions(&outside, fs::Permissions::from_mode(0o755))
            .map_err(|err| err.to_string())?;
        let workspace_dir = root.path.join("workspace");
        fs::create_dir_all(&workspace_dir).map_err(|err| err.to_string())?;
        symlink(&outside, workspace_dir.join("attachments")).map_err(|err| err.to_string())?;

        let store = ManagerAttachmentStore::open(&root.path.join("pending"))
            .map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("secret.txt");
        let staged = store
            .store(
                StagedAttachmentSurface::Manager,
                &project_id,
                &name,
                Body::from("payload"),
            )
            .await
            .map_err(|err| err.to_string())?;

        let claimed = store
            .claim_batch(
                StagedAttachmentSurface::Manager,
                &project_id,
                std::slice::from_ref(&staged.id),
            )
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
        assert!(
            store
                .claim_batch(StagedAttachmentSurface::Manager, &project_id, &[staged.id])
                .is_ok()
        );
        Ok(())
    }

    #[test]
    fn restage_from_workspace_copies_regular_file_and_rejects_symlinks_and_missing()
    -> Result<(), String> {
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

        let store = ManagerAttachmentStore::open(&pending_root).map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());

        let stored = StoredAttachment {
            storage_name: String::from("shot-1234.png"),
            display_name: String::from("shot.png"),
            media_type: String::from("image/png"),
            size_bytes: 15,
        };
        let restaged = store
            .restage_from_workspace(
                StagedAttachmentSurface::Manager,
                &project_id,
                &workspace_dir,
                &stored,
            )
            .map_err(|err| err.to_string())?;
        assert_eq!(restaged.name, "shot.png");
        assert_eq!(restaged.size_bytes, 15);

        let claimed = store
            .claim_batch(
                StagedAttachmentSurface::Manager,
                &project_id,
                std::slice::from_ref(&restaged.id),
            )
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
            store.restage_from_workspace(
                StagedAttachmentSurface::Manager,
                &project_id,
                &workspace_dir,
                &symlink_att
            ),
            Err(ManagerAttachmentRestageError::NotFound)
        ));

        let missing_att = StoredAttachment {
            storage_name: String::from("missing.png"),
            display_name: String::from("missing.png"),
            media_type: String::from("image/png"),
            size_bytes: 15,
        };
        assert!(matches!(
            store.restage_from_workspace(
                StagedAttachmentSurface::Manager,
                &project_id,
                &workspace_dir,
                &missing_att
            ),
            Err(ManagerAttachmentRestageError::NotFound)
        ));
        Ok(())
    }

    #[tokio::test]
    async fn staged_attachments_survive_store_restart_for_preview_and_claim() -> Result<(), String>
    {
        let root = TempDirGuard::new("restart").map_err(|err| err.to_string())?;
        let pending_root = root.path.join("pending");
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("composer-photo.png");
        let payload = b"\x89PNG\r\n\x1a\ncomposer".to_vec();

        let initial_store =
            ManagerAttachmentStore::open(&pending_root).map_err(|err| err.to_string())?;
        let staged = initial_store
            .store(
                StagedAttachmentSurface::Manager,
                &project_id,
                &name,
                Body::from(payload.clone()),
            )
            .await
            .map_err(|err| err.to_string())?;
        drop(initial_store);

        let restarted_store =
            ManagerAttachmentStore::open(&pending_root).map_err(|err| err.to_string())?;
        restarted_store
            .reconcile_startup(crate::staged_attachment_store::DEFAULT_STAGED_ATTACHMENT_TTL)
            .await;

        let opened = restarted_store
            .open_pending(StagedAttachmentSurface::Manager, &project_id, &staged.id)
            .map_err(|err| err.to_string())?;
        assert_eq!(opened.file_name, "composer-photo.png");
        drop(opened);

        let workspace_dir = root.path.join("workspace");
        let claimed = restarted_store
            .claim_batch(
                StagedAttachmentSurface::Manager,
                &project_id,
                std::slice::from_ref(&staged.id),
            )
            .map_err(|err| err.to_string())?;
        let batch = claimed
            .materialize_into_workspace(&workspace_dir)
            .map_err(|err| err.to_string())?;
        assert_eq!(batch.attachments().len(), 1);
        assert_eq!(batch.attachments()[0].display_name, "composer-photo.png");
        batch.commit();
        assert_eq!(
            fs::read(workspace_dir.join("attachments/composer-photo.png"))
                .map_err(|err| err.to_string())?,
            payload
        );
        Ok(())
    }
}
