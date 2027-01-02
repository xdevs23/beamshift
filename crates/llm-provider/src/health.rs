// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use beamshift_contracts::llm::{HealthEndpointCategory, ProviderInstanceId};

use crate::error::{LlmError, OutageKind};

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

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct HealthKey {
    instance_id: ProviderInstanceId,
    category: HealthEndpointCategory,
}

#[derive(Debug, Clone, Default)]
struct EndpointState {
    outage: Option<OutageState>,
    total_successes: u64,
    total_outage_events: u64,
    last_success_at: Option<Instant>,
}

#[derive(Debug, Clone)]
struct OutageState {
    kind: OutageKind,
    since: Instant,
    consecutive_failures: u32,
    last_message: String,
}

#[derive(Debug, Default)]
pub struct ProviderHealthTracker {
    endpoints: Mutex<HashMap<HealthKey, EndpointState>>,
    in_flight: AtomicUsize,
}

impl ProviderHealthTracker {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn with_endpoints<R>(&self, f: impl FnOnce(&mut HashMap<HealthKey, EndpointState>) -> R) -> R {
        let mut guard = match self.endpoints.lock() {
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

    pub fn record_success(
        &self,
        instance_id: &ProviderInstanceId,
        category: HealthEndpointCategory,
    ) {
        let key = HealthKey {
            instance_id: instance_id.clone(),
            category,
        };
        self.with_endpoints(|map| {
            let entry = map.entry(key).or_default();
            entry.outage = None;
            entry.total_successes = entry.total_successes.saturating_add(1);
            entry.last_success_at = Some(Instant::now());
        });
    }

    pub fn record_error(
        &self,
        instance_id: &ProviderInstanceId,
        category: HealthEndpointCategory,
        error: &LlmError,
    ) {
        let Some(kind) = error.outage_kind() else {
            return;
        };
        let key = HealthKey {
            instance_id: instance_id.clone(),
            category,
        };
        let message = error.to_string();
        self.with_endpoints(|map| {
            let entry = map.entry(key).or_default();
            entry.total_outage_events = entry.total_outage_events.saturating_add(1);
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
        let key = HealthKey {
            instance_id: instance_id.clone(),
            category,
        };
        self.with_endpoints(
            |map| match map.get(&key).and_then(|entry| entry.outage.as_ref()) {
                Some(outage) => ProviderHealthStatus::Outage {
                    kind: outage.kind,
                    consecutive_failures: outage.consecutive_failures,
                    last_message: outage.last_message.clone(),
                },
                None => ProviderHealthStatus::Healthy,
            },
        )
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
    pub fn outage_since(
        &self,
        instance_id: &ProviderInstanceId,
        category: HealthEndpointCategory,
    ) -> Option<Instant> {
        let key = HealthKey {
            instance_id: instance_id.clone(),
            category,
        };
        self.with_endpoints(|map| {
            map.get(&key)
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
            category,
        };
        self.with_endpoints(|map| map.get(&key).and_then(|entry| entry.last_success_at))
    }

    #[must_use]
    pub fn snapshot(&self) -> Vec<EndpointHealthSnapshot> {
        let mut items: Vec<EndpointHealthSnapshot> = self.with_endpoints(|map| {
            map.iter()
                .map(|(key, entry)| {
                    let status = match &entry.outage {
                        Some(outage) => ProviderHealthStatus::Outage {
                            kind: outage.kind,
                            consecutive_failures: outage.consecutive_failures,
                            last_message: outage.last_message.clone(),
                        },
                        None => ProviderHealthStatus::Healthy,
                    };
                    EndpointHealthSnapshot {
                        instance_id: key.instance_id.clone(),
                        category: key.category,
                        status,
                        total_successes: entry.total_successes,
                        total_outage_events: entry.total_outage_events,
                    }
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
