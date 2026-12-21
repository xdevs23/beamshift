// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_core::access::{
    AccessLinkId, AccessLinkStatus, AccessStore, EffectiveRolePermissions, RoleId,
};
use beamshift_core::change::{ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_ledger::reactive;
use beamshift_ledger::reactivity::{Consumer, DeferSignal};
use beamshift_store::{SqliteStore, TableChange};
use tokio::sync::watch;
use tokio::task;
use tokio_util::sync::CancellationToken;
use tracing::{debug, warn};

use crate::bus::ChangeHub;
use crate::session_sockets::ActiveSessionSockets;

pub async fn run(
    store: Arc<SqliteStore>,
    committed: Consumer<TableChange>,
    tabs_changed: DeferSignal,
    voice_model_changes: watch::Receiver<()>,
    session_sockets: Arc<ActiveSessionSockets>,
    hub: &ChangeHub,
    shutdown: CancellationToken,
) {
    tokio::select! {
        () = shutdown.cancelled() => {}
        () = push_committed_changes(&store, &committed, &session_sockets, hub) => {}
        () = push_tab_changes(&tabs_changed, hub) => {}
        () = push_voice_model_changes(voice_model_changes, hub) => {}
    }
}

type RoleRecheckEntry = (RoleId, Option<Arc<EffectiveRolePermissions>>);

async fn push_committed_changes(
    store: &Arc<SqliteStore>,
    committed: &Consumer<TableChange>,
    session_sockets: &ActiveSessionSockets,
    hub: &ChangeHub,
) {
    reactive! {
        let changes: Vec<TableChange> = committed.drain().clone();
        if !changes.is_empty() {
            let store_for_resolve = Arc::clone(store);
            let resolved = task::spawn_blocking(move || {
                let revoked_links = collect_revoked_access_links(&store_for_resolve, &changes);
                let role_updates = collect_changed_role_permissions(&store_for_resolve, &changes)?;
                let signals = store_for_resolve.resolve_table_change_signals(changes)?;
                Ok::<_, beamshift_store::StoreError>((signals, revoked_links, role_updates))
            })
            .await;
            match resolved {
                Ok(Ok((signals, revoked_links, role_updates))) => {
                    for link_id in revoked_links {
                        let cancelled = session_sockets.cancel_link(link_id);
                        if cancelled > 0 {
                            debug!(
                                link_id = link_id.as_i64(),
                                cancelled_sockets = cancelled,
                                "disconnected active sockets for revoked access link"
                            );
                        }
                    }
                    for (role_id, effective) in role_updates {
                        let cancelled = session_sockets.recheck_role(role_id, effective.as_deref());
                        if cancelled > 0 {
                            debug!(
                                role_id = role_id.as_i64(),
                                cancelled_sockets = cancelled,
                                "disconnected active sockets after role permission change"
                            );
                        }
                    }
                    for signal in signals {
                        hub.push(signal);
                    }
                }
                Ok(Err(err)) => {
                    warn!(%err, "failed to resolve committed table change scopes");
                }
                Err(err) => {
                    warn!(%err, "table change scope resolution task failed");
                }
            }
        }
    }
}

fn collect_changed_role_permissions(
    store: &SqliteStore,
    changes: &[TableChange],
) -> Result<Vec<RoleRecheckEntry>, beamshift_store::StoreError> {
    let role_changes: Vec<TableChange> = changes
        .iter()
        .filter(|change| {
            matches!(
                change.table.as_str(),
                "roles" | "role_permission_ledger" | "project_permission_ledger"
            )
        })
        .cloned()
        .collect();
    if role_changes.is_empty() {
        return Ok(Vec::new());
    }
    let role_ids = store.resolve_changed_role_ids(role_changes)?;
    let mut updates = Vec::with_capacity(role_ids.len());
    for role_id in role_ids {
        let effective = store.effective_role_permissions(role_id)?;
        updates.push((role_id, effective));
    }
    Ok(updates)
}

fn collect_revoked_access_links(store: &SqliteStore, changes: &[TableChange]) -> Vec<AccessLinkId> {
    let mut revoked = Vec::new();
    for change in changes {
        if change.table != "access_links" {
            continue;
        }
        let link_id = match AccessLinkId::new(change.rowid) {
            Ok(id) => id,
            Err(err) => {
                warn!(
                    rowid = change.rowid,
                    %err,
                    "ignoring access_links change with invalid rowid"
                );
                continue;
            }
        };
        if revoked.contains(&link_id) {
            continue;
        }
        match store.get_access_link(link_id) {
            Ok(Some(link)) if link.status != AccessLinkStatus::Revoked => {}
            Ok(_) => revoked.push(link_id),
            Err(err) => {
                warn!(
                    link_id = link_id.as_i64(),
                    %err,
                    "failed to inspect changed access link; disconnecting active sockets"
                );
                revoked.push(link_id);
            }
        }
    }
    revoked
}

async fn push_tab_changes(tabs_changed: &DeferSignal, hub: &ChangeHub) {
    reactive! {
        tabs_changed.react();
        hub.push(ChangeSignal::new(ChangeTopic::Tabs));
    }
}

async fn push_voice_model_changes(mut voice_model_changes: watch::Receiver<()>, hub: &ChangeHub) {
    while voice_model_changes.changed().await.is_ok() {
        hub.push(ChangeSignal::scoped(ChangeTopic::Voice, ChangeScope::Voice));
    }
}
