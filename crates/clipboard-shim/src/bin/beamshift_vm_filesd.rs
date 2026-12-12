// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::thread::{self, JoinHandle};
use std::time::Duration;

use beamshift_clipboard_shim::{
    ClipboardConfig, VmFileCommand, load_config, poll_vm_file_command, receive_file_from_bridge,
    remove_leftover_partial_uploads, stat_paths_for_bridge, stream_file_to_bridge,
};

const RETRY_BACKOFF: Duration = Duration::from_secs(2);

fn main() {
    if let Err(err) = remove_leftover_partial_uploads() {
        eprintln!("beamshift-vm-filesd: failed to remove leftover partial uploads: {err}");
    }
    let mut workers: Vec<JoinHandle<()>> = Vec::new();
    loop {
        join_finished_workers(&mut workers);
        let Ok(config) = load_config() else {
            thread::sleep(RETRY_BACKOFF);
            continue;
        };
        match poll_vm_file_command(&config) {
            Ok(Some(command)) => {
                workers.push(thread::spawn(move || {
                    run_vm_file_command(&config, &command);
                }));
            }
            Ok(None) => {}
            Err(_) => {
                thread::sleep(RETRY_BACKOFF);
            }
        }
    }
}

fn run_vm_file_command(config: &ClipboardConfig, command: &VmFileCommand) {
    let outcome = match command {
        VmFileCommand::Read(request) => stream_file_to_bridge(config, request),
        VmFileCommand::Write(request) => receive_file_from_bridge(config, request),
        VmFileCommand::Stat(request) => stat_paths_for_bridge(config, request),
    };
    if let Err(err) = outcome {
        eprintln!("beamshift-vm-filesd: {err}");
    }
}

fn join_finished_workers(workers: &mut Vec<JoinHandle<()>>) {
    let (finished, running): (Vec<_>, Vec<_>) =
        workers.drain(..).partition(JoinHandle::is_finished);
    *workers = running;
    for worker in finished {
        if worker.join().is_err() {
            eprintln!("beamshift-vm-filesd: a file transfer worker panicked");
        }
    }
}
