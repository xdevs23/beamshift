// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod registry;
mod stop;
mod toolchain;

pub use registry::{
    LiveVmEntry, RegistryScan, find_running_vms_for_workdir, find_running_vms_under_dir,
    is_vm_handed_off, is_vm_running, isolated_vm_registry_dir, live_vm_ids_for_project,
    read_live_vm_entries, scan_live_vm_entries, try_is_vm_running, vm_data_dir, vm_pid,
};
pub use stop::{VmStopError, VmStopOutcome, stop_vm_async, stop_vm_sync};
pub use toolchain::{VmHostFile, VmLauncherCommand, VmToolchain};
