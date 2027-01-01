// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod client;
#[cfg(test)]
mod multiplex_tests;
mod relay;
mod session_worker;

use std::env;
use std::error::Error;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal};
use std::iter;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use beamshift_clipboard_shim::{cli as shim_cli, write_stderr_line};
use beamshift_harness::HarnessManifest;
use beamshift_harnesses::load_harness_layer;
use clap::{Parser, Subcommand};
use tracing::error;
use tracing_subscriber::EnvFilter;

const DEFAULT_CONFIG_PATH: &str = "/run/isolated-vm-host/beamshift-agentd.json";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum GuestTool {
    Agentd,
    VmFilesd,
    McpStdio,
    BoardNotify,
    WlCopy,
    WlPaste,
}

impl GuestTool {
    fn from_name(name: &str) -> Option<Self> {
        match name {
            "beamshift-agentd" => Some(Self::Agentd),
            "beamshift-vm-filesd" => Some(Self::VmFilesd),
            "beamshift-mcp-stdio" => Some(Self::McpStdio),
            "beamshift-board-notify" => Some(Self::BoardNotify),
            "wl-copy" => Some(Self::WlCopy),
            "wl-paste" => Some(Self::WlPaste),
            _ => None,
        }
    }
}

#[derive(Debug, Parser)]
#[command(name = "beamshift-agentd", version)]
struct Cli {
    #[command(subcommand)]
    command: CommandKind,
}

#[derive(Debug, Subcommand)]
enum CommandKind {
    Serve {
        #[arg(long)]
        config: Option<PathBuf>,
    },
}

fn resolve_guest_tool(args: &[OsString]) -> Option<(GuestTool, &[OsString])> {
    if let Some(arg0) = args.first()
        && let Some(file_name) = Path::new(arg0).file_name().and_then(OsStr::to_str)
        && let Some(tool) = GuestTool::from_name(file_name)
    {
        return Some((tool, args.get(1..).unwrap_or(&[])));
    }
    if let Some(first) = args.get(1).and_then(|value| value.to_str())
        && let Some(tool) = GuestTool::from_name(first)
    {
        return Some((tool, args.get(2..).unwrap_or(&[])));
    }
    None
}

fn main() -> ExitCode {
    let args: Vec<OsString> = env::args_os().collect();
    let Some((tool, rest)) = resolve_guest_tool(&args) else {
        write_stderr_line(format_args!(
            "usage: beamshift-guest <beamshift-agentd|beamshift-vm-filesd|beamshift-mcp-stdio|beamshift-board-notify|wl-copy|wl-paste> [ARGS...]"
        ));
        return ExitCode::from(2);
    };

    match tool {
        GuestTool::Agentd => run_agentd(rest),
        GuestTool::VmFilesd => shim_cli::run_vm_filesd(),
        GuestTool::McpStdio => shim_cli::run_mcp_stdio_cli(),
        GuestTool::BoardNotify => shim_cli::run_board_notify(lossy_strings(rest)),
        GuestTool::WlCopy => shim_cli::run_wl_copy(lossy_strings(rest)),
        GuestTool::WlPaste => shim_cli::run_wl_paste(lossy_strings(rest)),
    }
}

fn lossy_strings(args: &[OsString]) -> impl Iterator<Item = String> + '_ {
    args.iter()
        .map(|value| value.to_string_lossy().into_owned())
}

fn run_agentd(rest: &[OsString]) -> ExitCode {
    let cli =
        Cli::parse_from(iter::once(OsString::from("beamshift-agentd")).chain(rest.iter().cloned()));
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            write_stderr_line(format_args!(
                "beamshift-agentd: failed to initialize async runtime: {err}"
            ));
            return ExitCode::FAILURE;
        }
    };
    init_tracing();
    runtime.block_on(async_agentd_main(cli))
}

async fn async_agentd_main(cli: Cli) -> ExitCode {
    let manifest = match HarnessManifest::load_from_env() {
        Ok(manifest) => manifest,
        Err(err) => {
            error!(
                error = &err as &dyn Error,
                "failed to load harness manifest"
            );
            return ExitCode::FAILURE;
        }
    };
    let harness_layer = match load_harness_layer(manifest) {
        Ok(layer) => Arc::new(layer),
        Err(err) => {
            error!(
                error = &err as &dyn Error,
                "failed to initialize harness layer"
            );
            return ExitCode::FAILURE;
        }
    };

    match cli.command {
        CommandKind::Serve { config } => {
            let config_path = resolve_config_path(config);
            match client::run_client(&config_path, harness_layer).await {
                Ok(()) => ExitCode::SUCCESS,
                Err(err) => {
                    error!(
                        error = &err as &dyn Error,
                        "beamshift-agentd exited with error"
                    );
                    ExitCode::FAILURE
                }
            }
        }
    }
}

fn resolve_config_path(cli_path: Option<PathBuf>) -> PathBuf {
    cli_path
        .or_else(|| env::var_os("BEAMSHIFT_AGENTD_CONFIG").map(PathBuf::from))
        .unwrap_or_else(|| PathBuf::from(DEFAULT_CONFIG_PATH))
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(io::stderr().is_terminal())
        .with_writer(io::stderr)
        .init();
}

#[cfg(test)]
mod dispatch_tests {
    use std::ffi::OsString;

    use super::{GuestTool, resolve_guest_tool};

    fn os_args(items: &[&str]) -> Vec<OsString> {
        items.iter().map(OsString::from).collect()
    }

    #[test]
    fn resolves_all_six_guest_tools_via_argv0_or_explicit_subcommand() {
        let cases = [
            ("beamshift-agentd", GuestTool::Agentd),
            ("beamshift-vm-filesd", GuestTool::VmFilesd),
            ("beamshift-mcp-stdio", GuestTool::McpStdio),
            ("beamshift-board-notify", GuestTool::BoardNotify),
            ("wl-copy", GuestTool::WlCopy),
            ("wl-paste", GuestTool::WlPaste),
        ];

        for (name, expected) in cases {
            let argv0_args = os_args(&[&format!("/nix/store/x/bin/{name}"), "--flag", "val"]);
            assert_eq!(
                resolve_guest_tool(&argv0_args),
                Some((expected, &argv0_args[1..]))
            );

            let explicit_args = os_args(&["beamshift-guest", name, "--flag", "val"]);
            assert_eq!(
                resolve_guest_tool(&explicit_args),
                Some((expected, &explicit_args[2..]))
            );
        }

        assert_eq!(resolve_guest_tool(&os_args(&["beamshift-guest"])), None);
        assert_eq!(
            resolve_guest_tool(&os_args(&["beamshift-guest", "unknown-tool"])),
            None
        );
    }
}
