// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::time::Duration;

use axum::body::Body;
use beamshift_confined_fs::{ConfinedDir, ConfinedPathError, ConfinedRoot};
use beamshift_core::attachment::StoredAttachment;
use beamshift_core::board_comment::CommentAttachmentId;
use beamshift_core::project::ProjectId;
use tracing::warn;
use uuid::Uuid;

use crate::attachment_name::AttachmentFileName;
use crate::local_attachments::remove_tree_logged;
use crate::staged_attachment_store::{
    ClaimedStagedBatch, MaterializedStagedBatch, PendingDeleteOutcome, StagedAttachment,
    StagedAttachmentDeleteError, StagedAttachmentMaterializeError, StagedAttachmentOpenError,
    StagedAttachmentResolveError, StagedAttachmentStore, StagedAttachmentStoreError,
    remove_dir_if_empty,
};

const PENDING_UPLOADS_SUBDIR: &str = "board/pending-uploads";
const COMMITTED_ATTACHMENTS_SUBDIR: &str = "board/attachments";

pub type StagedBoardAttachment = StagedAttachment;
pub type BoardAttachmentOpenError = StagedAttachmentOpenError;
pub type BoardAttachmentStoreError = StagedAttachmentStoreError;
pub type BoardAttachmentDeleteError = StagedAttachmentDeleteError;
pub type BoardAttachmentResolveError = StagedAttachmentResolveError;
pub type BoardAttachmentMaterializeError = StagedAttachmentMaterializeError;

pub struct BoardAttachmentStore {
    staged: StagedAttachmentStore,
    attachments_root: ConfinedRoot,
}

pub struct ClaimedBoardBatch {
    attachments_root: PathBuf,
    batch: ClaimedStagedBatch,
}

pub struct MaterializedBoardBatch {
    batch: MaterializedStagedBatch,
}

impl ClaimedBoardBatch {
    pub fn materialize(self) -> Result<MaterializedBoardBatch, BoardAttachmentMaterializeError> {
        let Some(project_uuid) = self.batch.project_uuid() else {
            return Ok(MaterializedBoardBatch {
                batch: self.batch.materialize_into(
                    || {
                        Err(StagedAttachmentMaterializeError::Confined {
                            path: self.attachments_root.clone(),
                            source: ConfinedPathError::NotFound,
                        })
                    },
                    true,
                )?,
            });
        };
        let attachments_root = self.attachments_root;
        let project_segment = project_uuid.to_string();
        let batch = self.batch.materialize_into(
            move || {
                let root = ConfinedDir::ensure_private(&attachments_root).map_err(|source| {
                    StagedAttachmentMaterializeError::Confined {
                        path: attachments_root.clone(),
                        source,
                    }
                })?;
                root.ensure_private_subdir(OsStr::new(&project_segment))
                    .map_err(|source| StagedAttachmentMaterializeError::Confined {
                        path: attachments_root.join(&project_segment),
                        source,
                    })
            },
            true,
        )?;
        Ok(MaterializedBoardBatch { batch })
    }
}

impl MaterializedBoardBatch {
    #[must_use]
    pub fn attachments(&self) -> Vec<(CommentAttachmentId, StoredAttachment)> {
        self.batch
            .entries()
            .iter()
            .map(|entry| {
                (
                    CommentAttachmentId::new(entry.upload_id().to_string()),
                    entry.metadata().clone(),
                )
            })
            .collect()
    }

    pub fn commit(self) {
        self.batch.commit();
    }

    pub fn rollback(self) {
        self.batch.rollback();
    }
}

pub fn open_project_attachments_dir_under(
    data_dir: &Path,
    project_id: &ProjectId,
) -> Result<ConfinedDir, ConfinedPathError> {
    let project_uuid =
        Uuid::parse_str(project_id.as_str()).map_err(|_| ConfinedPathError::OutsideRoot)?;
    let root_path = data_dir.join(COMMITTED_ATTACHMENTS_SUBDIR);
    let root = ConfinedDir::open_nofollow(&root_path)?;
    root.open_subdir_nofollow(OsStr::new(&project_uuid.to_string()))
}

impl BoardAttachmentStore {
    pub fn open_under_data_dir(data_dir: &Path) -> Result<Self, BoardAttachmentOpenError> {
        Self::open(
            data_dir.join(PENDING_UPLOADS_SUBDIR),
            data_dir.join(COMMITTED_ATTACHMENTS_SUBDIR),
        )
    }

