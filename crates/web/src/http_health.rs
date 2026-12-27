// SPDX-License-Identifier: AGPL-3.0-only

use std::cell::RefCell;

use leptos::prelude::{ReadSignal, Set, WriteSignal};

const LOST_REQUESTS_BEFORE_DEGRADED: u32 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub enum HttpHealth {
    #[default]
    Reachable,
    Degraded,
}

#[derive(Clone, Copy)]
pub struct HttpHealthCtx(pub ReadSignal<HttpHealth>);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpRequestFailure {
    TimedOut,
    ConnectionLost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AttemptStart(u64);

#[derive(Debug, Default)]
struct HttpHealthTracker {
    reached_count: u64,
    lost_in_a_row: u32,
    health: HttpHealth,
}

impl HttpHealthTracker {
    const fn start_attempt(&self) -> AttemptStart {
        AttemptStart(self.reached_count)
    }

    const fn record_reached(&mut self) {
        self.reached_count = self.reached_count.wrapping_add(1);
        self.lost_in_a_row = 0;
        self.health = HttpHealth::Reachable;
    }

    fn record_failure(&mut self, start: AttemptStart, failure: HttpRequestFailure) {
        if start != self.start_attempt() {
            return;
        }
        self.lost_in_a_row = self.lost_in_a_row.saturating_add(1);
        if failure == HttpRequestFailure::TimedOut
            || self.lost_in_a_row >= LOST_REQUESTS_BEFORE_DEGRADED
        {
            self.health = HttpHealth::Degraded;
        }
    }
}

thread_local! {
    static TRACKER: RefCell<HttpHealthTracker> = RefCell::new(HttpHealthTracker::default());
    static HEALTH_SIGNAL: RefCell<Option<WriteSignal<HttpHealth>>> = const { RefCell::new(None) };
}

pub fn install_http_health(set_health: WriteSignal<HttpHealth>) {
    HEALTH_SIGNAL.with(|slot| *slot.borrow_mut() = Some(set_health));
}

pub fn record_server_reached() {
    update_health(HttpHealthTracker::record_reached);
}

pub struct HttpAttempt(AttemptStart);

impl HttpAttempt {
    pub fn start() -> Self {
        Self(TRACKER.with(|tracker| tracker.borrow().start_attempt()))
    }

    pub fn record_failure(self, failure: HttpRequestFailure) {
        update_health(|tracker| tracker.record_failure(self.0, failure));
    }
}

fn update_health(update: impl FnOnce(&mut HttpHealthTracker)) {
    let changed = TRACKER.with(|slot| {
        let mut tracker = slot.borrow_mut();
        let before = tracker.health;
        update(&mut tracker);
        (tracker.health != before).then_some(tracker.health)
    });
    let sink = HEALTH_SIGNAL.with(|slot| *slot.borrow());
    if let (Some(health), Some(set_health)) = (changed, sink) {
        set_health.set(health);
    }
}

#[cfg(test)]
mod tests {
    use super::{HttpHealth, HttpHealthTracker, HttpRequestFailure};

    #[test]
    fn one_timeout_or_two_lost_requests_in_a_row_degrade_until_the_server_is_reached() {
        let mut tracker = HttpHealthTracker::default();
        tracker.record_failure(tracker.start_attempt(), HttpRequestFailure::TimedOut);
        assert_eq!(tracker.health, HttpHealth::Degraded);
        tracker.record_reached();
        assert_eq!(tracker.health, HttpHealth::Reachable);

        tracker.record_failure(tracker.start_attempt(), HttpRequestFailure::ConnectionLost);
        assert_eq!(tracker.health, HttpHealth::Reachable);
        tracker.record_reached();
        tracker.record_failure(tracker.start_attempt(), HttpRequestFailure::ConnectionLost);
        assert_eq!(tracker.health, HttpHealth::Reachable);
        tracker.record_failure(tracker.start_attempt(), HttpRequestFailure::ConnectionLost);
        assert_eq!(tracker.health, HttpHealth::Degraded);
    }

    #[test]
    fn late_failure_of_a_request_started_before_the_last_success_is_ignored() {
        let mut tracker = HttpHealthTracker::default();
        let hung = tracker.start_attempt();
        tracker.record_reached();
        tracker.record_failure(hung, HttpRequestFailure::TimedOut);
        assert_eq!(tracker.health, HttpHealth::Reachable);
    }
}
