// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_core::change::{ChangeBus, ChangeSignal, ChangeTopic};
use beamshift_ledger::bus::{AttachOutcome, PUSH_REPLAY_CAPACITY, PushEnvelope, PushHub};
use beamshift_ledger::reactivity::{DeferSignal, DeferTrigger, create_defer_signal};
use tokio::sync::mpsc;
use tracing::error;

pub struct ChangeHub {
    pushes: PushHub<ChangeSignal>,
    tabs_changed: DeferTrigger,
}

impl ChangeHub {
    /// Returns the hub and the signal that the Tabs change bridge reacts to.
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

    pub fn push(&self, topic: ChangeTopic) {
        if let Err(err) = self.pushes.publish(ChangeSignal::new(topic)) {
            error!(%err, ?topic, "failed to push change signal");
        }
    }

    /// Attaches a new receiver of change signals, replaying those newer than `last_seen_seq`.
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
        match signal.topic {
            ChangeTopic::Tabs => self.tabs_changed.trigger(),
            ChangeTopic::System
            | ChangeTopic::Projects
            | ChangeTopic::Board
            | ChangeTopic::Ledger
            | ChangeTopic::Catalog
            | ChangeTopic::Hostdo
            | ChangeTopic::Voice => self.push(signal.topic),
        }
    }
}
