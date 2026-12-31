// SPDX-License-Identifier: AGPL-3.0-only

use std::fmt;
use std::path::PathBuf;

use beamshift_core::terminal::LaunchSpec;
use beamshift_guest_wire::{
    AGENTD_HOST_FILE_ENV_VAR, CLIPBOARD_HOST_FILE_ENV_VAR, MCP_HOST_FILE_ENV_VAR,
};
use serde::de::{self, Visitor};
use serde::{Deserialize, Deserializer};
use tracing::warn;

use super::{DaemonCapabilities, DaemonCapability, HostFileWire, LaunchSpecWire};
use crate::client::DaemonClientError;

pub(super) const UNKNOWN_WIRE_VARIANT_SERIALIZE_ERROR: &str =
    "cannot serialize unknown wire variant";

pub(super) enum WireKey<'de> {
    Borrowed(&'de str),
    Owned(String),
}

impl WireKey<'_> {
    pub(super) fn as_str(&self) -> &str {
        match self {
            Self::Borrowed(value) => value,
            Self::Owned(value) => value.as_str(),
        }
    }

    pub(super) fn into_owned(self) -> String {
        match self {
            Self::Borrowed(value) => value.to_owned(),
            Self::Owned(value) => value,
        }
    }
}

impl<'de> Deserialize<'de> for WireKey<'de> {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct WireKeyVisitor;

        impl<'de> Visitor<'de> for WireKeyVisitor {
            type Value = WireKey<'de>;

            fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
                formatter.write_str("a wire variant name")
            }

            fn visit_borrowed_str<E: de::Error>(self, value: &'de str) -> Result<Self::Value, E> {
                Ok(WireKey::Borrowed(value))
            }

            fn visit_str<E: de::Error>(self, value: &str) -> Result<Self::Value, E> {
                Ok(WireKey::Owned(value.to_owned()))
            }

            fn visit_string<E: de::Error>(self, value: String) -> Result<Self::Value, E> {
                Ok(WireKey::Owned(value))
            }
        }

        deserializer.deserialize_str(WireKeyVisitor)
    }
}

impl HostFileWire {
    #[must_use]
    pub fn from_known_files(
        clipboard: Option<PathBuf>,
        mcp: Option<PathBuf>,
        agentd: Option<PathBuf>,
    ) -> Vec<Self> {
        let mut files = Vec::new();
        if let Some(path) = clipboard {
            files.push(Self {
                env_var: String::from(CLIPBOARD_HOST_FILE_ENV_VAR),
                path,
            });
        }
        if let Some(path) = mcp {
            files.push(Self {
                env_var: String::from(MCP_HOST_FILE_ENV_VAR),
                path,
            });
        }
        if let Some(path) = agentd {
            files.push(Self {
                env_var: String::from(AGENTD_HOST_FILE_ENV_VAR),
                path,
            });
        }
        files
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct LegacyOpenTabHostFiles {
    pub(crate) clipboard: Option<PathBuf>,
    pub(crate) mcp: Option<PathBuf>,
    pub(crate) agentd: Option<PathBuf>,
}

#[must_use]
pub(crate) fn encode_open_tab_host_files(
    host_files: Vec<HostFileWire>,
    capabilities: &DaemonCapabilities,
) -> (Vec<HostFileWire>, LegacyOpenTabHostFiles) {
    let supports_generic = capabilities.supports(&DaemonCapability::GenericHostFiles);
    let mut legacy = LegacyOpenTabHostFiles::default();
    for file in &host_files {
        match file.env_var.as_str() {
            CLIPBOARD_HOST_FILE_ENV_VAR => legacy.clipboard = Some(file.path.clone()),
            MCP_HOST_FILE_ENV_VAR => legacy.mcp = Some(file.path.clone()),
            AGENTD_HOST_FILE_ENV_VAR => legacy.agentd = Some(file.path.clone()),
            other if !supports_generic => warn!(
                env_var = other,
                "skipping host file unsupported by legacy terminal daemon"
            ),
            _ => {}
        }
    }
    let wire_host_files = if supports_generic {
        host_files
    } else {
        Vec::new()
    };
    (wire_host_files, legacy)
}

pub(crate) fn encode_open_tab_launch_spec(
    spec: LaunchSpec,
    capabilities: &DaemonCapabilities,
) -> Result<LaunchSpecWire, DaemonClientError> {
    match spec {
        LaunchSpec::HostCommand {
            owner,
            program,
            args,
            env,
            workdir,
            label,
        } if !env.is_empty() && !capabilities.supports(&DaemonCapability::HostCommandEnv) => {
            let Some(orig_program) = program.to_str() else {
                return Err(DaemonClientError::UnsupportedCapability(
                    DaemonCapability::HostCommandEnv,
                ));
            };
            if orig_program.contains('=')
                || env
                    .iter()
                    .any(|(key, _)| key.is_empty() || key.contains('=') || key.contains('\0'))
            {
                return Err(DaemonClientError::UnsupportedCapability(
                    DaemonCapability::HostCommandEnv,
                ));
            }
            let mut wrapped_args = Vec::with_capacity(env.len() + args.len() + 2);
            wrapped_args.push(String::from("--"));
            for (key, value) in env {
                wrapped_args.push(format!("{key}={value}"));
            }
            wrapped_args.push(orig_program.to_owned());
            wrapped_args.extend(args);
            Ok(LaunchSpecWire::HostCommand {
                owner: owner.into(),
                program: PathBuf::from("env"),
                args: wrapped_args,
                env: Vec::new(),
                workdir,
                label,
            })
        }
        other => Ok(other.into()),
    }
}

#[must_use]
pub fn resolve_open_tab_host_files(
    host_files: Vec<HostFileWire>,
    clipboard: Option<PathBuf>,
    mcp: Option<PathBuf>,
    agentd: Option<PathBuf>,
) -> Vec<HostFileWire> {
    if !host_files.is_empty() {
        return host_files;
    }
    HostFileWire::from_known_files(clipboard, mcp, agentd)
}
