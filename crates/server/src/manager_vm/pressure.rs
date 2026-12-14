// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::sync::Arc;

use tokio::sync::watch;
use tokio::task;
use tracing::info;

use crate::dashboard::HostMemorySample;

use super::ManagerVmPool;

#[derive(Default, Clone, Copy)]
pub(super) struct MemoryPressureMonitor {
    full_stall_total_micros: Option<u64>,
}

pub(super) enum HostMemoryPressure {
    AllTasksStalled {
        stalled_micros_since_last_check: u64,
        full_stall_avg10_percent: f64,
        available_bytes: Option<u64>,
    },
    AvailableExhausted,
}

impl fmt::Display for HostMemoryPressure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllTasksStalled {
                stalled_micros_since_last_check,
                full_stall_avg10_percent,
                available_bytes: Some(available_bytes),
            } => write!(
                formatter,
                "all tasks stalled on memory for {stalled_micros_since_last_check} µs since last check ({full_stall_avg10_percent}% avg10, {available_bytes} bytes available)"
            ),
            Self::AllTasksStalled {
                stalled_micros_since_last_check,
                full_stall_avg10_percent,
                available_bytes: None,
            } => write!(
                formatter,
                "all tasks stalled on memory for {stalled_micros_since_last_check} µs since last check ({full_stall_avg10_percent}% avg10)"
            ),
            Self::AvailableExhausted => {
                formatter.write_str("host reports 0 bytes of available memory")
            }
        }
    }
}

impl MemoryPressureMonitor {
    pub(super) fn reset(&mut self) {
        self.full_stall_total_micros = None;
    }

    pub(super) fn observe_sample(
        &mut self,
        sample: HostMemorySample,
    ) -> Option<HostMemoryPressure> {
        self.observe_full_stalls(sample)
            .or_else(|| observe_exhausted_memory(sample))
    }

    fn observe_full_stalls(&mut self, sample: HostMemorySample) -> Option<HostMemoryPressure> {
        let total_micros = sample.full_stall_total_micros?;
        let avg10_percent = sample.full_stall_avg10_percent?;
        let previous_total = self.full_stall_total_micros.replace(total_micros)?;
        let stalled_micros_since_last_check = total_micros.saturating_sub(previous_total);
        (stalled_micros_since_last_check > 0 && avg10_percent > 0.0).then_some(
            HostMemoryPressure::AllTasksStalled {
                stalled_micros_since_last_check,
                full_stall_avg10_percent: avg10_percent,
                available_bytes: sample.available_bytes,
            },
        )
    }
}

fn observe_exhausted_memory(sample: HostMemorySample) -> Option<HostMemoryPressure> {
    (sample.available_bytes == Some(0)).then_some(HostMemoryPressure::AvailableExhausted)
}

pub(super) fn spawn_pressure_evictor(
    pool: &Arc<ManagerVmPool>,
    mut samples: watch::Receiver<Option<HostMemorySample>>,
) -> task::JoinHandle<()> {
    let pool = Arc::clone(pool);
    tokio::spawn(async move {
        loop {
            tokio::select! {
                () = pool.shutdown.cancelled() => break,
                changed = samples.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
            }
            let Some(sample) = *samples.borrow_and_update() else {
                continue;
            };
            let Some(conv_id) = pool.oldest_idle_conversation().await else {
                pool.reset_pressure_monitor();
                continue;
            };
            if let Some(pressure) = pool.observe_memory_pressure(sample)
                && pool.evict_if_idle(conv_id).await
            {
                info!(
                    conversation_id = conv_id.as_i64(),
                    %pressure,
                    "evicting idle manager VM under host memory pressure"
                );
                pool.reset_pressure_monitor();
            }
        }
    })
}
