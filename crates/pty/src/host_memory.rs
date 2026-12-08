// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;

use beamshift_host_memory::{read_full_memory_stall, read_meminfo};
use tracing::debug;

pub(crate) enum HostMemoryPressure {
    AllTasksStalled {
        stalled_micros_since_last_check: u64,
        full_stall_avg10_percent: f64,
    },
    AvailableBelowScrollbackGrowth {
        available_bytes: u64,
        growth_bytes: u64,
    },
}

impl fmt::Display for HostMemoryPressure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllTasksStalled {
                stalled_micros_since_last_check,
                full_stall_avg10_percent,
            } => write!(
                formatter,
                "all tasks stalled on memory for {stalled_micros_since_last_check} µs since the last check, {full_stall_avg10_percent}% over the last 10 s"
            ),
            Self::AvailableBelowScrollbackGrowth {
                available_bytes,
                growth_bytes,
            } => write!(
                formatter,
                "{available_bytes} bytes of host memory available, below the {growth_bytes} bytes the last scrollback growth took"
            ),
        }
    }
}

#[derive(Default)]
pub(crate) struct HostMemoryMonitor {
    full_stall_total_micros: Option<u64>,
}

impl HostMemoryMonitor {
    pub(crate) fn observe(&mut self, growth_bytes: usize) -> Option<HostMemoryPressure> {
        self.observe_full_stalls()
            .or_else(|| observe_available_below(growth_bytes))
    }

    fn observe_full_stalls(&mut self) -> Option<HostMemoryPressure> {
        let stall = match read_full_memory_stall() {
            Ok(stall) => stall,
            Err(error) => {
                debug!(%error, "host memory stall information unavailable");
                return None;
            }
        };
        let previous_total = self.full_stall_total_micros.replace(stall.total_micros())?;
        let stalled_micros_since_last_check = stall.total_micros().saturating_sub(previous_total);
        (stalled_micros_since_last_check > 0 && stall.avg10_percent() > 0.0).then_some(
            HostMemoryPressure::AllTasksStalled {
                stalled_micros_since_last_check,
                full_stall_avg10_percent: stall.avg10_percent(),
            },
        )
    }
}

fn observe_available_below(growth_bytes: usize) -> Option<HostMemoryPressure> {
    let available_bytes = match read_meminfo() {
        Ok(memory) => memory.available_bytes(),
        Err(error) => {
            debug!(%error, "host memory information unavailable");
            return None;
        }
    };
    let growth_bytes = u64::try_from(growth_bytes).unwrap_or(u64::MAX);
    (available_bytes < growth_bytes).then_some(HostMemoryPressure::AvailableBelowScrollbackGrowth {
        available_bytes,
        growth_bytes,
    })
}
