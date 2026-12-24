// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::Arc;

use beamshift_core::change::{ChangeBus, ChangeScope, ChangeSignal, ChangeTopic};
use beamshift_core::ledger::ConversationId;
use beamshift_ledger::bus::{AttachOutcome, PUSH_REPLAY_CAPACITY, PushEnvelope, PushHub};
use beamshift_ledger::reactivity::{DeferSignal, DeferTrigger, create_defer_signal};
use beamshift_store::SqliteStore;
use tokio::sync::mpsc;
use tokio::task;
use tracing::{debug, error, warn};

pub struct ChangeHub {
    pushes: PushHub<ChangeSignal>,
    tabs_changed: DeferTrigger,
}

impl ChangeHub {
    #[must_use]
    pub fn new() -> (Self, DeferSignal) {
        let (tabs_signal, tabs_changed) = create_defer_signal();
        (
            Self {
                pushes: PushHub::new(),
                tabs_changed,
            },
            tabs_signal,
        )
    }

    pub fn push(&self, signal: ChangeSignal) {
        let topic = signal.topic;
        if let Err(err) = self.pushes.publish(signal) {
            error!(%err, ?topic, "failed to push change signal");
        }
    }

    #[must_use]
    pub fn attach(
        &self,
        last_seen_seq: Option<u64>,
    ) -> (mpsc::Receiver<PushEnvelope<ChangeSignal>>, AttachOutcome) {
        let (sender, receiver) = mpsc::channel(PUSH_REPLAY_CAPACITY);
        let outcome = self.pushes.attach(last_seen_seq, sender);
        (receiver, outcome)
    }
}

impl ChangeBus for ChangeHub {
    fn publish(&self, signal: ChangeSignal) {
        if signal.topic == ChangeTopic::Tabs && signal.scope == ChangeScope::Global {
            self.tabs_changed.trigger();
        } else {
            self.push(signal);
        }
    }
}

pub(crate) async fn push_conversation_ledger(
    store: &Arc<SqliteStore>,
    bus: &ChangeHub,
    conv_id: ConversationId,
) {
    let store = Arc::clone(store);
    let scope = match task::spawn_blocking(move || store.conversation_change_scope(conv_id)).await {
        Ok(Ok(scope)) => scope,
        Ok(Err(err)) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "failed to resolve conversation change scope for ledger change signal"
            );
            None
        }
        Err(err) => {
            warn!(
                conversation_id = conv_id.as_i64(),
                %err,
                "conversation change scope lookup task failed for ledger change signal"
            );
            None
        }
    };
    if let Some(scope) = scope {
        bus.push(ChangeSignal::scoped(ChangeTopic::Ledger, scope));
    }
}

pub(crate) fn spawn_push_conversation_ledger(
    store: &Arc<SqliteStore>,
    bus: &Arc<ChangeHub>,
    conv_id: ConversationId,
) {
    let store = Arc::clone(store);
    let bus = Arc::clone(bus);
    let handle = tokio::spawn(async move {
        push_conversation_ledger(&store, &bus, conv_id).await;
    });
    debug!(
        task_id = %handle.id(),
        conversation_id = conv_id.as_i64(),
        "scheduled conversation ledger change signal"
    );
}
