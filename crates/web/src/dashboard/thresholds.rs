// SPDX-License-Identifier: AGPL-3.0-only

use beamshift_contracts::VmSubsystemKindWire;

pub(super) const CPU_TEMP_WARN_CELSIUS: f64 = 75.0;
pub(super) const PSI_WARN_PERCENT: f64 = 5.0;
pub(super) const STORE_WARN_PERCENT: f64 = 85.0;

pub(super) const fn subsystem_label(kind: VmSubsystemKindWire) -> &'static str {
    match kind {
        VmSubsystemKindWire::Hypervisor => "Hypervisor",
        VmSubsystemKindWire::GuestService => "Guest service",
        VmSubsystemKindWire::Voidport => "Voidport",
        VmSubsystemKindWire::VmFiles => "VM files",
        VmSubsystemKindWire::Mcp => "MCP",
        VmSubsystemKindWire::Unknown => "Unknown",
    }
}
