// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::sync::Arc;

use beamshift_core::ledger::ConversationId;
use beamshift_core::manager_session::VmId;
use beamshift_host_memory::read_process_tree_rss_bytes;
use beamshift_isolated_vm::vm_pid;
use tokio::sync::watch;
use tokio::task;
use tracing::{debug, info, warn};

use crate::dashboard::HostMemorySample;

use super::{IdleVmCandidate, ManagerVmPool};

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
    pub(super) const fn available_bytes(self) -> Option<u64> {
        self.available_bytes
    }

    #[must_use]
    pub(super) const fn needs_steady_state_candidate_rss(self) -> bool {
        match self.available_bytes {
            Some(bytes) if bytes > 0 => self.full_stall.is_some(),
            _ => false,
        }
    }

    #[must_use]
    pub(super) fn evaluate_steady_state(
        self,
        candidate_rss_bytes: Option<u64>,
    ) -> Option<HostMemoryPressure> {
        if self.available_bytes == Some(0) {
            return Some(HostMemoryPressure::AvailableExhausted);
        }
        let available_bytes = self.available_bytes?;
        let stall = self.full_stall?;
        let candidate_rss_bytes = candidate_rss_bytes?;
        let required_headroom_bytes = candidate_rss_bytes.saturating_add(self.observed_drop_bytes);
        (available_bytes <= required_headroom_bytes).then_some(
            HostMemoryPressure::AllTasksStalled {
                stalled_micros_since_last_check: stall.stalled_micros_since_last_check,
                full_stall_avg10_percent: stall.avg10_percent,
                available_bytes,
                required_headroom_bytes,
                candidate_rss_bytes,
                observed_drop_bytes: self.observed_drop_bytes,
            },
        )
    }
}

#[must_use]
pub(super) fn evaluate_before_cold_boot(
    available_bytes: Option<u64>,
    observed_drop_bytes: u64,
    candidate_rss_bytes: Option<u64>,
) -> Option<HostMemoryPressure> {
    if available_bytes == Some(0) {
        return Some(HostMemoryPressure::AvailableExhausted);
    }
    let available_bytes = available_bytes?;
    let candidate_rss_bytes = candidate_rss_bytes?;
    let required_headroom_bytes = candidate_rss_bytes.saturating_add(observed_drop_bytes);
    (available_bytes <= required_headroom_bytes).then_some(
        HostMemoryPressure::InsufficientHeadroomForColdBoot {
            available_bytes,
            required_headroom_bytes,
            candidate_rss_bytes,
            observed_drop_bytes,
        },
    )
}

#[derive(Default, Clone, Copy)]
pub(super) struct MemoryPressureMonitor {
    full_stall_total_micros: Option<u64>,
    previous_available_bytes: Option<u64>,
    last_observed_drop_bytes: u64,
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
    #[must_use]
    pub(super) const fn last_observed_drop_bytes(&self) -> u64 {
        self.last_observed_drop_bytes
    }

    pub(super) fn record_sample(&mut self, sample: HostMemorySample) -> ObservedMemoryTick {
        let full_stall = self.observe_full_stall_delta(sample);
        let previous_available_bytes = self.previous_available_bytes;
        self.previous_available_bytes = sample.available_bytes;
        let observed_drop_bytes = sample.available_bytes.map_or(0, |available_bytes| {
            previous_available_bytes.map_or(0, |prev| prev.saturating_sub(available_bytes))
        });
        self.last_observed_drop_bytes = observed_drop_bytes;
        ObservedMemoryTick {
            available_bytes: sample.available_bytes,
            observed_drop_bytes,
            full_stall,
        }
    }

    pub(super) const fn record_eviction(&mut self, sample: HostMemorySample) {
        self.full_stall_total_micros = sample.full_stall_total_micros;
        self.previous_available_bytes = sample.available_bytes;
        self.last_observed_drop_bytes = 0;
    }

