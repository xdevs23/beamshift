// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::error::Error;
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::process::ExitCode;

use beamshift_clipboard_shim::{
    default_board_events_dir, run_agy_hook_io, run_board_notify_daemon, write_stderr_line,
};

enum Command {
    Daemon { out_dir: PathBuf },
    AgyHook { events_dir: PathBuf },
}

#[derive(Debug)]
enum CliArgError {
    MissingSubcommand,
    MissingFlagValue(&'static str),
    UnknownArgument {
        subcommand: &'static str,
        flag: String,
    },
    UnknownSubcommand(String),
}

impl fmt::Display for CliArgError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingSubcommand => formatter.write_str(
                "usage: beamshift-board-notify <daemon [--out-dir DIR] | agy-hook [--events-dir DIR]>",
            ),
            Self::MissingFlagValue(flag) => write!(formatter, "{flag} requires a path"),
            Self::UnknownArgument { subcommand, flag } => {
                write!(formatter, "unknown {subcommand} argument: {flag}")
            }
            Self::UnknownSubcommand(subcommand) => {
                write!(formatter, "unknown subcommand: {subcommand}")
            }
        }
    }
}

impl Error for CliArgError {}

fn parse_args() -> Result<Command, CliArgError> {
    let mut args = env::args().skip(1);
    let Some(subcommand) = args.next() else {
        return Err(CliArgError::MissingSubcommand);
    };
    match subcommand.as_str() {
        "daemon" => {
            let mut out_dir = default_board_events_dir();
            while let Some(flag) = args.next() {
                if flag == "--out-dir" {
                    let value = args
                        .next()
                        .ok_or(CliArgError::MissingFlagValue("--out-dir"))?;
                    out_dir = PathBuf::from(value);
                } else {
                    return Err(CliArgError::UnknownArgument {
                        subcommand: "daemon",
                        flag,
                    });
                }
            }
            Ok(Command::Daemon { out_dir })
        }
        "agy-hook" => {
            let mut events_dir = default_board_events_dir();
            while let Some(flag) = args.next() {
                if flag == "--events-dir" {
                    let value = args
                        .next()
                        .ok_or(CliArgError::MissingFlagValue("--events-dir"))?;
                    events_dir = PathBuf::from(value);
                } else {
                    return Err(CliArgError::UnknownArgument {
                        subcommand: "agy-hook",
                        flag,
                    });
                }
            }
            Ok(Command::AgyHook { events_dir })
        }
        other => Err(CliArgError::UnknownSubcommand(other.to_owned())),
    }
}

fn main() -> ExitCode {
    match parse_args() {
        Ok(Command::Daemon { out_dir }) => match run_board_notify_daemon(&out_dir) {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                write_stderr_line(format_args!("beamshift-board-notify: daemon failed: {err}"));
                ExitCode::FAILURE
            }
        },
        Ok(Command::AgyHook { events_dir }) => {
            let mut stdin = io::stdin().lock();
            let mut stdout = io::stdout().lock();
            if let Err(err) = run_agy_hook_io(&events_dir, &mut stdin, &mut stdout) {
                write_stderr_line(format_args!(
                    "beamshift-board-notify: agy-hook failed: {err}"
                ));
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            write_stderr_line(format_args!("beamshift-board-notify: {err}"));
            ExitCode::FAILURE
        }
    }
}
