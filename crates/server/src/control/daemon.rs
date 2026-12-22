// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::error::Error;
use std::ffi::OsString;
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::timeout;
use tracing::{debug, warn};

use super::client::ControlClient;
use super::protocol::{ServerReady, ServerStatus, TlsMode};
use super::run_dir::{ControlSocketError, ServerLock, ServerRunDirectory};

pub const DAEMON_CHILD_FLAG: &str = "--daemon-child";

const READINESS_WAIT: Duration = Duration::from_secs(30);
const EXIT_WAIT: Duration = Duration::from_secs(5);
const KILLED_CHILD_REAP_WAIT: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DaemonLaunchStage {
    SpawnReadiness,
    SpawnExit,
}

impl fmt::Display for DaemonLaunchStage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::SpawnReadiness => "report readiness after starting",
            Self::SpawnExit => "exit after closing its readiness stream",
        })
    }
}

#[derive(Debug)]
pub enum DaemonLaunchError {
    CurrentExe(io::Error),
    AlreadyRunning {
        lock_path: PathBuf,
        control_socket_path: PathBuf,
        running_status: Option<Box<ServerStatus>>,
    },
    LockCheck(ControlSocketError),
    OpenLog {
        path: PathBuf,
        source: io::Error,
    },
    Spawn {
        program: PathBuf,
        source: io::Error,
    },
    ReadReadiness {
        source: io::Error,
    },
    DecodeReadiness {
        source: serde_json::Error,
    },
    WaitForExit {
        source: io::Error,
    },
    ExitedBeforeReady {
        status: ExitStatus,
        log_path: PathBuf,
    },
    TimedOut {
        stage: DaemonLaunchStage,
        limit: Duration,
    },
    EncodeReadiness {
        source: serde_json::Error,
    },
    AnnounceReadiness {
        source: io::Error,
    },
}

impl fmt::Display for DaemonLaunchError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::CurrentExe(_) => {
                formatter.write_str("failed to locate the current beamshift-server executable")
            }
            Self::AlreadyRunning {
                lock_path,
                control_socket_path,
                running_status,
            } => {
                if let Some(status) = running_status {
                    write!(
                        formatter,
                        "beamshift-server is already running (pid {}, bound {}, control socket {})",
                        status.pid,
                        status.bound_addr,
                        control_socket_path.display()
                    )
                } else {
                    write!(
                        formatter,
                        "another beamshift-server instance already holds {} (control socket {})",
                        lock_path.display(),
                        control_socket_path.display()
                    )
                }
            }
            Self::LockCheck(err) => write!(formatter, "{err}"),
            Self::OpenLog { path, .. } => {
                write!(formatter, "failed to open server log {}", path.display())
            }
            Self::Spawn { program, .. } => write!(
                formatter,
                "failed to spawn detached beamshift-server {}",
                program.display()
            ),
            Self::ReadReadiness { .. } => {
                formatter.write_str("failed to read startup readiness from detached server")
            }
            Self::DecodeReadiness { .. } => {
                formatter.write_str("detached beamshift-server sent an unreadable readiness report")
            }
            Self::WaitForExit { .. } => {
                formatter.write_str("failed to wait for detached beamshift-server exit")
            }
            Self::ExitedBeforeReady { status, log_path } => write!(
                formatter,
                "beamshift-server exited with {status} before becoming ready; see {}",
                log_path.display()
            ),
            Self::TimedOut { stage, limit } => write!(
                formatter,
                "beamshift-server did not {stage} within {} ms",
                limit.as_millis()
            ),
            Self::EncodeReadiness { .. } => {
                formatter.write_str("failed to encode startup readiness report")
            }
            Self::AnnounceReadiness { .. } => {
                formatter.write_str("failed to write startup readiness report to stdout")
            }
        }
    }
}

impl Error for DaemonLaunchError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::CurrentExe(source)
            | Self::OpenLog { source, .. }
            | Self::Spawn { source, .. }
            | Self::ReadReadiness { source }
            | Self::WaitForExit { source }
            | Self::AnnounceReadiness { source } => Some(source),
            Self::LockCheck(source) => Some(source),
            Self::DecodeReadiness { source } | Self::EncodeReadiness { source } => Some(source),
            Self::AlreadyRunning { .. }
            | Self::ExitedBeforeReady { .. }
            | Self::TimedOut { .. } => None,
        }
    }
}

