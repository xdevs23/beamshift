// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{BTreeSet, HashMap, HashSet};
use std::error::Error;
use std::path::PathBuf;
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Instant;

use beamshift_agent_protocol::SessionKey;
use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_session::{ManagerSessionStore, VmId};
use beamshift_isolated_vm::{VmToolchain, find_running_vms_for_workdir};
use beamshift_store::SqliteStore;
use tokio::process::Child;
use tokio::sync::{Mutex as AsyncMutex, OwnedMutexGuard, oneshot};
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, error, warn};

use crate::agentd_bridge::AgentdBroker;
use crate::bus::ChangeHub;
use crate::mcp_auth::McpTokenBroker;

use super::booting_adoption::remove_detached_booting_record;
use super::retiring::RetiringVmRegistry;
use super::vm_id_file::{remove_vm_id_file, vm_id_file_for};
use super::vm_ops::{
    collect_still_running_vm_ids, persisted_vm_id, prune_conversation_lock,
    push_conversation_ledger_change, read_conversation_vm_id_file, stop_running_vm,
};
use super::{
    ManagedVmEntry, ManagedVmPhase, StderrDrainHandle, abort_stderr_drain,
    terminate_launcher_child, workspace_dir_for,
};

pub(super) struct EvictionContext {
    pub(super) data_dir: PathBuf,
    pub(super) toolchain: VmToolchain,
    pub(super) store: Arc<SqliteStore>,
    pub(super) bus: Arc<ChangeHub>,
    pub(super) agentd: Arc<AgentdBroker>,
    pub(super) mcp_auth: Arc<McpTokenBroker>,
    pub(super) vms: Arc<AsyncMutex<HashMap<ConversationId, ManagedVmEntry>>>,
    pub(super) retiring_vms: Arc<RetiringVmRegistry>,
    pub(super) conv_locks: Arc<StdMutex<HashMap<ConversationId, Arc<AsyncMutex<()>>>>>,
    pub(super) shutdown: CancellationToken,
}

impl EvictionContext {
    pub(super) async fn run_detached(
        self,
        conv_id: ConversationId,
        conv_guard: OwnedMutexGuard<()>,
    ) -> (bool, Option<OwnedMutexGuard<()>>) {
        let (tx, rx) = oneshot::channel();
        drop(tokio::spawn(async move {
            let stopped = self.evict_conversation_locked(conv_id).await;
            if let Err((_, guard)) = tx.send((stopped, conv_guard)) {
                drop(guard);
                prune_conversation_lock(&self.conv_locks, conv_id);
            }
        }));
        if let Ok((stopped, guard)) = rx.await {
            (stopped, Some(guard))
        } else {
            error!(
                conversation_id = conv_id.as_i64(),
                "manager VM eviction task terminated abnormally"
            );
            (false, None)
        }
    }

