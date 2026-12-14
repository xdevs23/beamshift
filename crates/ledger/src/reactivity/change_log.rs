// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, Weak};

use beamshift_actor::with_locked;

use crate::reactivity::scope::{Subscribers, wake_all};

struct ConsumerSlot<T> {
    pending: VecDeque<T>,
    subscribers: Subscribers,
}

type ConsumerRegistry<T> = Mutex<Vec<Weak<Mutex<ConsumerSlot<T>>>>>;

pub struct ChangeLog<T> {
    consumers: Arc<ConsumerRegistry<T>>,
    watchers: Arc<Mutex<Subscribers>>,
}

pub struct Consumer<T> {
    slot: Arc<Mutex<ConsumerSlot<T>>>,
}

#[derive(Clone)]
pub struct Watcher {
    watchers: Arc<Mutex<Subscribers>>,
}

impl<T> Clone for ChangeLog<T> {
    fn clone(&self) -> Self {
        Self {
            consumers: Arc::clone(&self.consumers),
            watchers: Arc::clone(&self.watchers),
        }
    }
}

impl<T> Default for ChangeLog<T> {
    fn default() -> Self {
        Self {
            consumers: Arc::default(),
            watchers: Arc::default(),
        }
    }
}

impl<T: Clone> ChangeLog<T> {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn consumer(&self) -> Consumer<T> {
        let slot = Arc::new(Mutex::new(ConsumerSlot {
            pending: VecDeque::new(),
            subscribers: Subscribers::default(),
        }));
        with_locked(&self.consumers, |consumers| {
            consumers.retain(|consumer| consumer.strong_count() > 0);
            consumers.push(Arc::downgrade(&slot));
        });
        Consumer { slot }
    }

    #[must_use]
    pub fn watcher(&self) -> Watcher {
        Watcher {
            watchers: Arc::clone(&self.watchers),
        }
    }

    pub fn extend(&self, changes: &[T]) {
        if changes.is_empty() {
            return;
        }
        let slots: Vec<_> = with_locked(&self.consumers, |consumers| {
            consumers.retain(|consumer| consumer.strong_count() > 0);
            consumers.iter().filter_map(Weak::upgrade).collect()
        });
        for slot in slots {
            let woken = with_locked(&slot, |slot| {
                slot.pending.extend(changes.iter().cloned());
                slot.subscribers.take_live()
            });
            wake_all(woken);
        }
        wake_all(with_locked(&self.watchers, Subscribers::take_live));
    }
}

impl<T> Consumer<T> {
    #[must_use]
    pub fn drain(&self) -> Vec<T> {
        with_locked(&self.slot, |slot| {
            slot.subscribers.track_current_scope();
            slot.pending.drain(..).collect()
        })
    }
}

impl Watcher {
    pub fn react(&self) {
        with_locked(&self.watchers, Subscribers::track_current_scope);
    }
}
