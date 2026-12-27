// SPDX-License-Identifier: AGPL-3.0-only

use std::path::PathBuf;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VmHostFile {
    pub env_var: String,
    pub path: PathBuf,
}

#[derive(Debug, Clone)]
pub struct VmLauncherCommand {
    pub program: PathBuf,
    pub args: Vec<String>,
    pub allow_unfree: bool,
    pub uses_nix: bool,
}

#[derive(Debug, Clone, Default)]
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
        self.build_launcher_command(entrypoint, false)
    }

    #[must_use]
    pub fn launcher_command_with_json_logs(
        &self,
        entrypoint: Option<&str>,
    ) -> Option<VmLauncherCommand> {
        self.build_launcher_command(entrypoint, true)
    }

    fn build_launcher_command(
        &self,
        entrypoint: Option<&str>,
        json_logs: bool,
    ) -> Option<VmLauncherCommand> {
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
                uses_nix: false,
            })
        } else if let Some(flake_ref) = self.agentic_vm_flake.as_deref() {
            let attr = self.vm_flake_attr.as_deref().unwrap_or("multi");
            let mut args = vec![String::from("run")];
            if json_logs {
                args.push(String::from("--log-format"));
                args.push(String::from("internal-json"));
            }
            args.push(String::from("--impure"));
            args.push(format!("{flake_ref}#{attr}"));
            if let Some(ep) = entrypoint {
                args.push(String::from("--"));
                args.push(String::from("--entrypoint"));
                args.push(ep.to_owned());
            }
            Some(VmLauncherCommand {
                program: self.nix_bin.clone(),
                args,
                allow_unfree: true,
                uses_nix: true,
            })
        } else {
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::VmToolchain;

    #[test]
    fn launcher_command_prefers_explicit_binary_over_flake() {
        let toolchain = VmToolchain {
            launcher_bin: Some(PathBuf::from("/bin/launcher")),
            agentic_vm_flake: Some(String::from("github:example/flake")),
            ..VmToolchain::with_default_nix()
        };
        let command = toolchain.launcher_command(Some("cc"));
        assert!(command.is_some());
        if let Some(cmd) = command {
            assert_eq!(cmd.program, PathBuf::from("/bin/launcher"));
            assert_eq!(cmd.args, vec!["--entrypoint", "cc"]);
            assert!(!cmd.allow_unfree);
            assert!(!cmd.uses_nix);
        }
    }

    #[test]
    fn launcher_command_uses_flake_with_default_attr() {
        let toolchain = VmToolchain {
            agentic_vm_flake: Some(String::from("/flake")),
            ..VmToolchain::with_default_nix()
        };
        let command = toolchain.launcher_command(Some("pi"));
        assert!(command.is_some());
        if let Some(cmd) = command {
            assert_eq!(cmd.program, PathBuf::from("nix"));
            assert_eq!(
                cmd.args,
                vec![
                    "run",
                    "--impure",
                    "/flake#multi",
                    "--",
                    "--entrypoint",
                    "pi"
                ]
            );
            assert!(cmd.allow_unfree);
            assert!(cmd.uses_nix);
        }
    }

    #[test]
    fn launcher_command_with_json_logs_inserts_flag_after_run_for_flake() {
        let toolchain = VmToolchain {
            agentic_vm_flake: Some(String::from("/flake")),
            vm_flake_attr: Some(String::from("manager")),
            ..VmToolchain::with_default_nix()
        };
        let command = toolchain.launcher_command_with_json_logs(None);
        assert!(command.is_some());
        if let Some(cmd) = command {
            assert_eq!(cmd.program, PathBuf::from("nix"));
            assert_eq!(
                cmd.args,
                vec![
                    "run",
                    "--log-format",
                    "internal-json",
                    "--impure",
                    "/flake#manager"
                ]
            );
            assert!(cmd.allow_unfree);
            assert!(cmd.uses_nix);
        }

        let with_ep = toolchain.launcher_command_with_json_logs(Some("cc"));
        assert!(with_ep.is_some());
        if let Some(cmd) = with_ep {
            assert_eq!(
                cmd.args,
                vec![
                    "run",
                    "--log-format",
                    "internal-json",
                    "--impure",
                    "/flake#manager",
                    "--",
                    "--entrypoint",
                    "cc"
                ]
            );
            assert!(cmd.uses_nix);
        }
    }

    #[test]
    fn launcher_command_with_json_logs_skips_flag_for_explicit_binary() {
        let toolchain = VmToolchain {
            launcher_bin: Some(PathBuf::from("/bin/launcher")),
            agentic_vm_flake: Some(String::from("/flake")),
            ..VmToolchain::with_default_nix()
        };
        let command = toolchain.launcher_command_with_json_logs(None);
        assert!(command.is_some());
        if let Some(cmd) = command {
            assert_eq!(cmd.program, PathBuf::from("/bin/launcher"));
            assert_eq!(cmd.args, [] as [std::string::String; 0]);
            assert!(!cmd.allow_unfree);
            assert!(!cmd.uses_nix);
        }
    }

    #[test]
    fn launcher_command_returns_none_when_unconfigured() {
        assert!(
            VmToolchain::with_default_nix()
                .launcher_command(None)
                .is_none()
        );
        assert!(
            VmToolchain::with_default_nix()
                .launcher_command_with_json_logs(None)
                .is_none()
        );
    }
}
