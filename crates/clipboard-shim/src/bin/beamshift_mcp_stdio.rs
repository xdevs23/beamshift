// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::io;
use std::process::ExitCode;

use beamshift_clipboard_shim::{run_mcp_stdio, write_stderr_line};

fn main() -> ExitCode {
    let stdin = io::stdin();
    let stdout = io::stdout();
    let mut reader = stdin.lock();
    let mut writer = stdout.lock();
    if let Err(err) = run_mcp_stdio(&mut reader, &mut writer) {
        write_stderr_line(format_args!("beamshift-mcp-stdio: {err}"));
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