    pub fn open(
        pending_path: PathBuf,
        attachments_path: PathBuf,
    ) -> Result<Self, BoardAttachmentOpenError> {
        let staged = StagedAttachmentStore::open(pending_path)?;
        let attachments_dir = ConfinedDir::ensure_private(&attachments_path).map_err(|source| {
            BoardAttachmentOpenError::PrepareDirectory {
                path: attachments_path.clone(),
                source,
            }
        })?;
        let attachments_root =
            ConfinedRoot::open_nofollow(attachments_dir.as_path()).map_err(|source| {
                BoardAttachmentOpenError::OpenRoot {
                    path: attachments_path,
                    source,
                }
            })?;
        Ok(Self {
            staged,
            attachments_root,
        })
    }

    pub async fn reconcile_startup(&self, max_age: Duration) {
        self.staged.reconcile_startup(max_age).await;
    }

    pub async fn prune_expired(&self, max_age: Duration) {
        self.staged.prune_expired(max_age).await;
    }

    pub async fn store(
        &self,
        project_id: &ProjectId,
        name: &AttachmentFileName,
        body: Body,
    ) -> Result<StagedBoardAttachment, BoardAttachmentStoreError> {
        self.staged.store(project_id, name, body).await
    }

    pub async fn delete_pending(
        &self,
        project_id: &ProjectId,
        attachment_id: &str,
    ) -> Result<PendingDeleteOutcome, BoardAttachmentDeleteError> {
        self.staged.delete_pending(project_id, attachment_id).await
    }

    pub fn claim_batch(
        &self,
        project_id: &ProjectId,
        attachment_ids: &[String],
    ) -> Result<ClaimedBoardBatch, BoardAttachmentResolveError> {
        let batch = self.staged.claim_batch(project_id, attachment_ids)?;
        Ok(ClaimedBoardBatch {
            attachments_root: self.attachments_root.as_path().to_path_buf(),
            batch,
        })
    }

    pub fn remove_committed_files(&self, project_id: &ProjectId, storage_names: &[String]) {
        if storage_names.is_empty() {
            return;
        }
        let Ok(project_uuid) = Uuid::parse_str(project_id.as_str()) else {
            warn!(
                project_id = project_id.as_str(),
                "refusing to delete board attachment files for invalid project id"
            );
            return;
        };
        let rel_dir = PathBuf::from(project_uuid.to_string());
        let project_dir = match self.attachments_root.open_dir_handle_nofollow(&rel_dir) {
            Ok(dir) => dir,
            Err(ConfinedPathError::NotFound) => return,
            Err(err) => {
                warn!(
                    project_id = project_id.as_str(),
                    %err,
                    "failed to open committed board attachments directory for cleanup"
                );
                return;
            }
        };
        for storage_name in storage_names {
            if let Err(err) = project_dir.remove_file_nofollow(OsStr::new(storage_name)) {
                warn!(
                    project_id = project_id.as_str(),
                    storage_name,
                    %err,
                    "failed to remove committed board attachment file"
                );
            }
        }
        let project_dir_path = project_dir.as_path().to_path_buf();
        drop(project_dir);
        remove_dir_if_empty(&project_dir_path);
    }

