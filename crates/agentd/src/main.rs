// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod child_io;
mod client;
mod driver;
mod drivers;

use std::error::Error;
use std::io::{self, IsTerminal, Write};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use beamshift_agent_protocol::AgentdToHost;
use beamshift_contracts::ManagerHarnessId;
use clap::{Parser, Subcommand, ValueEnum};
use tracing::error;
use tracing_subscriber::EnvFilter;

const DEFAULT_CONFIG_PATH: &str = "/run/isolated-vm-host/beamshift-agentd.json";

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
    Discover {
        #[arg(long = "harness", value_enum)]
        harnesses: Vec<CliHarness>,
    },
}

#[derive(Debug, Clone, Copy, ValueEnum)]
enum CliHarness {
    Agy,
    Cc,
    Pi,
}

impl CliHarness {
    const fn into_harness_id(self) -> ManagerHarnessId {
        match self {
            Self::Agy => ManagerHarnessId::Agy,
            Self::Cc => ManagerHarnessId::Cc,
            Self::Pi => ManagerHarnessId::Pi,
        }
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let cli = Cli::parse();
    let registry = Arc::new(drivers::build_default_registry());

    match cli.command {
        CommandKind::Serve { config } => {
            let config_path = resolve_config_path(config);
            match client::run_client(&config_path, registry).await {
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
        CommandKind::Discover { harnesses } => {
            let requested: Vec<ManagerHarnessId> = harnesses
                .into_iter()
                .map(CliHarness::into_harness_id)
                .collect();
            let (discovered, errors) = registry.discover(&requested).await;
            let payload = AgentdToHost::CatalogResult {
                request_id: "discover".to_owned(),
                harnesses: discovered,
                errors,
            };
            match serde_json::to_string_pretty(&payload) {
                Ok(json) => {
                    let mut stdout = io::stdout().lock();
                    if let Err(err) = writeln!(stdout, "{json}") {
                        error!(error = %err, "failed to write catalog output");
                        return ExitCode::FAILURE;
                    }
                    ExitCode::SUCCESS
                }
                Err(err) => {
                    error!(error = %err, "failed to serialize catalog output");
                    ExitCode::FAILURE
                }
            }
        }
    }
}

fn resolve_config_path(cli_path: Option<PathBuf>) -> PathBuf {
    cli_path
        .or_else(|| std::env::var_os("BEAMSHIFT_AGENTD_CONFIG").map(PathBuf::from))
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
