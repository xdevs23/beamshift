// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::{HarnessId, ManagerNixProgressDto, ManagerRunStage, ManagerRunStatusDto};

const KIB: u64 = 1024;
const MIB: u64 = 1024 * 1024;
const GIB: u64 = 1024 * 1024 * 1024;

#[must_use]
pub fn format_stage_label<F>(status: Option<&ManagerRunStatusDto>, harness_name: F) -> String
where
    F: Fn(&HarnessId) -> String,
{
    let Some(status) = status else {
        return String::from("Working\u{2026}");
    };
    match status.stage {
        ManagerRunStage::Preparing => String::from("Preparing session\u{2026}"),
        ManagerRunStage::BuildingVm => String::from("Building virtual machine\u{2026}"),
        ManagerRunStage::LaunchingVm => String::from("Launching virtual machine\u{2026}"),
        ManagerRunStage::WaitingForAgent => String::from("Waiting for agent\u{2026}"),
        ManagerRunStage::ResumingHarness => match status.harness.as_ref() {
            Some(harness) => format!("Resuming {}\u{2026}", harness_name(harness)),
            None => String::from("Resuming session\u{2026}"),
        },
        ManagerRunStage::CompactingHistory => String::from("Compacting conversation\u{2026}"),
        ManagerRunStage::StartingHarness => match status.harness.as_ref() {
            Some(harness) => format!("Starting {}\u{2026}", harness_name(harness)),
            None => String::from("Starting harness\u{2026}"),
        },
        ManagerRunStage::Working | ManagerRunStage::Unknown => String::from("Working\u{2026}"),
    }
}

#[must_use]
pub fn format_run_detail<F>(status: Option<&ManagerRunStatusDto>, harness_name: F) -> Option<String>
where
    F: Fn(&HarnessId) -> String,
{
    let status = status?;
    if let Some(nix) = status.nix.as_ref() {
        return Some(format_nix_summary(nix));
    }
    if status.stage == ManagerRunStage::CompactingHistory
        && let Some(harness) = status.harness.as_ref()
    {
        return Some(format!("summarizing {} session", harness_name(harness)));
    }
    None
}

#[must_use]
pub fn format_nix_summary(nix: &ManagerNixProgressDto) -> String {
    let mut counters = Vec::new();
    if nix.builds_expected > 0 {
        counters.push(format!(
            "{}/{} built",
            nix.builds_done.min(nix.builds_expected),
            nix.builds_expected
        ));
    }
    if nix.copies_expected > 0 {
        let mut copy_part = format!(
            "{}/{} copied",
            nix.copies_done.min(nix.copies_expected),
            nix.copies_expected
        );
        if nix.download_expected_bytes > 0 {
            copy_part.push_str(" \u{00b7} ");
            copy_part.push_str(&format_byte_progress(
                nix.download_done_bytes.min(nix.download_expected_bytes),
                nix.download_expected_bytes,
            ));
        }
        counters.push(copy_part);
    } else if nix.download_expected_bytes > 0 {
        counters.push(format!(
            "downloading {}",
            format_byte_progress(
                nix.download_done_bytes.min(nix.download_expected_bytes),
                nix.download_expected_bytes,
            )
        ));
    } else if nix.download_done_bytes > 0 {
        counters.push(format!(
            "downloaded {}",
            format_single_bytes(nix.download_done_bytes)
        ));
    }

    let active_derivation = nix
        .active_derivation
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty());
    let active_phase = nix
        .active_phase
        .as_deref()
        .map(str::trim)
        .filter(|phase| !phase.is_empty());

    let activity = if let Some(drv) = active_derivation {
        match active_phase {
            Some(phase) => Some(format!("building {drv} ({phase})")),
            None => Some(format!("building {drv}")),
        }
    } else if counters.is_empty() {
        if nix.fetching {
            Some(String::from("fetching inputs\u{2026}"))
        } else if nix.querying {
            Some(String::from("querying binary cache\u{2026}"))
        } else {
            Some(String::from("evaluating virtual machine\u{2026}"))
        }
    } else {
        None
    };

    if counters.is_empty() {
        activity.unwrap_or_else(|| String::from("evaluating virtual machine\u{2026}"))
    } else {
        let bracket = format!("[{}]", counters.join(", "));
        match activity {
            Some(action) => format!("{bracket} {action}"),
            None => bracket,
        }
    }
}

