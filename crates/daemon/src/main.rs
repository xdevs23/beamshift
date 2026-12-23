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
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;

use beamshift_daemon_protocol::run_dir::default_data_dir;
use clap::Parser;
use tracing::error;
use tracing_subscriber::EnvFilter;

pub(crate) const DAEMON_BUILD_HASH: &str = env!("BEAMSHIFT_DAEMON_BUILD_HASH");

#[derive(Debug, Parser)]
#[command(name = "beamshift-daemon", version)]
struct Args {
    #[arg(long)]
    data_dir: Option<PathBuf>,
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let args = Args::parse();
    let data_dir = args.data_dir.unwrap_or_else(default_data_dir);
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
}

fn init_tracing() {
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_ansi(io::stderr().is_terminal())
        .with_writer(io::stderr)
        .init();
}
