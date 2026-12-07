// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::error::Error;
use std::fmt;
use std::panic::{self, AssertUnwindSafe};
use std::sync::Mutex;
use std::time::{SystemTime, SystemTimeError, UNIX_EPOCH};

use tokio::sync::mpsc;
use tracing::warn;

use crate::locked::with_locked;

// Product decision: a sink that falls up to this many events behind replays them on attach; one
// further behind gets `AttachOutcome::Gapped` and refreshes in full.
pub const PUSH_REPLAY_CAPACITY: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushEnvelope<E> {
    pub seq: u64,
    pub ts_nanos: u64,
    pub event: E,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Delivery {
    Accepted,
    Closed,
}

pub trait PushSink<E>: Send {
    fn deliver(&self, envelope: &PushEnvelope<E>) -> Delivery;
}

impl<E: Clone + Send> PushSink<E> for mpsc::Sender<PushEnvelope<E>> {
    fn deliver(&self, envelope: &PushEnvelope<E>) -> Delivery {
        match self.try_send(envelope.clone()) {
            Ok(()) => Delivery::Accepted,
            Err(mpsc::error::TrySendError::Full(_) | mpsc::error::TrySendError::Closed(_)) => {
                Delivery::Closed
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AttachOutcome {
    Replayed { count: usize },
    Gapped { last_seen_seq: u64, latest_seq: u64 },
    SinkClosed,
}

#[derive(Debug)]
pub enum PushError {
    ClockBeforeEpoch { source: SystemTimeError },
    TimestampOutOfRange { nanos: u128 },
    SequenceExhausted,
}

impl fmt::Display for PushError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::ClockBeforeEpoch { .. } => write!(formatter, "system clock is before Unix epoch"),
            Self::TimestampOutOfRange { nanos } => {
                write!(formatter, "timestamp {nanos} ns does not fit 64 bits")
            }
            Self::SequenceExhausted => write!(formatter, "push sequence numbers are exhausted"),
        }
    }
}

impl Error for PushError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::ClockBeforeEpoch { source } => Some(source),
            Self::TimestampOutOfRange { .. } | Self::SequenceExhausted => None,
        }
    }
}

struct HubState<E> {
    latest_seq: u64,
    replay: VecDeque<PushEnvelope<E>>,
    sinks: Vec<Box<dyn PushSink<E>>>,
}

pub struct PushHub<E> {
    state: Mutex<HubState<E>>,
}

impl<E> Default for PushHub<E> {
    fn default() -> Self {
        Self {
            state: Mutex::new(HubState {
                latest_seq: 0,
                replay: VecDeque::new(),
                sinks: Vec::new(),
            }),
        }
    }
}

impl<E: Clone> PushHub<E> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Stamps `event` with the next sequence number, keeps it for replay and delivers it to every
    /// attached sink. Returns the sequence number.
    ///
    /// # Errors
    /// Returns [`PushError`] if the clock cannot stamp the event or sequence numbers ran out.
    pub fn publish(&self, event: E) -> Result<u64, PushError> {
        let ts_nanos = unix_nanos_now()?;
        with_locked(&self.state, |state| {
            let seq = state
                .latest_seq
                .checked_add(1)
                .ok_or(PushError::SequenceExhausted)?;
            state.latest_seq = seq;
            let envelope = PushEnvelope {
                seq,
                ts_nanos,
                event,
            };
            state
                .sinks
                .retain(|sink| deliver_isolated(sink.as_ref(), &envelope) == Delivery::Accepted);
            if state.replay.len() == PUSH_REPLAY_CAPACITY {
                drop(state.replay.pop_front());
            }
            state.replay.push_back(envelope);
            Ok(seq)
        })
    }

    /// Attaches `sink` after replaying to it every retained event newer than `last_seen_seq`, with
    /// no event published in between.
    pub fn attach(
        &self,
        last_seen_seq: Option<u64>,
        sink: impl PushSink<E> + 'static,
    ) -> AttachOutcome {
        with_locked(&self.state, |state| {
            let outcome = match last_seen_seq {
                None => AttachOutcome::Replayed { count: 0 },
                Some(seen) if !replay_covers(state, seen) => AttachOutcome::Gapped {
                    last_seen_seq: seen,
                    latest_seq: state.latest_seq,
                },
                Some(seen) => replay_to(state, seen, &sink),
            };
            if outcome != AttachOutcome::SinkClosed {
                state.sinks.push(Box::new(sink));
            }
            outcome
        })
    }
}

fn replay_to<E>(state: &HubState<E>, seen: u64, sink: &dyn PushSink<E>) -> AttachOutcome {
    let mut count = 0;
    for envelope in state.replay.iter().filter(|envelope| envelope.seq > seen) {
        if deliver_isolated(sink, envelope) == Delivery::Closed {
            return AttachOutcome::SinkClosed;
        }
        count += 1;
    }
    AttachOutcome::Replayed { count }
}

fn replay_covers<E>(state: &HubState<E>, seen: u64) -> bool {
    if seen > state.latest_seq {
        return false;
    }
    seen == state.latest_seq
        || state
            .replay
            .front()
            .is_some_and(|oldest| oldest.seq <= seen.saturating_add(1))
}

fn deliver_isolated<E>(sink: &dyn PushSink<E>, envelope: &PushEnvelope<E>) -> Delivery {
    panic::catch_unwind(AssertUnwindSafe(|| sink.deliver(envelope))).unwrap_or_else(|_| {
        warn!(seq = envelope.seq, "push sink panicked and was detached");
        Delivery::Closed
    })
}

fn unix_nanos_now() -> Result<u64, PushError> {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_err(|source| PushError::ClockBeforeEpoch { source })?
        .as_nanos();
    u64::try_from(nanos).map_err(|_| PushError::TimestampOutOfRange { nanos })
}