    pub async fn delete_project(&self, project_id: &ProjectId) {
        self.staged.delete_project_pending(project_id).await;
        let Ok(project_uuid) = Uuid::parse_str(project_id.as_str()) else {
            return;
        };
        let rel_dir = PathBuf::from(project_uuid.to_string());
        match self.attachments_root.resolve_dir_nofollow(&rel_dir) {
            Ok(committed_dir) => remove_tree_logged(&committed_dir).await,
            Err(ConfinedPathError::NotFound) => {}
            Err(err) => {
                warn!(
                    project_id = project_id.as_str(),
                    %err,
                    "failed to resolve committed board attachments directory for deleted project"
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::os::unix::fs::PermissionsExt;
    use std::path::PathBuf;

    use axum::body::Body;
    use beamshift_confined_fs::ConfinedPathError;
    use beamshift_core::project::ProjectId;
    use uuid::Uuid;

    use crate::attachment_name::AttachmentFileName;
    use crate::staged_attachment_store::PendingDeleteOutcome;

    use super::{BoardAttachmentStore, open_project_attachments_dir_under};

    struct TempDirGuard {
        path: PathBuf,
    }

    impl TempDirGuard {
        fn new(label: &str) -> Result<Self, std::io::Error> {
            let path = std::env::temp_dir().join(format!(
                "beamshift-board-attachments-{label}-{}",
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
    async fn stages_materializes_rolls_back_and_prunes_empty_project_dirs() -> Result<(), String> {
        let temp = TempDirGuard::new("lifecycle").map_err(|err| err.to_string())?;
        let store =
            BoardAttachmentStore::open_under_data_dir(&temp.path).map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("shot.png");

        let staged_a = store
            .store(
                &project_id,
                &name,
                Body::from(b"\x89PNG\r\n\x1a\nfirst".to_vec()),
            )
            .await
            .map_err(|err| err.to_string())?;
        let staged_b = store
            .store(
                &project_id,
                &name,
                Body::from(b"\x89PNG\r\n\x1a\nsecond".to_vec()),
            )
            .await
            .map_err(|err| err.to_string())?;

        let claimed_rollback = store
            .claim_batch(&project_id, std::slice::from_ref(&staged_a.id))
            .map_err(|err| err.to_string())?;
        let mat_rollback = claimed_rollback
            .materialize()
            .map_err(|err| err.to_string())?;
        mat_rollback.rollback();
        assert!(matches!(
            open_project_attachments_dir_under(&temp.path, &project_id),
            Err(ConfinedPathError::NotFound)
        ));

        let claimed = store
            .claim_batch(&project_id, &[staged_a.id.clone(), staged_b.id.clone()])
            .map_err(|err| err.to_string())?;
        let materialized = claimed.materialize().map_err(|err| err.to_string())?;
        let committed = materialized.attachments();
        assert_eq!(committed.len(), 2);
        assert_eq!(committed[0].0.as_str(), staged_a.id);
        assert_eq!(committed[0].1.media_type, "image/png");
        assert_ne!(committed[0].1.storage_name, committed[1].1.storage_name);
        materialized.commit();

        assert_eq!(
            store
                .delete_pending(&project_id, &staged_a.id)
                .await
                .map_err(|err| err.to_string())?,
            PendingDeleteOutcome::NotFound
        );

        let committed_dir = open_project_attachments_dir_under(&temp.path, &project_id)
            .map_err(|err| err.to_string())?;
        let file_a = committed_dir.as_path().join(&committed[0].1.storage_name);
        let file_b = committed_dir.as_path().join(&committed[1].1.storage_name);
        assert!(file_a.exists());
        assert!(file_b.exists());
        assert_eq!(
            fs::metadata(&file_a)
                .map_err(|err| err.to_string())?
                .permissions()
                .mode()
                & 0o777,
            0o600
        );

        store.remove_committed_files(
            &project_id,
            std::slice::from_ref(&committed[0].1.storage_name),
        );
        assert!(!file_a.exists());
        assert!(file_b.exists());

        store.remove_committed_files(
            &project_id,
            std::slice::from_ref(&committed[1].1.storage_name),
        );
        assert!(!file_b.exists());
        assert!(!committed_dir.as_path().exists());

        let staged_c = store
            .store(
                &project_id,
                &name,
                Body::from(b"\x89PNG\r\n\x1a\nthird".to_vec()),
            )
            .await
            .map_err(|err| err.to_string())?;
        assert_eq!(
            store
                .delete_pending(&project_id, &staged_c.id)
                .await
                .map_err(|err| err.to_string())?,
            PendingDeleteOutcome::Deleted
        );
        assert!(
            !temp
                .path
                .join("board/pending-uploads")
                .join(project_id.as_str())
                .exists()
        );
        Ok(())
    }

    #[tokio::test]
    async fn staged_board_attachments_survive_store_restart_and_claim() -> Result<(), String> {
        let temp = TempDirGuard::new("restart").map_err(|err| err.to_string())?;
        let project_id = ProjectId::new(Uuid::new_v4().to_string());
        let name = AttachmentFileName::sanitized_from_client_name("draft-shot.png");
        let payload = b"\x89PNG\r\n\x1a\nboard".to_vec();

        let initial_store =
            BoardAttachmentStore::open_under_data_dir(&temp.path).map_err(|err| err.to_string())?;
        let staged = initial_store
            .store(&project_id, &name, Body::from(payload.clone()))
            .await
            .map_err(|err| err.to_string())?;
        drop(initial_store);

        let restarted_store =
            BoardAttachmentStore::open_under_data_dir(&temp.path).map_err(|err| err.to_string())?;
        restarted_store
            .reconcile_startup(crate::staged_attachment_store::DEFAULT_STAGED_ATTACHMENT_TTL)
            .await;

        let claimed = restarted_store
            .claim_batch(&project_id, std::slice::from_ref(&staged.id))
            .map_err(|err| err.to_string())?;
        let materialized = claimed.materialize().map_err(|err| err.to_string())?;
        let committed = materialized.attachments();
        assert_eq!(committed.len(), 1);
        assert_eq!(committed[0].0.as_str(), staged.id);
        materialized.commit();

        let committed_dir = open_project_attachments_dir_under(&temp.path, &project_id)
            .map_err(|err| err.to_string())?;
        assert_eq!(
            fs::read(committed_dir.as_path().join(&committed[0].1.storage_name))
                .map_err(|err| err.to_string())?,
            payload
        );
        Ok(())
    }
}