    async fn evict_conversation_locked(&self, conv_id: ConversationId) -> bool {
        let (tracked_vm_id, child, stderr_drain) = self.mark_entry_evicting(conv_id).await;
        let evicting_guard = EvictingEntryGuard::new(Arc::clone(&self.vms), conv_id);
        let initial_vm_ids: Vec<VmId> = tracked_vm_id.iter().cloned().collect();
        let mut retiring = self.retiring_vms.begin(Some(conv_id), &initial_vm_ids);

        if !self.shutdown.is_cancelled()
            && let Some(peer_id) = self.agentd.connected_peer_for_conversation(conv_id)
            && let Err(err) = self
                .agentd
                .send_close_session_nowait(peer_id, &SessionKey::primary())
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                %peer_id,
                error = &err as &dyn Error,
                "queuing close session for manager agentd before eviction returned an error"
            );
        }

        self.agentd.revoke_conversation(conv_id).await;
        self.mcp_auth.revoke_conversation(conv_id).await;

        let (registry_verified, vm_ids) = self
            .lookup_eviction_vm_ids(conv_id, tracked_vm_id.as_ref())
            .await;
        let vm_ids_vec: Vec<VmId> = vm_ids.into_iter().collect();
        retiring.track(&vm_ids_vec);
        if let Some(primary_vm_id) = vm_ids_vec.first() {
            self.record_evicting_vm_id(conv_id, primary_vm_id).await;
        }
        let had_vm = !vm_ids_vec.is_empty();

        let mut remaining_vm_ids = Vec::new();
        for vm_id in &vm_ids_vec {
            if !stop_running_vm(&self.toolchain, Some(conv_id), vm_id).await {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %vm_id,
                    "evicted manager VM did not confirm stop"
                );
                remaining_vm_ids.push(vm_id.clone());
            }
        }
        if let Some(child) = child {
            terminate_launcher_child(Some(conv_id), child).await;
        }
        abort_stderr_drain(Some(conv_id), stderr_drain).await;

        let stopped = registry_verified && remaining_vm_ids.is_empty();
        if !stopped {
            let still_running: HashSet<String> = remaining_vm_ids
                .iter()
                .map(|vm_id| vm_id.as_str().to_owned())
                .collect();
            if let Some(surviving_vm_id) = remaining_vm_ids.into_iter().next().or(tracked_vm_id) {
                self.retain_unstopped_vm_entry(conv_id, surviving_vm_id)
                    .await;
            } else {
                self.clear_evicting_vm_entry(conv_id).await;
            }
            evicting_guard.complete();
            retiring.finish(&still_running);
            return false;
        }

        self.clear_evicted_conversation_state(conv_id).await;
        let still_running = collect_still_running_vm_ids(&vm_ids_vec).await;
        self.clear_evicting_vm_entry(conv_id).await;
        evicting_guard.complete();
        retiring.finish(&still_running);
        if had_vm {
            push_conversation_ledger_change(&self.store, &self.bus, conv_id).await;
        }
        true
    }

    async fn mark_entry_evicting(
        &self,
        conv_id: ConversationId,
    ) -> (Option<VmId>, Option<Child>, Option<StderrDrainHandle>) {
        let mut guard = self.vms.lock().await;
        if let Some(entry) = guard.get_mut(&conv_id) {
            entry.phase = ManagedVmPhase::Evicting;
            entry.busy = false;
            entry.adopted = false;
            entry.startup_adopted = false;
            entry.adopted_at = None;
            (
                entry.vm_id.clone(),
                entry.child.take(),
                entry.stderr_drain.take(),
            )
        } else {
            (None, None, None)
        }
    }

    async fn record_evicting_vm_id(&self, conv_id: ConversationId, primary_vm_id: &VmId) {
        let mut guard = self.vms.lock().await;
        let now = Instant::now();
        match guard.get_mut(&conv_id) {
            Some(entry) => {
                if entry.vm_id.is_none() {
                    entry.vm_id = Some(primary_vm_id.clone());
                }
            }
            None => {
                if guard
                    .insert(
                        conv_id,
                        ManagedVmEntry {
                            vm_id: Some(primary_vm_id.clone()),
                            child: None,
                            stderr_drain: None,
                            launch_mode: None,
                            phase: ManagedVmPhase::Evicting,
                            busy: false,
                            adopted: false,
                            startup_adopted: false,
                            adopted_at: None,
                            started_at: now,
                            last_active_at: now,
                        },
                    )
                    .is_some()
                {
                    debug!(
                        conversation_id = conv_id.as_i64(),
                        "replaced manager VM entry while entering eviction"
                    );
                }
            }
        }
    }

    async fn clear_evicted_conversation_state(&self, conv_id: ConversationId) {
        let store = Arc::clone(&self.store);
        let vm_id_file = vm_id_file_for(&self.data_dir, conv_id);
        let data_dir = self.data_dir.clone();
        match task::spawn_blocking(move || {
            let db_result = store.clear_manager_session_vm(conv_id);
            let file_result = remove_vm_id_file(&vm_id_file);
            let booting_record_result = remove_detached_booting_record(&data_dir, conv_id);
            (db_result, file_result, booting_record_result)
        })
        .await
        {
            Ok((db_result, file_result, booting_record_result)) => {
                if let Err(err) = db_result {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        error = &err as &dyn Error,
                        "failed to clear manager session VM binding in SQLite"
                    );
                }
                if let Err(err) = file_result {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "failed to remove host VM id file after eviction"
                    );
                }
                if let Err(err) = booting_record_result {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        %err,
                        "failed to remove detached booting VM adoption record after eviction"
                    );
                }
            }
            Err(err) => {
                error!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "clearing manager session VM binding task ended abnormally"
                );
            }
        }
    }

    async fn clear_evicting_vm_entry(&self, conv_id: ConversationId) {
        let mut guard = self.vms.lock().await;
        if guard
            .get(&conv_id)
            .is_some_and(|entry| entry.phase == ManagedVmPhase::Evicting)
            && guard.remove(&conv_id).is_none()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "evicting manager VM entry already removed"
            );
        }
    }

    async fn retain_unstopped_vm_entry(&self, conv_id: ConversationId, vm_id: VmId) {
        let mut guard = self.vms.lock().await;
        let now = Instant::now();
        if guard
            .insert(
                conv_id,
                ManagedVmEntry {
                    vm_id: Some(vm_id),
                    child: None,
                    stderr_drain: None,
                    launch_mode: None,
                    phase: ManagedVmPhase::Active,
                    busy: false,
                    adopted: false,
                    startup_adopted: false,
                    adopted_at: None,
                    started_at: now,
                    last_active_at: now,
                },
            )
            .is_some()
        {
            debug!(
                conversation_id = conv_id.as_i64(),
                "replaced tracked manager VM entry after incomplete eviction"
            );
        }
    }

    async fn lookup_eviction_vm_ids(
        &self,
        conv_id: ConversationId,
        tracked_vm_id: Option<&VmId>,
    ) -> (bool, BTreeSet<VmId>) {
        let persisted_vm_id = persisted_vm_id(&self.store, conv_id).await;
        let host_file_vm_id = read_conversation_vm_id_file(&self.data_dir, conv_id).await;

        let workspace_dir = workspace_dir_for(&self.data_dir, conv_id);
        let discovered_vm_ids = match task::spawn_blocking(move || {
            find_running_vms_for_workdir(&workspace_dir)
        })
        .await
        {
            Ok(Ok(ids)) => Some(ids),
            Ok(Err(err)) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "failed to read VM registry during manager VM eviction lookup"
                );
                None
            }
            Err(err) => {
                warn!(
                    conversation_id = conv_id.as_i64(),
                    %err,
                    "manager VM lookup task ended abnormally"
                );
                None
            }
        };
        let mut registry_verified = discovered_vm_ids.is_some();

        let mut vm_ids: BTreeSet<VmId> = tracked_vm_id
            .cloned()
            .into_iter()
            .chain(persisted_vm_id)
            .chain(host_file_vm_id)
            .collect();
        for raw_id in discovered_vm_ids.unwrap_or_default() {
            match VmId::parse(&raw_id) {
                Ok(vm_id) => {
                    vm_ids.extend([vm_id]);
                }
                Err(err) => {
                    warn!(
                        conversation_id = conv_id.as_i64(),
                        vm_id = %raw_id,
                        %err,
                        "ignoring invalid VM id from registry during manager VM eviction lookup"
                    );
                    registry_verified = false;
                }
            }
        }
        (registry_verified, vm_ids)
    }
}

