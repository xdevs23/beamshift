// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::{Arc, Mutex, MutexGuard};

use beamshift_actor::lock_unpoison;
use beamshift_core::terminal::TabId;
use tracing::{debug, warn};

use crate::{PtyError, SessionHandle};

const CANCELLED_UNOPENED_IDS_KEPT: usize = 256;

#[derive(Default)]
pub(crate) struct RuntimeTabs {
    pub(crate) sessions: HashMap<TabId, Arc<SessionHandle>>,
    pub(crate) background_boots: HashMap<TabId, Arc<SessionHandle>>,
    opening_ids: HashSet<TabId>,
    cancelled_opening_ids: HashSet<TabId>,
    cancelled_unopened_ids: VecDeque<TabId>,
    shutting_down: bool,
}

impl RuntimeTabs {
    pub(crate) fn opening_count(&self) -> usize {
        self.opening_ids.len()
    }

    pub(crate) fn mark_shutting_down(&mut self) {
        self.shutting_down = true;
    }

    pub(crate) fn begin_shutdown(&mut self) -> Vec<(TabId, Arc<SessionHandle>)> {
        self.shutting_down = true;
        self.sessions
            .drain()
            .chain(self.background_boots.drain())
            .collect()
    }

    pub(crate) fn remove_background_boot(
        &mut self,
        tab_id: &TabId,
        session: &Arc<SessionHandle>,
    ) -> bool {
        let parked_here = self
            .background_boots
            .get(tab_id)
            .is_some_and(|parked| Arc::ptr_eq(parked, session));
        if parked_here {
            drop(self.background_boots.remove(tab_id));
        }
        parked_here
    }

    pub(crate) fn cancel_opening(&mut self, tab_id: &TabId) -> bool {
        if self.opening_ids.contains(tab_id) {
            return self.cancelled_opening_ids.insert(tab_id.clone());
        }
        if !self.cancelled_unopened_ids.contains(tab_id) {
            if self.cancelled_unopened_ids.len() == CANCELLED_UNOPENED_IDS_KEPT {
                drop(self.cancelled_unopened_ids.pop_front());
            }
            self.cancelled_unopened_ids.push_back(tab_id.clone());
        }
        false
    }

    fn take_cancellation(&mut self, tab_id: &TabId) -> bool {
        if self.cancelled_opening_ids.remove(tab_id) {
            return true;
        }
        self.cancelled_unopened_ids
            .iter()
            .position(|cancelled| cancelled == tab_id)
            .and_then(|index| self.cancelled_unopened_ids.remove(index))
            .is_some()
    }

    fn release_opening_id(&mut self, tab_id: &TabId) {
        if !self.opening_ids.remove(tab_id) {
            warn!(tab = %tab_id, "terminal tab reservation was already released");
        }
        if self.cancelled_opening_ids.remove(tab_id) {
            debug!(tab = %tab_id, "cancelled terminal tab opening ended before it committed");
        }
    }
}

pub(crate) struct OpeningReservation<'tabs> {
    tabs: &'tabs Mutex<RuntimeTabs>,
    tab_id: TabId,
    committed: bool,
}

impl<'tabs> OpeningReservation<'tabs> {
    pub(crate) fn reserve(
        tabs: &'tabs Mutex<RuntimeTabs>,
        tab_id: TabId,
    ) -> Result<Self, PtyError> {
        let mut held = lock_unpoison(tabs);
        if held.shutting_down {
            return Err(PtyError::ShuttingDown);
        }
        if held.sessions.contains_key(&tab_id)
            || held.background_boots.contains_key(&tab_id)
            || !held.opening_ids.insert(tab_id.clone())
        {
            return Err(PtyError::DuplicateTabId {
                id: tab_id.into_inner(),
            });
        }
        if held.take_cancellation(&tab_id) {
            held.release_opening_id(&tab_id);
            return Err(PtyError::OpenCancelled {
                id: tab_id.into_inner(),
            });
        }
        drop(held);
        Ok(Self {
            tabs,
            tab_id,
            committed: false,
        })
    }

    pub(crate) fn commit(mut self, session: &Arc<SessionHandle>) -> Result<(), PtyError> {
        let mut held = self.lock_tabs();
        if held.shutting_down {
            return Err(PtyError::ShuttingDown);
        }
        if held.take_cancellation(&self.tab_id) {
            return Err(PtyError::OpenCancelled {
                id: self.tab_id.as_str().to_owned(),
            });
        }
        held.release_opening_id(&self.tab_id);
        drop(
            held.sessions
                .insert(self.tab_id.clone(), Arc::clone(session)),
        );
        drop(held);
        self.committed = true;
        Ok(())
    }

    pub(crate) const fn tab_id(&self) -> &TabId {
        &self.tab_id
    }

    fn lock_tabs(&self) -> MutexGuard<'tabs, RuntimeTabs> {
        lock_unpoison(self.tabs)
    }
}

impl Drop for OpeningReservation<'_> {
    fn drop(&mut self) {
        if !self.committed {
            self.lock_tabs().release_opening_id(&self.tab_id);
        }
    }
}
