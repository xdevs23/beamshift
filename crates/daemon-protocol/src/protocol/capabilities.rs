// SPDX-License-Identifier: AGPL-3.0-only

use std::collections::BTreeSet;
use std::fmt;

use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use super::LEGACY_WIRE_COMPAT_VERSION;
use crate::client::DaemonClientError;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DaemonCapability {
    Tabs,
    VmLaunch,
    TabScroll,
    StopVm,
    ClipboardBridge,
    HostCommands,
    GenericHostFiles,
    TabHistorySlice,
    GracefulStop,
    HostCommand,
    HostCommandEnv,
    VmToolchain,
    Unknown(String),
}

impl DaemonCapability {
    #[must_use]
    pub fn as_str(&self) -> &str {
        match self {
            Self::Tabs => "tabs",
            Self::VmLaunch => "vm_launch",
            Self::TabScroll => "tab_scroll",
            Self::StopVm => "stop_vm",
            Self::ClipboardBridge => "clipboard_bridge",
            Self::HostCommands => "host_commands",
            Self::GenericHostFiles => "generic_host_files",
            Self::TabHistorySlice => "tab_history_slice",
            Self::GracefulStop => "graceful_stop",
            Self::HostCommand => "host_command",
            Self::HostCommandEnv => "host_command_env",
            Self::VmToolchain => "vm_toolchain",
            Self::Unknown(name) => name.as_str(),
        }
    }

    fn from_known_str(name: &str) -> Option<Self> {
        match name {
            "tabs" => Some(Self::Tabs),
            "vm_launch" => Some(Self::VmLaunch),
            "tab_scroll" => Some(Self::TabScroll),
            "stop_vm" => Some(Self::StopVm),
            "clipboard_bridge" => Some(Self::ClipboardBridge),
            "host_commands" => Some(Self::HostCommands),
            "generic_host_files" => Some(Self::GenericHostFiles),
            "tab_history_slice" => Some(Self::TabHistorySlice),
            "graceful_stop" => Some(Self::GracefulStop),
            "host_command" => Some(Self::HostCommand),
            "host_command_env" => Some(Self::HostCommandEnv),
            "vm_toolchain" => Some(Self::VmToolchain),
            _ => None,
        }
    }

    fn from_wire_name(name: &str) -> Self {
        Self::from_known_str(name).unwrap_or_else(|| Self::Unknown(name.to_owned()))
    }

    fn from_wire_string(name: String) -> Self {
        Self::from_known_str(&name).unwrap_or(Self::Unknown(name))
    }
}

impl fmt::Display for DaemonCapability {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

impl Serialize for DaemonCapability {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for DaemonCapability {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct CapabilityVisitor;

        impl Visitor<'_> for CapabilityVisitor {
            type Value = DaemonCapability;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a snake_case daemon capability name")
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(DaemonCapability::from_wire_name(value))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(DaemonCapability::from_wire_string(value))
            }
        }

        deserializer.deserialize_string(CapabilityVisitor)
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DaemonCapabilities {
    supported: BTreeSet<DaemonCapability>,
}

impl DaemonCapabilities {
    #[must_use]
    pub fn supports(&self, cap: &DaemonCapability) -> bool {
        self.supported.contains(cap)
    }

    #[must_use]
    pub fn current_daemon() -> Self {
        Self::legacy_baseline()
            .supported
            .into_iter()
            .chain([
                DaemonCapability::GenericHostFiles,
                DaemonCapability::TabHistorySlice,
                DaemonCapability::GracefulStop,
                DaemonCapability::HostCommand,
                DaemonCapability::HostCommandEnv,
                DaemonCapability::VmToolchain,
            ])
            .collect()
    }

    #[must_use]
    pub fn legacy_baseline() -> Self {
        [
            DaemonCapability::Tabs,
            DaemonCapability::VmLaunch,
            DaemonCapability::TabScroll,
            DaemonCapability::StopVm,
            DaemonCapability::ClipboardBridge,
            DaemonCapability::HostCommands,
        ]
        .into_iter()
        .collect()
    }

    pub fn from_handshake(
        capabilities: Option<Vec<DaemonCapability>>,
        protocol_version: Option<u32>,
        daemon_pid: u32,
    ) -> Result<Self, DaemonClientError> {
        match capabilities {
            Some(caps) => Ok(caps.into_iter().collect()),
            None if protocol_version == Some(LEGACY_WIRE_COMPAT_VERSION) => {
                Ok(Self::legacy_baseline())
            }
            None => Err(DaemonClientError::IncompatibleLegacyDaemon {
                daemon_protocol_version: protocol_version,
                daemon_pid,
            }),
        }
    }

    #[must_use]
    pub fn to_wire(&self) -> Vec<DaemonCapability> {
        self.supported.iter().cloned().collect()
    }
}

impl FromIterator<DaemonCapability> for DaemonCapabilities {
    fn from_iter<T: IntoIterator<Item = DaemonCapability>>(iter: T) -> Self {
        Self {
            supported: iter.into_iter().collect(),
        }
    }
}
