// SPDX-License-Identifier: AGPL-3.0-only

use std::error::Error;
use std::fmt;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command as StdCommand, ExitStatus, Output};

use tokio::process::Command as TokioCommand;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VmStopOutcome {
    Stopped,
    Failed { status: ExitStatus, stderr: String },
}

#[derive(Debug)]
pub enum VmStopError {
    Invoke {
        manager_bin: PathBuf,
        vm_id: String,
        source: io::Error,
    },
}

impl fmt::Display for VmStopError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Invoke {
                manager_bin, vm_id, ..
            } => write!(
                formatter,
                "failed to invoke {} stop {vm_id}",
                manager_bin.display()
            ),
        }
    }
}

impl Error for VmStopError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Invoke { source, .. } => Some(source),
        }
    }
}

pub fn stop_vm_sync(manager_bin: &Path, vm_id: &str) -> Result<VmStopOutcome, VmStopError> {
    let output = StdCommand::new(manager_bin)
        .args(["stop", vm_id])
        .output()
        .map_err(|source| VmStopError::Invoke {
            manager_bin: manager_bin.to_path_buf(),
            vm_id: vm_id.to_owned(),
            source,
        })?;
    Ok(classify_stop_output(&output))
}

pub async fn stop_vm_async(manager_bin: &Path, vm_id: &str) -> Result<VmStopOutcome, VmStopError> {
    let output = TokioCommand::new(manager_bin)
        .args(["stop", vm_id])
        .kill_on_drop(true)
        .output()
        .await
        .map_err(|source| VmStopError::Invoke {
            manager_bin: manager_bin.to_path_buf(),
            vm_id: vm_id.to_owned(),
            source,
        })?;
    Ok(classify_stop_output(&output))
}

fn classify_stop_output(output: &Output) -> VmStopOutcome {
    if output.status.success() {
        VmStopOutcome::Stopped
    } else {
        VmStopOutcome::Failed {
            status: output.status,
            stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
        }
    }
}
