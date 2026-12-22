// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::ffi::OsStr;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use beamshift_confined_fs::{ConfinedPathError, ConfinedRoot};
use serde::{Deserialize, Serialize};
use tracing::warn;
use uuid::Uuid;

use crate::local_attachments::remove_tree_logged;
use crate::private_files::write_private_file_atomic;

use super::error::StagedAttachmentStoreError;
use super::guards::{InFlightMap, try_acquire_prune_guard};
use super::{
    TEMP_UPLOADS_DIR, find_staged_file_name, remove_dir_if_empty, remove_file_sync_logged,
};

pub(super) const META_DIR: &str = ".meta";

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct StagedAttachmentMetadata {
    pub(super) id: String,
    pub(super) name: String,
    pub(super) size_bytes: u64,
    pub(super) staged_at_unix_secs: u64,
}

pub(crate) fn metadata_path_for(
    pending_root: &Path,
    project_uuid: Uuid,
    upload_uuid: Uuid,
) -> PathBuf {
    pending_root
        .join(META_DIR)
        .join(project_uuid.to_string())
        .join(format!("{upload_uuid}.json"))
}

pub(super) fn write_metadata_sidecar(
    root: &ConfinedRoot,
    project_uuid: Uuid,
    upload_uuid: Uuid,
    name: &str,
    size_bytes: u64,
    staged_at: SystemTime,
) -> Result<(), StagedAttachmentStoreError> {
    let project_meta_dir = root
        .open_dir_handle()
        .and_then(|root_dir| {
            let meta_root = root_dir.ensure_private_subdir(OsStr::new(META_DIR))?;
            meta_root.ensure_private_subdir(OsStr::new(&project_uuid.to_string()))
        })
        .map_err(StagedAttachmentStoreError::Confined)?;
    let meta_path = project_meta_dir
        .as_path()
        .join(format!("{upload_uuid}.json"));
    let metadata = StagedAttachmentMetadata {
        id: upload_uuid.to_string(),
        name: name.to_owned(),
        size_bytes,
        staged_at_unix_secs: unix_secs(staged_at),
    };
    let encoded = serde_json::to_vec(&metadata)
        .map_err(|source| StagedAttachmentStoreError::SerializeMetadata { source })?;
    write_private_file_atomic(&meta_path, &encoded).map_err(|source| {
        StagedAttachmentStoreError::WriteFile {
            path: meta_path,
            source,
        }
    })
}

pub(super) async fn remove_metadata_sidecar_async(
    pending_root: &Path,
    project_uuid: Uuid,
    upload_uuid: Uuid,
) {
    let meta_path = metadata_path_for(pending_root, project_uuid, upload_uuid);
    remove_file_async_logged(&meta_path).await;
    if let Some(parent) = meta_path.parent() {
        remove_dir_if_empty(parent);
    }
}

pub(super) async fn remove_project_metadata(
    root: &ConfinedRoot,
    project_uuid: Uuid,
    active_uploads: &HashSet<Uuid>,
) {
    let rel_dir = PathBuf::from(META_DIR).join(project_uuid.to_string());
    let project_meta_dir = match root.resolve_dir_nofollow(&rel_dir) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => return,
        Err(err) => {
            warn!(
                project_id = %project_uuid,
                %err,
                "failed to resolve staged attachment metadata directory for deleted project"
            );
            return;
        }
    };
    if active_uploads.is_empty() {
        remove_tree_logged(&project_meta_dir).await;
        return;
    }
    let mut entries = match tokio::fs::read_dir(&project_meta_dir).await {
        Ok(entries) => entries,
        Err(err) => {
            warn!(
                path = %project_meta_dir.display(),
                %err,
                "failed to list staged attachment metadata for deleted project"
            );
            return;
        }
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                let is_active = parse_metadata_upload_uuid(&entry.file_name())
                    .is_some_and(|uid| active_uploads.contains(&uid));
                if !is_active {
                    remove_file_async_logged(&entry.path()).await;
                }
            }
            Ok(None) => break,
            Err(err) => {
                warn!(
                    path = %project_meta_dir.display(),
                    %err,
                    "failed to read staged attachment metadata for deleted project"
                );
                break;
            }
        }
    }
    remove_dir_if_empty(&project_meta_dir);
}

pub(super) async fn clean_temp_uploads_dir(pending_root: &Path) {
    let temp_dir = pending_root.join(TEMP_UPLOADS_DIR);
    let mut entries = match tokio::fs::read_dir(&temp_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(
                path = %temp_dir.display(),
                %err,
                "failed to list temporary staged uploads during startup cleanup"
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
                    Ok(_) => remove_file_async_logged(&path).await,
                    Err(err) => {
                        warn!(
                            path = %path.display(),
                            %err,
                            "failed to inspect temporary staged upload entry"
                        );
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                warn!(
                    path = %temp_dir.display(),
                    %err,
                    "failed to read temporary staged uploads directory"
                );
                break;
            }
        }
    }
}

pub(super) async fn prune_expired_entries(
    root: &ConfinedRoot,
    in_flight: &InFlightMap,
    now: SystemTime,
    max_age: Duration,
) {
    prune_project_uploads(root, in_flight, now, max_age).await;
    prune_orphan_metadata_sidecars(root, in_flight, now, max_age).await;
}

