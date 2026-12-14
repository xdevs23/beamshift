// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeMap;

use beamshift_contracts::ManagerRunStatusDto;

pub(super) const MIB: u64 = 1024 * 1024;
const MAX_SUB_PROGRESS_BPS: u16 = ManagerRunStatusDto::MAX_PROGRESS_BPS;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct ProgressCounts {
    pub(super) done: u64,
    pub(super) expected: u64,
    pub(super) running: u64,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct TransferCounts {
    pub(super) done: u64,
    pub(super) expected: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct ActiveBuild {
    pub(super) drv_name: String,
    pub(super) phase: Option<String>,
}

pub(super) struct ProgressSnapshot<'a> {
    pub(super) builds: ProgressCounts,
    pub(super) copies: ProgressCounts,
    pub(super) downloads: TransferCounts,
    pub(super) active_builds: &'a BTreeMap<u64, ActiveBuild>,
    pub(super) querying_paths_count: usize,
    pub(super) queries_completed: u64,
    pub(super) fetching_trees_count: usize,
    pub(super) fetches_completed: u64,
    pub(super) active_substitutes_count: usize,
    pub(super) saw_realise: bool,
}

pub(super) fn sum_progress_counts<'a>(
    items: impl Iterator<Item = &'a ProgressCounts>,
) -> ProgressCounts {
    items.fold(ProgressCounts::default(), |acc, item| ProgressCounts {
        done: acc.done.saturating_add(item.done),
        expected: acc.expected.saturating_add(item.expected),
        running: acc.running.saturating_add(item.running),
    })
}

pub(super) fn compute_progress_bps(snapshot: &ProgressSnapshot<'_>, previous_max: u16) -> u16 {
    let mut candidate: u16 = 0;

    if snapshot.fetching_trees_count > 0 || snapshot.fetches_completed > 0 {
        let step = u16::try_from(snapshot.fetches_completed.min(6)).unwrap_or(6);
        candidate = candidate.max(400 + step * 100);
    }
    if snapshot.querying_paths_count > 0 || snapshot.queries_completed > 0 {
        let step = u16::try_from(snapshot.queries_completed.min(16)).unwrap_or(16);
        candidate = candidate.max(800 + step * 50);
    }
    if snapshot.saw_realise {
        candidate = candidate.max(1_200);
    }
    if snapshot.active_substitutes_count > 0 {
        candidate = candidate.max(1_400);
    }

    let copy_bps = match (
        snapshot.copies.expected > 0,
        snapshot.downloads.expected > 0,
    ) {
        (true, true) => {
            let c = ratio_bps(snapshot.copies.done, snapshot.copies.expected);
            let d = ratio_bps(snapshot.downloads.done, snapshot.downloads.expected);
            Some(u64::midpoint(c, d))
        }
        (false, true) => Some(ratio_bps(
            snapshot.downloads.done,
            snapshot.downloads.expected,
        )),
        (true, false) => Some(ratio_bps(snapshot.copies.done, snapshot.copies.expected)),
        (false, false) => None,
    };

    let build_bps = if snapshot.builds.expected > 0 {
        let base = ratio_bps(snapshot.builds.done, snapshot.builds.expected);
        let active_credit_bps = snapshot
            .active_builds
            .values()
            .map(|build| build_phase_credit_bps(build.phase.as_deref()))
            .max()
            .unwrap_or(0);
        let remaining = snapshot
            .builds
            .expected
            .saturating_sub(snapshot.builds.done);
        let bonus = if remaining > 0 {
            u64::from(active_credit_bps) / snapshot.builds.expected
        } else {
            0
        };
        Some((base + bonus).min(u64::from(MAX_SUB_PROGRESS_BPS)))
    } else {
        None
    };

    let work_bps = match (copy_bps, build_bps) {
        (Some(copy), Some(build)) => Some((copy * 45 + build * 55) / 100),
        (None, Some(build)) => Some(build),
        (Some(copy), None) => Some(copy),
        (None, None) => None,
    };

    if let Some(work) = work_bps {
        let max_u64 = u64::from(MAX_SUB_PROGRESS_BPS);
        let scaled = 1_500_u64 + (work.min(max_u64) * 8_100) / max_u64;
        let scaled_u16 = u16::try_from(scaled).unwrap_or(9_600);
        candidate = candidate.max(scaled_u16);
    }

    previous_max.max(candidate.min(MAX_SUB_PROGRESS_BPS))
}

fn ratio_bps(done: u64, expected: u64) -> u64 {
    if expected == 0 {
        return 0;
    }
    let clamped = done.min(expected);
    let max_u128 = u128::from(MAX_SUB_PROGRESS_BPS);
    let scaled = (u128::from(clamped) * max_u128) / u128::from(expected);
    u64::try_from(scaled).unwrap_or(u64::from(MAX_SUB_PROGRESS_BPS))
}

fn build_phase_credit_bps(phase: Option<&str>) -> u16 {
    match phase {
        Some("unpackPhase") => 1_000,
        Some("patchPhase") => 1_500,
        Some("configurePhase") => 2_500,
        Some("buildPhase") => 4_500,
        Some("checkPhase") => 6_500,
        Some("installPhase") => 8_000,
        Some("fixupPhase") => 9_000,
        Some(other) if !other.is_empty() => 2_000,
        _ => 500,
    }
}
