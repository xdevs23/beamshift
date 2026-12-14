// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use beamshift_actor::lock_unpoison;
use beamshift_core::terminal::{ScratchSession, TabId};
use tracing::warn;

#[derive(Default)]
pub struct OpeningTabs {
    state: Mutex<OpeningState>,
}

#[derive(Default)]
struct OpeningState {
    scratch_dir_by_tab: HashMap<TabId, Option<PathBuf>>,
    observers: usize,
    observed_tabs: HashSet<TabId>,
    observed_scratch_dirs: HashSet<PathBuf>,
}

pub struct OpeningTab {
    tabs: Arc<OpeningTabs>,
    tab_id: TabId,
}

pub struct OpeningObservation {
    tabs: Arc<OpeningTabs>,
}

impl OpeningTabs {
    pub fn begin(self: &Arc<Self>, tab_id: TabId) -> OpeningTab {
        let mut state = lock_unpoison(&self.state);
        if state.observers > 0 && !state.observed_tabs.insert(tab_id.clone()) {
            warn!(tab = %tab_id, "opening a terminal tab whose ID was already seen");
        }
        if state
            .scratch_dir_by_tab
            .insert(tab_id.clone(), None)
            .is_some()
        {
            warn!(tab = %tab_id, "opening a terminal tab whose ID is already opening");
        }
        drop(state);
        OpeningTab {
            tabs: Arc::clone(self),
            tab_id,
        }
    }

    pub fn observe(self: &Arc<Self>) -> OpeningObservation {
        let mut state = lock_unpoison(&self.state);
        let OpeningState {
            scratch_dir_by_tab,
            observers,
            observed_tabs,
            observed_scratch_dirs,
        } = &mut *state;
        observed_tabs.extend(scratch_dir_by_tab.keys().cloned());
        observed_scratch_dirs.extend(scratch_dir_by_tab.values().flatten().cloned());
        *observers += 1;
        drop(state);
        OpeningObservation {
            tabs: Arc::clone(self),
        }
    }

    pub fn create_scratch_dir<E>(
        &self,
        tab_id: &TabId,
        create: impl FnOnce() -> Result<ScratchSession, E>,
    ) -> Result<ScratchSession, E> {
        let mut state = lock_unpoison(&self.state);
        let session = create()?;
        if state.observers > 0 && !state.observed_scratch_dirs.insert(session.dir.clone()) {
            warn!(path = %session.dir.display(), "created a scratch folder that was already seen");
        }
        if let Some(scratch_dir) = state.scratch_dir_by_tab.get_mut(tab_id) {
            *scratch_dir = Some(session.dir.clone());
        }
        drop(state);
        Ok(session)
    }
}

impl OpeningTab {
    pub const fn tab_id(&self) -> &TabId {
        &self.tab_id
    }

    pub const fn tabs(&self) -> &Arc<OpeningTabs> {
        &self.tabs
    }
}

impl Drop for OpeningTab {
    fn drop(&mut self) {
        if lock_unpoison(&self.tabs.state)
            .scratch_dir_by_tab
            .remove(&self.tab_id)
            .is_none()
        {
            warn!(tab = %self.tab_id, "finished opening a terminal tab that was not registered");
        }
    }
}

impl OpeningObservation {
    pub fn covers_tab(&self, tab_id: &TabId) -> bool {
        lock_unpoison(&self.tabs.state)
            .observed_tabs
            .contains(tab_id)
    }

    pub fn snapshot_tabs(&self) -> HashSet<TabId> {
        lock_unpoison(&self.tabs.state).observed_tabs.clone()
    }

    pub fn covers_scratch_dir(&self, dir: &Path) -> bool {
        lock_unpoison(&self.tabs.state)
            .observed_scratch_dirs
            .contains(dir)
    }
}

impl Drop for OpeningObservation {
    fn drop(&mut self) {
        let mut state = lock_unpoison(&self.tabs.state);
        state.observers = state.observers.saturating_sub(1);
        if state.observers == 0 {
            state.observed_tabs.clear();
            state.observed_scratch_dirs.clear();
        }
    }
}
