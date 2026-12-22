// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsStr;
use std::io;
use std::path::PathBuf;

use beamshift_confined_fs::{ConfinedDir, ConfinedFileMoveError};
use beamshift_core::attachment::StoredAttachment;
use tracing::warn;
use uuid::Uuid;

use crate::attachment_media::sniff_file_media_type;

use super::error::StagedAttachmentMaterializeError;
use super::{ClaimGuard, remove_dir_if_empty, remove_file_sync_logged, remove_tree_sync_logged};

const SHORT_UPLOAD_ID_HEX_CHARS: usize = 8;

pub struct ClaimedStagedBatch {
    pub(super) project_uuid: Option<Uuid>,
    pub(super) attachments: Vec<ClaimedAttachment>,
    pub(super) guard: Option<ClaimGuard>,
}

pub(super) struct ClaimedAttachment {
    pub(super) upload_id: Uuid,
    pub(super) file_name: String,
    pub(super) upload_dir: ConfinedDir,
    pub(super) meta_path: PathBuf,
}

pub struct MaterializedStagedBatch {
    dest_dir: Option<ConfinedDir>,
    cleanup_empty_dest_on_rollback: bool,
    moved: Vec<MovedStagedAttachment>,
    guard: Option<ClaimGuard>,
    committed: bool,
}

pub struct MovedStagedAttachment {
    upload_id: Uuid,
    upload_dir: ConfinedDir,
    meta_path: PathBuf,
    source_name: String,
    metadata: StoredAttachment,
}

impl MovedStagedAttachment {
    #[must_use]
    pub const fn upload_id(&self) -> Uuid {
        self.upload_id
    }

    #[must_use]
    pub const fn metadata(&self) -> &StoredAttachment {
        &self.metadata
    }
}

impl ClaimedStagedBatch {
    pub(super) fn empty() -> Self {
        Self {
            project_uuid: None,
            attachments: Vec::new(),
            guard: None,
        }
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.attachments.is_empty()
    }

    #[must_use]
    pub const fn project_uuid(&self) -> Option<Uuid> {
        self.project_uuid
    }

    pub fn materialize_into(
        mut self,
        open_dest: impl FnOnce() -> Result<ConfinedDir, StagedAttachmentMaterializeError>,
        cleanup_empty_dest_on_rollback: bool,
    ) -> Result<MaterializedStagedBatch, StagedAttachmentMaterializeError> {
        if self.attachments.is_empty() {
            return Ok(MaterializedStagedBatch::empty());
        }
        let dest_dir = open_dest()?;
        let guard = self.guard.take();
        let attachments = std::mem::take(&mut self.attachments);
        let mut moved = Vec::with_capacity(attachments.len());

        for attachment in attachments {
            match move_file_non_overwriting(
                &attachment.upload_dir,
                &dest_dir,
                &attachment.file_name,
                attachment.upload_id,
            ) {
                Ok(final_name) => {
                    let metadata = match inspect_materialized_file(
                        &dest_dir,
                        &final_name,
                        &attachment.file_name,
                    ) {
                        Ok(metadata) => metadata,
                        Err(source) => {
                            let dest_path = dest_dir.as_path().join(&final_name);
                            rollback_single_move(
                                &dest_dir,
                                &final_name,
                                &attachment.upload_dir,
                                &attachment.file_name,
                            );
                            MaterializedStagedBatch {
                                dest_dir: Some(dest_dir),
                                cleanup_empty_dest_on_rollback,
                                moved,
                                guard,
                                committed: false,
                            }
                            .rollback();
                            return Err(StagedAttachmentMaterializeError::InspectFile {
                                path: dest_path,
                                source,
                            });
                        }
                    };
                    moved.push(MovedStagedAttachment {
                        upload_id: attachment.upload_id,
                        upload_dir: attachment.upload_dir,
                        meta_path: attachment.meta_path,
                        source_name: attachment.file_name,
                        metadata,
                    });
                }
                Err((dest_name, source)) => {
                    let source_path = attachment.upload_dir.as_path().join(&attachment.file_name);
                    let dest_path = dest_dir.as_path().join(&dest_name);
                    MaterializedStagedBatch {
                        dest_dir: Some(dest_dir),
                        cleanup_empty_dest_on_rollback,
                        moved,
                        guard,
                        committed: false,
                    }
                    .rollback();
                    return Err(StagedAttachmentMaterializeError::MoveFile {
                        source_path,
                        dest_path,
                        source,
                    });
                }
            }
        }

        Ok(MaterializedStagedBatch {
            dest_dir: Some(dest_dir),
            cleanup_empty_dest_on_rollback,
            moved,
            guard,
            committed: false,
        })
    }
}

impl MaterializedStagedBatch {
    fn empty() -> Self {
        Self {
            dest_dir: None,
            cleanup_empty_dest_on_rollback: false,
            moved: Vec::new(),
            guard: None,
            committed: true,
        }
    }

    #[must_use]
    pub fn entries(&self) -> &[MovedStagedAttachment] {
        &self.moved
    }

    pub fn commit(mut self) {
        self.committed = true;
        drop(self.dest_dir.take());
        for entry in self.moved.drain(..) {
            let upload_dir = entry.upload_dir.as_path().to_path_buf();
            drop(entry.upload_dir);
            remove_tree_sync_logged(&upload_dir);
            if let Some(parent) = upload_dir.parent() {
                remove_dir_if_empty(parent);
            }
            remove_file_sync_logged(&entry.meta_path);
            if let Some(parent) = entry.meta_path.parent() {
                remove_dir_if_empty(parent);
            }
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
                rollback_single_move(
                    &dest_dir,
                    &entry.metadata.storage_name,
                    &entry.upload_dir,
                    &entry.source_name,
                );
            }
            let dest_path = dest_dir.as_path().to_path_buf();
            drop(dest_dir);
            if self.cleanup_empty_dest_on_rollback {
                remove_dir_if_empty(&dest_path);
            }
        }
        if let Some(mut guard) = self.guard.take() {
            guard.release_on_rollback();
        }
    }
}

impl Drop for MaterializedStagedBatch {
    fn drop(&mut self) {
        self.rollback_inner();
    }
}

fn rollback_single_move(
    dest_dir: &ConfinedDir,
    dest_name: &str,
    upload_dir: &ConfinedDir,
    source_name: &str,
) {
    if let Err(err) = dest_dir.move_regular_file_replacing(
        OsStr::new(dest_name),
        upload_dir,
        OsStr::new(source_name),
    ) {
        warn!(
            source = %dest_dir.as_path().join(dest_name).display(),
            target = %upload_dir.as_path().join(source_name).display(),
            %err,
            "failed to roll back materialized attachment"
        );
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

fn collision_candidates(original: &str, upload_id: Uuid) -> [String; 3] {
    let full_hex = upload_id.simple().to_string();
    let short_hex = &full_hex[..SHORT_UPLOAD_ID_HEX_CHARS];
    [
        original.to_owned(),
        format_with_suffix(original, short_hex),
        format_with_suffix(original, &full_hex),
    ]
}

pub(crate) fn format_with_suffix(original: &str, suffix: &str) -> String {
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
