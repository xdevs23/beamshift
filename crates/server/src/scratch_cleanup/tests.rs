// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::fs;
use std::path::PathBuf;
use std::sync::Arc;

use beamshift_core::ledger::LedgerStore;
use beamshift_core::project::{NewProject, ProjectId, ProjectSourceKind, ProjectStore};
use beamshift_core::terminal::{TabExitHook, TabId, TabKind, TabMeta, TabOwner, TabState};
use beamshift_store::SqliteStore;
use uuid::Uuid;

use super::{
    ExplicitScratchDeleteError, ScratchCleanup, create_unique_scratch_session,
    sweep_inactive_scratch_dirs,
};
use crate::scratch;

struct CleanupDir(PathBuf);

impl Drop for CleanupDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0)
            && err.kind() != std::io::ErrorKind::NotFound
        {
            eprintln!("failed to remove test dir {}: {err}", self.0.display());
        }
    }
}

#[test]
fn sweep_protects_existing_scratch_conversations_and_tracked_dirs()
-> Result<(), Box<dyn std::error::Error>> {
    let data_dir = std::env::temp_dir().join(format!("bs-sweep-protect-{}", Uuid::new_v4()));
    fs::create_dir_all(&data_dir)?;
    let _data_guard = CleanupDir(data_dir.clone());
    let store = SqliteStore::open(&data_dir)?;

    let db_scratch = create_unique_scratch_session(&store)
        .map_err(|err| format!("failed to create db scratch dir: {err:?}"))?;
    let _db_guard = CleanupDir(db_scratch.dir.clone());
    let db_dir_str = db_scratch.dir.to_str().ok_or("non-utf8 path")?;
    let (_conv, _) = store.create_scratch_conversation(&db_scratch.name, db_dir_str, &[])?;

    let extra_kept = scratch::create_scratch_session_with_check(|_| false)?;
    let _extra_guard = CleanupDir(extra_kept.dir.clone());

    let orphan = scratch::create_scratch_session_with_check(|_| false)?;
    let _orphan_guard = CleanupDir(orphan.dir.clone());

    let extra_set = HashSet::from([extra_kept.dir.clone()]);
    sweep_inactive_scratch_dirs(&store, &data_dir, &extra_set, |_| false);

    assert!(db_scratch.dir.is_dir());
    assert!(extra_kept.dir.is_dir());
    assert!(!orphan.dir.exists());
    Ok(())
}

#[test]
fn sweep_fails_closed_on_store_error_or_booting_record_io_error()
-> Result<(), Box<dyn std::error::Error>> {
    let data_dir = std::env::temp_dir().join(format!("bs-sweep-failclosed-{}", Uuid::new_v4()));
    fs::create_dir_all(&data_dir)?;
    let _data_guard = CleanupDir(data_dir.clone());
    let store = SqliteStore::open(&data_dir)?;

    let victim = scratch::create_scratch_session_with_check(|_| false)?;
    let _victim_guard = CleanupDir(victim.dir.clone());

    let booting_records_blocker = data_dir.join("manager-booting-vms");
    fs::write(&booting_records_blocker, "not a directory")?;
    sweep_inactive_scratch_dirs(&store, &data_dir, &HashSet::new(), |_| false);
    assert!(victim.dir.is_dir());
    fs::remove_file(&booting_records_blocker)?;

    store.transact(|tx| {
        tx.execute_batch("DROP TABLE scratch_conversations;")
            .map_err(|source| beamshift_store::StoreError::Query {
                operation: "drop scratch_conversations for fail-closed test",
                source,
            })
    })?;

    sweep_inactive_scratch_dirs(&store, &data_dir, &HashSet::new(), |_| false);
    assert!(victim.dir.is_dir());
    Ok(())
}

