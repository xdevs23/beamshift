// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use beamshift_actor::lock_unpoison;
use beamshift_confined_fs::{resolve_existing_path, resolve_with_existing_parent};
use beamshift_contracts::ScratchSummary;
use beamshift_core::ledger::LedgerStore;
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::ProjectStore;
use beamshift_core::terminal::{ScratchSession, TabExitHook, TabMeta, TabOwner};
use beamshift_core::worktree::WorktreeStore;
use beamshift_store::{SqliteStore, StoreError};
use tracing::{debug, error, info, warn};

use crate::manager_vm;
use crate::scratch::{self, ProjectRoots, ScratchError, ScratchRemoval};
use crate::vms;

pub struct ScratchCleanup {
    store: Arc<SqliteStore>,
    project_roots_lock: Mutex<()>,
}

impl ScratchCleanup {
    pub const fn new(store: Arc<SqliteStore>) -> Self {
        Self {
            store,
            project_roots_lock: Mutex::new(()),
        }
    }

    pub fn update_project_roots<R>(&self, update: impl FnOnce(&SqliteStore) -> R) -> R {
        let guard = lock_unpoison(&self.project_roots_lock);
        let result = update(&self.store);
        drop(guard);
        result
    }

    pub fn discard_stopped_vm_dir(&self, dir: &Path) -> Option<ScratchSummary> {
        match self.with_current_project_roots(|project_roots| {
            let running_vm_paths = active_vm_paths(project_roots);
            if path_matches_any(dir, &running_vm_paths) {
                warn!(
                    path = %dir.display(),
                    "kept scratch session folder because a VM is still running in it"
                );
                None
            } else {
                discard_empty_scratch_dir(dir, project_roots)
            }
        }) {
            Ok(removed) => removed
                .as_ref()
                .and_then(scratch::summarize_scratch_session),
            Err(err) => {
                error!(
                    %err,
                    path = %dir.display(),
                    "kept stopped VM scratch folder because projects could not be read"
                );
                None
            }
        }
    }

    pub fn delete_scratch_dir_explicit(&self, dir: &Path) -> Option<ScratchSummary> {
        match self.with_current_project_roots(|project_roots| {
            let running_vm_paths = active_vm_paths(project_roots);
            if path_matches_any(dir, &running_vm_paths) {
                warn!(
                    path = %dir.display(),
                    "kept scratch session folder because a VM is still running in it"
                );
                None
            } else {
                delete_scratch_dir_confirmed(dir, project_roots)
            }
        }) {
            Ok(removed) => removed
                .as_ref()
                .and_then(scratch::summarize_scratch_session),
            Err(err) => {
                error!(
                    %err,
                    path = %dir.display(),
                    "kept scratch folder because projects could not be read"
                );
                None
            }
        }
    }

    fn with_current_project_roots<R>(
        &self,
        work: impl FnOnce(&ProjectRoots) -> R,
    ) -> Result<R, StoreError> {
        let guard = lock_unpoison(&self.project_roots_lock);
        let result = load_project_roots(&self.store).map(|project_roots| work(&project_roots));
        drop(guard);
        result
    }
}

impl TabExitHook for ScratchCleanup {
    fn tab_exited(&self, meta: &TabMeta) {
        let TabOwner::Scratch(session) = &meta.owner else {
            return;
        };
        let removed = self.with_current_project_roots(|project_roots| {
            let running_vm_paths = active_vm_paths(project_roots);
            if path_matches_any(&session.dir, &running_vm_paths) {
                None
            } else {
                discard_empty_scratch_dir(&session.dir, project_roots)
            }
        });
        match removed {
            Ok(Some(removed)) => debug!(
                path = %removed.dir.display(),
                "removed empty scratch session folder after its tab exited"
            ),
            Ok(None) => {}
            Err(err) => {
                error!(%err, "kept scratch session folder because projects could not be read");
            }
        }
    }
}

pub fn load_project_roots(store: &SqliteStore) -> Result<ProjectRoots, StoreError> {
    let projects = store.list_projects()?;
    let worktrees = store.list_all_worktrees()?;
    let paths = projects
        .iter()
        .map(|project| project.root_path.as_str())
        .chain(worktrees.iter().map(|worktree| worktree.path.as_str()));
    Ok(ProjectRoots::from_root_paths(paths))
}

pub fn load_existing_scratch_dirs(store: &SqliteStore) -> Result<HashSet<PathBuf>, StoreError> {
    let conversations = store.list_scratch_conversations()?;
    let mut dirs = HashSet::with_capacity(conversations.len());
    for (_, scratch_session) in conversations {
        insert_path_variants(&mut dirs, &scratch_session.dir);
    }
    Ok(dirs)
}

#[derive(Debug)]
pub enum CreateUniqueScratchError {
    Store(StoreError),
    Scratch(ScratchError),
}

pub fn create_unique_scratch_session(
    store: &SqliteStore,
) -> Result<ScratchSession, CreateUniqueScratchError> {
    let taken_dirs = load_existing_scratch_dirs(store).map_err(CreateUniqueScratchError::Store)?;
    scratch::create_scratch_session_with_check(|dir| path_matches_any(dir, &taken_dirs))
        .map_err(CreateUniqueScratchError::Scratch)
}

#[derive(Debug)]
enum SweepCollectError {
    Store(StoreError),
    BootingRecords(io::Error),
}

