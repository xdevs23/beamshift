// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

mod client;

mod registry_generated {
    include!(concat!(env!("OUT_DIR"), "/registry_generated.rs"));
}

use std::error::Error;
use std::io::{self, IsTerminal};
use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::Arc;

use beamshift_harness::HarnessLayer;
use clap::{Parser, Subcommand};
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
}

#[tokio::main]
async fn main() -> ExitCode {
    init_tracing();
    let cli = Cli::parse();
    let registry = registry_generated::register_all();
    let harness_layer = match HarnessLayer::from_registry(&registry) {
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

#[cfg(test)]
mod tests {
    use beamshift_harness::{HarnessLayer, HarnessLayerError};

    use super::registry_generated;

    #[test]
    fn generated_registry_builds_non_empty_sorted_harness_layer() -> Result<(), HarnessLayerError> {
        let registry = registry_generated::register_all();
        let layer = HarnessLayer::from_registry(&registry)?;
        assert!(!layer.is_empty());
        let orders: Vec<u16> = layer
            .descriptors()
            .iter()
            .map(|desc| desc.sort_order)
            .collect();
        let mut sorted = orders.clone();
        sorted.sort_unstable();
        assert_eq!(orders, sorted);
        Ok(())
    }
}
