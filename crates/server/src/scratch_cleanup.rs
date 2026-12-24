// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use beamshift_actor::lock_unpoison;
use beamshift_contracts::ScratchSummary;
use beamshift_core::ledger::LedgerStore;
use beamshift_core::manager_session::ManagerSessionStore;
use beamshift_core::project::ProjectStore;
use beamshift_core::terminal::{ScratchSession, TabExitHook, TabMeta, TabOwner};
use beamshift_core::worktree::WorktreeStore;
use beamshift_store::{SqliteStore, StoreError};
use tracing::{debug, error, warn};

use crate::scratch::{self, ProjectRoots, ScratchRemoval};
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
        match self
            .with_current_project_roots(|project_roots| discard_scratch_dir(dir, project_roots))
        {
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
            if active_vm_paths(project_roots).contains(&session.dir) {
                None
            } else {
                discard_scratch_dir(&session.dir, project_roots)
            }
        });
        match removed {
            Ok(Some(removed)) => debug!(
                path = %removed.dir.display(),
                "removed scratch session folder after its tab exited"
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

pub fn sweep_inactive_scratch_dirs(store: &SqliteStore, is_kept: impl Fn(&Path) -> bool) {
    let project_roots = match load_project_roots(store) {
        Ok(project_roots) => project_roots,
        Err(err) => {
            error!(%err, "skipped scratch folder cleanup because projects could not be read");
            return;
        }
    };
    let mut vm_paths = active_vm_paths(&project_roots);
    vm_paths.extend(active_scratch_session_dirs(store));
    let is_active = |dir: &Path| vm_paths.contains(dir) || is_kept(dir);
    if let Err(err) = scratch::sweep_inactive_scratch_dirs(is_active, &project_roots) {
        error!(%err, "failed to clean up inactive scratch session folders");
    }
}

fn discard_scratch_dir(dir: &Path, project_roots: &ProjectRoots) -> Option<ScratchSession> {
    let session = scratch::identify_scratch_dir(dir, project_roots);
    match scratch::remove_scratch_dir(dir, project_roots) {
        Ok(ScratchRemoval::Removed) => return session,
        Ok(ScratchRemoval::Missing) => {}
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
    vms::discover_running_vms(None, project_roots)
        .into_iter()
        .filter_map(|vm| vm.project_path.map(PathBuf::from))
        .collect()
}

fn active_scratch_session_dirs(store: &SqliteStore) -> HashSet<PathBuf> {
    let sessions = match store.list_active_manager_sessions() {
        Ok(sessions) => sessions,
        Err(err) => {
            warn!(
                %err,
                "failed to query active manager sessions while collecting active scratch folders"
            );
            return HashSet::new();
        }
    };
    let mut dirs = HashSet::new();
    for session in sessions {
        match store.get_scratch_session(session.conversation_id) {
            Ok(Some(scratch)) => {
                dirs.extend([scratch.dir]);
            }
            Ok(None) => {}
            Err(err) => {
                warn!(
                    conversation_id = session.conversation_id.as_i64(),
                    %err,
                    "failed to look up scratch folder for active manager session"
                );
            }
        }
    }
    dirs
}
