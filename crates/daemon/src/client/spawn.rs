// SPDX-License-Identifier: AGPL-3.0-only

use std::process::Stdio;
use std::time::Duration;

use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, ChildStdout, Command};
use tokio::time::{sleep, timeout};
use tracing::{debug, warn};

use super::{DaemonClient, DaemonClientError, DaemonExchangeStage};
use crate::protocol::{DAEMON_PROTOCOL_VERSION, DaemonReady};

const READINESS_WAIT: Duration = Duration::from_secs(10);
const EXIT_WAIT: Duration = Duration::from_secs(5);
const KILLED_DAEMON_REAP_WAIT: Duration = Duration::from_secs(1);
const CONCURRENT_START_WAIT: Duration = Duration::from_secs(5);
const CONCURRENT_START_POLL_INTERVAL: Duration = Duration::from_millis(50);

pub(super) async fn start_daemon(client: &DaemonClient) -> Result<(), DaemonClientError> {
    let run_dir = &client.run_dir;
    run_dir
        .create()
        .map_err(|source| DaemonClientError::CreateRunDirectory {
            path: run_dir.path().to_path_buf(),
            source,
        })?;
    let log = run_dir
        .open_log()
        .map_err(|source| DaemonClientError::OpenLog {
            path: run_dir.log_path(),
            source,
        })?;
    let mut child = Command::new(&client.daemon_bin)
        .arg("--data-dir")
        .arg(&client.data_dir)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(log)
        .process_group(0)
        .spawn()
        .map_err(|source| DaemonClientError::Spawn {
            program: client.daemon_bin.clone(),
            source,
        })?;
    let announced = match child.stdout.take() {
        Some(stdout) => match timeout(READINESS_WAIT, read_readiness(stdout)).await {
            Ok(Ok(announced)) => announced,
            Ok(Err(err)) => {
                kill_unready_daemon(&mut child).await;
                return Err(err);
            }
            Err(_) => {
                return Err(abandon_wedged_daemon(
                    &mut child,
                    DaemonExchangeStage::SpawnReadiness,
                    READINESS_WAIT,
                )
                .await);
            }
        },
        None => None,
    };
    match announced {
        Some(DaemonReady {
            protocol_version: DAEMON_PROTOCOL_VERSION,
            ..
        }) => Ok(()),
        Some(DaemonReady {
            protocol_version,
            daemon_pid,
        }) => Err(DaemonClientError::ProtocolMismatch {
            daemon_protocol_version: protocol_version,
            daemon_pid,
        }),
        None => {
            let status = match timeout(EXIT_WAIT, child.wait()).await {
                Ok(waited) => waited.map_err(|source| DaemonClientError::WaitForExit { source })?,
                Err(_) => {
                    return Err(abandon_wedged_daemon(
                        &mut child,
                        DaemonExchangeStage::SpawnExit,
                        EXIT_WAIT,
                    )
                    .await);
                }
            };
            timeout(CONCURRENT_START_WAIT, ping_until_answered(client))
                .await
                .unwrap_or_else(|_| {
                    Err(DaemonClientError::ExitedBeforeReady {
                        status,
                        log_path: run_dir.log_path(),
                    })
                })
        }
    }
}

async fn abandon_wedged_daemon(
    child: &mut Child,
    stage: DaemonExchangeStage,
    limit: Duration,
) -> DaemonClientError {
    kill_unready_daemon(child).await;
    DaemonClientError::TimedOut { stage, limit }
}

async fn kill_unready_daemon(child: &mut Child) {
    if let Err(err) = child.start_kill() {
        warn!(%err, "failed to kill a terminal daemon that did not become ready");
    }
    match timeout(KILLED_DAEMON_REAP_WAIT, child.wait()).await {
        Ok(Ok(status)) => debug!(%status, "reaped a terminal daemon that did not become ready"),
        Ok(Err(err)) => warn!(%err, "failed to reap a terminal daemon that did not become ready"),
        Err(_) => warn!(
            pid = child.id(),
            "terminal daemon that did not become ready is still running after the kill"
        ),
    }
}

async fn ping_until_answered(client: &DaemonClient) -> Result<(), DaemonClientError> {
    loop {
        match client.ping().await {
            Err(err) if err.is_daemon_absent() => sleep(CONCURRENT_START_POLL_INTERVAL).await,
            outcome => return outcome,
        }
    }
}

async fn read_readiness(stdout: ChildStdout) -> Result<Option<DaemonReady>, DaemonClientError> {
    let Some(line) = BufReader::new(stdout)
        .lines()
        .next_line()
        .await
        .map_err(|source| DaemonClientError::ReadReadiness { source })?
    else {
        return Ok(None);
    };
    serde_json::from_str(&line)
        .map(Some)
        .map_err(|source| DaemonClientError::DecodeReadiness { source })
}