    fn observe_full_stall_delta(
        &mut self,
        sample: HostMemorySample,
    ) -> Option<FullMemoryStallDelta> {
        let Some(total_micros) = sample.full_stall_total_micros else {
            self.full_stall_total_micros = None;
            return None;
        };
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct EvictionCandidateWithRss {
    pub(super) conv_id: ConversationId,
    pub(super) rss_bytes: u64,
}

#[must_use]
pub(super) fn read_vm_rss_bytes(vm_id: &str) -> Option<u64> {
    let pid = vm_pid(vm_id)?;
    read_process_tree_rss_bytes(pid)
}

pub(super) fn select_oldest_candidate_with_rss(
    candidates: &[IdleVmCandidate],
    mut read_rss: impl FnMut(&str) -> Option<u64>,
) -> Option<EvictionCandidateWithRss> {
    for candidate in candidates {
        let Some(vm_id) = candidate.vm_id.as_ref().map(VmId::as_str) else {
            debug!(
                conversation_id = candidate.conv_id.as_i64(),
                "skipping idle manager VM without discovered VM id during RSS lookup"
            );
            continue;
        };
        if let Some(rss_bytes) = read_rss(vm_id) {
            return Some(EvictionCandidateWithRss {
                conv_id: candidate.conv_id,
                rss_bytes,
            });
        }
        warn!(
            conversation_id = candidate.conv_id.as_i64(),
            %vm_id,
            "could not read live RSS for idle manager VM; trying next candidate"
        );
    }
    None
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
            pool.sweep_dead_adopted_vms().await;
            let Some(sample) = *samples.borrow_and_update() else {
                continue;
            };
            let tick = pool.record_memory_sample(sample);
            let candidates = pool.idle_candidates_oldest_first(None).await;
            let Some(oldest_conv_id) = candidates.first().map(|candidate| candidate.conv_id) else {
                continue;
            };
            if tick.available_bytes().is_none() {
                warn!(
                    idle_candidates = candidates.len(),
                    "host available memory is unreadable; skipping steady-state eviction check"
                );
                continue;
            }
            let (target_conv_id, candidate_rss_bytes) = if tick.needs_steady_state_candidate_rss() {
                if let Some(selected) = resolve_oldest_candidate_with_rss(candidates).await {
                    (selected.conv_id, Some(selected.rss_bytes))
                } else {
                    warn!(
                        conversation_id = oldest_conv_id.as_i64(),
                        "no idle manager VM has readable live RSS; skipping steady-state pressure eviction"
                    );
                    continue;
                }
            } else {
                (oldest_conv_id, None)
            };
            if let Some(pressure) = tick.evaluate_steady_state(candidate_rss_bytes)
                && pool.evict_if_idle(target_conv_id).await
            {
                info!(
                    conversation_id = target_conv_id.as_i64(),
                    %pressure,
                    "evicting idle manager VM under host memory pressure"
                );
                pool.record_pressure_eviction(sample);
            }
        }
    })
}

