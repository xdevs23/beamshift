// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::{HashMap, VecDeque};
use std::error::Error;
use std::fmt;
use std::hash::Hash;
use std::sync::Mutex;

use tokio::sync::mpsc;

use crate::locked::with_locked;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SendMode {
    #[default]
    Strict,
    WaitForSubscriber,
    AllowUnclaimed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SendOutcome {
    Delivered { subscribers: usize, once: usize },
    Buffered,
    Dropped,
}

#[derive(Debug)]
pub enum BusError<K, E> {
    UnclaimedEvent { kind: K, event: E },
}

impl<K: fmt::Debug, E> fmt::Display for BusError<K, E> {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::UnclaimedEvent { kind, .. } => {
                write!(formatter, "no subscriber claimed the {kind:?} event")
            }
        }
    }
}

impl<K: fmt::Debug, E: fmt::Debug> Error for BusError<K, E> {}

type EventPredicate<E> = Box<dyn Fn(&E) -> bool + Send>;
type EventHandler<E> = Box<dyn FnOnce(E) + Send>;

struct OnceRegistration<E> {
    matches: EventPredicate<E>,
    handle: EventHandler<E>,
}

struct BusState<K, E> {
    subscribers: HashMap<K, Vec<mpsc::UnboundedSender<E>>>,
    once: HashMap<K, Vec<OnceRegistration<E>>>,
    waiting: HashMap<K, VecDeque<E>>,
}

pub struct EventBus<K, E> {
    state: Mutex<BusState<K, E>>,
}

pub struct EventSubscription<E> {
    receiver: mpsc::UnboundedReceiver<E>,
}

impl<E> EventSubscription<E> {
    pub async fn recv(&mut self) -> Option<E> {
        self.receiver.recv().await
    }
}

impl<K, E> Default for EventBus<K, E> {
    fn default() -> Self {
        Self {
            state: Mutex::new(BusState {
                subscribers: HashMap::new(),
                once: HashMap::new(),
                waiting: HashMap::new(),
            }),
        }
    }
}

impl<K, E> EventBus<K, E>
where
    K: Eq + Hash + Clone + Send + Sync + 'static,
    E: Clone + Send + 'static,
{
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn subscribe(&self, kinds: impl IntoIterator<Item = K>) -> EventSubscription<E> {
        let (sender, receiver) = mpsc::unbounded_channel();
        with_locked(&self.state, |state| {
            for kind in kinds {
                for event in state.waiting.remove(&kind).into_iter().flatten() {
                    if sender.send(event).is_err() {
                        unreachable!("the receiver of a new subscription is alive");
                    }
                }
                state
                    .subscribers
                    .entry(kind)
                    .or_default()
                    .push(sender.clone());
            }
        });
        EventSubscription { receiver }
    }

    pub fn register_once(
        &self,
        kind: K,
        matches: impl Fn(&E) -> bool + Send + 'static,
        handle: impl FnOnce(E) + Send + 'static,
    ) {
        let registration = OnceRegistration {
            matches: Box::new(matches),
            handle: Box::new(handle),
        };
        let claimed = with_locked(&self.state, |state| {
            let waiting_event = state.waiting.get_mut(&kind).and_then(|queue| {
                let index = queue
                    .iter()
                    .position(|event| (registration.matches)(event))?;
                queue.remove(index)
            });
            if let Some(event) = waiting_event {
                Some((event, registration))
            } else {
                state.once.entry(kind).or_default().push(registration);
                None
            }
        });
        if let Some((event, registration)) = claimed {
            (registration.handle)(event);
        }
    }

    /// Sends `event` to every subscriber of `kind` in [`SendMode::Strict`].
    ///
    /// # Errors
    /// Returns [`BusError::UnclaimedEvent`] with the event when nothing subscribed to `kind`.
    pub fn send(&self, kind: K, event: E) -> Result<SendOutcome, BusError<K, E>> {
        self.send_with_mode(kind, event, SendMode::Strict)
    }

    /// Sends `event` to every subscriber and matching one-shot handler of `kind`.
    ///
    /// # Errors
    /// Returns [`BusError::UnclaimedEvent`] with the event when nothing claimed it in
    /// [`SendMode::Strict`].
    pub fn send_with_mode(
        &self,
        kind: K,
        event: E,
        mode: SendMode,
    ) -> Result<SendOutcome, BusError<K, E>> {
        let (handlers, subscribers) = with_locked(&self.state, |state| {
            let handlers = take_matching_once(state.once.get_mut(&kind), &event);
            let subscribers = state.subscribers.get_mut(&kind).map_or(0, |senders| {
                senders.retain(|sender| sender.send(event.clone()).is_ok());
                senders.len()
            });
            if handlers.is_empty() && subscribers == 0 && mode == SendMode::WaitForSubscriber {
                state
                    .waiting
                    .entry(kind.clone())
                    .or_default()
                    .push_back(event.clone());
            }
            (handlers, subscribers)
        });
        let once = handlers.len();
        for handler in handlers {
            handler(event.clone());
        }
        if once > 0 || subscribers > 0 {
            return Ok(SendOutcome::Delivered { subscribers, once });
        }
        match mode {
            SendMode::Strict => Err(BusError::UnclaimedEvent { kind, event }),
            SendMode::WaitForSubscriber => Ok(SendOutcome::Buffered),
            SendMode::AllowUnclaimed => Ok(SendOutcome::Dropped),
        }
    }
}

fn take_matching_once<E>(
    registrations: Option<&mut Vec<OnceRegistration<E>>>,
    event: &E,
) -> Vec<EventHandler<E>> {
    let Some(registrations) = registrations else {
        return Vec::new();
    };
    let (matching, rest): (Vec<_>, Vec<_>) = std::mem::take(registrations)
        .into_iter()
        .partition(|registration| (registration.matches)(event));
    *registrations = rest;
    matching
        .into_iter()
        .map(|registration| registration.handle)
        .collect()
}
