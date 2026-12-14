// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::sync::Arc;

use beamshift_core::manager_session::VmId;
use beamshift_host_memory::read_process_tree_rss_bytes;
use beamshift_isolated_vm::vm_pid;
use tokio::sync::watch;
use tokio::task;
use tracing::{info, warn};

use crate::dashboard::HostMemorySample;

use super::ManagerVmPool;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum EvictionContext {
    SteadyState,
    BeforeColdBoot,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct FullMemoryStallDelta {
    stalled_micros_since_last_check: u64,
    avg10_percent: f64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct ObservedMemoryTick {
    available_bytes: Option<u64>,
    observed_drop_bytes: u64,
    full_stall: Option<FullMemoryStallDelta>,
}

impl ObservedMemoryTick {
    #[must_use]
    pub(super) const fn needs_steady_state_candidate_rss(self) -> bool {
        match self.available_bytes {
            Some(bytes) if bytes > 0 => self.full_stall.is_some() || self.observed_drop_bytes > 0,
            _ => false,
        }
    }

    #[must_use]
    pub(super) fn evaluate(
        self,
        context: EvictionContext,
        candidate_rss_bytes: Option<u64>,
    ) -> Option<HostMemoryPressure> {
        if self.available_bytes == Some(0) {
            return Some(HostMemoryPressure::AvailableExhausted);
        }
        let available_bytes = self.available_bytes?;
        let candidate_rss_bytes = candidate_rss_bytes?;
        let required_headroom_bytes = candidate_rss_bytes.saturating_add(self.observed_drop_bytes);
        if available_bytes > required_headroom_bytes {
            return None;
        }
        match context {
            EvictionContext::BeforeColdBoot => {
                Some(HostMemoryPressure::InsufficientHeadroomForColdBoot {
                    available_bytes,
                    required_headroom_bytes,
                    candidate_rss_bytes,
                    observed_drop_bytes: self.observed_drop_bytes,
                })
            }
            EvictionContext::SteadyState => {
                if let Some(stall) = self.full_stall {
                    Some(HostMemoryPressure::AllTasksStalled {
                        stalled_micros_since_last_check: stall.stalled_micros_since_last_check,
                        full_stall_avg10_percent: stall.avg10_percent,
                        available_bytes,
                        required_headroom_bytes,
                        candidate_rss_bytes,
                        observed_drop_bytes: self.observed_drop_bytes,
                    })
                } else if available_bytes < candidate_rss_bytes && self.observed_drop_bytes > 0 {
                    Some(HostMemoryPressure::AvailableDroppingBelowVmFootprint {
                        available_bytes,
                        candidate_rss_bytes,
                        observed_drop_bytes: self.observed_drop_bytes,
                    })
                } else {
                    None
                }
            }
        }
    }
}

#[derive(Default, Clone, Copy)]
pub(super) struct MemoryPressureMonitor {
    full_stall_total_micros: Option<u64>,
    previous_available_bytes: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum HostMemoryPressure {
    AllTasksStalled {
        stalled_micros_since_last_check: u64,
        full_stall_avg10_percent: f64,
        available_bytes: u64,
        required_headroom_bytes: u64,
        candidate_rss_bytes: u64,
        observed_drop_bytes: u64,
    },
    AvailableDroppingBelowVmFootprint {
        available_bytes: u64,
        candidate_rss_bytes: u64,
        observed_drop_bytes: u64,
    },
    InsufficientHeadroomForColdBoot {
        available_bytes: u64,
        required_headroom_bytes: u64,
        candidate_rss_bytes: u64,
        observed_drop_bytes: u64,
    },
    AvailableExhausted,
}

impl fmt::Display for HostMemoryPressure {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AllTasksStalled {
                stalled_micros_since_last_check,
                full_stall_avg10_percent,
                available_bytes,
                required_headroom_bytes,
                candidate_rss_bytes,
                observed_drop_bytes,
            } => write!(
                formatter,
                "all tasks stalled on memory for {stalled_micros_since_last_check} µs since last check ({full_stall_avg10_percent}% avg10, {available_bytes} bytes available <= {required_headroom_bytes} bytes headroom from {candidate_rss_bytes} bytes VM RSS + {observed_drop_bytes} bytes drop)"
            ),
            Self::AvailableDroppingBelowVmFootprint {
                available_bytes,
                candidate_rss_bytes,
                observed_drop_bytes,
            } => write!(
                formatter,
                "{available_bytes} bytes of host memory available, below {candidate_rss_bytes} bytes VM RSS after dropping {observed_drop_bytes} bytes"
            ),
            Self::InsufficientHeadroomForColdBoot {
                available_bytes,
                required_headroom_bytes,
                candidate_rss_bytes,
                observed_drop_bytes,
            } => write!(
                formatter,
                "{available_bytes} bytes of host memory available <= {required_headroom_bytes} bytes cold-boot headroom ({candidate_rss_bytes} bytes VM RSS + {observed_drop_bytes} bytes drop)"
            ),
            Self::AvailableExhausted => {
                formatter.write_str("host reports 0 bytes of available memory")
            }
        }
    }
}

impl MemoryPressureMonitor {
    pub(super) const fn reset(&mut self) {
        self.full_stall_total_micros = None;
        self.previous_available_bytes = None;
    }

    pub(super) fn record_sample(&mut self, sample: HostMemorySample) -> ObservedMemoryTick {
        let full_stall = self.observe_full_stall_delta(sample);
        let previous_available_bytes = self.previous_available_bytes;
        self.previous_available_bytes = sample.available_bytes;
        let observed_drop_bytes = sample.available_bytes.map_or(0, |available_bytes| {
            previous_available_bytes.map_or(0, |prev| prev.saturating_sub(available_bytes))
        });
        ObservedMemoryTick {
            available_bytes: sample.available_bytes,
            observed_drop_bytes,
            full_stall,
        }
    }

    fn observe_full_stall_delta(
        &mut self,
        sample: HostMemorySample,
    ) -> Option<FullMemoryStallDelta> {
        let total_micros = sample.full_stall_total_micros?;
        let previous_total = self.full_stall_total_micros.replace(total_micros)?;
        let avg10_percent = sample.full_stall_avg10_percent?;
        let stalled_micros_since_last_check = total_micros.saturating_sub(previous_total);
        (stalled_micros_since_last_check > 0 && avg10_percent > 0.0).then_some(
            FullMemoryStallDelta {
                stalled_micros_since_last_check,
                avg10_percent,
            },
        )
    }
}

#[must_use]
pub(super) fn read_vm_rss_bytes(vm_id: &str) -> Option<u64> {
    let pid = vm_pid(vm_id)?;
    read_process_tree_rss_bytes(pid)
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
            let Some(candidate) = pool.oldest_idle_candidate().await else {
                pool.reset_pressure_monitor();
                continue;
            };
            let tick = pool.record_memory_sample(sample);
            let candidate_rss_bytes = if tick.needs_steady_state_candidate_rss() {
                resolve_candidate_rss_bytes(candidate.vm_id.as_ref()).await
            } else {
                None
            };
            if let Some(pressure) = tick.evaluate(EvictionContext::SteadyState, candidate_rss_bytes)
                && pool.evict_if_idle(candidate.conv_id).await
            {
                info!(
                    conversation_id = candidate.conv_id.as_i64(),
                    %pressure,
                    "evicting idle manager VM under host memory pressure"
                );
                pool.reset_pressure_monitor();
            }
        }
    })
}

