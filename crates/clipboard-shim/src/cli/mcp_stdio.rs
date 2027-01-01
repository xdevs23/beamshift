// SPDX-License-Identifier: AGPL-3.0-only

use std::io;
use std::process::ExitCode;

use crate::{run_mcp_stdio, write_stderr_line};

#[must_use]
pub fn run_mcp_stdio_cli() -> ExitCode {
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
