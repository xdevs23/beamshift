// SPDX-License-Identifier: AGPL-3.0-only

use std::future::pending;
use std::time::Duration;

use beamshift_core::change::{ChangeSignal, ChangeTopic};
use beamshift_ledger::bus::{AttachOutcome, PushEnvelope};
use tokio::sync::{Notify, mpsc};
use tokio::time::{Instant, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::bus::ChangeHub;

use super::MAX_COALESCE_MULTIPLIER;

pub(crate) struct AttachedBus {
    pub(super) rx: mpsc::Receiver<PushEnvelope<ChangeSignal>>,
    pub(super) last_seq: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SignalWait {
    BoardChanged,
    Immediate,
    Timeout,
    Shutdown,
}

pub(crate) fn attach_bus(bus: &ChangeHub, last_seq: Option<u64>) -> AttachedBus {
    let (rx, outcome) = bus.attach(last_seq);
    let seq = match outcome {
        AttachOutcome::Gapped { latest_seq, .. } => Some(latest_seq),
        AttachOutcome::Replayed { .. } | AttachOutcome::SinkClosed => last_seq,
    };
    AttachedBus { rx, last_seq: seq }
}

pub(crate) async fn wait_for_board_signal(
    bus: &ChangeHub,
    attached: &mut AttachedBus,
    shutdown: &CancellationToken,
    deadline: Option<Instant>,
    immediate_notify: Option<&Notify>,
) -> SignalWait {
    if shutdown.is_cancelled() {
        return SignalWait::Shutdown;
    }
    let notified = immediate_notify.map(Notify::notified);
    tokio::pin!(notified);
    if let Some(mut fut) = notified.as_mut().as_pin_mut()
        && fut.as_mut().enable()
    {
        return SignalWait::Immediate;
    }
    loop {
        let wait_immediate = async {
            match notified.as_mut().as_pin_mut() {
                Some(fut) => fut.await,
                None => pending::<()>().await,
            }
        };
        let wait_timeout = async {
            match deadline {
                Some(at) => sleep_until(at).await,
                None => pending::<()>().await,
            }
        };
        tokio::select! {
            () = shutdown.cancelled() => return SignalWait::Shutdown,
            () = wait_immediate => return SignalWait::Immediate,
            () = wait_timeout => return SignalWait::Timeout,
            incoming = attached.rx.recv() => {
                if let Some(envelope) = incoming {
                    attached.last_seq = Some(envelope.seq);
                    if envelope.event.topic == ChangeTopic::Board {
                        return SignalWait::BoardChanged;
                    }
                } else {
                    *attached = attach_bus(bus, attached.last_seq);
                    return SignalWait::BoardChanged;
                }
            }
        }
    }
}

pub(crate) async fn coalesce_burst(
    bus: &ChangeHub,
    attached: &mut AttachedBus,
    shutdown: &CancellationToken,
    debounce: Duration,
    immediate_notify: Option<&Notify>,
) -> bool {
    let max_deadline = Instant::now() + debounce.saturating_mul(MAX_COALESCE_MULTIPLIER);
    let mut quiet_deadline = (Instant::now() + debounce).min(max_deadline);
    loop {
        match wait_for_board_signal(
            bus,
            attached,
            shutdown,
            Some(quiet_deadline),
            immediate_notify,
        )
        .await
        {
            SignalWait::Shutdown => return false,
            SignalWait::Immediate | SignalWait::Timeout => return true,
            SignalWait::BoardChanged => {
                let now = Instant::now();
                let next_quiet = (now + debounce).min(max_deadline);
                if next_quiet <= now {
                    return true;
                }
                quiet_deadline = next_quiet;
            }
        }
    }
}
