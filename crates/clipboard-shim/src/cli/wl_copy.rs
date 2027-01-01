// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::OsString;
use std::io::{self, Cursor, Write};
use std::process::ExitCode;

use beamshift_guest_wire::{CLIPBOARD_CLEAR_SUBPATH, CLIPBOARD_COPY_SUBPATH};

use crate::{load_config, post_empty, stream_post, write_stderr_line};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CopyAction {
    Copy,
    Clear,
    Version,
    Help,
}

struct CopyArgs {
    action: CopyAction,
    mime_type: String,
    trim_newline: bool,
    positional: Vec<String>,
}

#[must_use]
pub fn run_wl_copy(args: &[OsString]) -> ExitCode {
    let args = match parse_args(args) {
        Ok(parsed) => parsed,
        Err(msg) => {
            write_stderr_line(format_args!("wl-copy: {msg}"));
            return ExitCode::from(2);
        }
    };

    if args.action == CopyAction::Version {
        if writeln!(
            io::stdout(),
            "wl-copy {} (beamshift-clipboard-shim)",
            option_env!("CARGO_PKG_VERSION").unwrap_or("0.1.0")
        )
        .is_err()
        {
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }
    if args.action == CopyAction::Help {
        if writeln!(
            io::stdout(),
            "Usage: wl-copy [-t|--type MIME] [-n|--trim-newline] [-c|--clear] [TEXT...]"
        )
        .is_err()
        {
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }

    let config = match load_config() {
        Ok(cfg) => cfg,
        Err(err) => {
            write_stderr_line(format_args!("wl-copy: {err}"));
            return ExitCode::FAILURE;
        }
    };

    let result = if args.action == CopyAction::Clear {
        post_empty(&config, CLIPBOARD_CLEAR_SUBPATH)
    } else if !args.positional.is_empty() {
        let joined = args.positional.join(" ");
        let mut cursor = Cursor::new(joined.into_bytes());
        stream_post(
            &config,
            CLIPBOARD_COPY_SUBPATH,
            &args.mime_type,
            &mut cursor,
            args.trim_newline,
        )
    } else {
        let mut stdin = io::stdin().lock();
        stream_post(
            &config,
            CLIPBOARD_COPY_SUBPATH,
            &args.mime_type,
            &mut stdin,
            args.trim_newline,
        )
    };

    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(err) => {
            write_stderr_line(format_args!("wl-copy: {err}"));
            ExitCode::FAILURE
        }
    }
}

fn parse_args(raw_args: &[OsString]) -> Result<CopyArgs, String> {
    let mut decoded = Vec::with_capacity(raw_args.len());
    for raw in raw_args {
        let arg = raw
            .to_str()
            .ok_or_else(|| String::from("arguments must be valid UTF-8"))?;
        decoded.push(arg);
    }
    let mut iter = decoded.into_iter();
    let mut parsed = CopyArgs {
        action: CopyAction::Copy,
        mime_type: String::from("text/plain; charset=utf-8"),
        trim_newline: false,
        positional: Vec::new(),
    };
    let mut positional_only = false;
    while let Some(arg) = iter.next() {
        if positional_only {
            parsed.positional.push(arg.to_owned());
            continue;
        }
        if arg == "--" {
            positional_only = true;
            continue;
        }
        if let Some(val) = arg.strip_prefix("--type=") {
            val.clone_into(&mut parsed.mime_type);
            continue;
        }
        match arg {
            "-t" | "--type" => {
                let value = iter
                    .next()
                    .ok_or_else(|| String::from("option --type requires a MIME type"))?;
                value.clone_into(&mut parsed.mime_type);
            }
            "-n" | "--trim-newline" => parsed.trim_newline = true,
            "-c" | "--clear" => parsed.action = CopyAction::Clear,
            "-p" | "--primary" | "-f" | "--foreground" | "-o" | "--paste-once" => {}
            "-v" | "--version" => parsed.action = CopyAction::Version,
            "-h" | "--help" => parsed.action = CopyAction::Help,
            other if other.starts_with('-') => {
                return Err(format!("unrecognized option: {other}"));
            }
            other => parsed.positional.push(other.to_owned()),
        }
    }
    Ok(parsed)
}
