// SPDX-License-Identifier: AGPL-3.0-only

use std::ffi::{OsStr, OsString};
use std::io;

use beamshift_harness::{
    AuthCommandOutput, ChildProcess, DriverError, apply_beamshift_mcp_config_env,
    run_auth_check_command_with_overrides,
};
use tokio::process::Command;

pub(crate) const AGY_FORCE_FILE_TOKEN_STORAGE_VAR: &str = "AGY_CLI_FORCE_FILE_TOKEN_STORAGE";
pub(crate) const AGY_DEFAULT_ENV: &[(&str, &str)] = &[(AGY_FORCE_FILE_TOKEN_STORAGE_VAR, "1")];
pub(crate) const AGY_KEYRING_PROBE_ENV: &[(&str, &str)] =
    &[(AGY_FORCE_FILE_TOKEN_STORAGE_VAR, "0")];

pub(crate) fn spawn_agy_process(
    binary_name: &'static str,
    harness_id: &'static str,
    program: &OsStr,
    args: &[&str],
    cwd: Option<&str>,
    beamshift_mcp_config_path: Option<&str>,
) -> Result<ChildProcess, DriverError> {
    let mut command = Command::new(program);
    let configured = command.args(args).envs(AGY_DEFAULT_ENV.iter().copied());
    let configured = match cwd {
        Some(dir) => configured.current_dir(dir),
        None => configured,
    };
    let configured = apply_beamshift_mcp_config_env(configured, beamshift_mcp_config_path)?;
    ChildProcess::spawn(binary_name, configured, harness_id)
}

pub(crate) async fn run_agy_auth_probe(
    program: &OsStr,
    prefix_args: &[OsString],
    check_args: &[&str],
    keyring_probe: bool,
) -> Result<AuthCommandOutput, io::Error> {
    let env_overrides = if keyring_probe {
        AGY_KEYRING_PROBE_ENV
    } else {
        AGY_DEFAULT_ENV
    };
    run_auth_check_command_with_overrides(program, prefix_args, check_args, env_overrides).await
}
