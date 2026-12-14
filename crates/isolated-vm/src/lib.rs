// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod registry;
mod stop;
mod toolchain;

pub use registry::{
    IsolatedVmRecord, LiveVmEntry, RegistryScan, find_running_vms_for_workdir,
    find_running_vms_under_dir, is_vm_handed_off, is_vm_running, isolated_vm_registry_dir,
    isolated_vm_registry_path, live_vm_ids_for_project, read_live_vm_entries, scan_live_vm_entries,
    try_is_vm_running, try_read_live_vm_entries, vm_data_dir,
};
pub use stop::{VmStopError, VmStopOutcome, stop_vm_async, stop_vm_sync};
pub use toolchain::{
    VmHostFiles, VmLauncherCommand, VmToolchain, host_shell_name, resolve_host_shell,
};
