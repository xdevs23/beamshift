// SPDX-License-Identifier: AGPL-3.0-only

use std::fs;
use std::path::PathBuf;
use std::time::{Duration, SystemTime};

use axum::body::Body;
use beamshift_confined_fs::ConfinedDir;
use beamshift_core::project::ProjectId;
use uuid::Uuid;

use crate::attachment_name::AttachmentFileName;

use super::{
    DEFAULT_STAGED_ATTACHMENT_TTL, PendingDeleteOutcome, StagedAttachmentDeleteError,
    StagedAttachmentMaterializeError, StagedAttachmentResolveError, StagedAttachmentStore,
    StagedAttachmentStoreError, format_with_suffix, metadata_path_for,
};

struct TempDirGuard {
    path: PathBuf,
}

impl TempDirGuard {
    fn new(label: &str) -> Result<Self, std::io::Error> {
        let path = std::env::temp_dir().join(format!(
            "beamshift-staged-attachments-{label}-{}",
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

fn open_dest_dir(dest: &std::path::Path) -> Result<ConfinedDir, StagedAttachmentMaterializeError> {
    ConfinedDir::ensure_private(dest).map_err(|source| StagedAttachmentMaterializeError::Confined {
        path: dest.to_path_buf(),
        source,
    })
}

#[tokio::test]
async fn store_claim_materialize_and_disambiguate_collisions_deterministically()
-> Result<(), String> {
    let root = TempDirGuard::new("roundtrip").map_err(|err| err.to_string())?;
    let store =
        StagedAttachmentStore::open(root.path.join("pending")).map_err(|err| err.to_string())?;
    let dest_dir = root.path.join("dest");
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
        .materialize_into(|| open_dest_dir(&dest_dir), false)
        .map_err(|err| err.to_string())?;
    let batch_names: Vec<String> = batch
        .entries()
        .iter()
        .map(|entry| entry.metadata().storage_name.clone())
        .collect();
    assert_eq!(
        batch_names,
        vec![
            String::from("design_spec_final_.png"),
            expected_second_name.clone(),
        ]
    );
    assert_eq!(
        batch.entries()[1].metadata().display_name,
        "design_spec_final_.png"
    );
    assert_eq!(batch.entries()[0].metadata().size_bytes, 17);
    assert_eq!(
        batch.entries()[0].metadata().media_type,
        "application/octet-stream"
    );
    batch.commit();

    assert_eq!(
        fs::read_to_string(dest_dir.join("design_spec_final_.png"))
            .map_err(|err| err.to_string())?,
        "first-image-bytes"
    );
    assert_eq!(
        fs::read_to_string(dest_dir.join(&expected_second_name)).map_err(|err| err.to_string())?,
        "second-image-bytes"
    );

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
        .materialize_into(|| open_dest_dir(&dest_dir), false)
        .map_err(|err| err.to_string())?;
    let arch_names: Vec<String> = arch_batch
        .entries()
        .iter()
        .map(|entry| entry.metadata().storage_name.clone())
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
async fn rejects_traversal_invalid_uuids_duplicates_and_multi_file_dirs() -> Result<(), String> {
    let root = TempDirGuard::new("validation").map_err(|err| err.to_string())?;
    let pending_root = root.path.join("pending");
    let store = StagedAttachmentStore::open(pending_root.clone()).map_err(|err| err.to_string())?;
    let good_project = ProjectId::new(Uuid::new_v4().to_string());
    let bad_project = ProjectId::new("../escape");
    let name = AttachmentFileName::sanitized_from_client_name("notes.txt");

    assert!(matches!(
        store.store(&bad_project, &name, Body::from("x")).await,
        Err(StagedAttachmentStoreError::InvalidProjectId)
    ));
    assert!(matches!(
        store.delete_pending(&good_project, "../escape").await,
        Err(StagedAttachmentDeleteError::InvalidAttachmentId)
    ));
    assert!(matches!(
        store
            .delete_pending(&bad_project, &Uuid::new_v4().to_string())
            .await,
        Err(StagedAttachmentDeleteError::InvalidProjectId)
    ));

    let staged = store
        .store(&good_project, &name, Body::from("hello"))
        .await
        .map_err(|err| err.to_string())?;

    assert!(matches!(
        store.claim_batch(&good_project, &[staged.id.clone(), staged.id.clone()]),
        Err(StagedAttachmentResolveError::DuplicateAttachmentId { .. })
    ));
    assert!(matches!(
        store.claim_batch(&good_project, &[Uuid::new_v4().to_string()]),
        Err(StagedAttachmentResolveError::AttachmentNotFound { .. })
    ));

    let other_project = ProjectId::new(Uuid::new_v4().to_string());
    assert!(matches!(
        store.claim_batch(&other_project, std::slice::from_ref(&staged.id)),
        Err(StagedAttachmentResolveError::AttachmentNotFound { .. })
    ));

    let upload_dir = pending_root.join(good_project.as_str()).join(&staged.id);
    fs::write(upload_dir.join("unexpected.txt"), b"extra").map_err(|err| err.to_string())?;
    assert!(matches!(
        store.claim_batch(&good_project, &[staged.id]),
        Err(StagedAttachmentResolveError::UnexpectedDirectoryState { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn supports_dot_part_user_filename_end_to_end() -> Result<(), String> {
    let root = TempDirGuard::new("dot-part").map_err(|err| err.to_string())?;
    let store =
        StagedAttachmentStore::open(root.path.join("pending")).map_err(|err| err.to_string())?;
    let dest_dir = root.path.join("dest");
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
        .materialize_into(|| open_dest_dir(&dest_dir), false)
        .map_err(|err| err.to_string())?;
    assert_eq!(
        batch
            .entries()
            .iter()
            .map(|entry| entry.metadata().storage_name.clone())
            .collect::<Vec<_>>(),
        vec![String::from(".notes.part")]
    );
    batch.commit();

    assert_eq!(
        fs::read_to_string(dest_dir.join(".notes.part")).map_err(|err| err.to_string())?,
        "part-file-body"
    );
    Ok(())
}

#[tokio::test]
async fn serializes_concurrent_claims_and_racing_delete() -> Result<(), String> {
    let root = TempDirGuard::new("race").map_err(|err| err.to_string())?;
    let store =
        StagedAttachmentStore::open(root.path.join("pending")).map_err(|err| err.to_string())?;
    let dest_dir = root.path.join("dest");
    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    let name = AttachmentFileName::sanitized_from_client_name("race.txt");
    let staged = store
        .store(&project_id, &name, Body::from("content"))
        .await
        .map_err(|err| err.to_string())?;

    let first_claim = store
        .claim_batch(&project_id, std::slice::from_ref(&staged.id))
        .map_err(|err| err.to_string())?;
    assert!(matches!(
        store.claim_batch(&project_id, std::slice::from_ref(&staged.id)),
        Err(StagedAttachmentResolveError::AttachmentNotFound { .. })
    ));

    let outcome = store
        .delete_pending(&project_id, &staged.id)
        .await
        .map_err(|err| err.to_string())?;
    assert_eq!(outcome, PendingDeleteOutcome::DeferredToClaim);

    let batch = first_claim
        .materialize_into(|| open_dest_dir(&dest_dir), true)
        .map_err(|err| err.to_string())?;
    batch.rollback();

    assert!(!dest_dir.exists());
    assert!(matches!(
        store.claim_batch(&project_id, &[staged.id]),
        Err(StagedAttachmentResolveError::AttachmentNotFound { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn delete_project_and_reconcile_startup_preserve_fresh_and_expire_stale() -> Result<(), String>
{
    let root = TempDirGuard::new("cleanup").map_err(|err| err.to_string())?;
    let pending_root = root.path.join("pending");
    let store = StagedAttachmentStore::open(pending_root.clone()).map_err(|err| err.to_string())?;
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
    let project_b_uuid = Uuid::parse_str(project_b.as_str()).map_err(|err| err.to_string())?;
    let staged_b_uuid = Uuid::parse_str(&staged_b.id).map_err(|err| err.to_string())?;
    let staged_b_meta = metadata_path_for(&pending_root, project_b_uuid, staged_b_uuid);
    assert!(staged_b_meta.exists());

    store.delete_project_pending(&project_a).await;
    assert!(!pending_root.join(project_a.as_str()).exists());
    assert!(matches!(
        store.claim_batch(&project_a, &[staged_a.id]),
        Err(StagedAttachmentResolveError::AttachmentNotFound { .. })
    ));

    let stray_part = pending_root.join(".tmp").join("incomplete.part");
    fs::write(&stray_part, b"partial").map_err(|err| err.to_string())?;
    let orphan_meta = metadata_path_for(&pending_root, project_b_uuid, Uuid::new_v4());
    fs::write(&orphan_meta, b"{}").map_err(|err| err.to_string())?;

    drop(store);
    let restarted =
        StagedAttachmentStore::open(pending_root.clone()).map_err(|err| err.to_string())?;
    restarted
        .reconcile_startup(DEFAULT_STAGED_ATTACHMENT_TTL)
        .await;
    assert!(!stray_part.exists());
    assert!(!orphan_meta.exists());
    assert!(staged_b_meta.exists());

    let opened = restarted
        .open_pending_for_owner(
            super::StagedAttachmentOwner::Project(&project_b),
            &staged_b.id,
        )
        .map_err(|err| err.to_string())?;
    assert_eq!(opened.file_name, "report.pdf");
    drop(opened);

    let future = SystemTime::now() + DEFAULT_STAGED_ATTACHMENT_TTL + Duration::from_secs(60);
    restarted
        .prune_expired_at(future, DEFAULT_STAGED_ATTACHMENT_TTL)
        .await;
    assert!(!staged_b_meta.exists());
    assert!(!pending_root.join(project_b.as_str()).exists());
    assert!(matches!(
        restarted.claim_batch(&project_b, &[staged_b.id]),
        Err(StagedAttachmentResolveError::AttachmentNotFound { .. })
    ));
    Ok(())
}

#[tokio::test]
async fn prune_expired_skips_in_flight_claimed_attachments() -> Result<(), String> {
    let root = TempDirGuard::new("prune-inflight").map_err(|err| err.to_string())?;
    let pending_root = root.path.join("pending");
    let dest_dir = root.path.join("dest");
    let store = StagedAttachmentStore::open(pending_root.clone()).map_err(|err| err.to_string())?;
    let project_id = ProjectId::new(Uuid::new_v4().to_string());
    let name = AttachmentFileName::sanitized_from_client_name("active.txt");
    let staged = store
        .store(&project_id, &name, Body::from("live-bytes"))
        .await
        .map_err(|err| err.to_string())?;

    let claimed = store
        .claim_batch(&project_id, std::slice::from_ref(&staged.id))
        .map_err(|err| err.to_string())?;
    let future = SystemTime::now() + DEFAULT_STAGED_ATTACHMENT_TTL + Duration::from_secs(60);
    store
        .prune_expired_at(future, DEFAULT_STAGED_ATTACHMENT_TTL)
        .await;

    let batch = claimed
        .materialize_into(|| open_dest_dir(&dest_dir), false)
        .map_err(|err| err.to_string())?;
    batch.commit();
    assert_eq!(
        fs::read_to_string(dest_dir.join("active.txt")).map_err(|err| err.to_string())?,
        "live-bytes"
    );
    let project_uuid = Uuid::parse_str(project_id.as_str()).map_err(|err| err.to_string())?;
    let upload_uuid = Uuid::parse_str(&staged.id).map_err(|err| err.to_string())?;
    assert!(!metadata_path_for(&pending_root, project_uuid, upload_uuid).exists());
    Ok(())
}

#[tokio::test]
async fn rollback_restores_staged_file_on_failure() -> Result<(), String> {
    let root = TempDirGuard::new("rollback").map_err(|err| err.to_string())?;
    let dest_dir = root.path.join("dest");
    let store =
        StagedAttachmentStore::open(root.path.join("pending")).map_err(|err| err.to_string())?;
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
        .materialize_into(|| open_dest_dir(&dest_dir), false)
        .map_err(|err| err.to_string())?;
    batch.rollback();

    assert!(!dest_dir.join("diagram.png").exists());
    assert!(store.claim_batch(&project_id, &[staged.id]).is_ok());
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
