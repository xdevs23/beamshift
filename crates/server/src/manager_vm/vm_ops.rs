// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, HashSet};
use std::error::Error;
use std::path::Path;
use std::sync::{Arc, Mutex as StdMutex};

use beamshift_actor::lock_unpoison;
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_session::{ManagerSessionStore, VmId};
use beamshift_isolated_vm::{
    VmStopOutcome, VmToolchain, scan_live_vm_entries, stop_vm_async, try_is_vm_running,
};
use beamshift_store::SqliteStore;
use tokio::sync::Mutex as AsyncMutex;
use tokio::task;
use tracing::{debug, info, warn};

use crate::bus::ChangeHub;

use super::vm_id_file::{read_host_vm_id_file, vm_id_file_for};

pub(super) async fn collect_still_running_vm_ids(vm_ids: &[VmId]) -> HashSet<String> {
    if vm_ids.is_empty() {
        return HashSet::new();
    }
    let targets: HashSet<String> = vm_ids.iter().map(|id| id.as_str().to_owned()).collect();
    match task::spawn_blocking(scan_live_vm_entries).await {
        Ok(Ok(scan)) => {
            if scan.had_unreadable_entries {
                warn!(
                    target_count = targets.len(),
                    "VM registry had unreadable entries while verifying VM disappearance; keeping VM ids retiring"
                );
                return targets;
            }
            scan.entries
                .into_iter()
                .filter_map(|entry| targets.contains(&entry.id).then_some(entry.id))
                .collect()
        }
        Ok(Err(err)) if err.kind() == std::io::ErrorKind::NotFound => HashSet::new(),
        Ok(Err(err)) => {
            warn!(
                %err,
                "failed to verify VM disappearance from registry after stop; keeping VM ids retiring"
            );
            targets
        }
        Err(err) => {
            warn!(
                %err,
                "VM disappearance verification task ended abnormally; keeping VM ids retiring"
            );
            targets
        }
    }
}

pub(super) async fn persisted_vm_id(
    store: &Arc<SqliteStore>,
    conv_id: ConversationId,
) -> Option<VmId> {
    let store = Arc::clone(store);
    match task::spawn_blocking(move || store.get_manager_session(conv_id)).await {
        Ok(Ok(session)) => session.and_then(|record| record.vm_id),
        Ok(Err(err)) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                error = &err as &dyn Error,
                "failed to read persisted manager session VM id"
            );
            None
        }
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "persisted manager session VM lookup task ended abnormally"
            );
            None
        }
    }
}

pub(super) async fn read_conversation_vm_id_file(
    data_dir: &Path,
    conv_id: ConversationId,
) -> Option<VmId> {
    let path = vm_id_file_for(data_dir, conv_id);
    match task::spawn_blocking(move || read_host_vm_id_file(&path)).await {
        Ok(Ok(vm_id)) => vm_id,
        Ok(Err(err)) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                error = &err as &dyn Error,
                "ignoring unreadable or invalid host VM id file"
            );
            None
        }
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "reading host VM id file task ended abnormally"
            );
            None
        }
    }
}

pub(super) async fn stop_running_vm(
    toolchain: &VmToolchain,
    conv_id: Option<ConversationId>,
    vm_id: &VmId,
) -> bool {
    let vm_id_check = vm_id.as_str().to_owned();
    let is_running = match task::spawn_blocking(move || try_is_vm_running(&vm_id_check)).await {
        Ok(Ok(running)) => running,
        Ok(Err(err)) => {
            warn!(
                conversation_id = conv_id.map(ConversationId::as_i64),
                %vm_id,
                %err,
                "failed to read VM registry while checking manager VM status; attempting stop anyway"
            );
            true
        }
        Err(err) => {
            warn!(
                conversation_id = conv_id.map(ConversationId::as_i64),
                %vm_id,
                %err,
                "checking manager VM status task ended abnormally; attempting stop anyway"
            );
            true
        }
    };
    if !is_running {
        return true;
    }
    stop_known_live_vm(toolchain, conv_id, vm_id).await
}

pub(super) async fn stop_known_live_vm(
    toolchain: &VmToolchain,
    conv_id: Option<ConversationId>,
    vm_id: &VmId,
) -> bool {
    let Some(manager_bin) = toolchain.manager_bin.as_ref() else {
        warn!(
            conversation_id = conv_id.map(ConversationId::as_i64),
            %vm_id,
            "cannot stop manager VM because isolated-vm-manager is not configured"
        );
        return false;
    };
    match stop_vm_async(manager_bin, vm_id.as_str()).await {
        Ok(VmStopOutcome::Stopped) => {
            info!(
                conversation_id = conv_id.map(ConversationId::as_i64),
                %vm_id,
                "stopped manager VM"
            );
            true
        }
        Ok(VmStopOutcome::Failed { status, stderr }) => {
            warn!(
                conversation_id = conv_id.map(ConversationId::as_i64),
                %vm_id,
                %status,
                stderr,
                "isolated-vm-manager stop failed for manager VM"
            );
            false
        }
        Err(err) => {
            warn!(
                conversation_id = conv_id.map(ConversationId::as_i64),
                %vm_id,
                error = &err as &dyn Error,
                "failed to invoke isolated-vm-manager stop for manager VM"
            );
            false
        }
    }
}

pub(super) async fn conversation_change_scope(
    store: &Arc<SqliteStore>,
    conv_id: ConversationId,
) -> Option<ChangeScope> {
    let store = Arc::clone(store);
    match task::spawn_blocking(move || store.conversation_change_scope(conv_id)).await {
        Ok(Ok(scope)) => scope,
        Ok(Err(err)) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "failed to look up conversation change scope"
            );
            None
        }
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "conversation change scope lookup task failed"
            );
            None
        }
    }
}

pub(super) async fn push_conversation_ledger_change(
    store: &Arc<SqliteStore>,
    bus: &ChangeHub,
    conv_id: ConversationId,
) {
    if let Some(scope) = conversation_change_scope(store, conv_id).await {
        if let ChangeScope::Project(project_id) = &scope {
            bus.push(ChangeSignal::for_project(
                ChangeTopic::Board,
                project_id.clone(),
            ));
        }
        bus.push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
    }
}

pub(super) fn prune_conversation_lock(
    conv_locks: &StdMutex<HashMap<ConversationId, Arc<AsyncMutex<()>>>>,
    conv_id: ConversationId,
) {
    let mut locks = lock_unpoison(conv_locks);
    if locks
        .get(&conv_id)
        .is_some_and(|lock| Arc::strong_count(lock) == 1)
        && locks.remove(&conv_id).is_none()
    {
        debug!(
            conversation_id = conv_id.as_i64(),
            "manager conversation lock already pruned"
        );
    }
}