#[must_use]
pub fn progress_percent(progress_bps: u16) -> u8 {
    let clamped = progress_bps.min(ManagerRunStatusDto::MAX_PROGRESS_BPS);
    u8::try_from(clamped / 100).unwrap_or(100)
}

fn format_tenths(bytes: u64, unit: u64) -> String {
    let tenths = (u128::from(bytes) * 10 + u128::from(unit) / 2) / u128::from(unit);
    let whole = tenths / 10;
    let frac = tenths % 10;
    format!("{whole}.{frac}")
}

fn format_byte_progress(done: u64, expected: u64) -> String {
    if expected >= GIB {
        format!(
            "{} / {} GiB",
            format_tenths(done, GIB),
            format_tenths(expected, GIB)
        )
    } else if expected >= MIB {
        format!(
            "{} / {} MiB",
            format_tenths(done, MIB),
            format_tenths(expected, MIB)
        )
    } else if expected >= KIB {
        let done_kib = (u128::from(done) + u128::from(KIB) / 2) / u128::from(KIB);
        let expected_kib = (u128::from(expected) + u128::from(KIB) / 2) / u128::from(KIB);
        format!("{done_kib} / {expected_kib} KiB")
    } else {
        format!("{done} / {expected} B")
    }
}

fn format_single_bytes(bytes: u64) -> String {
    if bytes >= GIB {
        format!("{} GiB", format_tenths(bytes, GIB))
    } else if bytes >= MIB {
        format!("{} MiB", format_tenths(bytes, MIB))
    } else if bytes >= KIB {
        let kib = (u128::from(bytes) + u128::from(KIB) / 2) / u128::from(KIB);
        format!("{kib} KiB")
    } else {
        format!("{bytes} B")
    }
}

#[cfg(test)]
mod tests {
    use beamshift_contracts::{
        HarnessId, InvalidHarnessId, ManagerNixProgressDto, ManagerRunStage, ManagerRunStatusDto,
    };

    use super::{
        KIB, MIB, format_nix_summary, format_run_detail, format_stage_label, progress_percent,
    };

    fn status(stage: ManagerRunStage, harness: Option<HarnessId>) -> ManagerRunStatusDto {
        ManagerRunStatusDto {
            stage,
            harness,
            nix: None,
            progress_bps: None,
        }
    }

    fn test_harness_name(id: &HarnessId) -> String {
        match id.as_str() {
            "cc" => String::from("Claude Code"),
            "pi" => String::from("Pi"),
            other => other.to_owned(),
        }
    }