async fn prune_project_uploads(
    root: &ConfinedRoot,
    in_flight: &InFlightMap,
    now: SystemTime,
    max_age: Duration,
) {
    let mut project_entries = match tokio::fs::read_dir(root.as_path()).await {
        Ok(entries) => entries,
        Err(err) => {
            warn!(
                path = %root.as_path().display(),
                %err,
                "failed to list staged attachment root during expiration sweep"
            );
            return;
        }
    };
    loop {
        match project_entries.next_entry().await {
            Ok(Some(entry)) => {
                let raw_name = entry.file_name();
                let Some(name_str) = raw_name.to_str() else {
                    continue;
                };
                if name_str == TEMP_UPLOADS_DIR || name_str == META_DIR {
                    continue;
                }
                let Ok(project_uuid) = Uuid::parse_str(name_str) else {
                    continue;
                };
                match entry.file_type().await {
                    Ok(file_type) if file_type.is_dir() => {
                        prune_single_project_uploads(
                            root,
                            in_flight,
                            project_uuid,
                            &entry.path(),
                            now,
                            max_age,
                        )
                        .await;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(
                            path = %entry.path().display(),
                            %err,
                            "failed to inspect staged project directory during expiration sweep"
                        );
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                warn!(
                    path = %root.as_path().display(),
                    %err,
                    "failed to read staged attachment root during expiration sweep"
                );
                break;
            }
        }
    }
}

async fn prune_single_project_uploads(
    root: &ConfinedRoot,
    in_flight: &InFlightMap,
    project_uuid: Uuid,
    project_dir: &Path,
    now: SystemTime,
    max_age: Duration,
) {
    let mut entries = match tokio::fs::read_dir(project_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(
                path = %project_dir.display(),
                %err,
                "failed to list project staged uploads during expiration sweep"
            );
            return;
        }
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                let raw_name = entry.file_name();
                let Some(upload_uuid) = raw_name.to_str().and_then(|s| Uuid::parse_str(s).ok())
                else {
                    continue;
                };
                let Some(prune_guard) =
                    try_acquire_prune_guard(in_flight, (project_uuid, upload_uuid))
                else {
                    continue;
                };
                reconcile_staged_upload(root, project_uuid, upload_uuid, now, max_age).await;
                drop(prune_guard);
            }
            Ok(None) => break,
            Err(err) => {
                warn!(
                    path = %project_dir.display(),
                    %err,
                    "failed to read project staged uploads during expiration sweep"
                );
                break;
            }
        }
    }
    remove_dir_if_empty(project_dir);
}

async fn reconcile_staged_upload(
    root: &ConfinedRoot,
    project_uuid: Uuid,
    upload_uuid: Uuid,
    now: SystemTime,
    max_age: Duration,
) {
    let rel_dir = PathBuf::from(project_uuid.to_string()).join(upload_uuid.to_string());
    let upload_id = upload_uuid.to_string();
    let upload_dir = match root.open_dir_handle_nofollow(&rel_dir) {
        Ok(dir) => dir,
        Err(ConfinedPathError::NotFound) => {
            remove_metadata_sidecar_async(root.as_path(), project_uuid, upload_uuid).await;
            return;
        }
        Err(err) => {
            warn!(
                project_id = %project_uuid,
                attachment_id = %upload_uuid,
                %err,
                "failed confinement check on staged attachment during sweep"
            );
            return;
        }
    };
    let Ok(file_name) = find_staged_file_name(&upload_dir, &upload_id) else {
        let dir_path = upload_dir.as_path().to_path_buf();
        drop(upload_dir);
        remove_tree_logged(&dir_path).await;
        remove_metadata_sidecar_async(root.as_path(), project_uuid, upload_uuid).await;
        return;
    };
    let file_path = upload_dir.as_path().join(&file_name);
    let file_meta = match fs::symlink_metadata(&file_path) {
        Ok(meta) if meta.file_type().is_file() => meta,
        Ok(_) | Err(_) => {
            let dir_path = upload_dir.as_path().to_path_buf();
            drop(upload_dir);
            remove_tree_logged(&dir_path).await;
            remove_metadata_sidecar_async(root.as_path(), project_uuid, upload_uuid).await;
            return;
        }
    };

    let meta_path = metadata_path_for(root.as_path(), project_uuid, upload_uuid);
    let sidecar = read_metadata_sidecar(&meta_path)
        .filter(|meta| meta.id == upload_id && meta.name == file_name);
    let staged_at = if let Some(meta) = sidecar {
        UNIX_EPOCH + Duration::from_secs(meta.staged_at_unix_secs)
    } else {
        let fallback_time = file_meta.modified().unwrap_or(UNIX_EPOCH);
        if !is_expired(fallback_time, now, max_age)
            && let Err(err) = write_metadata_sidecar(
                root,
                project_uuid,
                upload_uuid,
                &file_name,
                file_meta.len(),
                fallback_time,
            )
        {
            warn!(
                project_id = %project_uuid,
                attachment_id = %upload_uuid,
                %err,
                "failed to backfill metadata sidecar for existing staged attachment"
            );
        }
        fallback_time
    };

    if is_expired(staged_at, now, max_age) {
        let dir_path = upload_dir.as_path().to_path_buf();
        drop(upload_dir);
        remove_tree_logged(&dir_path).await;
        remove_metadata_sidecar_async(root.as_path(), project_uuid, upload_uuid).await;
    }
}

