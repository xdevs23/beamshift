// SPDX-License-Identifier: AGPL-3.0-only

mod client_interop;
mod host_files_and_caps;
mod wire_encoding;

use std::error::Error;
use std::fs;
use std::path::PathBuf;

use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{LaunchSpec, TabOwner};
use beamshift_guest_wire::{
    AGENTD_HOST_FILE_ENV_VAR, CLIPBOARD_HOST_FILE_ENV_VAR, MCP_HOST_FILE_ENV_VAR,
};
use uuid::Uuid;

use crate::protocol::{
    HostFileWire, TabKindWire, TabMetaWire, TabOwnerWire, TabStateWire, VmToolchainWire,
};

pub(super) struct TempDataDir(PathBuf);

impl TempDataDir {
    pub(super) fn new() -> Result<Self, Box<dyn Error>> {
        let dir = std::env::temp_dir().join(format!("beamshift-proto-test-{}", Uuid::new_v4()));
        fs::create_dir_all(&dir)?;
        Ok(Self(dir))
    }

    pub(super) fn path(&self) -> PathBuf {
        self.0.clone()
    }
}

impl Drop for TempDataDir {
    fn drop(&mut self) {
        if let Err(err) = fs::remove_dir_all(&self.0) {
            tracing::debug!(path = %self.0.display(), %err, "failed to clean up temp test dir");
        }
    }
}

pub(super) fn sample_tab_meta_wire(id: &str) -> TabMetaWire {
    TabMetaWire {
        id: id.to_owned(),
        owner: TabOwnerWire::Project {
            project_id: String::from("proj-1"),
        },
        kind: TabKindWire::Vm,
        label: String::from("main"),
        entrypoint: None,
        vm_id: None,
        workdir: Some(String::from("/tmp/work")),
        title: None,
        state: TabStateWire::Running,
        created_at: 100,
    }
}

pub(super) fn sample_launch_spec() -> LaunchSpec {
    LaunchSpec::LaunchVm {
        owner: TabOwner::Project(ProjectId::new("proj-1")),
        workdir: String::from("/tmp/work"),
        git_repo_dir: None,
        entrypoint: None,
        label: String::from("main"),
    }
}

pub(super) fn sample_toolchain_wire() -> VmToolchainWire {
    VmToolchainWire {
        agentic_vm_flake: None,
        vm_flake_attr: None,
        launcher_bin: None,
        attach_bin: None,
        manager_bin: None,
        nix_bin: PathBuf::from("nix"),
    }
}

pub(super) fn sample_host_files() -> Vec<HostFileWire> {
    vec![
        HostFileWire {
            env_var: String::from(CLIPBOARD_HOST_FILE_ENV_VAR),
            path: PathBuf::from("/run/cb.json"),
        },
        HostFileWire {
            env_var: String::from(MCP_HOST_FILE_ENV_VAR),
            path: PathBuf::from("/run/mcp.json"),
        },
        HostFileWire {
            env_var: String::from(AGENTD_HOST_FILE_ENV_VAR),
            path: PathBuf::from("/run/agentd.json"),
        },
    ]
}
