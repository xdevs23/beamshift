// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tracing::warn;
use uuid::Uuid;

use super::error::StagedAttachmentResolveError;
use super::{
    metadata_path_for, remove_dir_if_empty, remove_file_sync_logged, remove_tree_sync_logged,
};

#[derive(Debug, Clone, Copy)]
pub(super) enum InFlightOp {
    Claimed { delete_requested: bool },
    Deleting,
}

pub(super) type InFlightMap = Arc<Mutex<HashMap<(Uuid, Uuid), InFlightOp>>>;

pub(super) struct ClaimGuard {
    in_flight: InFlightMap,
    entries: Vec<((Uuid, Uuid), PathBuf, PathBuf)>,
}

impl ClaimGuard {
    pub(super) fn acquire(
        in_flight: &InFlightMap,
        pending_root: &std::path::Path,
        project_uuid: Uuid,
        project_segment: &str,
        parsed: &[(&String, Uuid)],
    ) -> Result<Self, StagedAttachmentResolveError> {
        let mut guard = lock_in_flight(in_flight);
        for &(raw_id, upload_uuid) in parsed {
            if guard.contains_key(&(project_uuid, upload_uuid)) {
                return Err(StagedAttachmentResolveError::AttachmentNotFound {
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
            let upload_dir = pending_root
                .join(project_segment)
                .join(upload_uuid.to_string());
            let meta_path = metadata_path_for(pending_root, project_uuid, upload_uuid);
            entries.push((key, upload_dir, meta_path));
        }
        Ok(Self {
            in_flight: Arc::clone(in_flight),
            entries,
        })
    }

    pub(super) fn release_on_commit(mut self) {
        if self.entries.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.entries);
        let mut guard = lock_in_flight(&self.in_flight);
        for (key, _, _) in entries {
            if guard.remove(&key).is_none() {
                warn!(
                    project_id = %key.0,
                    attachment_id = %key.1,
                    "committed attachment claim was already absent from in-flight map"
                );
            }
        }
    }

    pub(super) fn release_on_rollback(&mut self) {
        if self.entries.is_empty() {
            return;
        }
        let entries = std::mem::take(&mut self.entries);
        let mut dirs_to_delete = Vec::new();
        {
            let mut guard = lock_in_flight(&self.in_flight);
            for (key, upload_dir, meta_path) in entries {
                if let Some(InFlightOp::Claimed {
                    delete_requested: true,
                }) = guard.remove(&key)
                {
                    dirs_to_delete.push((upload_dir, meta_path));
                }
            }
        }
        for (dir, meta_path) in dirs_to_delete {
            remove_tree_sync_logged(&dir);
            if let Some(parent) = dir.parent() {
                remove_dir_if_empty(parent);
            }
            remove_file_sync_logged(&meta_path);
            if let Some(parent) = meta_path.parent() {
                remove_dir_if_empty(parent);
            }
        }
    }
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        self.release_on_rollback();
    }
}

pub(super) struct DeleteGuard {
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

pub(super) enum DeleteGuardAcquisition {
    Acquired(DeleteGuard),
    DeferredToClaim,
    AlreadyDeleting,
}

pub(super) fn acquire_delete_guard(
    in_flight: &InFlightMap,
    key: (Uuid, Uuid),
) -> DeleteGuardAcquisition {
    let mut guard = lock_in_flight(in_flight);
    match guard.get_mut(&key) {
        Some(InFlightOp::Claimed { delete_requested }) => {
            *delete_requested = true;
            DeleteGuardAcquisition::DeferredToClaim
        }
        Some(InFlightOp::Deleting) => DeleteGuardAcquisition::AlreadyDeleting,
        None => {
            if guard.insert(key, InFlightOp::Deleting).is_some() {
                warn!(
                    project_id = %key.0,
                    attachment_id = %key.1,
                    "replaced unexpected existing in-flight attachment delete entry"
                );
            }
            DeleteGuardAcquisition::Acquired(DeleteGuard {
                in_flight: Arc::clone(in_flight),
                key,
            })
        }
    }
}

pub(super) fn try_acquire_prune_guard(
    in_flight: &InFlightMap,
    key: (Uuid, Uuid),
) -> Option<DeleteGuard> {
    let mut guard = lock_in_flight(in_flight);
    if guard.contains_key(&key) {
        return None;
    }
    if guard.insert(key, InFlightOp::Deleting).is_some() {
        warn!(
            project_id = %key.0,
            attachment_id = %key.1,
            "replaced unexpected existing in-flight attachment prune entry"
        );
    }
    Some(DeleteGuard {
        in_flight: Arc::clone(in_flight),
        key,
    })
}

pub(super) fn mark_project_claims_for_delete(
    in_flight: &InFlightMap,
    project_uuid: Uuid,
) -> HashSet<Uuid> {
    let mut guard = lock_in_flight(in_flight);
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
}

fn lock_in_flight(map: &InFlightMap) -> MutexGuard<'_, HashMap<(Uuid, Uuid), InFlightOp>> {
    map.lock().unwrap_or_else(PoisonError::into_inner)
}