struct EvictingEntryGuard {
    vms: Arc<AsyncMutex<HashMap<ConversationId, ManagedVmEntry>>>,
    conv_id: ConversationId,
    completed: bool,
}

impl EvictingEntryGuard {
    fn new(
        vms: Arc<AsyncMutex<HashMap<ConversationId, ManagedVmEntry>>>,
        conv_id: ConversationId,
    ) -> Self {
        Self {
            vms,
            conv_id,
            completed: false,
        }
    }

    fn complete(mut self) {
        self.completed = true;
    }
}

impl Drop for EvictingEntryGuard {
    fn drop(&mut self) {
        if self.completed {
            return;
        }
        let vms = Arc::clone(&self.vms);
        let conv_id = self.conv_id;
        if let Ok(mut guard) = vms.try_lock() {
            restore_interrupted_evicting_entry(&mut guard, conv_id);
        } else if let Ok(handle) = tokio::runtime::Handle::try_current() {
            drop(handle.spawn(async move {
                let mut guard = vms.lock().await;
                restore_interrupted_evicting_entry(&mut guard, conv_id);
            }));
        }
    }
}

fn restore_interrupted_evicting_entry(
    guard: &mut HashMap<ConversationId, ManagedVmEntry>,
    conv_id: ConversationId,
) {
    let should_remove = match guard.get_mut(&conv_id) {
        Some(entry) if entry.phase == ManagedVmPhase::Evicting => {
            if entry.vm_id.is_some() {
                entry.phase = ManagedVmPhase::Active;
                entry.busy = false;
                false
            } else {
                true
            }
        }
        _ => false,
    };
    if should_remove {
        drop(guard.remove(&conv_id));
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::sync::Arc;
    use std::time::Instant;

    use beamshift_core::ledger::ConversationId;
    use beamshift_core::manager_session::{VmId, VmIdError};
    use tokio::sync::Mutex as AsyncMutex;

    use super::{EvictingEntryGuard, ManagedVmEntry, ManagedVmPhase};

    fn evicting_entry(vm_id: Option<VmId>) -> ManagedVmEntry {
        let now = Instant::now();
        ManagedVmEntry {
            vm_id,
            child: None,
            stderr_drain: None,
            launch_mode: None,
            phase: ManagedVmPhase::Evicting,
            busy: false,
            adopted: false,
            startup_adopted: false,
            adopted_at: None,
            started_at: now,
            last_active_at: now,
        }
    }

    #[tokio::test]
    async fn evicting_entry_guard_drop_restores_vm_id_entry_and_removes_empty_entry()
    -> Result<(), VmIdError> {
        let vms = Arc::new(AsyncMutex::new(HashMap::new()));
        let with_vm = ConversationId::new(11);
        let without_vm = ConversationId::new(12);
        let vm_id = VmId::parse("vm-guard-restore")?;

        {
            let mut guard = vms.lock().await;
            drop(guard.insert(with_vm, evicting_entry(Some(vm_id.clone()))));
            drop(guard.insert(without_vm, evicting_entry(None)));
        }

        {
            let _g1 = EvictingEntryGuard::new(Arc::clone(&vms), with_vm);
            let _g2 = EvictingEntryGuard::new(Arc::clone(&vms), without_vm);
        }

        let guard = vms.lock().await;
        let restored = guard.get(&with_vm);
        assert!(restored.is_some());
        if let Some(entry) = restored {
            assert_eq!(entry.phase, ManagedVmPhase::Active);
            assert!(!entry.busy);
            assert_eq!(entry.vm_id.as_ref(), Some(&vm_id));
        }
        assert!(!guard.contains_key(&without_vm));
        Ok(())
    }
}
