// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::thread;
use std::time::Duration;

use beamshift_clipboard_shim::{load_config, poll_vm_file_request, stream_file_to_bridge};

const RETRY_BACKOFF: Duration = Duration::from_secs(2);

fn main() {
    loop {
        let Ok(config) = load_config() else {
            thread::sleep(RETRY_BACKOFF);
            continue;
        };
        match poll_vm_file_request(&config) {
            Ok(Some(req)) => {
                let worker_cfg = config.clone();
                let _handle = thread::spawn(move || {
                    let _sent = stream_file_to_bridge(&worker_cfg, &req);
                });
            }
            Ok(None) => {}
            Err(_) => {
                thread::sleep(RETRY_BACKOFF);
            }
        }
    }
}