pub fn sweep_inactive_scratch_dirs(
    store: &SqliteStore,
    data_dir: &Path,
    extra_kept_dirs: &HashSet<PathBuf>,
    is_kept: impl Fn(&Path) -> bool,
) {
    let project_roots = match load_project_roots(store) {
        Ok(project_roots) => project_roots,
        Err(err) => {
            error!(%err, "skipped scratch folder cleanup because projects could not be read");
            return;
        }
    };
    let mut kept_dirs = match collect_protected_scratch_dirs(store, data_dir) {
        Ok(dirs) => dirs,
        Err(SweepCollectError::Store(err)) => {
            error!(
                %err,
                "skipped scratch folder cleanup because scratch conversations could not be read"
            );
            return;
        }
        Err(SweepCollectError::BootingRecords(err)) => {
            error!(
                %err,
                "skipped scratch folder cleanup because detached booting VM records could not be read"
            );
            return;
        }
    };
    for vm_path in active_vm_paths(&project_roots) {
        insert_path_variants(&mut kept_dirs, &vm_path);
    }
    for extra in extra_kept_dirs {
        insert_path_variants(&mut kept_dirs, extra);
    }
    let is_active = |dir: &Path| path_matches_any(dir, &kept_dirs) || is_kept(dir);
    if let Err(err) = scratch::sweep_inactive_scratch_dirs(is_active, &project_roots) {
        error!(%err, "failed to clean up inactive scratch session folders");
    }
}

fn collect_protected_scratch_dirs(
    store: &SqliteStore,
    data_dir: &Path,
) -> Result<HashSet<PathBuf>, SweepCollectError> {
    let mut dirs = load_existing_scratch_dirs(store).map_err(SweepCollectError::Store)?;
    let active_sessions = store
        .list_active_manager_sessions()
        .map_err(SweepCollectError::Store)?;
    for session in active_sessions {
        if let Some(scratch) = store
            .get_scratch_session(session.conversation_id)
            .map_err(SweepCollectError::Store)?
        {
            insert_path_variants(&mut dirs, &scratch.dir);
        }
    }
    let booting_conv_ids = manager_vm::scan_detached_booting_conversation_ids(data_dir)
        .map_err(SweepCollectError::BootingRecords)?;
    for conv_id in booting_conv_ids {
        if let Some(scratch) = store
            .get_scratch_session(conv_id)
            .map_err(SweepCollectError::Store)?
        {
            insert_path_variants(&mut dirs, &scratch.dir);
        }
    }
    Ok(dirs)
}

fn insert_path_variants(set: &mut HashSet<PathBuf>, path: &Path) {
    set.extend([path.to_path_buf()]);
    if let Some(resolved) = resolve_existing_path(path)
        .ok()
        .or_else(|| resolve_with_existing_parent(path))
    {
        set.extend([resolved]);
    }
}

fn path_matches_any(path: &Path, set: &HashSet<PathBuf>) -> bool {
    if set.contains(path) {
        return true;
    }
    resolve_existing_path(path)
        .ok()
        .or_else(|| resolve_with_existing_parent(path))
        .is_some_and(|resolved| set.contains(&resolved))
}

fn discard_empty_scratch_dir(dir: &Path, project_roots: &ProjectRoots) -> Option<ScratchSession> {
    let session = scratch::identify_scratch_dir(dir, project_roots);
    match scratch::remove_empty_scratch_dir(dir, project_roots) {
        Ok(ScratchRemoval::Removed) => return session,
        Ok(ScratchRemoval::Missing) => {}
        Ok(ScratchRemoval::KeptNonEmptyFolder) => info!(
            path = %dir.display(),
            "kept non-empty scratch session folder on disk"
        ),
        Ok(ScratchRemoval::KeptProjectFolder) => warn!(
            path = %dir.display(),
            "kept scratch session folder that holds a registered project"
        ),
        Ok(ScratchRemoval::KeptForeignFolder) => warn!(
            path = %dir.display(),
            "kept folder that is no longer a scratch session folder"
        ),
        Err(err) => {
            warn!(path = %dir.display(), %err, "failed to remove empty scratch session folder");
        }
    }
    None
}

fn delete_scratch_dir_confirmed(
    dir: &Path,
    project_roots: &ProjectRoots,
) -> Option<ScratchSession> {
    let session = scratch::identify_scratch_dir(dir, project_roots);
    match scratch::remove_scratch_dir(dir, project_roots) {
        Ok(ScratchRemoval::Removed) => return session,
        Ok(ScratchRemoval::Missing | ScratchRemoval::KeptNonEmptyFolder) => {}
        Ok(ScratchRemoval::KeptProjectFolder) => warn!(
            path = %dir.display(),
            "kept scratch session folder that holds a registered project"
        ),
        Ok(ScratchRemoval::KeptForeignFolder) => warn!(
            path = %dir.display(),
            "kept folder that is no longer a scratch session folder"
        ),
        Err(err) => warn!(path = %dir.display(), %err, "failed to remove scratch session folder"),
    }
    None
}

fn active_vm_paths(project_roots: &ProjectRoots) -> HashSet<PathBuf> {
    let mut paths = HashSet::new();
    for vm in vms::discover_running_vms(None, project_roots) {
        if let Some(project_path) = vm.project_path {
            insert_path_variants(&mut paths, Path::new(&project_path));
        }
    }
    paths
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::fs;
    use std::path::PathBuf;

    use beamshift_core::ledger::LedgerStore;
    use beamshift_store::SqliteStore;
    use uuid::Uuid;

    use super::{create_unique_scratch_session, sweep_inactive_scratch_dirs};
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
        use std::sync::Arc;

        use beamshift_core::terminal::{TabExitHook, TabId, TabKind, TabMeta, TabOwner, TabState};

        use super::ScratchCleanup;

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
                .delete_scratch_dir_explicit(&populated.dir)
                .is_some()
        );
        assert!(!populated.dir.exists());
        Ok(())
    }
}
