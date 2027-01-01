// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod attach;
mod context;
mod error;
mod events;
mod hostdo;
mod rpc;
mod server;
mod socket;
mod tab_stream;

use std::error::Error;
use std::ffi::OsString;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;

use beamshift_daemon_protocol::run_dir::default_data_dir;
use clap::Parser;
use tracing::error;
use tracing_subscriber::EnvFilter;

pub const DAEMON_BUILD_HASH: &str = env!("BEAMSHIFT_DAEMON_BUILD_HASH");

#[derive(Debug, Parser)]
#[command(name = "beamshift-daemon", version)]
struct Args {
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

#[must_use]
pub fn run_from_args<I, T>(args: I) -> ExitCode
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let args = Args::parse_from(args);
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(err) => {
            eprintln!("beamshift-daemon: failed to initialize async runtime: {err}");
            return ExitCode::FAILURE;
        }
    };
    init_tracing();
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
    runtime.block_on(async move {
        match server::run(&data_dir).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(err) => {
                error!(
                    error = &err as &dyn Error,
                    "beamshift-daemon exited with error"
                );
                ExitCode::FAILURE
            }
        }
    })
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(io::stderr().is_terminal())
        .with_writer(io::stderr)
        .init();
}