#[test]
fn non_empty_scratch_dirs_survive_tab_exit_vm_stop_and_sweep_until_explicit_delete()
-> Result<(), Box<dyn std::error::Error>> {
    let data_dir =
        std::env::temp_dir().join(format!("bs-scratch-nondestructive-{}", Uuid::new_v4()));
    fs::create_dir_all(&data_dir)?;
    let _data_guard = CleanupDir(data_dir.clone());
    let store = Arc::new(SqliteStore::open(&data_dir)?);
    let cleanup = ScratchCleanup::new(Arc::clone(&store));

    let populated = scratch::create_scratch_session_with_check(|_| false)?;
    let _populated_guard = CleanupDir(populated.dir.clone());
    fs::write(populated.dir.join("artifact.txt"), "important output")?;

    let empty = scratch::create_scratch_session_with_check(|_| false)?;
    let _empty_guard = CleanupDir(empty.dir.clone());

    let meta = TabMeta {
        id: TabId::new("tab-scratch-1"),
        owner: TabOwner::Scratch(populated.clone()),
        kind: TabKind::Vm,
        label: String::from("shell"),
        entrypoint: None,
        vm_id: None,
        workdir: Some(populated.dir.to_string_lossy().into_owned()),
        title: None,
        state: TabState::Exited { code: 0 },
        created_at: 0,
    };
    cleanup.tab_exited(&meta);
    assert!(populated.dir.join("artifact.txt").is_file());

    assert!(cleanup.discard_stopped_vm_dir(&populated.dir).is_none());
    assert!(populated.dir.join("artifact.txt").is_file());

    assert!(cleanup.discard_stopped_vm_dir(&empty.dir).is_some());
    assert!(!empty.dir.exists());

    let populated_for_sweep = scratch::create_scratch_session_with_check(|_| false)?;
    let _sweep_guard = CleanupDir(populated_for_sweep.dir.clone());
    fs::write(populated_for_sweep.dir.join("keep.txt"), "preserved")?;

    let empty_for_sweep = scratch::create_scratch_session_with_check(|_| false)?;
    let _empty_sweep_guard = CleanupDir(empty_for_sweep.dir.clone());

    sweep_inactive_scratch_dirs(&store, &data_dir, &HashSet::new(), |dir| {
        dir != populated_for_sweep.dir && dir != empty_for_sweep.dir
    });
    assert!(populated_for_sweep.dir.join("keep.txt").is_file());
    assert!(!empty_for_sweep.dir.exists());

    assert!(
        cleanup
            .delete_scratch_dir_explicit(&populated.dir)?
            .is_some()
    );
    assert!(!populated.dir.exists());
    Ok(())
}

#[test]
fn explicit_scratch_delete_returns_error_when_protected_by_registered_project()
-> Result<(), Box<dyn std::error::Error>> {
    let data_dir =
        std::env::temp_dir().join(format!("bs-scratch-protected-err-{}", Uuid::new_v4()));
    fs::create_dir_all(&data_dir)?;
    let _data_guard = CleanupDir(data_dir.clone());
    let store = Arc::new(SqliteStore::open(&data_dir)?);
    let cleanup = ScratchCleanup::new(Arc::clone(&store));

    let scratch_session = scratch::create_scratch_session_with_check(|_| false)?;
    let _scratch_guard = CleanupDir(scratch_session.dir.clone());
    fs::write(scratch_session.dir.join("keep.txt"), "registered project")?;

    let project = store.create_project(&NewProject {
        id: ProjectId::new("proj-adopted-scratch"),
        name: String::from("Adopted"),
        root_path: scratch_session.dir.to_string_lossy().into_owned(),
        source_kind: ProjectSourceKind::Local,
        remote_url: None,
    })?;
    assert_eq!(project.id.as_str(), "proj-adopted-scratch");

    let err = cleanup
        .delete_scratch_dir_explicit(&scratch_session.dir)
        .err()
        .ok_or("expected ProtectedByProject error")?;
    assert!(matches!(
        err,
        ExplicitScratchDeleteError::ProtectedByProject
    ));
    assert!(scratch_session.dir.join("keep.txt").is_file());
    Ok(())
}
