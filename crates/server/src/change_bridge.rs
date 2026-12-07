// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::change::ChangeTopic;
use beamshift_ledger::reactive;
use beamshift_ledger::reactivity::{Consumer, DeferSignal};
use beamshift_store::TableChange;
use tokio::sync::watch;
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;

pub async fn run(
    committed: Consumer<TableChange>,
    tabs_changed: DeferSignal,
    voice_model_changes: watch::Receiver<()>,
    hub: &ChangeHub,
    shutdown: CancellationToken,
) {
    tokio::select! {
        () = shutdown.cancelled() => {}
        () = push_committed_changes(&committed, hub) => {}
        () = push_tab_changes(&tabs_changed, hub) => {}
        () = push_voice_model_changes(voice_model_changes, hub) => {}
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

async fn push_voice_model_changes(mut voice_model_changes: watch::Receiver<()>, hub: &ChangeHub) {
    while voice_model_changes.changed().await.is_ok() {
        hub.push(ChangeTopic::Voice);
    }
}
