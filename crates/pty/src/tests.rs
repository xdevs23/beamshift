// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;

use beamshift_core::project::ProjectId;
use beamshift_core::terminal::{LaunchSpec, TabOwner};
use beamshift_isolated_vm::{VmHostFile, VmToolchain};

use crate::{InvalidHostFileReason, PtyError, PtyRuntime};

fn sample_vm_spec() -> LaunchSpec {
    LaunchSpec::LaunchVm {
        owner: TabOwner::Project(ProjectId::new("proj-1")),
        workdir: String::from("/tmp/work"),
        git_repo_dir: None,
        entrypoint: None,
        label: String::from("vm"),
    }
}

fn sample_toolchain() -> VmToolchain {
    VmToolchain {
        launcher_bin: Some(PathBuf::from("/bin/true")),
        ..VmToolchain::with_default_nix()
    }
}

fn host_file(env_var: &str, path: &str) -> VmHostFile {
    VmHostFile {
        env_var: env_var.to_owned(),
        path: PathBuf::from(path),
    }
}

#[test]
fn build_command_accepts_valid_host_files() {
    let files = vec![
        host_file("BEAMSHIFT_CLIPBOARD_HOST_FILE", "/run/cb.json"),
        host_file("BEAMSHIFT_MCP_HOST_FILE", "/run/mcp.json"),
        host_file("BEAMSHIFT_AGENTD_HOST_FILE", "/run/agentd.json"),
        host_file("BEAMSHIFT_CUSTOM_HOST_FILE", "/run/custom.json"),
        host_file("BEAMSHIFT_TOOL_2_HOST_FILE", "/run/tool2.json"),
    ];
    assert!(PtyRuntime::build_command(&sample_vm_spec(), &files, &sample_toolchain()).is_ok());
}

#[test]
fn build_command_rejects_disallowed_host_file_env_vars() {
    let spec = sample_vm_spec();
    let toolchain = sample_toolchain();
    for rejected in [
        "",
        "PATH",
        "LD_PRELOAD",
        "HOME",
        "NIX_PATH",
        "TERM",
        "COLORTERM",
        "NIXPKGS_ALLOW_UNFREE",
        "BEAMSHIFT_GIT_REPO_DIR",
        "ULTRA_VM_APPROVAL_SOCKET",
        "BEAMSHIFT_HOST_FILE",
        "BEAMSHIFT__HOST_FILE",
        "BEAMSHIFT___HOST_FILE",
        "BEAMSHIFT__TOOL_HOST_FILE",
        "BEAMSHIFT_TOOL__HOST_FILE",
        "BEAMSHIFT_A__B_HOST_FILE",
        "BEAMSHIFT_lower_HOST_FILE",
        "BEAMSHIFT_BAD=NAME_HOST_FILE",
        "BAD=NAME",
        "BEAMSHIFT_BAD\0NAME_HOST_FILE",
        "BAD\0NAME",
    ] {
        let files = vec![host_file(rejected, "/run/file.json")];
        let outcome = PtyRuntime::build_command(&spec, &files, &toolchain);
        assert!(
            matches!(
                outcome,
                Err(PtyError::InvalidHostFile {
                    ref env_var,
                    reason: InvalidHostFileReason::InvalidEnvVarName,
                }) if env_var == rejected
            ),
            "expected disallowed env var {rejected:?} to be rejected"
        );
    }
}

#[test]
fn build_command_rejects_duplicate_host_file_env_vars() {
    let files = vec![
        host_file("BEAMSHIFT_EXTRA_HOST_FILE", "/run/a.json"),
        host_file("BEAMSHIFT_EXTRA_HOST_FILE", "/run/b.json"),
    ];
    let outcome = PtyRuntime::build_command(&sample_vm_spec(), &files, &sample_toolchain());
    assert!(matches!(
        outcome,
        Err(PtyError::InvalidHostFile {
            ref env_var,
            reason: InvalidHostFileReason::DuplicateEnvVar,
        }) if env_var == "BEAMSHIFT_EXTRA_HOST_FILE"
    ));
}

#[test]
fn build_command_rejects_empty_host_file_path() {
    let files = vec![host_file("BEAMSHIFT_EXTRA_HOST_FILE", "")];
    let outcome = PtyRuntime::build_command(&sample_vm_spec(), &files, &sample_toolchain());
    assert!(matches!(
        outcome,
        Err(PtyError::InvalidHostFile {
            ref env_var,
            reason: InvalidHostFileReason::EmptyPath,
        }) if env_var == "BEAMSHIFT_EXTRA_HOST_FILE"
    ));
}

#[test]
fn build_command_rejects_nul_in_host_file_path() {
    let files = vec![host_file("BEAMSHIFT_EXTRA_HOST_FILE", "/run/a\0b.json")];
    let outcome = PtyRuntime::build_command(&sample_vm_spec(), &files, &sample_toolchain());
    assert!(matches!(
        outcome,
        Err(PtyError::InvalidHostFile {
            ref env_var,
            reason: InvalidHostFileReason::PathContainsNul,
        }) if env_var == "BEAMSHIFT_EXTRA_HOST_FILE"
    ));
}
