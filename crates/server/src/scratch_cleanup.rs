// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::error::Error;
use std::fmt;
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

#[derive(Debug)]
pub enum ExplicitScratchDeleteError {
    VmStillRunning,
    ProtectedByProject,
    ForeignFolder,
    Store(StoreError),
    Io(io::Error),
}

impl fmt::Display for ExplicitScratchDeleteError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::VmStillRunning => {
                formatter.write_str("a VM is still running in this scratch folder")
            }
            Self::ProtectedByProject => {
                formatter.write_str("a registered project uses this scratch folder")
            }
            Self::ForeignFolder => {
                formatter.write_str("folder is no longer a Beamshift scratch session folder")
            }
            Self::Store(_) => formatter.write_str("failed to read registered projects"),
            Self::Io(_) => formatter.write_str("failed to remove scratch folder"),
        }
    }
}

impl Error for ExplicitScratchDeleteError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Store(err) => Some(err),
            Self::Io(err) => Some(err),
            Self::VmStillRunning | Self::ProtectedByProject | Self::ForeignFolder => None,
        }
    }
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

    pub fn delete_scratch_dir_explicit(
        &self,
        dir: &Path,
    ) -> Result<Option<ScratchSummary>, ExplicitScratchDeleteError> {
        let removed = self
            .with_current_project_roots(|project_roots| {
                let running_vm_paths = active_vm_paths(project_roots);
                if path_matches_any(dir, &running_vm_paths) {
                    warn!(
                        path = %dir.display(),
                        "kept scratch session folder because a VM is still running in it"
                    );
                    return Err(ExplicitScratchDeleteError::VmStillRunning);
                }
                delete_scratch_dir_confirmed(dir, project_roots)
            })
            .map_err(|err| {
                error!(
                    %err,
                    path = %dir.display(),
                    "kept scratch folder because projects could not be read"
                );
                ExplicitScratchDeleteError::Store(err)
            })??;
        Ok(removed
            .as_ref()
            .and_then(scratch::summarize_scratch_session))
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
) -> Result<Option<ScratchSession>, ExplicitScratchDeleteError> {
    let session = scratch::identify_scratch_dir(dir, project_roots);
    match scratch::remove_scratch_dir(dir, project_roots) {
        Ok(ScratchRemoval::Removed) => Ok(session),
        Ok(ScratchRemoval::Missing) => Ok(None),
        Ok(ScratchRemoval::KeptProjectFolder) => {
            warn!(
                path = %dir.display(),
                "kept scratch session folder that holds a registered project"
            );
            Err(ExplicitScratchDeleteError::ProtectedByProject)
        }
        Ok(ScratchRemoval::KeptForeignFolder | ScratchRemoval::KeptNonEmptyFolder) => {
            warn!(
                path = %dir.display(),
                "kept folder that is no longer a scratch session folder"
            );
            Err(ExplicitScratchDeleteError::ForeignFolder)
        }
        Err(err) => {
            warn!(path = %dir.display(), %err, "failed to remove scratch session folder");
            Err(ExplicitScratchDeleteError::Io(err))
        }
    }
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
mod tests;
