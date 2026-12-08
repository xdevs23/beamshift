// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_host_memory::{HostMemory, read_meminfo};
use tracing::debug;

// Product choice: the host counts as under pressure below 15 % or about 1.5 GiB of available memory.
const LOW_AVAILABLE_PERCENT: u64 = 15;
const LOW_AVAILABLE_KIB: u64 = 1_536_000;

pub(crate) fn is_high_pressure() -> bool {
    match read_meminfo() {
        Ok(memory) => is_low_available(memory),
        Err(error) => {
            debug!(%error, "host memory information unavailable");
            false
        }
    }
}

fn is_low_available(memory: HostMemory) -> bool {
    memory.available_kib() < LOW_AVAILABLE_KIB
        || memory.available_kib().saturating_mul(100)
            < memory.total_kib().saturating_mul(LOW_AVAILABLE_PERCENT)
}
