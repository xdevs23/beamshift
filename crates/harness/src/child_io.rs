// SPDX-License-Identifier: AGPL-3.0-only

use std::io;
use std::path::PathBuf;
use std::process::Stdio;

use nix::sys::signal::{Signal, kill};
use nix::unistd::Pid;
use serde::Serialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStderr, ChildStdin, ChildStdout, Command};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tracing::{debug, warn};

use crate::driver::DriverError;

pub struct ChildProcess {
    child: Child,
    pid: Option<u32>,
    stdin_tx: Option<mpsc::UnboundedSender<String>>,
    stdout_rx: mpsc::UnboundedReceiver<Result<String, DriverError>>,
    stdin_task: Option<JoinHandle<()>>,
    stdout_task: Option<JoinHandle<()>>,
    stderr_task: Option<JoinHandle<()>>,
}

impl ChildProcess {
    pub fn spawn(
        program: &'static str,
        command: &mut Command,
        harness_name: &'static str,
    ) -> Result<Self, DriverError> {
        let resolved_program = PathBuf::from(command.as_std().get_program());
        let cwd = command.as_std().get_current_dir().map(PathBuf::from);
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .map_err(|source| {
                let cwd_missing = source.kind() == io::ErrorKind::NotFound
                    && cwd.as_deref().is_some_and(|dir| !dir.is_dir());
                DriverError::SpawnFailed {
                    program,
                    resolved_program,
                    cwd,
                    cwd_missing,
                    source,
                }
            })?;
        let pid = child.id();

        let stdin = child.stdin.take().ok_or_else(|| DriverError::Protocol {
            message: format!("{program} stdin pipe was not captured"),
        })?;
        let stdout = child.stdout.take().ok_or_else(|| DriverError::Protocol {
            message: format!("{program} stdout pipe was not captured"),
        })?;
        let stderr = child.stderr.take().ok_or_else(|| DriverError::Protocol {
            message: format!("{program} stderr pipe was not captured"),
        })?;

        let (stdin_tx, stdin_rx) = mpsc::unbounded_channel();
        let (stdout_tx, stdout_rx) = mpsc::unbounded_channel();

        let stdin_task = tokio::spawn(run_stdin_writer(stdin, stdin_rx, harness_name));
        let stdout_task = tokio::spawn(run_stdout_reader(stdout, stdout_tx));
        let stderr_task = tokio::spawn(run_stderr_drain(stderr, harness_name));

        Ok(Self {
            child,
            pid,
            stdin_tx: Some(stdin_tx),
            stdout_rx,
            stdin_task: Some(stdin_task),
            stdout_task: Some(stdout_task),
            stderr_task: Some(stderr_task),
        })
    }

    pub fn send_line(&self, line: String) -> Result<(), DriverError> {
        let sender = self.stdin_tx.as_ref().ok_or(DriverError::SessionClosed)?;
        sender.send(line).map_err(|_| DriverError::SessionClosed)
    }

    pub fn send_json<T: Serialize>(&self, payload: &T) -> Result<(), DriverError> {
        let encoded =
            serde_json::to_string(payload).map_err(|source| DriverError::Serialize { source })?;
        self.send_line(encoded)
    }

    pub async fn recv_line(&mut self) -> Option<Result<String, DriverError>> {
        self.stdout_rx.recv().await
    }

    pub fn close_stdin(&mut self) {
        self.stdin_tx = None;
    }

    pub fn send_sigint(&self) -> Result<(), DriverError> {
        let Some(raw_pid) = self.pid else {
            return Err(DriverError::SessionClosed);
        };
        let signed_pid = i32::try_from(raw_pid).map_err(|_| DriverError::Protocol {
            message: format!("child pid {raw_pid} out of range"),
        })?;
        kill(Pid::from_raw(signed_pid), Signal::SIGINT)
            .map_err(|source| DriverError::SignalFailed { source })
    }

    pub async fn terminate(&mut self) {
        self.close_stdin();
        if let Err(err) = self.child.start_kill() {
            debug!(error = %err, "harness child process already exited before kill");
        }
        if let Err(err) = self.child.wait().await {
            warn!(error = %err, "failed to reap terminated harness child process");
        }
        self.abort_io_tasks().await;
    }

    async fn abort_io_tasks(&mut self) {
        for task in [
            self.stdin_task.take(),
            self.stdout_task.take(),
            self.stderr_task.take(),
        ]
        .into_iter()
        .flatten()
        {
            task.abort();
            if let Err(err) = task.await
                && !err.is_cancelled()
            {
                debug!(error = %err, "child io task ended abnormally");
            }
        }
    }
}

impl Drop for ChildProcess {
    fn drop(&mut self) {
        self.stdin_tx = None;
        if let Some(task) = self.stdin_task.take() {
            task.abort();
        }
        if let Some(task) = self.stdout_task.take() {
            task.abort();
        }
        if let Some(task) = self.stderr_task.take() {
            task.abort();
        }
    }
}

async fn run_stdin_writer(
    mut stdin: ChildStdin,
    mut rx: mpsc::UnboundedReceiver<String>,
    harness_name: &'static str,
) {
    while let Some(line) = rx.recv().await {
        if let Err(err) = stdin.write_all(line.as_bytes()).await {
            debug!(harness = harness_name, error = %err, "harness stdin write failed");
            break;
        }
        if let Err(err) = stdin.write_all(b"\n").await {
            debug!(harness = harness_name, error = %err, "harness stdin newline write failed");
            break;
        }
        if let Err(err) = stdin.flush().await {
            debug!(harness = harness_name, error = %err, "harness stdin flush failed");
            break;
        }
    }
    if let Err(err) = stdin.shutdown().await {
        debug!(harness = harness_name, error = %err, "harness stdin shutdown failed");
    }
}

async fn run_stdout_reader(
    stdout: ChildStdout,
    tx: mpsc::UnboundedSender<Result<String, DriverError>>,
) {
    let mut reader = BufReader::new(stdout);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    buf.truncate(buf.len().saturating_sub(1));
                }
                if buf.ends_with(b"\r") {
                    buf.truncate(buf.len().saturating_sub(1));
                }
                let line = String::from_utf8(std::mem::take(&mut buf))
                    .map_err(|source| DriverError::InvalidUtf8 { source });
                if tx.send(line).is_err() {
                    break;
                }
            }
            Err(source) => {
                if tx
                    .send(Err(DriverError::Io {
                        context: "read harness stdout line",
                        source,
                    }))
                    .is_err()
                {
                    break;
                }
                break;
            }
        }
    }
}

async fn run_stderr_drain(stderr: ChildStderr, harness_name: &'static str) {
    let mut reader = BufReader::new(stderr);
    let mut buf = Vec::new();
    loop {
        buf.clear();
        match reader.read_until(b'\n', &mut buf).await {
            Ok(0) => break,
            Ok(_) => {
                if buf.ends_with(b"\n") {
                    buf.truncate(buf.len().saturating_sub(1));
                }
                if buf.ends_with(b"\r") {
                    buf.truncate(buf.len().saturating_sub(1));
                }
                let text = String::from_utf8_lossy(&buf);
                if !text.is_empty() {
                    debug!(harness = harness_name, line = %text, "harness stderr");
                }
            }
            Err(err) => {
                debug!(harness = harness_name, error = %err, "harness stderr read failed");
                break;
            }
        }
    }
}
