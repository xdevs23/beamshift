// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_agent_protocol::SystemNoticeCategoryWire;

#[must_use]
pub fn classify_system_notice(content: &str) -> SystemNoticeCategoryWire {
    let mut best = SystemNoticeCategoryWire::System;
    for line in content.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let candidate = classify_anchored_report_line(trimmed);
        if category_priority(candidate) > category_priority(best) {
            best = candidate;
            if best == SystemNoticeCategoryWire::VmRescue {
                break;
            }
        }
    }
    best
}

#[must_use]
pub fn is_standalone_vm_resource_report(content: &str) -> bool {
    let Some(first_line) = content.lines().map(str::trim).find(|line| !line.is_empty()) else {
        return false;
    };
    is_vm_resource_notice(classify_anchored_report_line(first_line))
}

#[must_use]
pub const fn is_vm_resource_notice(category: SystemNoticeCategoryWire) -> bool {
    matches!(
        category,
        SystemNoticeCategoryWire::VmCpu
            | SystemNoticeCategoryWire::VmMemory
            | SystemNoticeCategoryWire::VmStorage
            | SystemNoticeCategoryWire::VmRescue
            | SystemNoticeCategoryWire::VmCleanup
    )
}

const fn category_priority(category: SystemNoticeCategoryWire) -> u8 {
    match category {
        SystemNoticeCategoryWire::VmRescue => 5,
        SystemNoticeCategoryWire::VmMemory => 4,
        SystemNoticeCategoryWire::VmStorage => 3,
        SystemNoticeCategoryWire::VmCleanup => 2,
        SystemNoticeCategoryWire::VmCpu => 1,
        SystemNoticeCategoryWire::System | SystemNoticeCategoryWire::Unknown => 0,
    }
}

fn classify_anchored_report_line(line: &str) -> SystemNoticeCategoryWire {
    if is_vm_rescue_line(line) {
        return SystemNoticeCategoryWire::VmRescue;
    }
    if is_vm_memory_line(line) {
        return SystemNoticeCategoryWire::VmMemory;
    }
    if is_vm_storage_line(line) {
        return SystemNoticeCategoryWire::VmStorage;
    }
    if is_vm_cleanup_line(line) {
        return SystemNoticeCategoryWire::VmCleanup;
    }
    if is_vm_cpu_line(line) {
        return SystemNoticeCategoryWire::VmCpu;
    }
    SystemNoticeCategoryWire::System
}

fn starts_with_disk_subject(line: &str) -> bool {
    line.starts_with("The disk of this VM ") || line.starts_with("The host disk with ")
}

fn is_vm_rescue_line(line: &str) -> bool {
    line.starts_with("The host was about to run out of memory, so this VM stopped ")
}

fn is_vm_memory_line(line: &str) -> bool {
    line.starts_with("Host memory is ")
        || line.starts_with("The host has been under memory pressure for ")
        || line.starts_with("The VM dropped its caches, but the host could take back no memory")
        || (line.starts_with("The host took back ")
            && line.contains("of memory this VM was not using"))
}

fn is_vm_storage_line(line: &str) -> bool {
    (starts_with_disk_subject(line)
        && line.contains(" is almost full: ")
        && line.contains(" GiB left."))
        || line.starts_with("Files kept in memory on tmpfs and ramfs in this VM take ")
}

fn is_vm_cleanup_line(line: &str) -> bool {
    (starts_with_disk_subject(line) && line.contains("so this VM ran a garbage collection"))
        || (line.starts_with("Files kept in memory on tmpfs and ramfs in this VM took ")
            && line.contains("so this VM deleted its largest files"))
}

fn is_vm_cpu_line(line: &str) -> bool {
    line.starts_with("Over the last ")
        && line.contains("processes in this VM have kept ")
        && line.contains(" cores busy.")
}

#[cfg(test)]
mod tests {
    use beamshift_agent_protocol::SystemNoticeCategoryWire;

    use super::{classify_system_notice, is_standalone_vm_resource_report, is_vm_resource_notice};

