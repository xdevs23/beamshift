// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::sync::Mutex as StdMutex;

use beamshift_actor::lock_unpoison;
use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_session::VmId;

#[derive(Debug, Clone, Copy)]
struct RetiringVmEntry {
    conv_id: Option<ConversationId>,
    active_stops: usize,
    lingering: bool,
}

#[derive(Default)]
pub(super) struct RetiringVmRegistry {
    entries: StdMutex<HashMap<String, RetiringVmEntry>>,
}

impl RetiringVmRegistry {
    pub(super) fn begin(
        &self,
        conv_id: Option<ConversationId>,
        vm_ids: &[VmId],
    ) -> RetiringVmsGuard<'_> {
        let mut guard = RetiringVmsGuard {
            registry: self,
            conv_id,
            tracked_vm_ids: Vec::new(),
            finished: false,
        };
        guard.track(vm_ids);
        guard
    }

    pub(super) fn snapshot_ids(&self) -> (HashSet<String>, Vec<String>) {
        let entries = lock_unpoison(&self.entries);
        let all_ids = entries.keys().cloned().collect();
        let lingering = entries
            .iter()
            .filter(|(_, entry)| entry.active_stops == 0 && entry.lingering)
            .map(|(vm_id, _)| vm_id.clone())
            .collect();
        (all_ids, lingering)
    }

    pub(super) fn conversation_for_vm(&self, vm_id: &str) -> Option<ConversationId> {
        lock_unpoison(&self.entries)
            .get(vm_id)
            .and_then(|entry| entry.conv_id)
    }

    pub(super) fn conversation_mappings(&self) -> Vec<(String, ConversationId)> {
        lock_unpoison(&self.entries)
            .iter()
            .filter_map(|(vm_id, entry)| entry.conv_id.map(|conv_id| (vm_id.clone(), conv_id)))
            .collect()
    }

    pub(super) fn prune_gone(&self, gone_vm_ids: &[String]) {
        if gone_vm_ids.is_empty() {
            return;
        }
        let gone_set: HashSet<&str> = gone_vm_ids.iter().map(String::as_str).collect();
        let mut entries = lock_unpoison(&self.entries);
        entries.retain(|vm_id, entry| {
            !(entry.active_stops == 0 && entry.lingering && gone_set.contains(vm_id.as_str()))
        });
    }
}

pub(super) struct RetiringVmsGuard<'a> {
    registry: &'a RetiringVmRegistry,
    conv_id: Option<ConversationId>,
    tracked_vm_ids: Vec<String>,
    finished: bool,
}

impl RetiringVmsGuard<'_> {
    pub(super) fn track(&mut self, vm_ids: &[VmId]) {
        let mut entries = lock_unpoison(&self.registry.entries);
        for vm_id in vm_ids {
            let key = vm_id.as_str().to_owned();
            if self.tracked_vm_ids.contains(&key) {
                continue;
            }
            let entry = entries.entry(key.clone()).or_insert(RetiringVmEntry {
                conv_id: self.conv_id,
                active_stops: 0,
                lingering: false,
            });
            if entry.conv_id.is_none() {
                entry.conv_id = self.conv_id;
            }
            entry.active_stops = entry.active_stops.saturating_add(1);
            self.tracked_vm_ids.push(key);
        }
    }

    pub(super) fn finish(mut self, still_running: &HashSet<String>) {
        self.finished = true;
        let mut entries = lock_unpoison(&self.registry.entries);
        for vm_id in &self.tracked_vm_ids {
            if let Some(entry) = entries.get_mut(vm_id) {
                entry.active_stops = entry.active_stops.saturating_sub(1);
                if still_running.contains(vm_id) {
                    entry.lingering = true;
                } else if entry.active_stops == 0 {
                    entry.lingering = false;
                }
            }
        }
        entries.retain(|_, entry| entry.active_stops > 0 || entry.lingering);
    }
}

impl Drop for RetiringVmsGuard<'_> {
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        let mut entries = lock_unpoison(&self.registry.entries);
        for vm_id in &self.tracked_vm_ids {
            if let Some(entry) = entries.get_mut(vm_id) {
                entry.active_stops = entry.active_stops.saturating_sub(1);
                entry.lingering = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use beamshift_core::ledger::ConversationId;
    use beamshift_core::manager_session::{VmId, VmIdError};

    use super::RetiringVmRegistry;

    #[test]
    fn retiring_registry_retains_active_lingering_and_cancelled_stops_until_pruned()
    -> Result<(), VmIdError> {
        let registry = RetiringVmRegistry::default();
        let conv_id = ConversationId::new(14);
        let vm_clean = VmId::parse("vm-retire-clean")?;
        let vm_linger = VmId::parse("vm-retire-linger")?;
        let vm_drop = VmId::parse("vm-retire-drop")?;

        let mut guard = registry.begin(Some(conv_id), std::slice::from_ref(&vm_clean));
        guard.track(std::slice::from_ref(&vm_linger));

        let (all, lingering) = registry.snapshot_ids();
        assert!(all.contains(vm_clean.as_str()));
        assert!(all.contains(vm_linger.as_str()));
        assert!(lingering.is_empty());
        assert_eq!(
            registry.conversation_for_vm(vm_clean.as_str()),
            Some(conv_id)
        );
        assert_eq!(
            registry.conversation_for_vm(vm_linger.as_str()),
            Some(conv_id)
        );

        let still_running = HashSet::from([vm_linger.as_str().to_owned()]);
        guard.finish(&still_running);

        let (all_after, lingering_after) = registry.snapshot_ids();
        assert!(!all_after.contains(vm_clean.as_str()));
        assert!(all_after.contains(vm_linger.as_str()));
        assert_eq!(lingering_after, vec![vm_linger.as_str().to_owned()]);
        assert_eq!(
            registry.conversation_for_vm(vm_linger.as_str()),
            Some(conv_id)
        );

        {
            let _cancelled = registry.begin(Some(conv_id), std::slice::from_ref(&vm_drop));
        }
        let (all_dropped, lingering_dropped) = registry.snapshot_ids();
        assert!(all_dropped.contains(vm_drop.as_str()));
        assert!(lingering_dropped.contains(&vm_drop.as_str().to_owned()));

        registry.prune_gone(&[vm_linger.as_str().to_owned(), vm_drop.as_str().to_owned()]);
        let (all_pruned, lingering_pruned) = registry.snapshot_ids();
        assert!(all_pruned.is_empty());
        assert!(lingering_pruned.is_empty());
        Ok(())
    }
}
