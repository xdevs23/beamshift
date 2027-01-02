// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use beamshift_contracts::llm::{HealthEndpointCategory, ProviderInstanceId};

use crate::error::{LlmError, OutageKind};
use crate::sanitize::{MAX_ERROR_MESSAGE_CHARS, sanitize_and_bound};

const MAX_HEALTH_TRACKER_ENTRIES: usize = 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ProviderHealthStatus {
    Healthy,
    Outage {
        kind: OutageKind,
        consecutive_failures: u32,
        last_message: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EndpointHealthSnapshot {
    pub instance_id: ProviderInstanceId,
    pub category: HealthEndpointCategory,
    pub status: ProviderHealthStatus,
    pub total_successes: u64,
    pub total_outage_events: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
enum HealthScope {
    Category(HealthEndpointCategory),
    Discovery,
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HealthKey {
    instance_id: ProviderInstanceId,
    scope: HealthScope,
}

#[derive(Debug, Clone, Default)]
struct EndpointState {
    outage: Option<OutageState>,
    total_successes: u64,
    total_outage_events: u64,
    last_success_at: Option<Instant>,
    last_touched: u64,
}

#[derive(Debug, Clone)]
struct OutageState {
    kind: OutageKind,
    since: Instant,
    consecutive_failures: u32,
    last_message: String,
}

#[derive(Debug, Default)]
struct HealthMapState {
    entries: HashMap<HealthKey, EndpointState>,
    next_seq: u64,
}

impl HealthMapState {
    fn next_touch(&mut self) -> u64 {
        self.next_seq = self.next_seq.saturating_add(1);
        self.next_seq
    }

    fn ensure_capacity_for(&mut self, key: &HealthKey) {
        if self.entries.contains_key(key) || self.entries.len() < MAX_HEALTH_TRACKER_ENTRIES {
            return;
        }
        let victim = self
            .entries
            .iter()
            .filter(|(_, state)| state.outage.is_none())
            .min_by_key(|(_, state)| state.last_touched)
            .or_else(|| {
                self.entries
                    .iter()
                    .min_by_key(|(_, state)| state.last_touched)
            })
            .map(|(victim_key, _)| victim_key.clone());
        if let Some(victim_key) = victim {
            drop(self.entries.remove(&victim_key));
        }
    }
}

#[derive(Debug, Default)]
pub struct ProviderHealthTracker {
    state: Mutex<HealthMapState>,
    in_flight: AtomicUsize,
}

impl ProviderHealthTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with_state<R>(&self, f: impl FnOnce(&mut HealthMapState) -> R) -> R {
        let mut guard = match self.state.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        f(&mut guard)
    }

    #[must_use]
    pub fn acquire_in_flight(self: &Arc<Self>) -> InFlightGuard {
        let previous = self.in_flight.fetch_add(1, Ordering::AcqRel);
        tracing::trace!(
            in_flight = previous.saturating_add(1),
            "llm in-flight incremented"
        );
        InFlightGuard {
            tracker: Arc::clone(self),
        }
    }

    #[must_use]
    pub fn in_flight_count(&self) -> usize {
        self.in_flight.load(Ordering::Acquire)
    }

    pub fn remove_instance(&self, instance_id: &ProviderInstanceId) {
        self.with_state(|state| {
            state
                .entries
                .retain(|key, _| key.instance_id != *instance_id);
        });
    }

    pub fn record_success(
        &self,
        instance_id: &ProviderInstanceId,
        category: HealthEndpointCategory,
    ) {
        self.record_scope_success(instance_id, HealthScope::Category(category));
    }

    pub fn record_discovery_success(&self, instance_id: &ProviderInstanceId) {
        self.record_scope_success(instance_id, HealthScope::Discovery);
    }

    fn record_scope_success(&self, instance_id: &ProviderInstanceId, scope: HealthScope) {
        let key = HealthKey {
            instance_id: instance_id.clone(),
            scope,
        };
        self.with_state(|state| {
            state.ensure_capacity_for(&key);
            let seq = state.next_touch();
            let entry = state.entries.entry(key).or_default();
            entry.outage = None;
            entry.total_successes = entry.total_successes.saturating_add(1);
            entry.last_success_at = Some(Instant::now());
            entry.last_touched = seq;
        });
    }

    pub fn record_error(
        &self,
        instance_id: &ProviderInstanceId,
        category: HealthEndpointCategory,
        error: &LlmError,
    ) {
        self.record_scope_error(instance_id, HealthScope::Category(category), error);
    }

    pub fn record_discovery_error(&self, instance_id: &ProviderInstanceId, error: &LlmError) {
        self.record_scope_error(instance_id, HealthScope::Discovery, error);
    }

    fn record_scope_error(
        &self,
        instance_id: &ProviderInstanceId,
        scope: HealthScope,
        error: &LlmError,
    ) {
        let Some(kind) = error.outage_kind() else {
            return;
        };
        let key = HealthKey {
            instance_id: instance_id.clone(),
            scope,
        };
        let message = sanitize_and_bound(&error.to_string(), None, MAX_ERROR_MESSAGE_CHARS);
        self.with_state(|state| {
            state.ensure_capacity_for(&key);
            let seq = state.next_touch();
            let entry = state.entries.entry(key).or_default();
            entry.total_outage_events = entry.total_outage_events.saturating_add(1);
            entry.last_touched = seq;
            let now = Instant::now();
            match &mut entry.outage {
                Some(existing) => {
                    existing.kind = kind;
                    existing.consecutive_failures = existing.consecutive_failures.saturating_add(1);
                    existing.last_message = message;
                }
                None => {
                    entry.outage = Some(OutageState {
                        kind,
                        since: now,
                        consecutive_failures: 1,
                        last_message: message,
                    });
                }
            }
        });
    }

    #[must_use]
    pub fn status(
        &self,
        instance_id: &ProviderInstanceId,
        category: HealthEndpointCategory,
    ) -> ProviderHealthStatus {
        self.scope_status(instance_id, HealthScope::Category(category))
    }

    #[must_use]
    pub fn discovery_status(&self, instance_id: &ProviderInstanceId) -> ProviderHealthStatus {
        self.scope_status(instance_id, HealthScope::Discovery)
    }

    fn scope_status(
        &self,
        instance_id: &ProviderInstanceId,
        scope: HealthScope,
    ) -> ProviderHealthStatus {
        let key = HealthKey {
            instance_id: instance_id.clone(),
            scope,
        };
        self.with_state(|state| {
            match state
                .entries
                .get(&key)
                .and_then(|entry| entry.outage.as_ref())
            {
                Some(outage) => ProviderHealthStatus::Outage {
                    kind: outage.kind,
                    consecutive_failures: outage.consecutive_failures,
                    last_message: outage.last_message.clone(),
                },
                None => ProviderHealthStatus::Healthy,
            }
        })
    }

    #[must_use]
    pub fn is_available(
        &self,
        instance_id: &ProviderInstanceId,
        category: HealthEndpointCategory,
    ) -> bool {
        matches!(
            self.status(instance_id, category),
            ProviderHealthStatus::Healthy
        )
    }

    #[must_use]
    pub fn is_discovery_available(&self, instance_id: &ProviderInstanceId) -> bool {
        matches!(
            self.discovery_status(instance_id),
            ProviderHealthStatus::Healthy
        )
    }

    #[must_use]
    pub fn has_any_success(&self, instance_id: &ProviderInstanceId) -> bool {
        self.with_state(|state| {
            state
                .entries
                .iter()
                .any(|(key, entry)| key.instance_id == *instance_id && entry.total_successes > 0)
        })
    }

    #[must_use]
    pub fn outage_since(
        &self,
        instance_id: &ProviderInstanceId,
        category: HealthEndpointCategory,
    ) -> Option<Instant> {
        let key = HealthKey {
            instance_id: instance_id.clone(),
            scope: HealthScope::Category(category),
        };
        self.with_state(|state| {
            state
                .entries
                .get(&key)
                .and_then(|entry| entry.outage.as_ref())
                .map(|outage| outage.since)
        })
    }

    #[must_use]
    pub fn last_success_at(
        &self,
        instance_id: &ProviderInstanceId,
        category: HealthEndpointCategory,
    ) -> Option<Instant> {
        let key = HealthKey {
            instance_id: instance_id.clone(),
            scope: HealthScope::Category(category),
        };
        self.with_state(|state| {
            state
                .entries
                .get(&key)
                .and_then(|entry| entry.last_success_at)
        })
    }

    #[must_use]
    pub fn snapshot(&self) -> Vec<EndpointHealthSnapshot> {
        let mut items: Vec<EndpointHealthSnapshot> = self.with_state(|state| {
            state
                .entries
                .iter()
                .filter_map(|(key, entry)| {
                    let HealthScope::Category(category) = key.scope else {
                        return None;
                    };
                    let status = match &entry.outage {
                        Some(outage) => ProviderHealthStatus::Outage {
                            kind: outage.kind,
                            consecutive_failures: outage.consecutive_failures,
                            last_message: outage.last_message.clone(),
                        },
                        None => ProviderHealthStatus::Healthy,
                    };
                    Some(EndpointHealthSnapshot {
                        instance_id: key.instance_id.clone(),
                        category,
                        status,
                        total_successes: entry.total_successes,
                        total_outage_events: entry.total_outage_events,
                    })
                })
                .collect()
        });
        items.sort_by(|left, right| {
            left.instance_id
                .cmp(&right.instance_id)
                .then_with(|| left.category.cmp(&right.category))
        });
        items
    }
}

#[derive(Debug)]
pub struct InFlightGuard {
    tracker: Arc<ProviderHealthTracker>,
}

impl Drop for InFlightGuard {
    fn drop(&mut self) {
        let previous = self.tracker.in_flight.fetch_sub(1, Ordering::AcqRel);
        tracing::trace!(
            in_flight = previous.saturating_sub(1),
            "llm in-flight decremented"
        );
    }
}

#[derive(Debug, Clone)]
pub(crate) struct SharedInFlightGuard {
    inner: Arc<Mutex<Option<InFlightGuard>>>,
}

impl SharedInFlightGuard {
    #[must_use]
    pub(crate) fn new(guard: InFlightGuard) -> Self {
        Self {
            inner: Arc::new(Mutex::new(Some(guard))),
        }
    }

    pub(crate) fn release(&self) {
        let mut slot = match self.inner.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        drop(slot.take());
    }
}
