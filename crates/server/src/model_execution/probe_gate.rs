// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::HashSet;
use std::sync::{Arc, Mutex};

use beamshift_contracts::llm::ProviderInstanceId;
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

const MAX_CONCURRENT_PROVIDER_PROBES: usize = 8;

#[derive(Debug)]
pub struct ProviderProbeGate {
    semaphore: Arc<Semaphore>,
    in_flight: Arc<Mutex<HashSet<ProviderInstanceId>>>,
}

impl Default for ProviderProbeGate {
    fn default() -> Self {
        Self::new()
    }
}

impl ProviderProbeGate {
    #[must_use]
    pub fn new() -> Self {
        Self {
            semaphore: Arc::new(Semaphore::new(MAX_CONCURRENT_PROVIDER_PROBES)),
            in_flight: Arc::new(Mutex::new(HashSet::new())),
        }
    }

    pub fn try_claim_single_flight(
        &self,
        id: &ProviderInstanceId,
    ) -> Option<ProviderProbeFlightGuard> {
        let mut guard = match self.in_flight.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        if !guard.insert(id.clone()) {
            return None;
        }
        Some(ProviderProbeFlightGuard {
            id: id.clone(),
            in_flight: Arc::clone(&self.in_flight),
        })
    }

    pub async fn acquire_permit(&self) -> Option<OwnedSemaphorePermit> {
        Arc::clone(&self.semaphore).acquire_owned().await.ok()
    }
}

pub struct ProviderProbeFlightGuard {
    id: ProviderInstanceId,
    in_flight: Arc<Mutex<HashSet<ProviderInstanceId>>>,
}

impl Drop for ProviderProbeFlightGuard {
    fn drop(&mut self) {
        let mut guard = match self.in_flight.lock() {
            Ok(guard) => guard,
            Err(poisoned) => poisoned.into_inner(),
        };
        let removed = guard.remove(&self.id);
        tracing::trace!(
            provider_instance_id = self.id.as_str(),
            removed,
            "released provider probe single-flight guard"
        );
    }
}