async fn resolve_oldest_candidate_with_rss(
    candidates: Vec<IdleVmCandidate>,
) -> Option<EvictionCandidateWithRss> {
    match task::spawn_blocking(move || {
        select_oldest_candidate_with_rss(&candidates, read_vm_rss_bytes)
    })
    .await
    {
        Ok(selected) => selected,
        Err(err) => {
            warn!(%err, "manager VM RSS lookup task ended abnormally");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use beamshift_core::ledger::ConversationId;
    use beamshift_core::manager_session::VmId;

    use crate::dashboard::HostMemorySample;

    use super::{
        EvictionCandidateWithRss, HostMemoryPressure, IdleVmCandidate, MemoryPressureMonitor,
        evaluate_before_cold_boot, select_oldest_candidate_with_rss,
    };

    const KIB: u64 = 1024;
    const MIB: u64 = 1024 * KIB;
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
        assert_eq!(baseline.evaluate_steady_state(Some(vm_rss)), None);

        let blip = monitor.record_sample(sample(Some(ample_after), Some(1_050), Some(0.01)));
        assert!(blip.needs_steady_state_candidate_rss());
        assert_eq!(blip.evaluate_steady_state(Some(vm_rss)), None);
        assert_eq!(
            evaluate_before_cold_boot(
                Some(ample_after),
                monitor.last_observed_drop_bytes(),
                Some(vm_rss),
            ),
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
        assert_eq!(baseline.evaluate_steady_state(Some(vm_rss)), None);

        let at_headroom =
            monitor.record_sample(sample(Some(required_headroom), Some(5_400), Some(0.25)));
        assert!(at_headroom.needs_steady_state_candidate_rss());
        assert_eq!(
            at_headroom.evaluate_steady_state(Some(vm_rss)),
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
    fn steady_state_small_drop_without_psi_stall_does_not_evict() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let baseline = monitor.record_sample(sample(Some(1400 * MIB), Some(1_000), Some(0.0)));
        assert!(!baseline.needs_steady_state_candidate_rss());
        assert_eq!(baseline.evaluate_steady_state(Some(vm_rss)), None);

        let jitter =
            monitor.record_sample(sample(Some(1400 * MIB - 4 * KIB), Some(1_000), Some(0.0)));
        assert!(!jitter.needs_steady_state_candidate_rss());
        assert_eq!(jitter.evaluate_steady_state(Some(vm_rss)), None);
        assert_eq!(monitor.last_observed_drop_bytes(), 4 * KIB);
    }

    #[test]
    fn tight_ram_flat_without_psi_does_not_evict_in_steady_state() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let baseline = monitor.record_sample(sample(Some(1200 * MIB), Some(1_000), Some(0.0)));
        assert_eq!(baseline.evaluate_steady_state(Some(vm_rss)), None);

        let flat = monitor.record_sample(sample(Some(1200 * MIB), Some(1_000), Some(0.0)));
        assert!(!flat.needs_steady_state_candidate_rss());
        assert_eq!(flat.evaluate_steady_state(Some(vm_rss)), None);
    }

    #[test]
    fn tight_ram_before_cold_boot_evicts_without_psi_stall() {
        let vm_rss = 1536 * MIB;

        assert_eq!(
            evaluate_before_cold_boot(Some(1500 * MIB), 0, Some(vm_rss)),
            Some(HostMemoryPressure::InsufficientHeadroomForColdBoot {
                available_bytes: 1500 * MIB,
                required_headroom_bytes: vm_rss,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: 0,
            })
        );

        let drop_bytes = 2 * GIB - 1700 * MIB;
        assert_eq!(
            evaluate_before_cold_boot(Some(1700 * MIB), drop_bytes, Some(vm_rss)),
            Some(HostMemoryPressure::InsufficientHeadroomForColdBoot {
                available_bytes: 1700 * MIB,
                required_headroom_bytes: vm_rss + drop_bytes,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: drop_bytes,
            })
        );
    }

    #[test]
    fn cold_boot_check_does_not_consume_or_corrupt_steady_state_baselines() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let initial = monitor.record_sample(sample(Some(3 * GIB), Some(1_000), Some(0.0)));
        assert_eq!(initial.evaluate_steady_state(Some(vm_rss)), None);

        let drop_tick = monitor.record_sample(sample(Some(2 * GIB), Some(1_000), Some(0.0)));
        assert!(!drop_tick.needs_steady_state_candidate_rss());
        assert_eq!(monitor.last_observed_drop_bytes(), GIB);

        let cold_boot_decision = evaluate_before_cold_boot(
            Some(1800 * MIB),
            monitor.last_observed_drop_bytes(),
            Some(vm_rss),
        );
        assert_eq!(
            cold_boot_decision,
            Some(HostMemoryPressure::InsufficientHeadroomForColdBoot {
                available_bytes: 1800 * MIB,
                required_headroom_bytes: vm_rss + GIB,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: GIB,
            })
        );

        let next_steady = monitor.record_sample(sample(Some(1700 * MIB), Some(1_500), Some(0.4)));
        let expected_drop = 2 * GIB - 1700 * MIB;
        assert!(next_steady.needs_steady_state_candidate_rss());
        assert_eq!(
            next_steady.evaluate_steady_state(Some(vm_rss)),
            Some(HostMemoryPressure::AllTasksStalled {
                stalled_micros_since_last_check: 500,
                full_stall_avg10_percent: 0.4,
                available_bytes: 1700 * MIB,
                required_headroom_bytes: vm_rss + expected_drop,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: expected_drop,
            })
        );
    }

    #[test]
    fn consecutive_ticks_after_eviction_can_evict_second_vm_immediately() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let tick0 = sample(Some(2000 * MIB), Some(1_000), Some(0.0));
        let observed0 = monitor.record_sample(tick0);
        assert_eq!(observed0.evaluate_steady_state(Some(vm_rss)), None);

        let tick1 = sample(Some(1700 * MIB), Some(1_500), Some(0.5));
        let observed1 = monitor.record_sample(tick1);
        assert_eq!(
            observed1.evaluate_steady_state(Some(vm_rss)),
            Some(HostMemoryPressure::AllTasksStalled {
                stalled_micros_since_last_check: 500,
                full_stall_avg10_percent: 0.5,
                available_bytes: 1700 * MIB,
                required_headroom_bytes: vm_rss + 300 * MIB,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: 300 * MIB,
            })
        );
        monitor.record_eviction(tick1);
        assert_eq!(monitor.last_observed_drop_bytes(), 0);

        let tick2 = sample(Some(1400 * MIB), Some(2_100), Some(0.8));
        let observed2 = monitor.record_sample(tick2);
        assert!(observed2.needs_steady_state_candidate_rss());
        assert_eq!(
            observed2.evaluate_steady_state(Some(vm_rss)),
            Some(HostMemoryPressure::AllTasksStalled {
                stalled_micros_since_last_check: 600,
                full_stall_avg10_percent: 0.8,
                available_bytes: 1400 * MIB,
                required_headroom_bytes: vm_rss + 300 * MIB,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: 300 * MIB,
            })
        );
        monitor.record_eviction(tick2);

        let tick3_no_new_stall = sample(Some(1200 * MIB), Some(2_100), Some(0.4));
        let observed3 = monitor.record_sample(tick3_no_new_stall);
        assert!(!observed3.needs_steady_state_candidate_rss());
        assert_eq!(observed3.evaluate_steady_state(Some(vm_rss)), None);
    }

    #[test]
    fn exhausted_memory_always_evicts_even_without_candidate_rss_or_psi() {
        let mut monitor = MemoryPressureMonitor::default();
        let tick = monitor.record_sample(sample(Some(0), None, None));
        assert!(!tick.needs_steady_state_candidate_rss());
        assert_eq!(
            tick.evaluate_steady_state(None),
            Some(HostMemoryPressure::AvailableExhausted)
        );
        assert_eq!(
            evaluate_before_cold_boot(Some(0), 0, None),
            Some(HostMemoryPressure::AvailableExhausted)
        );
    }

    #[test]
    fn steady_state_ram_just_above_headroom_does_not_evict() {
        let mut monitor = MemoryPressureMonitor::default();
        let vm_rss = 1536 * MIB;

        let baseline = monitor.record_sample(sample(Some(vm_rss + 1), Some(1_000), Some(0.0)));
        assert_eq!(baseline.evaluate_steady_state(Some(vm_rss)), None);

        let stall_one_byte_above =
            monitor.record_sample(sample(Some(vm_rss + 1), Some(1_500), Some(1.0)));
        assert!(stall_one_byte_above.needs_steady_state_candidate_rss());
        assert_eq!(
            stall_one_byte_above.evaluate_steady_state(Some(vm_rss)),
            None
        );
    }

    #[test]
    fn before_cold_boot_ram_just_above_headroom_does_not_evict_and_at_headroom_evicts() {
        let vm_rss = 1536 * MIB;
        let drop_bytes = 256 * MIB;
        let required_headroom = vm_rss + drop_bytes;

        assert_eq!(
            evaluate_before_cold_boot(Some(required_headroom + 1), drop_bytes, Some(vm_rss)),
            None
        );
        assert_eq!(
            evaluate_before_cold_boot(Some(required_headroom), drop_bytes, Some(vm_rss)),
            Some(HostMemoryPressure::InsufficientHeadroomForColdBoot {
                available_bytes: required_headroom,
                required_headroom_bytes: required_headroom,
                candidate_rss_bytes: vm_rss,
                observed_drop_bytes: drop_bytes,
            })
        );
    }

    #[test]
    fn missing_candidate_rss_or_available_bytes_does_not_evict_on_psi_blip() {
        let mut monitor = MemoryPressureMonitor::default();
        let baseline = monitor.record_sample(sample(Some(10 * GIB), Some(1_000), Some(0.0)));
        assert_eq!(baseline.evaluate_steady_state(None), None);

        let missing_rss = monitor.record_sample(sample(Some(GIB), Some(2_000), Some(0.5)));
        assert_eq!(missing_rss.evaluate_steady_state(None), None);
        assert_eq!(evaluate_before_cold_boot(Some(GIB), 0, None), None);

        let missing_avail = monitor.record_sample(sample(None, Some(3_000), Some(0.5)));
        assert!(!missing_avail.needs_steady_state_candidate_rss());
        assert_eq!(missing_avail.evaluate_steady_state(Some(1536 * MIB)), None);
        assert_eq!(evaluate_before_cold_boot(None, 0, Some(1536 * MIB)), None);
    }

    #[test]
    fn candidate_selection_skips_missing_vm_id_and_unreadable_rss()
    -> Result<(), beamshift_core::manager_session::VmIdError> {
        let candidates = vec![
            IdleVmCandidate {
                conv_id: ConversationId::new(1),
                vm_id: None,
            },
            IdleVmCandidate {
                conv_id: ConversationId::new(2),
                vm_id: Some(VmId::parse("vm-dead")?),
            },
            IdleVmCandidate {
                conv_id: ConversationId::new(3),
                vm_id: Some(VmId::parse("vm-live-oldest")?),
            },
            IdleVmCandidate {
                conv_id: ConversationId::new(4),
                vm_id: Some(VmId::parse("vm-live-newer")?),
            },
        ];

        let mut probed = Vec::new();
        let selected = select_oldest_candidate_with_rss(&candidates, |vm_id| {
            probed.push(vm_id.to_owned());
            match vm_id {
                "vm-live-oldest" => Some(1536 * MIB),
                "vm-live-newer" => Some(2048 * MIB),
                _ => None,
            }
        });

        assert_eq!(
            selected,
            Some(EvictionCandidateWithRss {
                conv_id: ConversationId::new(3),
                rss_bytes: 1536 * MIB,
            })
        );
        assert_eq!(
            probed,
            vec![String::from("vm-dead"), String::from("vm-live-oldest")]
        );

        let unreadable_only = vec![
            IdleVmCandidate {
                conv_id: ConversationId::new(10),
                vm_id: None,
            },
            IdleVmCandidate {
                conv_id: ConversationId::new(11),
                vm_id: Some(VmId::parse("vm-dead")?),
            },
        ];
        assert_eq!(
            select_oldest_candidate_with_rss(&unreadable_only, |_| None),
            None
        );
        Ok(())
    }
}
