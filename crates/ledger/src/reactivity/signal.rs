// SPDX-License-Identifier: AGPL-3.0-only

use std::sync::{Arc, Mutex};

use beamshift_actor::with_locked;

use crate::reactivity::scope::{Subscribers, in_reactive_scope, wake_all};

struct SignalState<T> {
    value: T,
    subscribers: Subscribers,
}

pub struct ReadSignal<T> {
    state: Arc<Mutex<SignalState<T>>>,
}

pub struct WriteSignal<T> {
    state: Arc<Mutex<SignalState<T>>>,
}

#[must_use]
pub fn create_signal<T>(initial: T) -> (ReadSignal<T>, WriteSignal<T>) {
    let state = Arc::new(Mutex::new(SignalState {
        value: initial,
        subscribers: Subscribers::default(),
    }));
    (
        ReadSignal {
            state: Arc::clone(&state),
        },
        WriteSignal { state },
    )
}

impl<T> Clone for ReadSignal<T> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<T> Clone for WriteSignal<T> {
    fn clone(&self) -> Self {
        Self {
            state: Arc::clone(&self.state),
        }
    }
}

impl<T: Clone> ReadSignal<T> {
    #[must_use]
    pub fn get(&self) -> T {
        with_locked(&self.state, |state| {
            state.subscribers.track_current_scope();
            state.value.clone()
        })
    }
}

impl<T: PartialEq> WriteSignal<T> {
    pub fn set(&self, value: T) {
        let woken = with_locked(&self.state, |state| {
            if state.value == value {
                return Vec::new();
            }
            state.value = value;
            state.subscribers.take_live()
        });
        wake_all(woken);
    }
}

impl<T> WriteSignal<T> {
    pub fn update(&self, change: impl FnOnce(&mut T)) {
        let woken = with_locked(&self.state, |state| {
            change(&mut state.value);
            state.subscribers.take_live()
        });
        wake_all(woken);
    }
}

#[derive(Clone)]
pub struct DeferSignal {
    subscribers: Arc<Mutex<Subscribers>>,
}

#[derive(Clone)]
pub struct DeferTrigger {
    subscribers: Arc<Mutex<Subscribers>>,
}

#[must_use]
pub fn create_defer_signal() -> (DeferSignal, DeferTrigger) {
    let subscribers = Arc::new(Mutex::new(Subscribers::default()));
    (
        DeferSignal {
            subscribers: Arc::clone(&subscribers),
        },
        DeferTrigger { subscribers },
    )
}

impl DeferSignal {
    pub fn react(&self) {
        debug_assert!(
            in_reactive_scope(),
            "DeferSignal::react declares a dependency and needs an enclosing reactive! scope"
        );
        with_locked(&self.subscribers, Subscribers::track_current_scope);
    }
}

impl DeferTrigger {
    pub fn trigger(&self) {
        wake_all(with_locked(&self.subscribers, Subscribers::take_live));
    }
}