pub async fn spawn_detached_server(
    data_dir: &Path,
    forwarded_args: &[OsString],
) -> Result<ServerReady, DaemonLaunchError> {
    let run_dir = ServerRunDirectory::new(data_dir);
    match ServerLock::acquire(&run_dir) {
        Ok(lock) => drop(lock),
        Err(ControlSocketError::AlreadyRunning {
            lock_path,
            control_socket_path,
        }) => {
            let running_status = ControlClient::new(control_socket_path.clone())
                .status()
                .await
                .ok()
                .map(Box::new);
            return Err(DaemonLaunchError::AlreadyRunning {
                lock_path,
                control_socket_path,
                running_status,
            });
        }
        Err(err) => return Err(DaemonLaunchError::LockCheck(err)),
    }

    let log_path = run_dir.log_path();
    let log = run_dir
        .open_log()
        .map_err(|source| DaemonLaunchError::OpenLog {
            path: log_path.clone(),
            source,
        })?;
    let program = env::current_exe().map_err(DaemonLaunchError::CurrentExe)?;
    let mut child = Command::new(&program)
        .args(forwarded_args)
        .arg(DAEMON_CHILD_FLAG)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|source| DaemonLaunchError::Spawn { program, source })?;

    let announced = match child.stdout.take() {
        Some(stdout) => match timeout(READINESS_WAIT, read_readiness(stdout)).await {
            Ok(Ok(announced)) => announced,
            Ok(Err(err)) => {
                kill_unready_child(&mut child).await;
                return Err(err);
            }
            Err(_) => {
                kill_unready_child(&mut child).await;
                return Err(DaemonLaunchError::TimedOut {
                    stage: DaemonLaunchStage::SpawnReadiness,
                    limit: READINESS_WAIT,
                });
            }
        },
        None => None,
    };

    if let Some(ready) = announced {
        Ok(ready)
    } else {
        let Ok(waited) = timeout(EXIT_WAIT, child.wait()).await else {
            kill_unready_child(&mut child).await;
            return Err(DaemonLaunchError::TimedOut {
                stage: DaemonLaunchStage::SpawnExit,
                limit: EXIT_WAIT,
            });
        };
        let status = waited.map_err(|source| DaemonLaunchError::WaitForExit { source })?;
        Err(DaemonLaunchError::ExitedBeforeReady { status, log_path })
    }
}

pub fn write_readiness_announcement(ready: &ServerReady) -> Result<(), DaemonLaunchError> {
    let mut line = serde_json::to_vec(ready)
        .map_err(|source| DaemonLaunchError::EncodeReadiness { source })?;
    line.push(b'\n');
    let mut stdout = io::stdout().lock();
    stdout
        .write_all(&line)
        .and_then(|()| stdout.flush())
        .map_err(|source| DaemonLaunchError::AnnounceReadiness { source })
}

#[must_use]
pub fn format_startup_summary(ready: &ServerReady) -> String {
    let mut lines = vec![format!(
        "beamshift-server started in background (pid {})",
        ready.pid
    )];
    match ready.discovered_urls.as_slice() {
        [single] => lines.push(format!("  URL: {single}")),
        many if !many.is_empty() => {
            lines.push(String::from("  URLs:"));
            for url in many {
                lines.push(format!("    {url}"));
            }
        }
        _ => lines.push(format!("  Bound: {}", ready.bound_addr)),
    }
    if ready.tls_mode != TlsMode::Disabled {
        lines.push(format!("  TLS: {}", ready.tls_mode));
    }
    lines.push(format!(
        "  Control socket: {}",
        ready.control_socket_path.display()
    ));
    lines.push(format!("  Log file: {}", ready.log_path.display()));
    let mut out = lines.join("\n");
    out.push('\n');
    out
}

async fn kill_unready_child(child: &mut Child) {
    if let Err(err) = child.start_kill() {
        warn!(%err, "failed to kill detached beamshift-server that did not become ready");
    }
    match timeout(KILLED_CHILD_REAP_WAIT, child.wait()).await {
        Ok(Ok(status)) => {
            debug!(%status, "reaped detached beamshift-server that did not become ready");
        }
        Ok(Err(err)) => {
            warn!(%err, "failed to reap detached beamshift-server that did not become ready");
        }
        Err(_) => warn!(
            pid = child.id(),
            "detached beamshift-server that did not become ready is still running after kill"
        ),
    }
}

async fn read_readiness(stdout: ChildStdout) -> Result<Option<ServerReady>, DaemonLaunchError> {
    let Some(line) = BufReader::new(stdout)
        .lines()
        .next_line()
        .await
        .map_err(|source| DaemonLaunchError::ReadReadiness { source })?
    else {
        return Ok(None);
    };
    serde_json::from_str(&line)
        .map(Some)
        .map_err(|source| DaemonLaunchError::DecodeReadiness { source })
}
