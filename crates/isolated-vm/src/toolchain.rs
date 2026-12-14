// SPDX-License-Identifier: AGPL-3.0-only

use std::env;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, Copy, Default)]
pub struct VmHostFiles<'a> {
    pub clipboard: Option<&'a Path>,
    pub mcp: Option<&'a Path>,
    pub agentd: Option<&'a Path>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmLauncherCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub allow_unfree: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct VmToolchain {
    pub agentic_vm_flake: Option<String>,
    pub vm_flake_attr: Option<String>,
    pub launcher_bin: Option<PathBuf>,
    pub attach_bin: Option<PathBuf>,
    pub manager_bin: Option<PathBuf>,
    pub nix_bin: PathBuf,
    pub approval_socket: Option<PathBuf>,
}

impl VmToolchain {
    #[must_use]
    pub fn with_default_nix() -> Self {
        Self {
            agentic_vm_flake: None,
            vm_flake_attr: None,
            launcher_bin: None,
            attach_bin: None,
            manager_bin: None,
            nix_bin: PathBuf::from("nix"),
            approval_socket: None,
        }
    }

    #[must_use]
    pub fn launcher_command(&self, entrypoint: Option<&str>) -> Option<VmLauncherCommand> {
        if let Some(launcher) = self.launcher_bin.as_ref() {
            let mut args = Vec::new();
            if let Some(ep) = entrypoint {
                args.push(String::from("--entrypoint"));
                args.push(ep.to_owned());
            }
            Some(VmLauncherCommand {
                program: launcher.clone(),
                args,
                allow_unfree: false,
            })
        } else if let Some(flake_ref) = self.agentic_vm_flake.as_deref() {
            let attr = self.vm_flake_attr.as_deref().unwrap_or("multi");
            let mut args = vec![
                String::from("run"),
                String::from("--impure"),
                format!("{flake_ref}#{attr}"),
            ];
            if let Some(ep) = entrypoint {
                args.push(String::from("--"));
                args.push(String::from("--entrypoint"));
                args.push(ep.to_owned());
            }
            Some(VmLauncherCommand {
                program: self.nix_bin.clone(),
                args,
                allow_unfree: true,
            })
        } else {
            None
        }
    }
}

#[must_use]
pub fn host_shell_name() -> String {
    resolve_host_shell().1
}

#[must_use]
pub fn resolve_host_shell() -> (PathBuf, String) {
    let env_shell = env::var_os("SHELL")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .filter(|path| path.is_file());

    let shell_path = env_shell.unwrap_or_else(|| {
        [
            "/run/current-system/sw/bin/bash",
            "/bin/bash",
            "/usr/bin/bash",
            "/bin/sh",
        ]
        .into_iter()
        .map(PathBuf::from)
        .find(|candidate| candidate.is_file())
        .unwrap_or_else(|| PathBuf::from("sh"))
    });

    let shell_name = Path::new(&shell_path).file_name().map_or_else(
        || String::from("sh"),
        |name| name.to_string_lossy().into_owned(),
    );

    (shell_path, shell_name)
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::{VmLauncherCommand, VmToolchain};

    #[test]
    fn launcher_command_prefers_explicit_binary_over_flake() {
        let toolchain = VmToolchain {
            launcher_bin: Some(PathBuf::from("/bin/launcher")),
            agentic_vm_flake: Some(String::from("github:example/flake")),
            ..VmToolchain::with_default_nix()
        };
        assert_eq!(
            toolchain.launcher_command(Some("cc")),
            Some(VmLauncherCommand {
                program: PathBuf::from("/bin/launcher"),
                args: vec![String::from("--entrypoint"), String::from("cc")],
                allow_unfree: false,
            })
        );
    }

    #[test]
    fn launcher_command_uses_flake_with_default_attr() {
        let toolchain = VmToolchain {
            agentic_vm_flake: Some(String::from("/flake")),
            ..VmToolchain::with_default_nix()
        };
        assert_eq!(
            toolchain.launcher_command(Some("pi")),
            Some(VmLauncherCommand {
                program: PathBuf::from("nix"),
                args: vec![
                    String::from("run"),
                    String::from("--impure"),
                    String::from("/flake#multi"),
                    String::from("--"),
                    String::from("--entrypoint"),
                    String::from("pi"),
                ],
                allow_unfree: true,
            })
        );
    }

    #[test]
    fn launcher_command_returns_none_when_unconfigured() {
        assert_eq!(VmToolchain::with_default_nix().launcher_command(None), None);
    }
}
