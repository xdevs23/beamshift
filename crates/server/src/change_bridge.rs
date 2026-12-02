// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::change::ChangeTopic;
use beamshift_ledger::reactive;
use beamshift_ledger::reactivity::{Consumer, DeferSignal};
use beamshift_store::TableChange;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;

/// Pushes a change signal for each topic touched by a committed SQLite transaction and for each
/// change of the terminal tabs, until `shutdown` is cancelled.
pub async fn run(
    committed: Consumer<TableChange>,
    tabs_changed: DeferSignal,
    hub: &ChangeHub,
    shutdown: CancellationToken,
) {
    tokio::select! {
        () = shutdown.cancelled() => {}
        () = push_committed_changes(&committed, hub) => {}
        () = push_tab_changes(&tabs_changed, hub) => {}
    }
}

async fn push_committed_changes(committed: &Consumer<TableChange>, hub: &ChangeHub) {
    reactive! {
        let mut topics: Vec<ChangeTopic> = Vec::new();
        for topic in committed.drain().iter().filter_map(TableChange::topic) {
            if !topics.contains(&topic) {
                topics.push(topic);
            }
        }
        for topic in topics {
            hub.push(topic);
        }
    }
}

async fn push_tab_changes(tabs_changed: &DeferSignal, hub: &ChangeHub) {
    reactive! {
        tabs_changed.react();
        hub.push(ChangeTopic::Tabs);
    }
}