    #[test]
    fn classifies_all_host_report_variants_and_generic_system_notices() {
        let cases = [
            (
                "Over the last 5 minutes, processes in this VM have kept 14.5 cores busy. Look inside the VM at what keeps them busy.",
                SystemNoticeCategoryWire::VmCpu,
            ),
            (
                "Host memory is 86% used (108.4 of 125.7 GiB), and this VM holds the most of it (42.1 GiB).",
                SystemNoticeCategoryWire::VmMemory,
            ),
            (
                "Host memory is 92% used (116.0 of 125.7 GiB), shared by every VM on this host. This VM holds 38.0 GiB of it.",
                SystemNoticeCategoryWire::VmMemory,
            ),
            (
                "The host has been under memory pressure for 3 minutes: processes are waiting on memory. This VM holds 24.0 GiB of host memory.",
                SystemNoticeCategoryWire::VmMemory,
            ),
            (
                "The VM dropped its caches, but the host could take back no memory: this VM holds 18.2 GiB of host memory.",
                SystemNoticeCategoryWire::VmMemory,
            ),
            (
                "The host took back 6.4 GiB of memory this VM was not using: this VM now holds 12.0 GiB of host memory (18.4 GiB before).",
                SystemNoticeCategoryWire::VmMemory,
            ),
            (
                "The disk of this VM (/nix/.rw-store, with the Nix store, /tmp and /root) is almost full: 4.2 of 250.9 GiB left. This session may run into problems if the space left shrinks further.",
                SystemNoticeCategoryWire::VmStorage,
            ),
            (
                "The host disk with the project share (/home/simao/Projects/beamshift) is almost full: 3.1 of 500.0 GiB left. This session may run into problems if the space left shrinks further.",
                SystemNoticeCategoryWire::VmStorage,
            ),
            (
                "Files kept in memory on tmpfs and ramfs in this VM take 8.2 GiB of the 125.7 GiB of memory this VM was started with. This session may run into problems if they grow further.",
                SystemNoticeCategoryWire::VmStorage,
            ),
            (
                "The host was about to run out of memory, so this VM stopped rustc (PID 421, 14.0 GiB resident). It worked: the host got 13.8 GiB back within 2 s. A stopped process ends without finishing its work.",
                SystemNoticeCategoryWire::VmRescue,
            ),
            (
                "The disk of this VM (/nix/.rw-store, with the Nix store, /tmp and /root) had only 3.1 of 250.9 GiB left, so this VM ran a garbage collection of at most 20.0 GiB of its Nix store (nix store gc, then nix store optimise).\nIt finished: the disk of this VM had 3.1 GiB left before and has 22.4 GiB left now.",
                SystemNoticeCategoryWire::VmCleanup,
            ),
            (
                "The host disk with the disk image of this VM had only 2.0 of 250.9 GiB left, so this VM ran a garbage collection of its Nix store (nix store gc, then nix store optimise).",
                SystemNoticeCategoryWire::VmCleanup,
            ),
            (
                "Files kept in memory on tmpfs and ramfs in this VM took 10.5 GiB of the 125.7 GiB of memory this VM was started with, so this VM deleted its largest files there until they take at most 2.0 GiB.\nIt deleted these files. They take 1.8 GiB now.",
                SystemNoticeCategoryWire::VmCleanup,
            ),
            (
                "Custom PreInvocation system message without host report metrics.",
                SystemNoticeCategoryWire::System,
            ),
        ];

        for (body, expected) in cases {
            let actual = classify_system_notice(body);
            assert_eq!(actual, expected, "body: {body}");
            let is_vm = expected != SystemNoticeCategoryWire::System;
            assert_eq!(is_vm_resource_notice(actual), is_vm);
            assert_eq!(is_standalone_vm_resource_report(body), is_vm);
        }
        assert!(!is_vm_resource_notice(SystemNoticeCategoryWire::Unknown));
    }

    #[test]
    fn rejects_quoted_or_embedded_phrases_in_prose_and_summaries() {
        let compaction_summary = concat!(
            "Summary of earlier work:\n",
            "- The hook warned that Host memory is 92% used, so we reduced build jobs.\n",
            "- Later the log said The host was about to run out of memory, so this VM stopped rustc."
        );
        assert_eq!(
            classify_system_notice(compaction_summary),
            SystemNoticeCategoryWire::System
        );
        assert!(!is_standalone_vm_resource_report(compaction_summary));

        let board_update = concat!(
            "Beamshift board notification:\n\n",
            "- Task #400 created: Host memory is reported wrong in the header"
        );
        assert_eq!(
            classify_system_notice(board_update),
            SystemNoticeCategoryWire::System
        );
        assert!(!is_standalone_vm_resource_report(board_update));
    }

    #[test]
    fn prioritizes_higher_severity_when_multiple_reports_are_joined() {
        let combined = concat!(
            "Over the last 5 minutes, processes in this VM have kept 12.0 cores busy.\n\n",
            "The host was about to run out of memory, so this VM stopped cargo (PID 10, 9.0 GiB resident). ",
            "It worked: the host got 8.8 GiB back within 1 s."
        );
        assert_eq!(
            classify_system_notice(combined),
            SystemNoticeCategoryWire::VmRescue
        );
        assert!(is_standalone_vm_resource_report(combined));
    }
}
