// SPDX-License-Identifier: AGPL-3.0-only

use std::process::ExitCode;
use std::thread::{self, JoinHandle};
use std::time::Duration;

use crate::{
    ClipboardConfig, TelemetryProbeGuard, VmFileCommand, load_config, poll_vm_file_command,
    receive_file_from_bridge, remove_leftover_partial_uploads, stat_paths_for_bridge,
    stream_file_to_bridge, write_stderr_line,
};

const RETRY_BACKOFF: Duration = Duration::from_secs(2);

#[must_use]
pub fn run_vm_filesd() -> ExitCode {
    if let Err(err) = remove_leftover_partial_uploads() {
        write_stderr_line(format_args!(
            "beamshift-vm-filesd: failed to remove leftover partial uploads: {err}"
        ));
    }
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    loop {
        join_finished_workers(&mut workers);
        let Ok(config) = load_config() else {
            thread::sleep(RETRY_BACKOFF);
            continue;
        };
        match poll_vm_file_command(&config) {
            Ok(Some(command)) => dispatch_command(&mut workers, config, command),
            Ok(None) => {}
            Err(_) => {
                thread::sleep(RETRY_BACKOFF);
            }
        }
    }
}

fn dispatch_command(
    workers: &mut Vec<JoinHandle<()>>,
    config: ClipboardConfig,
    command: VmFileCommand,
) {
    match command {
        VmFileCommand::Telemetry { request_id } => {
            if let Some(probe) = TelemetryProbeGuard::try_acquire() {
                workers.push(thread::spawn(move || {
                    if let Err(err) = probe.collect_and_post(&config, &request_id) {
                        write_stderr_line(format_args!("beamshift-vm-filesd: {err}"));
                    }
                }));
            }
        }
        other => {
            workers.push(thread::spawn(move || {
                run_vm_file_command(&config, &other);
            }));
        }
    }
}

fn run_vm_file_command(config: &ClipboardConfig, command: &VmFileCommand) {
    let outcome = match command {
        VmFileCommand::Read(request) => stream_file_to_bridge(config, request),
        VmFileCommand::Write(request) => receive_file_from_bridge(config, request),
        VmFileCommand::Stat(request) => stat_paths_for_bridge(config, request),
        VmFileCommand::Telemetry { .. } => Ok(()),
    };
    if let Err(err) = outcome {
        write_stderr_line(format_args!("beamshift-vm-filesd: {err}"));
    }
}

fn join_finished_workers(workers: &mut Vec<JoinHandle<()>>) {
    let (finished, running): (Vec<_>, Vec<_>) =
        workers.drain(..).partition(JoinHandle::is_finished);
    *workers = running;
    for worker in finished {
        if worker.join().is_err() {
            write_stderr_line(format_args!(
                "beamshift-vm-filesd: a file transfer worker panicked"
            ));
        }
    }
}
