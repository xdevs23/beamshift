// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::env;
use std::io::{self, Write};
use std::process::ExitCode;

use beamshift_clipboard_shim::{
    STREAM_CHUNK_BYTES, load_config, percent_encode, stream_get, write_stderr_line,
};
use beamshift_guest_wire::{CLIPBOARD_PASTE_SUBPATH, CLIPBOARD_TYPES_SUBPATH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PasteAction {
    Read,
    ListTypes,
    Version,
    Help,
}

struct PasteArgs {
    action: PasteAction,
    mime_type: Option<String>,
    no_newline: bool,
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(parsed) => parsed,
        Err(msg) => {
            write_stderr_line(format_args!("wl-paste: {msg}"));
            return ExitCode::from(2);
        }
    };

    if args.action == PasteAction::Version {
        if writeln!(
            io::stdout(),
            "wl-paste {} (beamshift-clipboard-shim)",
            option_env!("CARGO_PKG_VERSION").unwrap_or("0.1.0")
        )
        .is_err()
        {
            return ExitCode::FAILURE;
        }
        return ExitCode::SUCCESS;
    }
    if args.action == PasteAction::Help {
        if writeln!(
            io::stdout(),
            "Usage: wl-paste [-l|--list-types] [-t|--type MIME] [-n|--no-newline]"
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
            write_stderr_line(format_args!("wl-paste: {err}"));
            return ExitCode::FAILURE;
        }
    };

    let list_types = args.action == PasteAction::ListTypes;
    let sub_path = if list_types {
        String::from(CLIPBOARD_TYPES_SUBPATH)
    } else if let Some(mime) = args.mime_type.as_deref() {
        format!("{CLIPBOARD_PASTE_SUBPATH}?type={}", percent_encode(mime))
    } else {
        String::from(CLIPBOARD_PASTE_SUBPATH)
    };

    let mut stdout = io::BufWriter::with_capacity(STREAM_CHUNK_BYTES, io::stdout().lock());
    match stream_get(&config, &sub_path, &mut stdout) {
        Ok(outcome) => {
            let is_text = list_types
                || outcome.content_type.is_empty()
                || outcome
                    .content_type
                    .to_ascii_lowercase()
                    .starts_with("text/");
            let finish_result = if !args.no_newline
                && is_text
                && outcome.bytes_written > 0
                && outcome.last_byte != Some(b'\n')
            {
                stdout.write_all(b"\n").and_then(|()| stdout.flush())
            } else {
                stdout.flush()
            };
            if let Err(err) = finish_result {
                write_stderr_line(format_args!("wl-paste: {err}"));
                return ExitCode::FAILURE;
            }
            ExitCode::SUCCESS
        }
        Err(err) => {
            write_stderr_line(format_args!("{err}"));
            ExitCode::FAILURE
        }
    }
}

fn parse_args() -> Result<PasteArgs, String> {
    let mut parsed = PasteArgs {
        action: PasteAction::Read,
        mime_type: None,
        no_newline: false,
    };
    let mut iter = env::args().skip(1);
    while let Some(arg) = iter.next() {
        if let Some(val) = arg.strip_prefix("--type=") {
            parsed.mime_type = Some(val.to_owned());
            continue;
        }
        if let Some(val) = arg.strip_prefix("-t")
            && !val.is_empty()
        {
            parsed.mime_type = Some(val.to_owned());
            continue;
        }
        match arg.as_str() {
            "-l" | "--list-types" => parsed.action = PasteAction::ListTypes,
            "-n" | "--no-newline" => parsed.no_newline = true,
            "-t" | "--type" => {
                let value = iter
                    .next()
                    .ok_or_else(|| String::from("option --type requires a MIME type"))?;
                parsed.mime_type = Some(value);
            }
            "-p" | "--primary" => {}
            "-v" | "--version" => parsed.action = PasteAction::Version,
            "-h" | "--help" => parsed.action = PasteAction::Help,
            short if short.starts_with('-') && !short.starts_with("--") && short.len() > 2 => {
                for ch in short[1..].chars() {
                    match ch {
                        'l' => parsed.action = PasteAction::ListTypes,
                        'n' => parsed.no_newline = true,
                        'p' => {}
                        'v' => parsed.action = PasteAction::Version,
                        'h' => parsed.action = PasteAction::Help,
                        other => return Err(format!("unrecognized option -{other}")),
                    }
                }
            }
            other => return Err(format!("unrecognized argument: {other}")),
        }
    }
    Ok(parsed)
}