async fn prune_orphan_metadata_sidecars(
    root: &ConfinedRoot,
    in_flight: &InFlightMap,
    now: SystemTime,
    max_age: Duration,
) {
    let meta_root = root.as_path().join(META_DIR);
    let mut project_entries = match tokio::fs::read_dir(&meta_root).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(
                path = %meta_root.display(),
                %err,
                "failed to list staged attachment metadata root during sweep"
            );
            return;
        }
    };
    loop {
        match project_entries.next_entry().await {
            Ok(Some(entry)) => {
                let raw_name = entry.file_name();
                let Some(project_uuid) = raw_name.to_str().and_then(|s| Uuid::parse_str(s).ok())
                else {
                    continue;
                };
                match entry.file_type().await {
                    Ok(file_type) if file_type.is_dir() => {
                        prune_project_orphan_metadata(
                            root,
                            in_flight,
                            project_uuid,
                            &entry.path(),
                            now,
                            max_age,
                        )
                        .await;
                    }
                    Ok(_) => {}
                    Err(err) => {
                        warn!(
                            path = %entry.path().display(),
                            %err,
                            "failed to inspect staged metadata project directory"
                        );
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                warn!(
                    path = %meta_root.display(),
                    %err,
                    "failed to read staged attachment metadata root during sweep"
                );
                break;
            }
        }
    }
}

async fn prune_project_orphan_metadata(
    root: &ConfinedRoot,
    in_flight: &InFlightMap,
    project_uuid: Uuid,
    meta_project_dir: &Path,
    now: SystemTime,
    max_age: Duration,
) {
    let mut entries = match tokio::fs::read_dir(meta_project_dir).await {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return,
        Err(err) => {
            warn!(
                path = %meta_project_dir.display(),
                %err,
                "failed to list project staged metadata directory"
            );
            return;
        }
    };
    loop {
        match entries.next_entry().await {
            Ok(Some(entry)) => {
                let path = entry.path();
                let file_name = entry.file_name();
                if let Some(upload_uuid) = parse_metadata_upload_uuid(&file_name) {
                    let Some(prune_guard) =
                        try_acquire_prune_guard(in_flight, (project_uuid, upload_uuid))
                    else {
                        continue;
                    };
                    let upload_dir = root
                        .as_path()
                        .join(project_uuid.to_string())
                        .join(upload_uuid.to_string());
                    match tokio::fs::try_exists(&upload_dir).await {
                        Ok(false) => remove_file_async_logged(&path).await,
                        Ok(true) => {}
                        Err(err) => {
                            warn!(
                                path = %upload_dir.display(),
                                %err,
                                "failed to check staged upload directory for metadata sidecar"
                            );
                        }
                    }
                    drop(prune_guard);
                } else if Path::new(&file_name)
                    .extension()
                    .is_some_and(|ext| ext.eq_ignore_ascii_case("tmp"))
                {
                    let expired = fs::symlink_metadata(&path)
                        .and_then(|meta| meta.modified())
                        .map_or(true, |modified| is_expired(modified, now, max_age));
                    if expired {
                        remove_file_sync_logged(&path);
                    }
                }
            }
            Ok(None) => break,
            Err(err) => {
                warn!(
                    path = %meta_project_dir.display(),
                    %err,
                    "failed to read project staged metadata directory"
                );
                break;
            }
        }
    }
    remove_dir_if_empty(meta_project_dir);
}

fn read_metadata_sidecar(path: &Path) -> Option<StagedAttachmentMetadata> {
    let bytes = match fs::read(path) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return None,
        Err(err) => {
            warn!(
                path = %path.display(),
                %err,
                "failed to read staged attachment metadata sidecar"
            );
            return None;
        }
    };
    match serde_json::from_slice(&bytes) {
        Ok(meta) => Some(meta),
        Err(err) => {
            warn!(
                path = %path.display(),
                %err,
                "ignoring malformed staged attachment metadata sidecar"
            );
            None
        }
    }
}

fn parse_metadata_upload_uuid(file_name: &OsStr) -> Option<Uuid> {
    file_name
        .to_str()
        .and_then(|name| name.strip_suffix(".json"))
        .and_then(|stem| Uuid::parse_str(stem).ok())
}

fn is_expired(staged_at: SystemTime, now: SystemTime, max_age: Duration) -> bool {
    now.duration_since(staged_at)
        .is_ok_and(|age| age >= max_age)
}

fn unix_secs(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

async fn remove_file_async_logged(path: &Path) {
    if let Err(err) = tokio::fs::remove_file(path).await
        && err.kind() != io::ErrorKind::NotFound
    {
        warn!(
            path = %path.display(),
            %err,
            "failed to remove staged attachment file"
        );
    }
}