async fn resolve_candidate_rss_bytes(vm_id: Option<&VmId>) -> Option<u64> {
    let vm_id = vm_id?.as_str().to_owned();
    match task::spawn_blocking(move || read_vm_rss_bytes(&vm_id)).await {
        Ok(rss) => rss,
        Err(err) => {
            warn!(%err, "manager VM RSS lookup task ended abnormally");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::dashboard::HostMemorySample;

    use super::{EvictionContext, HostMemoryPressure, MemoryPressureMonitor};

    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;

    fn sample(
        available_bytes: Option<u64>,
        full_stall_total_micros: Option<u64>,
        full_stall_avg10_percent: Option<f64>,
    ) -> HostMemorySample {
        HostMemorySample {
            available_bytes,
            full_stall_total_micros,
            full_stall_avg10_percent,
        }
    }

    #[test]
    fn microsecond_psi_blip_with_ample_ram_does_not_evict() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;
        let ample_before = 35 * GIB + 300 * MIB;
        let ample_after = 35 * GIB + 200 * MIB;

        let baseline = monitor.record_sample(sample(Some(ample_before), Some(1_000), Some(0.0)));
        assert!(!baseline.needs_steady_state_candidate_rss());
        assert_eq!(
            baseline.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );

        let blip = monitor.record_sample(sample(Some(ample_after), Some(1_050), Some(0.01)));
        assert!(blip.needs_steady_state_candidate_rss());
        assert_eq!(
            blip.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );
        assert_eq!(
            blip.evaluate(EvictionContext::BeforeColdBoot, Some(vm_rss)),
            None
        );
    }

    #[test]
    fn tight_ram_with_full_psi_stall_evicts_in_steady_state() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;
        let drop_bytes = 256 * MIB;
        let required_headroom = vm_rss + drop_bytes;

        let baseline = monitor.record_sample(sample(
            Some(required_headroom + drop_bytes),
            Some(5_000),
            Some(0.0),
        ));
        assert_eq!(
            baseline.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );

        let at_headroom =
            monitor.record_sample(sample(Some(required_headroom), Some(5_400), Some(0.25)));
        assert!(at_headroom.needs_steady_state_candidate_rss());
        assert_eq!(
            at_headroom.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            Some(HostMemoryPressure::AllTasksStalled {
                stalled_micros_since_last_check: 400,
                full_stall_avg10_percent: 0.25,
                available_bytes: required_headroom,
                required_headroom_bytes: required_headroom,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: drop_bytes,
            })
        );
    }

    #[test]
    fn tight_ram_actively_dropping_below_vm_footprint_evicts_without_psi() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let baseline = monitor.record_sample(sample(Some(2 * GIB), Some(1_000), Some(0.0)));
        assert_eq!(
            baseline.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );

        let dropping = monitor.record_sample(sample(Some(1400 * MIB), Some(1_000), Some(0.0)));
        assert!(dropping.needs_steady_state_candidate_rss());
        assert_eq!(
            dropping.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            Some(HostMemoryPressure::AvailableDroppingBelowVmFootprint {
                available_bytes: 1400 * MIB,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: 2 * GIB - 1400 * MIB,
            })
        );
    }

    #[test]
    fn tight_ram_flat_without_psi_does_not_evict_in_steady_state() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let baseline = monitor.record_sample(sample(Some(1200 * MIB), Some(1_000), Some(0.0)));
        assert_eq!(
            baseline.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );

        let flat = monitor.record_sample(sample(Some(1200 * MIB), Some(1_000), Some(0.0)));
        assert!(!flat.needs_steady_state_candidate_rss());
        assert_eq!(
            flat.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );
    }

    #[test]
    fn tight_ram_before_cold_boot_evicts_without_psi_stall() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let first = monitor.record_sample(sample(Some(1500 * MIB), Some(1_000), Some(0.0)));
        assert_eq!(
            first.evaluate(EvictionContext::BeforeColdBoot, Some(vm_rss)),
            Some(HostMemoryPressure::InsufficientHeadroomForColdBoot {
                available_bytes: 1500 * MIB,
                required_headroom_bytes: vm_rss,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: 0,
            })
        );

        monitor.reset();
        let high = monitor.record_sample(sample(Some(2 * GIB), Some(1_000), Some(0.0)));
        assert_eq!(
            high.evaluate(EvictionContext::BeforeColdBoot, Some(vm_rss)),
            None
        );

        let dropping_into_margin =
            monitor.record_sample(sample(Some(1700 * MIB), Some(1_000), Some(0.0)));
        let drop_bytes = 2 * GIB - 1700 * MIB;
        assert_eq!(
            dropping_into_margin.evaluate(EvictionContext::BeforeColdBoot, Some(vm_rss)),
            Some(HostMemoryPressure::InsufficientHeadroomForColdBoot {
                available_bytes: 1700 * MIB,
                required_headroom_bytes: vm_rss + drop_bytes,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: drop_bytes,
            })
        );
    }

    #[test]
    fn exhausted_memory_always_evicts_even_without_candidate_rss_or_psi() {
        let mut monitor = MemoryPressureMonitor::default();
        let tick = monitor.record_sample(sample(Some(0), None, None));
        assert!(!tick.needs_steady_state_candidate_rss());
        assert_eq!(
            tick.evaluate(EvictionContext::SteadyState, None),
            Some(HostMemoryPressure::AvailableExhausted)
        );
        assert_eq!(
            tick.evaluate(EvictionContext::BeforeColdBoot, None),
            Some(HostMemoryPressure::AvailableExhausted)
        );
    }

    #[test]
    fn reset_clears_both_psi_and_available_memory_baselines() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let initial = monitor.record_sample(sample(Some(2 * GIB), Some(1_000), Some(0.0)));
        assert_eq!(
            initial.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );

        monitor.reset();

        let after_reset = monitor.record_sample(sample(Some(1200 * MIB), Some(9_000), Some(2.5)));
        assert!(!after_reset.needs_steady_state_candidate_rss());
        assert_eq!(
            after_reset.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );
    }

    #[test]
    fn steady_ram_just_above_headroom_does_not_evict() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let baseline = monitor.record_sample(sample(Some(3 * GIB), Some(1_000), Some(0.0)));
        assert_eq!(
            baseline.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );

        let tick = monitor.record_sample(sample(Some(3 * GIB), Some(1_200), Some(0.05)));
        assert_eq!(
            tick.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );
        assert_eq!(
            tick.evaluate(EvictionContext::BeforeColdBoot, Some(vm_rss)),
            None
        );

        let one_byte_above =
            monitor.record_sample(sample(Some(vm_rss + 1), Some(1_200), Some(0.0)));
        let drop_bytes = 3 * GIB - (vm_rss + 1);
        assert_eq!(
            one_byte_above.evaluate(EvictionContext::BeforeColdBoot, Some(vm_rss)),
            Some(HostMemoryPressure::InsufficientHeadroomForColdBoot {
                available_bytes: vm_rss + 1,
                required_headroom_bytes: vm_rss + drop_bytes,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: drop_bytes,
            })
        );

        monitor.reset();
        let steady_one_byte_above =
            monitor.record_sample(sample(Some(vm_rss + 1), Some(1_000), Some(0.0)));
        assert_eq!(
            steady_one_byte_above.evaluate(EvictionContext::BeforeColdBoot, Some(vm_rss)),
            None
        );
        let stall_one_byte_above =
            monitor.record_sample(sample(Some(vm_rss + 1), Some(1_500), Some(1.0)));
        assert_eq!(
            stall_one_byte_above.evaluate(EvictionContext::SteadyState, Some(vm_rss)),
            None
        );
    }

    #[test]
    fn missing_candidate_rss_or_available_bytes_does_not_evict_on_psi_blip() {
        let mut monitor = MemoryPressureMonitor::default();
        let baseline = monitor.record_sample(sample(Some(10 * GIB), Some(1_000), Some(0.0)));
        assert_eq!(baseline.evaluate(EvictionContext::SteadyState, None), None);

        let missing_rss = monitor.record_sample(sample(Some(GIB), Some(2_000), Some(0.5)));
        assert_eq!(
            missing_rss.evaluate(EvictionContext::SteadyState, None),
            None
        );
        assert_eq!(
            missing_rss.evaluate(EvictionContext::BeforeColdBoot, None),
            None
        );

        let missing_avail = monitor.record_sample(sample(None, Some(3_000), Some(0.5)));
        assert!(!missing_avail.needs_steady_state_candidate_rss());
        assert_eq!(
            missing_avail.evaluate(EvictionContext::SteadyState, Some(1536 * MIB)),
            None
        );
        assert_eq!(
            missing_avail.evaluate(EvictionContext::BeforeColdBoot, Some(1536 * MIB)),
            None
        );
    }
}
