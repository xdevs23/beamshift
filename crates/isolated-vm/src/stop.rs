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
                manager_bin,
                vm_id,
                source,
            } => write!(
                formatter,
                "failed to invoke {} stop {vm_id}: {source}",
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

#[cfg(test)]
mod tests {
    use std::error::Error;
    use std::os::unix::process::ExitStatusExt;
    use std::path::Path;
    use std::process::{ExitStatus, Output};

    use super::{VmStopError, VmStopOutcome, classify_stop_output, stop_vm_async, stop_vm_sync};

    #[test]
    fn stop_vm_sync_reports_invoke_error_with_source_and_message() {
        let missing = Path::new("/nonexistent/beamshift-test-vm-manager");
        let outcome = stop_vm_sync(missing, "vm-42");
        let Err(err) = outcome else {
            assert!(outcome.is_err());
            return;
        };
        assert!(err.source().is_some());
        let VmStopError::Invoke {
            manager_bin,
            vm_id,
            source,
        } = &err;
        assert_eq!(manager_bin, missing);
        assert_eq!(vm_id, "vm-42");
        let rendered = err.to_string();
        assert!(rendered.contains("vm-42"));
        assert!(rendered.contains(&source.to_string()));
    }

    #[tokio::test]
    async fn stop_vm_async_reports_invoke_error_with_source_and_message() {
        let missing = Path::new("/nonexistent/beamshift-test-vm-manager");
        let outcome = stop_vm_async(missing, "vm-99").await;
        let Err(err) = outcome else {
            assert!(outcome.is_err());
            return;
        };
        assert!(err.source().is_some());
        let VmStopError::Invoke {
            manager_bin,
            vm_id,
            source,
        } = &err;
        assert_eq!(manager_bin, missing);
        assert_eq!(vm_id, "vm-99");
        let rendered = err.to_string();
        assert!(rendered.contains("vm-99"));
        assert!(rendered.contains(&source.to_string()));
    }

    #[test]
    fn classify_stop_output_handles_success_and_failure() {
        let ok_output = Output {
            status: ExitStatus::from_raw(0),
            stdout: Vec::new(),
            stderr: Vec::new(),
        };
        assert_eq!(classify_stop_output(&ok_output), VmStopOutcome::Stopped);

        let fail_status = ExitStatus::from_raw(1 << 8);
        let fail_output = Output {
            status: fail_status,
            stdout: Vec::new(),
            stderr: b"  vm not running \n".to_vec(),
        };
        assert_eq!(
            classify_stop_output(&fail_output),
            VmStopOutcome::Failed {
                status: fail_status,
                stderr: String::from("vm not running"),
            }
        );
    }
}