    #[test]
    fn formats_stage_labels_for_all_stages_and_harnesses() -> Result<(), InvalidHarnessId> {
        let cc = HarnessId::parse("cc")?;
        let pi = HarnessId::parse("pi")?;
        let removed = HarnessId::parse("codex")?;

        assert_eq!(
            format_stage_label(None, test_harness_name),
            "Working\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::Preparing, None)),
                test_harness_name
            ),
            "Preparing session\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::BuildingVm, None)),
                test_harness_name
            ),
            "Building virtual machine\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::LaunchingVm, None)),
                test_harness_name
            ),
            "Launching virtual machine\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::WaitingForAgent, None)),
                test_harness_name
            ),
            "Waiting for agent\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::ResumingHarness, Some(cc.clone()))),
                test_harness_name
            ),
            "Resuming Claude Code\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::ResumingHarness, None)),
                test_harness_name
            ),
            "Resuming session\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(
                    ManagerRunStage::CompactingHistory,
                    Some(cc.clone())
                )),
                test_harness_name
            ),
            "Compacting conversation\u{2026}"
        );
        assert_eq!(
            format_run_detail(
                Some(&status(
                    ManagerRunStage::CompactingHistory,
                    Some(cc.clone())
                )),
                test_harness_name
            ),
            Some(String::from("summarizing Claude Code session"))
        );
        assert_eq!(
            format_run_detail(
                Some(&status(ManagerRunStage::CompactingHistory, None)),
                test_harness_name
            ),
            None
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::StartingHarness, Some(pi))),
                test_harness_name
            ),
            "Starting Pi\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::StartingHarness, Some(cc))),
                test_harness_name
            ),
            "Starting Claude Code\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::StartingHarness, Some(removed))),
                test_harness_name
            ),
            "Starting codex\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::StartingHarness, None)),
                test_harness_name
            ),
            "Starting harness\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::Working, None)),
                test_harness_name
            ),
            "Working\u{2026}"
        );
        assert_eq!(
            format_stage_label(
                Some(&status(ManagerRunStage::Unknown, None)),
                test_harness_name
            ),
            "Working\u{2026}"
        );
        Ok(())
    }

    #[test]
    fn formats_nix_summaries_across_phases_and_counters() {
        assert_eq!(
            format_nix_summary(&ManagerNixProgressDto::default()),
            "evaluating virtual machine\u{2026}"
        );
        assert_eq!(
            format_nix_summary(&ManagerNixProgressDto {
                fetching: true,
                ..ManagerNixProgressDto::default()
            }),
            "fetching inputs\u{2026}"
        );
        assert_eq!(
            format_nix_summary(&ManagerNixProgressDto {
                querying: true,
                ..ManagerNixProgressDto::default()
            }),
            "querying binary cache\u{2026}"
        );
        assert_eq!(
            format_nix_summary(&ManagerNixProgressDto {
                copies_done: 3,
                copies_expected: 12,
                download_done_bytes: (142 * MIB) / 10,
                download_expected_bytes: 48 * MIB,
                ..ManagerNixProgressDto::default()
            }),
            "[3/12 copied \u{00b7} 14.2 / 48.0 MiB]"
        );
        assert_eq!(
            format_nix_summary(&ManagerNixProgressDto {
                builds_done: 2,
                builds_expected: 5,
                copies_done: 3,
                copies_expected: 12,
                download_done_bytes: (142 * MIB) / 10,
                download_expected_bytes: 48 * MIB,
                active_derivation: Some(String::from("beamshift-vm")),
                active_phase: Some(String::from("buildPhase")),
                ..ManagerNixProgressDto::default()
            }),
            "[2/5 built, 3/12 copied \u{00b7} 14.2 / 48.0 MiB] building beamshift-vm (buildPhase)"
        );
        assert_eq!(
            format_nix_summary(&ManagerNixProgressDto {
                download_done_bytes: 256 * KIB,
                download_expected_bytes: 512 * KIB,
                ..ManagerNixProgressDto::default()
            }),
            "[downloading 256 / 512 KiB]"
        );
    }

    #[test]
    fn extracts_detail_and_clamps_progress_percent() {
        assert_eq!(format_run_detail(None, test_harness_name), None);
        assert_eq!(
            format_run_detail(
                Some(&ManagerRunStatusDto {
                    stage: ManagerRunStage::BuildingVm,
                    harness: None,
                    nix: Some(ManagerNixProgressDto {
                        builds_done: 1,
                        builds_expected: 2,
                        active_derivation: Some(String::from("beamshift-agentd")),
                        ..ManagerNixProgressDto::default()
                    }),
                    progress_bps: Some(4_500),
                }),
                test_harness_name
            ),
            Some(String::from("[1/2 built] building beamshift-agentd"))
        );
        assert_eq!(progress_percent(0), 0);
        assert_eq!(progress_percent(1_450), 14);
        assert_eq!(progress_percent(10_000), 100);
        assert_eq!(progress_percent(15_000), 100);
    }
}
