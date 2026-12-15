// SPDX-License-Identifier: AGPL-3.0-only
#![forbid(unsafe_code)]

use std::process::ExitCode;

use beamshift_registry_build::{ScanConfig, emit_to_out_dir};

fn main() -> ExitCode {
    let config = match ScanConfig::from_cargo_env(["beamshift-harness-"]) {
        Ok(config) => config,
        Err(err) => {
            eprintln!("failed to configure harness registry scan: {err}");
            return ExitCode::FAILURE;
        }
    };
    if let Err(err) = emit_to_out_dir(&config) {
        eprintln!("failed to generate harness registry: {err}");
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}
